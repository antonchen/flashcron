//! Scheduler lifecycle helpers.

use super::{JobTrigger, Scheduler, SchedulerState, TimedTrigger};
use crate::{ipc::PackageRestorePhase, scheduler::ScheduledJob, Error, Result};
use chrono::Utc;
use log::{debug, warn};
use tokio::sync::RwLock;
use tokio::time::{self, Duration};

pub(super) async fn wait_for_jobs(state: &RwLock<SchedulerState>, shutdown_timeout: u64) {
    let timeout_duration = Duration::from_secs(shutdown_timeout);
    let wait_result = time::timeout(timeout_duration, async move {
        loop {
            if state.read().await.running_jobs == 0 {
                break;
            }
            time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;

    if wait_result.is_err() {
        warn!(
            status = "shutdown timedout",
            timeout = &*format!("{shutdown_timeout}s");
            ""
        );
    } else {
        debug!(status = "all jobs finished"; "");
    }
}

impl Scheduler {
    /// Initialize the scheduler state from config
    pub(super) async fn initialize(&mut self) -> Result<()> {
        let config_lock = self.config.read().await;
        let tz = config_lock.settings.effective_timezone();
        let mut state = self.state.write().await;

        for (name, job) in &config_lock.jobs {
            let next_run = if job.enabled {
                job.next_run(tz)
                    .map(|t: chrono::DateTime<chrono_tz::Tz>| t.with_timezone(&Utc))
            } else {
                None
            };
            let scheduled_job = ScheduledJob::new(name.clone(), job.schedule.clone(), job.enabled)
                .with_next_run(next_run);

            state.add_job(scheduled_job);

            // Add to trigger queue only if enabled
            if job.enabled {
                if let Some(next) = next_run {
                    self.trigger_queue.push(TimedTrigger {
                        trigger: JobTrigger::new(name.clone(), next),
                    });
                }
            }
        }

        debug!(status = "scheduler initialized"; "");

        Ok(())
    }

    /// Run jobs that are configured to run on startup
    async fn run_startup_jobs(&mut self) -> Result<()> {
        let config = self.config.read().await;
        let startup_jobs: Vec<_> = config
            .jobs
            .iter()
            .filter(|(_, job)| job.enabled && job.run_on_startup)
            .map(|(name, _)| name.clone())
            .collect();
        drop(config);

        for job_name in startup_jobs {
            self.trigger_job_with_source(&job_name, "startup").await?;
        }

        Ok(())
    }

    pub(super) async fn wait_for_restore(&mut self) -> Result<()> {
        loop {
            let restore_phase = self.restore_status.borrow().phase.clone();
            if restore_phase == PackageRestorePhase::Ready {
                break;
            }

            tokio::select! {
                changed = self.restore_status.changed() => {
                    if changed.is_err() {
                        return Err(Error::Scheduler("package restore state closed".to_string()));
                    }
                }
                Some(msg) = self.message_rx.recv() => {
                    if self.handle_message(msg).await? {
                        break;
                    }
                }
            }
        }

        // Run startup jobs
        if !self.shutdown {
            self.run_startup_jobs().await?;
        }
        Ok(())
    }
}
