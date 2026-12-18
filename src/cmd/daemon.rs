use anyhow::{bail, Context, Result};
use flashcron::ipc::{self, IpcRequest, IpcResponse, PackageRestoreStatus, StatusPayload};
use flashcron::{Config, Scheduler};
#[cfg(feature = "web")]
use log::warn;
use log::{debug, error, info};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
#[cfg(feature = "web")]
use uuid::Uuid;

const INTERNAL_DAEMON_ENV: &str = "FLASHCRON_INTERNAL_DAEMON";

pub async fn run_daemon(
    config_path: PathBuf,
    daemon: bool,
    log_level: Option<&str>,
    json: bool,
    take_config: impl FnOnce() -> flashcron::Result<Config>,
) -> Result<()> {
    if daemon && std::env::var_os(INTERNAL_DAEMON_ENV).is_none() {
        let mut child = spawn_background_process(log_level, json, &config_path)?;
        wait_for_socket_ready(&mut child).await?;
        let socket_path = ipc::default_socket_path();
        info!(
            status = "background ready",
            config = config_path.to_string_lossy().as_ref(),
            socket = socket_path.to_string_lossy().as_ref();
            ""
        );
        return Ok(());
    }

    let runtime = Runtime::initialize(&config_path, take_config).await?;
    run_supervisor(config_path, runtime).await
}

struct Runtime {
    config: Config,
    db: Option<flashcron::db::DatabaseManager>,
    #[cfg(feature = "web")]
    restore_status: tokio::sync::watch::Sender<PackageRestoreStatus>,
    restore_status_rx: tokio::sync::watch::Receiver<PackageRestoreStatus>,
}

struct Services {
    watcher: tokio::task::JoinHandle<()>,
    ipc: tokio::task::JoinHandle<()>,
    signal: tokio::task::JoinHandle<()>,
    #[cfg(feature = "web")]
    api: tokio::task::JoinHandle<()>,
    socket_path: PathBuf,
}

async fn run_supervisor(config_path: PathBuf, runtime: Runtime) -> Result<()> {
    #[cfg(feature = "dep-manager")]
    let db = runtime.db.clone();
    #[cfg(feature = "dep-manager")]
    let restore_tx = runtime.restore_status.clone();
    let (scheduler, services) = runtime.start_services(config_path).await?;
    let scheduler_task = tokio::spawn(scheduler.run());
    #[cfg(feature = "dep-manager")]
    let restore_task = db.map(|db| {
        tokio::spawn(async move {
            if let Err(e) = flashcron::dep_manager::restore_packages(&db, restore_tx).await {
                error!(status = "package restore failed", error = &*e.to_string(); "");
            }
        })
    });
    match scheduler_task.await {
        Ok(Ok(())) => (),
        Ok(Err(e)) => error!(status = "scheduler error", error = &*e.to_string(); ""),
        Err(e) => error!(status = "scheduler task failed", error = &*e.to_string(); ""),
    }
    #[cfg(feature = "dep-manager")]
    if let Some(task) = restore_task {
        task.abort();
    }
    services.shutdown();
    Ok(())
}

