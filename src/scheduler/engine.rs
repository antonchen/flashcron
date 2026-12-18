//! Main scheduler engine

#[path = "dispatch.rs"]
mod dispatch;
#[path = "lifecycle.rs"]
mod lifecycle;
#[path = "reload.rs"]
mod reload;
use crate::config::{Config, Job};
use crate::db::DatabaseManager;
use crate::error::{Error, Result};
use crate::executor::JobExecutor;
use crate::ipc::PackageRestoreStatus;
use crate::scheduler::state::SchedulerState;
use crate::scheduler::{JobTrigger, SchedulerEvent, SchedulerMessage};

use log::{debug, error, warn};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, RwLock};
use tokio::time::{self, Duration};
use uuid::Uuid;

/// Wrapper for job triggers in the priority queue (min-heap by time)
#[derive(Debug, Clone)]
struct TimedTrigger {
    trigger: JobTrigger,
}

impl PartialEq for TimedTrigger {
    fn eq(&self, other: &Self) -> bool {
        self.trigger.scheduled_at == other.trigger.scheduled_at
    }
}

impl Eq for TimedTrigger {}

impl PartialOrd for TimedTrigger {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TimedTrigger {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse ordering for min-heap behavior
        other.trigger.scheduled_at.cmp(&self.trigger.scheduled_at)
    }
}

#[derive(Debug, Clone)]
struct QueuedJob {
    execution_id: Uuid,
    job_name: String,
    job: Job,
    trigger_source: &'static str,
}

enum DispatchResult {
    Accepted(Uuid),
    Skipped,
}

/// The main scheduler
pub struct Scheduler {
    /// Configuration
    config: Arc<RwLock<Config>>,
    /// Config file path for reloading
    config_path: PathBuf,
    /// Scheduler state
    pub(crate) state: Arc<RwLock<SchedulerState>>,
    /// Job executor
    executor: Arc<JobExecutor>,
    /// Message receiver
    message_rx: mpsc::Receiver<SchedulerMessage>,
    /// Message sender
    message_tx: mpsc::Sender<SchedulerMessage>,
    /// Event broadcaster
    event_tx: broadcast::Sender<SchedulerEvent>,
    /// Priority queue of upcoming triggers
    trigger_queue: BinaryHeap<TimedTrigger>,
    /// Jobs waiting for a free execution slot
    ready_queue: VecDeque<QueuedJob>,
    /// Database manager
    db: Option<DatabaseManager>,
    /// Shutdown flag
    shutdown: bool,
    /// Package restoration state; scheduled work remains gated until ready.
    restore_status: tokio::sync::watch::Receiver<PackageRestoreStatus>,
}

impl Scheduler {
    /// Create a new scheduler
    #[must_use]
    pub fn new(
        config: Config,
        config_path: PathBuf,
        db: Option<DatabaseManager>,
    ) -> (Self, SchedulerHandle) {
        let (_, restore_status) = tokio::sync::watch::channel(PackageRestoreStatus::ready());
        Self::new_with_restore_status(config, config_path, db, restore_status)
    }

    /// Create a scheduler that waits for dependency restoration before dispatch.
    #[must_use]
    pub fn new_with_restore_status(
        config: Config,
        config_path: PathBuf,
        db: Option<DatabaseManager>,
        restore_status: tokio::sync::watch::Receiver<PackageRestoreStatus>,
    ) -> (Self, SchedulerHandle) {
        let (message_tx, message_rx) = mpsc::channel(100);
        let (event_tx, _) = broadcast::channel(100);

        let executor = Arc::new(JobExecutor::new(
            config.settings.shell.clone(),
            config.settings.shell_args.clone(),
            config.settings.working_dir.clone(),
        ));

        let scheduler = Self {
            config: Arc::new(RwLock::new(config)),
            config_path,
            state: Arc::new(RwLock::new(SchedulerState::new())),
            executor,
            message_rx,
            message_tx: message_tx.clone(),
            event_tx: event_tx.clone(),
            trigger_queue: BinaryHeap::new(),
            ready_queue: VecDeque::new(),
            db,
            shutdown: false,
            restore_status,
        };

        let handle = SchedulerHandle {
            message_tx,
            event_tx,
        };

        (scheduler, handle)
    }

    /// Get the scheduler state reference
    #[must_use]
    pub fn get_state(&self) -> Arc<RwLock<SchedulerState>> {
        self.state.clone()
    }

    /// Get the configuration reference
    #[must_use]
    pub fn get_config(&self) -> Arc<RwLock<Config>> {
        self.config.clone()
    }

    /// Main scheduler loop
    ///
    /// # Errors
    /// Returns an error if the restore channel closes prematurely or dispatch fails.
    pub async fn run(mut self) -> Result<()> {
        self.initialize().await?;

        // Emit started event
        let _ = self.event_tx.send(SchedulerEvent::Started);

        self.wait_for_restore().await?;

        debug!(status = "scheduler started"; "");

        let mut maintenance_interval = time::interval(Duration::from_secs(24 * 3600));

        loop {
            if self.shutdown {
                break;
            }

            // Calculate sleep duration until next trigger
            let sleep_duration = self.calculate_sleep_duration();

            tokio::select! {
                // Wait for next trigger or message
                () = time::sleep(sleep_duration) => {
                    self.process_due_triggers().await?;
                }

                // Periodic maintenance
                _ = maintenance_interval.tick() => {
                    #[cfg(feature = "web")]
                    if let Some(ref db) = self.db {
                        let config = self.config.read().await;
                        let active_jobs = config.jobs.keys().cloned().collect();
                        let job_size = config.settings.job_history_size;
                        let max_size = config.settings.max_history_size;
                        drop(config);
                        if let Err(e) = db.cleanup(active_jobs, job_size, max_size).await {
                            warn!(status = "db cleanup failed", error = &*e.to_string(); "");
                        }
                    }
                }

                // Handle incoming messages
                Some(msg) = self.message_rx.recv() => {
                    if self.handle_message(msg).await? {
                        break;
                    }
                }
            }

            if self.shutdown {
                break;
            }
        }

        let shutdown_timeout = self.config.read().await.settings.shutdown_timeout;

        debug!(status = "scheduler stopping"; "");

        lifecycle::wait_for_jobs(&self.state, shutdown_timeout).await;

        debug!(status = "scheduler stopped"; "");
        let _ = self.event_tx.send(SchedulerEvent::Stopped);

        Ok(())
    }

