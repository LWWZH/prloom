//! Worker executor: worktree -> worker-backend process -> fallback
//! commit/push -> remote verification -> outcome report.
//! Runs as one async task per worker; communicates back through a
//! channel so the TUI loop never blocks on it.

use crate::command::{CommandRunner, kill_process_tree, resolve_program};
use crate::domain::{Evaluation, PullRequestSnapshot};
use crate::git::worktree;
use crate::tracking::engine::{DispatchSource, WorkerOutcome};
use crate::worker::backend::WorkerBackend;
use crate::worker::manager::{WorkerStatus, decide_outcome};
use crate::worker::prompt::build_prompt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone)]
pub enum WorkerEvent {
    Status {
        worker_id: String,
        status: WorkerStatus,
    },
    /// Worker process successfully spawned: the round now counts.
    RoundStarted {
        worker_id: String,
        pr_number: u64,
        source: DispatchSource,
        signature: String,
        pid: Option<u32>,
    },
    /// Background deletion of a finished worker's worktree directory
    /// completed (or failed). Sent after `Finished` so the TUI can
    /// retire its "deleting…" worktree row without delaying settlement.
    /// `error` is `Some` when unregistration and/or directory
    /// deletion failed, carrying the underlying OS/git error text.
    WorktreeDeleted {
        path: PathBuf,
        error: Option<String>,
    },
    Finished {
        worker_id: String,
        pr_number: u64,
        outcome: WorkerOutcome,
        remote_sha: Option<String>,
    },
    Log {
        pr: Option<u64>,
        warn: bool,
        message: String,
    },
}

pub struct WorkerJob {
    pub worker_id: String,
    pub pr: PullRequestSnapshot,
    pub evaluation: Evaluation,
    pub source: DispatchSource,
    pub signature: String,
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub log_path: PathBuf,
    pub push_url: String,
    /// Backend snapshotted from Settings at dispatch time; the
    /// running worker keeps it even if the setting changes.
    pub backend: WorkerBackend,
}

type Tail = Arc<Mutex<Vec<String>>>;

/// Hard bound on one worker run. The prompt already tells the agent
/// to do one fix pass and exit (Prloom tracks CI/review settlement
/// and redispatches), but that is advisory: without this bound an
/// agent that waits on CI/reviews — or is simply stuck — would hold
/// a concurrency slot forever, since the wait loop otherwise only
/// ends on child exit or user cancel. On expiry the worker takes
/// the existing cancel path (process-tree kill); the outcome is
/// still judged by the remote head SHA, so work the agent already
/// pushed settles normally.
const WORKER_TIMEOUT: Duration = Duration::from_secs(60 * 60);

fn worker_timed_out(elapsed: Duration) -> bool {
    elapsed >= WORKER_TIMEOUT
}

/// Prompt text as passed to the spawned CLI. Batch shims
/// (`.cmd`/`.bat`, e.g. npm installs on Windows) cannot receive
/// multi-line arguments — std rejects them ("batch file arguments
/// are invalid") and `cmd.exe` truncates at the first newline —
/// so for shim spawns only, newlines flatten to spaces (the
/// prompt is natural language; its first-line structure is a
/// contract for direct spawns and logs, which keep the original).
fn spawn_prompt(prompt: &str, resolved_program: &Path) -> String {
    let is_batch = resolved_program
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    if is_batch {
        prompt.replace('\n', " ")
    } else {
        prompt.to_string()
    }
}

/// OpenCode job title. Per #42 it carries no round number:
/// provenance lives in Prloom's logs/state, not in worker-visible
/// metadata.
fn job_title(pr_number: u64) -> String {
    format!("prloom-pr-{pr_number}")
}

/// Fallback commit message for leftovers Prloom commits itself.
/// Per #42 no `(round N)` suffix: round provenance is noise in PR
/// history and already recorded in Prloom's logs/state.
fn fallback_commit_message(pr_number: u64) -> String {
    format!("prloom: resolve PR #{pr_number}")
}

