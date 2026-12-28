# Changelog

All notable changes to Prloom are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.3] - 2026-12-29

### Added

- Auto-resolve can now be scoped by PR kind (#43): the four Settings
  rows under the master AUTO switch (all on by default) choose which
  kinds may dispatch automatically — Needs Attention (any actionable
  reason, including a lone review thread), CI Failed, Changes
  Requested (current-head only), and Conflicted. With AUTO on, only
  PRs matching at least one enabled kind auto-dispatch; the header
  shows a narrowed scope (e.g. `AUTO ON (CI Failed)`) and
  out-of-scope PRs wait with a category stop reason in Details/Logs.
  Narrowing the scope drops queued automatic workers for now
  ineligible PRs at revalidation without counting a round, running
  workers finish, manual `r` ignores the scope, and toggling touches
  no round budgets, suppression, or episode/settlement bookkeeping.

### Changed

- `x` is now the only In Progress cancel key: the undocumented `c`
  alias is removed (`c` means only the Dashboard Conflicted filter),
  so pressing it on In Progress reports no action instead of
  cancelling a worker or dropping a queued PR (#41). `x` also now
  gives status feedback in the shutting-down, preparing, help, and
  fatal-error states instead of dropping silently.
- Worker prompt finalised (#42): the one-pass scope suffix is
  shorter and carries no Prloom internal bookkeeping wording
  (rounds, budgets, episodes, settlement, dispatch), and the round
  suffix is dropped from the worker job title and the fallback
  commit message. No change to dispatch, categories, round
  counting, or the worker timeout.
- Updated locked dependencies to the latest releases.

## [0.1.2] - 2026-12-23

### Fixed

- Logs tab now prints chronologically (oldest at the top, newest at
  the bottom) pinned to the bottom: entering the tab and `p`/`a`
  filter changes follow new entries, scrolling up freezes the
  visible window instead of drifting, and `↑`/`↓`/`PgUp`/`PgDn`/
  `Home`/`End` follow the same convention as Help and Details
  (`Home` = oldest, `End` = newest) (#38).
- Dashboard PR list and the In Progress running/queued panes keep
  their viewport stable while the cursor moves inside the visible
  rows, instead of the list jumping on every cursor move; the
  viewport only scrolls when the cursor moves outside it. Filter
  and search changes still reset the view to the top (#36).

### Added

- `Unusual CI` Dashboard filter chip (`t`, #35): PRs with a current-head
  unusual-terminal check (`ACTION_REQUIRED`, `CANCELLED`, `STALE`, or an
  unknown/missing conclusion or status), grouped after CI Failed. Display-only
  like the other chips; overlaps Waiting and never feeds dispatch or the
  Needs Attention count.
- Release checksums: each GitHub Release now publishes
  `checksums.txt` (one SHA-256 per archive) — the single source of
  truth for the Scoop, Homebrew, and Winget package manifests — and
  a Winget workflow auto-opens upstream new-version PRs against
  `microsoft/winget-pkgs` (skipped gracefully when no token is
  configured).
- One-liner install scripts (`scripts/install.sh` for Linux/macOS,
  `scripts/install.ps1` for Windows): download the latest release archive
  for the current OS/architecture, verify its SHA-256 against the
  release's `checksums.txt`, and install `prloom` without sudo/admin or
  prompts (`~/.local/bin` respecting `$XDG_BIN_HOME`/`--prefix` on Unix;
  `%LOCALAPPDATA%\Programs\Prloom` plus a user-PATH entry on Windows).
  Re-running overwrites the same version.
- Prebuilt Linux ARM64 release binary (`prloom-aarch64-unknown-linux-gnu.tar.gz`,
  built on a native ARM64 GitHub runner and smoke-tested with
  `prloom --version` in the release workflow), so ARM Linux users
  (Raspberry Pi, ARM servers, Asahi) no longer build from source. The
  Homebrew tap's Linux ARM branch uses it too; the other three release
  artifacts are unchanged.
- Prebuilt Intel macOS release binary (`prloom-x86_64-apple-darwin.tar.gz`,
  cross-compiled on the Arm64 `macos-latest` runner and verified with
  `file`/`lipo` in the release workflow), so Intel Mac users no longer
  build from source. The Homebrew tap's Intel Mac branch uses it too;
  the other release artifacts are unchanged.

### Changed

- Default worker concurrency lowered from 3 to 2 and default PR poll
  interval raised from 60s to 180s (#37), gentler on local resources and
  the GitHub API gateway. Fresh installs only: existing installations
  keep the settings saved in their `state.json`.
- Migrated the crate from Rust edition 2021 to edition 2024 (internal
  only, no behavior change). Edition 2024 requires Rust 1.85+; the
  project's latest-stable floor (1.100) is unchanged. Formatting and
  clippy now run under the 2024 style edition (import ordering,
  let-chains in place of nested `if let`s).

## [0.1.1] - 2026-12-21

### Added

- Update selected PR with its base branch: press `u` on the Dashboard (or
  the `[ Update with <base> (u) ]` button in the expanded Details pane)
  to have GitHub merge the latest base HEAD into the PR's head branch
  server-side — the equivalent of GitHub's "Update branch" button,
  without leaving the TUI, spinning up a worktree, or burning a worker
  round. The current head SHA is sent as a race check, a refresh follows
  on success, and conflicts/already-up-to-date/head-moved/permission
  failures are reported in the status bar and Logs. The update itself
  dispatches nothing and touches no round counters, suppression,
  episode, or settlement state.
- Per-PR round-budget reset: press `R` on the Dashboard (or the
  `[ Reset rounds (R) ]` button in the expanded Details pane) to zero the
  selected PR's automatic/manual round counters and clear its
  same-signature suppression for the current episode, so automatic
  dispatch can resume for a PR stuck at "budget exhausted" without
  hand-editing state. The reset dispatches nothing by itself — the next
  automatic decision still passes every gate, and settlement state is
  never touched.
- Open selected PR in browser: press `o` on the Dashboard (or the
  `[ Open PR #N in browser (o) ]` button in the expanded Details pane)
  to open the PR in your default browser without leaving the TUI.
  Success/failure is confirmed in the status bar, with failures also
  logged; opening the browser dispatches nothing.
- Pluggable worker backends: in addition to OpenCode (still the default),
  workers can now run under Claude Code, OpenAI Codex, or GitHub Copilot
  CLI, selected with the new persisted **Worker backend** setting
  (Settings row 6). Only the selected CLI must be installed and
  authenticated (each CLI's own login/environment; Prloom reads, stores,
  and logs no keys or tokens), and unselected missing CLIs never warn.
  Round counting, suppression, settlement, cancellation, recovery, the
  60m timeout, fallback commit/push, and the remote-head-SHA verdict are
  identical for every backend.

### Changed

- Dashboard filter chips are now single-select triage views, in order:
  All PRs, Needs Attention, Changes Requested (`h`), CI Failed,
  Conflicted (`c`), Waiting, Ready for Review (`v`), and Ready to Merge
  (`m`); `Space` or re-selecting the active chip returns to All PRs.
  The old Pending Review, Mergeable, Draft, and In Progress chips are
  gone: Ready for Review excludes drafts and actionable PRs, and Ready
  to Merge requires passing current checks and no pending review
  decision, carry-over, or settlement. Dashboard keys `p`/`d`/`g` no
  longer filter (Logs `p` is unchanged). Filtering stays display-only
  and never affects dispatch.
- Per-repository data root drops the redundant `github.com` host segment
  (`%LOCALAPPDATA%\Prloom\<owner>\<repo>\`; GitHub Enterprise hosts keep
  `<host>` so roots never collide), and worker worktree leaves no longer
  repeat the PR number (`w<seq>-pr<N>-<ts>`). On first run after upgrading,
  the legacy `<host>` root's `state.json` is renamed into the new root
  (schema unchanged — trackers and settings are preserved; a new-layout
  state file wins if one already exists); legacy worktrees/logs stay in
  place, remain visible in the worktrees pane, and can be removed with `C`.
- Minimum Rust version raised to 1.100 (latest stable). Prloom now tracks
  latest stable only; older Rust versions are not supported.

### Fixed

- Unusual CI check states are no longer treated as passing:
  `ACTION_REQUIRED`, `CANCELLED`, `STALE`, and unknown/missing
  conclusions are terminal but never clean, so such PRs wait — named by
  a per-kind status (e.g. *Waiting CI action*, *CI cancelled*) — instead
  of labelling Mergeable or settling as Waiting Merge, and no worker is
  dispatched for them. Skipped/neutral still count as passing (shown
  distinctly), pending states still block the settlement gate, and an
  unrecognised raw state value is preserved (`unknown: <raw>`) and
  logged once per distinct value per run.
- Needs Attention header count and Dashboard badge now share a single
  count over the listed PRs, and a PR's status label mirrors the
  dispatch gates (details unavailable > head not writable > budget
  exhausted), so the counters no longer diverge from the rows shown or
  the reasons dispatch waits. PRs with only unusual-terminal checks
  (e.g. `ACTION_REQUIRED`) count as Waiting, not Needs Attention.
- Worktree cleanup no longer deletes trees inline: unregistering a
  worktree is now registration-only (`git worktree remove` could stall
  ~60s on large `node_modules` trees and fail mid-delete), tree deletion
  runs in the retried background path, and failures are logged with the
  real error to `logs/cleanup.log` instead of being silently dropped.
- In Progress rows for running workers with long reason lists (many
  failed checks) now always show the worker's status and duration; the
  reasons/log segments truncate instead of pushing them off the row.
- Dependabot no longer proposes bumping the pinned Rust toolchain
  (`dtolnay/rust-toolchain@<version>` in CI is a Rust version, not an
  action release).
- Tagged releases now always include auto-generated release notes,
  grouped by conventional-commit prefix since the previous tag.
  Previously the release body was only a "Full Changelog" link when
  changes had landed as direct commits instead of merged PRs (as on
  v0.1.0), since GitHub's native notes only summarise merged PRs.

## [0.1.0] - 2026-12-19

First public release.

### Added

- Single-binary Rust TUI that tracks your own open GitHub PRs (via the
  `gh` CLI, no own auth) and shows them actionable-first on a Dashboard
  with search, filter chips, and expandable details.
- Actionable evaluation against the current head SHA: merge conflicts,
  concluded-failing CI checks, changes-requested reviews, and unresolved
  non-outdated review threads.
- Single dispatch gate (`tracking::engine::decide`) with episode/round
  budgets, signature deduplication, and a settlement gate (no new dispatch
  until new-head checks are terminal and mergeable is known).
- Isolated OpenCode workers per round: detached git worktree at the PR
  head SHA, minimal one-pass prompt (PR number + categories only), commit
  + push back to the PR's own head ref (never force-push, never the base
  branch), outcome judged by remote head SHA.
- Auto-resolve toggle (default **OFF**, press `A`), persisted per
  repository, affecting only automatic dispatch.
- Tabs for Dashboard, In Progress (running/queued workers, cancel with
  `x`/`c`, worktree pane), Logs (in-app, newest-first, PR filter), and
  Settings (saved immediately, clamped ranges).
- Graceful quit that cancels running workers and drains them before exit;
  `C` cleanup scan with confirmation for orphan/stale worktrees.
- Per-repository persisted state under
  `%LOCALAPPDATA%\Prloom\<host>\<owner>\<repo>\` (or the XDG / local
  fallback), written atomically; startup recovery for interrupted workers.
- Split, batched GitHub GraphQL polling resilient to gateway flakes;
  degraded rows are display-only and never dispatched.

[Unreleased]: https://github.com/LWWZH/prloom/compare/v0.1.3...HEAD
[0.1.3]: https://github.com/LWWZH/prloom/releases/tag/v0.1.3
[0.1.2]: https://github.com/LWWZH/prloom/releases/tag/v0.1.2
[0.1.1]: https://github.com/LWWZH/prloom/releases/tag/v0.1.1
[0.1.0]: https://github.com/LWWZH/prloom/releases/tag/v0.1.0
