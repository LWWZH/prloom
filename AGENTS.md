# Prloom — agent instructions

Single-binary Rust TUI (`src/main.rs`; no lib crate) tracking `@me`'s open GitHub PRs
and dispatching isolated workers (selected backend CLI, default OpenCode) into
per-PR git worktrees. Code comments cite a `spec §…` not in this repo — treat
comments + tests as the spec.

## Commands

```bash
cargo fmt --check            # rustfmt (edition 2021)
cargo check
cargo test                   # in-module unit tests + tests/smoke.rs (binary-level, via CARGO_BIN_EXE_prloom)
cargo test <name-substr>     # single test, e.g. cargo test settling_blocks
cargo clippy --all-targets   # must stay warning-free
cargo build --release        # target/release/prloom[.exe]; only CLI arg is --cwd <repo>
```

CI (`.github/workflows/ci.yml`) runs fmt (Linux only), clippy `-D warnings`, and tests on
Ubuntu/Windows/macOS, plus a declared-version job on Ubuntu. No `rust-toolchain`/`opencode.json`
in repo. Rust-version policy: **latest stable only** — `rust-version = "1.100"` and older Rust
is unsupported (the locked deps would build on 1.88+, but the floor is deliberately latest; bump
the pin in `Cargo.toml` + `ci.yml` together, and keep `rust-version` ≥ every locked dep's
`rust_version` per `cargo metadata`). Treat 1.100 as the API ceiling regardless of your local
toolchain — new std APIs are usable only if they exist in the declared version; keep the pinned
CI job green. Dependabot deliberately ignores the pinned `dtolnay/rust-toolchain@1.100` ref
(it is a Rust version, not an action release) — don't remove that ignore. `Cargo.lock` is
committed (binary crate) and CI runs `--locked`: commit lock updates with dependency changes.
Runtime externals
(`git`, authenticated `gh` with `repo` scope, and the *selected* worker backend CLI —
`opencode`/`claude`/`codex`/`copilot`, each with its own login) are not
installed/authenticated by the app, and Prloom reads/stores/logs no backend keys or
tokens. All four backends are probed at startup prep so switching is instant, but
only the selected one gates `required_present` — unselected missing CLIs never warn
or badge. Missing deps still start the TUI (banner + Logs) so the problem is inspectable.

Commits & releases: branch from `main` with conventional subjects (`feat:`, `fix:`, `docs:`,
`chore(deps):`, …) — tagged-release notes are generated from commit subjects since the previous
tag (`.github/workflows/release.yml`), so direct-to-main commits count too. A release tag
`vX.Y.Z` must match `version` in `Cargo.toml` (bump both). Fill the PR template
(`.github/PULL_REQUEST_TEMPLATE.md`: summary, linked issue, testing, impact incl.
schema/rust-version notes); process details in `CONTRIBUTING.md`.

## Architecture

- `domain/` — pure PR/check/review model + `evaluate()` (no IO; caller supplies `@me`;
  fixtures in `domain::test_support`).
- `tracking/engine.rs` — pure state machine. **Single dispatch gate:** `decide()` is the
  only place that may authorize dispatch, and it also mutates episode/phase bookkeeping
  (settlement, episode end/start, exhaustion, carry-over). Refresh-auto, revalidation
  (`msg.source`), and manual-`r` paths in `app.rs` must all go through it — change dispatch
  semantics here first, with tests in the same file.
- `app.rs` — event loop: refresh → decide → queue → revalidate → worker. Prep/refresh/
  revalidation/worker/worktree-scan/cleanup are spawned tasks reporting over channels
  (`biased select!`); the 200 ms tick polls, expires status, refreshes the cached worktree
  scan (~5 s), and clamps scrolls. Never do IO/git/`read_dir` in draw. `tracing` has no
  subscriber — user-visible logs are the in-app `logs` deque (cap 2000); don't add a stdout
  subscriber (corrupts the TUI).
