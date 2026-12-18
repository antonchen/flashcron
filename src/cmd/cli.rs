use anyhow::{bail, Result};
use flashcron::ipc::{self, IpcRequest, IpcResponse, StatusPayload};
use flashcron::Config;
use std::path::Path;
use uuid::Uuid;

/// Validate configuration
#[allow(
    clippy::unnecessary_wraps,
    reason = "Matches the CLI command dispatcher while invalid configurations exit directly"
)]
pub fn validate_config(
    config_path: &Path,
    take_config: impl FnOnce() -> flashcron::Result<Config>,
) -> Result<()> {
    println!("Validating configuration: {}", config_path.display());
    match take_config() {
        Ok(config) => {
            println!("✓ Configuration is valid");

            #[cfg(feature = "web")]
            {
                if config.settings.job_history_size > config.settings.max_history_size {
                    println!(
                        "! Warning: job_history_size ({}) is greater than max_history_size ({})",
                        config.settings.job_history_size, config.settings.max_history_size
                    );
                    println!("  Individual job history will be limited by the global maximum.");
                }
            }

            println!(
                "  Jobs: {} total, {} enabled",
                config.jobs.len(),
                config.enabled_jobs().count()
            );

            for (name, job) in &config.jobs {
                let status = if job.enabled { "enabled" } else { "disabled" };
                println!("  - {} [{}]: {}", name, status, job.schedule);
            }

            Ok(())
        }
        Err(e) => {
            println!("✗ Configuration is invalid:");
            println!("  {e}");
            std::process::exit(1);
        }
    }
}

