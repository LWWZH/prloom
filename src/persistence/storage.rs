use crate::config::settings::Settings;
use crate::domain::RepositoryId;
use crate::error::{PrloomError, Result};
use crate::tracking::engine::TrackerState;
use crate::worker::backend::WorkerBackend;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: u32 = 1;

/// The default GitHub host. Per-repo roots under this host omit the
/// host segment (`<owner>/<repo>`); any other host (GitHub
/// Enterprise) keeps it (`<host>/<owner>/<repo>`) so the same
/// owner/repo on different hosts never collides (#19). Host
/// comparison is case-insensitive; `RepositoryId` parsing and push
/// URLs are unaffected — this is purely the on-disk layout.
const DEFAULT_HOST: &str = "github.com";

fn is_default_host(host: &str) -> bool {
    host.eq_ignore_ascii_case(DEFAULT_HOST)
}

/// New-layout per-repo root under `base` for `repo`.
fn repo_root_under(base: &Path, repo: &RepositoryId) -> PathBuf {
    if is_default_host(&repo.host) {
        base.join(sanitize(&repo.owner)).join(sanitize(&repo.name))
    } else {
        base.join(sanitize(&repo.host))
            .join(sanitize(&repo.owner))
            .join(sanitize(&repo.name))
    }
}

/// Pre-#19 per-repo root (host always present), for migration and
/// the legacy worktree scan. `None` for non-default hosts, whose
/// layout did not change. The parsed host spelling is preserved so
/// the legacy directory is found as-is on case-sensitive filesystems.
fn legacy_repo_root_under(base: &Path, repo: &RepositoryId) -> Option<PathBuf> {
    if is_default_host(&repo.host) {
        Some(
            base.join(sanitize(&repo.host))
                .join(sanitize(&repo.owner))
                .join(sanitize(&repo.name)),
        )
    } else {
        None
    }
}

