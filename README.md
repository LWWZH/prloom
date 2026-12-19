# Prloom

Prloom is a personal Rust TUI that tracks **your own** open GitHub PRs in the
current repository (`@me`) and automatically dispatches isolated OpenCode
workers to fix actionable problems — merge conflicts, CI failures on the
current head SHA, and unresolved review feedback — pushing fixes back to each
PR's own head branch.

It is not a `gh`/`opencode` wrapper script: the core is a tracking engine
that continuously reconciles fresh GitHub state with per-PR *episodes*
(round budgets, dispatch deduplication, post-push settlement, review
carry-over) so it dispatches neither too early, nor twice, nor on stale data.

## How it works

```
start Prloom → discover repo (upstream remote preferred, else origin)
  → poll `gh` every 15s for @me's open PRs (+ GraphQL review threads/permissions)
  → Tracking Engine evaluates each PR (pure function)
      ├─ no actionable problem → keep waiting (Waiting CI / ReReview / Merge)
      └─ actionable → gates (fresh state, writable head, no worker, episode
                      budget, signature dedup, settlement gate)
                      → Worker Queue (concurrency capped, default 3)
                      → revalidate with a targeted fresh fetch at start time
                      → isolated git worktree at the PR head SHA
                      → `opencode run --auto` with a minimal prompt
                        ("Resolve PR #N: <categories>" — no external text)
                      → commit leftovers + non-force push to the PR head ref
                      → verify remote head SHA → enter Settling
  → Settling blocks *all* new dispatches until checks on the new head are
    terminal AND mergeable != UNKNOWN; then re-evaluate from scratch
```

Worker outcomes are judged by the **remote head SHA**, not the agent's exit
code. A round counts only once OpenCode actually starts.

### Key rules

- **Auto-resolve toggle**: global, persisted, default OFF (`A` on any
  tab — lowercase `a` also works on the Dashboard — or the first
  Settings row). While OFF no new automatic
  dispatch happens — running workers finish, queued auto workers are
  dropped at revalidation (not counted), and manual `r` still works.
  Polling/settlement/episode bookkeeping continue, and budgets/dedup
  are preserved, so turning it back ON resumes the same episode.
- **Auto budget**: 3 rounds per episode (configurable). The first manual
  dispatch counts toward the budget; manual extras beyond it are counted
  separately and never restore it. An episode ends only at a settled
  *Waiting Merge*.
- **Review carry-over**: a Request-Changes against an older SHA that GitHub
  still displays after a push does **not** re-trigger a worker; the PR waits
  in *Waiting ReReview* (episode and budget continue) until the reviewer
  comments on the new head.
- **Deduplication**: dispatch signature = head SHA + canonical actionable
  reason set. No-change / crash / cancel / push-reject outcomes suppress
  automatic redispatch of the same signature.
- **Safety**: only `@me` open PRs; never the base branch; never force-push;
  never merge/approve/reply or change draft state; no dispatch on stale
  GitHub state; fork heads must be writable (`viewerPermission` ≥ WRITE) or
  the PR is shown but never dispatched.

## Prerequisites

Prloom does not install or authenticate these for you:

- **git** on PATH
- **GitHub CLI (`gh`)**, authenticated: `gh auth login` (needs `repo` scope)
- **OpenCode** on PATH (verified against v2.5.1; headless mode used is
  `opencode run --auto --format json --title <...> <prompt>`)

Missing dependencies are reported as a banner + log entries; Prloom still
starts so you can inspect the problem and exit cleanly.

## Build & run

```bash
cargo build --release
# from inside any cloned GitHub repository:
prloom            # or: prloom --cwd /path/to/repo
```

## TUI

Four tabs (keys `1`–`4` or Tab):

| Tab | Purpose |
|---|---|
| Dashboard | @me open PRs (actionable first; rows color-coded by status/checks/review, columns drop out on narrow terminals), filter chips (All, Needs Attention, CI Failed, Conflict, Pending Review, Waiting, Mergeable, Draft, In Progress — combinable, Space clears), `/` search (number/title/head/base), ↑↓ select, PgUp/PgDn page, Home/End first/last, Enter details (PgUp/PgDn scroll the expanded pane), `r` manual Resolve (same gates as auto), `A`/`a` toggle auto-resolve (header shows AUTO ON/OFF; status bar confirms the change), `f` refresh, `o` open PR |
| In Progress | Running + queued workers, round/source/stage/duration, log paths, latest output tail (Enter toggles a taller full-tail pane); `x` cancels (queued: not counted; running: counted + same-signature suppressed); `r`/`A` also work here. The Worktrees pane lists every Prloom-managed worktree (running / deleting / orphan / registered-but-missing) |
| Logs | Newest-first event log with position/scrollbar; ↑↓/PgUp/PgDn scroll, Home = newest, End = oldest; `p` filter to selected PR, `a` all; `r`/`A` also work here |
| Settings | Auto-resolve on/off (OFF; ←→/Enter toggles), worker concurrency (3), auto round limit (3), poll interval (15s), settlement timeout (30m) — adjustable with ←→, saved immediately; read-only repo/remote/paths/dependency status |

