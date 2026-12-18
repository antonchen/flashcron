use super::ApiState;
use crate::config::Job;
use crate::ipc::PackageRestorePhase;
use crate::scheduler::{JobRunState, ScheduledJob, SchedulerEvent};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse,
    },
    Json,
};
use std::convert::Infallible;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

pub(super) async fn list_jobs(State(state): State<ApiState>) -> Json<Vec<ScheduledJob>> {
    let scheduler = state.scheduler_state.read().await;
    Json(scheduler.jobs.values().cloned().collect())
}

pub(super) async fn get_job(
    State(state): State<ApiState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let config = state.config.read().await;
    let job = config.jobs.get(&name).ok_or(StatusCode::NOT_FOUND)?;
    let mut value = serde_json::to_value(job).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    value
        .as_object_mut()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?
        .insert("name".into(), serde_json::json!(name));
    Ok(Json(value))
}

pub(super) async fn stream_job_output(
    State(state): State<ApiState>,
    Path(name): Path<String>,
    Query(query): Query<OutputStreamQuery>,
) -> Result<impl IntoResponse, StatusCode> {
    // Subscribe before taking the snapshot so updates cannot fall between them.
    let events = state.handle.subscribe();
    let job = state
        .scheduler_state
        .read()
        .await
        .jobs
        .get(&name)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)?;
    let execution_id = job.current_execution_id.ok_or(StatusCode::CONFLICT)?;
    if let Some(expected) = query.execution_id {
        if expected != execution_id
            || matches!(job.run_state, JobRunState::Queued | JobRunState::Starting)
        {
            return Err(StatusCode::CONFLICT);
        }
    }
    let (sender, receiver) = mpsc::channel(8);
    tokio::spawn(forward_job_output(state, job, execution_id, events, sender));
    Ok(Sse::new(ReceiverStream::new(receiver)).keep_alive(KeepAlive::default()))
}

fn output_event(execution_id: Uuid, sequence: u64, output: String) -> Event {
    Event::default()
        .event("output")
        .id(format!("{execution_id}:{sequence}"))
        .data(output)
}

async fn forward_job_output(
    state: ApiState,
    job: ScheduledJob,
    execution_id: Uuid,
    mut events: broadcast::Receiver<SchedulerEvent>,
    sender: mpsc::Sender<Result<Event, Infallible>>,
) {
    let mut sequence = job.output_sequence;
    let initial = output_event(execution_id, sequence, job.live_output);
    if sender.send(Ok(initial)).await.is_err() {
        return;
    }
    if job.run_state == JobRunState::Running {
        loop {
            let event = tokio::select! {
                () = sender.closed() => return,
                event = events.recv() => event,
            };
            match event {
                Ok(SchedulerEvent::JobOutput {
                    job_name,
                    execution_id: id,
                    sequence: next,
                    output,
                }) if job_name == job.name && id == execution_id && next > sequence => {
                    sequence = next;
                    if sender
                        .send(Ok(output_event(execution_id, sequence, output)))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Ok(SchedulerEvent::JobCompleted {
                    job_name,
                    execution_id: id,
                    ..
                }) if job_name == job.name && id == execution_id => break,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let current = state
                        .scheduler_state
                        .read()
                        .await
                        .jobs
                        .get(&job.name)
                        .cloned();
                    let Some(current) = current else { return };
                    if current.output_sequence > sequence {
                        sequence = current.output_sequence;
                        let snapshot = output_event(execution_id, sequence, current.live_output);
                        if sender.send(Ok(snapshot)).await.is_err() {
                            return;
                        }
                    }
                    if current.current_execution_id != Some(execution_id)
                        || current.run_state != JobRunState::Running
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return,
                _ => {}
            }
        }
    }
    let complete = Event::default()
        .event("complete")
        .data(execution_id.to_string());
    let _ = sender.send(Ok(complete)).await;
}

#[derive(serde::Deserialize)]
pub(super) struct OutputStreamQuery {
    execution_id: Option<Uuid>,
}

pub(super) async fn create_job(
    State(state): State<ApiState>,
    Json(payload): Json<serde_json::Value>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
    let mut payload = payload;
    let name = payload
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or((StatusCode::BAD_REQUEST, "Job name is required.".into()))?;
    payload.as_object_mut().unwrap().remove("name");
    save_job(state, name, payload, false, None).await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "status": "created" })),
    ))
}

