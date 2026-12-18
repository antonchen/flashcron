use super::{Config, Error, Job, JobTrigger, Result, Scheduler, SchedulerEvent, TimedTrigger};
use crate::scheduler::{JobRunState, ScheduledJob};
use chrono::Utc;
use log::{debug, info};
#[cfg(feature = "web")]
use std::path::PathBuf;

impl Scheduler {
    pub(super) async fn add_or_update_job(
        &mut self,
        job_name: String,
        mut job: Job,
        update: bool,
        rename_from: Option<String>,
    ) -> Result<bool> {
        job.prepare_for_save(&job_name)?;
        if let Some(old_name) = rename_from.as_ref() {
            let state = self.state.read().await;
            let old = state
                .jobs
                .get(old_name)
                .ok_or_else(|| Error::job_not_found(old_name))?;
            if old.is_in_flight() {
                return Err(Error::Scheduler(
                    "Wait for the job to finish before renaming it.".into(),
                ));
            }
            if state.jobs.contains_key(&job_name) {
                return Err(Error::Scheduler(
                    "A job with this name already exists.".into(),
                ));
            }
        }
        #[cfg(feature = "web")]
        if let Some(db) = &self.db {
            let saved = if let Some(old_name) = rename_from.as_ref() {
                db.rename_job(old_name.clone(), job_name.clone(), job.clone())
                    .await?
            } else {
                db.store_job(job_name.clone(), job.clone(), update).await?
            };
            if !saved {
                return Ok(false);
            }
        }
        if let Some(old_name) = rename_from {
            self.trigger_queue
                .retain(|timed| timed.trigger.job_name != old_name);
            self.config.write().await.jobs.remove(&old_name);
            let mut state = self.state.write().await;
            if let Some(mut previous) = state.jobs.remove(&old_name) {
                previous.name.clone_from(&job_name);
                state.jobs.insert(job_name.clone(), previous);
            }
        }
        #[cfg(not(feature = "web"))]
        let _ = update;

        let timezone = self.config.read().await.settings.effective_timezone();
        let next_run = job
            .enabled
            .then(|| job.next_run(timezone).map(|time| time.with_timezone(&Utc)))
            .flatten();

        self.trigger_queue
            .retain(|timed| timed.trigger.job_name != job_name);
        if let Some(next) = next_run {
            self.trigger_queue.push(TimedTrigger {
                trigger: JobTrigger::new(job_name.clone(), next),
            });
        }
        let mut state = self.state.write().await;
        if let Some(previous) = state.jobs.remove(&job_name) {
            state.total_jobs -= 1;
            if previous.enabled {
                state.enabled_jobs -= 1;
            }
            if matches!(previous.run_state, JobRunState::Queued) {
                state.queue_len = state.queue_len.saturating_sub(1);
            }
            let mut scheduled =
                ScheduledJob::new(job_name.clone(), job.schedule.clone(), job.enabled)
                    .with_next_run(next_run);
            scheduled.run_state = previous.run_state;
            scheduled.current_execution_id = previous.current_execution_id;
            scheduled.output_sequence = previous.output_sequence;
            scheduled.live_output = previous.live_output;
            scheduled.last_run = previous.last_run;
            scheduled.last_status = previous.last_status;
            if matches!(scheduled.run_state, JobRunState::Queued) {
                state.queue_len += 1;
            }
            state.add_job(scheduled);
        } else {
            state.add_job(
                ScheduledJob::new(job_name.clone(), job.schedule.clone(), job.enabled)
                    .with_next_run(next_run),
            );
        }
        drop(state);

        self.config.write().await.jobs.insert(job_name, job);
        Ok(true)
    }

    pub(super) async fn remove_job(&mut self, job_name: &str) -> Result<()> {
        let current = self.state.read().await.jobs.get(job_name).cloned();
        let Some(current) = current else {
            return Err(Error::JobNotFound {
                job_name: job_name.to_owned(),
            });
        };
        if matches!(
            current.run_state,
            JobRunState::Starting | JobRunState::Running
        ) {
            return Err(Error::Scheduler(format!("Job '{job_name}' is running")));
        }
        #[cfg(feature = "web")]
        if let Some(db) = &self.db {
            if !db.delete_job(job_name).await? {
                return Err(Error::JobNotFound {
                    job_name: job_name.to_owned(),
                });
            }
        }
        self.trigger_queue
            .retain(|timed| timed.trigger.job_name != job_name);
        self.ready_queue
            .retain(|queued| queued.job_name != job_name);
        self.config.write().await.jobs.remove(job_name);
        let mut state = self.state.write().await;
        state.jobs.remove(job_name);
        state.total_jobs = state.total_jobs.saturating_sub(1);
        if current.enabled {
            state.enabled_jobs = state.enabled_jobs.saturating_sub(1);
        }
        if matches!(current.run_state, JobRunState::Queued) {
            state.queue_len = state.queue_len.saturating_sub(1);
        }
        Ok(())
    }

