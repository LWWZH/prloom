use crate::command::{CommandRunner, CommandSpec};
use crate::domain::RepositoryId;
use crate::error::{PrloomError, Result};
use crate::worker::backend::WorkerBackend;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct RepoDiscovery {
    pub root: PathBuf,
    pub remote_name: String,
    pub remote_url: String,
    pub repo: RepositoryId,
}

/// Parse a git remote URL into host/owner/name. Handles HTTPS, SSH,
/// `git@host:owner/name.git`, `ssh://` and `git://` forms.
pub fn parse_remote_url(url: &str) -> Option<RepositoryId> {
    let url = url.trim();
    // scp-like syntax: git@github.com:owner/name.git
    let rest: String = if let Some(stripped) = url.strip_prefix("ssh://") {
        stripped.to_string()
    } else if let Some(stripped) = url.strip_prefix("git://") {
        stripped.to_string()
    } else if let Some(stripped) = url.strip_prefix("https://") {
        stripped.to_string()
    } else if let Some(stripped) = url.strip_prefix("http://") {
        stripped.to_string()
    } else if url.contains('@') && url.contains(':') && !url.contains("://") {
        // git@host:owner/name
        let after_at = url.split_once('@')?.1;
        let (_user, path) = after_at.split_once(':')?;
        // Reconstruct as host/path for uniform parsing below.
        let host = after_at.split(':').next()?;
        format!("{host}/{path}")
    } else {
        return None;
    };
    // Strip optional userinfo (user@) from authority.
    let rest = match rest.split_once('/') {
        Some((authority, path)) => {
            let authority = authority.rsplit('@').next().unwrap_or(authority);
            format!("{authority}/{path}")
        }
        None => rest,
    };
    let mut parts: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 3 {
        return None;
    }
    let host = parts.remove(0).to_string();
    let name_with_suffix = *parts.last()?;
    let name = name_with_suffix
        .strip_suffix(".git")
        .unwrap_or(name_with_suffix)
        .to_string();
    let owner = parts[parts.len() - 2].to_string();
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(RepositoryId::new(host, owner, name))
}

/// Push URL preserving the transport style of the chosen remote
/// (SSH remotes stay SSH so existing credentials/keys keep working).
pub fn push_url(remote_url: &str, owner: &str, repo_name: &str) -> String {
    let is_ssh = remote_url.starts_with("ssh://")
        || (remote_url.contains('@') && !remote_url.contains("://"));
    if is_ssh {
        let host = parse_remote_url(remote_url)
            .map(|r| r.host)
            .unwrap_or_else(|| "github.com".into());
        format!("git@{host}:{owner}/{repo_name}.git")
    } else {
        let host = parse_remote_url(remote_url)
            .map(|r| r.host)
            .unwrap_or_else(|| "github.com".into());
        format!("https://{host}/{owner}/{repo_name}.git")
    }
}

async fn git_text(runner: &dyn CommandRunner, cwd: &Path, args: &[&str]) -> Result<String> {
    let out = runner
        .execute(
            &CommandSpec::new("git", args.iter().map(|s| s.to_string()).collect())
                .with_cwd(cwd.to_path_buf())
                .with_timeout(30),
        )
        .await
        .map_err(|_| PrloomError::GitNotInstalled)?;
    if !out.success() {
        return Err(PrloomError::RepositoryNotFound);
    }
    Ok(out.stdout.trim().to_string())
}

