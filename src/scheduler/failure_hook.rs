//! Failure-hook process execution and output handling.

use chrono::Utc;
use log::{error, info};
use serde::Serialize;
use std::path::PathBuf;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::time::{self, Duration};

#[derive(Serialize)]
pub(super) struct FailureHookMessage {
    pub(super) event: &'static str,
    pub(super) job_name: String,
    pub(super) trigger: &'static str,
    pub(super) ended_at: chrono::DateTime<Utc>,
    pub(super) attempt: u32,
    pub(super) error: &'static str,
    pub(super) output: Option<String>,
}

pub(super) fn run(path: PathBuf, message: FailureHookMessage) {
    tokio::spawn(async move {
        let job_name = message.job_name.as_str();
        let mut payload = match serde_json::to_vec(&message) {
            Ok(payload) => payload,
            Err(error) => {
                error!(job_name = job_name, status = "failure hook serialization failed", error = &*error.to_string(); "");
                return;
            }
        };
        payload.push(b'\n');
        info!(job_name = job_name, status = "failure hook starting", hook = path.to_string_lossy().as_ref(); "");
        let mut child = match tokio::process::Command::new(&path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                error!(job_name = job_name, status = "failure hook spawn failed", hook = path.to_string_lossy().as_ref(), error = &*error.to_string(); "");
                return;
            }
        };

        let result = run_child(&mut child, &payload, Duration::from_secs(300), job_name).await;
        match result {
            Ok(Some(status)) if status.success() => {
                info!(job_name = job_name, status = "failure hook succeeded"; "");
            }
            Ok(Some(status)) => {
                error!(job_name = job_name, status = "failure hook failed", exit_status = &*status.to_string(); "");
            }
            Ok(None) => {
                error!(job_name = job_name, status = "failure hook timed out", timeout = "300s"; "");
            }
            Err(error) => {
                error!(job_name = job_name, status = "failure hook wait failed", error = &*error.to_string(); "");
            }
        }
    });
}

pub(super) async fn run_child(
    child: &mut tokio::process::Child,
    payload: &[u8],
    timeout: Duration,
    job_name: &str,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let run = async {
        let wait = async {
            let write_result = if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(payload).await
            } else {
                Ok(())
            };
            if let Err(error) = write_result {
                error!(job_name = job_name, status = "failure hook input failed", error = &*error.to_string(); "");
            }
            child.wait().await
        };
        let (status, (), ()) = tokio::join!(
            wait,
            log_output(stdout, job_name, "stdout"),
            log_output(stderr, job_name, "stderr"),
        );
        status
    };
    match time::timeout(timeout, run).await {
        Ok(Ok(status)) => Ok(Some(status)),
        Ok(Err(error)) => Err(error),
        Err(_) => {
            let _ = child.kill().await;
            child.wait().await?;
            Ok(None)
        }
    }
}

async fn log_output(stream: Option<impl AsyncRead + Unpin>, job_name: &str, stream_name: &str) {
    let Some(mut stream) = stream else { return };
    let mut buffer = [0; 4096];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) => break,
            Ok(size) => {
                info!(job_name = job_name, status = "failure hook output", stream = stream_name, output = String::from_utf8_lossy(&buffer[..size]).as_ref(); "");
            }
            Err(error) => {
                error!(job_name = job_name, status = "failure hook output failed", stream = stream_name, error = &*error.to_string(); "");
                break;
            }
        }
    }
}