/// Outcome of [`Storage::migrate_state_from`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateMigration {
    /// Legacy `state.json` was renamed into the new root.
    Migrated,
    /// Both a new and a legacy `state.json` exist; the new one wins
    /// and the legacy root is left in place.
    BothPresent,
    /// Nothing to do (no legacy state, or new state already present
    /// with no legacy file).
    NothingToMigrate,
}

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
    if let Ok(v) = std::env::var("LOCALAPPDATA")
        && !v.is_empty()
    {
        return PathBuf::from(v).join("Prloom");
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
        Self::new(repo_root_under(&data_root(), repo))
    }
    /// The pre-#19 root for `repo` (`<host>/<owner>/<repo>`), if the
    /// layout changed for it (default host only). Used to migrate
    /// `state.json` and to keep scanning legacy worktrees.
    pub fn legacy_for_repo(repo: &RepositoryId) -> Option<Self> {
        legacy_repo_root_under(&data_root(), repo).map(Self::new)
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

    /// One-time #19 migration: rename the legacy root's `state.json`
    /// into this (new-layout) root. Only `state.json` moves — never
    /// `worktrees/`, whose trees and git registrations
    /// (`WorkerRecord.worktree_path`, admin `gitdir` files) hold
    /// absolute legacy paths that startup recovery and the legacy
    /// worktree scan still rely on. Legacy `logs/` likewise stays
    /// put. New and legacy roots share `data_root()`, so the rename
    /// is same-volume. Idempotent; `SCHEMA_VERSION` is unchanged.
    pub fn migrate_state_from(&self, legacy: &Storage) -> Result<StateMigration> {
        let new_path = self.state_path();
        let legacy_path = legacy.state_path();
        if new_path.exists() {
            return Ok(if legacy_path.exists() {
                StateMigration::BothPresent
            } else {
                StateMigration::NothingToMigrate
            });
        }
        if !legacy_path.exists() {
            return Ok(StateMigration::NothingToMigrate);
        }
        std::fs::create_dir_all(&self.root)
            .map_err(|e| PrloomError::PersistenceFailed(e.to_string()))?;
        std::fs::rename(&legacy_path, &new_path).map_err(|e| {
            PrloomError::PersistenceFailed(format!(
                "migrate state {} -> {}: {e}",
                legacy_path.display(),
                new_path.display()
            ))
        })?;
        Ok(StateMigration::Migrated)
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
    fn legacy_file_without_categories_loads_all_kinds_and_narrowed_roundtrips() {
        use crate::config::settings::{AutoResolveKind, default_auto_resolve_categories};
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_path_buf());
        // Pre-#43 file (AUTO ON, no categories field): loads with the
        // full scope, so behaviour is unchanged.
        std::fs::write(
            dir.path().join("state.json"),
            r#"{"schema_version":1,"settings":{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30,"auto_resolve_enabled":true},"trackers":[],"worker_registry":[]}"#,
        )
        .unwrap();
        let loaded = storage.load().unwrap();
        assert!(loaded.settings.auto_resolve_enabled);
        assert_eq!(
            loaded.settings.auto_resolve_categories,
            default_auto_resolve_categories()
        );
        // A narrowed scope persists across save/load.
        let mut state = PersistedState::default();
        state.settings.auto_resolve_enabled = true;
        state.settings.auto_resolve_categories = vec![AutoResolveKind::CiFailed];
        storage.save(&state).unwrap();
        let loaded = storage.load().unwrap();
        assert_eq!(
            loaded.settings.auto_resolve_categories,
            vec![AutoResolveKind::CiFailed]
        );
        assert!(loaded.settings.auto_resolve_is_narrowed());
        // Unknown hand-edited kind values never fail the load.
        std::fs::write(
            dir.path().join("state.json"),
            r#"{"schema_version":1,"settings":{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30,"auto_resolve_enabled":true,"auto_resolve_categories":["ci_failed","banana",42]},"trackers":[],"worker_registry":[]}"#,
        )
        .unwrap();
        let loaded = storage.load().unwrap();
        assert_eq!(
            loaded.settings.auto_resolve_categories,
            vec![AutoResolveKind::CiFailed],
            "load sanitizes: unknown entries dropped, known kinds kept"
        );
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

    fn repo(host: &str, owner: &str, name: &str) -> crate::domain::RepositoryId {
        crate::domain::RepositoryId::new(host, owner, name)
    }

    #[test]
    fn github_com_host_is_omitted_from_repo_root() {
        let base = Path::new("/data");
        assert_eq!(
            repo_root_under(base, &repo("github.com", "LWWZH", "prloom")),
            Path::new("/data").join("LWWZH").join("prloom")
        );
    }

    #[test]
    fn github_com_host_omission_is_case_insensitive() {
        let base = Path::new("/data");
        for host in ["GitHub.com", "GITHUB.COM", "gITHUB.cOm"] {
            assert_eq!(
                repo_root_under(base, &repo(host, "owner", "repo")),
                Path::new("/data").join("owner").join("repo"),
                "host {host} should be omitted"
            );
        }
    }

    #[test]
    fn enterprise_host_is_kept_in_repo_root() {
        let base = Path::new("/data");
        assert_eq!(
            repo_root_under(base, &repo("git.corp.example", "group", "repo")),
            Path::new("/data")
                .join("git.corp.example")
                .join("group")
                .join("repo")
        );
    }

    #[test]
    fn repo_root_sanitizes_segments_in_both_layouts() {
        let base = Path::new("/data");
        // Spaces/slashes in owner/host cannot smuggle extra depth.
        assert_eq!(
            repo_root_under(base, &repo("github.com", "my owner", "my/repo")),
            Path::new("/data").join("my_owner").join("my_repo")
        );
        assert_eq!(
            repo_root_under(base, &repo("git corp.example", "my owner", "repo")),
            Path::new("/data")
                .join("git_corp.example")
                .join("my_owner")
                .join("repo")
        );
    }

    #[test]
    fn legacy_root_exists_only_for_default_host() {
        let base = Path::new("/data");
        let legacy = legacy_repo_root_under(base, &repo("github.com", "owner", "repo"))
            .expect("github.com keeps a legacy root");
        assert_eq!(
            legacy,
            Path::new("/data")
                .join("github.com")
                .join("owner")
                .join("repo")
        );
        assert_ne!(
            legacy,
            repo_root_under(base, &repo("github.com", "owner", "repo"))
        );
        // Case-insensitive default-host check; spelling preserved.
        let legacy_mixed =
            legacy_repo_root_under(base, &repo("GitHub.COM", "owner", "repo")).unwrap();
        assert_eq!(
            legacy_mixed,
            Path::new("/data")
                .join("GitHub.COM")
                .join("owner")
                .join("repo")
        );
        assert_eq!(
            legacy_repo_root_under(base, &repo("git.corp.example", "owner", "repo")),
            None
        );
    }

    #[test]
    fn migration_moves_state_only_when_new_absent() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = Storage::new(dir.path().join("github.com").join("o").join("r"));
        let new = Storage::new(dir.path().join("o").join("r"));
        let mut state = PersistedState::default();
        state.settings.worker_concurrency = 7;
        let mut t = TrackerState::new(9);
        t.auto_rounds_used = 2;
        state.trackers.push(t);
        legacy.save(&state).unwrap();
        // Sentinels proving only state.json moves.
        std::fs::create_dir_all(legacy.worktrees_dir().join("w1-pr9-1")).unwrap();
        std::fs::create_dir_all(legacy.logs_dir()).unwrap();
        std::fs::write(legacy.logs_dir().join("worker-w1.log"), "old").unwrap();

        assert_eq!(
            new.migrate_state_from(&legacy).unwrap(),
            StateMigration::Migrated
        );
        assert!(!legacy.state_path().exists());
        let loaded = new.load().unwrap();
        assert_eq!(loaded.settings.worker_concurrency, 7);
        assert_eq!(loaded.trackers.len(), 1);
        assert_eq!(loaded.trackers[0].auto_rounds_used, 2);
        assert!(legacy.worktrees_dir().join("w1-pr9-1").exists());
        assert!(legacy.logs_dir().join("worker-w1.log").exists());
        // Idempotent: a second run has nothing left to migrate.
        assert_eq!(
            new.migrate_state_from(&legacy).unwrap(),
            StateMigration::NothingToMigrate
        );
    }

    #[test]
    fn migration_new_wins_when_both_present() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = Storage::new(dir.path().join("github.com").join("o").join("r"));
        let new = Storage::new(dir.path().join("o").join("r"));
        let mut legacy_state = PersistedState::default();
        legacy_state.settings.worker_concurrency = 5;
        let mut new_state = PersistedState::default();
        new_state.settings.worker_concurrency = 9;
        legacy.save(&legacy_state).unwrap();
        new.save(&new_state).unwrap();

        assert_eq!(
            new.migrate_state_from(&legacy).unwrap(),
            StateMigration::BothPresent
        );
        assert_eq!(new.load().unwrap().settings.worker_concurrency, 9);
        assert!(
            legacy.state_path().exists(),
            "legacy file must be left untouched when the new root wins"
        );
        assert_eq!(legacy.load().unwrap().settings.worker_concurrency, 5);
    }

    #[test]
    fn migration_noop_when_neither_exists() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = Storage::new(dir.path().join("github.com").join("o").join("r"));
        let new = Storage::new(dir.path().join("o").join("r"));
        assert_eq!(
            new.migrate_state_from(&legacy).unwrap(),
            StateMigration::NothingToMigrate
        );
        assert!(!new.state_path().exists());
    }
}
