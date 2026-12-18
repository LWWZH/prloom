use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub ts: DateTime<Utc>,
    pub level: LogLevel,
    pub pr: Option<u64>,
    pub message: String,
    pub details: Option<String>,
}

impl LogEntry {
    pub fn new(level: LogLevel, pr: Option<u64>, message: impl Into<String>) -> Self {
        Self {
            ts: Utc::now(),
            level,
            pr,
            message: message.into(),
            details: None,
        }
    }
    #[allow(dead_code)]
    pub fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = Some(details.into());
        self
    }
    pub fn render(&self) -> String {
        let lvl = match self.level {
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
        };
        let pr = self.pr.map(|n| format!("#{n} ")).unwrap_or_default();
        format!(
            "[{}] {lvl} {pr}{}",
            self.ts.format("%H:%M:%S"),
            self.message
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_log_line(
    pr: u64,
    source: &str,
    reasons: &[String],
    sha: &str,
    episode: u64,
    round: u32,
    limit: u32,
    worker_id: &str,
) -> String {
    format!(
        "dispatch PR #{pr} via {source} reasons=[{}] sha={} episode={episode} round={round}/{limit} worker={worker_id}",
        reasons.join(","),
        &sha[..sha.len().min(8)]
    )
}
