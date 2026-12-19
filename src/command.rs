//! Unified external command execution.
//!
//! All git/gh invocations go through [`CommandRunner`] with structured
//! arguments (never a shell string). The process layer distinguishes
//! launch failures, non-zero exits and timeouts, and captures output.

use crate::error::{PrloomError, Result};
use crate::worker::backend::WorkerBackend;
use async_trait::async_trait;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub timeout_secs: u64,
}

impl CommandSpec {
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: None,
            timeout_secs: 60,
        }
    }
    pub fn with_timeout(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }
}

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

#[async_trait]
pub trait CommandRunner: Send + Sync {
    async fn execute(&self, spec: &CommandSpec) -> Result<CommandOutput>;
}

/// Resolve a bare program name against `PATH`, preferring an
/// explicit executable file over an npm-style `.cmd`/`.bat` shim.
///
/// Windows `CreateProcess` only finds `.exe`/`.com` by bare name, so
/// a `.cmd` shim (npm-installed CLIs) is invisible to a bare-name
/// spawn; an explicit full shim path is spawned via the std
/// library's batch handling instead. Returns the bare name unchanged
/// when nothing matches (the spawn then fails as it would have
/// anyway) or when the name already carries a path/extension.
/// Non-Windows platforms exec via `PATH` directly, so the bare name
/// is returned as-is.
pub fn resolve_program(program: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let path = std::ffi::OsString::from(program);
        let dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|v| std::env::split_paths(&v).collect())
            .unwrap_or_default();
        find_program_in_dirs(dirs.iter(), program).unwrap_or_else(|| PathBuf::from(path))
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(program)
    }
}

/// Pure core of [`resolve_program`]: first `dir/program.<ext>` (in
/// extension-preference order) that exists as a file.
#[cfg(any(windows, test))]
fn find_program_in_dirs<'a>(
    dirs: impl Iterator<Item = &'a PathBuf>,
    program: &str,
) -> Option<PathBuf> {
    let p = PathBuf::from(program);
    if p.extension().is_some() || program.contains('/') || program.contains('\\') {
        return None;
    }
    let dirs: Vec<&PathBuf> = dirs.collect();
    // PATH precedence is preserved (earlier directories win, as
    // with shell/`CreateProcess` lookup); within one directory an
    // `.exe` beats a shim, since only direct spawns preserve
    // multi-line args.
    for dir in &dirs {
        for ext in ["exe", "cmd", "bat", "com"] {
            let candidate = dir.join(format!("{program}.{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Real runner based on `tokio::process`. On timeout the child is killed.
#[derive(Debug, Default)]
pub struct TokioCommandRunner;

#[async_trait]
impl CommandRunner for TokioCommandRunner {
    async fn execute(&self, spec: &CommandSpec) -> Result<CommandOutput> {
        // Shim resolution is scoped to worker-backend programs
        // (probes included): git/gh keep the platform's default
        // bare-name lookup (cwd/app-dir before PATH) unchanged.
        let program = if WorkerBackend::from_program(&spec.program).is_some() {
            resolve_program(&spec.program)
        } else {
            PathBuf::from(&spec.program)
        };
        let mut cmd = Command::new(program);
        cmd.args(&spec.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        let child = cmd.spawn().map_err(|e| PrloomError::CommandLaunchFailed {
            program: spec.program.clone(),
            message: e.to_string(),
        })?;
        match timeout(
            Duration::from_secs(spec.timeout_secs),
            child.wait_with_output(),
        )
        .await
        {
            Ok(Ok(out)) => Ok(CommandOutput {
                code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            }),
            Ok(Err(e)) => Err(PrloomError::CommandLaunchFailed {
                program: spec.program.clone(),
                message: e.to_string(),
            }),
            Err(_) => Err(PrloomError::CommandTimeout {
                program: spec.program.clone(),
                timeout_secs: spec.timeout_secs,
            }),
        }
    }
}

/// Terminate a process tree. On Windows `taskkill /T` walks the tree;
/// elsewhere we fall back to signalling the recorded pid.
pub async fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Scriptable fake runner for tests: maps program prefix -> canned output.
    pub struct FakeRunner {
        pub outputs: Mutex<HashMap<String, CommandOutput>>,
        pub calls: Mutex<Vec<CommandSpec>>,
        pub fail_launch: Mutex<bool>,
    }

    impl FakeRunner {
        pub fn new() -> Self {
            Self {
                outputs: Mutex::new(HashMap::new()),
                calls: Mutex::new(Vec::new()),
                fail_launch: Mutex::new(false),
            }
        }
        pub fn on(&self, program: &str, out: CommandOutput) {
            self.outputs
                .lock()
                .unwrap()
                .insert(program.to_string(), out);
        }
        #[allow(dead_code)]
        pub fn ok(stdout: &str) -> CommandOutput {
            CommandOutput {
                code: Some(0),
                stdout: stdout.to_string(),
                stderr: String::new(),
            }
        }
    }

    #[async_trait]
    impl CommandRunner for FakeRunner {
        async fn execute(&self, spec: &CommandSpec) -> Result<CommandOutput> {
            self.calls.lock().unwrap().push(spec.clone());
            if *self.fail_launch.lock().unwrap() {
                return Err(PrloomError::CommandLaunchFailed {
                    program: spec.program.clone(),
                    message: "fake launch failure".into(),
                });
            }
            if let Some(out) = self.outputs.lock().unwrap().get(&spec.program) {
                return Ok(out.clone());
            }
            Ok(CommandOutput {
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_program_prefers_exe_then_shim() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("claude.cmd"), "").unwrap();
        assert_eq!(
            find_program_in_dirs([dir.path().to_path_buf()].iter(), "claude"),
            Some(dir.path().join("claude.cmd"))
        );
        std::fs::write(dir.path().join("claude.exe"), "").unwrap();
        assert_eq!(
            find_program_in_dirs([dir.path().to_path_buf()].iter(), "claude"),
            Some(dir.path().join("claude.exe"))
        );
        assert_eq!(
            find_program_in_dirs([dir.path().to_path_buf()].iter(), "missing"),
            None
        );
        // PATH precedence: an earlier directory's shim beats a
        // later directory's `.exe`.
        let dir2 = tempfile::tempdir().unwrap();
        std::fs::write(dir2.path().join("codex.exe"), "").unwrap();
        std::fs::write(dir.path().join("codex.cmd"), "").unwrap();
        assert_eq!(
            find_program_in_dirs(
                [dir.path().to_path_buf(), dir2.path().to_path_buf()].iter(),
                "codex"
            ),
            Some(dir.path().join("codex.cmd"))
        );
        // Names already carrying a path/extension are left alone.
        assert_eq!(
            find_program_in_dirs([dir.path().to_path_buf()].iter(), "claude.exe"),
            None
        );
    }
}
