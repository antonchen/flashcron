//! Job configuration structures

use super::Warning;
use crate::error::{Error, Result};
use cron::Schedule;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use uuid::Uuid;

/// Job definition
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    /// Cron schedule expression (standard 5-field format)
    pub schedule: String,

    /// Command to execute
    pub command: String,

    /// Optional description
    #[serde(default)]
    pub description: String,

    /// Whether the job is enabled
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Working directory for the command
    #[serde(default)]
    pub working_dir: Option<PathBuf>,

    /// Environment variables
    #[serde(default)]
    pub environment: HashMap<String, String>,

    /// Timeout in seconds (0 = no timeout)
    #[serde(default)]
    pub timeout: u64,

    /// Shell to use (overrides global setting)
    #[serde(default)]
    pub shell: Option<String>,

    /// Number of retry attempts on failure
    #[serde(default)]
    pub retry_count: u32,

    /// Delay between retries in seconds
    #[serde(default = "default_retry_delay")]
    pub retry_delay: u64,

    /// User to run the job as when `FlashCron` runs as root; defaults to nobody (Linux only)
    #[serde(default)]
    pub user: Option<String>,

    /// Maximum output size to capture in bytes
    #[serde(default = "default_max_output")]
    pub max_output_size: usize,

    /// Run on startup (in addition to schedule)
    #[serde(default)]
    pub run_on_startup: bool,

    /// Tags for filtering/grouping
    #[serde(default)]
    pub tags: Vec<String>,

    /// Whether to print output (overrides global setting)
    #[serde(default)]
    pub print_output: Option<bool>,

    /// Parsed cron schedule cached at config load time.
    #[serde(skip, default)]
    pub(crate) compiled_schedule: Option<Arc<CompiledSchedule>>,
}

#[derive(Debug)]
pub(crate) struct CompiledSchedule {
    expression: String,
    schedule: Schedule,
}

fn default_enabled() -> bool {
    true
}

fn default_retry_delay() -> u64 {
    60
}

fn default_max_output() -> usize {
    1024 * 1024 // 1MB
}

impl Job {
    // A caller may have edited the public expression since the last compilation.
    fn cached_schedule(&self) -> Option<&Schedule> {
        self.compiled_schedule
            .as_ref()
            .filter(|cached| cached.expression == self.schedule)
            .map(|cached| &cached.schedule)
    }

    pub(crate) fn prepare_for_save(&mut self, name: &str) -> Result<()> {
        if self.cached_schedule().is_none() {
            self.compile_schedule().map_err(|reason| Error::CronParse {
                expr: self.schedule.clone(),
                reason,
            })?;
        }
        self.validate_fields(name, &mut Warning::emit)
    }

    /// Validate the job configuration
    ///
    /// # Errors
    /// Returns an error if the schedule is invalid, the command is empty, or user lookup fails.
    pub fn validate(&self, name: &str) -> Result<()> {
        self.validate_with(name, &mut Warning::emit)
    }

    pub(super) fn validate_with(&self, name: &str, warn: &mut dyn FnMut(Warning)) -> Result<()> {
        self.ensure_schedule_valid().map_err(|e| Error::CronParse {
            expr: self.schedule.clone(),
            reason: e,
        })?;

        self.validate_fields(name, warn)
    }

