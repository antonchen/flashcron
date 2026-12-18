use super::DatabaseManager;
use crate::config::{JobExecution, JobStatus};
use crate::error::{Error, Result};
use rusqlite::params;
use uuid::Uuid;

impl DatabaseManager {
    /// Save execution results and trim history in the same transaction.
    ///
    /// # Errors
    /// Returns an error if writing the execution or trimming retained history fails.
    pub async fn save(
        &self,
        exec: JobExecution,
        job_history_size: usize,
        max_history_size: usize,
    ) -> Result<()> {
        if max_history_size == 0 {
            return Ok(());
        }
        let execution_id = exec.id.to_string();

        let start_time = exec.started_at.to_rfc3339();
        let duration = exec.duration().map_or(0, |d| d.num_milliseconds());
        let exit_code = exec.exit_code;
        let JobExecution {
            job_name,
            trigger,
            output,
            ..
        } = exec;

        self.conn.call(move |conn| -> rusqlite::Result<_> {
            let tx = conn.transaction()?;
            tx.execute(
                    "INSERT INTO job_history (execution_id, job_name, trigger_source, start_time, duration_ms, exit_code, output)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![execution_id, job_name, trigger, start_time, duration, exit_code, output],
            )?;
            tx.execute(
                "DELETE FROM job_history WHERE rowid IN (
                    SELECT rowid FROM job_history WHERE job_name = ?1
                    ORDER BY start_time DESC, rowid DESC LIMIT -1 OFFSET ?2
                )",
                params![job_name, job_history_size],
            )?;
            tx.execute(
                "DELETE FROM job_history WHERE rowid IN (
                    SELECT rowid FROM job_history
                    ORDER BY start_time DESC, rowid DESC LIMIT -1 OFFSET ?1
                )",
                params![max_history_size],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(|e| Error::Config(e.to_string()))?;

        Ok(())
    }

    /// List recent history (metadata only). If `job_name` is empty, returns global history.
    ///
    /// # Errors
    /// Returns an error if the query fails or a history row cannot be decoded.
    pub async fn list(&self, job_name: &str, limit: usize) -> Result<Vec<JobExecution>> {
        let job_name = job_name.to_string();

        self.conn
            .call(move |conn| -> rusqlite::Result<_> {
                if job_name.is_empty() {
                    let mut stmt = conn.prepare(
                        "SELECT execution_id, job_name, trigger_source, start_time, duration_ms, exit_code, '' as output
                         FROM job_history
                         ORDER BY start_time DESC, rowid DESC
                         LIMIT ?1",
                    )?;
                    let rows = stmt.query_map(params![limit], Self::map_row_to_execution)?;
                    let mut results = Vec::new();
                    for row in rows {
                        results.push(row?);
                    }
                    Ok(results)
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT execution_id, job_name, trigger_source, start_time, duration_ms, exit_code, '' as output
                         FROM job_history
                         WHERE job_name = ?1
                         ORDER BY start_time DESC, rowid DESC
                         LIMIT ?2",
                    )?;
                    let rows = stmt.query_map(params![job_name, limit], Self::map_row_to_execution)?;
                    let mut results = Vec::new();
                    for row in rows {
                        results.push(row?);
                    }
                    Ok(results)
                }
            })
            .await
            .map_err(|e| Error::Config(e.to_string()))
    }

