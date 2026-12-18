use super::ApiState;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::Serialize;
use std::collections::HashMap;
use uuid::Uuid;

pub(super) async fn get_job_history(
    State(state): State<ApiState>,
    Path(name): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<HistoryResponse>, StatusCode> {
    let limit = params
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(50);

    if let Some(ref db) = state.db {
        match db.list(&name, limit).await {
            Ok(history) => return Ok(Json(HistoryResponse { history })),
            Err(e) => {
                log::error!(job_name = &*name, status = "db list failed", error = &*e.to_string(); "");
            }
        }
    }

    Ok(Json(HistoryResponse {
        history: Vec::new(),
    }))
}

#[derive(Debug, Serialize)]
pub(super) struct HistoryResponse {
    history: Vec<crate::config::JobExecution>,
}

pub(super) async fn get_history(
    State(state): State<ApiState>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<HistoryResponse>, StatusCode> {
    let job_name = params.get("job_name");
    let limit = params
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(50);

    if let Some(ref db) = state.db {
        match db.list(job_name.map_or("", String::as_str), limit).await {
            Ok(history) => return Ok(Json(HistoryResponse { history })),
            Err(e) => {
                log::error!(status = "db history failed", error = &*e.to_string(); "");
            }
        }
    }

    Ok(Json(HistoryResponse {
        history: Vec::new(),
    }))
}

pub(super) async fn get_execution(
    State(state): State<ApiState>,
    Path(execution_id): Path<Uuid>,
) -> Result<Json<crate::config::JobExecution>, StatusCode> {
    if let Some(ref db) = state.db {
        match db.get(execution_id).await {
            Ok(Some(exec)) => return Ok(Json(exec)),
            Ok(None) => return Err(StatusCode::NOT_FOUND),
            Err(e) => {
                log::error!(status = "db lookup failed", error = &*e.to_string(); "");
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    }

    Err(StatusCode::NOT_FOUND)
}