/// Discover the current repository from `cwd`: top-level dir, preferred
/// remote (`upstream` over `origin`) and its parsed GitHub identity.
pub async fn discover(runner: &dyn CommandRunner, cwd: &Path) -> Result<RepoDiscovery> {
    let root = PathBuf::from(git_text(runner, cwd, &["rev-parse", "--show-toplevel"]).await?);
    let remotes = git_text(runner, &root, &["remote"]).await?;
    let names: Vec<&str> = remotes
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let remote_name = if names.contains(&"upstream") {
        "upstream"
    } else if names.contains(&"origin") {
        "origin"
    } else {
        return Err(PrloomError::RemoteNotFound);
    };
    let remote_url = git_text(runner, &root, &["remote", "get-url", remote_name]).await?;
    let repo = parse_remote_url(&remote_url).ok_or(PrloomError::RemoteNotFound)?;
    Ok(RepoDiscovery {
        root,
        remote_name: remote_name.to_string(),
        remote_url,
        repo,
    })
}

#[derive(Debug, Clone, Default)]
pub struct DepsStatus {
    pub git: Option<String>,
    pub gh: Option<String>,
    pub opencode: Option<String>,
    pub claude: Option<String>,
    pub codex: Option<String>,
    pub copilot: Option<String>,
    pub git_err: Option<String>,
    pub gh_err: Option<String>,
    pub opencode_err: Option<String>,
    pub claude_err: Option<String>,
    pub codex_err: Option<String>,
    pub copilot_err: Option<String>,
}

impl DepsStatus {
    /// `(version, error)` probe pair for one worker backend.
    pub fn backend_status(&self, backend: WorkerBackend) -> (&Option<String>, &Option<String>) {
        match backend {
            WorkerBackend::Unknown | WorkerBackend::OpenCode => {
                (&self.opencode, &self.opencode_err)
            }
            WorkerBackend::ClaudeCode => (&self.claude, &self.claude_err),
            WorkerBackend::Codex => (&self.codex, &self.codex_err),
            WorkerBackend::Copilot => (&self.copilot, &self.copilot_err),
        }
    }

    pub fn backend_present(&self, backend: WorkerBackend) -> bool {
        self.backend_status(backend).0.is_some()
    }

    /// git + gh + the *selected* backend. Missing unselected
    /// backends never count against required dependencies.
    pub fn required_present(&self, backend: WorkerBackend) -> bool {
        self.git.is_some() && self.gh.is_some() && self.backend_present(backend)
    }

    /// One-line summary for the header: git / gh / selected backend
    /// only (width); unselected backends appear in Settings instead.
    pub fn summary(&self, backend: WorkerBackend) -> String {
        let fmt = |name: &str, v: &Option<String>| match v {
            Some(v) => format!("{name} {}", v.lines().next().unwrap_or("")),
            None => format!("{name} MISSING"),
        };
        format!(
            "{} · {} · {}",
            fmt("git", &self.git),
            fmt("gh", &self.gh),
            fmt(backend.program(), self.backend_status(backend).0)
        )
    }
}

async fn probe(
    runner: &dyn CommandRunner,
    program: &str,
    args: Vec<String>,
) -> (Option<String>, Option<String>) {
    match runner
        .execute(&CommandSpec::new(program, args).with_timeout(10))
        .await
    {
        Ok(out) if out.success() => (Some(out.stdout.trim().to_string()), None),
        Ok(out) => (
            None,
            Some(format!("exit {:?}: {}", out.code, out.stderr.trim())),
        ),
        Err(e) => (None, Some(e.to_string())),
    }
}

