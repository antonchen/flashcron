use anyhow::Result;
use flashcron::config::Settings;
use log::LevelFilter;
use std::fmt::Write;

use super::args::Cli;

/// Initialize logging using fern and log
pub fn init_logging(cli: &Cli, settings: &Settings) -> Result<()> {
    let tz = settings.effective_timezone();

    // Priority: CLI > Config
    let log_level = cli.log_level.as_ref().unwrap_or(&settings.log_level);
    let use_json = cli.json || settings.json_logs;

    let level = match log_level.to_lowercase().as_str() {
        "trace" => LevelFilter::Trace,
        "debug" => LevelFilter::Debug,
        "warn" => LevelFilter::Warn,
        "error" => LevelFilter::Error,
        _ => LevelFilter::Info,
    };

    fern::Dispatch::new()
        .level(level)
        .level_for("tokio_util", LevelFilter::Warn)
        .level_for("hyper", LevelFilter::Warn)
        .format(move |out, message, record| {
            let timestamp = chrono::Utc::now()
                .with_timezone(&tz)
                .format("%Y-%m-%d %H:%M:%S%.3f");
            if use_json {
                let mut fields = JsonFields::default();
                let _ = record.key_values().visit(&mut fields);
                let text = message.to_string();
                if !text.is_empty() {
                    fields.0.insert("msg".into(), text.into());
                }
                let content = if fields.0.is_empty() {
                    serde_json::Value::String(String::new())
                } else {
                    serde_json::Value::Object(fields.0)
                };
                let mut entry = serde_json::Map::new();
                entry.insert("timestamp".into(), timestamp.to_string().into());
                entry.insert("level".into(), record.level().to_string().into());
                entry.insert("message".into(), content);
                let entry = serde_json::Value::Object(entry);
                out.finish(format_args!("{entry}"));
            } else {
                let mut fields = TextFields::default();
                let _ = record.key_values().visit(&mut fields);
                let text = message.to_string();
                if !fields.0.is_empty() && !text.is_empty() {
                    fields.0.push(' ');
                }
                out.finish(format_args!(
                    "{timestamp}  {:<5} {}{text}",
                    record.level(),
                    fields.0
                ));
            }
        })
        .chain(std::io::stdout())
        .apply()
        .map_err(|e| anyhow::anyhow!("Failed to initialize logging: {e}"))
}

#[derive(Default)]
struct JsonFields(serde_json::Map<String, serde_json::Value>);

impl<'kvs> log::kv::Visitor<'kvs> for JsonFields {
    fn visit_pair(
        &mut self,
        key: log::kv::Key<'kvs>,
        value: log::kv::Value<'kvs>,
    ) -> Result<(), log::kv::Error> {
        let mut key = key.to_string();
        if key == "job_name" {
            key = "job".into();
        }
        self.0.insert(key, value.to_string().into());
        Ok(())
    }
}

#[derive(Default)]
struct TextFields(String);

impl<'kvs> log::kv::Visitor<'kvs> for TextFields {
    fn visit_pair(
        &mut self,
        key: log::kv::Key<'kvs>,
        value: log::kv::Value<'kvs>,
    ) -> Result<(), log::kv::Error> {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        let _ = write!(self.0, "{key}={value}");
        Ok(())
    }
}
