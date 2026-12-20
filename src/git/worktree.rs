use crate::command::{CommandRunner, CommandSpec};
use crate::error::{PrloomError, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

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
///
/// Depth invariant: `dest` is always `<storage root>/worktrees/<leaf>`
/// (the #19 host-segment drop happens above the storage root), so
/// `dest.parent().parent()` is the storage root and the hooks dir is
/// its `no-hooks/` sibling — pinned by
/// `no_hooks_dir_is_sibling_of_worktrees_dir`. If worktrees ever move
/// to a differently-shaped root, pass the hooks dir explicitly
/// instead of deriving it here.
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

/// Resolve a possibly-relative git path against `base`.
fn resolve_against(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// The git common dir for `repo_root` (`<repo>/.git` in the usual
/// layout), via `git rev-parse --git-common-dir`. Falls back to
/// `<repo>/.git` when git cannot answer — the caller's prune still
/// runs, and a miss here only means the admin scan below finds
/// nothing (prune is the safety net for stale registrations).
async fn git_common_dir(runner: &dyn CommandRunner, repo_root: &Path) -> PathBuf {
    let fallback = repo_root.join(".git");
    let out = runner
        .execute(&spec(
            "git",
            vec!["rev-parse".into(), "--git-common-dir".into()],
            Some(repo_root.to_path_buf()),
            30,
        ))
        .await;
    match out {
        Ok(out) if out.success() && !out.stdout.trim().is_empty() => {
            resolve_against(repo_root, Path::new(out.stdout.trim()))
        }
        _ => fallback,
    }
}

/// Locate the registration (admin) directory for the linked worktree
/// at `dest` — the small directory under `<common-dir>/worktrees/`
/// holding its HEAD/index/gitdir files. Primary source is the
/// worktree's own `.git` gitfile; the fallback scans admin `gitdir`
/// files, which catches partially-deleted worktrees whose gitfile
/// is already gone. Returns `None` for the main worktree (its `.git`
/// is a directory, not a gitfile) and for unknown paths.
fn admin_dir_for(dest: &Path, common_dir: &Path) -> Option<PathBuf> {
    if let Ok(contents) = std::fs::read_to_string(dest.join(".git")) {
        if let Some(target) = contents.trim().strip_prefix("gitdir:") {
            let target = target.trim();
            if !target.is_empty() {
                let admin = resolve_against(dest, Path::new(target));
                if admin.is_dir() {
                    return Some(admin);
                }
            }
        }
    }
    let entries = std::fs::read_dir(common_dir.join("worktrees")).ok()?;
    for entry in entries.flatten() {
        let admin = entry.path();
        let Ok(contents) = std::fs::read_to_string(admin.join("gitdir")) else {
            continue;
        };
        // The gitdir file names the worktree's `.git` file:
        // `<dest>/.git`. Its parent is the worktree path itself.
        // Path equality absorbs git's forward-slash spelling on
        // Windows (see `windows_paths_match_across_separators`).
        let gitfile = PathBuf::from(contents.trim());
        if gitfile == dest.join(".git") || gitfile.parent() == Some(dest) {
            return Some(admin);
        }
    }
    None
}

/// Quick git-side cleanup only: drop the worktree's registration and
/// prune, without touching its directory tree. Directory deletion
/// is deliberately separate (see [`delete_worktree_dir`]) because
/// removing tens of thousands of files (agent-installed
/// `node_modules`) can take minutes — doing it inline during
/// startup recovery made the TUI present as a minutes-long black
/// screen (live-verified).
///
/// Registration removal must NOT go through `git worktree remove`:
/// that command deletes the tree itself, so on a `node_modules`
/// tree it ran past the runner's 60s timeout and was killed
/// mid-deletion (live-verified: ~60s stall before `Finished`, then
/// the background delete failing on the still-locked remains).
/// Deleting the small admin directory directly — including for
/// `locked`/`initializing` registrations an interrupted `worktree
/// add` leaves behind — plus `prune --expire now` is fast and
/// leaves the slow tree deletion entirely to
/// [`delete_worktree_dir`].
pub async fn unregister_worktree(
    runner: &dyn CommandRunner,
    repo_root: &Path,
    dest: &Path,
) -> Result<()> {
    let common_dir = git_common_dir(runner, repo_root).await;
    if let Some(admin) = admin_dir_for(dest, &common_dir) {
        remove_dir_all_long(&admin).map_err(|e| {
            PrloomError::WorktreeCleanupFailed(format!(
                "remove worktree registration {}: {e}",
                admin.display()
            ))
        })?;
    }
    // Prune sweeps any stale registration we could not locate
    // above (e.g. both the gitfile and the admin scan missed).
    // `--expire now` also clears locked registrations; a
    // still-existing directory whose admin we just removed is
    // untouched (prune only walks admin entries that remain).
    run_ok(
        runner,
        &spec(
            "git",
            vec![
                "worktree".into(),
                "prune".into(),
                "--expire".into(),
                "now".into(),
            ],
            Some(repo_root.to_path_buf()),
            30,
        ),
        |m| PrloomError::WorktreeCleanupFailed(format!("git worktree prune: {m}")),
    )
    .await?;
    Ok(())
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
///
/// Retries with backoff: on Windows a just-finished worker's tree
/// routinely fails the first attempt on transient locks (antivirus
/// scanning freshly-deleted files, dying child processes still
/// releasing handles — `os error 32`/`5`, live-verified in
/// `logs/cleanup.log`). Between attempts, read-only attributes are
/// cleared (pnpm's store files are read-only) so the next pass can
/// remove them. A missing directory is success.
pub fn delete_worktree_dir(dest: &Path) -> std::io::Result<()> {
    if !dest.exists() {
        return Ok(());
    }
    const DELAYS: [Duration; 4] = [
        Duration::from_millis(250),
        Duration::from_millis(500),
        Duration::from_secs(1),
        Duration::from_secs(2),
    ];
    let mut delays = DELAYS.into_iter();
    let last_err = loop {
        if !dest.exists() {
            return Ok(());
        }
        match remove_dir_all_long(dest) {
            Ok(()) => return Ok(()),
            Err(e) => match delays.next() {
                Some(delay) => {
                    clear_readonly(dest);
                    std::thread::sleep(delay);
                }
                None => break e,
            },
        }
    };
    Err(last_err)
}

/// Windows verbatim (`\\?\`) spelling of `path`, for trees whose
/// deep paths exceed MAX_PATH=260; unchanged elsewhere.
fn verbatim_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let display = path.display().to_string();
        if display.starts_with(r"\\?\") {
            path.to_path_buf()
        } else {
            PathBuf::from(format!(r"\\?\{}", display))
        }
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// Delete a directory tree even when it contains very deep paths
/// (agent-installed `node_modules` easily exceeds MAX_PATH=260 on
/// Windows). Uses the verbatim `\\?\` prefix there; plain call elsewhere.
fn remove_dir_all_long(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let verbatim = verbatim_path(path);
        match std::fs::remove_dir_all(&verbatim) {
            Ok(()) => Ok(()),
            Err(e) => {
                // Fall through to the plain attempt before giving up,
                // and report both errors if it also fails (the two
                // spellings fail for different reasons: MAX_PATH vs
                // plain access/lock errors).
                match std::fs::remove_dir_all(path) {
                    Ok(()) => Ok(()),
                    Err(plain) => Err(std::io::Error::other(format!(
                        "{e} (verbatim); {plain} (plain)"
                    ))),
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_dir_all(path)
    }
}

/// Best-effort: clear read-only attributes throughout the tree so a
/// deletion retry can remove read-only files (Windows pnpm store
/// files are commonly read-only; Unix needs write permission on
/// directories). Symlinks/junctions are not followed, so cyclic
/// `node_modules` links cannot loop the walk. Errors are ignored —
/// the next `remove_dir_all` attempt reports the real failure.
// The `set_readonly(false)` call is in a Windows-only branch
// (clearing our own worktree files so they can be deleted); the
// lint evaluates the Unix semantics of the cross-platform API.
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly(root: &Path) {
    let mut stack = vec![verbatim_path(root)];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(path.clone());
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            #[cfg(windows)]
            if metadata.permissions().readonly() {
                let mut perms = metadata.permissions();
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(&path, perms);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = metadata.permissions().mode();
                let needs_write = if file_type.is_dir() {
                    mode & 0o300 != 0o300
                } else {
                    mode & 0o200 == 0
                };
                if needs_write {
                    let _ = std::fs::set_permissions(
                        &path,
                        std::fs::Permissions::from_mode(mode | 0o700),
                    );
                }
            }
        }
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
    async fn unregister_prunes_registration_instead_of_removing_tree() {
        let r = FakeRunner::new();
        let dest = Path::new("/data/worktrees/pr1-w1");
        unregister_worktree(&r, Path::new("/repo"), dest)
            .await
            .unwrap();
        let calls = r.calls.lock().unwrap();
        assert!(
            calls.iter().any(|c| c.args
                == vec![
                    "worktree".to_string(),
                    "prune".to_string(),
                    "--expire".to_string(),
                    "now".to_string()
                ]),
            "expected git worktree prune --expire now, got {:?}",
            calls.iter().map(|c| &c.args).collect::<Vec<_>>()
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.args.len() >= 2 && c.args[0] == "worktree" && c.args[1] == "remove"),
            "git worktree remove deletes the tree inline and must not be used to unregister"
        );
    }

    #[tokio::test]
    async fn unregister_removes_admin_dir_but_leaves_tree_for_background_delete() {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        let admin = repo.join(".git").join("worktrees").join("pr1-w1");
        let dest = base.path().join("worktrees").join("pr1-w1");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(admin.join("HEAD"), "ref: refs/heads/x\n").unwrap();
        std::fs::write(dest.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        std::fs::write(dest.join("file.txt"), "work in progress").unwrap();

        let r = FakeRunner::new();
        unregister_worktree(&r, &repo, &dest).await.unwrap();

        assert!(!admin.exists(), "registration admin dir must be gone");
        assert!(
            dest.join("file.txt").exists(),
            "the worktree tree itself is deleted separately in the background"
        );
    }

    #[test]
    fn admin_dir_for_follows_relative_gitfile() {
        let base = tempfile::tempdir().unwrap();
        let admin = base.path().join("admin-rel");
        let dest = base.path().join("dest");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join(".git"), "gitdir: ../admin-rel\n").unwrap();
        let found = admin_dir_for(&dest, &base.path().join(".git")).unwrap();
        assert_eq!(
            std::fs::canonicalize(&found).unwrap(),
            std::fs::canonicalize(&admin).unwrap()
        );
    }

    #[test]
    fn admin_dir_for_scans_gitdir_files_when_gitfile_gone() {
        let base = tempfile::tempdir().unwrap();
        let common = base.path().join(".git");
        let admin = common.join("worktrees").join("pr1-w1");
        let dest = base.path().join("worktrees").join("pr1-w1");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        // Git spells the path with forward slashes on Windows.
        let gitfile = format!("{}/.git\n", dest.display().to_string().replace('\\', "/"));
        std::fs::write(admin.join("gitdir"), gitfile).unwrap();
        assert_eq!(admin_dir_for(&dest, &common), Some(admin));
    }

    #[test]
    fn admin_dir_for_main_worktree_is_none() {
        let base = tempfile::tempdir().unwrap();
        // A main worktree's `.git` is a directory, not a gitfile:
        // it must never be mistaken for (or deleted as) a linked
        // worktree registration.
        std::fs::create_dir_all(base.path().join(".git")).unwrap();
        assert_eq!(admin_dir_for(base.path(), &base.path().join(".git")), None);
    }

    #[test]
    fn delete_worktree_dir_removes_readonly_tree() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("wt");
        let sub = root.join("node_modules").join("pkg");
        std::fs::create_dir_all(&sub).unwrap();
        let file = sub.join("index.js");
        std::fs::write(&file, "x").unwrap();
        let mut perms = std::fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&file, perms).unwrap();
        delete_worktree_dir(&root).unwrap();
        assert!(!root.exists());
    }

    #[test]
    fn no_hooks_dir_is_sibling_of_worktrees_dir() {
        // dest = <storage root>/worktrees/<leaf> in both the new
        // (<owner>/<repo>) and legacy (github.com/<owner>/<repo>)
        // layouts — the depth below the storage root is unchanged.
        for root in [
            Path::new("/data/owner/repo"),
            Path::new("/data/github.com/owner/repo"),
        ] {
            let dest = root.join("worktrees").join("w1-pr9-123");
            assert_eq!(no_hooks_dir(&dest), root.join("no-hooks"));
        }
    }

    #[test]
    fn delete_worktree_dir_missing_is_ok() {
        let base = tempfile::tempdir().unwrap();
        delete_worktree_dir(&base.path().join("gone")).unwrap();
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
