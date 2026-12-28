# Contributing to Prloom

Thanks for your interest in Prloom. This guide covers everything needed to
build, test, and submit changes. For the deep design notes (dispatch gate
semantics, settlement, worktree cleanup, UI traps), see
[AGENTS.md](AGENTS.md) — it is written for coding agents but is the most
complete contributor reference in the repo.

## Prerequisites

- **Latest stable Rust (currently ≥ 1.100)** — Prloom tracks latest stable
  only; older versions are not supported. CI verifies the declared floor.
- To *run* the app against a real repository you also need `git`, an
  authenticated `gh` (`gh auth login`, needs the `repo` scope), and the
  worker backend CLI selected in Settings (row 10; default `opencode`, or
  `claude` / `codex` / `copilot`) on `PATH`, authenticated with that CLI's
  own login. Only the selected backend is required. **Tests need none of
  these and no network.**

## Setup

```bash
git clone https://github.com/LWWZH/prloom.git
cd prloom
cargo build
```

## Commands

```bash
cargo fmt --check            # formatting (rustfmt, edition 2024)
cargo check
cargo test                   # 131 in-module unit tests + tests/smoke.rs (2)
cargo test <name-substr>     # single test, e.g. cargo test settling_blocks
cargo clippy --all-targets   # must stay warning-free (CI denies warnings)
cargo build --release        # target/release/prloom[.exe]; only app-specific arg is --cwd <repo>
```

CI (`.github/workflows/ci.yml`) runs fmt + clippy (`-D warnings`) + tests on
Ubuntu, Windows, and macOS, plus a dedicated declared-version (1.100) test job on Ubuntu.
Run the same commands locally before opening a PR.

### Testing gotchas

- Tests are hermetic: domain/tracking logic is pure, external commands go
  through a `CommandRunner` trait with a scriptable `FakeRunner`, and
  fixtures live in `domain::test_support`. Add tests alongside the code
  they cover.
- In `app.rs`, key/adjust tests **must** use `test_app()` (tempdir-backed
  `Storage`) + `press_key`. Otherwise the test writes real state under
  `%LOCALAPPDATA%\Prloom\...`.
- UI layout tests use `rendered_frame`/`rendered_row` (TestBackend) —
  assert at 80×24 and at tiny terminal sizes.
- Integration tests only get the binary (`CARGO_BIN_EXE_prloom`); there is
  no lib crate (single binary, `src/main.rs`).
- If the smoke tests fail with `Os { code: 3, kind: NotFound }` after you
  *moved* the checkout, the test binary has a stale baked-in
  `CARGO_BIN_EXE_prloom` path. Force a rebuild (`cargo clean` works too)
  — this cannot happen in CI's fresh checkouts.

## Project rules worth knowing

- **Single dispatch gate:** `tracking::engine::decide()` is the only place
  that may authorize dispatching a worker. All trigger paths (refresh-auto,
  revalidation, manual `r`) must go through it. Change dispatch semantics
  there, with tests in the same file.
- **Never interpolate untrusted GitHub text** (CI logs, review bodies, PR
  titles) into the worker prompt or push targets. The worker prompt is
  contractually minimal (PR number + categories only).
- **Never do IO in draw** (no git, no `read_dir`); background work reports
  over channels.
- **Persisted structs** (`Settings`, `TrackerState`, `PersistedState`,
  `WorkerRecord`): new fields need `#[serde(default)]` matching `Default`
  so old `state.json` files still load. Don't bump `SCHEMA_VERSION`
  lightly — it discards existing trackers/settings.
- **Rust version:** `rust-version` in `Cargo.toml` is the latest stable
  (policy: older Rust unsupported). It must stay ≥ the maximum
  `rust_version` of the locked dependencies — check with
  `cargo metadata --format-version 1` when updating `Cargo.lock` — and
  bump it (with the CI pin) whenever you adopt a newer Rust release.

## Pull requests

- Branch from `main`, keep commits focused, and use short imperative
  subjects (a prefix like `fix:`, `feat:`, or `docs:` is welcome).
  Tag-release notes are generated from commit subjects since the
  previous tag and grouped by that prefix (`feat:` → Features, `fix:`
  → Bug Fixes, `chore(deps):` → Dependencies, …), so keep it.
- Fill in the PR template: what changed, how you tested it, and any
  state-schema or rust-version impact.
- Make sure `cargo fmt --check`, `cargo clippy --all-targets`, and
  `cargo test` pass locally — CI enforces the same.
- **Never run Prloom live against a real repository from tests or CI.**
  A live run dispatches real workers that push to real PR head branches;
  only do that from your own terminal, in a repo you designate.

## Cutting a release

Release automation lives in `.github/workflows/release.yml`: pushing a
`vX.Y.Z` tag builds the five platform archives, generates `checksums.txt`
(SHA-256 per asset — the source of truth for the package manifests below),
and publishes the GitHub Release with conventional-commit notes.

1. Bump `version` in `Cargo.toml` to `X.Y.Z` (the tag must match it) and
   run the usual checks (`cargo fmt --check`, clippy, `cargo test --locked`).
2. Tag `vX.Y.Z` and push it; wait for the Release workflow to publish.
3. Verify the Release page lists the five archives **and** `checksums.txt`
   (including the `prloom-aarch64-unknown-linux-gnu.tar.gz` and
   `prloom-x86_64-apple-darwin.tar.gz` lines).
4. **`cargo publish --locked`** (manual on purpose — no standing token in
   CI). Verify with `cargo search prloom`.
5. Package manifests — each updates from the Release, independently:
   - **Scoop** (`LWWZH/scoop-bucket`): the bucket's excavator workflow
     auto-updates `bucket/prloom.json` within hours; no action needed.
   - **Homebrew** (`LWWZH/homebrew-tap`): the tap's scheduled workflow
     rewrites the formula's URL/SHA-256 and only commits after
     `brew audit`/`brew test` pass.
   - **Winget** (`LWWZH.Prloom`): `.github/workflows/winget.yml` auto-opens
     the new-version PR against `microsoft/winget-pkgs` (needs the
     `WINGET_TOKEN` secret); merge it when upstream approves.
6. Awesome-list milestones (check weekly; thresholds are upstream rules):
   - at 25 stars and repo age ≥ 30 days: submit to
     `awesome-opencode/awesome-opencode` (`data/projects/prloom.yaml`);
   - at 50 stars or 2000 crates.io downloads: submit to
     `rust-unofficial/awesome-rust` and `rothgar/awesome-tuis`
     (the latter has no star threshold and is submitted immediately).

## Reporting bugs

Use the bug-report issue template and include your Prloom version, OS and
terminal, and relevant Logs entries (redact tokens and private PR content).
Security vulnerabilities should **not** be filed as public issues — see
[SECURITY.md](SECURITY.md).
