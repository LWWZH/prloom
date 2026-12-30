//! Pluggable worker backends: which local agent CLI a worker round
//! spawns into the per-PR worktree. The executor lifecycle (timeout,
//! tree-kill, fallback commit/push, remote-SHA verdict) is identical
//! for every backend; only the program and argv differ.
//!
//! OpenCode's argv is byte-identical to the historical spawn apart
//! from the job title, which drops its round suffix per #42, and
//! Claude Code's, Codex's, and Copilot CLI's were finalised in
//! #9, #10, and #11 respectively (see their `build_args` arms);
//! the per-backend tests here pin every shape so amendments are
//! deliberate, reviewed changes. Acceptance for the non-OpenCode
//! backends is code-only (#13): live smoke/QA was waived, so only
//! OpenCode is live-verified; the other three are covered by the
//! pinning tests here plus the shared backend-generic lifecycle.
//! Windows `.cmd`-shim installs of any backend only receive a
//! whitespace-flattened prompt (see the executor).

use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub enum WorkerBackend {
    #[default]
    #[serde(rename = "opencode")]
    OpenCode,
    #[serde(rename = "claude_code")]
    ClaudeCode,
    #[serde(rename = "codex")]
    Codex,
    #[serde(rename = "copilot")]
    Copilot,
    /// Catch-all for unknown values in hand-edited `state.json`
    /// files: the manual `Deserialize` impl below maps anything
    /// unrecognised (unknown strings *and* non-string JSON values)
    /// here rather than failing the load, and
    /// `Settings::sanitize()` normalises it to `OpenCode`. Never
    /// produced by the UI (`ALL`/`next`/`prev` skip it) and never
    /// persisted once sanitised.
    Unknown,
}

/// Tolerant deserialization: known backend names map to their
/// variants; every other value — unknown strings, numbers, booleans,
/// null, arrays, objects — becomes `Unknown` instead of an error,
/// so a hand-edited `state.json` still loads (and `sanitize()`
/// then falls back to OpenCode).
impl<'de> Deserialize<'de> for WorkerBackend {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BackendVisitor;

        impl<'de> Visitor<'de> for BackendVisitor {
            type Value = WorkerBackend;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a worker backend name")
            }

            fn visit_str<E>(self, v: &str) -> Result<WorkerBackend, E> {
                Ok(match v {
                    "opencode" => WorkerBackend::OpenCode,
                    "claude_code" => WorkerBackend::ClaudeCode,
                    "codex" => WorkerBackend::Codex,
                    "copilot" => WorkerBackend::Copilot,
                    _ => WorkerBackend::Unknown,
                })
            }

            fn visit_string<E>(self, v: String) -> Result<WorkerBackend, E>
            where
                E: serde::de::Error,
            {
                self.visit_str(&v)
            }

            fn visit_bool<E>(self, _v: bool) -> Result<WorkerBackend, E> {
                Ok(WorkerBackend::Unknown)
            }

            fn visit_i64<E>(self, _v: i64) -> Result<WorkerBackend, E> {
                Ok(WorkerBackend::Unknown)
            }

            fn visit_u64<E>(self, _v: u64) -> Result<WorkerBackend, E> {
                Ok(WorkerBackend::Unknown)
            }

            fn visit_f64<E>(self, _v: f64) -> Result<WorkerBackend, E> {
                Ok(WorkerBackend::Unknown)
            }

            fn visit_none<E>(self) -> Result<WorkerBackend, E> {
                Ok(WorkerBackend::Unknown)
            }

            fn visit_unit<E>(self) -> Result<WorkerBackend, E> {
                Ok(WorkerBackend::Unknown)
            }

            fn visit_some<D>(self, de: D) -> Result<WorkerBackend, D::Error>
            where
                D: Deserializer<'de>,
            {
                WorkerBackend::deserialize(de)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<WorkerBackend, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(WorkerBackend::Unknown)
            }

            fn visit_map<A>(self, mut map: A) -> Result<WorkerBackend, A::Error>
            where
                A: MapAccess<'de>,
            {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(WorkerBackend::Unknown)
            }
        }

        deserializer.deserialize_any(BackendVisitor)
    }
}