impl Runtime {
    async fn initialize(
        config_path: &Path,
        take_config: impl FnOnce() -> flashcron::Result<Config>,
    ) -> Result<Self> {
        info!(
            status = "starting",
            config = config_path.to_string_lossy().as_ref();
            ""
        );

        let config = take_config()
            .with_context(|| format!("Failed to load config from {}", config_path.display()))?;

        #[cfg(feature = "web")]
        let (config, db) = {
            let mut config = config;
            if config.settings.api_token.is_none() {
                let token = Uuid::new_v4().to_string();
                persist_api_token(config_path, &token)?;
                config.settings.api_token = Some(token);
            }

            let db = flashcron::db::DatabaseManager::init(&config.settings.sql_file)
                .await
                .context("Failed to initialize web database")?;
            config.jobs = super::load_stored_jobs(&db, Some("Failed to load web jobs")).await?;
            let active_jobs = config.jobs.keys().cloned().collect();
            if let Err(e) = db
                .cleanup(
                    active_jobs,
                    config.settings.job_history_size,
                    config.settings.max_history_size,
                )
                .await
            {
                warn!(status = "db cleanup failed", error = &*e.to_string(); "");
            }
            (config, Some(db))
        };
        #[cfg(not(feature = "web"))]
        let db = None;

        info!(
            status = "config loaded",
            total = config.jobs.len(),
            enabled = config.enabled_jobs().count();
            ""
        );

        #[cfg(feature = "dep-manager")]
        let initial_restore_status = PackageRestoreStatus::restoring();
        #[cfg(not(feature = "dep-manager"))]
        let initial_restore_status = PackageRestoreStatus::ready();
        #[cfg(feature = "web")]
        let (restore_status, restore_status_rx) =
            tokio::sync::watch::channel(initial_restore_status);
        #[cfg(not(feature = "web"))]
        let (_, restore_status_rx) = tokio::sync::watch::channel(initial_restore_status);
        Ok(Self {
            config,
            db,
            #[cfg(feature = "web")]
            restore_status,
            restore_status_rx,
        })
    }

    async fn start_services(self, config_path: PathBuf) -> Result<(Scheduler, Services)> {
        let Self {
            config,
            db,
            #[cfg(feature = "web")]
            restore_status,
            restore_status_rx,
        } = self;
        let shutdown_timeout = config.settings.shutdown_timeout;
        #[cfg(feature = "web")]
        let api_host = config.settings.api_host.clone();
        #[cfg(feature = "web")]
        let api_port = config.settings.api_port;
        #[cfg(feature = "web")]
        let sql_file = config.settings.sql_file.clone();
        let (socket_path, listener) = ipc::bind_listener(&config.settings).await?;
        info!(
            status = "ipc listening",
            socket = socket_path.to_string_lossy().as_ref();
            ""
        );
        let (scheduler, handle) = Scheduler::new_with_restore_status(
            config,
            config_path.clone(),
            db.clone(),
            restore_status_rx.clone(),
        );

        let ipc_task = {
            let handle = handle.clone();
            let config_path = config_path.clone();
            let db = db.clone();
            let restore_status_rx = restore_status_rx.clone();
            tokio::spawn(async move {
                if let Err(e) =
                    start_ipc_server(listener, handle, config_path, db, restore_status_rx).await
                {
                    error!(status = "ipc server error", error = &*e.to_string(); "");
                }
            })
        };

        #[cfg(feature = "web")]
        let api_task = {
            let api_state = flashcron::web::ApiState {
                config: scheduler.get_config(),
                scheduler_state: scheduler.get_state(),
                handle: handle.clone(),
                db: db.clone(),
                package_db: std::sync::Arc::new(tokio::sync::RwLock::new(db.clone())),
                sql_file,
                restore_status,
                restore_status_rx,
            };
            tokio::spawn(async move {
                if let Err(e) =
                    flashcron::web::start_api_server(api_state, &api_host, api_port).await
                {
                    error!(status = "api server error", error = &*e.to_string(); "");
                }
            })
        };
        let reload_handle = handle.clone();
        let watch_path = config_path;
        let watcher_task = tokio::spawn(async move {
            if let Err(e) = watch_config_file(watch_path, reload_handle).await {
                error!(status = "config watcher error", error = &*e.to_string(); "");
            }
        });

        let signal_task = tokio::spawn(async move {
            if let Err(e) = wait_for_shutdown_signal(shutdown_timeout).await {
                error!(status = "signal handler error", error = &*e.to_string(); "");
            }
            let _ = handle.shutdown().await;
        });

        Ok((
            scheduler,
            Services {
                watcher: watcher_task,
                ipc: ipc_task,
                signal: signal_task,
                #[cfg(feature = "web")]
                api: api_task,
                socket_path,
            },
        ))
    }
}