/// Unregister the worktree synchronously; delete its (possibly huge)
/// directory tree in the background so worker finalization — and
/// therefore the tracker's Settling record — is never delayed by
/// filesystem deletion of tens of thousands of files. The background
/// task reports completion via `WorktreeDeleted` so the TUI's
/// worktree pane can retire its "deleting…" row (or flag the leftover
/// orphan when deletion fails). Failures are reported with their
/// underlying error text, not collapsed to a boolean: a bare
/// "deletion failed" WARN is undiagnosable (live-verified).
async fn cleanup_async(
    runner: &dyn CommandRunner,
    repo_root: &Path,
    dest: &Path,
    events: UnboundedSender<WorkerEvent>,
) {
    let unregister_error = match worktree::unregister_worktree(runner, repo_root, dest).await {
        Ok(()) => None,
        Err(e) => Some(format!("unregistration failed: {e}")),
    };
    let dest = dest.to_path_buf();
    tokio::spawn(async move {
        let delete_error = match tokio::task::spawn_blocking({
            let dest = dest.clone();
            move || worktree::delete_worktree_dir(&dest)
        })
        .await
        {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(format!("directory deletion failed: {e}")),
            Err(e) => Some(format!("directory deletion task failed: {e}")),
        };
        let error = match (unregister_error, delete_error) {
            (None, None) => None,
            (Some(e), None) | (None, Some(e)) => Some(e),
            (Some(u), Some(d)) => Some(format!("{u}; {d}")),
        };
        let _ = events.send(WorkerEvent::WorktreeDeleted { path: dest, error });
    });
}

fn append_log(path: &Path, line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

async fn pump<R>(reader: R, prefix: &'static str, tail: Tail, log_path: PathBuf)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let stamped = format!("{prefix} {line}");
        if let Ok(mut t) = tail.lock() {
            t.push(stamped.clone());
            if t.len() > 60 {
                let excess = t.len() - 60;
                t.drain(0..excess);
            }
        }
        append_log(&log_path, &stamped);
    }
}

