use super::{
    DispatchResult, Error, Job, JobTrigger, QueuedJob, Result, Scheduler, SchedulerEvent,
    SchedulerMessage, TimedTrigger, Uuid,
};
use crate::{
    config::{JobExecution, JobStatus},
    ipc::PackageRestorePhase,
    scheduler::failure_hook,
};
use chrono::Utc;
use log::{debug, error, info, warn};
use std::sync::Arc;
use tokio::time::{Duration, Instant};

impl Scheduler {
    /// Calculate how long to sleep until the next trigger
    pub(super) fn calculate_sleep_duration(&self) -> Duration {
        if let Some(next) = self.trigger_queue.peek() {
            let ms = next.trigger.ms_until_due();
            Duration::from_millis(u64::try_from(ms).unwrap_or_default())
        } else {
            // No jobs scheduled, sleep for a minute and check again
            Duration::from_secs(60)
        }
    }

    /// Process all due triggers
    pub(super) async fn process_due_triggers(&mut self) -> Result<()> {
        let now = Utc::now();

        while let Some(timed) = self.trigger_queue.peek() {
            if timed.trigger.scheduled_at > now {
                break;
            }

            let timed = self
                .trigger_queue
                .pop()
                .expect("the due trigger is still at the heap head");
            self.execute_trigger(timed.trigger).await?;
        }

        self.start_queued_jobs().await?;

        Ok(())
    }

    /// Execute a job trigger
    async fn execute_trigger(&mut self, trigger: JobTrigger) -> Result<()> {
        let job_name = trigger.job_name.clone();
        let (job, next_run) = {
            let config = self.config.read().await;
            let tz = config.settings.effective_timezone();
            let job = config
                .get_job(&job_name)
                .ok_or_else(|| Error::job_not_found(&job_name))?
                .clone();
            let next_run = job
                .next_run(tz)
                .map(|t: chrono::DateTime<chrono_tz::Tz>| t.with_timezone(&Utc));
            (job, next_run)
        };

        // Schedule next occurrence
        if let Some(next) = next_run {
            // Make sure we don't schedule the same time again
            if next > trigger.scheduled_at {
                self.trigger_queue.push(TimedTrigger {
                    trigger: JobTrigger::new(job_name.clone(), next),
                });

                // Update state with next run time
                let mut state = self.state.write().await;
                if let Some(sj) = state.get_job_mut(&job_name) {
                    sj.next_run = Some(next);
                }
            }
        }

        match self.dispatch_job(job_name.clone(), job, "cron").await? {
            DispatchResult::Accepted(_) => {}
            DispatchResult::Skipped => {
                debug!(job_name = &*job_name, status = "skipped overlap"; "");
            }
        }

        Ok(())
    }

    async fn dispatch_job(
        &mut self,
        job_name: String,
        job: Job,
        trigger_source: &'static str,
    ) -> crate::error::Result<DispatchResult> {
        let execution_id = Uuid::new_v4();
        {
            let mut state = self.state.write().await;
            if !state.can_accept_trigger(&job_name) {
                return Ok(DispatchResult::Skipped);
            }

            state.record_job_queued(&job_name, execution_id);
        }
        self.ready_queue.push_back(QueuedJob {
            execution_id,
            job_name,
            job,
            trigger_source,
        });
        self.start_queued_jobs().await?;
        Ok(DispatchResult::Accepted(execution_id))
    }

    pub(super) async fn start_queued_jobs(&mut self) -> Result<()> {
        let limit = self.config.read().await.settings.max_concurrent_jobs;
        loop {
            let queued = {
                let mut state = self.state.write().await;
                if limit > 0 && state.running_jobs >= limit {
                    return Ok(());
                }
                let Some(queued) = self.ready_queue.pop_front() else {
                    return Ok(());
                };
                state.record_job_starting(&queued.job_name);
                queued
            };

            self.spawn_job_execution(queued).await;
        }
    }