impl Services {
    fn shutdown(self) {
        self.watcher.abort();
        self.ipc.abort();
        self.signal.abort();
        #[cfg(feature = "web")]
        self.api.abort();
        let _ = std::fs::remove_file(self.socket_path);
        info!(status="stopped"; "");
    }
}

#[cfg(feature = "web")]
fn persist_api_token(config_path: &Path, token: &str) -> Result<()> {
    let content = std::fs::read_to_string(config_path)?;
    let mut document = content
        .parse::<toml_edit::DocumentMut>()
        .context("Failed to parse config for API token persistence")?;
    let settings = document.entry("settings").or_insert(toml_edit::table());
    if !settings.is_table() {
        *settings = toml_edit::table();
    }
    settings["api_token"] = toml_edit::value(token);
    std::fs::write(config_path, document.to_string())
        .context("Failed to persist generated API token")
}

fn spawn_background_process(
    log_level: Option<&str>,
    json: bool,
    config_path: &Path,
) -> Result<std::process::Child> {
    use std::os::unix::process::CommandExt;

    let executable = std::env::current_exe()?;
    let mut command = std::process::Command::new(executable);
    command.env(INTERNAL_DAEMON_ENV, "1");
    command.arg("--config").arg(config_path);
    if let Some(level) = log_level {
        command.arg("--log-level").arg(level);
    }
    if json {
        command.arg("--json");
    }
    command.arg("run");
    command.stdin(Stdio::null());
    // SAFETY: The child only calls setsid before exec, without accessing shared state.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid()
                .map(|_| ())
                .map_err(std::io::Error::other)
        });
    }

    command
        .spawn()
        .with_context(|| "Failed to spawn background daemon")
}

async fn wait_for_socket_ready(child: &mut std::process::Child) -> Result<()> {
    for _ in 0..50 {
        match ipc::send_request(&IpcRequest::Status).await {
            Ok(IpcResponse::Status(_)) => return Ok(()),
            Ok(_) => break,
            Err(_) => {}
        }

        if let Some(status) = child.try_wait()? {
            bail!("Background daemon exited early with status {status}");
        }

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    bail!("Timed out waiting for background daemon to become ready")
}

async fn start_ipc_server(
    listener: UnixListener,
    handle: flashcron::scheduler::SchedulerHandle,
    config_path: PathBuf,
    db: Option<flashcron::db::DatabaseManager>,
    restore_status: tokio::sync::watch::Receiver<PackageRestoreStatus>,
) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let handle = handle.clone();
        let config_path = config_path.clone();
        let db = db.clone();
        let restore_status = restore_status.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_ipc_client(stream, handle, config_path, db, restore_status).await
            {
                error!(status = "ipc client failed", error = &*e.to_string(); "");
            }
        });
    }
}

async fn handle_ipc_client(
    stream: UnixStream,
    handle: flashcron::scheduler::SchedulerHandle,
    config_path: PathBuf,
    db: Option<flashcron::db::DatabaseManager>,
    restore_status: tokio::sync::watch::Receiver<PackageRestoreStatus>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let request: IpcRequest = serde_json::from_str(line.trim_end())?;

    let response = match request {
        IpcRequest::Status => {
            let state = handle.get_status().await?;
            IpcResponse::Status(StatusPayload {
                config_path: config_path.to_string_lossy().into_owned(),
                state,
            })
        }
        IpcRequest::PackageRestoreStatus => {
            let status = restore_status.borrow().snapshot();
            IpcResponse::PackageRestoreStatus(status)
        }
        IpcRequest::Trigger { job_name } => match handle.trigger_job(job_name).await {
            Ok(execution_id) => IpcResponse::Triggered { execution_id },
            Err(e) => IpcResponse::Error {
                message: e.to_string(),
            },
        },
        IpcRequest::Stop => {
            handle.shutdown().await?;
            IpcResponse::Stopped
        }
        IpcRequest::HistoryList { job_name, limit } => {
            let history = match db {
                Some(ref db) => db.list(job_name.as_deref().unwrap_or(""), limit).await?,
                None => Vec::new(),
            };
            IpcResponse::HistoryEntries { history }
        }
        IpcRequest::HistoryGet { execution_id } => {
            let execution = match db {
                Some(ref db) => db.get(execution_id).await?,
                None => None,
            };
            IpcResponse::HistoryEntry { execution }
        }
    };

    let mut payload = serde_json::to_vec(&response)?;
    payload.push(b'\n');
    write_half.write_all(&payload).await?;
    write_half.shutdown().await?;

    Ok(())
}

