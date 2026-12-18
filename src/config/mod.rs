//! Configuration module for `FlashCron`

mod job;
mod settings;

pub use job::{Job, JobExecution, JobStatus, RetryPolicy};
pub use settings::*;

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

struct FileDefaults {
    sql_file: Option<PathBuf>,
    #[cfg(feature = "web")]
    script_dir: Option<PathBuf>,
}

impl FileDefaults {
    fn for_missing_keys(value: &toml::Value, path: &Path) -> Self {
        let settings = value.get("settings").and_then(toml::Value::as_table);
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        let missing = |key: &str| settings.is_none_or(|table| !table.contains_key(key));
        Self {
            sql_file: missing("sql_file").then(|| base.join(DEFAULT_SQL_FILE)),
            #[cfg(feature = "web")]
            script_dir: missing("script_dir").then(|| base.join(DEFAULT_SCRIPT_DIR)),
        }
    }

    fn apply(self, settings: &mut Settings) {
        if let Some(path) = self.sql_file {
            settings.sql_file = path.display().to_string();
        }
        #[cfg(feature = "web")]
        if let Some(path) = self.script_dir {
            settings.script_dir = path;
        }
    }
}

/// Main configuration structure
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Global settings
    #[serde(default)]
    pub settings: Settings,

    /// Job definitions
    #[serde(default)]
    pub jobs: HashMap<String, Job>,
}

enum Warning {
    #[cfg(feature = "web")]
    IgnoredJobs(usize),
    #[cfg(feature = "web")]
    HistoryLimit {
        per_job: usize,
        total: usize,
    },
    GlobalDirectory(PathBuf),
    JobDirectory {
        name: String,
        path: PathBuf,
    },
}

impl Warning {
    fn emit(self) {
        match self {
            #[cfg(feature = "web")]
            Self::IgnoredJobs(count) => {
                log::warn!(status = "toml jobs ignored in web mode", count = count; "");
            }
            #[cfg(feature = "web")]
            Self::HistoryLimit { per_job, total } => log::warn!(
                status = "history size mismatch", job_history_size = per_job, max_history_size = total; ""
            ),
            Self::GlobalDirectory(path) => log::warn!(
                status = "global working directory does not exist", working_dir = &*path.display().to_string(); ""
            ),
            Self::JobDirectory { name, path } => log::warn!(
                job_name = name.as_str(), status = "working directory does not exist", working_dir = &*path.display().to_string(); ""
            ),
        }
    }
}

fn read_toml(path: &Path) -> Result<toml::Value> {
    let content = std::fs::read_to_string(path).map_err(|source| Error::ConfigRead {
        path: path.to_path_buf(),
        source,
    })?;
    parse_toml(&content, path)
}

fn parse_toml(content: &str, path: &Path) -> Result<toml::Value> {
    toml::from_str(content).map_err(|e| Error::ConfigParse {
        path: path.to_path_buf(),
        source: Box::new(e),
    })
}

impl Config {
    /// Load once before the CLI has configured logging. The command decides when
    /// to emit diagnostics, including those preceding a validation error.
    #[doc(hidden)]
    pub fn load_for_cli(path: &Path) -> (Result<Self>, impl FnOnce()) {
        let mut warnings = Vec::new();
        #[cfg(feature = "web")]
        let loaded = Self::load_settings(path, &mut |warning| warnings.push(warning));
        #[cfg(not(feature = "web"))]
        let loaded = Self::load_file(path, &mut |warning| warnings.push(warning));
        (loaded, move || warnings.into_iter().for_each(Warning::emit))
    }

