//! Unified external command execution.
//!
//! All git/gh invocations go through [`CommandRunner`] with structured
//! arguments (never a shell string). The process layer distinguishes
//! launch failures, non-zero exits and timeouts, and captures output.

use crate::error::{PrloomError, Result};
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

/// Real runner based on `tokio::process`. On timeout the child is killed.
#[derive(Debug, Default)]
pub struct TokioCommandRunner;

#[async_trait]
impl CommandRunner for TokioCommandRunner {
    async fn execute(&self, spec: &CommandSpec) -> Result<CommandOutput> {
        let mut cmd = Command::new(&spec.program);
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
