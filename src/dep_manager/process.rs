//! Asynchronous package-manager process execution.

use crate::ipc::PackageRestoreStatus;
use std::process::{Output, Stdio};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

pub(super) async fn run(
    mut command: Command,
    restore_tx: Option<watch::Sender<PackageRestoreStatus>>,
) -> std::io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    command.process_group(0);

    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("stdout was not piped"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("stderr was not piped"))?;
    let (tx, mut rx) = mpsc::unbounded_channel::<(bool, Vec<u8>)>();
    let stdout_task = tokio::spawn(read_output(stdout, false, tx.clone()));
    let stderr_task = tokio::spawn(read_output(stderr, true, tx));

    let output_task = tokio::spawn(async move {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        while let Some((is_stderr, chunk)) = rx.recv().await {
            if is_stderr {
                stderr.extend_from_slice(&chunk);
            } else {
                stdout.extend_from_slice(&chunk);
            }
            if let Some(ref restore_tx) = restore_tx {
                restore_tx.send_modify(|state| state.output.extend_from_slice(&chunk));
            }
        }
        (stdout, stderr)
    });

    let status = child.wait().await?;
    let _ = tokio::join!(stdout_task, stderr_task);
    let (stdout, stderr) = output_task
        .await
        .map_err(|error| std::io::Error::other(error.to_string()))?;

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

async fn read_output<R>(mut stream: R, is_stderr: bool, tx: mpsc::UnboundedSender<(bool, Vec<u8>)>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buffer = vec![0; 8192];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(size) => {
                if tx.send((is_stderr, buffer[..size].to_vec())).is_err() {
                    break;
                }
            }
        }
    }
}
