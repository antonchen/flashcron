use super::DatabaseManager;
use crate::config::Job;
use crate::error::{Error, Result};
use rusqlite::params;
use std::collections::HashMap;

impl DatabaseManager {
    /// Load all stored job definitions.
    ///
    /// # Errors
    /// Returns an error if a query fails or a stored definition is invalid.
    pub async fn list_jobs(&self) -> Result<HashMap<String, Job>> {
        let rows = self
            .conn
            .call(|conn| -> rusqlite::Result<Vec<(String, String)>> {
                let mut stmt = conn.prepare("SELECT name, definition FROM jobs")?;
                let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
                rows.collect()
            })
            .await
            .map_err(|e| Error::Config(e.to_string()))?;

        rows.into_iter()
            .map(|(name, definition)| {
                let job = serde_json::from_str(&definition)
                    .map_err(|e| Error::Config(format!("Invalid stored job '{name}': {e}")))?;
                Ok((name, job))
            })
            .collect()
    }

    /// Insert or update a definition and report whether a row changed.
    ///
    /// # Errors
    /// Returns an error if the job cannot be serialized or written.
    pub async fn store_job(&self, name: String, job: Job, update: bool) -> Result<bool> {
        let definition = serde_json::to_string(&job)
            .map_err(|e| Error::Config(format!("Failed to serialize job: {e}")))?;
        self.conn
            .call(move |conn| -> rusqlite::Result<bool> {
                let changed = if update {
                    conn.execute(
                        "UPDATE jobs SET definition = ?2 WHERE name = ?1",
                        params![name, definition],
                    )?
                } else {
                    conn.execute(
                        "INSERT INTO jobs (name, definition) VALUES (?1, ?2)
                         ON CONFLICT(name) DO NOTHING",
                        params![name, definition],
                    )?
                };
                Ok(changed == 1)
            })
            .await
            .map_err(|e| Error::Config(e.to_string()))
    }

    /// Rename a job and its execution history in one transaction.
    ///
    /// # Errors
    /// Returns an error if serialization fails, the destination is taken, or the transaction fails.
    pub async fn rename_job(&self, old_name: String, name: String, job: Job) -> Result<bool> {
        let definition =
            serde_json::to_string(&job).map_err(|error| Error::Config(error.to_string()))?;
        self.conn
            .call(move |conn| -> rusqlite::Result<bool> {
                let tx = conn.unchecked_transaction()?;
                let changed = tx.execute(
                    "UPDATE jobs SET name = ?2, definition = ?3 WHERE name = ?1",
                    params![old_name, name, definition],
                )?;
                if changed == 1 {
                    tx.execute(
                        "UPDATE job_history SET job_name = ?2 WHERE job_name = ?1",
                        params![old_name, name],
                    )?;
                }
                tx.commit()?;
                Ok(changed == 1)
            })
            .await
            .map_err(|error| Error::Config(error.to_string()))
    }

    /// Delete a definition and its history together.
    ///
    /// # Errors
    /// Returns an error if the job and its history cannot be deleted atomically.
    pub async fn delete_job(&self, name: &str) -> Result<bool> {
        let name = name.to_owned();
        self.conn
            .call(move |conn| -> rusqlite::Result<usize> {
                let tx = conn.unchecked_transaction()?;
                let changed = tx.execute("DELETE FROM jobs WHERE name = ?1", [&name])?;
                if changed == 1 {
                    tx.execute("DELETE FROM job_history WHERE job_name = ?1", [&name])?;
                }
                tx.commit()?;
                Ok(changed)
            })
            .await
            .map(|changed| changed == 1)
            .map_err(|e| Error::Config(e.to_string()))
    }
}
