# Prloom

[![CI](https://github.com/LWWZH/prloom/actions/workflows/ci.yml/badge.svg)](https://github.com/LWWZH/prloom/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust](https://img.shields.io/badge/rust-1.100%2B-orange.svg)
[![Crates.io](https://img.shields.io/crates/v/prloom)](https://crates.io/crates/prloom)
[![Crates.io downloads](https://img.shields.io/crates/d/prloom)](https://crates.io/crates/prloom)

Your open PRs, fixed by your own AI agent. Prloom tracks the GitHub PRs you
authored and dispatches an isolated worker — OpenCode by default, or Claude
Code, Codex, or Copilot CLI if you select one — into a per-PR worktree to
fix merge conflicts, failing CI, and unresolved review feedback. Round
budgets, same-signature deduplication, and a settlement gate keep it from
spamming your branches.

![Animated demo: in the prloom-demo sandbox, PR #1 starts Needs Attention with failing checks; pressing r dispatches a worker that fixes it, CI goes green, and the PR settles to Waiting Merge](https://raw.githubusercontent.com/LWWZH/prloom/main/docs/assets/demo.gif)

*Dashboard against the [`prloom-demo`](https://github.com/LWWZH/prloom-demo)
sandbox — intentionally broken PRs you can safely try Prloom on.*

**Status:** pre-1.0 — APIs, settings, and the state schema may change
between minor releases, and `main` may be ahead of the latest tagged
release.

Prloom is a single-binary Rust TUI. It polls GitHub for the open PRs authored
by `@me` in a repository, evaluates each one, and — when auto-resolve is
enabled, or when you press `r` — sends an isolated worker (the backend
selected in Settings, OpenCode by default) into a per-PR git worktree to fix
issues such as merge conflicts, failing CI, and unresolved review feedback.
Fixes are committed and pushed back to each PR's own head branch (never
force-pushed, never to the base branch).

**Why it exists.** AI-assisted development made opening PRs cheap and
maintaining them the bottleneck: agent sessions end, context evaporates,
branches rot against a moving `main`, and half-finished work expires before
it lands. Prloom was built for that reality — tracking every open PR you
authored, and sending your own agent back to finish the stuck ones, with
the budgets, deduplication, and settlement gate above making sure automated
fixing doesn't create new messes.

Highlights:

- **Four worker backends** — OpenCode (default), Claude Code, Codex, or
  Copilot CLI; only the selected CLI must be installed and authenticated.
- **One dispatch gate** — episode round budgets, same-signature
  deduplication, and a settlement gate decide every dispatch (automatic,
  manual, and pre-launch revalidation); auto-resolve is **off by default**.
- **Dashboard triage** — single-select filter chips, `/` search,
  expandable Details, and open / update-with-base / reset-rounds actions
  without leaving the TUI.
- **Isolated, push-safe workers** — a detached worktree per round, with
  commits pushed only to the PR's own head ref.

> **Caution:** a live run dispatches real workers that can push commits to
> real PR head branches. Auto-resolve is **off by default**; start by
> reviewing the Dashboard and resolving PRs manually with `r` before turning
> automatic dispatch on.

## Contents

- [Quick start](#quick-start)
- [How it works](#how-it-works)
  - [What counts as actionable](#what-counts-as-actionable)
  - [Key rules and safety properties](#key-rules-and-safety-properties)
- [Prerequisites](#prerequisites)
- [Build & run](#build--run)
- [TUI guide](#tui-guide)
- [Configuration](#configuration)
- [Data locations](#data-locations)
- [Development](#development)
- [Troubleshooting](#troubleshooting)
- [Windows notes](#windows-notes)
- [License](#license)

## Quick start

You need `git`, an authenticated GitHub CLI (`gh auth login`, with the
`repo` scope), and one worker backend CLI (OpenCode by default) — see
[Prerequisites](#prerequisites) for the details.

The one-liners download the latest release for your OS/architecture,
verify its SHA-256 checksum against the release's `checksums.txt`, and
install `prloom` — no `sudo`/admin, no prompts, safe to re-run:

```bash
# Linux/macOS: installs to ~/.local/bin ($XDG_BIN_HOME, $PRLOOM_PREFIX, or --prefix)
curl -fsSL https://raw.githubusercontent.com/LWWZH/prloom/main/scripts/install.sh | bash
```

```powershell
# Windows: installs to %LOCALAPPDATA%\Programs\Prloom and adds it to your user PATH
irm https://raw.githubusercontent.com/LWWZH/prloom/main/scripts/install.ps1 | iex
```

Prefer to inspect first, or no shell pipeline? Download the archive for
your platform from the [latest GitHub Release](https://github.com/LWWZH/prloom/releases/latest),
extract it (each archive contains a folder with the binary plus
`README.md`, `LICENSE`, and `CHANGELOG.md`), and run `prloom`
(`prloom.exe` on Windows):

| Platform | Archive |
|---|---|
| Linux (x86_64) | `prloom-x86_64-unknown-linux-gnu.tar.gz` |
| Linux (ARM64) | `prloom-aarch64-unknown-linux-gnu.tar.gz` |
| Windows (x86_64) | `prloom-x86_64-pc-windows-msvc.zip` |
| macOS (Apple Silicon) | `prloom-aarch64-apple-darwin.tar.gz` |
| macOS (Intel) | `prloom-x86_64-apple-darwin.tar.gz` |

Run it from inside any cloned GitHub repository, or from anywhere with
`prloom --cwd /path/to/repo`.

Or install from crates.io (this path requires the latest stable Rust,
1.100+; the prebuilt binaries above have no such requirement):

```bash
cargo install prloom
```

On Windows, [Scoop](https://scoop.sh) users can instead install from the
maintained bucket (auto-updated from each release):

```powershell
scoop bucket add prloom https://github.com/LWWZH/scoop-bucket
scoop install prloom/prloom
```

On macOS and Linux, the [Homebrew](https://brew.sh) tap provides the same
release binaries, including for Linux ARM64 and Intel Macs:

```bash
brew tap LWWZH/prloom https://github.com/LWWZH/homebrew-tap
brew install prloom   # Homebrew 7 may require: HOMEBREW_DEVELOPER=1 brew trust lwwzh/prloom
```

To try it risk-free first, clone the
[`prloom-demo`](https://github.com/LWWZH/prloom-demo) sandbox — its PRs
are broken on purpose (failing CI, a merge conflict) — and press `r` on
one of them. Prefer building from source? See [Build & run](#build--run).

## How it works

```
start Prloom → render the Dashboard immediately
  → probe git, gh, and every worker backend CLI (only the selected
    backend is required), discover the repo (upstream remote, else
    origin), load per-repo state, recover interrupted workers, check
    gh auth
  → poll gh every 180s (default) for @me's open PRs
      (split queries + batched per-PR details; degraded rows are
       display-only and never dispatched)
  → evaluate each PR (pure function, no IO)
      ├─ nothing actionable → keep waiting
      └─ actionable → dispatch gate in tracking::engine
                      (fresh state, writable head, no active worker,
                       episode budget, signature dedup, settlement gate)
                      → worker queue (concurrency-capped, default 2)
                      → revalidate with a targeted fresh fetch
                      → isolated git worktree at the PR head SHA
                      → selected backend CLI (opencode by default; claude,
                        codex, and copilot are the alternatives — the argv
                        table is in src/worker/backend.rs)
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
| `ACTION_REQUIRED` / `CANCELLED` / `STALE`, a completed check with an unknown or missing conclusion, or an unrecognised status/state | **Unusual terminal** — terminal, but **not** passing and never clean: no worker is dispatched for it, the episode does not end as *Waiting Merge*, and the status names it (e.g. *Waiting CI action*, *CI cancelled*). Unrecognised raw values are preserved for display (`unknown: <raw>`) and logged once per distinct value per run |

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
  episode and refreshes immediately. On top of the master switch, the four
  Settings rows below it scope automatic dispatch by kind (#43): with AUTO on,
  only PRs matching at least one ON kind auto-dispatch (Needs Attention = any
  actionable reason, including a lone review thread; CI Failed; Changes
  Requested, current-head only; Conflicted). Out-of-scope PRs wait with a
  category stop reason in Details/Logs; narrowing the scope drops queued auto
  workers for now-ineligible PRs at revalidation (not counted), running workers
  finish, and manual `r` ignores the scope. Waiting / Unusual CI / Ready for
  Review / Ready to Merge are never dispatchable, so they are not offered as
  kinds. The header shows the narrowed scope (`AUTO ON (CI Failed)`).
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
  `CI failures`, `reviews`); no CI logs, review text, or other GitHub
  content is interpolated into it — the agent investigates the PR itself
  inside the worktree. A static scope block then bounds the run: fix the
  listed categories in code, verify locally, and exit immediately. The
  worker must not wait on, watch, or poll
  CI/reviews/mergeability, and must not comment, reply, or edit
  labels/PR body. One narrow exception: if its fix addresses an open
  review thread, the worker commits the fix first and then resolves
  that thread itself (`resolveReviewThread` via `gh api graphql`),
  silently and without replying; threads its fix did not address
  stay open. A backend that cannot reach GitHub from its sandbox
  (Codex, whose agent network stays off) cannot resolve threads —
  they remain open for a later round or manual resolution.
  Prloom's tracking engine does the waiting and
  redispatches a fresh round if the new head settles actionable. As a backstop
  for an agent that ignores this (or is stuck), a worker running over 60
  minutes is killed; work it already pushed still settles normally.
- **Non-goals.** Prloom never merges, approves, replies to reviews, or
  changes draft state, and never resolves review threads itself —
  resolving a thread its fix addressed is the worker's action (see
  above), and only for threads the fix actually addressed.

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

Prebuilt binaries are covered in [Quick start](#quick-start).

### From source

Requires the latest stable Rust (see [Development](#development)). Install
the published crate, or build this checkout:

```bash
cargo install prloom       # from crates.io
cargo build --release --locked
# from inside any cloned GitHub repository:
target/release/prloom                # Windows: target\release\prloom.exe
# or, from anywhere (binary on PATH, or by full path):
prloom --cwd /path/to/repo
```

The only application-specific argument is `--cwd <repo>` (default: the
current directory), apart from the standard `--help`/`--version`.

## TUI guide

Four tabs — press `1`–`4`, or `Tab` / `Shift+Tab` to cycle:

| Tab | Purpose |
|---|---|
| **Dashboard** (`1`) | Your open PRs, actionable ones first — filter chips, `/` search, and expandable Details |
| **In Progress** (`2`) | Running and queued workers (round, source, stage, duration, latest output) plus the Worktrees pane |
| **Logs** (`3`) | Chronological in-app event log (pinned to the newest entries), filterable to the selected PR |
| **Settings** (`4`) | Adjustable settings (saved immediately) plus read-only repository, dependency, and data-path status |

### Global keys

| Key | Action |
|---|---|
| `1`–`4`, `Tab` / `Shift+Tab` | Switch tabs |
| `r` | Manually resolve the selected PR (same gates as automatic dispatch; works on every tab) |
| `A` | Toggle auto-resolve (every tab; persisted; lowercase `a` is a Dashboard-only alias) |
| `C` | Scan Prloom worktrees and, after a `y` confirmation, remove orphans and stale registrations (running workers are never touched; unfinished agent work in an orphan is lost) |
| `?` / `Esc` | Toggle/close the in-app help (`↑↓`/`PgUp`/`PgDn` scroll it) |
| `q` / `Ctrl+C` | Quit gracefully: running workers are cancelled (their worker process trees are stopped and outcomes recorded), queued workers are dropped, and Prloom exits once they report back (up to a 30s grace period). Press `q` again to force immediate exit |

### Dashboard keys

- **Navigate:** `↑↓` / `j` / `k` select a PR, `PgUp` / `PgDn` page the
  selection, `Home` / `End` jump to the first / last PR. `Enter` expands
  or collapses Details; while expanded, `PgUp` / `PgDn` / `Home` / `End`
  scroll the Details pane instead of the selection.
- **Search:** `/` starts searching number, title, head, and base branch
  (typing filters live, `Backspace` edits, `Enter` / `Esc` leaves search
  mode; while searching, every character — including action keys — is
  query text). Search composes with the active filter chip.
- **Refresh:** `f` or `F5` polls GitHub immediately.
- **`o` — open in browser:** opens the selected PR (also the
  `[ Open PR #N in browser (o) ]` button in expanded Details). Success or
  failure is confirmed in the status bar; failures are also logged.
- **`u` — update with base:** asks GitHub to merge the latest base HEAD
  into the selected PR's head branch server-side — the equivalent of
  GitHub's "Update branch" button — using the current head SHA as a race
  check, then refreshes (also the `[ Update with <base> (u) ]` button in
  expanded Details). The update itself dispatches no worker and counts
  no round. It is refused while a worker is running or queued for the
  PR, on merged/closed or display-only PRs, or while an update is
  already in flight; conflicts and already-up-to-date results are
  reported in the status bar and Logs.
- **`R` — reset rounds:** zeroes the selected PR's round counters and
  clears its same-signature suppression for the current episode (also
  the `[ Reset rounds (R) ]` button in expanded Details). The reset
  itself dispatches nothing — the next automatic decision still passes
  every gate, and settlement state is untouched.

Dashboard filter chips are single-select triage views with counts,
chosen with letter keys; exactly one is active at a time (`All PRs` by
default). Selecting a chip replaces the previous one, and re-selecting
the active chip (or pressing `Space`) returns to `All PRs`. The views
overlap — a PR can appear in several — and filtering is display-only:
the active chip and search text never affect dispatch. (Separately, the
persisted auto-resolve scope in Settings reuses these same predicates to
limit automatic dispatch by kind — see "Auto-resolve toggle" above.)

| Key | Filter |
|---|---|
| `Space` | All PRs |
| `n` | Needs Attention |
| `h` | Changes Requested |
| `i` | CI Failed |
| `t` | Unusual CI |
| `c` | Conflicted |
| `w` | Waiting |
| `v` | Ready for Review |
| `m` | Ready to Merge |
| `e` | Exhausted |

Two views are worth defining precisely:

- **Waiting** groups PRs still in flight: pending or unusual-terminal
  current-head checks, unknown mergeability, a settling PR, or one in
  the *Waiting Merge* / *Waiting ReReview* phase. **Unusual CI** shows
  only PRs with a current-head unusual-terminal check (`ACTION_REQUIRED`,
  `CANCELLED`, `STALE`, or an unknown/missing conclusion or status) —
  states that need a re-run, an approval, or GitHub-side attention rather
  than a code fix, so an unusual-terminal check by itself never puts a PR
  in CI Failed or Needs Attention. The views overlap: an unusual-only PR
  is also in Waiting, and one with a genuine failure beside an unusual
  check appears in CI Failed and Unusual CI both.
  **Changes Requested**
  shows only current-head decisions — an old-SHA decision is carry-over
  (*Waiting ReReview*), not actionable.
- **Exhausted** means the PR's tracker is in the *Exhausted* phase — its
  automatic round budget for the episode is spent, so AUTO will not
  dispatch it again. Press `R` to reset its counters (see above) or `r`
  for a manual extra round (still possible; manual extras do not restore
  the auto budget). Phase-only: it does not require the PR to still be
  actionable, so an exhausted PR can also appear under Needs Attention /
  its category chip, or under Waiting.
- **Ready for Review** means not a draft, not actionable, and awaiting
  review (`ReviewRequired`, a Request-Changes carry-over, or the
  WaitingReReview phase). **Ready to Merge** means not a draft, details
  complete, mergeable with no conflicts, every current check passing,
  nothing actionable, no `ReviewRequired`/`ChangesRequested` decision
  or carry-over, and not settling — an approximation from the snapshot
  Prloom fetches (it has no branch-protection data).

The status bar under the tab bar confirms every action — including
auto-resolve transitions, queued or refused resolves (with the gate reason),
worker starts, and keys pressed while the app is not ready. Informational
messages fade after about 10 seconds; `⚠` warnings stick until replaced. With no
message the row shows `Ready · auto ON|OFF` (key hints live in the footer). The
header colours the triage signals — needs-attention red, stale refresh / AUTO OFF /
missing selected backend yellow, AUTO ON green — and at narrow widths sheds
low-priority segments (deps summary, worker/queue and PR counts, then a long repo
name) before ever clipping AUTO or the needs count. Tab
badges surface problems without switching tabs (needs-attention count on
Dashboard, warning/error count on Logs, `!` on Settings while a dependency
is missing). The layout adapts to small terminals, including 80×24.

### In Progress keys

`↑↓` / `j` / `k` move through the running workers and then the queued
PRs (`PgUp` / `PgDn` page, `Home` / `End` jump to the first / last
entry). `Enter` toggles compact/full worker output (the latest lines
are always shown). `x` cancels the selected entry: cancelling
a queued PR removes just that queue entry and does not count a round;
cancelling a running worker counts the round and suppresses
same-signature automatic redispatch. The Worktrees pane lists every
Prloom-managed worktree as running, deleting, orphan, or
registered-but-missing.

### Logs keys

Entries print chronologically (oldest at the top, newest at the
bottom). Entering the tab (and after `p`/`a`) pins the view to the
bottom and follows new entries as they are logged; scrolling up
freezes the visible window. `↑↓` / `j` / `k` scroll toward older /
newer entries (`PgUp` / `PgDn` page; `Home` = oldest, `End` =
newest and resumes following). `p` filters the log to the selected
PR; `a` shows all entries again.

### Settings keys

`↑↓` / `j` / `k` select a row, `←` / `→` adjust it (saved immediately),
and `Enter` on the first row toggles auto-resolve, or on rows 2–5 toggles
that auto-resolve scope kind. See
[Configuration](#configuration) for defaults and ranges.

## Configuration

Settings live in the Settings tab (`↑↓` selects a row, `←` / `→`
adjusts it, each change saved immediately for that repository) and are
clamped to sane ranges on load. In tab order:

| Setting | Default | Range |
|---|---|---|
| Auto-resolve workers | OFF | on/off |
| Auto-resolve: Needs Attention | ON | on/off (any actionable reason, incl. lone review threads) |
| Auto-resolve: CI Failed | ON | on/off (current-head CI failures) |
| Auto-resolve: Changes Requested | ON | on/off (current-head Request Changes only) |
| Auto-resolve: Conflicted | ON | on/off (merge conflicts) |
| Worker concurrency | 2 | 1–16 |
| Automatic round limit | 3 | 0–20 |
| PR poll interval | 180s | 5–3600s |
| Settlement timeout | 30m | 1–1440m (warning only) |
| Worker backend | OpenCode | OpenCode / Claude Code / Codex / Copilot CLI (`←→` cycles; only the selected CLI must be installed and authenticated) |

## Data locations

Per-repository state lives under the first available data root:

- Windows: `%LOCALAPPDATA%\Prloom\<owner>\<repo>\`
- Elsewhere: `~/.local/share/prloom/<owner>/<repo>/`
- If neither is available: `./.prloom-data/<owner>/<repo>/`

The redundant `<host>` segment is omitted for the default host
(`github.com`); for GitHub Enterprise hosts it is kept
(`...\<host>\<owner>\<repo>\`) so the same owner/repo on different
hosts never collides. Each root contains:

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

Requires the latest stable Rust (**1.100+**, edition 2024;
`rust-version = "1.100"` in `Cargo.toml`, verified by a dedicated CI job).
Prloom tracks latest stable only — older Rust versions are not supported.
When adopting a newer Rust release, bump `rust-version` in `Cargo.toml`
and the CI pin together.

See [CONTRIBUTING.md](CONTRIBUTING.md) for contribution guidelines and
testing gotchas. Commands:

```bash
cargo fmt --check
cargo check
cargo test --locked            # in-module unit tests + tests/smoke.rs
cargo test --locked <substr>   # single test, e.g. cargo test settling_blocks
cargo clippy --all-targets --locked -- -D warnings   # CI parity
cargo build --release --locked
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
  ui/mod.rs     ratatui screens (single file)
  logging/      in-app log events
```

All background work (prep, refresh, revalidation, workers, worktree scans,
cleanup) runs as spawned tasks reporting over channels, so the render loop
never blocks on IO or disk scans. Key crates: ratatui, crossterm, tokio,
serde/serde_json, clap, thiserror, tracing, async-trait, chrono,
unicode-width.

## Troubleshooting

| Symptom | Likely cause / fix |
|---|---|
| Full-screen "Repository error" | Not in a git clone, or no `upstream`/`origin` GitHub remote. `cd` into a clone (or pass `--cwd`); press `r` to retry discovery. |
| `STATE STALE` banner | The last `gh` poll failed — dispatch is paused by design. Check `gh auth status`, network, and rate limits in Logs. |
| "head repository is not writable" | You lack write permission on the PR's head repository (common for forks); Prloom will never dispatch such a PR. |
| "Needs Attention (details unavailable)" | The per-PR detail fetch (threads/permissions) failed, so the row is display-only until a later poll succeeds. See Logs for the fetch error; press `f` to refresh. |
| Actionable PR never auto-queues | Auto-resolve is probably OFF — check the header banner, press `A` (or `a` on the Dashboard, or use Settings row 1), or press `r` to resolve manually. If AUTO is on but the header shows a scope (e.g. `AUTO ON (CI Failed)`), the PR's kind may be out of scope — see its Details stop reason; widen the scope in Settings rows 2–5 or press `r`. |
| "budget exhausted" | The episode's automatic rounds are used up. Press `R` (or the `[ Reset rounds (R) ]` Details button) to reset counters and suppression, press `r` for a manual extra round (still gated), or wait for a clean settle (*Waiting Merge*), which ends the episode. |
| Worker never starts, queue grows | Concurrency cap reached, or revalidation keeps failing/settling — see In Progress and Logs for the exact gate reason. |
| Dependency shown as missing | Install `git` and `gh` (`gh auth login` for `gh` itself), plus the backend selected in Settings (row 10) — only that CLI is required. See the exact probe error in Logs/Settings. |
| Selected backend CLI missing / not authenticated | Install the selected CLI and log in with its own commands — Prloom handles no keys or tokens. A missing binary is an uncounted infrastructure failure (retried on later polls); a bad login exits without pushing, which counts a round and suppresses same-signature auto-redispatch (reset with `R`). |
| Corrupt state file | The load error is logged in Logs and Prloom starts with defaults instead of panicking. Fix or delete the `state.json` noted in the log entry. |
| All workers fail with "worktree creation failed" | A repo hook (e.g. `post-checkout`) whose backing binary has vanished can make `git worktree add` exit 127. Prloom disables hooks for its own git operations, but the agent's own commits may still trip the broken hook — repair the hooks in the main checkout (e.g. re-run `prek install`). Failures are uncounted and retried on later polls. |
| Leftover worktree directories | Agent-installed `node_modules` trees can exceed Windows path limits; cleanup can be slow. In the In Progress → Worktrees pane, leftovers are classified (orphan / missing); press `C` and confirm `y` to unregister and delete them. |

## Windows notes

Process-tree termination uses `taskkill /T` on Windows (and signals the
worker's pid directly elsewhere); data paths follow the roots listed
under [Data locations](#data-locations); commands never go through a
shell, so paths with spaces are safe. The terminal is
restored on exit and via a panic hook. If a backend CLI is installed only as
a `.cmd`/`.bat` shim (common for npm installs), Prloom spawns it by explicit
path with the multi-line prompt whitespace-flattened — batch shims cannot
receive multi-line arguments — while `.exe` installs get the prompt intact.

## License

Licensed under the [MIT License](LICENSE). Copyright (c) 2026 LWWZH.

See also: [CONTRIBUTING.md](CONTRIBUTING.md) ·
[SECURITY.md](SECURITY.md) · [CHANGELOG.md](CHANGELOG.md)
