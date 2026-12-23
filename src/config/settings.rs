use crate::worker::backend::WorkerBackend;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Settings {
    pub worker_concurrency: usize,
    pub auto_round_limit: u32,
    pub poll_interval_seconds: u64,
    pub settlement_timeout_minutes: u64,
    /// Master switch for automatic dispatch. Defaults OFF: a missing
    /// field (pre-toggle `state.json` files) deserializes as `false`
    /// via plain `serde(default)`, matching `Default` below.
    #[serde(default)]
    pub auto_resolve_enabled: bool,
    /// Which local agent CLI worker rounds spawn. Defaults to
    /// OpenCode: a missing field (pre-backend `state.json` files)
    /// deserializes as `OpenCode` via `serde(default)`, matching
    /// `Default` below. Unknown hand-edited values deserialize as
    /// `WorkerBackend::Unknown` and are normalised by `sanitize()`.
    #[serde(default)]
    pub worker_backend: WorkerBackend,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            worker_concurrency: 2,
            auto_round_limit: 3,
            poll_interval_seconds: 180,
            settlement_timeout_minutes: 30,
            auto_resolve_enabled: false,
            worker_backend: WorkerBackend::OpenCode,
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
        if self.worker_backend == WorkerBackend::Unknown {
            self.worker_backend = WorkerBackend::OpenCode;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec() {
        let s = Settings::default();
        assert_eq!(s.worker_concurrency, 2);
        assert_eq!(s.auto_round_limit, 3);
        assert_eq!(s.poll_interval_seconds, 180);
        assert!(!s.auto_resolve_enabled);
        assert_eq!(s.worker_backend, WorkerBackend::OpenCode);
    }

    #[test]
    fn sanitize_clamps() {
        let mut s = Settings {
            worker_concurrency: 0,
            auto_round_limit: 99,
            poll_interval_seconds: 1,
            settlement_timeout_minutes: 0,
            auto_resolve_enabled: false,
            worker_backend: WorkerBackend::Unknown,
        };
        s.sanitize();
        assert_eq!(s.worker_concurrency, 1);
        assert_eq!(s.auto_round_limit, 20);
        assert_eq!(s.poll_interval_seconds, 5);
        assert_eq!(s.settlement_timeout_minutes, 1);
        assert!(!s.auto_resolve_enabled);
        assert_eq!(s.worker_backend, WorkerBackend::OpenCode);
    }

    #[test]
    fn missing_auto_resolve_field_defaults_to_disabled() {
        // Pre-toggle state files have no such field; they load with
        // auto-resolve OFF, matching `Settings::default()`.
        let s: Settings = serde_json::from_str(
            r#"{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30}"#,
        )
        .unwrap();
        assert!(!s.auto_resolve_enabled);
        assert_eq!(s.worker_backend, WorkerBackend::OpenCode);
    }

    #[test]
    fn unknown_backend_value_falls_back_after_sanitize() {
        // Unknown hand-edited values must not fail the whole state
        // load; sanitize() normalises them to the OpenCode default.
        let mut s: Settings = serde_json::from_str(
            r#"{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30,"worker_backend":"banana"}"#,
        )
        .unwrap();
        s.sanitize();
        assert_eq!(s.worker_backend, WorkerBackend::OpenCode);
    }

    #[test]
    fn non_string_backend_value_falls_back_after_sanitize() {
        // Hand-edited non-string values (number/null/bool) must not
        // fail the load either; they normalise like unknown strings.
        for value in ["42", "null", "true"] {
            let json = format!(
                r#"{{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30,"worker_backend":{value}}}"#
            );
            let mut s: Settings = serde_json::from_str(&json).unwrap();
            s.sanitize();
            assert_eq!(
                s.worker_backend,
                WorkerBackend::OpenCode,
                "{value} must fall back to OpenCode"
            );
        }
    }

    #[test]
    fn backend_selection_roundtrips() {
        let s = Settings {
            worker_backend: WorkerBackend::Copilot,
            ..Default::default()
        };
        let text = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(back.worker_backend, WorkerBackend::Copilot);
    }
}
