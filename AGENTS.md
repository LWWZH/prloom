# Prloom — agent instructions

Rust single-binary TUI (`src/main.rs`, no lib crate) that tracks the
current user's (`@me`) open GitHub PRs and dispatches isolated OpenCode
workers into per-PR git worktrees. README.md has product semantics;
this file only records repo-specific traps and exact commands.

## Commands

```bash
cargo fmt --check        # rustfmt (edition 2021)
cargo check
cargo test               # in-module unit tests + tests/smoke.rs (2, via CARGO_BIN_EXE_prloom)
cargo test <name-substr> # single test, e.g. cargo test settling_blocks
cargo clippy --all-targets   # must stay warning-free
cargo build --release    # target/release/prloom.exe; --cwd <repo> overrides tracked repo
```

No CI, no lint config beyond rustfmt/clippy defaults. `Cargo.toml`:
edition 2021, `rust-version = "1.82"` (MSRV) while the dev toolchain
here is 1.100.1 — post-1.82 std APIs compile locally without warning,
so check the MSRV before using recent APIs. `tempfile = "3"` is a
dev-dependency only.

## Architecture (non-obvious wiring)

- `domain/` — pure PR/check/review model + `evaluate()` (no IO).
- `tracking/engine.rs` — pure state machine. **Single dispatch gate:**
  `decide()` is the only place that may authorize a dispatch; auto and
  manual paths must both go through it. Episode budgets, signature
  dedup, settlement gate, carry-over all live here — change semantics
  here first, with tests in the same file.
- `app.rs` — event loop orchestrating refresh → decide → queue →
  revalidate → worker. Async tasks report via channels; never block
  the draw loop on IO.
- **Auto-resolve toggle** (`Settings.auto_resolve_enabled`, persisted,
  default OFF; `A` works on every tab, lowercase `a` is a
  Dashboard-only alias — Logs' `a` still means "show all logs" — or
  Settings row 0): plumbed via `DecideCtx` to
  all three `decide()` sites in `app.rs` (refresh, revalidation,
  manual). The gate sits in `decide()`'s Auto branch *after*
  settlement/episode transitions, so OFF still progresses
  bookkeeping, manual `r` is unaffected, running workers drain, and
  queued auto workers drop at the revalidation `decide()` (not
  counted). Don't gate only at enqueue/refresh (in-flight
  revalidations would slip through) or purge the queue directly
  bypassing `decide()`; toggling must not reset budgets or
  `suppress_signature`. Settings rows are coupled across
  `draw_settings` rows, the `adjust_setting` match, and the
  `.min(4)` selection clamp in `app.rs` — change all three together.
  `r`/`A` are handled globally in `handle_key` before tab dispatch
  (after the search/modal/prep guards, which answer action keys with
  a status instead of silently dropping them); all feedback goes
  through `set_status` (info expires after `STATUS_INFO_TTL`, ⚠
  persists) and renders in the dedicated status-bar row
  (`draw_status_bar` in `ui/mod.rs`) — don't stuff it back into the
  header line, where it was clipped off narrow terminals.
- `github/client.rs` — all GitHub access via `gh` only (no own auth).
- `worker/` — `executor.rs` lifecycle (worktree → `opencode run` →
  fallback commit/push → outcome event); `manager.rs` queue types +
  `decide_outcome` (remote-SHA verdict). The executor spawns
  `opencode` directly — that long-lived spawn bypasses `command.rs`
  by design.
- `command.rs` — the only place *short-lived* commands are spawned
  (`CommandRunner` trait; `fake::FakeRunner` for tests). Exceptions:
  the executor's `opencode` spawn above and `app.rs`'s browser
  openers (`rundll32`/`open`/`xdg-open`).

## Hard-won operational facts (do not regress)

- **GitHub GraphQL gateway flakes out (502/504) on heavy queries** for
  large repos (measured: 64-PR repo). Bulk refresh therefore uses
  three split list queries (A/B/checks) merged by PR number plus
  **batched detail queries** (8 PRs per alias-batched request,
  `detail_query_batch`), with per-call retry (3×, backoff) on
  502/503/504. Do not reintroduce one combined mega-query, and do
  not fetch details one-PR-per-request in the bulk path. A failed
  B/checks sub-query degrades rows to `details_ok=false`
  (display-only, never dispatched) instead of failing the poll.
  `gh pr list --json` has no review threads — threads/permissions
  come only from the GraphQL detail query.
- **Repo hooks can veto worktree creation.** A repo `post-checkout`
  hook whose binary vanished (e.g. prek generated inside a deleted
  worktree) makes `git worktree add` exit 127 despite a complete
  checkout. Prloom's own git ops therefore pass
  `-c core.hooksPath=<empty dir>` (see `no_hooks_args` in
  `git/worktree.rs`) and verify HEAD instead of trusting exit codes.
  Keep new Prloom-issued git mutations on that pattern.
