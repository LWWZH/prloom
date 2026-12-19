use thiserror::Error;

#[derive(Debug, Error)]
#[allow(dead_code)] // Full spec §15 taxonomy; all variants are part of the public error surface.
pub enum PrloomError {
    #[error("not inside a git repository")]
    RepositoryNotFound,
    #[error("no usable git remote (expected `upstream` or `origin`)")]
    RemoteNotFound,
    #[error("git is not installed or not on PATH")]
    GitNotInstalled,
    #[error("GitHub CLI (`gh`) is not installed or not on PATH")]
    GitHubCliNotInstalled,
    #[error("`gh` is not authenticated (run `gh auth login`)")]
    GitHubAuthenticationFailed,
    #[error("{0} is not installed or not on PATH")]
    BackendNotInstalled(String),
    #[error("GitHub fetch failed: {0}")]
    GitHubFetchFailed(String),
    #[error("GitHub rate limit exceeded")]
    GitHubRateLimited,
    #[error("invalid GitHub response: {0}")]
    InvalidGitHubResponse(String),
    #[error("worktree creation failed: {0}")]
    WorktreeCreationFailed(String),
    #[error("branch checkout failed: {0}")]
    BranchCheckoutFailed(String),
    #[error("{0} failed to start: {1}")]
    BackendStartFailed(String, String),
    #[error("worker crashed: {0}")]
    WorkerCrashed(String),
    #[error("push rejected: {0}")]
    PushRejected(String),
    #[error("remote head changed externally: {0}")]
    RemoteHeadChanged(String),
    #[error("worktree cleanup failed: {0}")]
    WorktreeCleanupFailed(String),
    #[error("persistence failed: {0}")]
    PersistenceFailed(String),
    #[error("process termination failed: {0}")]
    ProcessTerminationFailed(String),
    #[error("command failed ({program}): {stderr}")]
    CommandFailed { program: String, stderr: String },
    #[error("command timed out ({program} after {timeout_secs}s)")]
    CommandTimeout { program: String, timeout_secs: u64 },
    #[error("failed to launch {program}: {message}")]
    CommandLaunchFailed { program: String, message: String },
}

pub type Result<T> = std::result::Result<T, PrloomError>;
