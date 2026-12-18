use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Settings {
    pub worker_concurrency: usize,
    pub auto_round_limit: u32,
    pub poll_interval_seconds: u64,
    pub settlement_timeout_minutes: u64,
    /// Master switch for automatic dispatch. `serde(default)` keeps
    /// pre-toggle `state.json` files loading as enabled (a plain bool
    /// would default a missing field to `false`).
    #[serde(default = "default_true")]
    pub auto_resolve_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            worker_concurrency: 3,
            auto_round_limit: 3,
            poll_interval_seconds: 15,
            settlement_timeout_minutes: 30,
            auto_resolve_enabled: true,
        }
    }
}

impl Settings {
    /// Clamp to sane ranges so a hand-edited state file cannot wedge the app.
    pub fn sanitize(&mut self) {
        self.worker_concurrency = self.worker_concurrency.clamp(1, 16);
        self.auto_round_limit = self.auto_round_limit.min(20);
        self.poll_interval_seconds = self.poll_interval_seconds.clamp(5, 3600);
        self.settlement_timeout_minutes = self.settlement_timeout_minutes.clamp(1, 1440);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec() {
        let s = Settings::default();
        assert_eq!(s.worker_concurrency, 3);
        assert_eq!(s.auto_round_limit, 3);
        assert_eq!(s.poll_interval_seconds, 15);
        assert!(s.auto_resolve_enabled);
    }

    #[test]
    fn sanitize_clamps() {
        let mut s = Settings {
            worker_concurrency: 0,
            auto_round_limit: 99,
            poll_interval_seconds: 1,
            settlement_timeout_minutes: 0,
            auto_resolve_enabled: false,
        };
        s.sanitize();
        assert_eq!(s.worker_concurrency, 1);
        assert_eq!(s.auto_round_limit, 20);
        assert_eq!(s.poll_interval_seconds, 5);
        assert_eq!(s.settlement_timeout_minutes, 1);
        assert!(!s.auto_resolve_enabled);
    }

    #[test]
    fn missing_auto_resolve_field_defaults_to_enabled() {
        // Pre-toggle state files have no such field; they must keep
        // the historical always-auto behavior.
        let s: Settings = serde_json::from_str(
            r#"{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30}"#,
        )
        .unwrap();
        assert!(s.auto_resolve_enabled);
    }
}