pub(super) async fn update_job(
    State(state): State<ApiState>,
    Path(name): Path<String>,
    Json(mut payload): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let new_name = match payload.as_object_mut().and_then(|body| body.remove("name")) {
        Some(value) => value
            .as_str()
            .map(str::to_owned)
            .ok_or((StatusCode::BAD_REQUEST, "Job name must be a string.".into()))?,
        None => name.clone(),
    };
    let rename_from = (new_name != name).then_some(name);
    save_job(state, new_name, payload, true, rename_from).await?;
    Ok(Json(serde_json::json!({ "status": "updated" })))
}

pub(super) async fn save_job(
    state: ApiState,
    name: String,
    payload: serde_json::Value,
    update: bool,
    rename_from: Option<String>,
) -> Result<(), (StatusCode, String)> {
    if !valid_job_name(&name) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Use 1-128 letters, digits, dots, hyphens or underscores for the job name.".into(),
        ));
    }
    let mut job: Job = serde_json::from_value(payload)
        .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
    job.prepare_for_save(&name).map_err(|error| {
        let message = match error {
            crate::error::Error::CronParse { reason, .. } => format!("Invalid schedule: {reason}"),
            other => other.to_string(),
        };
        (StatusCode::BAD_REQUEST, message)
    })?;

    state.db.as_ref().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "Database is unavailable.".into(),
    ))?;
    if !state
        .handle
        .add_or_update_job(name, job, update, rename_from)
        .await
        .map_err(|error| match error {
            crate::error::Error::JobNotFound { .. } => (StatusCode::NOT_FOUND, error.to_string()),
            crate::error::Error::Scheduler(message) => (StatusCode::CONFLICT, message),
            _ => {
                log::error!(status = "job save failed", error = &*error.to_string(); "");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not save job to the database.".into(),
                )
            }
        })?
    {
        return Err(if update {
            (StatusCode::NOT_FOUND, "Job no longer exists.".into())
        } else {
            (
                StatusCode::CONFLICT,
                "A job with this name already exists.".into(),
            )
        });
    }
    Ok(())
}

pub(super) async fn delete_job(
    State(state): State<ApiState>,
    Path(name): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    state
        .handle
        .remove_job(name)
        .await
        .map_err(|error| match error {
            crate::error::Error::JobNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Job no longer exists.".into())
            }
            crate::error::Error::Scheduler(message) => (StatusCode::CONFLICT, message),
            _ => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not delete job. Check the service logs.".into(),
            ),
        })?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn valid_job_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        && name != "."
        && name != ".."
}

pub(super) async fn trigger_job(
    State(state): State<ApiState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let restore_phase = state.restore_status_rx.borrow().phase.clone();
    if restore_phase != PackageRestorePhase::Ready {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "Wait for dependency restoration to finish.".into(),
        ));
    }
    // Note: Logging is handled inside handle.trigger_job (engine level)
    match state.handle.trigger_job(name).await {
        Ok(execution_id) => Ok(Json(
            serde_json::json!({ "status": "triggered", "execution_id": execution_id.to_string() }),
        )),
        Err(crate::error::Error::JobNotFound { .. }) => {
            Err((StatusCode::NOT_FOUND, "Job no longer exists.".into()))
        }
        Err(crate::error::Error::Scheduler(message)) => Err((StatusCode::CONFLICT, message)),
        Err(error) => {
            log::error!(status = "job trigger failed", error = &*error.to_string(); "");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not trigger job.".into(),
            ))
        }
    }
}
