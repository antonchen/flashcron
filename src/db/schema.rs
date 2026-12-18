//! SQLite schema initialization.

pub(super) fn initialize(conn: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS job_history (
            execution_id TEXT PRIMARY KEY,
            job_name TEXT NOT NULL,
            trigger_source TEXT NOT NULL,
            start_time TEXT NOT NULL,
            duration_ms INTEGER,
            exit_code INTEGER,
            output TEXT
        )",
        [],
    )?;

    #[cfg(feature = "web")]
    conn.execute(
        "CREATE TABLE IF NOT EXISTS jobs (
            name TEXT PRIMARY KEY,
            definition TEXT NOT NULL
        )",
        [],
    )?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_history_job_name ON job_history(job_name)",
        [],
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_history_start_time ON job_history(start_time DESC)",
        [],
    )?;

    #[cfg(feature = "dep-manager")]
    conn.execute(
        "CREATE TABLE IF NOT EXISTS packages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            pkg_type TEXT NOT NULL,
            name TEXT NOT NULL,
            status INTEGER NOT NULL,
            target TEXT,
            current TEXT,
            error_msg TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            UNIQUE(pkg_type, name)
        )",
        [],
    )?;

    Ok(())
}
