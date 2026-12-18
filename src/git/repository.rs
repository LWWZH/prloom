use crate::command::{CommandRunner, CommandSpec};
use crate::domain::RepositoryId;
use crate::error::{PrloomError, Result};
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
    pub git_err: Option<String>,
    pub gh_err: Option<String>,
    pub opencode_err: Option<String>,
}

impl DepsStatus {
    pub fn all_present(&self) -> bool {
        self.git.is_some() && self.gh.is_some() && self.opencode.is_some()
    }
    pub fn summary(&self) -> String {
        let fmt = |name: &str, v: &Option<String>| match v {
            Some(v) => format!("{name} {}", v.lines().next().unwrap_or("")),
            None => format!("{name} MISSING"),
        };
        format!(
            "{} · {} · {}",
            fmt("git", &self.git),
            fmt("gh", &self.gh),
            fmt("opencode", &self.opencode)
        )
    }
}

async fn probe(runner: &dyn CommandRunner, program: &str) -> (Option<String>, Option<String>) {
    match runner
        .execute(&CommandSpec::new(program, vec!["--version".into()]).with_timeout(10))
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

pub async fn check_dependencies(runner: &dyn CommandRunner) -> DepsStatus {
    let (git, git_err) = probe(runner, "git").await;
    let (gh, gh_err) = probe(runner, "gh").await;
    let (opencode, opencode_err) = probe(runner, "opencode").await;
    DepsStatus {
        git,
        gh,
        opencode,
        git_err,
        gh_err,
        opencode_err,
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