pub async fn run_worker(
    runner: Arc<dyn CommandRunner>,
    job: WorkerJob,
    cancel: Arc<AtomicBool>,
    tail: Tail,
    events: UnboundedSender<WorkerEvent>,
) {
    let pr_number = job.pr.number;
    let wid = job.worker_id.clone();
    let backend_label = job.backend.label();
    let send = |ev: WorkerEvent| {
        let _ = events.send(ev);
    };
    let log = |warn: bool, msg: String| {
        send(WorkerEvent::Log {
            pr: Some(pr_number),
            warn,
            message: msg,
        });
    };

    let finish = |outcome: WorkerOutcome, remote: Option<String>| {
        send(WorkerEvent::Finished {
            worker_id: wid.clone(),
            pr_number,
            outcome,
            remote_sha: remote,
        });
    };

    send(WorkerEvent::Status {
        worker_id: wid.clone(),
        status: WorkerStatus::PreparingWorktree,
    });
    if let Some(parent) = job.log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    append_log(
        &job.log_path,
        &format!("worker {} starting for PR #{pr_number}", job.worker_id),
    );
    append_log(
        &job.log_path,
        &format!("prompt: {}", build_prompt(pr_number, &job.evaluation)),
    );

    // Cancelled before any worktree exists (e.g. user quit while the
    // worker was still queued in PreparingWorktree): the round never
    // counts because the worker CLI never spawned.
    if cancel.load(Ordering::SeqCst) {
        log(
            true,
            format!(
                "worker for PR #{pr_number} cancelled before {backend_label} start (round not counted)"
            ),
        );
        finish(
            WorkerOutcome::InfraFailed {
                message: format!("cancelled before {backend_label} start"),
            },
            None,
        );
        return;
    }

    if let Err(e) = worktree::create_worktree(
        runner.as_ref(),
        &job.repo_root,
        &job.worktree_path,
        &job.push_url,
        &job.pr.head_ref,
        &job.pr.head_sha,
    )
    .await
    {
        log(
            true,
            format!("worktree creation failed for PR #{pr_number}: {e} (round not counted)"),
        );
        cleanup_async(
            runner.as_ref(),
            &job.repo_root,
            &job.worktree_path,
            events.clone(),
        )
        .await;
        finish(
            WorkerOutcome::InfraFailed {
                message: e.to_string(),
            },
            None,
        );
        return;
    }
    send(WorkerEvent::Log {
        pr: Some(pr_number),
        warn: false,
        message: format!("worktree ready: {}", job.worktree_path.display()),
    });

    // Cancelled while the worktree was being created: remove it and
    // finish uncounted rather than spawning the worker just to kill it.
    if cancel.load(Ordering::SeqCst) {
        log(
            true,
            format!(
                "worker for PR #{pr_number} cancelled before {backend_label} start (round not counted)"
            ),
        );
        cleanup_async(
            runner.as_ref(),
            &job.repo_root,
            &job.worktree_path,
            events.clone(),
        )
        .await;
        finish(
            WorkerOutcome::InfraFailed {
                message: format!("cancelled before {backend_label} start"),
            },
            None,
        );
        return;
    }

    send(WorkerEvent::Status {
        worker_id: wid.clone(),
        status: WorkerStatus::Starting,
    });
    let prompt = build_prompt(pr_number, &job.evaluation);
    let title = job_title(pr_number);
    // Long-lived spawn bypasses `command.rs` by design (AGENTS.md);
    // PATH resolution is shared so `.exe` installs spawn directly
    // and npm `.cmd` shims spawn by explicit path on Windows.
    let resolved = resolve_program(job.backend.program());
    let effective_prompt = spawn_prompt(&prompt, &resolved);
    let mut cmd = Command::new(resolved);
    cmd.args(job.backend.build_args(&effective_prompt, &title))
        .current_dir(&job.worktree_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            log(
                true,
                format!(
                    "{backend_label} failed to start for PR #{pr_number}: {e} (round not counted)"
                ),
            );
            cleanup_async(
                runner.as_ref(),
                &job.repo_root,
                &job.worktree_path,
                events.clone(),
            )
            .await;
            finish(
                WorkerOutcome::InfraFailed {
                    message: e.to_string(),
                },
                None,
            );
            return;
        }
    };
    let pid = child.id().unwrap_or(0);
    let spawned_at = Instant::now();
    send(WorkerEvent::RoundStarted {
        worker_id: wid.clone(),
        pr_number,
        source: job.source,
        signature: job.signature.clone(),
        pid: if pid == 0 { None } else { Some(pid) },
    });
    send(WorkerEvent::Status {
        worker_id: wid.clone(),
        status: WorkerStatus::Running,
    });
    send(WorkerEvent::Log {
        pr: Some(pr_number),
        warn: false,
        message: format!("{backend_label} started (pid {pid}) for PR #{pr_number}"),
    });

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut pumps = Vec::new();
    if let Some(out) = stdout {
        let (t, p) = (tail.clone(), job.log_path.clone());
        pumps.push(tokio::spawn(async move { pump(out, "[out]", t, p).await }));
    }
    if let Some(err) = stderr {
        let (t, p) = (tail.clone(), job.log_path.clone());
        pumps.push(tokio::spawn(async move { pump(err, "[err]", t, p).await }));
    }

    let mut cancelled = false;
    let exit_code: Option<i32>;
    loop {
        let user_cancelled = cancel.load(Ordering::SeqCst);
        if !cancelled && (user_cancelled || worker_timed_out(spawned_at.elapsed())) {
            cancelled = true;
            send(WorkerEvent::Status {
                worker_id: wid.clone(),
                status: WorkerStatus::Cancelling,
            });
            if user_cancelled {
                log(true, format!("cancelling worker for PR #{pr_number}"));
            } else {
                log(
                    true,
                    format!(
                        "worker for PR #{pr_number} timed out after {}m; killing it \
                         (Prloom tracks CI/review settlement itself)",
                        WORKER_TIMEOUT.as_secs() / 60
                    ),
                );
            }
            if pid != 0 {
                kill_process_tree(pid).await;
            }
        }
        match tokio::time::timeout(std::time::Duration::from_millis(200), child.wait()).await {
            Ok(Ok(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(Err(_)) => {
                exit_code = None;
                break;
            }
            Err(_) => {
                if cancelled {
                    // Give the killed child a moment, then stop waiting.
                    match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
                        .await
                    {
                        Ok(Ok(s)) => exit_code = s.code(),
                        _ => exit_code = None,
                    }
                    break;
                }
            }
        }
    }
    // Bounded: a grandchild that survived the tree-kill while holding
    // the stdout/stderr pipe open must not hang finalization (and
    // therefore app shutdown) forever.
    for mut p in pumps {
        match tokio::time::timeout(std::time::Duration::from_secs(5), &mut p).await {
            Ok(_) => {}
            Err(_) => {
                p.abort();
                let _ = p.await;
            }
        }
    }

    send(WorkerEvent::Status {
        worker_id: wid.clone(),
        status: WorkerStatus::Finalizing,
    });
    let mut push_failed = false;
    if !cancelled {
        // Prloom fallback: commit leftovers and push to the PR head ref.
        let msg = fallback_commit_message(pr_number);
        if let Err(e) = worktree::commit_and_push(
            runner.as_ref(),
            &job.worktree_path,
            &job.push_url,
            &job.pr.head_ref,
            &msg,
        )
        .await
        {
            push_failed = true;
            log(true, format!("push failed for PR #{pr_number}: {e}"));
        } else {
            log(
                false,
                format!(
                    "changes pushed to {}:{}",
                    job.pr.head_owner.clone().unwrap_or_default(),
                    job.pr.head_ref
                ),
            );
        }
    }

    let remote_sha = worktree::remote_head_sha(runner.as_ref(), &job.push_url, &job.pr.head_ref)
        .await
        .ok()
        .flatten();
    let outcome = decide_outcome(
        &job.pr.head_sha,
        remote_sha.as_deref(),
        exit_code,
        cancelled,
        push_failed,
    );
    log(
        !matches!(outcome, WorkerOutcome::PushedNewSha { .. }),
        format!(
            "worker finished PR #{pr_number}: {} (exit {exit_code:?}, remote {})",
            outcome.stop_reason(),
            remote_sha.as_deref().unwrap_or("-")
        ),
    );

    cleanup_async(
        runner.as_ref(),
        &job.repo_root,
        &job.worktree_path,
        events.clone(),
    )
    .await;
    log(
        false,
        format!("worktree for PR #{pr_number} unregistered; directory deletion runs in background"),
    );
    finish(outcome, remote_sha);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_prompt_flattens_newlines_only_for_batch_shims() {
        let prompt = "Resolve PR #42: conflict\n\nOne pass only.";
        assert_eq!(
            spawn_prompt(prompt, Path::new("claude.cmd")),
            "Resolve PR #42: conflict  One pass only."
        );
        assert_eq!(
            spawn_prompt(prompt, Path::new("claude.BAT")),
            "Resolve PR #42: conflict  One pass only."
        );
        // Direct spawns keep the prompt (and its first line) intact.
        assert_eq!(spawn_prompt(prompt, Path::new("claude.exe")), prompt);
        assert_eq!(spawn_prompt(prompt, Path::new("claude")), prompt);
    }

    #[test]
    fn job_title_and_fallback_commit_message_carry_no_round() {
        // Per #42: exact strings pinned so a round suffix cannot creep back.
        assert_eq!(job_title(42), "prloom-pr-42");
        assert_eq!(fallback_commit_message(42), "prloom: resolve PR #42");
    }

    #[test]
    fn worker_timeout_boundary() {
        assert!(!worker_timed_out(Duration::ZERO));
        assert!(!worker_timed_out(WORKER_TIMEOUT - Duration::from_secs(1)));
        assert!(worker_timed_out(WORKER_TIMEOUT));
        assert!(worker_timed_out(WORKER_TIMEOUT + Duration::from_secs(1)));
        assert_eq!(WORKER_TIMEOUT, Duration::from_secs(3600));
    }
}