/// Probe git, gh, and every worker backend CLI. All four backends
/// are probed regardless of selection so switching the setting in
/// the running app updates deps verdicts immediately, with no
/// re-probe; only the *selected* backend gates
/// [`DepsStatus::required_present`].
pub async fn check_dependencies(runner: &dyn CommandRunner) -> DepsStatus {
    let version = |b: WorkerBackend| b.version_args();
    let (
        (git, git_err),
        (gh, gh_err),
        (opencode, opencode_err),
        (claude, claude_err),
        (codex, codex_err),
        (copilot, copilot_err),
    ) = tokio::join!(
        probe(runner, "git", vec!["--version".into()]),
        probe(runner, "gh", vec!["--version".into()]),
        probe(
            runner,
            WorkerBackend::OpenCode.program(),
            version(WorkerBackend::OpenCode)
        ),
        probe(
            runner,
            WorkerBackend::ClaudeCode.program(),
            version(WorkerBackend::ClaudeCode)
        ),
        probe(
            runner,
            WorkerBackend::Codex.program(),
            version(WorkerBackend::Codex)
        ),
        probe(
            runner,
            WorkerBackend::Copilot.program(),
            version(WorkerBackend::Copilot)
        ),
    );
    DepsStatus {
        git,
        gh,
        opencode,
        claude,
        codex,
        copilot,
        git_err,
        gh_err,
        opencode_err,
        claude_err,
        codex_err,
        copilot_err,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_https_url() {
        let r = parse_remote_url("https://github.com/LWWZH/prloom.git").unwrap();
        assert_eq!((r.owner.as_str(), r.name.as_str()), ("LWWZH", "prloom"));
    }
    #[test]
    fn parses_https_without_git_suffix() {
        let r = parse_remote_url("https://github.com/owner/repo").unwrap();
        assert_eq!(r.name, "repo");
    }
    #[test]
    fn parses_scp_ssh_url() {
        let r = parse_remote_url("git@github.com:owner/repo.git").unwrap();
        assert_eq!(
            (r.owner.as_str(), r.name.as_str(), r.host.as_str()),
            ("owner", "repo", "github.com")
        );
    }
    #[test]
    fn parses_ssh_url() {
        let r = parse_remote_url("ssh://git@github.com/owner/repo.git").unwrap();
        assert_eq!(r.owner, "owner");
    }
    #[test]
    fn parses_enterprise_host() {
        let r = parse_remote_url("https://git.corp.example/group/sub/repo.git").unwrap();
        // owner is the segment before the repo name.
        assert_eq!(r.name, "repo");
        assert_eq!(r.host, "git.corp.example");
    }
    #[test]
    fn rejects_local_path() {
        assert!(parse_remote_url("/some/local/path").is_none());
        assert!(parse_remote_url("../relative").is_none());
    }
    #[tokio::test]
    async fn deps_required_ignores_missing_unselected_backends() {
        use crate::command::CommandOutput;
        use crate::command::fake::FakeRunner;
        let r = FakeRunner::new();
        let missing = |stderr: &str| CommandOutput {
            code: Some(127),
            stdout: String::new(),
            stderr: stderr.to_string(),
        };
        // Claude/Codex absent; everything else succeeds (the
        // FakeRunner default is a successful empty response).
        r.on("claude", missing("not found"));
        r.on("codex", missing("not found"));
        r.on("copilot", FakeRunner::ok("copilot 1.0"));
        let deps = check_dependencies(&r).await;
        assert!(deps.required_present(WorkerBackend::Copilot));
        assert!(deps.required_present(WorkerBackend::OpenCode));
        assert!(!deps.required_present(WorkerBackend::ClaudeCode));
        assert!(!deps.required_present(WorkerBackend::Codex));
        // Header summary names git/gh/selected only.
        let summary = deps.summary(WorkerBackend::Copilot);
        assert!(summary.contains("copilot"), "{summary}");
        assert!(!summary.contains("claude"), "{summary}");
        assert!(!summary.contains("codex"), "{summary}");
        // Every backend was probed, with its version args.
        let calls = r.calls.lock().unwrap();
        for program in ["git", "gh", "opencode", "claude", "codex", "copilot"] {
            assert!(
                calls
                    .iter()
                    .any(|c| c.program == program && c.args == ["--version"]),
                "no --version probe recorded for {program}"
            );
        }
    }

    #[test]
    fn push_url_preserves_ssh() {
        assert_eq!(
            push_url("git@github.com:a/b.git", "fork", "repo"),
            "git@github.com:fork/repo.git"
        );
        assert_eq!(
            push_url("https://github.com/a/b.git", "fork", "repo"),
            "https://github.com/fork/repo.git"
        );
    }
}