    /// Load configuration from a TOML file.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read, parsed, or validated.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        Self::load_file(path.as_ref(), &mut Warning::emit)
    }

    fn load_file(path: &Path, warn: &mut dyn FnMut(Warning)) -> Result<Self> {
        let value = read_toml(path)?;
        let defaults = FileDefaults::for_missing_keys(&value, path);
        let mut config = Self::from_value(value, path, warn)?;
        defaults.apply(&mut config.settings);
        Ok(config)
    }

    #[cfg(feature = "web")]
    /// Load only global settings for a database-backed deployment.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read or its settings cannot be parsed.
    pub fn from_file_settings(path: impl AsRef<Path>) -> Result<Self> {
        Self::load_settings(path.as_ref(), &mut Warning::emit)
    }

    #[cfg(feature = "web")]
    fn load_settings(path: &Path, warn: &mut dyn FnMut(Warning)) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WebConfig {
            #[serde(default)]
            settings: Settings,
        }

        let mut value = read_toml(path)?;
        let ignored_jobs = value
            .as_table_mut()
            .and_then(|table| table.remove("jobs"))
            .and_then(|jobs| jobs.as_table().map(toml::map::Map::len))
            .unwrap_or_default();
        if ignored_jobs > 0 {
            warn(Warning::IgnoredJobs(ignored_jobs));
        }
        let defaults = FileDefaults::for_missing_keys(&value, path);
        let parsed: WebConfig = value.try_into().map_err(|e| Error::ConfigParse {
            path: path.to_path_buf(),
            source: Box::new(e),
        })?;
        let mut config = Self {
            settings: parsed.settings,
            jobs: HashMap::new(),
        };
        defaults.apply(&mut config.settings);
        config.validate_with(warn)?;
        Ok(config)
    }

    /// Parse configuration from a TOML string.
    ///
    /// # Errors
    /// Returns an error if TOML parsing or job validation fails.
    pub fn from_str(content: &str, path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        Self::from_value(parse_toml(content, path)?, path, &mut Warning::emit)
    }

    fn from_value(value: toml::Value, path: &Path, warn: &mut dyn FnMut(Warning)) -> Result<Self> {
        let mut config: Self = value.try_into().map_err(|e| Error::ConfigParse {
            path: path.to_path_buf(),
            source: Box::new(e),
        })?;
        config.compile_schedules()?;
        config.validate_with(warn)?;
        Ok(config)
    }

    /// Validate the configuration.
    ///
    /// # Errors
    /// Returns an error if a job definition is invalid.
    pub fn validate(&self) -> Result<()> {
        self.validate_with(&mut Warning::emit)
    }

    fn validate_with(&self, warn: &mut dyn FnMut(Warning)) -> Result<()> {
        self.settings.warn_missing_directory(warn);
        #[cfg(feature = "web")]
        if self.settings.job_history_size > self.settings.max_history_size {
            warn(Warning::HistoryLimit {
                per_job: self.settings.job_history_size,
                total: self.settings.max_history_size,
            });
        }
        for (name, job) in &self.jobs {
            job.validate_with(name, warn)?;
        }
        Ok(())
    }

    /// Get a job by name
    #[must_use]
    pub fn get_job(&self, name: &str) -> Option<&Job> {
        self.jobs.get(name)
    }

    /// Get all enabled jobs
    pub fn enabled_jobs(&self) -> impl Iterator<Item = (&String, &Job)> {
        self.jobs.iter().filter(|(_, job)| job.enabled)
    }

    fn compile_schedules(&mut self) -> Result<()> {
        for job in self.jobs.values_mut() {
            job.compile_schedule().map_err(|reason| Error::CronParse {
                expr: job.schedule.clone(),
                reason,
            })?;
        }
        Ok(())
    }

    /// Create default configuration
    #[must_use]
    pub fn default_config() -> String {
        format!(
            r#"# FlashCron Configuration File
# Documentation: https://github.com/antonchen/flashcron

[settings]
# Working directory for all jobs (default: current directory)
# working_dir = "/var/flashcron"

# Log level: trace, debug, info, warn, error
log_level = "{log_level}"

# Enable JSON logging format
json_logs = false

# Maximum concurrent jobs (0 = unlimited)
max_concurrent_jobs = {max_concurrent}

# Default shell for commands
shell = "{shell}"

# Whether to print command execution output to stdout/stderr
print_output = {print_output}

# Optional executable script called once after a job's final failure; JSON is sent on stdin.
# failure_hook = "/usr/local/bin/flashcron-failure-hook"

{web_settings}

# API authentication token for write operations (trigger, etc.)
# If not set, a random UUID will be generated and persisted on startup.
# api_token = "secret-token"

# Timezone for job scheduling. Priority: TZ env > config > system > UTC
# Examples: "System", "UTC", "Asia/Shanghai", "America/New_York"
timezone = "{timezone}"

{job_examples}
"#,
            job_examples = default_job_examples(),
            web_settings = default_web_settings(),
            log_level = settings::DEFAULT_LOG_LEVEL,
            max_concurrent = settings::DEFAULT_MAX_CONCURRENT_JOBS,
            shell = "/bin/sh",
            print_output = settings::DEFAULT_PRINT_OUTPUT,
            timezone = settings::DEFAULT_TIMEZONE,
        )
    }
}

