use crate::command::{CommandRunner, CommandSpec};
use crate::error::{PrloomError, Result};
use std::path::{Path, PathBuf};

fn spec(program: &str, args: Vec<String>, cwd: Option<PathBuf>, timeout: u64) -> CommandSpec {
    let mut s = CommandSpec::new(program, args).with_timeout(timeout);
    if let Some(c) = cwd {
        s = s.with_cwd(c);
    }
    s
}

async fn run_ok(
    runner: &dyn CommandRunner,
    s: &CommandSpec,
    err: impl Fn(String) -> PrloomError,
) -> Result<String> {
    let out = runner.execute(s).await?;
    if out.success() {
        Ok(out.stdout)
    } else {
        Err(err(format!("{} {}", out.stderr.trim(), out.stdout.trim())
            .trim()
            .to_string()))
    }
}

/// Directory used as an empty `core.hooksPath` for Prloom's own git
/// operations. Repo hooks (e.g. a prek `post-checkout` hook generated
/// inside some earlier worktree whose backing binary later vanished)
/// must not be able to veto worktree creation with a non-zero exit
/// after the checkout itself succeeded — live-verified failure mode.
fn no_hooks_dir(dest: &Path) -> PathBuf {
    let root = dest
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = root.join("no-hooks");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn no_hooks_args(dest: &Path) -> Vec<String> {
    vec![
        "-c".into(),
        format!("core.hooksPath={}", no_hooks_dir(dest).display()),
    ]
}

async fn worktree_head(runner: &dyn CommandRunner, dest: &Path) -> Option<String> {
    if !dest.exists() {
        return None;
    }
    let out = runner
        .execute(&spec(
            "git",
            vec!["rev-parse".into(), "HEAD".into()],
            Some(dest.to_path_buf()),
            30,
        ))
        .await
        .ok()?;
    if out.success() {
        Some(out.stdout.trim().to_string())
    } else {
        None
    }
}

/// Fetch the PR head ref into the local repo, then create a detached
/// worktree at the exact head SHA. The user's checkout and branches are
/// never touched. Success is verified by the resulting HEAD, not by
/// the exit code alone (hooks can fail after a complete checkout).
pub async fn create_worktree(
    runner: &dyn CommandRunner,
    repo_root: &Path,
    dest: &Path,
    head_url: &str,
    head_ref: &str,
    head_sha: &str,
) -> Result<()> {
    run_ok(
        runner,
        &spec(
            "git",
            vec!["fetch".into(), head_url.into(), head_ref.into()],
            Some(repo_root.to_path_buf()),
            180,
        ),
        |m| PrloomError::BranchCheckoutFailed(format!("fetch {head_ref} from {head_url}: {m}")),
    )
    .await?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| PrloomError::WorktreeCreationFailed(e.to_string()))?;
    }
    // Prefer the exact SHA; fall back to FETCH_HEAD if the object layout differs.
    // Hooks are disabled for this operation (see no_hooks_dir) and the
    // result is verified by HEAD below.
    let mut add_args = no_hooks_args(dest);
    add_args.extend([
        "worktree".into(),
        "add".into(),
        "--detach".into(),
        dest.to_string_lossy().into_owned(),
        head_sha.into(),
    ]);
    let add = run_ok(
        runner,
        &spec("git", add_args, Some(repo_root.to_path_buf()), 180),
        PrloomError::WorktreeCreationFailed,
    )
    .await;
    if add.is_err() {
        // Checkout may have completed despite a non-zero exit (hook
        // failures). Accept if HEAD is exactly the requested SHA.
        if worktree_head(runner, dest).await.as_deref() == Some(head_sha) {
            return Ok(());
        }
        let mut fb_args = no_hooks_args(dest);
        fb_args.extend([
            "worktree".into(),
            "add".into(),
            "--detach".into(),
            dest.to_string_lossy().into_owned(),
            "FETCH_HEAD".into(),
        ]);
        let fb = run_ok(
            runner,
            &spec("git", fb_args, Some(repo_root.to_path_buf()), 180),
            PrloomError::WorktreeCreationFailed,
        )
        .await;
        if let Err(e) = fb {
            if worktree_head(runner, dest).await.as_deref() == Some(head_sha) {
                return Ok(());
            }
            return Err(e);
        }
    }
    Ok(())
}