    /// Reload configuration from file
    pub(super) async fn reload_config(&mut self) -> Result<()> {
        debug!(status = "reloading configuration"; "");

        #[allow(unused_mut)]
        let mut new_config = {
            #[cfg(feature = "web")]
            {
                Config::from_file_settings(&self.config_path)?
            }
            #[cfg(not(feature = "web"))]
            {
                Config::from_file(&self.config_path)?
            }
        };

        // Preserve existing api_token if the new config doesn't set one
        #[cfg(feature = "web")]
        {
            let old_config = self.config.read().await;
            new_config.jobs = old_config.jobs.clone();
            if new_config.settings.api_token.is_none() && old_config.settings.api_token.is_some() {
                new_config.settings.api_token = old_config.settings.api_token.clone();
            }
        }

        // Update executor defaults
        self.executor.update_defaults(
            new_config.settings.shell.clone(),
            new_config.settings.shell_args.clone(),
            new_config.settings.working_dir.clone(),
        );

        // Clear and rebuild trigger queue
        self.trigger_queue.clear();
        self.ready_queue
            .retain(|queued| new_config.jobs.contains_key(&queued.job_name));

        let mut state = self.state.write().await;

        // Keep track of previous job states
        let mut old_jobs = std::mem::take(&mut state.jobs);

        // Reset job info
        state.total_jobs = 0;
        state.enabled_jobs = 0;
        state.queue_len = 0;

        // Add jobs from new config
        let tz = new_config.settings.effective_timezone();
        for (name, job) in &new_config.jobs {
            let next_run = if job.enabled {
                job.next_run(tz)
                    .map(|t: chrono::DateTime<chrono_tz::Tz>| t.with_timezone(&Utc))
            } else {
                None
            };
            let mut scheduled_job =
                ScheduledJob::new(name.clone(), job.schedule.clone(), job.enabled)
                    .with_next_run(next_run);

            // Preserve previous state
            if let Some(old_job) = old_jobs.remove(name) {
                scheduled_job.run_state = old_job.run_state;
                scheduled_job.current_execution_id = old_job.current_execution_id;
                scheduled_job.output_sequence = old_job.output_sequence;
                scheduled_job.live_output = old_job.live_output;
                scheduled_job.last_run = old_job.last_run;
                scheduled_job.last_status = old_job.last_status;
            }

            if matches!(scheduled_job.run_state, JobRunState::Queued) {
                state.queue_len += 1;
            }

            state.add_job(scheduled_job);

            if job.enabled {
                if let Some(next) = next_run {
                    self.trigger_queue.push(TimedTrigger {
                        trigger: JobTrigger::new(name.clone(), next),
                    });
                }
            }
        }

        let job_count = state.enabled_jobs;
        drop(state);

        *self.config.write().await = new_config;
        self.start_queued_jobs().await?;

        info!(
            status = "config reloaded",
            file = self.config_path.to_string_lossy().as_ref(),
            enabled = job_count as u64;
            ""
        );
        let _ = self
            .event_tx
            .send(SchedulerEvent::ConfigReloaded { job_count });

        Ok(())
    }

    #[cfg(feature = "web")]
    pub(super) async fn set_failure_hook(&mut self, path: Option<PathBuf>) -> Result<()> {
        let content = tokio::fs::read_to_string(&self.config_path).await?;
        let mut document = content
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| Error::config(format!("Failed to parse config: {error}")))?;

        if let Some(path) = path.as_ref() {
            let path = path
                .to_str()
                .ok_or_else(|| Error::config("Failure hook path must be valid UTF-8"))?;
            if !document["settings"].is_table() {
                document["settings"] = toml_edit::table();
            }
            document["settings"]["failure_hook"] = toml_edit::value(path);
        } else if let Some(settings) = document["settings"].as_table_mut() {
            settings.remove("failure_hook");
        }

        tokio::fs::write(&self.config_path, document.to_string()).await?;
        self.config.write().await.settings.failure_hook = path;
        Ok(())
    }
}
