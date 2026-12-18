//! SQLite database persistence layer

use crate::error::{Error, Result};
use tokio_rusqlite::Connection;

mod history;
#[cfg(feature = "web")]
mod jobs;
#[cfg(feature = "dep-manager")]
mod packages;
mod schema;

/// Database manager for SQLite persistence
#[derive(Clone)]
pub struct DatabaseManager {
    conn: Connection,
}

impl DatabaseManager {
    /// Initialize the database and create tables
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or its schema cannot be initialized.
    pub async fn init(path: &str) -> Result<Self> {
        let conn = Connection::open(path)
            .await
            .map_err(|e| Error::Config(e.to_string()))?;

        conn.call(schema::initialize)
            .await
            .map_err(|e| Error::Config(e.to_string()))?;

        Ok(Self { conn })
    }
}

#[cfg(test)]
mod tests {
    use super::DatabaseManager;
    #[cfg(feature = "web")]
    use crate::config::Job;
    use crate::config::JobExecution;
    use tempfile::NamedTempFile;

    async fn setup_db() -> (DatabaseManager, NamedTempFile) {
        let file = NamedTempFile::new_in("/tmp").unwrap();
        let path = file.path().to_str().unwrap();
        let db = DatabaseManager::init(path).await.unwrap();
        (db, file)
    }

    fn mock_execution(name: &str, success: bool) -> JobExecution {
        let mut exec = JobExecution::new(name, "manual");
        if success {
            exec.complete_success(0, Some("stdout contentstderr content".into()));
        } else {
            exec.complete_failed("Error".into(), Some(1), Some("error log".into()));
        }
        exec
    }

    #[tokio::test]
    async fn test_db_init_and_save() {
        let (db, _temp) = setup_db().await;
        let exec = mock_execution("test-job", true);
        let id = exec.id;

        db.save(exec, 100, 10000).await.unwrap();

        let details = db.get(id).await.unwrap().unwrap();
        assert_eq!(details.job_name, "test-job");
        assert_eq!(details.output, Some("stdout contentstderr content".into()));
    }

    #[cfg(feature = "web")]
    #[tokio::test]
    async fn test_web_jobs_round_trip() {
        let (db, _temp) = setup_db().await;
        let job = Job {
            schedule: "*/5 * * * *".into(),
            command: "echo persisted".into(),
            ..Job::default()
        };

        assert!(db
            .store_job("sample".into(), job.clone(), false)
            .await
            .unwrap());
        assert!(!db.store_job("sample".into(), job, false).await.unwrap());
        assert_eq!(
            db.list_jobs().await.unwrap()["sample"].command,
            "echo persisted"
        );
    }

    #[tokio::test]
    async fn test_db_skip_history_payload_when_persistence_disabled() {
        let (db, _temp) = setup_db().await;

        db.save(mock_execution("test-job", true), 100, 0)
            .await
            .unwrap();

        let history = db.list("test-job", 10).await.unwrap();
        assert!(history.is_empty());
    }

    #[tokio::test]
    async fn test_db_cleanup_respects_limits() {
        let (db, _temp) = setup_db().await;

        // Save 5 executions
        for _ in 0..5 {
            db.save(mock_execution("job-1", true), 100, 10000)
                .await
                .unwrap();
        }

        // Cleanup: keep only 2 per job
        db.cleanup(vec!["job-1".into()], 2, 10000).await.unwrap();

        let history = db.list("job-1", 10).await.unwrap();
        assert_eq!(history.len(), 2);
    }
}