    fn validate_fields(&self, name: &str, warn: &mut dyn FnMut(Warning)) -> Result<()> {
        if self.command.trim().is_empty() {
            return Err(Error::config(format!("Job '{name}' has empty command")));
        }

        // Validate working directory exists if specified
        if let Some(dir) = &self.working_dir {
            if !dir.exists() {
                warn(Warning::JobDirectory {
                    name: name.to_owned(),
                    path: dir.clone(),
                });
            }
        }

        if let Some(ref user) = self.user {
            match nix::unistd::User::from_name(user) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Err(Error::config(format!(
                        "Job '{name}' references unknown Unix user '{user}'"
                    )));
                }
                Err(source) => {
                    return Err(Error::config(format!(
                        "Failed to resolve Unix user '{user}' for job '{name}': {source}"
                    )));
                }
            }
        }

        Ok(())
    }

    /// Compile and cache the cron schedule.
    ///
    /// # Errors
    /// Returns an error if the cron expression cannot be parsed.
    pub fn compile_schedule(&mut self) -> std::result::Result<(), String> {
        let schedule = Self::parse_schedule_expression(&self.schedule)?;
        self.compiled_schedule = Some(Arc::new(CompiledSchedule {
            expression: self.schedule.clone(),
            schedule,
        }));
        Ok(())
    }

    /// Ensure the schedule expression is valid, using the cached form if present.
    ///
    /// # Errors
    /// Returns an error if the cron expression cannot be parsed.
    pub fn ensure_schedule_valid(&self) -> std::result::Result<(), String> {
        self.with_schedule(|_| ())
    }

    /// Parse the cron schedule
    ///
    /// # Errors
    /// Returns an error if the cron expression cannot be parsed.
    pub fn parse_schedule(&self) -> std::result::Result<Schedule, String> {
        self.with_schedule(Clone::clone)
    }

    fn with_schedule<T>(&self, f: impl FnOnce(&Schedule) -> T) -> std::result::Result<T, String> {
        if let Some(schedule) = self.cached_schedule() {
            Ok(f(schedule))
        } else {
            let schedule = Self::parse_schedule_expression(&self.schedule)?;
            Ok(f(&schedule))
        }
    }

    fn parse_schedule_expression(expr: &str) -> std::result::Result<Schedule, String> {
        let parts: Vec<&str> = expr.split_whitespace().collect();

        let mut expr = if parts.len() == 5 {
            format!("0 {expr}")
        } else {
            expr.to_string()
        };

        // The cron crate requires Day of Week (field 6) to use names (Sun, Mon, etc.) or 1-7 (Sun-Sat)
        // Some standard crons use 0-6 or 0-7. We normalize 0 and 7 to Sun, and 1-6 to Mon-Sat.
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() >= 6 {
            let dow_field = fields[5];
            let fixed_dow = Self::normalize_dow_field(dow_field)?;

            // Reconstruct the expression with the fixed DOW field
            let new_fields_str: Vec<String> = fields
                .iter()
                .enumerate()
                .map(|(i, &f)| {
                    if i == 5 {
                        fixed_dow.clone()
                    } else {
                        f.to_string()
                    }
                })
                .collect();
            expr = new_fields_str.join(" ");
        }

        Schedule::from_str(&expr).map_err(|e| e.to_string())
    }

    fn normalize_dow_field(field: &str) -> std::result::Result<String, String> {
        const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        let weekday = |value| match value {
            "0" | "7" => "Sun",
            "1" => "Mon",
            "2" => "Tue",
            "3" => "Wed",
            "4" => "Thu",
            "5" => "Fri",
            "6" => "Sat",
            other => other,
        };
        let mut normalized = Vec::new();
        for item in field.split(',') {
            let (base, step) = item.split_once('/').unwrap_or((item, "1"));
            let (start, end) = base.split_once('-').unwrap_or((base, base));
            if let (Ok(start), Ok(mut end)) = (start.parse::<u32>(), end.parse::<u32>()) {
                let step = step
                    .parse::<u32>()
                    .map_err(|_| format!("Invalid weekday step: {item}"))?;
                if start > 7 || end > 7 || start > end || step == 0 {
                    return Err(format!("Invalid weekday range or step: {item}"));
                }
                if !base.contains('-') && item.contains('/') {
                    end = 7;
                }
                // Expand before mapping Sunday so ranges ending in 7 keep their order.
                for day in (start..=end).step_by(step as usize) {
                    normalized.push(WEEKDAYS[(day % 7) as usize].to_owned());
                }
            } else {
                let mut mapped = base.split('-').map(weekday).collect::<Vec<_>>().join("-");
                if item.contains('/') {
                    mapped.push('/');
                    mapped.push_str(step);
                }
                normalized.push(mapped);
            }
        }
        Ok(normalized.join(","))
    }

    /// Get the next scheduled run time
    pub fn next_run<Tz: chrono::TimeZone>(&self, tz: Tz) -> Option<chrono::DateTime<Tz>> {
        self.with_schedule(|schedule| schedule.upcoming(tz).next())
            .ok()
            .flatten()
    }

    /// Get the retry policy
    #[must_use]
    pub fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy {
            max_attempts: self.retry_count,
            delay_seconds: self.retry_delay,
        }
    }

    /// Check if job has timeout configured
    #[must_use]
    pub fn has_timeout(&self) -> bool {
        self.timeout > 0
    }
}

impl Default for Job {
    fn default() -> Self {
        Self {
            schedule: "* * * * *".to_string(),
            command: String::new(),
            description: String::new(),
            enabled: true,
            working_dir: None,
            environment: HashMap::new(),
            timeout: 0,
            shell: None,
            retry_count: 0,
            retry_delay: 60,
            user: None,
            max_output_size: 1024 * 1024,
            run_on_startup: false,
            tags: Vec::new(),
            print_output: None,
            compiled_schedule: None,
        }
    }
}