    async fn spawn_job_execution(&self, queued: QueuedJob) {
        let QueuedJob {
            job_name,
            job,
            trigger_source,
            execution_id,
        } = queued;
        let executor = Arc::clone(&self.executor);
        let state = Arc::clone(&self.state);
        let event_tx = self.event_tx.clone();
        let db = self.db.clone();
        let message_tx = self.message_tx.clone();
        #[cfg(feature = "web")]
        let config = Arc::clone(&self.config);

        let config_lock = self.config.read().await;
        let print_output = job
            .print_output
            .unwrap_or(config_lock.settings.print_output);
        let timezone = config_lock.settings.effective_timezone();
        let failure_hook = config_lock.settings.failure_hook.clone();
        drop(config_lock);

        tokio::spawn(async move {
            let mut execution = JobExecution::new(job_name.clone(), trigger_source);
            execution.id = execution_id;

            state
                .write()
                .await
                .record_job_start(&job_name, execution_id);

            let _ = event_tx.send(SchedulerEvent::JobStarting {
                job_name: job_name.clone(),
                execution_id,
            });

            info!(
                job_name = &*job_name,
                trigger = trigger_source,
                status = "starting",
                execution_id = &*execution_id.to_string();
                ""
            );

            let (final_result, attempt, duration) =
                execute_with_retries(&executor, &state, &event_tx, &execution, &job).await;

            execution.attempt = attempt;

            #[cfg(feature = "web")]
            let (job_history_size, max_history_size) = {
                let settings = &config.read().await.settings;
                (settings.job_history_size, settings.max_history_size)
            };
            #[cfg(not(feature = "web"))]
            let (job_history_size, max_history_size) = (0, 0);
            let persist_history = max_history_size > 0;

            let failure = finish_execution(
                &mut execution,
                final_result,
                duration,
                print_output,
                persist_history,
            );
            let next_run = job.next_run(timezone).map(|t| t.with_timezone(&Utc));
            let status = execution.status.clone();
            if let (Some(path), Some((failure_kind, output))) = (failure_hook, failure) {
                failure_hook::run(
                    path,
                    failure_hook::FailureHookMessage {
                        event: "job.failed",
                        job_name: job_name.clone(),
                        trigger: trigger_source,
                        ended_at: execution
                            .ended_at
                            .expect("completed executions have an end time"),
                        attempt,
                        error: failure_kind,
                        output,
                    },
                );
            }

            let success = matches!(status, JobStatus::Success);

            if let Some(db) = db {
                if let Err(e) = db.save(execution, job_history_size, max_history_size).await {
                    error!(job_name = &*job_name, status = "db save failed", error = &*e.to_string(); "");
                }
            }

            state
                .write()
                .await
                .record_job_completion(&job_name, execution_id, status, next_run);

            let _ = event_tx.send(SchedulerEvent::JobCompleted {
                job_name,
                execution_id,
                success,
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "A job measured by the Linux monotonic clock fits in u64 milliseconds"
                )]
                duration: duration.as_millis() as u64,
            });

            let _ = message_tx.send(SchedulerMessage::JobCompleted).await;
        });
    }

    /// Trigger a job immediately
    pub(super) async fn trigger_job(&mut self, job_name: &str) -> crate::error::Result<uuid::Uuid> {
        self.trigger_job_with_source(job_name, "manual").await
    }

    /// Trigger a job immediately with explicit source
    pub(super) async fn trigger_job_with_source(
        &mut self,
        job_name: &str,
        source: &'static str,
    ) -> crate::error::Result<uuid::Uuid> {
        if self.restore_status.borrow().phase != PackageRestorePhase::Ready {
            return Err(Error::Scheduler(
                "package restoration is not ready".to_string(),
            ));
        }

        let config = self.config.read().await;
        let job = config
            .get_job(job_name)
            .ok_or_else(|| Error::job_not_found(job_name))?
            .clone();
        drop(config);

        match self.dispatch_job(job_name.to_string(), job, source).await? {
            DispatchResult::Accepted(execution_id) => Ok(execution_id),
            DispatchResult::Skipped => Err(Error::Scheduler(format!(
                "Job '{job_name}' is already queued or running"
            ))),
        }
    }
}