/// List configured jobs
pub async fn list_jobs(
    loaded: flashcron::Result<Config>,
    enabled_only: bool,
    format: &str,
) -> Result<()> {
    let config = loaded?;
    #[cfg(feature = "web")]
    let config = load_web_cli_config(config).await?;
    let tz = config.settings.effective_timezone();

    let jobs: Vec<_> = if enabled_only {
        config.enabled_jobs().collect()
    } else {
        config.jobs.iter().collect()
    };

    if format == "json" {
        let output: Vec<_> = jobs
            .iter()
            .map(|(name, job)| {
                serde_json::json!({
                    "name": name,
                    "schedule": job.schedule,
                    "command": job.command,
                    "enabled": job.enabled,
                    "description": job.description,
                    "next_run": job.next_run(tz).map(|t| t.to_rfc3339()),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!(
            "{:<20} {:<20} {:<10} NEXT RUN ({})",
            "NAME", "SCHEDULE", "STATUS", tz
        );
        println!("{}", "-".repeat(75));

        for (name, job) in jobs {
            let status = if job.enabled { "enabled" } else { "disabled" };
            let next_run = job.next_run(tz).map_or_else(
                || "-".to_string(),
                |t| t.format("%Y-%m-%d %H:%M:%S").to_string(),
            );

            println!(
                "{:<20} {:<20} {:<10} {}",
                name, job.schedule, status, next_run
            );
        }
    }

    Ok(())
}

/// Trigger a job immediately
pub async fn trigger_job(job_name: &str) -> Result<()> {
    match ipc::send_request(&IpcRequest::Trigger {
        job_name: job_name.to_string(),
    })
    .await?
    {
        IpcResponse::Triggered { execution_id } => {
            println!("Triggered job '{job_name}' ({execution_id})");
            Ok(())
        }
        IpcResponse::Error { message } => bail!("{message}"),
        _ => bail!("Unexpected IPC response"),
    }
}

/// Generate default configuration
pub fn init_config(output: &Path, force: bool) -> Result<()> {
    if output.exists() && !force {
        bail!(
            "File {} already exists. Use --force to overwrite.",
            output.display()
        );
    }

    let default_config = Config::default_config();
    std::fs::write(output, default_config)?;

    println!("✓ Created configuration file: {}", output.display());
    println!("\nEdit the file to configure your jobs, then run:");
    let path = output.display().to_string().replace('\'', "'\\''");
    println!("  flashcron run -c '{path}'");

    Ok(())
}

pub async fn stop_daemon() -> Result<()> {
    match ipc::send_request(&IpcRequest::Stop).await? {
        IpcResponse::Stopped => {
            println!("Shutdown signal sent.");
            Ok(())
        }
        IpcResponse::Error { message } => bail!("{message}"),
        _ => bail!("Unexpected IPC response"),
    }
}

/// Show daemon status
pub async fn show_status() -> Result<()> {
    match ipc::send_request(&IpcRequest::Status).await? {
        IpcResponse::Status(StatusPayload {
            config_path: daemon_config_path,
            state,
        }) => {
            println!("Config: {daemon_config_path}");
            println!("Socket: {}", ipc::default_socket_path().display());
            println!("Running: {}", state.is_running);
            println!("Queue: {}", state.queue_len);
            println!(
                "Jobs: {} total, {} enabled",
                state.total_jobs, state.enabled_jobs
            );
            println!(
                "Executions: {} total, {} failures",
                state.total_executions, state.total_failures
            );
            println!("Started: {}", state.started_at);
            println!("Current: {}", state.current_time);
            println!();
            println!(
                "{:<20} {:<10} {:<10} {:<20}",
                "NAME", "STATE", "STATUS", "NEXT RUN"
            );
            println!("{}", "-".repeat(75));
            for job in state.jobs.values() {
                let last_status = job
                    .last_status
                    .as_ref()
                    .map_or_else(|| "-".to_string(), ToString::to_string);
                let next_run = job.next_run.map_or_else(
                    || "-".to_string(),
                    |time| time.format("%Y-%m-%d %H:%M:%S").to_string(),
                );
                println!(
                    "{:<20} {:<10} {:<10} {}",
                    job.name,
                    format!("{:?}", job.run_state).to_lowercase(),
                    last_status,
                    next_run
                );
            }
            Ok(())
        }
        IpcResponse::Error { message } => bail!("{message}"),
        _ => bail!("Unexpected IPC response"),
    }
}

/// Show upcoming schedule
pub async fn show_schedule(loaded: flashcron::Result<Config>, count: usize) -> Result<()> {
    let config = loaded?;
    #[cfg(feature = "web")]
    let config = load_web_cli_config(config).await?;
    let tz = config.settings.effective_timezone();

    println!("Next {count} scheduled runs (Timezone: {tz}):");
    println!("{:<25} JOB", "TIME");
    println!("{}", "-".repeat(50));

    let mut runs = Vec::new();
    for (name, job) in config.enabled_jobs() {
        let Ok(schedule) = job.parse_schedule() else {
            continue;
        };
        runs.extend(schedule.upcoming(tz).take(count).map(|time| (time, name)));
    }
    runs.sort_by_key(|(time, _)| *time);

    // Show top N
    for (time, name) in runs.into_iter().take(count) {
        println!("{:<25} {}", time.format("%Y-%m-%d %H:%M:%S"), name);
    }

    Ok(())
}

#[cfg(feature = "web")]
async fn load_web_cli_config(mut config: Config) -> Result<Config> {
    if Path::new(&config.settings.sql_file).exists() {
        let db = flashcron::db::DatabaseManager::init(&config.settings.sql_file).await?;
        config.jobs = super::load_stored_jobs(&db, None).await?;
    }
    Ok(config)
}

pub async fn show_history(
    job_name: Option<String>,
    limit: usize,
    id: Option<String>,
) -> Result<()> {
    if let Some(exec_id) = id {
        let execution_id = Uuid::parse_str(&exec_id)?;
        match ipc::send_request(&IpcRequest::HistoryGet { execution_id }).await? {
            IpcResponse::HistoryEntry {
                execution: Some(exec),
            } => {
                println!("Job: {}", exec.job_name);
                println!("ID: {}", exec.id);
                let status_str = match exec.status {
                    flashcron::config::JobStatus::Success => "Success".to_string(),
                    flashcron::config::JobStatus::Failed { ref error } => {
                        format!("Failed: {error}")
                    }
                    flashcron::config::JobStatus::Timeout => "Timeout".to_string(),
                    _ => "Unknown".to_string(),
                };
                println!("Status: {status_str}");
                println!("Start Time: {}", exec.started_at);
                if let Some(end) = exec.ended_at {
                    println!("End Time: {end}");
                    let ms = (end - exec.started_at).num_milliseconds();
                    if ms < 1000 {
                        println!("Duration: {ms}ms");
                    } else {
                        #[allow(
                            clippy::cast_precision_loss,
                            reason = "Only used to display elapsed seconds to two decimal places"
                        )]
                        let seconds = ms as f64 / 1000.0;
                        println!("Duration: {seconds:.2}s");
                    }
                }

                println!("\n--- OUTPUT ---");
                match exec.output.as_deref() {
                    Some(output) if !output.trim().is_empty() => println!("{}", output.trim()),
                    _ => println!("(No output)"),
                }
            }
            IpcResponse::HistoryEntry { execution: None } => {
                println!("Execution ID {exec_id} not found.");
            }
            IpcResponse::Error { message } => bail!("{message}"),
            _ => bail!("Unexpected IPC response"),
        }
    } else {
        match ipc::send_request(&IpcRequest::HistoryList { job_name, limit }).await? {
            IpcResponse::HistoryEntries { history } => {
                if history.is_empty() {
                    println!("No history found.");
                    return Ok(());
                }

                println!(
                    "{:<36} | {:<20} | {:<10} | {:<25}",
                    "Execution ID", "Job Name", "Status", "Start Time"
                );
                println!("{:-<36}-+-{:-<20}-+-{:-<10}-+-{:-<25}", "", "", "", "");

                for exec in history {
                    let status_str = match exec.status {
                        flashcron::config::JobStatus::Success => "Success",
                        flashcron::config::JobStatus::Failed { .. } => "Failed",
                        flashcron::config::JobStatus::Timeout => "Timeout",
                        _ => "Unknown",
                    };
                    println!(
                        "{:<36} | {:<20} | {:<10} | {}",
                        exec.id,
                        exec.job_name.chars().take(20).collect::<String>(),
                        status_str,
                        exec.started_at.format("%Y-%m-%d %H:%M:%S")
                    );
                }
            }
            IpcResponse::Error { message } => bail!("{message}"),
            _ => bail!("Unexpected IPC response"),
        }
    }
    Ok(())
}