- **Auto-resolve toggle** (`Settings.auto_resolve_enabled`, persisted, default OFF; `A` on
  every tab, lowercase `a` Dashboard-only alias — Logs' `a` = show-all — or Settings row 0):
  plumbed via `DecideCtx` to all three `decide()` sites. The gate is in `decide()`'s Auto
  branch *after* settlement/episode transitions, so OFF still progresses bookkeeping,
  manual `r` is unaffected, running workers drain, queued auto workers drop at revalidation
  `decide()` (not counted). Don't gate only at enqueue/refresh (in-flight revalidations slip
  through) or purge the queue bypassing `decide()`; toggling must not reset budgets or
  `suppress_signature`. Settings rows are coupled in four places: `draw_settings` rows vec
  *and* its `Length(8)` block height (6 rows, indices 0–5), the `adjust_setting` match
  (arm 5 cycles `worker_backend`), and the `.min(5)` selection clamp — change all together.
  Backend cycling snapshots into `WorkerJob` at dispatch, so running workers keep their
  backend and toggling touches no budgets/dedup state. In `handle_key` the guard order is
  load-bearing (Ctrl+C → shutting_down → init_in_flight → search → cleanup modal →
  fatal error, where `r` = retry
  discovery → `C` → `?`/`q`/tabs → help → global `r`/`A` → tab handlers); guards answer action
  keys with `set_status` (⚠ persists, info expires after `STATUS_INFO_TTL`) instead of dropping
  them, and feedback goes only in the status-bar row (`draw_status_bar`), never the header line.
- `github/client.rs` — all GitHub access via `gh` only (no own auth).
- `worker/` — `backend.rs` is the argv table (`WorkerBackend::build_args`, `label`/
  `program`/`version_args`, cycle order, tolerant serde; per-backend argv pinned by tests
  there, trust decisions in the `build_args` arm comments); `executor.rs` lifecycle is
  backend-generic (worktree → `resolve_program` → selected backend spawn → fallback
  commit/push → outcome event; long-lived spawn bypasses `command.rs` by design,
  pipes drained by pumps aborted after 5 s, output never parsed); `manager.rs` queue
  types + `decide_outcome`. Backend selection is not a dispatch concern — `decide()`
  is untouched by it; the backend is snapshotted from Settings at dispatch.
- `command.rs` — only place *short-lived* commands spawn (`CommandRunner`; `FakeRunner` for
  tests, keyed by exact program name only — no per-arg/cwd variation). Exceptions: executor's
  selected-backend spawn, `kill_process_tree` (`taskkill /T`), `app.rs` browser openers.

## Hard-won facts (do not regress)

- **GraphQL gateway flakes (502/503/504, truncated bodies) on heavy queries** (64-PR repo
  measured). Bulk refresh uses three split list queries (A required; B/checks degrade) merged
  by PR number + **batched details (8 PRs/request, `detail_query_batch`)**, retrying transient
  errors 3× (`is_retryable_gateway_error`; auth not retried). Don't reintroduce a mega-query
  or one-PR-per-request details in the bulk path (targeted `fetch_pr` revalidation is the
  exception). Failed/missing B/checks/details degrade a row to `details_ok=false`
  (display-only, never dispatched); A failing fails the poll → stale. Threads/permissions
  exist only in the GraphQL detail (`gh pr list --json` has none).
- **Repo hooks can veto worktree creation** (vanished `post-checkout` binary → exit 127 after
  a complete checkout). Prloom git mutations pass `-c core.hooksPath=<empty dir>`
  (`no_hooks_args`, `git/worktree.rs`) and verify HEAD (with `FETCH_HEAD` fallback) instead of
  trusting exit codes. The worker agent's own commits still run repo hooks.
