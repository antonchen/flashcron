#[path = "cli.rs"]
mod cli;
#[path = "daemon.rs"]
mod daemon;

pub use cli::{
    init_config, list_jobs, show_history, show_schedule, show_status, stop_daemon, trigger_job,
    validate_config,
};
pub use daemon::run_daemon;

#[cfg(feature = "web")]
async fn load_stored_jobs(
    db: &flashcron::db::DatabaseManager,
    read_context: Option<&'static str>,
) -> anyhow::Result<std::collections::HashMap<String, flashcron::config::Job>> {
    use anyhow::Context;

    let rows = db.list_jobs().await;
    let mut jobs = match read_context {
        Some(context) => rows.context(context)?,
        None => rows?,
    };
    for (name, job) in &mut jobs {
        job.compile_schedule().map_err(|reason| {
            anyhow::anyhow!("Invalid schedule for stored job '{name}': {reason}")
        })?;
        job.validate(name)?;
    }
    Ok(jobs)
}
