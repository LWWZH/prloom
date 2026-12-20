# Prloom

[![CI](https://github.com/LWWZH/prloom/actions/workflows/ci.yml/badge.svg)](https://github.com/LWWZH/prloom/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust](https://img.shields.io/badge/rust-1.100%2B-orange.svg)

Track your own open GitHub PRs and dispatch isolated workers — using OpenCode
by default, or Claude Code, Codex, or Copilot CLI if you select them — to fix
actionable problems.

**Status:** pre-1.0 (latest release `0.1.0`; `main` is ahead of it with
multi-backend workers) — APIs, settings, and state schema may change
between minor releases.

## Contents

- [How it works](#how-it-works)
- [Prerequisites](#prerequisites)
- [Build & run](#build--run)
- [TUI guide](#tui-guide)
- [Configuration](#configuration)
- [Data locations](#data-locations)
- [Development](#development)
- [Troubleshooting](#troubleshooting)
- [Windows notes](#windows-notes)
- [License](#license)

Prloom is a single-binary Rust TUI. It polls GitHub for the open PRs authored
by `@me` in a repository, evaluates each one, and — when auto-resolve is
enabled, or when you press `r` — sends an isolated worker (the backend
selected in Settings, OpenCode by default) into a per-PR git worktree to fix
issues such as merge conflicts, failing CI, and
unresolved review feedback. Fixes are committed and pushed back to each PR's
own head branch (never force-pushed, never to the base branch).

> **Caution:** a live run dispatches real workers that can push commits to
> real PR head branches. Auto-resolve is **off by default**; start by
> reviewing the Dashboard and resolving PRs manually with `r` before turning
> automatic dispatch on.

## How it works

```
start Prloom → render the Dashboard immediately
  → probe git/gh/every worker backend CLI (only the selected one is required),
    discover the repo (upstream remote, else origin),
    load per-repo state, recover interrupted workers, check gh auth
  → poll gh every 60s (default) for @me's open PRs
      (split queries + batched per-PR details; degraded rows are
       display-only and never dispatched)
  → evaluate each PR (pure function, no IO)
      ├─ nothing actionable → keep waiting
      └─ actionable → dispatch gate in tracking::engine
                      (fresh state, writable head, no active worker,
                       episode budget, signature dedup, settlement gate)
                      → worker queue (concurrency-capped, default 3)
                      → revalidate with a targeted fresh fetch
                      → isolated git worktree at the PR head SHA
                      → selected backend CLI (opencode run --auto --format json /
                        claude -p … / codex exec … / copilot -p …; argv table in
                        src/worker/backend.rs)
                        with a minimal first line
                        ("Resolve PR #N: <categories>") plus a static
                        one-pass scope: fix in code, then exit.
                        Prloom publishes and tracks settlement; a
                        worker exceeding 60m is killed.
                      → commit leftovers + push to the PR head ref
                      → verify the remote head SHA → Settling
  → Settling blocks all new dispatches for that PR until checks on the new
    head are terminal AND mergeable != UNKNOWN; then re-evaluate from scratch
```

Worker outcomes are judged by the **remote head SHA**, not by the agent's
exit code. A round counts only once the selected worker backend actually
starts — worktree or spawn failures are uncounted infrastructure failures.
The prompt, one-pass scope, timeout, fallback commit/push, and verdict are
identical for every backend; only the spawned program and its argv differ,
and a backend's output is never parsed.

### What counts as actionable

Only **open** PRs authored by `@me`, and only against the **current head
SHA**:

| Reason | Rule |
|---|---|
| Conflict | `mergeable = CONFLICTING` |
| CI failure | A completed check on the current head concluded `FAILURE`, `TIMED_OUT`, or `STARTUP_FAILURE` (a `StatusContext` in `ERROR` also counts as a failure) |
| Review changes requested | A `CHANGES_REQUESTED` review submitted against the current head SHA |
| Review thread | An unresolved, non-outdated review thread not authored by you, tied to the current head (bot threads count) |

Every other CI state GitHub can report is classified explicitly — never
squeezed into pass/fail:

| CI state on the current head | Classification |
|---|---|
| `CheckRun` `QUEUED` / `IN_PROGRESS` / `REQUESTED` / `WAITING` / `PENDING`; `StatusContext` `EXPECTED` / `PENDING` | **Pending** — not terminal (blocks the settlement gate), not actionable; Details shows the actual word (`queued`, `waiting`, `expected`, …) |
| `SUCCESS` / `SKIPPED` / `NEUTRAL` | **Passing** — terminal, counts toward a clean settle; skipped/neutral are shown distinctly from a real success |
| `ACTION_REQUIRED` / `CANCELLED` / `STALE`, a completed check with an unknown or missing conclusion, or an unrecognised status/state | **Unusual terminal** — terminal, but **not** passing and never clean: no worker is dispatched for it, the episode does not end as *Waiting Merge*, and the status names it (e.g. *Waiting CI action*, *CI cancelled*). An unrecognised raw value is preserved for display (`unknown: <raw>`) and logged to Logs once per distinct value per run |

A PR with only unusual-terminal checks therefore waits instead of
settling clean, while a genuine failure alongside one still dispatches
normally (unusual-terminal checks do not block the settlement gate from
opening for it). An empty check rollup shows a distinct no-checks
marker (`—0` / `Checks: none`) rather than a pass, but — with nothing
blocking — can still settle clean when the PR is mergeable.

An old Request-Changes decision carried over onto a new head is **not**
actionable: the PR moves to *Waiting ReReview* and the episode (and its
budget) continues until the reviewer comments on the new head.

### Key rules and safety properties

- **Auto-resolve toggle (default OFF).** Press `A` on any tab (lowercase `a`
  also works on the Dashboard), or use the first Settings row. While OFF, no
  new automatic dispatch happens: running workers finish, queued automatic
  workers are dropped at revalidation without counting a round, and manual
  `r` still works. Polling, settlement, and episode bookkeeping continue, and
  budgets/deduplication are preserved — turning it back ON resumes the same
  episode and refreshes immediately.
- **Round budget.** Default 3 automatic rounds per episode. The first manual
  dispatch in an episode counts toward that budget; manual extras beyond it
  are counted separately and never restore it. An episode ends when a settled
  PR is clean and waiting to merge.
- **Deduplication.** The dispatch signature is the head SHA plus the
  canonical set of actionable reasons. No-change, crash, cancel, and
  push-reject outcomes suppress automatic redispatch of the same signature.
- **Settlement gate.** After a worker pushes, no new dispatch (automatic or
  manual) is allowed until all checks on the new head are terminal and
  `mergeable != UNKNOWN`. Ending an episode clean additionally requires
  every check to be *passing* (`SUCCESS`/`SKIPPED`/`NEUTRAL`) — a
  cancelled, stale, action-required, or unknown-conclusion check is
  terminal but never clean. The settlement timeout (default 30m) only
  logs a warning — it never opens the gate.
- **Push safety.** Prloom only ever pushes to the PR's head repository and
  ref (preserving SSH/HTTPS transport), never to the base branch, and never
  force-pushes. You must hold `WRITE`, `ADMIN`, or `MAINTAIN` permission on
  the PR head repository; otherwise the PR is shown but never dispatched.
- **Minimal worker prompt, one pass only.** Identical for every backend
  (OpenCode, Claude Code, Codex, Copilot CLI). The prompt's first line
  contains only the PR number and the actionable categories (`conflict`,
  `CI failures`, `reviews`); no CI logs, review text, or other GitHub content
  is interpolated
  into it — the agent investigates the PR itself inside the worktree. A static
  scope block then bounds the run: fix the listed categories in code, verify
  locally, and exit immediately. The worker must not wait on, watch, or poll
  CI/reviews/mergeability, and must not comment, reply, resolve threads, or
  edit labels/PR body — Prloom's tracking engine does the waiting and
  redispatches a fresh round if the new head settles actionable. As a backstop
  for an agent that ignores this (or is stuck), a worker running over 60
  minutes is killed; work it already pushed still settles normally.
- **Non-goals.** Prloom never merges, approves, replies to reviews, or
  changes draft state.

## Prerequisites

Prloom does not install or authenticate these for you:

- **git** on `PATH`
- **GitHub CLI (`gh`)**, authenticated with the `repo` scope: `gh auth login`
- **One worker backend CLI** on `PATH`, selected in Settings (default
  OpenCode). Only the selected backend is required; the others may be missing
  without warnings or badges:

  | Backend (Settings) | Program | Auth (Prloom reads/stores/logs none of it) |
  |---|---|---|
  | OpenCode (default) | `opencode` | OpenCode's own login/environment |
  | Claude Code | `claude` | Claude Code's own subscription login |
  | Codex | `codex` | Codex's saved CLI login/environment |
  | Copilot CLI | `copilot` | Copilot CLI's own login, or its token environment variables |

  Workers are launched as `opencode run --auto --format json --title <…>
  <prompt>`, `claude -p <prompt> --output-format stream-json …`,
  `codex exec --ephemeral --sandbox workspace-write --json <prompt>`, or
  `copilot -p <prompt> --autopilot …` respectively (exact argv pinned in
  `src/worker/backend.rs`). Prloom installs and authenticates none of these.

Missing dependencies do not prevent the TUI from starting: they are reported
in the header banner, the Settings tab, and the Logs, so you can inspect the
problem and exit cleanly.

## Build & run

### Prebuilt binaries

Download the archive for your platform from the
[latest GitHub Release](https://github.com/LWWZH/prloom/releases/latest),
extract it (each archive also contains `README.md`, `LICENSE`, and
`CHANGELOG.md`), and run `prloom` (`prloom.exe` on Windows) from inside
any cloned GitHub repository:

| Platform | Archive |
|---|---|
| Linux (x86_64) | `prloom-x86_64-unknown-linux-gnu.tar.gz` |
| Windows (x86_64) | `prloom-x86_64-pc-windows-msvc.zip` |
| macOS (Apple Silicon) | `prloom-aarch64-apple-darwin.tar.gz` |

Prebuilt binaries track tagged releases; `main` may be ahead of the
latest release.

### From source

Requires the latest stable Rust (see [Development](#development)):

```bash
cargo build --release
# from inside any cloned GitHub repository:
target/release/prloom                # or: prloom --cwd /path/to/repo
```

The only application-specific argument is `--cwd <repo>` (default: the
current directory), apart from the standard `--help`/`--version`.

## TUI guide

Four tabs — press `1`–`4`, or `Tab` / `Shift+Tab` to cycle:

| Tab | Purpose |
|---|---|
| **Dashboard** (`1`) | Your open PRs, actionable ones first. Filter chips with counts (click-free single-select below), `/` search over number/title/head/base branch, `↑↓`/`j`/`k` select, `PgUp`/`PgDn` page, `Home`/`End` first/last, `Enter` expands/collapses Details (paging then scrolls the details pane instead of the selection), `f`/`F5` refresh, `o` open the PR in a browser (the expanded Details pane shows an `[ Open PR #N in browser (o) ]` button; success/failure is confirmed in the status bar, with failures also logged), `u` updates the selected PR with its base branch without leaving the TUI (the expanded Details pane shows an `[ Update with <base> (u) ]` button; GitHub merges the latest base HEAD into the head branch server-side with the current head SHA as protection against races, then Prloom refreshes — the update itself dispatches no worker and counts no round), `R` resets the selected PR's round budget and same-signature suppression for the current episode (the expanded Details pane shows a `[ Reset rounds (R) ]` button; the reset itself dispatches nothing) |
| **In Progress** (`2`) | Running and queued workers with round, source, stage, and duration; the latest worker output (`Enter` toggles compact/full tail); the Worktrees pane listing every Prloom-managed worktree as running / deleting / orphan / registered-but-missing. `↑↓` selects running workers first, then queued PRs; `x` (or `c`) cancels the selected entry |
| **Logs** (`3`) | Newest-first in-app event log. `↑↓` scrolls (offset 0 = newest; `Home` = newest, `End` = oldest), `p` filters to the selected PR, `a` shows all |
| **Settings** (`4`) | Adjustable settings (saved immediately) plus read-only repository, dependency, and data-path status |

### Global keys

| Key | Action |
|---|---|
| `r` | Manually resolve the selected PR (same gates as automatic dispatch; works on every tab) |
| `R` | Reset the selected PR's round budget and same-signature suppression for the current episode (Dashboard only; also the `[ Reset rounds (R) ]` button in the expanded Details pane). Dispatches nothing by itself — the next automatic decision still passes every gate, and manual `r` afterwards counts against the restored budget |
| `u` | Update the selected PR with its base branch (Dashboard only; also the `[ Update with <base> (u) ]` button in the expanded Details pane). Asks GitHub to merge the latest base HEAD into the PR's head branch server-side (with the current head SHA as a race check), then refreshes. Refused while a worker is running/queued for the PR, on merged/closed or display-only PRs, or while an update is already in flight; conflicts and already-up-to-date PRs are reported in the status bar and Logs. Counts no round and changes no budget/suppression/episode state |
| `A` | Toggle auto-resolve (every tab; persisted; lowercase `a` is a Dashboard-only alias) |
| `C` | Scan Prloom worktrees and, after a `y` confirmation, remove orphans and stale registrations (running workers are never touched; unfinished agent work in an orphan is lost) |
| `?` / `Esc` | Toggle/close the in-app help (`↑↓`/`PgUp`/`PgDn` scroll it) |
| `q` / `Ctrl+C` | Quit gracefully: running workers are cancelled (their worker process trees are stopped and outcomes recorded), queued workers are dropped, and Prloom exits once they report back (up to a 30s grace period). Press `q` again to force immediate exit |

Dashboard filter chips are single-select views chosen with letter keys;
exactly one is active at a time (`All PRs` by default). Selecting a chip
replaces the previous one, and re-selecting the active chip (or pressing
`Space`) returns to `All PRs`. Search composes with the active filter.
The views overlap — a PR can appear in several — and filtering is
display-only: it never affects dispatch.

| Key | Filter |
|---|---|
| `Space` | All PRs |
| `n` | Needs Attention |
| `h` | Changes Requested |
| `i` | CI Failed |
| `c` | Conflicted |
| `w` | Waiting |
| `v` | Ready for Review |
| `m` | Ready to Merge |

`Ready for Review` means not a draft, not actionable, and awaiting
review (`ReviewRequired`, a Request-Changes carry-over, or the
WaitingReReview phase). `Ready to Merge` means not a draft, details
complete, mergeable with no conflicts, every current check passing,
nothing actionable, no `ReviewRequired`/`ChangesRequested` decision or
carry-over, and not settling — an approximation from the snapshot
Prloom fetches (it has no branch-protection data).

The status bar under the tab bar confirms every action — including
auto-resolve transitions, queued or refused resolves (with the gate reason),
worker starts, and keys pressed while the app is not ready. Informational
messages fade after about 10 seconds; `⚠` warnings stick until replaced. Tab
badges surface problems without switching tabs (needs-attention count on
Dashboard, warning/error count on Logs, `!` on Settings while a dependency
is missing). The layout adapts to small terminals, including 80×24.

### Cancelling workers

On the In Progress tab, `↑↓` moves through the running workers and then
the queued PRs. `x` cancels the selected entry: cancelling a queued PR
removes just that queue entry and does not count a round; cancelling a
running worker counts the round and suppresses same-signature automatic
redispatch.

## Configuration

Settings live in the Settings tab (arrow keys / `←→` to adjust, saved
immediately) and are clamped to sane ranges on load:

| Setting | Default | Range |
|---|---|---|
| Auto-resolve workers | OFF | on/off |
| Worker concurrency | 3 | 1–16 |
| Automatic round limit | 3 | 0–20 |
| PR poll interval | 60s | 5–3600s |
| Settlement timeout | 30m | 1–1440m (warning only) |
| Worker backend | OpenCode | OpenCode / Claude Code / Codex / Copilot CLI (`←→` cycles; only the selected CLI must be installed and authenticated) |

## Data locations

Per-repository state lives under
`%LOCALAPPDATA%\Prloom\<owner>\<repo>\` on Windows
(`~/.local/share/prloom/<owner>/<repo>/` elsewhere; if neither
location is available, `./.prloom-data/<owner>/<repo>/` is used).
The redundant `<host>` segment is omitted for the default host
(`github.com`); for GitHub Enterprise hosts it is kept
(`...\<host>\<owner>\<repo>\`) so the same owner/repo on different
hosts never collides:

- `state.json` — settings, episode/round counters, dispatch signatures, and
  the worker registry (written atomically via tmp+rename, schema-versioned)
- `logs/worker-*.log` — full stdout/stderr of the selected backend CLI per
  worker (`logs/cleanup.log` records worktree deletions)
- `worktrees/` — one detached worktree per worker round, removed afterwards

On restart, settings, episodes, and dedup state are restored; worktrees from
interrupted workers are unregistered and cleaned up in the background (never
resumed), and their signatures are marked suppressed so a restart can't
tight-loop the same dispatch. PR state is always rebuilt from GitHub —
GitHub wins over local memory.

Upgrading from the older layout (`...\Prloom\github.com\<owner>\<repo>\`):
the first run renames the legacy `state.json` into the new root (same
schema — trackers and settings are preserved; if a new-layout state file
already exists it wins). Legacy `logs/` and any leftover `worktrees/` are
left in place on purpose — their absolute paths are still referenced by git
registrations and interrupted-worker recovery — and they remain visible in
the In Progress worktrees pane, removable with `C`. Delete the legacy
directory by hand once it is empty.

## Development

Requires the latest stable Rust (**1.100+**, edition 2021;
`rust-version = "1.100"` in `Cargo.toml`, verified by a dedicated CI job).
Prloom tracks latest stable only — older Rust versions are not supported.
When adopting a newer Rust release, bump `rust-version` in `Cargo.toml`
and the CI pin together.

See [CONTRIBUTING.md](CONTRIBUTING.md) for contribution guidelines and
testing gotchas. Commands:

```bash
cargo fmt --check
cargo check
cargo test            # in-module unit tests + tests/smoke.rs
cargo test <substr>   # single test, e.g. cargo test settling_blocks
cargo clippy --all-targets
cargo build --release
```

Tests need no network: domain/tracking logic is pure, external commands go
through a `CommandRunner` trait with a scriptable fake, and fixtures live in
`domain::test_support`. The crate is a single binary (`src/main.rs`, no lib
crate); the smoke tests exercise it via `CARGO_BIN_EXE_prloom`.

### Architecture

```
src/
  domain/       pure PR/check/review model + actionable evaluation
  tracking/     episode/settlement/dedup state machine; engine::decide is
                the single gate that may authorize dispatch
  github/       all GitHub access via the gh CLI (no own auth)
  git/          repo discovery, remote parsing, worktrees, push destination
  worker/       queue, one-pass minimal prompt, multi-backend executor
                lifecycle (backend.rs holds the per-backend argv table)
  persistence/  atomic JSON state under the per-repo data root
  config/       settings
  command.rs    the single place short-lived commands spawn
  app.rs        event loop: refresh → decide → queue → revalidate → worker
  ui/           ratatui screens
```

All background work (prep, refresh, revalidation, workers, worktree scans,
cleanup) runs as spawned tasks reporting over channels, so the render loop
never blocks on IO or disk scans. Key crates: ratatui, crossterm, tokio,
serde/serde_json, clap, thiserror, chrono, unicode-width.

## Troubleshooting

| Symptom | Likely cause / fix |
|---|---|
| Full-screen "Repository error" | Not in a git clone, or no `upstream`/`origin` GitHub remote. `cd` into a clone (or pass `--cwd`); press `r` to retry discovery. |
| `STATE STALE` banner | The last `gh` poll failed — dispatch is paused by design. Check `gh auth status`, network, and rate limits in Logs. |
| "head repository is not writable" | You lack write permission on the PR's head repository (common for forks); Prloom will never dispatch such a PR. |
| "Needs Attention (details unavailable)" | The per-PR detail fetch (threads/permissions) failed, so the row is display-only until a later poll succeeds — `r`/auto dispatch waits instead of starting. Check Logs for the fetch error and press `f` to refresh. |
| Actionable PR never auto-queues | Auto-resolve is probably OFF — check the header banner, press `A` (or `a` on the Dashboard, or use Settings row 1), or press `r` to resolve manually. |
| "budget exhausted" | The automatic rounds for this episode are used up. Press `R` on the Dashboard (or the `[ Reset rounds (R) ]` button in the expanded Details pane) to reset this PR's counters and suppression for the current episode — automatic dispatch then resumes through the usual gates if auto-resolve is ON. Or press `r` for a manual extra round (still gated), or wait for the PR to settle clean (*Waiting Merge*), which ends the episode. |
| Worker never starts, queue grows | Concurrency cap reached, or revalidation keeps failing/settling — see In Progress and Logs for the exact gate reason. |
| Dependency shown as missing | Install `git` and `gh` (`gh auth login` for `gh` itself), plus the backend selected in Settings (row 6) — only that CLI is required. See the exact probe error in Logs/Settings. |
| Selected backend CLI missing / not authenticated | Prloom never installs, authenticates, or reads keys/tokens for any backend — install the selected CLI (`opencode` / `claude` / `codex` / `copilot`) and log in with its own commands. A missing backend binary fails its spawn attempt as an uncounted infrastructure failure (no round counted, no suppression; later polls retry once the CLI is back). An expired/missing login instead surfaces as a worker that exits without pushing, which is counted and suppresses same-signature auto-redispatch. |
| Corrupt state file | The load error is logged in Logs and Prloom starts with defaults instead of panicking. Fix or delete the `state.json` noted in the log entry. |
| All workers fail with "worktree creation failed" | A repo hook (e.g. `post-checkout`) whose backing binary has vanished can make `git worktree add` exit 127. Prloom disables hooks for its own git operations and verifies HEAD, and treats failures as uncounted infrastructure failures with retry on later polls — but the worker agent's own commits may still trip the broken hook. Repair the hooks in the main checkout (e.g. re-run `prek install`). |
| Leftover worktree directories | Agent-installed `node_modules` trees can exceed Windows path limits; cleanup can be slow. In the In Progress → Worktrees pane, leftovers are classified (orphan / missing); press `C` and confirm `y` to unregister and delete them. |

## Windows notes

Process-tree termination uses `taskkill /T` on Windows (and signals the
worker's pid directly elsewhere); paths follow `%LOCALAPPDATA%`; commands
never go through a shell, so paths with spaces are safe. The terminal is
restored on exit and via a panic hook. If a backend CLI is installed only as
a `.cmd`/`.bat` shim (common for npm installs), Prloom spawns it by explicit
path with the multi-line prompt whitespace-flattened — batch shims cannot
receive multi-line arguments — while `.exe` installs get the prompt intact.

## License

Licensed under the [MIT License](LICENSE). Copyright (c) 2026 LWWZH.

See also: [CONTRIBUTING.md](CONTRIBUTING.md) ·
[SECURITY.md](SECURITY.md) · [CHANGELOG.md](CHANGELOG.md)