impl WorkerBackend {
    /// Every selectable backend, in Settings cycle order.
    pub const ALL: [WorkerBackend; 4] = [
        WorkerBackend::OpenCode,
        WorkerBackend::ClaudeCode,
        WorkerBackend::Codex,
        WorkerBackend::Copilot,
    ];

    /// Human-readable name for logs, status lines, and the UI.
    pub fn label(&self) -> &'static str {
        match self {
            WorkerBackend::Unknown => "OpenCode",
            WorkerBackend::OpenCode => "OpenCode",
            WorkerBackend::ClaudeCode => "Claude Code",
            WorkerBackend::Codex => "Codex",
            WorkerBackend::Copilot => "Copilot CLI",
        }
    }

    /// Program name as spawned (PATH-resolved by the caller).
    pub fn program(&self) -> &'static str {
        match self {
            WorkerBackend::Unknown | WorkerBackend::OpenCode => "opencode",
            WorkerBackend::ClaudeCode => "claude",
            WorkerBackend::Codex => "codex",
            WorkerBackend::Copilot => "copilot",
        }
    }

    /// Backend for a program name (`opencode`, `claude`, …), if any.
    /// Used to scope PATH-shim resolution to worker programs only.
    pub fn from_program(program: &str) -> Option<WorkerBackend> {
        Self::ALL.iter().copied().find(|b| b.program() == program)
    }

    /// Version-probe arguments (single `--version` for every
    /// backend; Copilot also documents a `version` subcommand, but
    /// `--version` is a documented global flag and the probe only
    /// needs exit-success — see the #11 spike).
    pub fn version_args(&self) -> Vec<String> {
        vec!["--version".to_string()]
    }

    /// Next selectable backend in cycle order (wraps; `Unknown`
    /// is treated as sitting at `OpenCode`, though `sanitize()`
    /// should already have normalised it).
    pub fn next(&self) -> WorkerBackend {
        let idx = Self::ALL.iter().position(|b| b == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    /// Previous selectable backend in cycle order (wraps).
    pub fn prev(&self) -> WorkerBackend {
        match Self::ALL.iter().position(|b| b == self) {
            Some(0) | None => Self::ALL[Self::ALL.len() - 1],
            Some(idx) => Self::ALL[idx - 1],
        }
    }

    /// Argv (excluding the program) for one worker round. `title`
    /// is the per-job title (OpenCode only; other backends ignore
    /// it). Per #42 the title no longer encodes the round number —
    /// round provenance lives in Prloom's own logs/state, and no
    /// backend needs the count in its argv.
    pub fn build_args(&self, prompt: &str, title: &str) -> Vec<String> {
        match self {
            // Byte-identical to the historical hard-coded spawn,
            // apart from the title (see above).
            WorkerBackend::Unknown | WorkerBackend::OpenCode => vec![
                "run".into(),
                "--auto".into(),
                "--format".into(),
                "json".into(),
                "--title".into(),
                title.to_string(),
                prompt.to_string(),
            ],
            // Final per #9: headless `-p` with streamed JSON for
            // the tail/log pumps (output is never parsed — the
            // remote head SHA is the verdict). Full-autonomy
            // parity with OpenCode's `--auto` via
            // `--dangerously-skip-permissions`; deliberately no
            // `--bare`, which would ignore subscription login
            // and require an API key.
            WorkerBackend::ClaudeCode => vec![
                "-p".into(),
                prompt.to_string(),
                "--output-format".into(),
                "stream-json".into(),
                "--verbose".into(),
                "--dangerously-skip-permissions".into(),
            ],
            // Final per #10: non-interactive `exec` with JSONL
            // on stdout (progress on stderr) for the tail/log
            // pumps; output is never parsed — the remote head
            // SHA is the verdict. `--full-auto` is unsupported
            // upstream, so `workspace-write` is the automation
            // sandbox (deliberately not `danger-full-access`,
            // reserved for isolated CI/container environments).
            // `--ephemeral` skips persisting a session rollout
            // file per round: Prloom never resumes workers, and
            // saved CLI auth is still reused. Deliberately no
            // `-c sandbox_workspace_write.network_access=true`
            // (agent network stays off; Prloom's own fallback
            // commit/push runs outside the agent), no `--trust`
            // (project config/MCP stay unloaded for ephemeral
            // per-PR worktree paths rather than persisting trust
            // for PR-repo content), and no
            // `--skip-git-repo-check` (the worktree is a git
            // repository). Spike outcomes recorded on #10.
            // Per #44 the prompt tells a worker to resolve a review
            // thread its fix addressed only when it can reach GitHub:
            // Codex deliberately cannot (network off above), so its
            // threads stay open for the next round or manual
            // resolution instead of silently receiving an impossible
            // instruction. Deliberately no network-access amendment
            // for this (#10 stands).
            WorkerBackend::Codex => vec![
                "exec".into(),
                "--ephemeral".into(),
                "--sandbox".into(),
                "workspace-write".into(),
                "--json".into(),
                prompt.to_string(),
            ],
            // Final per #11 (spike outcomes recorded on the
            // issue): programmatic `-p` with `--autopilot`
            // continuation, `--no-ask-user`, and `--yolo`
            // full-autonomy parity with OpenCode's `--auto`;
            // JSONL on stdout feeds the tail/log pumps and is
            // never parsed (the remote head SHA is the verdict).
            // The continuation budget is pinned at 10 (upstream's
            // programmatic example) because the docs conflict on
            // the default. `--disable-builtin-mcps` stops the
            // auto-configured built-in GitHub MCP server — whose
            // tools could comment/merge/edit as `ONE_PASS_SCOPE`
            // forbids — for the run, and the `shell(git push)`
            // deny takes precedence over `--yolo` (Prloom's
            // fallback push runs outside the agent). Per #44 an
            // addressed-thread resolve goes through shell
            // `gh api graphql` (the accepted residual above); the
            // built-in GitHub MCP stays disabled and no argv
            // changes. Deliberately
            // no `--trust-folder` (PR-branch hooks, workspace MCP
            // servers, and plugins stay unloaded in ephemeral
            // worktrees, as with Codex's no-`--trust` in #10), no
            // `--assisted-approval` (enterprise policy may
            // silently disable it, and requests still needing
            // approval are denied non-interactively, which could
            // block shell/test tools), and no `--add-dir` (cwd is
            // the worktree and `--yolo` allows all paths).
            WorkerBackend::Copilot => vec![
                "-p".into(),
                prompt.to_string(),
                "--autopilot".into(),
                "--yolo".into(),
                "--no-ask-user".into(),
                "--max-autopilot-continues".into(),
                "10".into(),
                "--output-format".into(),
                "json".into(),
                "--no-auto-update".into(),
                "--disable-builtin-mcps".into(),
                "--deny-tool".into(),
                "shell(git push)".into(),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_argv_shape_is_historical_apart_from_title() {
        let args = WorkerBackend::OpenCode.build_args("the prompt", "prloom-pr-7");
        assert_eq!(
            args,
            vec![
                "run",
                "--auto",
                "--format",
                "json",
                "--title",
                "prloom-pr-7",
                "the prompt"
            ]
        );
    }

    #[test]
    fn claude_code_argv_is_final_from_issue_9() {
        let prompt = "Resolve PR #42: CI failures";
        let args = WorkerBackend::ClaudeCode.build_args(prompt, "prloom-pr-42");
        assert_eq!(
            args,
            vec![
                "-p",
                prompt,
                "--output-format",
                "stream-json",
                "--verbose",
                "--dangerously-skip-permissions"
            ]
        );
        // Deliberate per #9: `--bare` would ignore subscription
        // login and require an API key, so it must never appear.
        assert!(!args.iter().any(|a| a == "--bare"), "{args:?}");
    }

    #[test]
    fn codex_argv_is_final_from_issue_10() {
        let prompt = "Resolve PR #42: CI failures";
        let args = WorkerBackend::Codex.build_args(prompt, "prloom-pr-42");
        assert_eq!(
            args,
            vec![
                "exec",
                "--ephemeral",
                "--sandbox",
                "workspace-write",
                "--json",
                prompt
            ]
        );
        // Deliberate per #10 (spike outcomes recorded on the
        // issue): `--full-auto` is unsupported upstream;
        // `danger-full-access` is reserved for isolated
        // CI/container environments; agent network and
        // persisted project trust stay off; the worktree is a
        // git repository so no repo-check skip is needed.
        for forbidden in [
            "--full-auto",
            "danger-full-access",
            "--skip-git-repo-check",
            "--trust",
            "sandbox_workspace_write.network_access=true",
        ] {
            assert!(
                !args.iter().any(|a| a == forbidden),
                "{forbidden} must never appear in Codex argv: {args:?}"
            );
        }
    }

    #[test]
    fn copilot_argv_is_final_from_issue_11() {
        let prompt = "Resolve PR #42: CI failures";
        let args = WorkerBackend::Copilot.build_args(prompt, "prloom-pr-42");
        assert_eq!(
            args,
            vec![
                "-p",
                prompt,
                "--autopilot",
                "--yolo",
                "--no-ask-user",
                "--max-autopilot-continues",
                "10",
                "--output-format",
                "json",
                "--no-auto-update",
                "--disable-builtin-mcps",
                "--deny-tool",
                "shell(git push)"
            ]
        );
        // Deliberate per #11 (spike recorded on the issue):
        // `--assisted-approval` is rejected for v1 (enterprise
        // policy may disable it with only a stderr warning, and
        // approval-needing requests are denied in non-interactive
        // runs); `--trust-folder` stays off so PR-branch hooks
        // and workspace MCP/plugins never load in ephemeral
        // worktrees.
        for forbidden in ["--assisted-approval", "--trust-folder"] {
            assert!(
                !args.iter().any(|a| a == forbidden),
                "{forbidden} must never appear in Copilot argv: {args:?}"
            );
        }
    }

    #[test]
    fn programs_labels_and_version_args() {
        let cases = [
            (WorkerBackend::OpenCode, "opencode", "OpenCode"),
            (WorkerBackend::ClaudeCode, "claude", "Claude Code"),
            (WorkerBackend::Codex, "codex", "Codex"),
            (WorkerBackend::Copilot, "copilot", "Copilot CLI"),
        ];
        for (b, program, label) in cases {
            assert_eq!(b.program(), program);
            assert_eq!(b.label(), label);
            assert_eq!(b.version_args(), vec!["--version".to_string()]);
        }
        assert_eq!(WorkerBackend::default(), WorkerBackend::OpenCode);
    }

    #[test]
    fn cycling_wraps_and_skips_unknown() {
        assert_eq!(WorkerBackend::OpenCode.next(), WorkerBackend::ClaudeCode);
        assert_eq!(WorkerBackend::Copilot.next(), WorkerBackend::OpenCode);
        assert_eq!(WorkerBackend::OpenCode.prev(), WorkerBackend::Copilot);
        assert_eq!(WorkerBackend::ClaudeCode.prev(), WorkerBackend::OpenCode);
        assert_eq!(WorkerBackend::Unknown.next(), WorkerBackend::ClaudeCode);
        assert_eq!(WorkerBackend::Unknown.prev(), WorkerBackend::Copilot);
    }

    #[test]
    fn non_string_values_deserialize_as_unknown_not_error() {
        for json in ["42", "3.5", "true", "null", "[]", "{}"] {
            let b: WorkerBackend = serde_json::from_str(json).unwrap();
            assert_eq!(b, WorkerBackend::Unknown, "{json} must map to Unknown");
        }
        assert_eq!(
            WorkerBackend::from_program("codex"),
            Some(WorkerBackend::Codex)
        );
        assert_eq!(WorkerBackend::from_program("git"), None);
    }

    #[test]
    fn unknown_serialized_value_deserializes_as_unknown_not_error() {
        let b: WorkerBackend = serde_json::from_str(r#""banana""#).unwrap();
        assert_eq!(b, WorkerBackend::Unknown);
        let b: WorkerBackend = serde_json::from_str(r#""copilot""#).unwrap();
        assert_eq!(b, WorkerBackend::Copilot);
    }
}