fn finish_execution(
    execution: &mut JobExecution,
    result: Result<crate::executor::ExecutionResult>,
    duration: Duration,
    print_output: bool,
    persist_history: bool,
) -> Option<(&'static str, Option<String>)> {
    match result {
        Ok(result) => {
            let crate::executor::ExecutionResult { exit_code, output } = result;
            if print_output {
                for line in output.lines() {
                    info!(job_name = execution.job_name.as_str(), status = "output", output = line; "");
                }
            }
            if exit_code == 0 {
                execution.complete_success(exit_code, persist_history.then_some(output));
                info!(job_name = execution.job_name.as_str(), trigger = execution.trigger.as_str(), status = "success", duration = &*format!("{}ms", duration.as_millis()); "");
                None
            } else {
                execution.complete_failed(
                    format!("Exit code: {exit_code}"),
                    Some(exit_code),
                    persist_history.then(|| output.clone()),
                );
                warn!(job_name = execution.job_name.as_str(), trigger = execution.trigger.as_str(), status = "failed", exit_code = exit_code; "");
                Some(("exit_code", (!output.is_empty()).then_some(output)))
            }
        }
        Err(Error::JobTimeout { .. }) => {
            execution.complete_timeout();
            warn!(job_name = execution.job_name.as_str(), trigger = execution.trigger.as_str(), status = "timeout"; "");
            Some(("timeout", None))
        }
        Err(error) => {
            let message = error.to_string();
            execution.complete_failed(message.clone(), None, None);
            error!(job_name = execution.job_name.as_str(), trigger = execution.trigger.as_str(), status = "error", error = &*message; "");
            Some(("execution_error", None))
        }
    }
}

async fn execute_with_retries(
    executor: &crate::JobExecutor,
    state: &Arc<tokio::sync::RwLock<super::SchedulerState>>,
    event_tx: &tokio::sync::broadcast::Sender<SchedulerEvent>,
    execution: &JobExecution,
    job: &Job,
) -> (Result<crate::executor::ExecutionResult>, u32, Duration) {
    let execution_id = execution.id;
    let job_name = execution.job_name.as_str();
    let trigger_source = execution.trigger.as_str();
    let (live_output_tx, mut live_output_rx) = tokio::sync::watch::channel(String::new());
    let output_state = Arc::clone(state);
    let output_events = event_tx.clone();
    let output_job_name = job_name.to_owned();
    let output_task = tokio::spawn(async move {
        while live_output_rx.changed().await.is_ok() {
            let output = live_output_rx.borrow_and_update().clone();
            let update = output_state.write().await.update_live_output(
                &output_job_name,
                execution_id,
                output.clone(),
            );
            if let Some(sequence) = update {
                let _ = output_events.send(SchedulerEvent::JobOutput {
                    job_name: output_job_name.clone(),
                    execution_id,
                    sequence,
                    output,
                });
            }
        }
    });

    let started = Instant::now();
    let retry_policy = job.retry_policy();
    let mut attempt = 1;
    let final_result = loop {
        let result = executor
            .execute_with_live_output(job_name, job, Some(live_output_tx.clone()))
            .await;
        let should_retry = !matches!(&result, Ok(result) if result.exit_code == 0)
            && retry_policy.is_enabled()
            && attempt <= retry_policy.max_attempts;

        if should_retry {
            warn!(
                job_name = job_name,
                trigger = trigger_source,
                status = "retrying",
                attempt = attempt,
                delay = retry_policy.delay_seconds;
                ""
            );
            attempt += 1;
            tokio::time::sleep(Duration::from_secs(retry_policy.delay_seconds)).await;
            continue;
        }

        break result;
    };
    drop(live_output_tx);
    let _ = output_task.await;

    (final_result, attempt, started.elapsed())
}