The status bar under the tab bar confirms every action — AUTO ON↔OFF transitions, queued or refused resolves (with the gate reason), worker starts, and keys pressed while not ready. Info messages fade after ~10s; ⚠ warnings stick until replaced. Tab badges surface problems without switching tabs: needs-attention count on Dashboard, warn/error count on Logs, and `!` on Settings while a dependency is missing. The layout adapts to small terminals (compact header/footer, wrapped filter chips at 80×24).

`?` shows in-app help (↑↓/PgUp/PgDn scroll it, Esc or `?` closes it). `q` or Ctrl+C quits (terminal is always restored): running workers are
cancelled first — their OpenCode process trees are stopped and outcomes recorded — queued
workers are dropped, and Prloom exits once they report back (press `q` again to force
immediate exit). `C` (on any tab) scans Prloom worktrees and, after a `y` confirmation,
removes orphan directories and stale registrations; running workers' worktrees are never
touched, and unfinished agent work inside an orphan is lost.

## Data locations

Per-repository state under `%LOCALAPPDATA%\Prloom\<host>\<owner>\<repo>\`
(`~/.local/share/prloom/...` on non-Windows):

- `state.json` — settings, episode/round counters, dispatch signatures,
  worker registry (atomic tmp+rename writes, schema-versioned)
- `logs/worker-*.log` — full OpenCode stdout/stderr per worker
- `worktrees/` — one detached worktree per worker round, removed afterwards

On restart, settings/episodes/dedup state are restored, orphan worktrees
from a previous run are cleaned up (never resumed), and PR state is rebuilt
from GitHub — GitHub always wins over local memory.

## Architecture

Single-binary Rust TUI. Domain/tracking logic is pure and UI-independent:

```
src/
  domain/       PR/check/review model + pure actionable evaluation
  tracking/     episode/settlement/dedup state machine (`decide`)
  github/       gh pr list + GraphQL threads/permissions client
  git/          repo discovery, remote parsing, worktrees, push
  worker/       queue types, prompt, OpenCode executor lifecycle
  persistence/  atomic JSON state
  config/       settings
  command.rs    unified structured command runner (no shell string concat)
  app.rs        event loop orchestrating refresh → decide → queue → worker
  ui/           ratatui screens
```

Crates: ratatui, crossterm, tokio, serde/serde_json, clap, thiserror,
chrono, tracing. Async tasks never block the render loop; all decisions
pass through the single `tracking::engine::decide` gate.

## Development & testing

```bash
cargo fmt --check
cargo check
cargo test      # 60+ unit tests; engine logic needs no network
cargo clippy --all-targets
```

Unit tests cover the spec §17 matrix: actionable rules (SHA-scoped checks,
reviews, threads, carry-over), settlement gating/timeout, episode budgets,
signature dedup, queue/worker outcome rules, remote-URL parsing, and
persistence round-trips. External commands are behind `CommandRunner`
trait with a scriptable fake for tests.

## Windows notes

Process-tree termination uses `taskkill /T` (on quit, every running worker's OpenCode tree
is stopped before exit); paths follow `%LOCALAPPDATA%`;
worktree/log paths avoid spaces assumptions by never going through a shell.
Raw-mode terminal restore runs on exit and via a panic hook.

## Troubleshooting

| Symptom | Likely cause / fix |
|---|---|
| Full-screen "Repository error" | Not in a repo, or no `upstream`/`origin` remote. `cd` into a clone; press `r` to retry. |
| `STATE STALE` banner | Last `gh` poll failed — dispatch is paused by design. Check `gh auth status`, network, rate limits in Logs. |
| PR shows "head repository is not writable" | Fork head without write permission; Prloom will never dispatch it. |
| Worker never starts, queue grows | Concurrency cap reached, or revalidation keeps failing/settling — see In Progress + Logs for the exact cancel reason. |
| "budget exhausted" | 3 auto rounds used this episode. Press `r` for a manual extra round (still gated), or wait for Waiting Merge to reset the episode. |
| Actionable PR never auto-queues | Auto-resolve is probably OFF — check the `AUTO OFF — MANUAL ONLY` header banner; press `A` (or `a` on Dashboard, or use Settings row 1) to re-enable and watch the status bar confirm `AUTO: OFF → ON`, or `r` to resolve that PR manually. |
| Corrupt state file | Logs show a persistence error and Prloom starts with defaults; the bad file is left untouched for inspection. |
| All workers fail with "worktree creation failed" | Check repo hooks: a `post-checkout`/`pre-commit` hook whose backing binary vanished (e.g. generated by prek inside a since-deleted worktree) makes `git worktree add` exit 127. Prloom disables hooks for its *own* git operations and verifies HEAD, and treats such failures as uncounted infrastructure failures with automatic retry on later polls — but the agent's own commits may still trip the broken hook. Repair the hooks in the main checkout (e.g. re-run `prek install` / reinstall dependencies). |
| Leftover worktree directories under the data dir | Agent-installed `node_modules` trees can exceed Windows MAX_PATH; cleanup is best-effort. In the TUI, the In Progress → Worktrees pane classifies leftovers (orphan / missing); press `C` and confirm `y` to unregister and delete them long-path-aware. Or delete the (already unregistered) directory manually with a `\\?\`-aware tool during a quiet moment. |