    #[cfg(feature = "web")]
    /// Count successful and failed executions in retained history.
    ///
    /// # Errors
    /// Returns an error if SQLite cannot aggregate the retained executions.
    pub async fn execution_counts(&self) -> Result<(u64, u64)> {
        self.conn
            .call(|conn| {
                conn.query_row(
                    "SELECT
                        COALESCE(SUM(CASE WHEN exit_code = 0 THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN exit_code IS NULL OR exit_code != 0 THEN 1 ELSE 0 END), 0)
                     FROM job_history",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .map_err(|e| Error::Config(e.to_string()))
    }

    fn map_row_to_execution(row: &rusqlite::Row) -> rusqlite::Result<JobExecution> {
        let id_str: String = row.get(0)?;
        let id = Uuid::parse_str(&id_str).unwrap_or_else(|_| Uuid::nil());
        let started_at_str: String = row.get(3)?;
        let started_at = chrono::DateTime::parse_from_rfc3339(&started_at_str)
            .map_or_else(|_| chrono::Utc::now(), |dt| dt.with_timezone(&chrono::Utc));

        let duration_ms: i64 = row.get(4)?;
        let ended_at = started_at + chrono::Duration::milliseconds(duration_ms);
        let exit_code: Option<i32> = row.get(5)?;

        Ok(JobExecution {
            id,
            job_name: row.get(1)?,
            trigger: row.get(2)?,
            started_at,
            ended_at: Some(ended_at),
            status: if exit_code == Some(0) {
                JobStatus::Success
            } else {
                JobStatus::Failed {
                    error: "Completed".into(),
                }
            },
            exit_code,
            output: None,
            attempt: 1,
        })
    }

    /// Get full execution details including output
    ///
    /// # Errors
    /// Returns an error if the query fails or the execution cannot be decoded.
    pub async fn get(&self, execution_id: Uuid) -> Result<Option<JobExecution>> {
        let id_str = execution_id.to_string();

        self.conn.call(move |conn| -> rusqlite::Result<_> {
            let mut stmt = conn.prepare(
                "SELECT execution_id, job_name, trigger_source, start_time, duration_ms, exit_code, output
                 FROM job_history
                 WHERE execution_id = ?1",
            )?;

            let mut rows = stmt.query_map(params![id_str], |row| {
                let mut exec = Self::map_row_to_execution(row)?;
                let output: Option<String> = row.get(6)?;
                exec.output = output.filter(|output| !output.is_empty());
                Ok(exec)
            })?;

            if let Some(row) = rows.next() {
                Ok(Some(row?))
            } else {
                Ok(None)
            }
        })
        .await
        .map_err(|e| Error::Config(e.to_string()))
    }

    /// Perform maintenance: per-job limit, total limit, and orphan cleanup
    ///
    /// # Errors
    /// Returns an error if the history cleanup transaction fails.
    pub async fn cleanup(
        &self,
        active_jobs: Vec<String>,
        job_history_size: usize,
        max_history_size: usize,
    ) -> Result<()> {
        self.conn
            .call(move |conn| -> rusqlite::Result<_> {
                let tx = conn.transaction()?;

                // 1. Per-job limit: keep only last N for each active job
                for name in &active_jobs {
                    tx.execute(
                        "DELETE FROM job_history WHERE job_name = ?1 AND execution_id NOT IN (
                        SELECT execution_id FROM (
                            SELECT execution_id FROM job_history
                            WHERE job_name = ?1
                            ORDER BY start_time DESC, rowid DESC
                            LIMIT ?2
                        )
                    )",
                        params![name, job_history_size],
                    )?;
                }

                // 2. Global limit
                tx.execute(
                    "DELETE FROM job_history WHERE execution_id IN (
                    SELECT execution_id FROM (
                        SELECT execution_id FROM job_history
                        ORDER BY start_time DESC, rowid DESC
                        LIMIT -1 OFFSET ?1
                    )
                )",
                    params![max_history_size],
                )?;

                // 3. Orphan cleanup: delete history for jobs not in current config
                if !active_jobs.is_empty() {
                    let placeholders = active_jobs
                        .iter()
                        .map(|_| "?")
                        .collect::<Vec<_>>()
                        .join(",");

                    let sql_history =
                        format!("DELETE FROM job_history WHERE job_name NOT IN ({placeholders})");
                    tx.execute(&sql_history, rusqlite::params_from_iter(active_jobs.iter()))?;
                }

                tx.commit()?;
                Ok(())
            })
            .await
            .map_err(|e| Error::Config(e.to_string()))?;

        Ok(())
    }
}