/// Quick git-side cleanup only: unregister the worktree and prune.
/// Directory deletion is deliberately separate (see
/// [`delete_worktree_dir`]) because removing tens of thousands of
/// files (agent-installed `node_modules`) can take minutes — doing
/// it inline during startup recovery made the TUI present as a
/// minutes-long black screen (live-verified).
pub async fn unregister_worktree(runner: &dyn CommandRunner, repo_root: &Path, dest: &Path) {
    // Double --force: an interrupted `worktree add` leaves the new
    // worktree locked with reason "initializing", which a single
    // --force refuses to remove (live-verified).
    let _ = runner
        .execute(&spec(
            "git",
            vec![
                "worktree".into(),
                "remove".into(),
                "--force".into(),
                "--force".into(),
                dest.to_string_lossy().into_owned(),
            ],
            Some(repo_root.to_path_buf()),
            60,
        ))
        .await;
    let _ = runner
        .execute(&spec(
            "git",
            vec!["worktree".into(), "prune".into()],
            Some(repo_root.to_path_buf()),
            30,
        ))
        .await;
}

/// One entry from `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredWorktree {
    pub path: PathBuf,
    /// Git marks registrations whose directory has vanished `prunable`.
    pub prunable: bool,
}

/// Parse `git worktree list --porcelain` output. Entry paths are the
/// rest of the `worktree ` line, so paths containing spaces survive.
fn parse_worktree_list(text: &str) -> Vec<RegisteredWorktree> {
    let mut out: Vec<RegisteredWorktree> = Vec::new();
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            out.push(RegisteredWorktree {
                path: PathBuf::from(path.trim()),
                prunable: false,
            });
        } else if line.starts_with("prunable") {
            if let Some(last) = out.last_mut() {
                last.prunable = true;
            }
        }
    }
    out
}

/// List every worktree registration git knows about for this repo.
/// Callers filter to the paths they own (Prloom storage root); the
/// user's own manual worktrees elsewhere must never be touched.
pub async fn list_worktrees(
    runner: &dyn CommandRunner,
    repo_root: &Path,
) -> Result<Vec<RegisteredWorktree>> {
    let out = run_ok(
        runner,
        &spec(
            "git",
            vec!["worktree".into(), "list".into(), "--porcelain".into()],
            Some(repo_root.to_path_buf()),
            30,
        ),
        PrloomError::WorktreeCreationFailed,
    )
    .await?;
    Ok(parse_worktree_list(&out))
}

/// Blocking directory deletion for a worktree tree. Call via
/// `tokio::task::spawn_blocking`, never inline on an async path.
pub fn delete_worktree_dir(dest: &Path) -> std::io::Result<()> {
    if dest.exists() {
        remove_dir_all_long(dest)
    } else {
        Ok(())
    }
}

/// Delete a directory tree even when it contains very deep paths
/// (agent-installed `node_modules` easily exceeds MAX_PATH=260 on
/// Windows). Uses the verbatim `\\?\` prefix there; plain call elsewhere.
fn remove_dir_all_long(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let verbatim = PathBuf::from(format!(r"\\?\{}", path.display()));
        match std::fs::remove_dir_all(&verbatim) {
            Ok(()) => Ok(()),
            Err(e) => {
                // Fall through to the plain attempt before giving up.
                let plain = std::fs::remove_dir_all(path);
                if plain.is_ok() {
                    return Ok(());
                }
                Err(e)
            }
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_dir_all(path)
    }
}

pub async fn remote_head_sha(
    runner: &dyn CommandRunner,
    url: &str,
    head_ref: &str,
) -> Result<Option<String>> {
    let out = run_ok(
        runner,
        &spec(
            "git",
            vec![
                "ls-remote".into(),
                url.into(),
                format!("refs/heads/{head_ref}"),
            ],
            None,
            60,
        ),
        |m| PrloomError::GitHubFetchFailed(format!("ls-remote: {m}")),
    )
    .await?;
    Ok(out.split_whitespace().next().map(|s| s.to_string()))
}

pub async fn worktree_dirty(runner: &dyn CommandRunner, worktree: &Path) -> Result<bool> {
    let out = run_ok(
        runner,
        &spec(
            "git",
            vec!["status".into(), "--porcelain".into()],
            Some(worktree.to_path_buf()),
            60,
        ),
        |m| PrloomError::WorktreeCreationFailed(format!("git status: {m}")),
    )
    .await?;
    Ok(out.lines().any(|l| !l.trim().is_empty()))
}