- **Worktree deletion is slow/locking:** interrupted adds stay `locked` ("initializing");
  `node_modules` trees exceed MAX_PATH (verbatim `\\?\` deletion), and pnpm files are often
  read-only or transiently locked by AV (delete retries with backoff + readonly-clearing).
  Unregister is registration-only and fast: delete the `.git/worktrees/<id>` admin dir (via
  the dest `.git` gitfile, else scan admin `gitdir` files) + `git worktree prune --expire now`
  — never `git worktree remove`, which deletes the tree inline and was killed at its 60s
  runner timeout mid-delete (live-verified ~60s stall before `Finished`, then background
  delete failing on the remains; the error was also collapsed to a bool and lost). Delete
  the tree in retried `spawn_blocking` background (`logs/cleanup.log`;
  `WorktreeDeleted { error }` after `Finished`). Scan matching uses `Path` equality (git
  emits `C:/…`, Prloom `C:\…`, equal as paths) — don't string-compare.
- **Round counting:** only an actual selected-backend spawn counts (`RoundStarted` →
  `record_round_started`), identically for all four backends. Worktree/spawn failures
  are uncounted `InfraFailed` (no dedup suppression); crash/no-change/cancel/push-reject
  suppress same-signature auto-redispatch. Startup recovery sets `suppress_signature`
  for interrupted workers (`try_discover`).
- **Backend argv/trust (final per #9/#10/#11; amendments are deliberate, test-pinned
  changes in `backend.rs`):** OpenCode argv is byte-identical to the historical spawn.
  Claude: `-p … --output-format stream-json --verbose --dangerously-skip-permissions`,
  deliberately no `--bare` (ignores subscription login, needs an API key); accepted
  residual — project `.claude/settings.json` hooks + `.mcp.json` load in untrusted
  folders. Codex: `exec --ephemeral --sandbox workspace-write --json …`; no
  `--full-auto` (removed upstream), no `danger-full-access`, agent network stays off,
  no `--trust` (project config/MCP stay unloaded for ephemeral worktree paths).
  Copilot: `-p … --autopilot --yolo --no-ask-user --max-autopilot-continues 10
  --output-format json --no-auto-update --disable-builtin-mcps --deny-tool
  'shell(git push)'`; no `--trust-folder` (PR-branch hooks/MCP/plugins stay unloaded),
  no `--assisted-approval`; accepted residual — the shell tool can still run `gh`
  write subcommands (scope suffix is advisory for every backend). Live smoke/QA for
  the non-OpenCode backends was waived under #13 (code-only acceptance): only OpenCode
  is live-verified; the other three are pinned by tests in `backend.rs` over the
  shared backend-generic lifecycle.
- **Windows backend shims (#8 spike):** bare `.cmd` names do not spawn (CreateProcess
  PATH search skips them), `cmd.exe /C` truncates a multi-line prompt at the first
  newline, and an explicit `.cmd` path rejects multi-line args. `resolve_program`
  (shared by `command.rs` and the executor) prefers `<program>.exe`, then explicit
  `.cmd`/`.bat` paths, else the bare name (spawn failure → uncounted `InfraFailed`);
  the executor whitespace-flattens the prompt **only** for batch-shim spawns.
- **Settlement timeout is warn-only:** it logs once per episode but never opens the gate —
  no dispatch (auto/manual) until new-head checks are terminal AND mergeable != UNKNOWN.
- **Worker prompt is contractually minimal + one-pass** (first line PR number + categories
  only, plus the static `ONE_PASS_SCOPE` suffix in `worker/prompt.rs`: fix in code, then
  exit — no CI/review waiting, commenting, thread replies, or label/body edits; Prloom's
  engine does the tracking and redispatches): never interpolate CI logs/review/GitHub text
  into prompt or push targets (untrusted input). The suffix is advisory, so `executor.rs`
  hard-kills any worker exceeding `WORKER_TIMEOUT` (60m) via the cancel path — outcome is
  still judged by remote head SHA (`CancelledAfterPush` settles normally).
- **Push safety:** always PR head repo+ref via transport-preserving `push_url`
  (`git/repository.rs`); never base branch, never force-push. Verdict is remote head SHA
  (`decide_outcome`), not the agent exit code.
- **Shutdown/cleanup:** quit only via `request_quit` (`q`/Ctrl+C; never set `should_quit`
  directly; second quit forces). It cancels running workers, drops the queue, and waits for
  `Finished` up to `SHUTDOWN_GRACE` (30 s) before tree-killing `WorkerInfo.pid`s. Worktree
  pane rows come from a cached async scan merged with live workers (`worktree_rows()`) —
  never disk in draw. Uppercase `C` (lowercase `c` = Conflict filter/cancel alias) scans
  `for_cleanup` then needs `y` (any other key cancels the modal); candidates are Orphan +
  RegisteredMissing only, re-filtered at execute time against running + `pending_deletes`.
- **Startup:** dashboard renders from frame 1; prep (deps → discover → recovery → auth) runs
  on a scratch `App` sharing the `prep_progress` Arc, merged via `apply_prep_outcome` (a
  storage-root change clears cached scan/`pending_deletes`/staged cleanup/modal), PR fetches
  report staged `FetchProgress` — all in the banner. Don't block the draw loop on prep/retry
  or slow recovery with inline deletion. Quit before discovery must not `save_state()`
  (run loop guards saves with `repo.is_some()`; global root would be clobbered).
- **UI traps:** measure/truncate/wrap with `text_width()` (`unicode-width`; CJK = 2), never
  `len()`/`chars().count()`. Compact chrome below h<30/w<100–140; non-compact header needs
  **4 rows** (3 clipped line 2: Refresh/AUTO/Deps); status-bar row always present; PR rows
  drop columns by width so status/checks survive 80×24. The `checking_deps` guard is
  duplicated in `header()`/`tab_bar()` to suppress false MISSING/badges while probing — keep
  in sync. Scrolling: `PAGE_STEP=10` is a constant; `End` sets sentinels (10_000 help/details)
  that the tick's `clamp_scrolls()` and draw's `max_offset` normalize — keep
  `help_total_lines()`/`detail_line_count()` in sync with draw, pre-wrap Help via
  `wrap_to_lines` (ratatui Paragraph wrap+scroll strands the last lines), and reset
  `detail_scroll` on selection/search/filter change. Dashboard paging scrolls expanded
  Details instead of selection; Logs offset 0 = newest (Up *increases* it). Worker tail is
  newest-last, capped at 60 — render from the end.

## State & testing

- State root: `%LOCALAPPDATA%\Prloom\<host>\<owner>\<repo>\` (else `~/.local/share/prloom/`,
  else gitignored `./.prloom-data/`): `state.json` (atomic tmp+rename), `logs/`, `worktrees/`.
  Corrupt state must error into Logs, never panic.
- **New fields on any persisted struct (`Settings`, `TrackerState`, `PersistedState`,
  `WorkerRecord`) need `#[serde(default)]` matching `Default`** (named fn if default is
  `true`) or old state files fail to load wholesale. `SCHEMA_VERSION` is exact-match — bumping
  loses all existing trackers/settings; prefer serde defaults. `Settings::sanitize()` clamps
  hand-edited values on load/adjust.
- Test without network: `tracking::engine` + `domain::test_support`; commands via
  `FakeRunner`. `app.rs` key/adjust tests must use `test_app()` (tempdir `Storage` — keep the
  `TempDir` alive) + `press_key`, else `save_state()` writes real `%LOCALAPPDATA%` state. UI
  layout tests use `rendered_frame`/`rendered_row` (TestBackend) — assert at 80×24 and tiny
  sizes. Integration tests get only the binary (`CARGO_BIN_EXE_prloom`); new modules go in
  `main.rs` (binary crate, no lib). If smoke tests fail with `Os { code: 3, NotFound }` after
  the checkout was moved, the test binary baked in a stale `CARGO_BIN_EXE_prloom` path —
  force a rebuild (touch `tests/smoke.rs`); CI's fresh checkouts can't hit this, which is
  also why CI must never cache `target/`.
- Live runs against a real repo dispatch real workers that push to real fork branches —
  only in a user-designated repo; kill worker children first, then Prloom, and clean
  leftovers with `git worktree remove -f -f` + `prune`.