async fn wait_for_shutdown_signal(timeout_secs: u64) -> Result<()> {
    use tokio::signal::unix::{signal, SignalKind};

    let timeout_str = format!("{timeout_secs}s");
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sighup = signal(SignalKind::hangup())?;

    tokio::select! {
        res = sigterm.recv() => { if res.is_none() { return Ok(()); } info!(status = "shutting down", signal = "SIGTERM", timeout = &*timeout_str; ""); },
        res = sigint.recv() => { if res.is_none() { return Ok(()); } info!(status = "shutting down", signal = "SIGINT", timeout = &*timeout_str; ""); },
        res = sighup.recv() => { if res.is_none() { return Ok(()); } info!(status = "shutting down", signal = "SIGHUP", timeout = &*timeout_str; ""); },
    }

    Ok(())
}

async fn watch_config_file(
    path: PathBuf,
    handle: flashcron::scheduler::SchedulerHandle,
) -> Result<()> {
    use notify::{Config as NotifyConfig, RecommendedWatcher, RecursiveMode, Watcher};
    use std::sync::mpsc;
    use std::time::Duration;

    let (tx, rx) = mpsc::channel();
    let watch_dir = path
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let target_name = path
        .file_name()
        .map(ToOwned::to_owned)
        .ok_or_else(|| anyhow::anyhow!("Config file name is missing"))?;

    let mut watcher = RecommendedWatcher::new(
        move |res| {
            let _ = tx.send(res);
        },
        NotifyConfig::default().with_poll_interval(Duration::from_secs(2)),
    )?;

    watcher.watch(&watch_dir, RecursiveMode::NonRecursive)?;
    info!(
        status = "watching config",
        file = path.to_string_lossy().as_ref();
        ""
    );

    loop {
        match rx.try_recv() {
            Ok(Ok(event)) => {
                let is_target = event
                    .paths
                    .iter()
                    .any(|event_path| event_path.file_name() == Some(target_name.as_os_str()));
                let is_reload_event = matches!(
                    event.kind,
                    notify::EventKind::Any
                        | notify::EventKind::Create(_)
                        | notify::EventKind::Modify(_)
                        | notify::EventKind::Remove(_)
                );
                if is_target && is_reload_event {
                    debug!(
                        status = "config changed",
                        file = path.to_string_lossy().as_ref();
                        ""
                    );
                    while rx.try_recv().is_ok() {}
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    if let Err(e) = handle.reload_config().await {
                        error!(status = "config reload failed", error = &*e.to_string(); "");
                    }
                }
            }
            Ok(Err(e)) => {
                error!(status = "watch error", error = &*format!("{e:?}"); "");
            }
            Err(mpsc::TryRecvError::Empty) => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(mpsc::TryRecvError::Disconnected) => break,
        }
    }

    Ok(())
}

#[cfg(all(test, feature = "web"))]
mod tests {
    use super::persist_api_token;
    use std::fs;

    #[test]
    fn persist_api_token_creates_missing_settings_table() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("flashcron.toml");
        fs::write(&path, "# keep this comment\n").unwrap();

        persist_api_token(&path, "generated-token").unwrap();

        let content = fs::read_to_string(path).unwrap();
        assert!(content.contains("# keep this comment"));
        assert!(content.contains("[settings]"));
        assert!(content.contains("api_token = \"generated-token\""));
    }
}