/// Retry policy for failed jobs
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Maximum number of retry attempts
    pub max_attempts: u32,
    /// Delay between retries in seconds
    pub delay_seconds: u64,
}

impl RetryPolicy {
    /// Check if retry is enabled
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.max_attempts > 0
    }
}

/// Status of a job execution
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum JobStatus {
    /// Job is scheduled and waiting
    Pending,
    /// Job is currently running
    Running,
    /// Job completed successfully
    Success,
    /// Job failed with error
    Failed { error: String },
    /// Job was killed due to timeout
    Timeout,
    /// Job was manually cancelled
    Cancelled,
    /// Job is being retried
    Retrying { attempt: u32 },
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => write!(f, "pending"),
            Self::Running => write!(f, "running"),
            Self::Success => write!(f, "success"),
            Self::Failed { error } => write!(f, "failed: {error}"),
            Self::Timeout => write!(f, "timeout"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Retrying { attempt } => write!(f, "retrying (attempt {attempt})"),
        }
    }
}

/// Record of a job execution
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobExecution {
    /// Unique execution ID
    pub id: Uuid,
    /// Job name
    pub job_name: String,
    /// Trigger source (cron, manual, startup)
    #[serde(default = "default_trigger")]
    pub trigger: String,
    /// Start time
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// End time (if completed)
    pub ended_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Exit status
    pub status: JobStatus,
    /// Exit code (if available)
    pub exit_code: Option<i32>,
    /// Captured merged stdout/stderr output
    pub output: Option<String>,
    /// Retry attempt number
    pub attempt: u32,
}

fn default_trigger() -> String {
    "unknown".to_string()
}

fn normalize_output(output: Option<String>) -> Option<String> {
    output.filter(|output| !output.is_empty())
}

impl JobExecution {
    /// Create a new job execution record
    pub fn new(job_name: impl Into<String>, trigger: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            job_name: job_name.into(),
            trigger: trigger.into(),
            started_at: chrono::Utc::now(),
            ended_at: None,
            status: JobStatus::Running,
            exit_code: None,
            output: None,
            attempt: 1,
        }
    }

    /// Mark execution as completed with success
    pub fn complete_success(&mut self, exit_code: i32, output: Option<String>) {
        self.ended_at = Some(chrono::Utc::now());
        self.status = JobStatus::Success;
        self.exit_code = Some(exit_code);
        self.output = normalize_output(output);
    }

    /// Mark execution as failed
    pub fn complete_failed(
        &mut self,
        error: String,
        exit_code: Option<i32>,
        output: Option<String>,
    ) {
        self.ended_at = Some(chrono::Utc::now());
        self.status = JobStatus::Failed { error };
        self.exit_code = exit_code;
        self.output = normalize_output(output);
    }

    /// Mark execution as timed out
    pub fn complete_timeout(&mut self) {
        self.ended_at = Some(chrono::Utc::now());
        self.status = JobStatus::Timeout;
    }

    /// Get execution duration
    #[must_use]
    pub fn duration(&self) -> Option<chrono::Duration> {
        self.ended_at.map(|end| end - self.started_at)
    }

    /// Check if execution is still running
    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(self.status, JobStatus::Running)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_job_validation() {
        let job = Job {
            schedule: "*/5 * * * *".to_string(),
            command: "echo hello".to_string(),
            ..Default::default()
        };

        assert!(job.validate("test").is_ok());
    }

    #[test]
    fn test_invalid_schedule() {
        let job = Job {
            schedule: "invalid".to_string(),
            command: "echo hello".to_string(),
            ..Default::default()
        };

        assert!(job.validate("test").is_err());
    }

    #[test]
    fn test_empty_command() {
        let job = Job {
            schedule: "* * * * *".to_string(),
            command: String::new(),
            ..Default::default()
        };

        assert!(job.validate("test").is_err());
    }

    #[test]
    fn test_next_run() {
        let job = Job {
            schedule: "* * * * *".to_string(),
            command: "echo test".to_string(),
            ..Default::default()
        };

        let next = job.next_run(chrono::Utc);
        assert!(next.is_some());
    }

    #[test]
    fn test_job_execution() {
        let mut exec = JobExecution::new("test-job", "manual");
        assert!(exec.is_running());

        exec.complete_success(0, Some("output".to_string()));
        assert!(!exec.is_running());
        assert!(matches!(exec.status, JobStatus::Success));
        assert!(exec.duration().is_some());
    }
}
