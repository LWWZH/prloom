# Prloom — agent instructions

Single-binary Rust TUI (`src/main.rs`; no lib crate) tracking `@me`'s open GitHub PRs
and dispatching isolated workers (selected backend CLI, default OpenCode) into
per-PR git worktrees. Code comments cite a `spec §…` not in this repo — treat
comments + tests as the spec.

## Commands

```bash
cargo fmt --check            # rustfmt (edition 2024)
cargo check
cargo test --locked          # unit tests + tests/smoke.rs (binary, via CARGO_BIN_EXE_prloom); CI parity
cargo test --locked <substr> # single test, e.g. cargo test --locked settling_blocks
cargo clippy --all-targets --locked -- -D warnings   # CI parity; must stay warning-free
cargo build --release        # target/release/prloom[.exe]; only app-specific arg is --cwd <repo> (plus standard --help/--version)
```

CI (`.github/workflows/ci.yml`) runs fmt (Linux only), clippy `-D warnings`, and tests on
Ubuntu/Windows/macOS, plus a declared-version job on Ubuntu. No `rust-toolchain`/`opencode.json`
in repo. Rust-version policy: **latest stable only** — `rust-version = "1.100"` and older Rust
is unsupported (locked deps' `rust_version`s sit lower but move with bumps — check
`cargo metadata --format-version 1` and keep the floor ≥ the max; bump the pin in
`Cargo.toml` + `ci.yml` together). Treat 1.100 as the API ceiling regardless of your local
toolchain — new std APIs are usable only if they exist in the declared version; keep the pinned
CI job green. Dependabot deliberately ignores the whole `dtolnay/rust-toolchain` action by
name in `dependabot.yml` (covers both `@stable` and the `@1.100` MSRV pin — the latter is a
Rust version, not an action release) — don't remove that ignore. `Cargo.lock` is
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
`vX.Y.Z` must match `version` in `Cargo.toml` (bump both yourself — `release.yml` does not
check this). Fill the PR template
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
  `suppress_signature`. **Category scope (#43):** `Settings.auto_resolve_categories`
  (persisted `Vec<AutoResolveKind>`, default all four kinds via named serde default —
  Needs Attention / CI Failed / Changes Requested / Conflicted, the only dispatchable
  kinds; tolerant `Unknown` deserialization + `sanitize()` drop/fallback) narrows the
  Auto branch further: `App::auto_resolve_eligible` any-matches the scope through the
  exact `filter_matches` predicates (never `active_filter`/search), precomputed into
  `DecideCtx.auto_resolve_eligible` at all three sites (Manual passes `true` and ignores
  it), gated in `decide()` after the master switch and before budget/dedup with the
  same bookkeeping-progress semantics. A lone review-thread PR is covered *only* by
  Needs Attention. Settings rows are coupled in four places: `draw_settings` rows vec
  *and* its height-adaptive block height (10 rows, indices 0–9; scope bool rows 1–4
  directly under the master row), the `adjust_setting` match (arms 1–4 toggle kinds,
  arm 9 cycles `worker_backend`), and the `.min(9)` selection clamp — change all together.
  Backend cycling snapshots into `WorkerJob` at dispatch, so running workers keep their
  backend and toggling touches no budgets/dedup state. In `handle_key` the guard order is
  load-bearing (Ctrl+C → shutting_down → init_in_flight → search → cleanup modal →
  fatal error, where `r` = retry discovery and `A`/`a`/`R`/`f`/`o`/`u`/`x` answer unavailable →
  `C` → `?`/`q`/tabs → help → global `r`/`A` → tab handlers, where Dashboard-only `o`/`R`/`u`
  live); guards answer action
  keys with `set_status` carrying an explicit `StatusKind` (Warning persists, Info/AutoOn/
  AutoOff expire after `STATUS_INFO_TTL`; never sniff the kind from message prefixes, and
  never assign `status_message` directly outside `set_status`/`expire_status_at`) instead of
  dropping them, and in normal chrome feedback goes only in the status-bar row (`draw_status_bar`),
  never the header line (the fatal-error screen folds it into its own lines instead).
  New action keys must join `is_action_key` (`r`/`R`/`A`/`a`/`f`/`o`/`u`/`x`/F5) — the
  shutting_down/init_in_flight/help guards key off it — *and* be added to the fatal-error
  guard's separate explicit list, which does not consult `is_action_key` (F5 is currently
  missing there and drops silently in that state); search intentionally treats action
  characters as query text. Also update `HELP_TEXT` (`ui/mod.rs`; tests pin its wording)
  and the README TUI guide in the same change.