- **Worktree deletion is slow and can lock.** Interrupted adds leave
  worktrees `locked` (reason "initializing") needing `remove -f -f`;
  agent-installed `node_modules` trees have >260-char paths needing
  verbatim `\\?\` deletion. Never delete worktree dirs inline on
  async/startup paths — unregister synchronously, delete in
  `spawn_blocking` background (recovery writes `logs/cleanup.log`).
- **Round counting:** a round counts only when OpenCode actually
  spawns (`WorkerEvent::RoundStarted` → `record_round_started`).
  Worktree/spawn failures are uncounted `InfraFailed` and must not
  set the dedup suppression flag; crash/no-change/cancel outcomes
  must suppress same-signature auto-redispatch. On startup, recovered
  interrupted workers from a previous run also get
  `suppress_signature` set at load (`try_discover`) so a restart
  cannot tight-loop the identical dispatch.
- **Worker prompt is contractually minimal**: only PR number +
  actionable categories (`worker/prompt.rs`). Never interpolate CI
  logs, review text, or any GitHub-derived strings into the prompt
  or push targets — external text is untrusted input.
- **Push safety:** target is always PR head repo + head ref via a
  URL derived from the chosen remote's transport style; never the
  base branch, never force-push. Success is judged by remote head
  SHA (`decide_outcome`), not the agent exit code.
- **Shutdown & worktree cleanup:** quit only via `App::request_quit`
  (`q` + Ctrl+C unified; never set `should_quit` directly) — running
  workers get `cancel=true`, the queue is dropped, and the loop
  waits for `Finished` events up to `SHUTDOWN_GRACE` (30s) before
  tree-killing tracked PIDs (`WorkerInfo.pid`, recorded at
  `RoundStarted`). The In Progress worktree pane is fed by a cached
  async scan (`WorktreeScanMsg`, ~5s cadence + on-demand) merged
  with live workers in `worktree_rows()` — never `read_dir`/git in
  draw. Cleanup key is uppercase `C` (lowercase `c` = Dashboard
  Conflict filter / In-Progress cancel alias); candidates are
  `Orphan` + `RegisteredMissing` rows only — running and
  pending-delete (`pending_deletes`, retired by the executor's
  `WorktreeDeleted` event) paths are always excluded, and the
  staged list is re-filtered at execute time.
- **Startup UX:** no splash — the real dashboard renders from the
  first frame while preparation (deps → discover → recovery
  unregister → auth, as a spawned task running `init()` on a scratch
  `App` sharing the `prep_progress` Arc, merged back via
  `apply_prep_outcome` — a storage-root change there clears the
  cached worktree snapshot, `pending_deletes`, and staged cleanup)
  and every PR fetch (staged `FetchProgress` from `fetch_open_prs`)
  show progress in a collapsible banner under the header. Don't move
  init back before alternate-screen or block the draw loop awaiting
  prep/retry; recovery must stay fast (see background deletion
  above) or the banner looks hung. Quit before repo discovery must
  not `save_state()` (global storage root would be clobbered).

## State & testing quirks

- Runtime state: `%LOCALAPPDATA%\Prloom\<host>\<owner>\<repo>\`
  (`state.json` atomic tmp+rename, `logs/`, `worktrees/`).
  `data_root()` falls back to `./.prloom-data/` (gitignored) when
  neither `LOCALAPPDATA` nor a home dir is set. Loading a corrupt
  state file must error into Logs, never panic.
- **New persisted `Settings` fields need `#[serde(default)]` (or
  `#[serde(default = ...)]`)** matching `Default` (for
  `auto_resolve_enabled`, whose `Default` is `false`, plain
  `#[serde(default)]` already gives `false` for a missing field; a
  field defaulting to `true` needs a named fn returning `true`). And
  `SCHEMA_VERSION` is exact-match — bumping it makes every existing
  file fail to load (trackers/settings lost), so prefer serde
  defaults over a bump.
- Core logic is testable without network: drive `tracking::engine`
  with `domain::test_support` snapshots; external commands via
  `command::fake::FakeRunner`. `app.rs` tests must use the
  `test_app()` helper (tempdir `Storage`) — toggle/adjust paths call
  `save_state()`, which would otherwise write the real
  `%LOCALAPPDATA%\Prloom` state file. Integration tests can only use
  the binary (`CARGO_BIN_EXE_prloom`) — there is no lib target.
- Live verification against a real repo dispatches real workers
  that push to real fork branches. Only launch in a repo the user
  designated, and terminate by killing worker children first, then
  the Prloom process; clean leftover worktree registrations with
  `git worktree remove -f -f` + `git worktree prune`.
- This is a binary crate: new modules must be declared in `main.rs`;
  unused-code warnings fail the clippy gate above.
