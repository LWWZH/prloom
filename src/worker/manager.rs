use crate::tracking::engine::DispatchSource;
use crate::worker::backend::WorkerBackend;
use chrono::{DateTime, Utc};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Completed/Failed/Cancelled are terminal labels used in records/logs.
pub enum WorkerStatus {
    Queued,
    PreparingWorktree,
    Starting,
    Running,
    Cancelling,
    Finalizing,
    Completed,
    Failed,
    Cancelled,
}

impl WorkerStatus {
    pub fn label(&self) -> &'static str {
        match self {
            WorkerStatus::Queued => "Queued",
            WorkerStatus::PreparingWorktree => "Preparing worktree",
            WorkerStatus::Starting => "Starting",
            WorkerStatus::Running => "Running",
            WorkerStatus::Cancelling => "Cancelling",
            WorkerStatus::Finalizing => "Finalizing",
            WorkerStatus::Completed => "Completed",
            WorkerStatus::Failed => "Failed",
            WorkerStatus::Cancelled => "Cancelled",
        }
    }
    pub fn is_running(&self) -> bool {
        matches!(
            self,
            WorkerStatus::PreparingWorktree
                | WorkerStatus::Starting
                | WorkerStatus::Running
                | WorkerStatus::Cancelling
                | WorkerStatus::Finalizing
        )
    }
}

#[derive(Debug, Clone)]
pub struct QueuedDispatch {
    pub pr_number: u64,
    pub source: DispatchSource,
    pub enqueued_at: DateTime<Utc>,
    /// Snapshot category labels at enqueue time, for display only.
    /// The real decision is always revalidated at start time (§10.2).
    pub categories: String,
}

pub struct WorkerInfo {
    pub id: String,
    pub pr_number: u64,
    pub source: DispatchSource,
    pub reasons: Vec<String>,
    pub dispatch_reasons: Vec<crate::domain::ActionableReason>,
    pub dispatch_sha: String,
    pub started_at: DateTime<Utc>,
    pub status: WorkerStatus,
    pub worktree_path: PathBuf,
    pub log_path: PathBuf,
    /// Last lines of worker output, newest at the end (cap 60).
    pub tail: Arc<Mutex<Vec<String>>>,
    pub cancel: Arc<AtomicBool>,
    pub round_label: String,
    /// Backend snapshotted at start time; immune to later setting
    /// changes for the life of this worker.
    pub backend: WorkerBackend,
    /// PID of the spawned worker process, once known. Used by the
    /// shutdown force path to tree-kill stragglers whose executor task
    /// has not reported `Finished` within the grace period.
    pub pid: Option<u32>,
}

impl WorkerInfo {
    pub fn duration(&self, now: DateTime<Utc>) -> chrono::Duration {
        now.signed_duration_since(self.started_at)
    }
}

/// Pure outcome decision from observed facts (spec §10.8): the remote
/// head is the ground truth, not the process exit code.
pub fn decide_outcome(
    dispatch_sha: &str,
    remote_sha: Option<&str>,
    exit_code: Option<i32>,
    cancelled: bool,
    push_failed: bool,
) -> crate::tracking::engine::WorkerOutcome {
    use crate::tracking::engine::WorkerOutcome::*;
    let moved = remote_sha.map(|s| s != dispatch_sha).unwrap_or(false);
    match (moved, cancelled, push_failed) {
        (true, true, _) => CancelledAfterPush {
            remote_sha: remote_sha.unwrap().to_string(),
        },
        (true, false, _) => PushedNewSha {
            remote_sha: remote_sha.unwrap().to_string(),
        },
        (false, true, _) => CancelledNoPush,
        (false, false, true) => PushRejected {
            remote_sha: remote_sha.map(|s| s.to_string()),
        },
        (false, false, false) => {
            if exit_code == Some(0) {
                NoChanges
            } else {
                CrashedNoPush
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracking::engine::WorkerOutcome;

    #[test]
    fn remote_moved_is_success_even_on_crash_exit() {
        let o = decide_outcome("a", Some("b"), Some(1), false, false);
        assert!(matches!(o, WorkerOutcome::PushedNewSha { .. }));
    }
    #[test]
    fn clean_exit_without_push_is_no_changes() {
        assert_eq!(
            decide_outcome("a", Some("a"), Some(0), false, false),
            WorkerOutcome::NoChanges
        );
    }
    #[test]
    fn crash_without_push() {
        assert_eq!(
            decide_outcome("a", Some("a"), Some(2), false, false),
            WorkerOutcome::CrashedNoPush
        );
    }
    #[test]
    fn cancelled_after_push_settles() {
        assert!(matches!(
            decide_outcome("a", Some("b"), None, true, false),
            WorkerOutcome::CancelledAfterPush { .. }
        ));
    }
    #[test]
    fn cancelled_before_push_suppressed() {
        assert_eq!(
            decide_outcome("a", Some("a"), None, true, false),
            WorkerOutcome::CancelledNoPush
        );
    }
    #[test]
    fn rejected_push_reported() {
        assert!(matches!(
            decide_outcome("a", Some("a"), Some(0), false, true),
            WorkerOutcome::PushRejected { .. }
        ));
    }
}