- **Round-budget reset** (`R`, Dashboard-only — lowercase `r` is the global manual
  resolve): `TrackerState::reset_rounds()` (`tracking/engine.rs`) zeroes auto/manual
  counters, clears `suppress_signature`/`last_signature`, and returns only
  `Exhausted → Active` (clearing only its budget-exhausted stop reason); episode,
  history, and settlement state (`Settling` included) are untouched. The app side
  (`reset_selected_rounds`) refuses with ⚠ + log when there is no PR selected, no
  tracker, the PR is merged/closed, the episode ended (`WaitingMerge`), or a worker
  is running/queued; it never creates a tracker and is not freshness-gated — it only
  edits local counters, saves, then kicks `spawn_refresh` + `spawn_revalidations` so
  any dispatch still re-passes every `decide()` gate (AUTO-OFF, settling, and
  unwritable-head included). Never dispatch directly from a reset.
- **Dashboard filters (#21) are single-select triage views, display-only:**
  `App.active_filter: Filter` (default `AllPRs`, first-class — not an empty set);
  `Space`/`n`/`h`/`i`/`t`/`c`/`w`/`v`/`m`/`e` select All/NeedsAttention/ChangesRequested/CiFailed/
  UnusualCi/Conflicted/Waiting/ReadyForReview/ReadyToMerge/Exhausted, re-pressing the active chip (or Space)
  returns to AllPRs, and selection resets `selected` + `detail_scroll`. Removed keys
  `p`/`d`/`g` fall through to the no-action status (Logs `p` is a separate handler); search
  composes *after* the filter in `filtered_prs()`, and search-mode letters are query text.
  Views overlap and never affect `evaluate()`/`decide()` dispatch. Semantics that bite:
  ChangesRequested is current-head only (`has_current_request_changes`; old-SHA is
  carry-over, a thread alone does not qualify); ReadyForReview = non-draft + non-actionable
  + (ReviewRequired ∨ carry-over ∨ WaitingReReview); Waiting = pending ∨ unusual-terminal
  ∨ mergeable UNKNOWN ∨ settling ∨ WaitingMerge/WaitingReReview; ReadyToMerge = non-draft +
  details_ok + Mergeable + all current-head checks passing + non-actionable + decision ∉ {ReviewRequired,
  ChangesRequested} + no carry-over + not settling (WaitingMerge allowed; Approved-or-none
  counts — approximation, no branch-protection data); UnusualCi (#35) = any current-head
  `UnusualTerminal` check (`has_unusual_current_checks()`; overlaps Waiting, never Needs
  Attention/CI Failed on its own, drafts/`details_ok` not excluded); Exhausted (#46) =
  tracker `Phase::Exhausted` only (`decide()` sets it at budget-out, `reset_rounds()` clears
  to `Active`; never counters/stop-reason string, no actionable/details/draft gating — manual
  `r` still possible, never an auto-resolve scope kind). Adding/changing a chip touches,
  together: `Filter` enum + `label()` (`app.rs`), `FILTERS[10]` order + `filter_label()`
  short names (`ui/mod.rs`), the key map in `handle_dashboard_key`, `HELP_TEXT`'s chip line
  (tests pin `Space/n/h/i/t/c/w/v/m/e…` and forbid numeric chip keys), and README. Chip counts
  are `prs.iter().filter_matches` (listed PRs; ignore search), the narrow short labels are
  chosen by *measured* `wide_w > width` (~175 cols at 1-digit counts, grows with digits and
  search text — not a fixed cutoff), and `filters_h` (1 wide, else the packed narrow row
  count with a 2-row minimum) feeds dashboard
  body/detail heights.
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
  selected-backend spawn, `kill_process_tree` (`taskkill /T`, defined here), and `app.rs`'s
  `spawn_platform_opener` (the `o`/browser action — an injectable `BrowserOpener` returning
  `io::Result` so failures surface as log + ⚠ status instead of being discarded).
- `ui/mod.rs` is the entire UI in one file (all `draw_*`, `pr_status_label`, `HELP_TEXT`,
  TestBackend layout tests) — there are no per-screen modules to hunt for. The remaining
  `git/`, `persistence/`, `config/`, `logging/` modules are named by role in `main.rs`'s mod list.

## Hard-won facts (do not regress)

- **GraphQL gateway flakes (502/503/504, truncated bodies) on heavy queries** (64-PR repo
  measured). Bulk refresh uses three split list queries (A required; B/checks degrade) merged
  by PR number + **batched details (8 PRs/request, `detail_query_batch`)**, retrying transient
  errors for up to 3 attempts total (`is_retryable_gateway_error` also matches rate-limit,
  connection-reset, and timed-out; auth not retried — and an exit-0 truncated body is *not*
  retried, since the retry predicate is only consulted on non-success exit). Don't reintroduce a
  mega-query or one-PR-per-request details in the bulk path (targeted `fetch_pr` revalidation is the
  exception). Failed/missing B/checks/details degrade a row to `details_ok=false`
  (display-only, never dispatched); A failing fails the poll → stale. Threads/permissions
  exist only in the GraphQL detail (`gh pr list --json` has none).
- **Repo hooks can veto worktree creation** (vanished `post-checkout` binary → exit 127 after
  a complete checkout). Only `worktree add` (incl. its `FETCH_HEAD` fallback) and Prloom's
  fallback commit pass `-c core.hooksPath=<empty dir>` (`no_hooks_args`, `git/worktree.rs`) —
  fetch, `add -A`, and prune do not; and HEAD is verified (with `FETCH_HEAD` fallback) only
  after a *failed* add, while a successful exit is trusted as-is. The worker agent's own
  commits still run repo hooks.
- **Worktree deletion is slow/locking:** interrupted adds stay `locked` ("initializing");
  `node_modules` trees exceed MAX_PATH (verbatim `\\?\` deletion), and pnpm files are often
  read-only or transiently locked by AV (delete retries with backoff + readonly-clearing).
  Unregister is registration-only and fast: delete the `.git/worktrees/<id>` admin dir (via
  the dest `.git` gitfile, else scan admin `gitdir` files) + `git worktree prune --expire now`
  — never `git worktree remove`, which deletes the tree inline and was killed at its 60s
  runner timeout mid-delete (live-verified ~60s stall before `Finished`, then background
  delete failing on the remains; the error was also collapsed to a bool and lost). Delete
  the tree off-loop in retried `spawn_blocking` background, logged to `logs/cleanup.log` —
  but via two different paths: worker rounds report `WorktreeDeleted { error }` (after
  `Finished`, app-side logged), while startup recovery (detached spawn) and interactive
  cleanup (awaited sequentially in the cleanup task) use `delete_worktree_dir_logged` with
  no `WorktreeDeleted` event. Scan matching uses `Path` equality (git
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
- **CI check classification (#18) — one source of truth:** `Check::classification()`
  (`domain/mod.rs`) → `Pending | Passing | Failing | UnusualTerminal` is the *only*
  derivation consumers (`evaluate()`, engine settlement, UI counts/labels/details) may use —
  never re-derive pass/fail from raw `(status, conclusion)` pairs. Pending statuses dominate
  any conclusion; Passing = SUCCESS/SKIPPED/NEUTRAL; Failing = FAILURE/TIMED_OUT/
  STARTUP_FAILURE (StatusContext `ERROR` maps to Failure) is the only actionable class;
  UnusualTerminal = ACTION_REQUIRED/CANCELLED/STALE, unknown/missing conclusion, or unknown
  status — terminal, but never passing, never clean, never dispatched on.
  `all_current_checks_terminal()` (the settlement gate) ≠ `all_current_checks_passing()`
  (clean): gate-open only permits re-evaluation (a genuine failure beside an unusual check
  can then dispatch), while clean settle in `decide()` additionally requires every current
  check Passing (vacuously true on an empty rollup), Mergeable, and no carry-over. Preserve
  raw values: `github/client.rs` sets `Check.raw_state` only for unrecognised/missing values
  (`None` for recognised), `state_word()` renders `unknown: <raw>`, and
  `App::note_unknown_check_states` logs each distinct raw once per run
  (`seen_unknown_check_states`, run-scoped — call it at every new snapshot-apply site,
  alongside refresh/revalidation). UI/engine precedence mirrors this — label: Settling >
  Waiting phases > actionable > pending (`Waiting CI`) > dominant unusual
  (`ACTION_REQUIRED > CANCELLED > STALE > unknown`) > mergeable-unknown; checks summary:
  failing > pending > unusual (`!n/total`) > empty (`—0`, never `✓0`) > passing (summary
  `✓` counts pure SUCCESS only, SKIPPED/NEUTRAL lumped as `○n`; Details glyphs distinguish
  `○` skipped vs `◐` neutral) — and `status_style` must be
  resolved from the *full* label before `short_status` shortening, or narrow rows lose their
  colour. A new GitHub state/conclusion needs explicit placement in all of the above (never
  squeezed into pass/fail), with table tests in domain/client/engine/UI.
- **Needs Attention counts/labels (#20) must stay single-sourced:** the header count and
  Dashboard tab badge both call `App::needs_attention_count()` — actionable evaluations
  counted over *listed* `prs` only, never `evaluations.values()` (orphaned evaluations
  diverge the two). Every PR-removal path must also drop its evaluation: refresh prunes via
  `evaluations.retain(new_numbers)` (self-heals orphans) and closed-revalidation removes it
  in `handle_revalidation`. `pr_status_label` (`ui/mod.rs`) is a *display-only mirror* of
  `decide()`'s hard-gate order inside the actionable branch (after the Settling/
  WaitingReReview/WaitingMerge early returns): details unavailable > head not writable
  (incl. missing owner/repo) > budget exhausted — change gate order/names in `decide()` and
  mirror them here (tests pin red-bold styling and the narrow `Attention` short form at
  80-col/tiny sizes); never gate dispatch from label logic. Unusual-terminal-only PRs (e.g.
  ACTION_REQUIRED) are Waiting, not Needs Attention.
- **Settlement timeout is warn-only:** it logs once per episode but never opens the gate —
  no dispatch (auto/manual) until `settlement_gate_open()`: every new-head check terminal
  (UnusualTerminal counts as terminal *here*) AND mergeable != UNKNOWN. Gate-open ≠ clean
  settle (see CI classification above).
- **Worker prompt is contractually minimal + one-pass** (first line PR number + categories
  only, plus the static `ONE_PASS_SCOPE` suffix in `worker/prompt.rs`: fix in code, then
  exit — no CI/review waiting, commenting, thread replies, or label/body edits, with one
  narrow #44 carve-out: a worker whose fix addresses an open review thread commits first,
  then silently resolves that thread itself (`resolveReviewThread` via `gh api graphql`)
  and leaves unaddressed threads open; the instruction is conditional on reaching GitHub,
  so network-off Codex (#10) cannot resolve and its threads stay open — Prloom itself never
  resolves threads. Prloom's engine does the tracking and redispatches): never interpolate
  CI logs/review/GitHub text into prompt or push targets (untrusted input). The suffix is
  advisory, so `executor.rs`
  hard-kills any worker exceeding `WORKER_TIMEOUT` (60m) via the cancel path — outcome is
  still judged by remote head SHA (`CancelledAfterPush` settles normally).
- **Push safety:** always PR head repo+ref via transport-preserving `push_url`
  (`git/repository.rs`); never base branch, never force-push. Verdict is remote head SHA
  (`decide_outcome`), not the agent exit code.
- **Update-with-base (`u`, #17) is not a dispatch path:** `GithubClient::update_pr_branch`
  issues one `PUT …/pulls/{n}/update-branch` with the snapshot's `expected_head_sha`
  (422 on head-moved/conflict/already-up-to-date) — single attempt, never via the
  retrying `gh_json` (a mutating PUT must not be re-sent with a stale expected SHA, and
  the 202 body may be empty). Guards (merged/closed, `details_ok=false` or empty
  `head_sha`, no GitHub client, worker running/queued for the PR, any update already in
  flight — single-flight globally) answer ⚠ + Logs with no API call; `BranchUpdateMsg`
  captures number + base_ref at press time, so completion feedback names the original
  PR even if the selection/snapshot changed meanwhile. Success only kicks
  `spawn_refresh` — no round counted, no budget/suppression/episode/settlement state
  touched, `decide()` untouched.
- **Shutdown/cleanup:** quit only via `request_quit` (`q`/Ctrl+C; never set `should_quit`
  directly; second quit forces). It cancels running workers, drops the queue, and waits for
  `Finished` up to `SHUTDOWN_GRACE` (30 s) before tree-killing `WorkerInfo.pid`s. Worktree
  pane rows come from a cached async scan merged with live workers and `pending_deletes`
  (shown as Deleting, overriding Orphan) in `worktree_rows()` — never disk in draw.
  Uppercase `C` (lowercase `c` = Dashboard-only Conflicted filter) scans
  `for_cleanup` then needs `y`/`Y`/`Enter` (any other key cancels the modal, `q` included);
  candidates are Orphan +
  RegisteredMissing only, re-filtered at execute time against running + `pending_deletes`.
- **Startup:** dashboard renders from frame 1; prep (deps → discover → recovery → auth) runs
  on a scratch `App` sharing the `prep_progress` Arc, merged via `apply_prep_outcome` (a
  storage-root change clears cached scan/`pending_deletes`/staged cleanup/modal), PR fetches
  report staged `FetchProgress` — all in the banner. Don't block the draw loop on prep/retry
  or slow recovery with inline deletion. Quit before discovery must not `save_state()`
  (run loop guards saves with `repo.is_some()`; global root would be clobbered).
- **UI traps:** measure/truncate/wrap with `text_width()` (`unicode-width`; CJK = 2), never
  `len()`/`chars().count()`. Compact chrome is three separate predicates — header
  `h<30||w<100`, footer `h<30||w<140`, banner height `h<30` only; non-compact header needs
  **4 rows** (3 clipped line 2: Refresh/AUTO/Deps); status-bar row always present in normal
  chrome (the fatal-error screen replaces it wholesale and folds the status message into its
  own lines); PR rows drop columns by width so status/checks survive 80×24. The top chrome
  (`header()`/`tab_bar()`/`draw_status_bar()`/`footer()`) consumes one `TopChrome` snapshot
  computed in `draw()` — the needs/running counts and the `checking_deps` suppression (no
  false MISSING/badges while probing) have single definitions there; header lines are fitted
  by segment priority in `fit_line` (deps-OK/workers/PR-count shed first, identity truncates,
  AUTO/needs last) instead of clipping at the right edge. Palette: red = needs-attention,
  yellow = caution (⚠/AUTO OFF/STALE/deps-missing), green = AUTO ON, cyan = transient info.
  Scrolling: `PAGE_STEP=10` is a constant; `End` sentinels differ per pane
  (10_000 help/details, `usize::MAX` In Progress — normalized by the tick's inline
  worker-selection clamp and by `selection_index()`, *not* by `clamp_scrolls()`, which only
  covers help/detail/log scroll, while Logs uses a `log_follow` bool instead — no sentinel:
  `End`/re-entering Logs/`p`/`a` set it and `clamp_scrolls` pins `log_scroll` to
  `log_max_offset()` while it holds) and the
  tick's `clamp_scrolls()` and draw's `max_offset` normalize the help/detail/log ones — keep
  `help_total_lines()`/`detail_line_count()` in sync with draw, pre-wrap Help via
  `wrap_to_lines` (ratatui Paragraph wrap+scroll strands the last lines), and reset
  `detail_scroll` in the keyboard selection/search/filter handlers — note a refresh that
  clamps the effective selection does *not* reset it (the tick only caps it to the new
  total). Dashboard paging scrolls expanded
  Details instead of selection; Logs prints chronologically (offset = lines from top,
  oldest first) pinned to the bottom while `log_follow` holds — scrolling up freezes the
  window, `End` resumes following; draw records the pane height in the `log_viewport`
  `Cell` (like `pr_list_offset`) so keys/clamp can compute `log_max_offset()` without
  draw-time IO. Worker tail is
  newest-last, capped at 60 — render from the end. Expanded Details carries three
  keyboard-only button lines (`[ Open PR #N in browser (o) ]` for the selected PR;
  `[ Update with <base> (u) ]` naming its `base_ref`, shown for every PR when
  expanded; `[ Reset rounds (R) ]` only with a tracker — there is no mouse capture
  anywhere): all must stay counted by `detail_lines`/`detail_line_count`, with
  line-count-sync and tiny-tier tests like the existing `*_button_*` ones.

## State & testing

- State root: `%LOCALAPPDATA%\Prloom\<owner>\<repo>\` (else `~/.local/share/prloom/`,
  else gitignored `./.prloom-data/`); the `<host>` segment is omitted only for the
  default host `github.com` (case-insensitive) and kept for GHES hosts, so
  `Storage::for_repo` never collides across hosts (#19): `state.json` (atomic
  tmp+rename), `logs/`, `worktrees/`. On upgrade, `try_discover` renames the legacy
  `<host>/...` `state.json` into the new root (`Storage::migrate_state_from`, new
  root wins, no `SCHEMA_VERSION` bump) and `spawn_worktree_scan` dual-scans the
  legacy `worktrees/` until it's gone (best-effort: a legacy read error warns and
  skips that root instead of failing the scan) — only `state.json` moves, never trees
  (absolute registration/recovery paths). `no_hooks_dir` depth invariant is
  `<root>/worktrees/<leaf>` in both layouts, pinned by test in `git/worktree.rs`.
  Corrupt state must error into Logs, never panic.
- **New fields on any persisted struct (`Settings`, `TrackerState`, `PersistedState`,
  `WorkerRecord`) need `#[serde(default)]` matching `Default`** (named fn if default is
  `true`) or old state files fail to load wholesale. `SCHEMA_VERSION` is exact-match — bumping
  loses all existing trackers/settings; prefer serde defaults. `Settings::sanitize()` clamps
  hand-edited values on load/adjust.
- Test without network: `tracking::engine` + `domain::test_support`; commands via
  `FakeRunner`. `app.rs` key/adjust tests must use `test_app()` (tempdir `Storage` — keep the
  `TempDir` alive) + `press_key`, else `save_state()` writes real `%LOCALAPPDATA%` state, and
  any test pressing `o` must first install `stub_opener(app, fail)` or it really launches a
  browser (the default `browser_opener` is `spawn_platform_opener`). UI
  layout tests use `rendered_frame`/`rendered_row` (TestBackend) — assert at 80×24 and tiny
  sizes. Integration tests get only the binary (`CARGO_BIN_EXE_prloom`); new modules go in
  `main.rs` (binary crate, no lib). If smoke tests fail with `Os { code: 3, NotFound }` after
  the checkout was moved, the test binary baked in a stale `CARGO_BIN_EXE_prloom` path —
  force a rebuild (touch `tests/smoke.rs`); CI's fresh checkouts can't hit this, which is
  also why CI must never cache `target/`.
- Live runs against a real repo dispatch real workers that push to real fork branches —
  only in a user-designated repo; kill worker children first, then Prloom, and clean
  leftovers with `git worktree remove -f -f` + `prune`.
