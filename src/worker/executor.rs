//! Worker executor: worktree -> OpenCode process -> fallback
//! commit/push -> remote verification -> outcome report.
//! Runs as one async task per worker; communicates back through a
//! channel so the TUI loop never blocks on it.

use crate::command::{kill_process_tree, CommandRunner};
use crate::domain::{Evaluation, PullRequestSnapshot};
use crate::git::worktree;
use crate::tracking::engine::{DispatchSource, WorkerOutcome};
use crate::worker::manager::{decide_outcome, WorkerStatus};
use crate::worker::prompt::build_prompt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone)]
pub enum WorkerEvent {
    Status {
        worker_id: String,
        status: WorkerStatus,
    },
    /// OpenCode process successfully spawned: the round now counts.
    RoundStarted {
        worker_id: String,
        pr_number: u64,
        source: DispatchSource,
        signature: String,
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
    pub finished_round: u32,
}

type Tail = Arc<Mutex<Vec<String>>>;

/// Unregister the worktree synchronously; delete its (possibly huge)
/// directory tree in the background so worker finalization — and
/// therefore the tracker's Settling record — is never delayed by
/// filesystem deletion of tens of thousands of files.
async fn cleanup_async(runner: &dyn CommandRunner, repo_root: &Path, dest: &Path) {
    worktree::unregister_worktree(runner, repo_root, dest).await;
    let dest = dest.to_path_buf();
    tokio::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || worktree::delete_worktree_dir(&dest)).await;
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
        cleanup_async(runner.as_ref(), &job.repo_root, &job.worktree_path).await;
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

    send(WorkerEvent::Status {
        worker_id: wid.clone(),
        status: WorkerStatus::Starting,
    });
    let prompt = build_prompt(pr_number, &job.evaluation);
    let title = format!("prloom-pr-{pr_number}-r{}", job.finished_round);
    let mut cmd = Command::new("opencode");
    cmd.args([
        "run", "--auto", "--format", "json", "--title", &title, &prompt,
    ])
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
                format!("OpenCode failed to start for PR #{pr_number}: {e} (round not counted)"),
            );
            cleanup_async(runner.as_ref(), &job.repo_root, &job.worktree_path).await;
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
    send(WorkerEvent::RoundStarted {
        worker_id: wid.clone(),
        pr_number,
        source: job.source,
        signature: job.signature.clone(),
    });
    send(WorkerEvent::Status {
        worker_id: wid.clone(),
        status: WorkerStatus::Running,
    });
    send(WorkerEvent::Log {
        pr: Some(pr_number),
        warn: false,
        message: format!("OpenCode started (pid {pid}) for PR #{pr_number}"),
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
        if cancel.load(Ordering::SeqCst) && !cancelled {
            cancelled = true;
            send(WorkerEvent::Status {
                worker_id: wid.clone(),
                status: WorkerStatus::Cancelling,
            });
            log(true, format!("cancelling worker for PR #{pr_number}"));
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
    for p in pumps {
        let _ = p.await;
    }

    send(WorkerEvent::Status {
        worker_id: wid.clone(),
        status: WorkerStatus::Finalizing,
    });
    let mut push_failed = false;
    if !cancelled {
        // Prloom fallback: commit leftovers and push to the PR head ref.
        let msg = format!(
            "prloom: resolve PR #{pr_number} (round {})",
            job.finished_round
        );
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

    cleanup_async(runner.as_ref(), &job.repo_root, &job.worktree_path).await;
    log(
        false,
        format!("worktree for PR #{pr_number} unregistered; directory deletion runs in background"),
    );
    finish(outcome, remote_sha);
}