    /// Handle incoming messages
    async fn handle_message(&mut self, msg: SchedulerMessage) -> Result<bool> {
        match msg {
            SchedulerMessage::TriggerJob {
                job_name,
                response_tx,
            } => {
                let result = self.trigger_job(&job_name).await;
                if let Err(e) = &result {
                    let err_str = e.to_string();
                    warn!(job_name = &*job_name, status = "trigger failed", error = &*err_str; "");
                }
                let _ = response_tx.send(result);
            }
            SchedulerMessage::AddOrUpdateJob {
                job_name,
                job,
                update,
                rename_from,
                response_tx,
            } => {
                let result = self
                    .add_or_update_job(job_name, *job, update, rename_from)
                    .await;
                let _ = response_tx.send(result);
            }
            SchedulerMessage::RemoveJob {
                job_name,
                response_tx,
            } => {
                let _ = response_tx.send(self.remove_job(&job_name).await);
            }
            #[cfg(feature = "web")]
            SchedulerMessage::SetFailureHook { path, response_tx } => {
                let _ = response_tx.send(self.set_failure_hook(path).await);
            }
            SchedulerMessage::ReloadConfig => {
                if let Err(e) = self.reload_config().await {
                    let err_str = e.to_string();
                    error!(status = "reload failed", error = &*err_str; "");
                }
            }
            SchedulerMessage::GetStatus { response_tx } => {
                let mut state = self.state.read().await.clone();
                state.update_time();
                let _ = response_tx.send(state);
            }
            SchedulerMessage::JobCompleted => {
                self.start_queued_jobs().await?;
            }
            SchedulerMessage::Shutdown => {
                debug!(status = "shutdown requested"; "");
                self.shutdown = true;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Handle for communicating with the scheduler
#[derive(Clone)]
pub struct SchedulerHandle {
    message_tx: mpsc::Sender<SchedulerMessage>,
    event_tx: broadcast::Sender<SchedulerEvent>,
}

impl SchedulerHandle {
    /// Send a message to the scheduler
    ///
    /// # Errors
    /// Returns an error if the scheduler has stopped receiving messages.
    pub async fn send(&self, msg: SchedulerMessage) -> Result<()> {
        self.message_tx
            .send(msg)
            .await
            .map_err(|_| Error::ChannelSend)
    }

    /// Trigger a job immediately
    ///
    /// # Errors
    /// Returns an error if the scheduler is unavailable or rejects the trigger.
    pub async fn trigger_job(&self, job_name: impl Into<String>) -> Result<uuid::Uuid> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.send(SchedulerMessage::TriggerJob {
            job_name: job_name.into(),
            response_tx: tx,
        })
        .await?;
        rx.await.map_err(|_| Error::ChannelSend)?
    }

    /// Submit a job definition and report whether it changed the database.
    ///
    /// # Errors
    /// Returns an error if validation, persistence, or scheduler communication fails.
    pub async fn add_or_update_job(
        &self,
        job_name: String,
        job: Job,
        update: bool,
        rename_from: Option<String>,
    ) -> Result<bool> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.send(SchedulerMessage::AddOrUpdateJob {
            job_name,
            job: Box::new(job),
            update,
            rename_from,
            response_tx: tx,
        })
        .await?;
        rx.await.map_err(|_| Error::ChannelSend)?
    }

    /// Ask the scheduler to remove a job and wait for its decision.
    ///
    /// # Errors
    /// Returns an error if the job is missing, busy, or cannot be removed, or communication fails.
    pub async fn remove_job(&self, job_name: String) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.send(SchedulerMessage::RemoveJob {
            job_name,
            response_tx: tx,
        })
        .await?;
        rx.await.map_err(|_| Error::ChannelSend)?
    }

    #[cfg(feature = "web")]
    /// Persist and activate the failure hook path.
    ///
    /// # Errors
    /// Returns an error if the configuration cannot be updated or the scheduler is unavailable.
    pub async fn set_failure_hook(&self, path: Option<PathBuf>) -> Result<()> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.send(SchedulerMessage::SetFailureHook { path, response_tx })
            .await?;
        response_rx.await.map_err(|_| Error::ChannelSend)?
    }

    /// Reload configuration
    ///
    /// # Errors
    /// Returns an error if the reload request cannot be queued.
    pub async fn reload_config(&self) -> Result<()> {
        self.send(SchedulerMessage::ReloadConfig).await
    }

    /// Get scheduler status
    ///
    /// # Errors
    /// Returns an error if the scheduler cannot receive or answer the request.
    pub async fn get_status(&self) -> Result<SchedulerState> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.send(SchedulerMessage::GetStatus { response_tx: tx })
            .await?;
        rx.await.map_err(|_| Error::ChannelSend)
    }

    /// Request shutdown
    ///
    /// # Errors
    /// Returns an error if the shutdown request cannot be queued.
    pub async fn shutdown(&self) -> Result<()> {
        self.send(SchedulerMessage::Shutdown).await
    }

    /// Subscribe to scheduler events
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<SchedulerEvent> {
        self.event_tx.subscribe()
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
