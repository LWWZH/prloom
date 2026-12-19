use crate::config::settings::Settings;
use crate::domain::RepositoryId;
use crate::error::{PrloomError, Result};
use crate::tracking::engine::TrackerState;
use crate::worker::backend::WorkerBackend;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerRecord {
    pub worker_id: String,
    pub pr_number: u64,
    pub worktree_path: String,
    pub log_path: String,
    pub status: String,
    pub dispatch_source: String,
    pub started_at: Option<DateTime<Utc>>,
    /// Backend the interrupted worker was running under (recovery
    /// logs only; records are never resumed). Missing in older
    /// files → OpenCode via `serde(default)`.
    #[serde(default)]
    pub backend: WorkerBackend,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedState {
    pub schema_version: u32,
    pub settings: Settings,
    #[serde(default)]
    pub trackers: Vec<TrackerState>,
    #[serde(default)]
    pub worker_registry: Vec<WorkerRecord>,
    #[serde(default)]
    pub last_successful_refresh: Option<DateTime<Utc>>,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            settings: Settings::default(),
            trackers: vec![],
            worker_registry: vec![],
            last_successful_refresh: None,
        }
    }
}

/// `%LOCALAPPDATA%\Prloom` on Windows; `~/.local/share/prloom` elsewhere.
pub fn data_root() -> PathBuf {
    if let Ok(v) = std::env::var("LOCALAPPDATA") {
        if !v.is_empty() {
            return PathBuf::from(v).join("Prloom");
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("prloom");
    }
    PathBuf::from(".prloom-data")
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub struct Storage {
    pub root: PathBuf,
}

impl Storage {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
    pub fn for_repo(repo: &RepositoryId) -> Self {
        Self::new(
            data_root()
                .join(sanitize(&repo.host))
                .join(sanitize(&repo.owner))
                .join(sanitize(&repo.name)),
        )
    }
    pub fn global() -> Self {
        Self::new(data_root())
    }
    pub fn state_path(&self) -> PathBuf {
        self.root.join("state.json")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }
    pub fn worktrees_dir(&self) -> PathBuf {
        self.root.join("worktrees")
    }

    pub fn load(&self) -> Result<PersistedState> {
        let path = self.state_path();
        if !path.exists() {
            return Ok(PersistedState::default());
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| PrloomError::PersistenceFailed(format!("read {}: {e}", path.display())))?;
        let mut state: PersistedState = serde_json::from_str(&text).map_err(|e| {
            PrloomError::PersistenceFailed(format!("corrupt state file {}: {e}", path.display()))
        })?;
        if state.schema_version != SCHEMA_VERSION {
            return Err(PrloomError::PersistenceFailed(format!(
                "unsupported state schema {} (expected {SCHEMA_VERSION})",
                state.schema_version
            )));
        }
        state.settings.sanitize();
        Ok(state)
    }

    /// Atomic save: write to a temp file in the same directory, then rename.
    pub fn save(&self, state: &PersistedState) -> Result<()> {
        std::fs::create_dir_all(&self.root)
            .map_err(|e| PrloomError::PersistenceFailed(e.to_string()))?;
        let tmp = self.root.join("state.json.tmp");
        let dst = self.state_path();
        let text = serde_json::to_string_pretty(state)
            .map_err(|e| PrloomError::PersistenceFailed(e.to_string()))?;
        std::fs::write(&tmp, text)
            .map_err(|e| PrloomError::PersistenceFailed(format!("{}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, &dst).map_err(|e| {
            PrloomError::PersistenceFailed(format!("rename to {}: {e}", dst.display()))
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracking::engine::TrackerState;

    #[test]
    fn roundtrip_and_atomic_save() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_path_buf());
        let mut state = PersistedState::default();
        state.settings.worker_concurrency = 5;
        let mut t = TrackerState::new(9);
        t.auto_rounds_used = 2;
        t.manual_extra_rounds = 1;
        t.last_signature = Some("abc|ci:x".into());
        state.trackers.push(t);
        storage.save(&state).unwrap();
        assert!(!dir.path().join("state.json.tmp").exists());
        let loaded = storage.load().unwrap();
        assert_eq!(loaded.settings.worker_concurrency, 5);
        assert_eq!(loaded.trackers.len(), 1);
        assert_eq!(loaded.trackers[0].auto_rounds_used, 2);
        assert_eq!(loaded.trackers[0].manual_extra_rounds, 1);
        assert_eq!(
            loaded.trackers[0].last_signature.as_deref(),
            Some("abc|ci:x")
        );
    }

    #[test]
    fn corrupt_file_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state.json"), "{not json").unwrap();
        let storage = Storage::new(dir.path().to_path_buf());
        assert!(storage.load().is_err());
    }

    #[test]
    fn auto_off_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_path_buf());
        let mut state = PersistedState::default();
        state.settings.auto_resolve_enabled = false;
        storage.save(&state).unwrap();
        assert!(!storage.load().unwrap().settings.auto_resolve_enabled);
    }

    #[test]
    fn legacy_file_without_auto_field_loads_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_path_buf());
        std::fs::write(
            dir.path().join("state.json"),
            r#"{"schema_version":1,"settings":{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30},"trackers":[],"worker_registry":[]}"#,
        )
        .unwrap();
        assert!(!storage.load().unwrap().settings.auto_resolve_enabled);
    }

    #[test]
    fn legacy_file_without_backend_loads_opencode() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_path_buf());
        std::fs::write(
            dir.path().join("state.json"),
            r#"{"schema_version":1,"settings":{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30,"auto_resolve_enabled":false},"trackers":[],"worker_registry":[{"worker_id":"w1-pr9","pr_number":9,"worktree_path":"/wt","log_path":"/log","status":"Running","dispatch_source":"auto","started_at":null}]}"#,
        )
        .unwrap();
        let loaded = storage.load().unwrap();
        assert_eq!(loaded.settings.worker_backend, WorkerBackend::OpenCode);
        assert_eq!(loaded.worker_registry[0].backend, WorkerBackend::OpenCode);
    }

    #[test]
    fn unknown_backend_value_falls_back_without_failing_load() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_path_buf());
        std::fs::write(
            dir.path().join("state.json"),
            r#"{"schema_version":1,"settings":{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30,"worker_backend":"banana"},"trackers":[],"worker_registry":[]}"#,
        )
        .unwrap();
        assert_eq!(
            storage.load().unwrap().settings.worker_backend,
            WorkerBackend::OpenCode
        );
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_path_buf());
        let s = storage.load().unwrap();
        assert_eq!(s.settings, Settings::default());
    }
}