/// Commit every pending change in the worktree (Prloom fallback, spec
/// §10.8) and push `HEAD:<head_ref>` to the PR head repository.
/// Never force-pushes.
pub async fn commit_and_push(
    runner: &dyn CommandRunner,
    worktree: &Path,
    push_url: &str,
    head_ref: &str,
    message: &str,
) -> Result<()> {
    if worktree_dirty(runner, worktree).await? {
        run_ok(
            runner,
            &spec(
                "git",
                vec!["add".into(), "-A".into()],
                Some(worktree.to_path_buf()),
                120,
            ),
            |m| PrloomError::WorktreeCreationFailed(format!("git add: {m}")),
        )
        .await?;
        // Hooks disabled for Prloom's own fallback commit: a broken repo
        // hook must not veto the safety-net commit (the agent's own
        // commits during its session still run whatever hooks exist).
        let mut commit_args = no_hooks_args(worktree);
        commit_args.extend(["commit".into(), "-m".into(), message.into()]);
        run_ok(
            runner,
            &spec("git", commit_args, Some(worktree.to_path_buf()), 120),
            |m| PrloomError::WorktreeCreationFailed(format!("git commit: {m}")),
        )
        .await?;
    }
    let out = runner
        .execute(&spec(
            "git",
            vec!["push".into(), push_url.into(), format!("HEAD:{head_ref}")],
            Some(worktree.to_path_buf()),
            300,
        ))
        .await?;
    if out.success() {
        Ok(())
    } else {
        Err(PrloomError::PushRejected(
            format!("{} {}", out.stderr.trim(), out.stdout.trim())
                .trim()
                .to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::fake::FakeRunner;
    use crate::command::CommandOutput;

    #[tokio::test]
    async fn remote_head_sha_parses_ls_remote() {
        let r = FakeRunner::new();
        r.on(
            "git",
            CommandOutput {
                code: Some(0),
                stdout: "abc123\trefs/heads/fix\n".into(),
                stderr: String::new(),
            },
        );
        let sha = remote_head_sha(&r, "https://github.com/o/r.git", "fix")
            .await
            .unwrap();
        assert_eq!(sha.as_deref(), Some("abc123"));
    }

    #[test]
    fn parse_worktree_list_handles_spaces_and_prunable() {
        let text = "worktree /repo/main\nHEAD abc123\nbranch refs/heads/main\n\nworktree /repo/wt with space\nHEAD def456\nlocked initializing\n\nworktree /repo/gone\nHEAD 789abc\nprunable gitdir file points to non-existent location\n";
        let got = parse_worktree_list(text);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].path, PathBuf::from("/repo/main"));
        assert!(!got[0].prunable);
        assert_eq!(got[1].path, PathBuf::from("/repo/wt with space"));
        assert!(!got[1].prunable);
        assert_eq!(got[2].path, PathBuf::from("/repo/gone"));
        assert!(got[2].prunable);
    }

    #[tokio::test]
    async fn list_worktrees_runs_porcelain() {
        let r = FakeRunner::new();
        r.on(
            "git",
            CommandOutput {
                code: Some(0),
                stdout: "worktree /r/a\nHEAD x\nbranch refs/heads/a\n".into(),
                stderr: String::new(),
            },
        );
        let got = list_worktrees(&r, Path::new("/r")).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, PathBuf::from("/r/a"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_match_across_separators() {
        // `git worktree list --porcelain` emits forward slashes on
        // Windows (C:/…) while Prloom's storage paths use backslashes;
        // the scan's under-root filter and disk matching rely on
        // Path comparing equal across separator styles.
        let git_path = PathBuf::from("C:/data/worktrees/pr1-test");
        let our_path = PathBuf::from(r"C:\data\worktrees\pr1-test");
        assert_eq!(git_path, our_path);
        assert!(git_path.starts_with(Path::new(r"C:\data\worktrees")));
        assert!(our_path.starts_with(Path::new("C:/data/worktrees")));
    }

    #[tokio::test]
    async fn failing_git_command_is_an_error() {
        let r = FakeRunner::new();
        r.on(
            "git",
            CommandOutput {
                code: Some(1),
                stdout: String::new(),
                stderr: "rejected".into(),
            },
        );
        assert!(remote_head_sha(&r, "u", "b").await.is_err());
        assert!(commit_and_push(&r, Path::new("."), "u", "b", "msg")
            .await
            .is_err());
    }
}