#[cfg(feature = "web")]
fn default_web_settings() -> String {
    format!(
        "# Max history entries to keep per job.\njob_history_size = {}\n\
         # Max total history entries to keep globally.\nmax_history_size = {}",
        settings::DEFAULT_JOB_HISTORY_SIZE,
        settings::DEFAULT_MAX_HISTORY_SIZE
    )
}

#[cfg(not(feature = "web"))]
fn default_web_settings() -> String {
    String::new()
}

#[cfg(feature = "web")]
fn default_job_examples() -> &'static str {
    ""
}

#[cfg(not(feature = "web"))]
fn default_job_examples() -> &'static str {
    r#"# Example job definitions
[jobs.hello]
schedule = "*/5 * * * *"  # Every 5 minutes
command = "echo 'Hello from FlashCron!'"
description = "A simple hello world job"
enabled = true

[jobs.cleanup]
schedule = "0 3 * * *"  # Every day at 3 AM
command = "echo 'Cleanup starting...'"
description = "Daily cleanup task"
enabled = true
timeout = 3600  # 1 hour timeout
retry_count = 3
retry_delay = 60
print_output = false  # Override global setting for this job

[jobs.backup]
schedule = "0 2 * * 7"  # Every Sunday at 2 AM
command = "echo 'Backup starting...'"
description = "Weekly backup"
enabled = true
# user = "backup"
environment = { BACKUP_TYPE = "full", COMPRESS = "true" }"#
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_minimal_config() {
        let config = r#"
            [jobs.test]
            schedule = "* * * * *"
            command = "echo test"
        "#;

        let cfg = Config::from_str(config, "test.toml").unwrap();
        assert!(cfg.jobs.contains_key("test"));
    }

    #[test]
    fn test_parse_full_config() {
        let config = r#"
            [settings]
            log_level = "debug"
            max_concurrent_jobs = 5

            [jobs.hello]
            schedule = "*/5 * * * *"
            command = "echo hello"
            description = "Test job"
            enabled = true
            timeout = 60
            retry_count = 3

            [jobs.backup]
            schedule = "0 2 * * *"
            command = "/bin/backup.sh"
            working_dir = "/tmp"
            environment = { FOO = "bar" }
        "#;

        let cfg = Config::from_str(config, "test.toml").unwrap();
        assert_eq!(cfg.settings.log_level, "debug");
        assert_eq!(cfg.settings.max_concurrent_jobs, 5);
        assert_eq!(cfg.jobs.len(), 2);
    }

    #[test]
    fn test_invalid_cron_expression() {
        let config = r#"
            [jobs.bad]
            schedule = "invalid"
            command = "echo test"
        "#;

        let result = Config::from_str(config, "test.toml");
        assert!(result.is_err());
    }

    #[cfg(feature = "web")]
    #[test]
    fn web_settings_loader_ignores_toml_jobs() {
        let path = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            path.path(),
            "[settings]\napi_port = 8123\n[jobs.invalid]\nschedule = 'not cron'\ncommand = ''\nunknown = true\n",
        )
        .unwrap();

        let config = Config::from_file_settings(path.path()).unwrap();
        assert_eq!(config.settings.api_port, 8123);
        assert!(config.jobs.is_empty());
    }

    #[test]
    fn test_default_config_is_valid() {
        let default = Config::default_config();
        let result = Config::from_str(&default, "default.toml");
        if let Err(e) = &result {
            eprintln!("Config error: {e:?}");
        }
        assert!(result.is_ok(), "Config failed: {:?}", result.err());
    }

    #[cfg(feature = "web")]
    #[test]
    fn file_defaults_are_relative_to_config_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[settings]\n").unwrap();

        let config = Config::from_file(&path).unwrap();

        assert_eq!(
            config.settings.sql_file,
            dir.path().join("flashcron.db").display().to_string()
        );
        assert_eq!(config.settings.script_dir, dir.path().join("scripts"));
    }

    #[cfg(feature = "web")]
    #[test]
    fn explicit_relative_paths_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[settings]\nsql_file = 'custom.db'\nscript_dir = 'custom-scripts'\n",
        )
        .unwrap();

        let config = Config::from_file(&path).unwrap();

        assert_eq!(config.settings.sql_file, "custom.db");
        assert_eq!(config.settings.script_dir, Path::new("custom-scripts"));
    }
}
