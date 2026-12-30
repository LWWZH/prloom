use crate::command::{CommandRunner, TokioCommandRunner, kill_process_tree};
use crate::config::settings::{AutoResolveKind, Settings};
use crate::domain::*;
use crate::git::repository::{DepsStatus, RepoDiscovery, check_dependencies, discover, push_url};
use crate::github::client::{FetchProgress, GithubClient};
use crate::logging::event::{LogEntry, LogLevel, dispatch_log_line};
use crate::persistence::storage::{PersistedState, StateMigration, Storage, WorkerRecord};
use crate::tracking::engine::*;
use crate::ui::{self, Tab};
use crate::worker::executor::{WorkerEvent, WorkerJob, run_worker};
use crate::worker::manager::{QueuedDispatch, WorkerInfo, WorkerStatus};
use chrono::{DateTime, Utc};
use crossterm::event::{Event as CrosstermEvent, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    AllPRs,
    NeedsAttention,
    ChangesRequested,
    CiFailed,
    UnusualCi,
    Conflicted,
    Waiting,
    ReadyForReview,
    ReadyToMerge,
    Exhausted,
}

/// The Dashboard filter whose predicate defines a persisted
/// auto-resolve kind (#43). Only the four actionable kinds have a
/// mapping; the non-actionable filters are never scope kinds.
fn kind_filter(kind: AutoResolveKind) -> Filter {
    match kind {
        AutoResolveKind::NeedsAttention => Filter::NeedsAttention,
        AutoResolveKind::CiFailed => Filter::CiFailed,
        AutoResolveKind::ChangesRequested => Filter::ChangesRequested,
        AutoResolveKind::Conflicted => Filter::Conflicted,
        AutoResolveKind::Unknown => Filter::NeedsAttention,
    }
}

impl Filter {
    pub fn label(&self) -> &'static str {
        match self {
            Filter::AllPRs => "All PRs",
            Filter::NeedsAttention => "Needs Attention",
            Filter::ChangesRequested => "Changes Requested",
            Filter::CiFailed => "CI Failed",
            Filter::UnusualCi => "Unusual CI",
            Filter::Conflicted => "Conflicted",
            Filter::Waiting => "Waiting",
            Filter::ReadyForReview => "Ready for Review",
            Filter::ReadyToMerge => "Ready to Merge",
            Filter::Exhausted => "Exhausted",
        }
    }
}

enum RefreshMsg {
    Done(std::result::Result<Vec<PullRequestSnapshot>, String>),
}

struct RevalMsg {
    pr_number: u64,
    source: DispatchSource,
    result: std::result::Result<PullRequestSnapshot, String>,
}

/// Outcome of a spawned "update PR branch" request (#17). `base_ref`
/// is captured at press time: by completion the user may have
/// selected another PR (or a refresh replaced the snapshot), but
/// feedback must still name the PR/base that was actually updated.
struct BranchUpdateMsg {
    number: u64,
    base_ref: String,
    result: std::result::Result<(), String>,
}

/// Preparation stages shown in the banner while startup runs as a
/// spawned task. `RecoveringWorktrees` is only entered when a prior
/// run left interrupted worker records to unregister.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepStage {
    CheckingDeps,
    DiscoveringRepo,
    LoadingState,
    RecoveringWorktrees { done: usize, total: usize },
    Authenticating,
    Ready,
}

#[derive(Debug, Clone)]
pub struct PrepProgress {
    pub stage: PrepStage,
    pub started_at: std::time::Instant,
}

impl PrepProgress {
    pub fn new(stage: PrepStage) -> Self {
        Self {
            stage,
            started_at: std::time::Instant::now(),
        }
    }

    pub fn percent(&self) -> u16 {
        match self.stage {
            PrepStage::CheckingDeps => 5,
            PrepStage::DiscoveringRepo => 25,
            PrepStage::LoadingState => 45,
            PrepStage::RecoveringWorktrees { done, total } => {
                if total == 0 {
                    70
                } else {
                    let frac = done.min(total) as f64 / total as f64;
                    (50.0 + 20.0 * frac) as u16
                }
            }
            PrepStage::Authenticating => 80,
            PrepStage::Ready => 100,
        }
    }

    pub fn label(&self) -> String {
        match self.stage {
            PrepStage::CheckingDeps => "Checking dependencies (git / gh / worker CLI)…".to_string(),
            PrepStage::DiscoveringRepo => "Discovering current Git repository…".to_string(),
            PrepStage::LoadingState => "Restoring previous state…".to_string(),
            PrepStage::RecoveringWorktrees { done, total } => {
                format!(
                    "Restoring previous state (unregistering orphan worktrees {done}/{total}, directory deletion runs in background)…"
                )
            }
            PrepStage::Authenticating => "Authenticating with gh…".to_string(),
            PrepStage::Ready => "Preparing first fetch…".to_string(),
        }
    }

    pub fn elapsed_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
}

/// Outcome of a preparation run, produced by the scratch `App` the
/// spawned task runs `init()` on and applied to the live `App` when
/// it arrives. Carrying the fields explicitly (instead of moving the
/// scratch App) keeps the draw loop free to render `ui::draw(self)`
/// while preparation is in flight.
struct PrepOutcome {
    deps: DepsStatus,
    repo: Option<RepoDiscovery>,
    storage: Storage,
    settings: Settings,
    trackers: HashMap<u64, TrackerState>,
    client: Option<Arc<GithubClient>>,
    me: Option<String>,
    fatal_error: Option<String>,
    status: Option<(String, StatusKind)>,
    logs: Vec<LogEntry>,
}

enum PrepMsg {
    Done(Box<PrepOutcome>),
}

/// How long graceful shutdown waits for cancelled workers to report
/// `Finished` before force-killing remaining process trees.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

/// How long an info status-bar message stays before it expires.
/// Warning messages never expire; they stick until replaced.
pub const STATUS_INFO_TTL: Duration = Duration::from_secs(10);

/// Classification of the status-bar message, set explicitly at the
/// `set_status` call sites. It alone decides persistence
/// (`expire_status_at`: warnings stick, everything else expires
/// after `STATUS_INFO_TTL`) and colour (`draw_status_bar`) — the
/// message text is never sniffed for prefixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusKind {
    /// Plain confirmation/progress: cyan, expires after the TTL.
    #[default]
    Info,
    /// ⚠-prefixed problem: yellow-bold, persists until replaced.
    Warning,
    /// AUTO flipped ON: green-bold, expires after the TTL.
    AutoOn,
    /// AUTO flipped OFF: yellow-bold, expires after the TTL.
    AutoOff,
}

/// Rows jumped by PgUp/PgDn in every list-like pane. A constant (not
/// the viewport height) keeps key handling free of draw-loop state.
pub const PAGE_STEP: usize = 10;

/// Keys that trigger an action (resolve/auto/refresh/open) and therefore
/// deserve feedback even in states where they cannot run.
fn is_action_key(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Char('r')
            | KeyCode::Char('R')
            | KeyCode::Char('A')
            | KeyCode::Char('a')
            | KeyCode::Char('f')
            | KeyCode::Char('o')
            | KeyCode::Char('u')
            | KeyCode::Char('x')
            | KeyCode::F(5)
    )
}

type BrowserOpener = Arc<dyn Fn(&str) -> std::io::Result<()> + Send + Sync>;

/// Spawn the platform browser opener for `url` (the documented
/// exception to spawning via `command.rs`; kept here so short-lived
/// command routing stays untouched). Returns the spawn result instead
/// of discarding it so callers can surface failures. Dropping the
/// returned `Child` is fine: the opener process continues on its own.
fn spawn_platform_opener(url: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).spawn()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(url).spawn()?;
    }
    #[cfg(not(any(windows, target_os = "macos", unix)))]
    {
        let _ = url;
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no browser opener for this platform",
        ));
    }
    Ok(())
}

struct WorktreeScanOutcome {
    /// Top-level directories currently under the scanned worktrees roots.
    disk: Vec<PathBuf>,
    /// Git registrations under a scanned root whose directory is gone.
    registered_missing: Vec<PathBuf>,
    registered_error: Option<String>,
    /// First read error from a non-primary (legacy) root, if any.
    /// Legacy roots are best-effort: their errors skip that root and
    /// surface here as a warning instead of failing the whole scan.
    legacy_scan_error: Option<String>,
    /// True when this scan was triggered by `C` to build the cleanup
    /// confirmation modal (rather than a periodic pane refresh).
    for_cleanup: bool,
}

enum WorktreeScanMsg {
    Done(Box<WorktreeScanOutcome>),
    Failed(String),
}

struct CleanupOutcome {
    deleted: usize,
    pruned: usize,
    failed: usize,
}

enum CleanupMsg {
    Done(CleanupOutcome),
}

/// Classification of one Prloom-managed worktree row in the
/// In Progress pane. `Running` always wins (live workers are
/// authoritative); the rest come from the cached disk/registration
/// snapshot plus in-flight background deletions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeKind {
    Running { pr_number: u64, worker_id: String },
    Deleting,
    Orphan,
    RegisteredMissing,
}

impl WorktreeKind {
    fn rank(&self) -> u8 {
        match self {
            WorktreeKind::Running { .. } => 0,
            WorktreeKind::Deleting => 1,
            WorktreeKind::Orphan => 2,
            WorktreeKind::RegisteredMissing => 3,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WorktreeRow {
    pub path: PathBuf,
    pub kind: WorktreeKind,
}

/// Append one line to `cleanup.log`, creating its directory if
/// needed. Best-effort: logging must never fail the operation it
/// describes.
fn append_cleanup_log(cleanup_log: &Path, line: &str) {
    use std::io::Write as _;
    let _ = std::fs::create_dir_all(cleanup_log.parent().unwrap_or(cleanup_log));
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(cleanup_log)
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Delete a worktree directory tree (long-path aware, via the git
/// helper) and append the result to `cleanup.log`. Shared by startup
/// recovery and the interactive cleanup task; never call inline on
/// the draw loop — use `spawn_blocking` or a spawned task.
async fn delete_worktree_dir_logged(dest: PathBuf, cleanup_log: PathBuf) -> std::io::Result<()> {
    let display = dest.display().to_string();
    let res =
        tokio::task::spawn_blocking(move || crate::git::worktree::delete_worktree_dir(&dest)).await;
    let (line, out) = match res {
        Ok(Ok(())) => (format!("deleted orphan {display}"), Ok(())),
        Ok(Err(e)) => (format!("FAILED deleting orphan {display}: {e}"), Err(e)),
        Err(e) => (
            format!("cleanup task for {display} failed: {e}"),
            Err(std::io::Error::other(e.to_string())),
        ),
    };
    append_cleanup_log(&cleanup_log, &line);
    out
}

pub struct App {
    runner: Arc<dyn CommandRunner>,
    /// Browser opener for the `o` action (injectable so tests never
    /// launch a real browser); defaults to `spawn_platform_opener`.
    browser_opener: BrowserOpener,
    cwd: PathBuf,
    pub tab: Tab,
    pub fatal_error: Option<String>,
    pub repo: Option<RepoDiscovery>,
    pub me: Option<String>,
    pub deps: DepsStatus,
    pub client: Option<Arc<GithubClient>>,
    pub storage: Storage,
    pub settings: Settings,
    pub prs: Vec<PullRequestSnapshot>,
    pub evaluations: HashMap<u64, Evaluation>,
    pub trackers: HashMap<u64, TrackerState>,
    pub workers: Vec<WorkerInfo>,
    pub queue: Vec<QueuedDispatch>,
    pub logs: VecDeque<LogEntry>,
    pub last_refresh: Option<DateTime<Utc>>,
    pub stale: bool,
    pub refresh_error: Option<String>,
    pub status_message: Option<String>,
    /// Typed classification of `status_message` (see `StatusKind`):
    /// decides expiry and colour. Meaningful only while
    /// `status_message` is `Some`; reset to `Info` when cleared.
    pub status_kind: StatusKind,
    /// When `status_message` was set (for info expiry; see
    /// `set_status`/`expire_status_at`).
    status_set_at: Option<std::time::Instant>,
    pub selected: usize,
    /// First visible Dashboard list row, persisted across frames so
    /// Ratatui keeps the viewport stable while the cursor moves
    /// inside it (#36). `Cell` because `draw` takes `&App`.
    pub pr_list_offset: Cell<usize>,
    pub active_filter: Filter,
    pub search: String,
    pub search_active: bool,
    pub detail_expanded: bool,
    /// Scroll offset (lines) into the expanded Details pane.
    pub detail_scroll: usize,
    /// Unified In Progress selection index: running workers first,
    /// then queued entries (see `selection_index`).
    pub worker_selected: usize,
    /// First visible rows of the running/queued In Progress panes,
    /// persisted across frames like `pr_list_offset` (#36). Separate
    /// cells: only one pane holds the selection at a time, and the
    /// other must keep its viewport when selection returns.
    pub running_list_offset: Cell<usize>,
    pub queued_list_offset: Cell<usize>,
    pub show_full_log: bool,
    pub log_filter_pr: Option<u64>,
    /// Scroll offset (lines from the top, oldest first) into the
    /// Logs pane. Meaningful when `log_follow` is false; while
    /// following, draw/clamp pin it to the last page.
    pub log_scroll: usize,
    /// Logs follow mode (#38): view pinned to the bottom, new
    /// entries auto-scroll it. Cleared by scrolling up away from
    /// the bottom; restored by `End`, `p`/`a`, or re-entering Logs.
    pub log_follow: bool,
    /// Logs inner height last drawn (draw is the only place that
    /// knows it); lets keys/clamp compute the last-page offset.
    /// `Cell` because `draw` takes `&App`.
    pub log_viewport: Cell<usize>,
    pub settings_selected: usize,
    /// First visible Settings row, persisted like `pr_list_offset`
    /// (#36; latent today — all 6 rows fit the pane).
    pub settings_list_offset: Cell<usize>,
    pub help: bool,
    /// Scroll offset (lines) into the help modal text.
    pub help_scroll: usize,
    /// Last terminal width seen by the run loop; lets the tick
    /// clamp scroll offsets against width-dependent line counts.
    pub viewport_width: u16,
    pub should_quit: bool,
    pub refresh_in_flight: bool,
    /// PR number whose server-side "update branch" request (#17) is
    /// in flight, if any. Singleton like `refresh_in_flight`: a
    /// second `u` press is answered, not re-sent.
    branch_update_in_flight: Option<u64>,
    /// Preparation progress, shared with the spawned prep task (Arc so
    /// the task can update it without borrowing App) and snapshotted
    /// by the banner renderer on each draw.
    pub prep_progress: Arc<std::sync::Mutex<PrepProgress>>,
    /// True while a preparation task is running (startup or a
    /// fatal-error retry). Only `q` is honored in this state.
    pub init_in_flight: bool,
    /// In-flight bulk fetch progress (all refreshes), snapshotted by
    /// the banner; `None` when no refresh is running.
    pub fetch_progress: Option<Arc<std::sync::Mutex<FetchProgress>>>,
    /// 200ms tick counter driving banner/list spinners.
    pub tick: u32,
    revalidating: usize,
    next_poll: tokio::time::Instant,
    worker_seq: u64,
    settling_warned: HashSet<u64>,
    /// Raw unrecognised CI check-state strings already logged this
    /// run (in-memory only, like `settling_warned`): refreshes are
    /// frequent, so each distinct future/unknown value is logged to
    /// the in-app Logs exactly once instead of once per poll.
    seen_unknown_check_states: HashSet<String>,
    /// Graceful shutdown in progress: all workers cancelled, queue
    /// dropped, loop stays alive until `Finished` events arrive (or
    /// the grace deadline / a second quit forces tree-kills).
    pub shutting_down: bool,
    /// Second quit request while shutting down: kill trees now.
    pub force_quit: bool,
    pub shutdown_started_at: Option<tokio::time::Instant>,
    /// Cleanup confirmation modal open (candidates computed).
    pub show_cleanup_confirm: bool,
    /// Candidates staged by the `C` scan, shown in the confirm modal.
    /// (Distinct from the `cleanup_candidates()` computed method.)
    pub pending_cleanup: Vec<PathBuf>,
    pub cleanup_in_flight: bool,
    pub worktree_scan_in_flight: bool,
    /// True once at least one worktree scan has completed.
    pub worktrees_scanned: bool,
    /// Cached snapshot from the last worktree scan: directories
    /// present under the storage worktrees root.
    disk_worktrees: Vec<PathBuf>,
    /// Cached registrations under the storage root with no directory.
    registered_missing: Vec<PathBuf>,
    /// Worktrees whose background deletion is in flight (inserted on
    /// worker `Finished`, removed on `WorktreeDeleted`).
    pending_deletes: HashSet<PathBuf>,
}

impl App {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            runner: Arc::new(TokioCommandRunner),
            browser_opener: Arc::new(spawn_platform_opener),
            cwd,
            tab: Tab::Dashboard,
            fatal_error: None,
            repo: None,
            me: None,
            deps: DepsStatus::default(),
            client: None,
            storage: Storage::global(),
            settings: Settings::default(),
            prs: vec![],
            evaluations: HashMap::new(),
            trackers: HashMap::new(),
            workers: vec![],
            queue: vec![],
            logs: VecDeque::new(),
            last_refresh: None,
            stale: false,
            refresh_error: None,
            status_message: None,
            status_kind: StatusKind::Info,
            status_set_at: None,
            selected: 0,
            pr_list_offset: Cell::new(0),
            active_filter: Filter::AllPRs,
            search: String::new(),
            search_active: false,
            detail_expanded: false,
            detail_scroll: 0,
            worker_selected: 0,
            running_list_offset: Cell::new(0),
            queued_list_offset: Cell::new(0),
            show_full_log: false,
            log_filter_pr: None,
            log_scroll: 0,
            log_follow: true,
            log_viewport: Cell::new(0),
            settings_selected: 0,
            settings_list_offset: Cell::new(0),
            help: false,
            help_scroll: 0,
            viewport_width: 80,
            should_quit: false,
            refresh_in_flight: false,
            branch_update_in_flight: None,
            prep_progress: Arc::new(std::sync::Mutex::new(PrepProgress::new(
                PrepStage::CheckingDeps,
            ))),
            init_in_flight: false,
            fetch_progress: None,
            tick: 0,
            revalidating: 0,
            next_poll: tokio::time::Instant::now(),
            worker_seq: 0,
            settling_warned: HashSet::new(),
            seen_unknown_check_states: HashSet::new(),
            shutting_down: false,
            force_quit: false,
            shutdown_started_at: None,
            show_cleanup_confirm: false,
            pending_cleanup: vec![],
            cleanup_in_flight: false,
            worktree_scan_in_flight: false,
            worktrees_scanned: false,
            disk_worktrees: vec![],
            registered_missing: vec![],
            pending_deletes: HashSet::new(),
        }
    }

    pub fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn set_prep_stage(&self, stage: PrepStage) {
        if let Ok(mut p) = self.prep_progress.lock() {
            p.stage = stage;
        }
    }

    pub fn prep_snapshot(&self) -> PrepProgress {
        self.prep_progress
            .lock()
            .map(|p| p.clone())
            .unwrap_or_else(|_| PrepProgress::new(PrepStage::Ready))
    }

    pub fn fetch_snapshot(&self) -> Option<FetchProgress> {
        self.fetch_progress
            .as_ref()
            .and_then(|p| p.lock().ok().map(|g| (*g).clone()))
    }

    /// Banner shows while preparation, any PR fetch, or graceful
    /// shutdown is in flight.
    pub fn banner_visible(&self) -> bool {
        self.init_in_flight || self.refresh_in_flight || self.shutting_down
    }

    fn push_log(&mut self, level: LogLevel, pr: Option<u64>, message: impl Into<String>) {
        self.logs.push_back(LogEntry::new(level, pr, message));
        if self.logs.len() > 2000
            && let Some(evicted) = self.logs.pop_front()
        {
            // Keep a frozen Logs window on the same entries when
            // the cap evicts one that passes the filter (#38):
            // every filtered index shifts down by one. While
            // following, draw/clamp re-pin the offset anyway.
            let matches = self
                .log_filter_pr
                .map(|n| evicted.pr == Some(n))
                .unwrap_or(true);
            if matches && !self.log_follow {
                self.log_scroll = self.log_scroll.saturating_sub(1);
            }
        }
    }
    fn log_info(&mut self, pr: Option<u64>, msg: impl Into<String>) {
        self.push_log(LogLevel::Info, pr, msg);
    }
    fn log_warn(&mut self, pr: Option<u64>, msg: impl Into<String>) {
        self.push_log(LogLevel::Warn, pr, msg);
    }
    fn log_error(&mut self, pr: Option<u64>, msg: impl Into<String>) {
        self.push_log(LogLevel::Error, pr, msg);
    }

    /// Log each distinct unrecognised raw CI check-state string on
    /// this snapshot exactly once per run (see
    /// `seen_unknown_check_states`). Called wherever a fresh snapshot
    /// is applied (bulk refresh and queue revalidation); the raw
    /// value is preserved on the check itself for Details display.
    fn note_unknown_check_states(&mut self, pr: &PullRequestSnapshot) {
        for c in pr.current_checks() {
            let Some(raw) = c.raw_state.as_deref() else {
                continue;
            };
            if self.seen_unknown_check_states.insert(raw.to_string()) {
                let shown = if raw.is_empty() { "(missing)" } else { raw };
                self.log_warn(
                    Some(pr.number),
                    format!(
                        "unrecognised CI check state {shown:?} on PR #{} check {:?} — \
                         classified unusual-terminal (not passing, never dispatched)",
                        pr.number, c.name
                    ),
                );
            }
        }
    }

    /// Set the status-bar message with its typed kind and stamp it
    /// for expiry. This is the only way production code sets the
    /// status (grep-verifiable: no direct `status_message = …`
    /// assignments remain); kind and text always change together.
    pub(crate) fn set_status(&mut self, kind: StatusKind, msg: impl Into<String>) {
        self.status_kind = kind;
        self.status_set_at = Some(std::time::Instant::now());
        self.status_message = Some(msg.into());
    }

    fn expire_status(&mut self) {
        self.expire_status_at(std::time::Instant::now());
    }

    /// Clear non-warning statuses older than `STATUS_INFO_TTL`.
    /// Warnings persist until replaced; AUTO transitions expire like
    /// info.
    fn expire_status_at(&mut self, now: std::time::Instant) {
        if self.status_message.is_none() {
            self.status_set_at = None;
            self.status_kind = StatusKind::Info;
            return;
        }
        if self.status_kind == StatusKind::Warning {
            return;
        }
        if let Some(at) = self.status_set_at
            && now.checked_duration_since(at).unwrap_or_default() >= STATUS_INFO_TTL
        {
            self.status_message = None;
            self.status_set_at = None;
            self.status_kind = StatusKind::Info;
        }
    }

    pub fn evaluation_of(&self, n: u64) -> Option<Evaluation> {
        self.evaluations.get(&n).cloned()
    }

    /// Actionable count over the listed PRs — the single source the
    /// header count and the Dashboard tab badge both use, so an
    /// evaluation with no matching PR can never diverge them (#20).
    pub fn needs_attention_count(&self) -> usize {
        self.prs
            .iter()
            .filter(|p| {
                self.evaluation_of(p.number)
                    .map(|e| e.is_actionable())
                    .unwrap_or(false)
            })
            .count()
    }

    fn has_active_worker(&self, n: u64) -> bool {
        self.workers
            .iter()
            .any(|w| w.pr_number == n && w.status.is_running())
            || self.queue.iter().any(|q| q.pr_number == n)
    }
    fn running_count(&self) -> usize {
        self.workers
            .iter()
            .filter(|w| w.status.is_running())
            .count()
    }

    pub fn filter_matches(&self, f: Filter, pr: &PullRequestSnapshot) -> bool {
        let ev = self.evaluation_of(pr.number);
        let tracker = self.trackers.get(&pr.number);
        let actionable = ev.as_ref().map(|e| e.is_actionable()).unwrap_or(false);
        match f {
            Filter::AllPRs => true,
            Filter::NeedsAttention => actionable,
            Filter::ChangesRequested => pr.has_current_request_changes(),
            Filter::CiFailed => ev
                .map(|e| {
                    e.reasons
                        .iter()
                        .any(|r| matches!(r, ActionableReason::CiFailure { .. }))
                })
                .unwrap_or(false),
            // Any current-head UnusualTerminal check (#35), via the
            // domain helper — never re-derived from raw pairs. Drafts
            // and `details_ok == false` rows are not excluded (matching
            // CI Failed/Conflicted/Waiting).
            Filter::UnusualCi => pr.has_unusual_current_checks(),
            Filter::Conflicted => ev
                .map(|e| {
                    e.reasons
                        .iter()
                        .any(|r| matches!(r, ActionableReason::Conflict))
                })
                .unwrap_or(false),
            Filter::Waiting => {
                pr.has_pending_current_checks()
                    || pr.has_unusual_current_checks()
                    || pr.mergeable == Mergeable::Unknown
                    || tracker.map(|t| t.is_settling()).unwrap_or(false)
                    || tracker
                        .map(|t| matches!(t.phase, Phase::WaitingMerge | Phase::WaitingReReview))
                        .unwrap_or(false)
            }
            Filter::ReadyForReview => {
                !pr.is_draft
                    && !actionable
                    && (pr.review_decision == ReviewDecision::ReviewRequired
                        || ev.as_ref().map(|e| e.carry_over).unwrap_or(false)
                        || tracker
                            .map(|t| t.phase == Phase::WaitingReReview)
                            .unwrap_or(false))
            }
            // Prloom-visible merge readiness from typed snapshot fields
            // only: no branch-protection data is fetched, so this is
            // an approximation (Approved or no decision counts;
            // ReviewRequired is excluded to stay disjoint from
            // Ready for Review). `WaitingMerge` phase is allowed.
            Filter::ReadyToMerge => {
                !pr.is_draft
                    && pr.details_ok
                    && pr.mergeable == Mergeable::Mergeable
                    && pr.all_current_checks_passing()
                    && !actionable
                    && pr.review_decision != ReviewDecision::ReviewRequired
                    && pr.review_decision != ReviewDecision::ChangesRequested
                    && !ev.as_ref().map(|e| e.carry_over).unwrap_or(false)
                    && !tracker.map(|t| t.is_settling()).unwrap_or(false)
            }
            // Prloom's own round budget (#46): the canonical phase
            // `decide()` sets when the auto budget runs out (and
            // `reset_rounds()` clears back to `Active`). Phase-only —
            // no actionable/`details_ok`/draft gating, mirroring the
            // `budget exhausted` row-label predicate; never derived
            // from counters or the stop-reason string.
            Filter::Exhausted => tracker
                .map(|t| t.phase == Phase::Exhausted)
                .unwrap_or(false),
        }
    }

    /// Whether `pr` is inside the persisted auto-resolve scope
    /// (#43): any-match over the enabled kinds, reusing the exact
    /// `filter_matches` predicates so eligibility can never diverge
    /// from the Dashboard triage views. Deliberately independent of
    /// `active_filter` and the search text — those stay display-only
    /// and never narrow or widen dispatch. Callers must have the
    /// PR's evaluation inserted first (`filter_matches` reads it).
    pub fn auto_resolve_eligible(&self, pr: &PullRequestSnapshot) -> bool {
        self.settings
            .auto_resolve_categories
            .iter()
            .filter(|k| **k != AutoResolveKind::Unknown)
            .any(|k| self.filter_matches(kind_filter(*k), pr))
    }

    pub fn filtered_prs(&self) -> Vec<&PullRequestSnapshot> {
        let q = self.search.to_lowercase();
        let mut out: Vec<&PullRequestSnapshot> = self
            .prs
            .iter()
            .filter(|pr| {
                if !self.filter_matches(self.active_filter, pr) {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                pr.number.to_string().contains(&q)
                    || pr.title.to_lowercase().contains(&q)
                    || pr.head_ref.to_lowercase().contains(&q)
                    || pr.base_ref.to_lowercase().contains(&q)
            })
            .collect();
        out.sort_by(|a, b| {
            let aa = self
                .evaluation_of(a.number)
                .map(|e| e.is_actionable())
                .unwrap_or(false);
            let bb = self
                .evaluation_of(b.number)
                .map(|e| e.is_actionable())
                .unwrap_or(false);
            bb.cmp(&aa)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.number.cmp(&b.number))
        });
        out
    }

    pub fn selected_pr(&self) -> Option<&PullRequestSnapshot> {
        let f = self.filtered_prs();
        f.get(self.selected.min(f.len().saturating_sub(1))).copied()
    }

    /// Number of log entries visible under the current filter (the
    /// Logs pane pages over these oldest-first; #38).
    pub fn log_view_len(&self) -> usize {
        self.logs
            .iter()
            .filter(|e| self.log_filter_pr.map(|n| e.pr == Some(n)).unwrap_or(true))
            .count()
    }

    /// Last-page Logs offset: lines-from-top of the final full page
    /// (0 when everything fits). Uses the viewport height draw last
    /// recorded; before the first draw it is 0, which is harmless
    /// because the run loop draws before handling any key.
    pub fn log_max_offset(&self) -> usize {
        self.log_view_len()
            .saturating_sub(self.log_viewport.get().max(1))
    }

    /// Set the Logs offset, clamped to the last page; landing on
    /// the last page (re-)engages follow, anything above it freezes
    /// the window. When everything fits (max = 0) every target is
    /// the last page, so follow is preserved instead of being lost
    /// to a scroll key that could not move the view.
    fn set_log_offset(&mut self, target: usize) {
        let max = self.log_max_offset();
        self.log_scroll = target.min(max);
        self.log_follow = target >= max;
    }

    /// Scroll the Logs pane by `delta` lines (negative toward older
    /// entries, positive toward newer), starting from the effective
    /// offset: the last page while following, else the stored
    /// offset clamped to the last page (a stale overshoot after a
    /// resize therefore still scrolls from the visible bottom page).
    fn scroll_logs_by(&mut self, delta: i32) {
        let max = self.log_max_offset();
        let effective = if self.log_follow {
            max
        } else {
            self.log_scroll.min(max)
        };
        let step = delta.unsigned_abs() as usize;
        let target = if delta < 0 {
            effective.saturating_sub(step)
        } else {
            effective.saturating_add(step)
        };
        self.set_log_offset(target);
    }

    /// Normalize scroll offsets against current content sizes.
    /// Called from the 200ms tick so End/key-spam sentinels are
    /// clamped to the true last page within one tick, and PgUp
    /// from the bottom responds immediately.
    fn clamp_scrolls(&mut self) {
        let help_total = ui::help_total_lines(self.viewport_width);
        self.help_scroll = self.help_scroll.min(help_total);
        let detail_total = ui::detail_line_count(self);
        self.detail_scroll = self.detail_scroll.min(detail_total);
        let log_max = self.log_max_offset();
        if self.log_follow {
            self.log_scroll = log_max;
        } else {
            self.log_scroll = self.log_scroll.min(log_max);
        }
    }

    /// Clamped index into the unified In Progress selection:
    /// running workers first (in `workers` order), then queued
    /// entries (in queue order). `None` when nothing is selectable.
    /// `worker_selected == usize::MAX` (the `End` sentinel) clamps
    /// to the last entry, as do overshooting page keys.
    pub fn selection_index(&self) -> Option<usize> {
        let total = self.running_count() + self.queue.len();
        if total == 0 {
            None
        } else {
            Some(self.worker_selected.min(total - 1))
        }
    }

    /// The selected running worker, or `None` when the selection is
    /// on a queued entry (or nothing is selectable).
    pub fn selected_worker(&self) -> Option<&WorkerInfo> {
        let sel = self.selection_index()?;
        if sel >= self.running_count() {
            return None;
        }
        let running: Vec<&WorkerInfo> = self
            .workers
            .iter()
            .filter(|w| w.status.is_running())
            .collect();
        running.get(sel).copied()
    }

    /// The selected queued entry as `(queue_index, entry)`, or
    /// `None` when the selection is on a running worker.
    pub fn selected_queued(&self) -> Option<(usize, &QueuedDispatch)> {
        let sel = self.selection_index()?;
        let idx = sel.checked_sub(self.running_count())?;
        self.queue.get(idx).map(|q| (idx, q))
    }

    /// All Prloom-managed worktrees for the In Progress pane, merged
    /// from live workers (authoritative), in-flight deletions, and
    /// the last disk/registration scan snapshot. Pure computation
    /// over cached state — safe to call from draw.
    pub fn worktree_rows(&self) -> Vec<WorktreeRow> {
        if self.repo.is_none() {
            return vec![];
        }
        let mut by_path: HashMap<PathBuf, WorktreeKind> = HashMap::new();
        for p in &self.registered_missing {
            by_path.insert(p.clone(), WorktreeKind::RegisteredMissing);
        }
        for p in &self.disk_worktrees {
            let kind = if self.pending_deletes.contains(p) {
                WorktreeKind::Deleting
            } else {
                WorktreeKind::Orphan
            };
            by_path.insert(p.clone(), kind);
        }
        for w in &self.workers {
            if w.status.is_running() {
                by_path.insert(
                    w.worktree_path.clone(),
                    WorktreeKind::Running {
                        pr_number: w.pr_number,
                        worker_id: w.id.clone(),
                    },
                );
            }
        }
        let mut rows: Vec<WorktreeRow> = by_path
            .into_iter()
            .map(|(path, kind)| WorktreeRow { path, kind })
            .collect();
        rows.sort_by(|a, b| {
            a.kind
                .rank()
                .cmp(&b.kind.rank())
                .then_with(|| a.path.cmp(&b.path))
        });
        rows
    }

    /// Worktrees the cleanup action may remove: orphans and
    /// registered-but-missing entries under the storage root.
    /// Running workers and in-flight deletions are always excluded.
    pub fn cleanup_candidates(&self) -> Vec<PathBuf> {
        self.worktree_rows()
            .into_iter()
            .filter(|r| {
                matches!(
                    r.kind,
                    WorktreeKind::Orphan | WorktreeKind::RegisteredMissing
                )
            })
            .map(|r| r.path)
            .collect()
    }

    fn save_state(&self) {
        let state = PersistedState {
            schema_version: crate::persistence::storage::SCHEMA_VERSION,
            settings: self.settings.clone(),
            trackers: self.trackers.values().cloned().collect(),
            worker_registry: self
                .workers
                .iter()
                .filter(|w| w.status.is_running())
                .map(|w| WorkerRecord {
                    worker_id: w.id.clone(),
                    pr_number: w.pr_number,
                    worktree_path: w.worktree_path.to_string_lossy().into_owned(),
                    log_path: w.log_path.to_string_lossy().into_owned(),
                    status: format!("{:?}", w.status),
                    dispatch_source: w.source.label().to_string(),
                    started_at: Some(w.started_at),
                    backend: w.backend,
                })
                .collect(),
            last_successful_refresh: self.last_refresh,
        };
        if let Err(e) = self.storage.save(&state) {
            // Logging here would need &mut; surface via status on next log push is
            // overkill — persistence errors are also written to tracing.
            tracing::error!("save state failed: {e}");
        }
    }

    /// Spawn preparation as a background task so the main loop can
    /// render the real TUI (and honor `q`) from the first frame. The
    /// task runs the existing `init()`/`try_discover()` verbatim on a
    /// scratch `App` — preserving every log/status side effect and
    /// the fast-unregister/background-delete recovery split — and
    /// sends back a `PrepOutcome` snapshot for `apply_prep_outcome`.
    /// The scratch App shares this App's `prep_progress` Arc, so
    /// banner stages update live. Used at startup and for the
    /// fatal-error `r` retry; never blocks the draw loop.
    fn spawn_prep(&mut self, tx: &mpsc::UnboundedSender<PrepMsg>) {
        if self.init_in_flight {
            return;
        }
        self.init_in_flight = true;
        self.fatal_error = None;
        if let Ok(mut p) = self.prep_progress.lock() {
            *p = PrepProgress::new(PrepStage::CheckingDeps);
        }
        let mut scratch = App::new(self.cwd.clone());
        scratch.runner = self.runner.clone();
        scratch.prep_progress = self.prep_progress.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            scratch.init().await;
            let outcome = PrepOutcome {
                deps: scratch.deps.clone(),
                repo: scratch.repo.clone(),
                storage: Storage {
                    root: scratch.storage.root.clone(),
                },
                settings: scratch.settings.clone(),
                trackers: scratch.trackers.clone(),
                client: scratch.client.clone(),
                me: scratch.me.clone(),
                fatal_error: scratch.fatal_error.clone(),
                status: scratch
                    .status_message
                    .clone()
                    .map(|m| (m, scratch.status_kind)),
                logs: scratch.logs.iter().cloned().collect(),
            };
            let _ = tx.send(PrepMsg::Done(Box::new(outcome)));
        });
    }

    fn apply_prep_outcome(&mut self, out: PrepOutcome) {
        self.init_in_flight = false;
        self.deps = out.deps;
        self.repo = out.repo;
        // A retry that discovers a different repo changes the storage
        // root: drop the previous repo's worktree snapshot so its rows
        // can't flash (or be staged for cleanup) under the new repo.
        // The scan spawned right after applying this outcome rebuilds it.
        if self.storage.root != out.storage.root {
            self.disk_worktrees.clear();
            self.registered_missing.clear();
            self.pending_deletes.clear();
            self.pending_cleanup.clear();
            self.show_cleanup_confirm = false;
            self.worktrees_scanned = false;
        }
        self.storage = out.storage;
        self.settings = out.settings;
        for (n, t) in out.trackers {
            self.trackers.insert(n, t);
        }
        self.client = out.client;
        self.me = out.me;
        self.fatal_error = out.fatal_error;
        if let Some((msg, kind)) = out.status {
            self.set_status(kind, msg);
        }
        for entry in out.logs {
            self.push_log(entry.level, entry.pr, entry.message);
        }
        self.set_prep_stage(PrepStage::Ready);
    }

    /// Startup sequence run by the spawned prep task (see
    /// `spawn_prep`): each step updates `prep_progress` so the banner
    /// in the normal TUI shows live progress (dependency probes,
    /// discovery, recovery, auth) while the dashboard renders. The
    /// main loop starts the first PR pull when the outcome arrives.
    async fn init(&mut self) {
        self.set_prep_stage(PrepStage::CheckingDeps);
        self.deps = check_dependencies(self.runner.as_ref()).await;
        self.set_prep_stage(PrepStage::DiscoveringRepo);
        self.try_discover().await;
        // The verdict needs the *selected* backend, which is only
        // known once persisted settings have loaded (globally, or
        // per-repo in `try_discover`); probing above already ran
        // unconditionally for every backend. Missing unselected
        // backends never warn.
        let backend = self.settings.worker_backend;
        if self.deps.required_present(backend) {
            self.log_info(
                None,
                format!("dependencies ok: {}", self.deps.summary(backend)),
            );
        } else {
            self.log_error(
                None,
                format!(
                    "missing dependencies: {} (install git/gh/{} and authenticate gh)",
                    self.deps.summary(backend),
                    backend.label()
                ),
            );
            // Discovery may already have set a more specific status
            // (state-file error, gh auth failure); don't overwrite it.
            if self.status_message.is_none() {
                self.set_status(StatusKind::Warning, "⚠ dependency missing — see Logs");
            }
        }
        self.set_prep_stage(PrepStage::Ready);
    }

    async fn try_discover(&mut self) {
        // Load global settings first so defaults survive repo failures.
        if self.repo.is_none()
            && let Ok(s) = Storage::global().load()
        {
            self.settings = s.settings;
        }
        match discover(self.runner.as_ref(), &self.cwd).await {
            Ok(disc) => {
                let repo_id = disc.repo.clone();
                self.repo = Some(disc);
                self.storage = Storage::for_repo(&repo_id);
                // #19: one-time migration of the legacy (<host>/...)
                // state.json into the new root before loading. Only
                // state.json moves; legacy worktrees/logs stay put
                // (scan + recovery still use their absolute paths).
                let legacy_storage = Storage::legacy_for_repo(&repo_id);
                let mut load_from_legacy = false;
                if let Some(legacy) = &legacy_storage {
                    match self.storage.migrate_state_from(legacy) {
                        Ok(StateMigration::Migrated) => {
                            self.log_info(
                                None,
                                format!(
                                    "migrated state from legacy {} to {}",
                                    legacy.state_path().display(),
                                    self.storage.state_path().display()
                                ),
                            );
                        }
                        Ok(StateMigration::BothPresent) => {
                            self.log_warn(
                                None,
                                format!(
                                    "both new and legacy state files exist; using {} (legacy {} left in place)",
                                    self.storage.state_path().display(),
                                    legacy.state_path().display()
                                ),
                            );
                        }
                        Ok(StateMigration::NothingToMigrate) => {}
                        Err(e) => {
                            self.log_warn(
                                None,
                                format!(
                                    "legacy state migration failed ({e}); loading legacy state for this run, next save writes {}",
                                    self.storage.state_path().display()
                                ),
                            );
                            load_from_legacy = true;
                        }
                    }
                }
                // Recovery: load episode/dedup state; clean orphan worktrees;
                // never resume old dispatch intent.
                self.set_prep_stage(PrepStage::LoadingState);
                let load_result = if load_from_legacy {
                    legacy_storage
                        .as_ref()
                        .expect("load_from_legacy implies a legacy storage")
                        .load()
                } else {
                    self.storage.load()
                };
                match load_result {
                    Ok(state) => {
                        self.settings = state.settings;
                        for t in state.trackers {
                            self.trackers.insert(t.number, t);
                        }
                        if !state.worker_registry.is_empty() {
                            let total = state.worker_registry.len();
                            self.set_prep_stage(PrepStage::RecoveringWorktrees { done: 0, total });
                            self.log_warn(None, format!("recovered {} interrupted worker record(s); cleaning orphan worktrees, not resuming them", state.worker_registry.len()));
                            if let Some(repo_root) = self.repo.as_ref().map(|r| r.root.clone()) {
                                for (idx, rec) in state.worker_registry.iter().enumerate() {
                                    let p = PathBuf::from(&rec.worktree_path);
                                    if p.exists() {
                                        // Fast path only: unregister in git.
                                        // Deleting tens of thousands of files
                                        // (agent node_modules) happens in the
                                        // background and is recorded in
                                        // logs/cleanup.log — startup must
                                        // never block on filesystem deletion.
                                        match crate::git::worktree::unregister_worktree(
                                            self.runner.as_ref(),
                                            &repo_root,
                                            &p,
                                        )
                                        .await
                                        {
                                            Ok(()) => {
                                                self.log_info(
                                                    rec.pr_number.into(),
                                                    format!(
                                                        "unregistered orphan worktree {} (backend {}); directory deletion scheduled in background",
                                                        p.display(),
                                                        rec.backend.label()
                                                    ),
                                                );
                                            }
                                            Err(e) => {
                                                self.log_warn(
                                                    rec.pr_number.into(),
                                                    format!(
                                                        "failed to unregister orphan worktree {}: {e}; directory deletion scheduled in background",
                                                        p.display()
                                                    ),
                                                );
                                            }
                                        }
                                        let cleanup_log =
                                            self.storage.logs_dir().join("cleanup.log");
                                        let dest = p.clone();
                                        tokio::spawn(async move {
                                            let _ =
                                                delete_worktree_dir_logged(dest, cleanup_log).await;
                                        });
                                    }
                                    self.set_prep_stage(PrepStage::RecoveringWorktrees {
                                        done: idx + 1,
                                        total,
                                    });
                                }
                            }
                            // Interrupted workers count as crashed for
                            // dedup purposes (spec §9.5): suppress the
                            // same signature so a restart cannot tight-loop
                            // the identical dispatch. Manual triggers and
                            // genuinely new signatures remain possible.
                            for rec in &state.worker_registry {
                                if let Some(t) = self.trackers.get_mut(&rec.pr_number) {
                                    t.suppress_signature = true;
                                    t.last_stop_reason = Some(
                                        "recovered interrupted worker; same-signature auto redispatch suppressed"
                                            .into(),
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        self.log_error(
                            None,
                            format!("state load failed ({e}); starting with defaults"),
                        );
                        self.set_status(StatusKind::Warning, "⚠ state file error — see Logs");
                    }
                }
                self.client = Some(Arc::new(GithubClient::new(self.runner.clone(), repo_id)));
                self.fatal_error = None;
                if let Some(client) = &self.client {
                    self.set_prep_stage(PrepStage::Authenticating);
                    match client.me().await {
                        Ok(me) => {
                            self.log_info(None, format!("authenticated as {me}"));
                            self.me = Some(me);
                        }
                        Err(e) => {
                            self.log_error(
                                None,
                                format!("gh authentication problem: {e} (run `gh auth login`)"),
                            );
                            self.set_status(StatusKind::Warning, "⚠ gh auth failed — see Logs");
                        }
                    }
                }
            }
            Err(e) => {
                self.fatal_error = Some(format!(
                    "{e}\n\nRun Prloom inside a cloned GitHub repository (upstream/origin remote required)."
                ));
                self.log_error(None, format!("repository discovery failed: {e}"));
            }
        }
    }

    fn spawn_refresh(&mut self, tx: &mpsc::UnboundedSender<RefreshMsg>) {
        if self.refresh_in_flight || self.shutting_down {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.refresh_in_flight = true;
        let progress = Arc::new(std::sync::Mutex::new(FetchProgress::new()));
        self.fetch_progress = Some(progress.clone());
        let tx = tx.clone();
        tokio::spawn(async move {
            let res = client
                .fetch_open_prs(Some(progress))
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(RefreshMsg::Done(res));
        });
    }

    /// Worktree roots the scan covers: the current storage root
    /// plus, for default-host repos, the pre-#19 legacy root so old
    /// orphan trees and registrations stay visible (and
    /// `C`-cleanable) after the layout migration. The legacy root
    /// contributes nothing once its directory is gone (read_dir
    /// NotFound → empty), so dual scanning self-retires.
    fn worktree_scan_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.storage.worktrees_dir()];
        if let Some(repo) = self.repo.as_ref()
            && let Some(legacy) = Storage::legacy_for_repo(&repo.repo)
        {
            let legacy_dir = legacy.worktrees_dir();
            if !roots.contains(&legacy_dir) {
                roots.push(legacy_dir);
            }
        }
        roots
    }

    /// Read top-level dirs under each scanned root. The first root
    /// is the current storage root: a non-`NotFound` read error
    /// there fails the scan (pre-#19 behavior). Later roots are the
    /// transitional legacy root, which is best-effort: a read error
    /// skips that root and is returned as the warning string
    /// instead of failing the whole scan, so a broken legacy dir
    /// cannot block scanning/cleanup of the current root.
    /// `NotFound` (root gone — the normal post-migration state)
    /// contributes nothing on any root.
    fn scan_disk_roots(
        roots: &[PathBuf],
    ) -> std::result::Result<(Vec<PathBuf>, Option<String>), String> {
        let mut disk: Vec<PathBuf> = Vec::new();
        let mut legacy_error: Option<String> = None;
        for (idx, root) in roots.iter().enumerate() {
            match std::fs::read_dir(root) {
                Ok(entries) => {
                    disk.extend(
                        entries
                            .filter_map(|e| e.ok())
                            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                            .map(|e| e.path()),
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    let msg = format!("read {}: {e}", root.display());
                    if idx == 0 {
                        return Err(msg);
                    }
                    if legacy_error.is_none() {
                        legacy_error = Some(msg);
                    }
                }
            }
        }
        Ok((disk, legacy_error))
    }

    /// Spawn a background scan of Prloom worktrees: top-level dirs
    /// on disk plus git registrations under the storage root whose
    /// directory is gone. Never runs in the draw loop.
    fn spawn_worktree_scan(
        &mut self,
        tx: &mpsc::UnboundedSender<WorktreeScanMsg>,
        for_cleanup: bool,
    ) {
        if self.shutting_down || self.repo.is_none() {
            return;
        }
        if self.worktree_scan_in_flight {
            if for_cleanup {
                self.set_status(StatusKind::Info, "worktree scan already running…");
            }
            return;
        }
        let repo_root = self.repo.as_ref().map(|r| r.root.clone()).unwrap();
        let roots = self.worktree_scan_roots();
        let runner = self.runner.clone();
        let tx = tx.clone();
        self.worktree_scan_in_flight = true;
        tokio::spawn(async move {
            let (disk, legacy_scan_error) = match Self::scan_disk_roots(&roots) {
                Ok(v) => v,
                Err(e) => {
                    let _ = tx.send(WorktreeScanMsg::Failed(e));
                    return;
                }
            };
            let (registered_missing, registered_error) =
                match crate::git::worktree::list_worktrees(runner.as_ref(), &repo_root).await {
                    Ok(regs) => {
                        let missing = regs
                            .into_iter()
                            .map(|r| r.path)
                            .filter(|p| {
                                roots.iter().any(|root| p.starts_with(root)) && !disk.contains(p)
                            })
                            .collect();
                        (missing, None)
                    }
                    Err(e) => (vec![], Some(e.to_string())),
                };
            let _ = tx.send(WorktreeScanMsg::Done(Box::new(WorktreeScanOutcome {
                disk,
                registered_missing,
                registered_error,
                legacy_scan_error,
                for_cleanup,
            })));
        });
    }

    fn handle_worktree_scan(&mut self, msg: WorktreeScanMsg) {
        self.worktree_scan_in_flight = false;
        match msg {
            WorktreeScanMsg::Failed(e) => {
                self.log_error(None, format!("worktree scan failed: {e}"));
                self.set_status(StatusKind::Warning, "⚠ worktree scan failed — see Logs");
            }
            WorktreeScanMsg::Done(out) => {
                self.disk_worktrees = out.disk;
                self.registered_missing = out.registered_missing;
                self.worktrees_scanned = true;
                // Retire deletion markers whose directories are gone;
                // survivors stay until `WorktreeDeleted` or a later
                // scan finds them missing.
                self.pending_deletes
                    .retain(|p| self.disk_worktrees.contains(p));
                if let Some(e) = &out.registered_error {
                    self.log_warn(
                        None,
                        format!("git worktree list failed (registrations unavailable): {e}"),
                    );
                }
                if let Some(e) = &out.legacy_scan_error {
                    self.log_warn(
                        None,
                        format!("legacy worktree root unreadable, skipped: {e}"),
                    );
                }
                if out.for_cleanup && !self.shutting_down {
                    let cands = self.cleanup_candidates();
                    if cands.is_empty() {
                        self.set_status(StatusKind::Info, "no orphan worktrees to clean");
                        self.log_info(None, "cleanup: no orphan Prloom worktrees found");
                    } else {
                        self.log_info(
                            None,
                            format!(
                                "cleanup: {} orphan/stale worktree(s) pending confirmation",
                                cands.len()
                            ),
                        );
                        self.pending_cleanup = cands;
                        self.show_cleanup_confirm = true;
                    }
                }
            }
        }
    }

    /// Execute a confirmed cleanup: unregister + prune each candidate
    /// in git, then delete its directory (awaited in the task, logged
    /// to cleanup.log). Candidates are re-filtered against the live
    /// running set so a worker can never be swept up.
    fn spawn_cleanup(&mut self, tx: &mpsc::UnboundedSender<CleanupMsg>) {
        if self.cleanup_in_flight {
            self.set_status(StatusKind::Info, "cleanup already running…");
            return;
        }
        let Some(repo_root) = self.repo.as_ref().map(|r| r.root.clone()) else {
            return;
        };
        let running: HashSet<PathBuf> = self
            .workers
            .iter()
            .filter(|w| w.status.is_running())
            .map(|w| w.worktree_path.clone())
            .collect();
        let candidates: Vec<PathBuf> = std::mem::take(&mut self.pending_cleanup)
            .into_iter()
            .filter(|p| !running.contains(p) && !self.pending_deletes.contains(p))
            .collect();
        if candidates.is_empty() {
            self.set_status(
                StatusKind::Info,
                "nothing to clean (running/pending worktrees excluded)",
            );
            return;
        }
        let total = candidates.len();
        let cleanup_log = self.storage.logs_dir().join("cleanup.log");
        let runner = self.runner.clone();
        let tx = tx.clone();
        self.cleanup_in_flight = true;
        self.set_status(StatusKind::Info, format!("cleaning {total} worktree(s)…"));
        tokio::spawn(async move {
            let mut deleted = 0usize;
            let mut pruned = 0usize;
            let mut failed = 0usize;
            for p in candidates {
                let present = p.exists();
                let unregister_result =
                    crate::git::worktree::unregister_worktree(runner.as_ref(), &repo_root, &p)
                        .await;
                if !present {
                    // Registered-but-missing: unregister+prune is the
                    // whole job; there is no directory to delete.
                    match unregister_result {
                        Ok(()) => pruned += 1,
                        Err(e) => {
                            append_cleanup_log(
                                &cleanup_log,
                                &format!("FAILED unregistering worktree {}: {e}", p.display()),
                            );
                            failed += 1;
                        }
                    }
                    continue;
                }
                if let Err(e) = unregister_result {
                    // The directory deletion below still runs (and is
                    // logged); a leftover registration for the missing
                    // directory is pruned by the next scan/cleanup.
                    append_cleanup_log(
                        &cleanup_log,
                        &format!("FAILED unregistering worktree {}: {e}", p.display()),
                    );
                }
                match delete_worktree_dir_logged(p, cleanup_log.clone()).await {
                    Ok(()) => deleted += 1,
                    Err(_) => failed += 1,
                }
            }
            let _ = tx.send(CleanupMsg::Done(CleanupOutcome {
                deleted,
                pruned,
                failed,
            }));
        });
    }

    fn handle_cleanup_done(
        &mut self,
        msg: CleanupMsg,
        worktree_tx: &mpsc::UnboundedSender<WorktreeScanMsg>,
    ) {
        self.cleanup_in_flight = false;
        let CleanupMsg::Done(out) = msg;
        let summary = format!(
            "cleanup done: {} deleted, {} pruned, {} failed",
            out.deleted, out.pruned, out.failed
        );
        if out.failed > 0 {
            self.log_warn(None, summary.clone());
        } else {
            self.log_info(None, summary.clone());
        }
        self.set_status(StatusKind::Info, summary);
        // Refresh the pane snapshot so removed rows disappear.
        self.spawn_worktree_scan(worktree_tx, false);
    }

    fn handle_refresh(
        &mut self,
        res: std::result::Result<Vec<PullRequestSnapshot>, String>,
        _worker_tx: &mpsc::UnboundedSender<WorkerEvent>,
    ) {
        self.refresh_in_flight = false;
        self.fetch_progress = None;
        self.next_poll =
            tokio::time::Instant::now() + Duration::from_secs(self.settings.poll_interval_seconds);
        match res {
            Err(e) => {
                self.stale = true;
                self.refresh_error = Some(e.clone());
                self.log_error(
                    None,
                    format!("GitHub refresh failed (state stale, dispatch paused): {e}"),
                );
                self.set_status(StatusKind::Warning, "⚠ GitHub refresh failed — state stale");
            }
            Ok(prs) => {
                self.stale = false;
                self.refresh_error = None;
                self.last_refresh = Some(Utc::now());
                let now = Utc::now();
                let old_numbers: HashSet<u64> = self.prs.iter().map(|p| p.number).collect();
                let new_numbers: HashSet<u64> = prs.iter().map(|p| p.number).collect();
                for n in old_numbers.difference(&new_numbers) {
                    self.log_info(
                        Some(*n),
                        format!("PR #{n} left the dashboard (merged/closed)"),
                    );
                    self.evaluations.remove(n);
                }
                // Self-heal evaluations orphaned by any removal path
                // that bypassed the prune above (e.g. revalidation).
                self.evaluations.retain(|n, _| new_numbers.contains(n));
                self.prs = prs;
                // Evaluate + auto-dispatch decisions.
                let me = self.me.clone().unwrap_or_default();
                let mut to_enqueue: Vec<u64> = Vec::new();
                for pr_owned in self.prs.clone() {
                    let pr = &pr_owned;
                    self.note_unknown_check_states(pr);
                    let ev = evaluate(pr, &me);
                    self.evaluations.insert(pr.number, ev.clone());
                    let has_worker = self.has_active_worker(pr.number);
                    // Category scope (#43) is computed from the
                    // just-inserted evaluation, before the tracker
                    // entry mutably borrows `self`.
                    let auto_eligible = self.auto_resolve_eligible(pr);
                    let scope_label = self.settings.auto_resolve_scope_label();
                    let timeout_min = self.settings.settlement_timeout_minutes;
                    let (decision, before_phase, after_phase, timed_out_warn) = {
                        let tracker = self
                            .trackers
                            .entry(pr.number)
                            .or_insert_with(|| TrackerState::new(pr.number));
                        let timed_out_warn =
                            tracker.is_settling() && tracker.settling_timed_out(now, timeout_min);
                        let ctx = DecideCtx {
                            me: me.clone(),
                            fresh: true,
                            has_active_worker: has_worker,
                            auto_limit: self.settings.auto_round_limit,
                            auto_resolve_enabled: self.settings.auto_resolve_enabled,
                            auto_resolve_eligible: auto_eligible,
                            auto_resolve_scope_label: scope_label,
                            now,
                        };
                        let before_phase = format!("{:?}", tracker.phase);
                        let decision = decide(tracker, pr, &ev, &ctx, DispatchSource::Auto);
                        let after_phase = format!("{:?}", tracker.phase);
                        (decision, before_phase, after_phase, timed_out_warn)
                    };
                    if timed_out_warn && !self.settling_warned.contains(&pr.number) {
                        self.settling_warned.insert(pr.number);
                        self.log_warn(Some(pr.number), format!("settlement timeout ({timeout_min}m): still waiting for terminal checks + known mergeable; dispatch remains blocked"));
                    }
                    if after_phase != "Settling" {
                        self.settling_warned.remove(&pr.number);
                    }
                    if after_phase != before_phase {
                        self.log_info(
                            Some(pr.number),
                            format!("PR #{} phase {before_phase} -> {after_phase}", pr.number),
                        );
                    }
                    if decision == Decision::Dispatch {
                        to_enqueue.push(pr.number);
                    }
                }
                for n in to_enqueue {
                    // Bookkeeping above still progressed during
                    // shutdown, but nothing new may be dispatched.
                    if self.shutting_down {
                        continue;
                    }
                    if let Some(pr) = self.prs.iter().find(|p| p.number == n).cloned() {
                        let ev = self.evaluation_of(n).unwrap();
                        self.enqueue(pr.number, DispatchSource::Auto, ev);
                    }
                }
                self.save_state();
            }
        }
    }

    fn enqueue(&mut self, pr_number: u64, source: DispatchSource, ev: Evaluation) {
        if self.has_active_worker(pr_number) {
            return;
        }
        let cats = ev.categories().join(", ");
        self.queue.push(QueuedDispatch {
            pr_number,
            source,
            enqueued_at: Utc::now(),
            categories: cats,
        });
        self.log_info(
            Some(pr_number),
            format!(
                "queued PR #{pr_number} via {} (categories: {})",
                source.label(),
                ev.categories().join(", ")
            ),
        );
    }

    fn spawn_revalidations(&mut self, reval_tx: &mpsc::UnboundedSender<RevalMsg>) {
        if self.shutting_down {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        while self.running_count() + self.revalidating < self.settings.worker_concurrency {
            let Some(next) = self.queue.first().cloned() else {
                break;
            };
            // Queue entries are revalidated one pr at a time; mark by
            // removing now and re-adding nothing — result handler decides.
            // In-flight revalidations occupy a slot so the concurrency
            // cap can never be overshot by repeated pumps.
            self.queue.remove(0);
            if self
                .workers
                .iter()
                .any(|w| w.pr_number == next.pr_number && w.status.is_running())
            {
                continue;
            }
            self.revalidating += 1;
            let tx = reval_tx.clone();
            tokio::spawn(async move {
                let result = client
                    .fetch_pr(next.pr_number)
                    .await
                    .map_err(|e| e.to_string());
                let _ = tx.send(RevalMsg {
                    pr_number: next.pr_number,
                    source: next.source,
                    result,
                });
            });
            // Only one revalidation in flight per pump to keep ordering simple;
            // further slots pump on completion events.
            break;
        }
    }

    fn handle_revalidation(
        &mut self,
        msg: RevalMsg,
        worker_tx: &mpsc::UnboundedSender<WorkerEvent>,
    ) {
        self.revalidating = self.revalidating.saturating_sub(1);
        if self.shutting_down {
            self.log_info(
                Some(msg.pr_number),
                format!(
                    "queue start cancelled for PR #{}: app shutting down (not counted)",
                    msg.pr_number
                ),
            );
            self.set_status(
                StatusKind::Info,
                format!("PR #{} not started — shutting down", msg.pr_number),
            );
            return;
        }
        let snapshot = match msg.result {
            Err(e) => {
                self.log_warn(Some(msg.pr_number), format!("queue start cancelled for PR #{}: targeted refresh failed ({e}); not counted", msg.pr_number));
                self.set_status(
                    StatusKind::Warning,
                    format!(
                        "⚠ PR #{} revalidation failed — not started (see Logs)",
                        msg.pr_number
                    ),
                );
                return;
            }
            Ok(s) => s,
        };
        // Upsert fresh state.
        if snapshot.is_open() {
            if let Some(pos) = self.prs.iter().position(|p| p.number == snapshot.number) {
                self.prs[pos] = snapshot.clone();
            } else {
                self.prs.push(snapshot.clone());
            }
            self.note_unknown_check_states(&snapshot);
            let ev = evaluate(&snapshot, self.me.as_deref().unwrap_or(""));
            self.evaluations.insert(snapshot.number, ev.clone());
            // Re-gate queued auto workers against the *current*
            // scope here, inside decide() (#43): a scope narrowed
            // after enqueue drops the entry uncounted; Manual
            // entries ignore eligibility in decide().
            let auto_eligible = self.auto_resolve_eligible(&snapshot);
            let ctx = DecideCtx {
                me: self.me.clone().unwrap_or_default(),
                fresh: true,
                has_active_worker: self
                    .workers
                    .iter()
                    .any(|w| w.pr_number == snapshot.number && w.status.is_running()),
                auto_limit: self.settings.auto_round_limit,
                auto_resolve_enabled: self.settings.auto_resolve_enabled,
                auto_resolve_eligible: auto_eligible,
                auto_resolve_scope_label: self.settings.auto_resolve_scope_label(),
                now: Utc::now(),
            };
            let tracker = self
                .trackers
                .entry(snapshot.number)
                .or_insert_with(|| TrackerState::new(snapshot.number));
            match decide(tracker, &snapshot, &ev, &ctx, msg.source) {
                Decision::Dispatch => {
                    self.start_worker(snapshot.clone(), ev, msg.source, worker_tx);
                    self.set_status(
                        StatusKind::Info,
                        format!(
                            "PR #{} worker starting ({})",
                            snapshot.number,
                            msg.source.label()
                        ),
                    );
                }
                Decision::Wait(why) => {
                    self.log_info(
                        Some(msg.pr_number),
                        format!(
                            "queue start cancelled for PR #{}: {why} (not counted)",
                            msg.pr_number
                        ),
                    );
                    self.set_status(
                        StatusKind::Info,
                        format!("PR #{} not started: {why}", msg.pr_number),
                    );
                }
            }
        } else {
            self.log_info(
                Some(msg.pr_number),
                format!(
                    "queue start cancelled for PR #{}: no longer open",
                    msg.pr_number
                ),
            );
            self.set_status(
                StatusKind::Info,
                format!("PR #{} no longer open — not started", msg.pr_number),
            );
            self.prs.retain(|p| p.number != snapshot.number);
            // Drop the evaluation too, or the badge outlives the PR.
            self.evaluations.remove(&snapshot.number);
        }
    }

    fn start_worker(
        &mut self,
        pr: PullRequestSnapshot,
        ev: Evaluation,
        source: DispatchSource,
        worker_tx: &mpsc::UnboundedSender<WorkerEvent>,
    ) {
        self.worker_seq += 1;
        let wid = format!("w{}-pr{}", self.worker_seq, pr.number);
        let signature = dispatch_signature(&pr.head_sha, &ev.reasons);
        let stamp = Utc::now().timestamp();
        // Leaf is `{wid}-{stamp}` (w{seq}-pr{N}-{ts}): `wid` already
        // embeds the PR number, and the seq keeps same-second
        // dispatches distinct (#19).
        let worktree_path = self.storage.worktrees_dir().join(format!("{wid}-{stamp}"));
        let log_path = self.storage.logs_dir().join(format!("worker-{wid}.log"));
        let tracker_round = self
            .trackers
            .get(&pr.number)
            .map(|t| t.auto_rounds_used + t.manual_extra_rounds + 1)
            .unwrap_or(1);
        let head_owner = pr.head_owner.clone().unwrap_or_default();
        let head_repo = pr.head_repo.clone().unwrap_or_default();
        let remote_url = self
            .repo
            .as_ref()
            .map(|r| r.remote_url.clone())
            .unwrap_or_default();
        let purl = push_url(&remote_url, &head_owner, &head_repo);
        // Snapshot the selected backend now: changing the setting
        // mid-flight must not affect this worker, and queued
        // dispatches only pick a backend up when they start here.
        let backend = self.settings.worker_backend;
        let job = WorkerJob {
            worker_id: wid.clone(),
            pr: pr.clone(),
            evaluation: ev.clone(),
            source,
            signature: signature.clone(),
            repo_root: self
                .repo
                .as_ref()
                .map(|r| r.root.clone())
                .unwrap_or_default(),
            worktree_path: worktree_path.clone(),
            log_path: log_path.clone(),
            push_url: purl,
            backend,
        };
        let info = WorkerInfo {
            id: wid.clone(),
            pr_number: pr.number,
            source,
            reasons: ev.reason_keys(),
            dispatch_reasons: ev.reasons.clone(),
            dispatch_sha: pr.head_sha.clone(),
            started_at: Utc::now(),
            status: WorkerStatus::PreparingWorktree,
            worktree_path,
            log_path,
            tail: Arc::new(std::sync::Mutex::new(vec![])),
            cancel: Arc::new(AtomicBool::new(false)),
            round_label: format!("r{tracker_round}"),
            backend,
            pid: None,
        };
        let cancel = info.cancel.clone();
        let tail = info.tail.clone();
        self.workers.push(info);
        self.log_info(
            Some(pr.number),
            format!(
                "worker {wid} preparing for PR #{} via {} ({})",
                pr.number,
                source.label(),
                backend.label()
            ),
        );
        let runner = self.runner.clone();
        let tx = worker_tx.clone();
        tokio::spawn(async move {
            run_worker(runner, job, cancel, tail, tx).await;
        });
        let _ = signature;
    }

    fn handle_worker_event(&mut self, ev: WorkerEvent) {
        match ev {
            WorkerEvent::Status { worker_id, status } => {
                if let Some(w) = self.workers.iter_mut().find(|w| w.id == worker_id) {
                    w.status = status;
                }
            }
            WorkerEvent::RoundStarted {
                worker_id,
                pr_number,
                source,
                signature,
                pid,
            } => {
                let (episode, round, limit, sha) = {
                    if let Some(w) = self.workers.iter().find(|w| w.id == worker_id) {
                        let reasons = w.dispatch_reasons.clone();
                        let sha = w.dispatch_sha.clone();
                        let t = self
                            .trackers
                            .entry(pr_number)
                            .or_insert_with(|| TrackerState::new(pr_number));
                        t.record_round_started(
                            source,
                            signature.clone(),
                            &sha,
                            &reasons,
                            self.settings.auto_round_limit,
                        );
                        (
                            t.episode,
                            t.auto_rounds_used + t.manual_extra_rounds,
                            self.settings.auto_round_limit,
                            sha,
                        )
                    } else {
                        (0, 0, self.settings.auto_round_limit, String::new())
                    }
                };
                if let Some(w) = self.workers.iter_mut().find(|w| w.id == worker_id) {
                    w.pid = pid;
                    w.round_label = format!("E{episode} R{round}");
                    let reasons = w.reasons.clone();
                    self.log_info(
                        Some(pr_number),
                        dispatch_log_line(
                            pr_number,
                            source.label(),
                            &reasons,
                            &sha,
                            episode,
                            round,
                            limit,
                            &worker_id,
                        ),
                    );
                }
                self.save_state();
            }
            WorkerEvent::Finished {
                worker_id,
                pr_number,
                outcome,
                remote_sha,
            } => {
                let was_cancelled = matches!(
                    outcome,
                    WorkerOutcome::CancelledNoPush | WorkerOutcome::CancelledAfterPush { .. }
                );
                let mut finished_path = None;
                if let Some(pos) = self.workers.iter().position(|w| w.id == worker_id) {
                    finished_path = Some(self.workers[pos].worktree_path.clone());
                    self.workers.remove(pos);
                }
                // The executor unregisters synchronously before
                // `Finished` and deletes in the background; track the
                // in-flight deletion so the pane labels it "deleting"
                // (and cleanup excludes it) until `WorktreeDeleted`.
                if let Some(p) = finished_path {
                    self.pending_deletes.insert(p);
                }
                let now = Utc::now();
                if let Some(t) = self.trackers.get_mut(&pr_number) {
                    record_outcome(t, &outcome, now);
                }
                let _ = was_cancelled;
                let lvl = if matches!(
                    outcome,
                    WorkerOutcome::PushedNewSha { .. } | WorkerOutcome::CancelledAfterPush { .. }
                ) {
                    LogLevel::Info
                } else {
                    LogLevel::Warn
                };
                self.push_log(
                    lvl,
                    Some(pr_number),
                    format!(
                        "worker {worker_id} finished PR #{pr_number}: {} (remote {})",
                        outcome.stop_reason(),
                        remote_sha.as_deref().unwrap_or("-")
                    ),
                );
                self.set_status(
                    StatusKind::Info,
                    format!("PR #{pr_number}: {}", outcome.stop_reason()),
                );
                self.save_state();
            }
            WorkerEvent::WorktreeDeleted { path, error } => {
                self.pending_deletes.remove(&path);
                let cleanup_log = self.storage.logs_dir().join("cleanup.log");
                match error {
                    None => {
                        append_cleanup_log(
                            &cleanup_log,
                            &format!("deleted worktree {}", path.display()),
                        );
                    }
                    Some(e) => {
                        append_cleanup_log(
                            &cleanup_log,
                            &format!("FAILED deleting worktree {}: {e}", path.display()),
                        );
                        self.log_warn(
                            None,
                            format!(
                                "background deletion failed for {}: {e}; orphan remains (press C to clean)",
                                path.display()
                            ),
                        );
                    }
                }
            }
            WorkerEvent::Log { pr, warn, message } => {
                if warn {
                    self.log_warn(pr, message);
                } else {
                    self.log_info(pr, message);
                }
            }
        }
    }

    fn manual_resolve(&mut self, reval_tx: &mpsc::UnboundedSender<RevalMsg>) {
        let Some(pr) = self.selected_pr().cloned() else {
            self.set_status(StatusKind::Info, "No PR selected");
            return;
        };
        if self.client.is_none() {
            self.set_status(
                StatusKind::Info,
                "No GitHub client (repository/deps problem) — see Logs",
            );
            return;
        }
        if self.stale || self.last_refresh.is_none() {
            self.set_status(
                StatusKind::Info,
                "Refresh first (f) — stale state never dispatches",
            );
            self.log_warn(
                Some(pr.number),
                "manual resolve refused: stale state".to_string(),
            );
            return;
        }
        let ev = self
            .evaluation_of(pr.number)
            .unwrap_or_else(|| evaluate(&pr, self.me.as_deref().unwrap_or("")));
        let ctx = DecideCtx {
            me: self.me.clone().unwrap_or_default(),
            fresh: true,
            has_active_worker: self.has_active_worker(pr.number),
            auto_limit: self.settings.auto_round_limit,
            auto_resolve_enabled: self.settings.auto_resolve_enabled,
            // Manual dispatch ignores the category scope entirely
            // (#43): decide()'s Manual branch never reads this.
            auto_resolve_eligible: true,
            auto_resolve_scope_label: self.settings.auto_resolve_scope_label(),
            now: Utc::now(),
        };
        let tracker = self
            .trackers
            .entry(pr.number)
            .or_insert_with(|| TrackerState::new(pr.number));
        match decide(tracker, &pr, &ev, &ctx, DispatchSource::Manual) {
            Decision::Dispatch => {
                self.enqueue(pr.number, DispatchSource::Manual, ev);
                self.set_status(
                    StatusKind::Info,
                    format!("PR #{} queued (manual) — revalidating…", pr.number),
                );
                self.spawn_revalidations(reval_tx);
            }
            Decision::Wait(why) => {
                self.set_status(StatusKind::Info, format!("PR #{}: {why}", pr.number));
                self.log_warn(
                    Some(pr.number),
                    format!("manual resolve refused for PR #{}: {why}", pr.number),
                );
            }
        }
    }

    /// Reset the selected PR's round budget + same-signature suppression
    /// for the current episode (#15). Authorizes nothing by itself: the
    /// refresh kick below re-runs every PR through `decide(Auto)`, and any
    /// queued entry is re-gated in `handle_revalidation`, so stale,
    /// settling, unwritable or AUTO-OFF dispatch still cannot happen.
    /// Unlike `manual_resolve` this never creates a tracker and is not
    /// gated on freshness/client — it only edits local counters.
    fn reset_selected_rounds(
        &mut self,
        reval_tx: &mpsc::UnboundedSender<RevalMsg>,
        refresh_tx: &mpsc::UnboundedSender<RefreshMsg>,
    ) {
        // Clone out of `prs` first (same borrow pattern as
        // `open_selected_pr`): the feedback paths mutate `self`.
        let Some(pr) = self.selected_pr().cloned() else {
            self.log_warn(None, "round reset refused: no PR selected");
            self.set_status(StatusKind::Warning, "⚠ No PR selected — nothing to reset");
            return;
        };
        let number = pr.number;
        if !pr.is_open()
            || matches!(
                self.trackers.get(&number).map(|t| t.phase),
                Some(Phase::Merged | Phase::Closed)
            )
        {
            self.log_warn(
                Some(number),
                format!("round reset refused for PR #{number}: PR is merged/closed"),
            );
            self.set_status(
                StatusKind::Warning,
                format!("⚠ PR #{number} is merged/closed — nothing to reset"),
            );
            return;
        }
        let Some(existing) = self.trackers.get(&number) else {
            self.log_warn(
                Some(number),
                format!(
                    "round reset refused for PR #{number}: no tracker (nothing dispatched yet)"
                ),
            );
            self.set_status(
                StatusKind::Warning,
                format!("⚠ PR #{number} has no tracker yet — nothing to reset"),
            );
            return;
        };
        // Copy the guard fields out so the mutable borrow below is the
        // one place that decides whether a reset happens.
        let episode_ended = existing.episode_ended;
        let phase = existing.phase;
        if episode_ended || phase == Phase::WaitingMerge {
            self.log_warn(
                Some(number),
                format!(
                    "round reset refused for PR #{number}: episode already ended (Waiting Merge)"
                ),
            );
            self.set_status(
                StatusKind::Warning,
                format!("⚠ PR #{number} is Waiting Merge (episode ended) — nothing to reset"),
            );
            return;
        }
        if self.has_active_worker(number) {
            self.log_warn(
                Some(number),
                format!(
                    "round reset refused for PR #{number}: worker running/queued — retry after its outcome"
                ),
            );
            self.set_status(
                StatusKind::Warning,
                format!("⚠ PR #{number} has a running/queued worker — reset after its outcome"),
            );
            return;
        }
        // Existence was guarded above and nothing can remove the tracker
        // in between (synchronous, single-threaded), but never fall
        // through to the success path without an actual reset. No
        // tracker is created here.
        let Some(tracker) = self.trackers.get_mut(&number) else {
            self.log_warn(
                Some(number),
                format!("round reset refused for PR #{number}: tracker vanished"),
            );
            self.set_status(
                StatusKind::Warning,
                format!("⚠ PR #{number} has no tracker yet — nothing to reset"),
            );
            return;
        };
        tracker.reset_rounds();
        let limit = self.settings.auto_round_limit;
        self.save_state();
        self.log_info(
            Some(number),
            format!("round budget reset for PR #{number}: auto rounds 0/{limit}, manual extra 0"),
        );
        self.set_status(
            StatusKind::Info,
            format!("Round budget reset for PR #{number} — auto rounds 0/{limit}"),
        );
        // Same kick as AUTO toggled ON: refresh re-decides every PR
        // through the single gate (an exhausted PR is not queued, so
        // `spawn_revalidations` alone would be a no-op until the poll).
        self.spawn_refresh(refresh_tx);
        self.spawn_revalidations(reval_tx);
    }

    fn cancel_selected_worker(&mut self) {
        let Some(sel) = self.selection_index() else {
            self.set_status(StatusKind::Info, "no running or queued worker to cancel");
            return;
        };
        if sel < self.running_count() {
            if let Some(w) = self.selected_worker() {
                let id = w.id.clone();
                let prn = w.pr_number;
                w.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Some(wm) = self.workers.iter_mut().find(|w| w.id == id) {
                    wm.status = WorkerStatus::Cancelling;
                }
                self.log_warn(Some(prn), format!("cancelling worker {id} for PR #{prn} (running worker counts as a used round; same signature suppressed)"));
                self.set_status(StatusKind::Info, format!("cancelling {id}…"));
            }
            return;
        }
        // Queued entry: it never started, so removing it counts no
        // round and touches no tracker/budget/suppression state.
        let qi = sel - self.running_count();
        if qi < self.queue.len() {
            let q = self.queue.remove(qi);
            self.log_warn(
                Some(q.pr_number),
                format!(
                    "cancelled queued worker for PR #{} (not counted)",
                    q.pr_number
                ),
            );
            self.set_status(
                StatusKind::Info,
                format!("cancelled queued PR #{}", q.pr_number),
            );
            let total = self.running_count() + self.queue.len();
            self.worker_selected = if total == 0 { 0 } else { sel.min(total - 1) };
        }
    }

    /// Unified quit path for `q` and Ctrl+C. With no workers running
    /// or queued this is the immediate exit. Otherwise it starts
    /// graceful shutdown: queue dropped (not counted), every running
    /// worker cancelled (executor tree-kills the selected backend and records
    /// the outcome), and the loop stays alive until all `Finished`
    /// events arrive or `SHUTDOWN_GRACE` expires. A second call
    /// forces immediate tree-kills of the tracked PIDs.
    pub fn request_quit(&mut self) {
        if self.force_quit {
            return;
        }
        if self.shutting_down {
            self.force_quit = true;
            self.log_warn(
                None,
                "force quit requested: stopping remaining workers immediately",
            );
            return;
        }
        let running: Vec<(String, u64)> = self
            .workers
            .iter()
            .filter(|w| w.status.is_running())
            .map(|w| (w.id.clone(), w.pr_number))
            .collect();
        if running.is_empty() && self.queue.is_empty() {
            self.should_quit = true;
            return;
        }
        self.shutting_down = true;
        self.shutdown_started_at = Some(tokio::time::Instant::now());
        self.show_cleanup_confirm = false;
        let queued: Vec<u64> = self.queue.iter().map(|q| q.pr_number).collect();
        self.queue.clear();
        for n in queued {
            self.log_warn(
                Some(n),
                format!("dropped queued worker for PR #{n} on quit (not counted)"),
            );
        }
        for (id, prn) in &running {
            self.log_warn(
                Some(*prn),
                format!("cancelling worker {id} for PR #{prn} on quit"),
            );
        }
        for w in self.workers.iter_mut() {
            if w.status.is_running() {
                w.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                w.status = WorkerStatus::Cancelling;
            }
        }
        self.set_status(
            StatusKind::Info,
            format!(
                "Shutting down: cancelling {} worker(s) (q again to force)",
                running.len()
            ),
        );
    }

    /// Flip the global auto-resolve switch. Running workers finish;
    /// queued auto workers are dropped (not counted) when their
    /// revalidation re-runs `decide` with the new setting; manual
    /// dispatch is unaffected. Persisted like every other setting.
    fn toggle_auto_resolve(
        &mut self,
        reval_tx: &mpsc::UnboundedSender<RevalMsg>,
        refresh_tx: &mpsc::UnboundedSender<RefreshMsg>,
    ) {
        self.settings.auto_resolve_enabled = !self.settings.auto_resolve_enabled;
        self.settings.sanitize();
        self.save_state();
        if self.settings.auto_resolve_enabled {
            self.log_info(
                None,
                format!(
                    "auto-resolve ON (scope: {}): automatic dispatch resumed (episode budgets/dedup unchanged)",
                    self.settings.auto_resolve_scope_label()
                ),
            );
            self.set_status(
                StatusKind::AutoOn,
                "AUTO: OFF → ON — automatic dispatch resumed",
            );
            self.spawn_refresh(refresh_tx);
        } else {
            self.log_info(
                None,
                "auto-resolve OFF: no new automatic dispatch; running workers finish, queued auto workers will be dropped at revalidation (not counted), manual r still works",
            );
            self.set_status(
                StatusKind::AutoOff,
                "AUTO: ON → OFF — manual only (r still works)",
            );
        }
        self.spawn_revalidations(reval_tx);
    }

    /// Flip one kind in the persisted auto-resolve scope (#43).
    /// Mirrors the master toggle's semantics: budgets,
    /// `suppress_signature`, and episode/settlement state are
    /// untouched; running workers finish; queued auto workers for
    /// now-ineligible PRs drop (not counted) when their revalidation
    /// re-runs `decide()`; manual `r` is unaffected. When the master
    /// switch is ON a newly eligible kind should dispatch promptly,
    /// so this kicks a refresh as well as pumping revalidations.
    fn toggle_auto_resolve_kind(
        &mut self,
        kind: AutoResolveKind,
        reval_tx: &mpsc::UnboundedSender<RevalMsg>,
        refresh_tx: &mpsc::UnboundedSender<RefreshMsg>,
    ) {
        if kind == AutoResolveKind::Unknown {
            return;
        }
        let now_included = if self.settings.auto_resolve_includes(kind) {
            self.settings.auto_resolve_categories.retain(|k| *k != kind);
            false
        } else {
            self.settings.auto_resolve_categories.push(kind);
            true
        };
        self.settings.sanitize();
        self.save_state();
        let scope = self.settings.auto_resolve_scope_label();
        self.log_info(
            None,
            format!(
                "auto-resolve scope: {} {} — scope now: {} (episode budgets/dedup unchanged; running workers finish, queued auto workers for now-ineligible PRs drop at revalidation (not counted), manual r still works)",
                kind.label(),
                if now_included { "on" } else { "off" },
                scope,
            ),
        );
        self.set_status(StatusKind::Info, format!("AUTO scope → {scope}"));
        if self.settings.auto_resolve_enabled {
            self.spawn_refresh(refresh_tx);
        }
        self.spawn_revalidations(reval_tx);
    }

    fn adjust_setting(
        &mut self,
        delta: i64,
        reval_tx: &mpsc::UnboundedSender<RevalMsg>,
        refresh_tx: &mpsc::UnboundedSender<RefreshMsg>,
    ) {
        match self.settings_selected {
            0 => {
                // Bool row: either arrow flips; direction is meaningless.
                let _ = delta;
                self.toggle_auto_resolve(reval_tx, refresh_tx);
                return;
            }
            1..=4 => {
                // Auto-resolve scope rows (#43): bool rows like row 0,
                // either arrow flips the kind; direction is meaningless.
                let _ = delta;
                let kind = AutoResolveKind::ALL[self.settings_selected - 1];
                self.toggle_auto_resolve_kind(kind, reval_tx, refresh_tx);
                return;
            }
            5 => {
                let v = self.settings.worker_concurrency as i64 + delta;
                self.settings.worker_concurrency = v.clamp(1, 16) as usize;
            }
            6 => {
                let v = self.settings.auto_round_limit as i64 + delta;
                self.settings.auto_round_limit = v.clamp(0, 20) as u32;
            }
            7 => {
                let v = self.settings.poll_interval_seconds as i64 + delta * 5;
                self.settings.poll_interval_seconds = v.clamp(5, 3600) as u64;
                self.next_poll = tokio::time::Instant::now()
                    + Duration::from_secs(self.settings.poll_interval_seconds);
            }
            8 => {
                let v = self.settings.settlement_timeout_minutes as i64 + delta * 5;
                self.settings.settlement_timeout_minutes = v.clamp(1, 1440) as u64;
            }
            9 => {
                // Worker-backend row: cycle the selectable backends
                // (wrapping). Running workers keep their snapshotted
                // backend; the next started worker uses the new one.
                // Budgets and dedup state are untouched.
                self.settings.worker_backend = if delta >= 0 {
                    self.settings.worker_backend.next()
                } else {
                    self.settings.worker_backend.prev()
                };
            }
            // Selection is clamped to rows 0..=9 in the key handler;
            // anything else is unreachable and must not remap a row.
            _ => {}
        }
        self.settings.sanitize();
        self.save_state();
        self.log_info(
            None,
            format!(
                "settings updated: auto_resolve={} scope={} concurrency={} auto_limit={} poll={}s settlement_timeout={}m backend={}",
                if self.settings.auto_resolve_enabled {
                    "on"
                } else {
                    "off"
                },
                self.settings.auto_resolve_scope_label(),
                self.settings.worker_concurrency,
                self.settings.auto_round_limit,
                self.settings.poll_interval_seconds,
                self.settings.settlement_timeout_minutes,
                self.settings.worker_backend.program()
            ),
        );
        self.set_status(StatusKind::Info, format!(
            "settings saved — concurrency {} · auto limit {} · poll {}s · settling {}m · backend {}",
            self.settings.worker_concurrency,
            self.settings.auto_round_limit,
            self.settings.poll_interval_seconds,
            self.settings.settlement_timeout_minutes,
            self.settings.worker_backend.label()
        ));
        self.spawn_revalidations(reval_tx);
    }

    fn open_selected_pr(&mut self) {
        // Clone out of `prs` first: the feedback paths below mutate
        // `self` (status/logs), so no borrow of the selected PR may
        // live across them.
        let selected = self
            .selected_pr()
            .map(|pr| (pr.number, pr.url.clone()))
            .filter(|(_, url)| !url.trim().is_empty());
        let Some((number, url)) = selected else {
            self.log_warn(None, "open in browser: no PR selected");
            self.set_status(StatusKind::Warning, "⚠ No PR selected — nothing to open");
            return;
        };
        match (self.browser_opener)(&url) {
            Ok(()) => self.set_status(
                StatusKind::Info,
                format!("Opening PR #{number} in browser…"),
            ),
            Err(e) => {
                self.log_error(
                    Some(number),
                    format!("failed to open PR #{number} in browser ({url}): {e}"),
                );
                self.set_status(
                    StatusKind::Warning,
                    format!("⚠ Failed to open PR #{number} in browser — see Logs"),
                );
            }
        }
    }

    /// Ask GitHub to merge the selected PR's base into its head
    /// branch server-side (#17, the "Update branch" button). This
    /// dispatches nothing and touches no bookkeeping: no round is
    /// counted (that only happens on an actual backend spawn), no
    /// budget/suppression/episode/settlement state changes, and no
    /// state is saved. On accept the handler only kicks
    /// `spawn_refresh`, so the new head flows through the normal
    /// refresh-auto / revalidation / manual-`r` decisions behind
    /// the single `decide()` gate. Guards answer with ⚠ + Logs and
    /// make no API call (same feedback shapes as `R`).
    fn update_selected_branch(&mut self, tx: &mpsc::UnboundedSender<BranchUpdateMsg>) {
        // Clone out of `prs` first (same borrow pattern as
        // `open_selected_pr`): the feedback paths mutate `self`.
        let Some(pr) = self.selected_pr().cloned() else {
            self.log_warn(None, "update with base refused: no PR selected");
            self.set_status(StatusKind::Warning, "⚠ No PR selected — nothing to update");
            return;
        };
        let number = pr.number;
        if !pr.is_open() {
            self.log_warn(
                Some(number),
                format!("update with base refused for PR #{number}: PR is merged/closed"),
            );
            self.set_status(
                StatusKind::Warning,
                format!("⚠ PR #{number} is merged/closed — nothing to update"),
            );
            return;
        }
        if !pr.details_ok || pr.head_sha.is_empty() {
            self.log_warn(
                Some(number),
                format!(
                    "update with base refused for PR #{number}: details unavailable (display-only snapshot)"
                ),
            );
            self.set_status(
                StatusKind::Warning,
                format!("⚠ PR #{number} details unavailable (display-only) — refresh (f) first"),
            );
            return;
        }
        if self.client.is_none() {
            self.log_warn(
                Some(number),
                format!("update with base refused for PR #{number}: no GitHub client"),
            );
            self.set_status(
                StatusKind::Warning,
                "⚠ No GitHub client (repository/deps problem) — update unavailable",
            );
            return;
        }
        if self.has_active_worker(number) {
            self.log_warn(
                Some(number),
                format!(
                    "update with base refused for PR #{number}: worker running/queued — retry after its outcome"
                ),
            );
            self.set_status(
                StatusKind::Warning,
                format!("⚠ PR #{number} has a running/queued worker — update after its outcome"),
            );
            return;
        }
        if let Some(in_flight) = self.branch_update_in_flight {
            self.log_warn(
                Some(in_flight),
                format!(
                    "update with base refused for PR #{number}: update already in flight for PR #{in_flight}"
                ),
            );
            self.set_status(
                StatusKind::Warning,
                format!("⚠ Already updating PR #{in_flight} with its base — wait for it to finish"),
            );
            return;
        }
        let base_ref = pr.base_ref.clone();
        self.spawn_branch_update(number, base_ref.clone(), &pr.head_sha, tx);
        self.set_status(
            StatusKind::Info,
            format!("Updating PR #{number} with {base_ref}…"),
        );
    }

    /// Spawn the short-lived `gh` update-branch call off the draw
    /// loop (same shape as `spawn_refresh`); the outcome arrives on
    /// the branch-update channel. Callers have already passed the
    /// guards; this re-checks shutdown/client defensively.
    fn spawn_branch_update(
        &mut self,
        number: u64,
        base_ref: String,
        head_sha: &str,
        tx: &mpsc::UnboundedSender<BranchUpdateMsg>,
    ) {
        if self.shutting_down {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.branch_update_in_flight = Some(number);
        let head_sha = head_sha.to_string();
        let tx = tx.clone();
        tokio::spawn(async move {
            let result = client
                .update_pr_branch(number, &head_sha)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BranchUpdateMsg {
                number,
                base_ref,
                result,
            });
        });
    }

    fn handle_branch_update(
        &mut self,
        msg: BranchUpdateMsg,
        refresh_tx: &mpsc::UnboundedSender<RefreshMsg>,
    ) {
        if self.branch_update_in_flight == Some(msg.number) {
            self.branch_update_in_flight = None;
        }
        match msg.result {
            Ok(()) => {
                self.log_info(
                    Some(msg.number),
                    format!(
                        "updated PR #{} with {} — refreshing",
                        msg.number, msg.base_ref
                    ),
                );
                self.set_status(
                    StatusKind::Info,
                    format!(
                        "PR #{} updated with {} — refreshing…",
                        msg.number, msg.base_ref
                    ),
                );
                // Only a refresh: any dispatch for the new head must
                // still pass every `decide()` gate on the normal
                // refresh/revalidation paths.
                self.spawn_refresh(refresh_tx);
            }
            Err(e) => {
                self.log_error(
                    Some(msg.number),
                    format!(
                        "failed to update PR #{} with {}: {e}",
                        msg.number, msg.base_ref
                    ),
                );
                // Status bar is one line: collapse GitHub's message
                // (may arrive multi-line) and truncate by display
                // width; Logs keep the full text above.
                let summary =
                    ui::truncate(&e.split_whitespace().collect::<Vec<_>>().join(" "), 100);
                self.set_status(
                    StatusKind::Warning,
                    format!(
                        "⚠ PR #{} update with {} failed: {summary} — see Logs",
                        msg.number, msg.base_ref
                    ),
                );
            }
        }
    }

    // One sender per spawned-task channel; bundling them would
    // churn every forwarder for no behavioural gain.
    #[allow(clippy::too_many_arguments)]
    async fn handle_key(
        &mut self,
        key: KeyEvent,
        reval_tx: &mpsc::UnboundedSender<RevalMsg>,
        refresh_tx: &mpsc::UnboundedSender<RefreshMsg>,
        prep_tx: &mpsc::UnboundedSender<PrepMsg>,
        cleanup_tx: &mpsc::UnboundedSender<CleanupMsg>,
        worktree_tx: &mpsc::UnboundedSender<WorktreeScanMsg>,
        branch_tx: &mpsc::UnboundedSender<BranchUpdateMsg>,
    ) {
        // Ctrl+C quits (raw mode delivers it as a key event, so the
        // terminal never raises SIGINT). Checked first so it works in
        // every state, including during preparation and search.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            self.request_quit();
            return;
        }
        // During graceful shutdown only quit (force) is honored.
        if self.shutting_down {
            if key.code == KeyCode::Char('q') {
                self.request_quit();
            } else if is_action_key(key.code) {
                self.set_status(
                    StatusKind::Info,
                    "shutting down — actions unavailable (q again to force)",
                );
            }
            return;
        }
        // While preparation runs, only quit is honored: applying the
        // outcome would clobber anything toggled against defaults.
        // Action keys still get feedback instead of silent drops.
        if self.init_in_flight {
            if key.code == KeyCode::Char('q') {
                self.request_quit();
            } else if is_action_key(key.code) {
                self.set_status(StatusKind::Info, "not ready — still preparing… (q to quit)");
            }
            return;
        }
        if self.search_active {
            match key.code {
                KeyCode::Enter | KeyCode::Esc => self.search_active = false,
                KeyCode::Backspace => {
                    self.search.pop();
                    self.selected = 0;
                    self.pr_list_offset.set(0);
                    self.detail_scroll = 0;
                }
                KeyCode::Char(c) => {
                    self.search.push(c);
                    self.selected = 0;
                    self.pr_list_offset.set(0);
                    self.detail_scroll = 0;
                }
                _ => {}
            }
            return;
        }
        // Cleanup confirmation modal: `y`/Enter executes, every
        // other key (including `q`) simply cancels the modal.
        if self.show_cleanup_confirm {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.show_cleanup_confirm = false;
                    self.spawn_cleanup(cleanup_tx);
                }
                _ => {
                    self.show_cleanup_confirm = false;
                    self.set_status(StatusKind::Info, "cleanup cancelled");
                }
            }
            return;
        }
        if self.fatal_error.is_some() {
            match key.code {
                KeyCode::Char('q') => self.request_quit(),
                KeyCode::Char('r') => {
                    self.set_status(StatusKind::Info, "retrying repository detection…");
                    self.spawn_prep(prep_tx);
                }
                KeyCode::Char('A')
                | KeyCode::Char('a')
                | KeyCode::Char('R')
                | KeyCode::Char('f')
                | KeyCode::Char('o')
                | KeyCode::Char('u')
                | KeyCode::Char('x') => {
                    self.set_status(
                        StatusKind::Info,
                        "unavailable — repository error (r retry · q quit)",
                    );
                }
                _ => {}
            }
            return;
        }
        // `C` (uppercase; lowercase `c` is the Dashboard Conflicted filter)
        // starts a fresh worktree scan for the cleanup modal.
        if key.code == KeyCode::Char('C') {
            if self.repo.is_some() {
                self.help = false;
                self.set_status(StatusKind::Info, "scanning worktrees…");
                self.spawn_worktree_scan(worktree_tx, true);
            } else {
                self.set_status(
                    StatusKind::Info,
                    "cleanup unavailable: no repository loaded",
                );
            }
            return;
        }
        match key.code {
            KeyCode::Char('?') => {
                self.help = !self.help;
                if self.help {
                    self.help_scroll = 0;
                }
                return;
            }
            KeyCode::Char('q') => self.request_quit(),
            KeyCode::Char('1') => self.tab = Tab::Dashboard,
            KeyCode::Char('2') => self.tab = Tab::InProgress,
            KeyCode::Char('3') => {
                self.tab = Tab::Logs;
                self.log_follow = true;
                self.log_scroll = self.log_max_offset();
            }
            KeyCode::Char('4') => self.tab = Tab::Settings,
            KeyCode::Tab => {
                self.tab = self.tab.next();
                if self.tab == Tab::Logs {
                    self.log_follow = true;
                    self.log_scroll = self.log_max_offset();
                }
            }
            KeyCode::BackTab => {
                self.tab = self.tab.prev();
                if self.tab == Tab::Logs {
                    self.log_follow = true;
                    self.log_scroll = self.log_max_offset();
                }
            }
            _ => {}
        }
        if self.help {
            match key.code {
                KeyCode::Esc => self.help = false,
                KeyCode::Up | KeyCode::Char('k') => {
                    self.help_scroll = self.help_scroll.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::Char('j') => self.help_scroll += 1,
                KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(PAGE_STEP),
                KeyCode::PageDown => self.help_scroll += PAGE_STEP,
                KeyCode::Home => self.help_scroll = 0,
                // Sentinel; clamp_scrolls (tick) pulls it to the
                // true last page within 200ms.
                KeyCode::End => self.help_scroll = 10_000,
                _ => {
                    if is_action_key(key.code) {
                        self.set_status(
                            StatusKind::Info,
                            "help open — press ? to close, then retry",
                        );
                    }
                }
            }
            return;
        }
        // `r` (manual resolve of the selected PR) and `A` (auto-resolve
        // toggle) work on every tab: the selected PR is tab-independent,
        // and silently eating these keys on other tabs is exactly the
        // "nothing happens" trap. Lowercase `a` stays tab-scoped
        // (Dashboard alias for `A`; on Logs it clears the log filter).
        match key.code {
            KeyCode::Char('r') => {
                self.manual_resolve(reval_tx);
                return;
            }
            KeyCode::Char('A') => {
                self.toggle_auto_resolve(reval_tx, refresh_tx);
                return;
            }
            _ => {}
        }
        match self.tab {
            Tab::Dashboard => self.handle_dashboard_key(key, reval_tx, refresh_tx, branch_tx),
            Tab::InProgress => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.worker_selected = self.worker_selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    // Saturating: `End` sets usize::MAX as a sentinel.
                    self.worker_selected = self.worker_selected.saturating_add(1);
                }
                KeyCode::PageUp => {
                    self.worker_selected = self.worker_selected.saturating_sub(PAGE_STEP);
                }
                KeyCode::PageDown => {
                    self.worker_selected = self.worker_selected.saturating_add(PAGE_STEP);
                }
                KeyCode::Home => self.worker_selected = 0,
                KeyCode::End => self.worker_selected = usize::MAX,
                KeyCode::Enter => self.show_full_log = !self.show_full_log,
                KeyCode::Char('x') => self.cancel_selected_worker(),
                _ => {
                    if let KeyCode::Char(c) = key.code {
                        self.set_status(
                            StatusKind::Info,
                            format!("key `{c}` has no action here — press ? for help"),
                        );
                    }
                }
            },
            Tab::Logs => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.scroll_logs_by(-1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll_logs_by(1),
                KeyCode::PageUp => self.scroll_logs_by(-(PAGE_STEP as i32)),
                KeyCode::PageDown => self.scroll_logs_by(PAGE_STEP as i32),
                KeyCode::Home => self.set_log_offset(0),
                KeyCode::End => self.set_log_offset(self.log_max_offset()),
                KeyCode::Char('p') => {
                    self.log_filter_pr = self.selected_pr().map(|p| p.number);
                    self.log_follow = true;
                    self.log_scroll = self.log_max_offset();
                }
                KeyCode::Char('a') => {
                    self.log_filter_pr = None;
                    self.log_follow = true;
                    self.log_scroll = self.log_max_offset();
                }
                _ => {
                    if let KeyCode::Char(c) = key.code {
                        self.set_status(
                            StatusKind::Info,
                            format!("key `{c}` has no action here — press ? for help"),
                        );
                    }
                }
            },
            Tab::Settings => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.settings_selected = self.settings_selected.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.settings_selected = (self.settings_selected + 1).min(9)
                }
                KeyCode::Left => self.adjust_setting(-1, reval_tx, refresh_tx),
                KeyCode::Right => self.adjust_setting(1, reval_tx, refresh_tx),
                // Enter flips the bool rows (master switch row 0 and
                // the auto-resolve scope rows 1–4, #43); adjust_setting
                // ignores direction for those arms.
                KeyCode::Enter if matches!(self.settings_selected, 0..=4) => {
                    self.adjust_setting(1, reval_tx, refresh_tx)
                }
                _ => {
                    if let KeyCode::Char(c) = key.code {
                        self.set_status(
                            StatusKind::Info,
                            format!("key `{c}` has no action here — press ? for help"),
                        );
                    }
                }
            },
        }
    }

    fn handle_dashboard_key(
        &mut self,
        key: KeyEvent,
        reval_tx: &mpsc::UnboundedSender<RevalMsg>,
        refresh_tx: &mpsc::UnboundedSender<RefreshMsg>,
        branch_tx: &mpsc::UnboundedSender<BranchUpdateMsg>,
    ) {
        let len = self.filtered_prs().len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                self.detail_scroll = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if len > 0 {
                    self.selected = (self.selected + 1).min(len - 1);
                }
                self.detail_scroll = 0;
            }
            // With Details expanded, paging/home/end scroll the
            // details text; otherwise they jump the PR selection.
            KeyCode::PageUp => {
                if self.detail_expanded {
                    self.detail_scroll = self.detail_scroll.saturating_sub(PAGE_STEP);
                } else {
                    self.selected = self.selected.saturating_sub(PAGE_STEP);
                    self.detail_scroll = 0;
                }
            }
            KeyCode::PageDown => {
                if self.detail_expanded {
                    self.detail_scroll += PAGE_STEP;
                } else if len > 0 {
                    self.selected = (self.selected + PAGE_STEP).min(len - 1);
                    self.detail_scroll = 0;
                }
            }
            KeyCode::Home => {
                if self.detail_expanded {
                    self.detail_scroll = 0;
                } else {
                    self.selected = 0;
                    self.pr_list_offset.set(0);
                    self.detail_scroll = 0;
                }
            }
            KeyCode::End => {
                if self.detail_expanded {
                    // Sentinel; clamp_scrolls (tick) normalizes it.
                    self.detail_scroll = 10_000;
                } else if len > 0 {
                    self.selected = len - 1;
                    self.detail_scroll = 0;
                }
            }
            KeyCode::Enter => {
                self.detail_expanded = !self.detail_expanded;
                self.detail_scroll = 0;
            }
            // `r` and uppercase `A` are handled globally in `handle_key`;
            // lowercase `a` is a Dashboard-only alias for the toggle
            // (on Logs, `a` means "show all logs").
            KeyCode::Char('a') => self.toggle_auto_resolve(reval_tx, refresh_tx),
            KeyCode::Char('f') | KeyCode::F(5) => {
                self.spawn_refresh(refresh_tx);
                self.set_status(StatusKind::Info, "refreshing…");
            }
            KeyCode::Char('o') => self.open_selected_pr(),
            // `u` asks GitHub to merge the base into the selected
            // PR's head server-side (#17). Dashboard-only, like `o`;
            // in search mode it never reaches here (query text).
            KeyCode::Char('u') => self.update_selected_branch(branch_tx),
            // Uppercase `R` resets the selected PR's round budget (#15);
            // lowercase `r` (manual resolve) is handled globally above.
            // Dashboard-only for now, matching `o`.
            KeyCode::Char('R') => self.reset_selected_rounds(reval_tx, refresh_tx),
            KeyCode::Char('/') => {
                self.search_active = true;
            }
            KeyCode::Char(' ') => {
                self.active_filter = Filter::AllPRs;
                self.selected = 0;
                self.pr_list_offset.set(0);
                self.detail_scroll = 0;
            }
            KeyCode::Char(c) => {
                let f = match c {
                    'n' => Some(Filter::NeedsAttention),
                    'h' => Some(Filter::ChangesRequested),
                    'i' => Some(Filter::CiFailed),
                    't' => Some(Filter::UnusualCi),
                    'c' => Some(Filter::Conflicted),
                    'w' => Some(Filter::Waiting),
                    'v' => Some(Filter::ReadyForReview),
                    'm' => Some(Filter::ReadyToMerge),
                    'e' => Some(Filter::Exhausted),
                    _ => None,
                };
                if let Some(f) = f {
                    self.active_filter = if self.active_filter == f {
                        Filter::AllPRs
                    } else {
                        f
                    };
                    self.selected = 0;
                    self.pr_list_offset.set(0);
                    self.detail_scroll = 0;
                } else {
                    self.set_status(
                        StatusKind::Info,
                        format!("key `{c}` has no action on Dashboard — press ? for help"),
                    );
                }
            }
            _ => {}
        }
    }

    pub async fn run(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    ) -> std::io::Result<()> {
        // The real TUI renders from the first frame: preparation runs
        // as a spawned task (see `spawn_prep`) and its stages show in
        // the dashboard banner while the normal loop below runs. The
        // first PR pull is spawned when the prep outcome arrives.
        let (key_tx, mut key_rx) = mpsc::unbounded_channel::<KeyEvent>();
        std::thread::spawn(move || {
            loop {
                match crossterm::event::read() {
                    Ok(CrosstermEvent::Key(key)) => {
                        if key.kind == crossterm::event::KeyEventKind::Press
                            && key_tx.send(key).is_err()
                        {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        let (refresh_tx, mut refresh_rx) = mpsc::unbounded_channel::<RefreshMsg>();
        let (reval_tx, mut reval_rx) = mpsc::unbounded_channel::<RevalMsg>();
        let (worker_tx, mut worker_rx) = mpsc::unbounded_channel::<WorkerEvent>();
        let (prep_tx, mut prep_rx) = mpsc::unbounded_channel::<PrepMsg>();
        let (cleanup_tx, mut cleanup_rx) = mpsc::unbounded_channel::<CleanupMsg>();
        let (worktree_tx, mut worktree_rx) = mpsc::unbounded_channel::<WorktreeScanMsg>();
        let (branch_tx, mut branch_rx) = mpsc::unbounded_channel::<BranchUpdateMsg>();

        self.spawn_prep(&prep_tx);

        loop {
            if let Ok(size) = terminal.size() {
                self.viewport_width = size.width;
            }
            terminal.draw(|f| ui::draw(f, self))?;
            tokio::select! {
                biased;
                Some(msg) = prep_rx.recv() => {
                    match msg {
                        PrepMsg::Done(out) => {
                            self.apply_prep_outcome(*out);
                            if self.client.is_some() {
                                self.spawn_refresh(&refresh_tx);
                            }
                            self.spawn_worktree_scan(&worktree_tx, false);
                        }
                    }
                }
                Some(key) = key_rx.recv() => {
                    self.handle_key(key, &reval_tx, &refresh_tx, &prep_tx, &cleanup_tx, &worktree_tx, &branch_tx).await;
                }
                Some(ev) = worker_rx.recv() => {
                    self.handle_worker_event(ev);
                    self.spawn_revalidations(&reval_tx);
                }
                Some(msg) = refresh_rx.recv() => {
                    match msg {
                        RefreshMsg::Done(res) => {
                            self.handle_refresh(res, &worker_tx);
                            self.spawn_revalidations(&reval_tx);
                        }
                    }
                }
                Some(msg) = reval_rx.recv() => {
                    self.handle_revalidation(msg, &worker_tx);
                    self.spawn_revalidations(&reval_tx);
                }
                Some(msg) = cleanup_rx.recv() => {
                    self.handle_cleanup_done(msg, &worktree_tx);
                }
                Some(msg) = worktree_rx.recv() => {
                    self.handle_worktree_scan(msg);
                }
                Some(msg) = branch_rx.recv() => {
                    self.handle_branch_update(msg, &refresh_tx);
                }
                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                    self.tick = self.tick.wrapping_add(1);
                    self.expire_status();
                    if self.client.is_some() && !self.refresh_in_flight && !self.shutting_down && tokio::time::Instant::now() >= self.next_poll {
                        self.spawn_refresh(&refresh_tx);
                    }
                    // Periodic worktree snapshot refresh (~5s) so the
                    // In Progress pane reflects on-disk reality
                    // without any draw-loop IO.
                    if self.tick.is_multiple_of(25) && self.repo.is_some() && !self.shutting_down {
                        self.spawn_worktree_scan(&worktree_tx, false);
                    }
                    // Clamp the unified running+queued selection.
                    let total = self.running_count() + self.queue.len();
                    self.worker_selected = if total == 0 {
                        0
                    } else {
                        self.worker_selected.min(total - 1)
                    };
                    self.clamp_scrolls();
                    // Also try to fill free slots from the queue.
                    self.spawn_revalidations(&reval_tx);
                }
            }
            if self.should_quit {
                // Only persist once repo-scoped storage exists: before
                // discovery the storage root is the global data dir,
                // and saving defaults there would clobber state.json.
                if self.repo.is_some() {
                    self.save_state();
                }
                break;
            }
            if self.shutting_down {
                let running = self
                    .workers
                    .iter()
                    .filter(|w| w.status.is_running())
                    .count();
                let deadline_exceeded = self
                    .shutdown_started_at
                    .map(|t| t.elapsed() >= SHUTDOWN_GRACE)
                    .unwrap_or(false);
                if self.force_quit || deadline_exceeded {
                    // Tree-kill every straggler by its tracked PID.
                    // Workers still listed as running in the saved
                    // registry are recovered (and suppressed) by the
                    // next startup, exactly like a crash.
                    for w in &self.workers {
                        if w.status.is_running()
                            && let Some(pid) = w.pid
                        {
                            kill_process_tree(pid).await;
                        }
                    }
                    if self.repo.is_some() {
                        self.save_state();
                    }
                    break;
                }
                if running == 0 && !self.cleanup_in_flight {
                    if self.repo.is_some() {
                        self.save_state();
                    }
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::backend::WorkerBackend;

    #[test]
    fn prep_progress_percent_and_recovery_label() {
        let mut p = PrepProgress::new(PrepStage::CheckingDeps);
        assert_eq!(p.percent(), 5);
        p.stage = PrepStage::DiscoveringRepo;
        assert_eq!(p.percent(), 25);
        p.stage = PrepStage::RecoveringWorktrees { done: 1, total: 4 };
        assert_eq!(p.percent(), 55);
        assert!(p.label().contains("1/4"), "{}", p.label());
        p.stage = PrepStage::RecoveringWorktrees { done: 0, total: 0 };
        assert_eq!(p.percent(), 70);
        p.stage = PrepStage::Ready;
        assert_eq!(p.percent(), 100);
    }

    fn test_worker(pr_number: u64, worktree_path: PathBuf) -> WorkerInfo {
        WorkerInfo {
            id: format!("w1-pr{pr_number}"),
            pr_number,
            source: DispatchSource::Auto,
            reasons: vec![],
            dispatch_reasons: vec![],
            dispatch_sha: "abc123".into(),
            started_at: Utc::now(),
            status: WorkerStatus::Running,
            worktree_path,
            log_path: PathBuf::from("/tmp/worker.log"),
            tail: Arc::new(std::sync::Mutex::new(vec![])),
            cancel: Arc::new(AtomicBool::new(false)),
            round_label: "r1".into(),
            backend: WorkerBackend::OpenCode,
            pid: Some(1234),
        }
    }

    fn test_queued(pr_number: u64) -> QueuedDispatch {
        QueuedDispatch {
            pr_number,
            source: DispatchSource::Auto,
            enqueued_at: Utc::now(),
            categories: "ci".into(),
        }
    }

    #[test]
    fn request_quit_immediate_when_idle() {
        let mut app = App::new(PathBuf::from("."));
        app.request_quit();
        assert!(app.should_quit);
        assert!(!app.shutting_down);
    }

    #[test]
    fn request_quit_cancels_workers_clears_queue_then_forces() {
        let mut app = App::new(PathBuf::from("."));
        app.workers
            .push(test_worker(42, PathBuf::from("/data/worktrees/pr42-x")));
        app.queue.push(QueuedDispatch {
            pr_number: 7,
            source: DispatchSource::Manual,
            enqueued_at: Utc::now(),
            categories: "ci".into(),
        });
        app.request_quit();
        assert!(app.shutting_down);
        assert!(!app.should_quit);
        assert!(app.queue.is_empty(), "queued work dropped, not counted");
        let w = &app.workers[0];
        assert!(w.cancel.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(w.status, WorkerStatus::Cancelling);
        assert!(!app.force_quit);
        app.request_quit();
        assert!(app.force_quit, "second quit forces immediate stop");
    }

    #[test]
    fn cleanup_candidates_exclude_running_and_deleting() {
        let mut app = App::new(PathBuf::from("."));
        app.repo = Some(RepoDiscovery {
            root: PathBuf::from("/repo"),
            remote_name: "origin".into(),
            remote_url: "https://github.com/me/repo.git".into(),
            repo: RepositoryId::new(
                "github.com".to_string(),
                "me".to_string(),
                "repo".to_string(),
            ),
        });
        let running = PathBuf::from("/data/worktrees/pr1-running");
        let deleting = PathBuf::from("/data/worktrees/pr2-deleting");
        let orphan = PathBuf::from("/data/worktrees/pr3-orphan");
        let missing = PathBuf::from("/data/worktrees/pr4-missing");
        let preparing = PathBuf::from("/data/worktrees/pr5-preparing");
        app.disk_worktrees = vec![running.clone(), deleting.clone(), orphan.clone()];
        app.registered_missing = vec![missing.clone()];
        app.pending_deletes.insert(deleting.clone());
        let mut prep = test_worker(5, preparing.clone());
        prep.status = WorkerStatus::PreparingWorktree;
        app.workers.push(test_worker(1, running.clone()));
        app.workers.push(prep);

        let rows = app.worktree_rows();
        // Running overlay wins even for a worktree with no disk entry yet.
        assert!(
            rows.iter().any(|r| r.path == preparing
                && matches!(r.kind, WorktreeKind::Running { pr_number: 5, .. }))
        );
        assert!(
            rows.iter().any(|r| r.path == running
                && matches!(r.kind, WorktreeKind::Running { pr_number: 1, .. }))
        );
        assert!(
            rows.iter()
                .any(|r| r.path == deleting && r.kind == WorktreeKind::Deleting)
        );

        let cands = app.cleanup_candidates();
        assert_eq!(cands, vec![orphan, missing]);
    }

    fn app_with_repo(host: &str) -> (App, tempfile::TempDir) {
        let (mut app, dir) = test_app();
        app.repo = Some(RepoDiscovery {
            root: PathBuf::from("/repo"),
            remote_name: "origin".into(),
            remote_url: format!("https://{host}/me/repo.git"),
            repo: RepositoryId::new(host, "me", "repo"),
        });
        (app, dir)
    }

    #[test]
    fn scan_roots_cover_legacy_for_github_com_only() {
        // Path computation only (legacy_for_repo reads data_root);
        // no filesystem access happens here.
        let (app, _dir) = app_with_repo("github.com");
        let roots = app.worktree_scan_roots();
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0], app.storage.worktrees_dir());
        assert!(
            roots[1].ends_with(
                Path::new("github.com")
                    .join("me")
                    .join("repo")
                    .join("worktrees")
            )
        );

        let (ghes_app, _ghes_dir) = app_with_repo("git.corp.example");
        assert_eq!(ghes_app.worktree_scan_roots().len(), 1);
    }

    #[test]
    fn legacy_root_orphans_are_cleanup_candidates() {
        let (mut app, _dir) = app_with_repo("github.com");
        let roots = app.worktree_scan_roots();
        let legacy_orphan = roots[1].join("w9-pr3-111");
        let legacy_running = roots[1].join("w8-pr4-222");
        app.disk_worktrees = vec![legacy_orphan.clone(), legacy_running.clone()];
        app.workers.push(test_worker(4, legacy_running.clone()));

        let rows = app.worktree_rows();
        assert!(
            rows.iter()
                .any(|r| r.path == legacy_orphan && r.kind == WorktreeKind::Orphan)
        );
        assert!(rows.iter().any(|r| r.path == legacy_running
            && matches!(r.kind, WorktreeKind::Running { pr_number: 4, .. })));
        assert_eq!(app.cleanup_candidates(), vec![legacy_orphan]);
    }

    #[test]
    fn scan_disk_roots_merges_roots_and_skips_missing_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("primary");
        let legacy = dir.path().join("legacy");
        std::fs::create_dir_all(primary.join("w1")).unwrap();
        std::fs::create_dir_all(legacy.join("w2")).unwrap();
        std::fs::write(primary.join("a-file"), "x").unwrap();

        let (disk, legacy_error) =
            App::scan_disk_roots(&[primary.clone(), legacy.clone()]).unwrap();
        assert_eq!(legacy_error, None);
        assert!(disk.contains(&primary.join("w1")));
        assert!(disk.contains(&legacy.join("w2")));
        assert!(!disk.contains(&primary.join("a-file")));

        // Missing legacy root (post-migration normal state): empty, no warning.
        let missing = dir.path().join("gone");
        let (disk, legacy_error) = App::scan_disk_roots(&[primary.clone(), missing]).unwrap();
        assert_eq!(legacy_error, None);
        assert_eq!(disk, vec![primary.join("w1")]);
    }

    #[test]
    fn scan_disk_roots_primary_error_fails_but_legacy_error_only_warns() {
        let dir = tempfile::tempdir().unwrap();
        let primary_file = dir.path().join("primary-file");
        std::fs::write(&primary_file, "not a dir").unwrap();
        let primary = dir.path().join("primary");
        std::fs::create_dir_all(primary.join("w1")).unwrap();
        let legacy_file = dir.path().join("legacy-file");
        std::fs::write(&legacy_file, "not a dir").unwrap();

        // Primary root unreadable → whole scan fails (pre-#19 behavior).
        assert!(App::scan_disk_roots(&[primary_file, legacy_file.clone()]).is_err());

        // Legacy root unreadable → primary results kept, warning returned.
        let (disk, legacy_error) =
            App::scan_disk_roots(&[primary.clone(), legacy_file.clone()]).unwrap();
        assert_eq!(disk, vec![primary.join("w1")]);
        let warning = legacy_error.expect("legacy error should surface as a warning");
        assert!(
            warning.contains(&legacy_file.display().to_string()),
            "warning should name the legacy root: {warning}"
        );
    }

    #[tokio::test]
    async fn dispatched_leaf_is_wid_plus_stamp_without_duplicated_pr() {
        use crate::domain::test_support::base_pr;
        let (mut app, _dir) = test_app();
        // Hermetic: start_worker spawns a worker task; keep it on
        // FakeRunner like the backend-snapshot test below.
        app.runner = Arc::new(crate::command::fake::FakeRunner::new());
        let pr = base_pr();
        let ev = evaluate(&pr, "me");
        let (worker_tx, _worker_rx) = mpsc::unbounded_channel();
        app.start_worker(pr, ev, DispatchSource::Manual, &worker_tx);
        let leaf = app.workers[0]
            .worktree_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        // wid is w1-pr42 (first dispatch in a fresh App); the leaf
        // must be `{wid}-{stamp}`, not `pr42-{wid}-{stamp}`.
        assert!(
            leaf.starts_with("w1-pr42-") && !leaf.starts_with("pr42-"),
            "unexpected leaf {leaf}"
        );
        let stamp = leaf.rsplit('-').next().unwrap();
        assert!(
            !stamp.is_empty() && stamp.bytes().all(|b| b.is_ascii_digit()),
            "leaf {leaf} should end in a unix timestamp"
        );
    }

    #[tokio::test]
    async fn ctrl_c_requests_quit_even_while_searching() {
        let mut app = App::new(PathBuf::from("."));
        app.search_active = true;
        let (reval_tx, _reval_rx) = mpsc::unbounded_channel();
        let (refresh_tx, _refresh_rx) = mpsc::unbounded_channel();
        let (prep_tx, _prep_rx) = mpsc::unbounded_channel();
        let (cleanup_tx, _cleanup_rx) = mpsc::unbounded_channel();
        let (worktree_tx, _worktree_rx) = mpsc::unbounded_channel();
        let (branch_tx, _branch_rx) = mpsc::unbounded_channel();
        let key = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        app.handle_key(
            key,
            &reval_tx,
            &refresh_tx,
            &prep_tx,
            &cleanup_tx,
            &worktree_tx,
            &branch_tx,
        )
        .await;
        assert!(app.should_quit, "Ctrl+C must quit even mid-search");
        assert!(
            app.search_active,
            "quit takes precedence without toggling search"
        );
    }

    fn test_app() -> (App, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(PathBuf::from("."));
        // Toggle/adjust paths persist via save_state; keep tests off
        // the real %LOCALAPPDATA%\Prloom state file.
        app.storage = Storage::new(dir.path().to_path_buf());
        (app, dir)
    }

    async fn press_key(app: &mut App, code: KeyCode) {
        let (reval_tx, _reval_rx) = mpsc::unbounded_channel();
        let (refresh_tx, _refresh_rx) = mpsc::unbounded_channel();
        let (prep_tx, _prep_rx) = mpsc::unbounded_channel();
        let (cleanup_tx, _cleanup_rx) = mpsc::unbounded_channel();
        let (worktree_tx, _worktree_rx) = mpsc::unbounded_channel();
        let (branch_tx, _branch_rx) = mpsc::unbounded_channel();
        app.handle_key(
            KeyEvent::new(code, KeyModifiers::NONE),
            &reval_tx,
            &refresh_tx,
            &prep_tx,
            &cleanup_tx,
            &worktree_tx,
            &branch_tx,
        )
        .await;
    }

    #[test]
    fn unknown_check_state_logged_once_per_distinct_raw_value() {
        use crate::domain::test_support::*;
        let (mut app, _dir) = test_app();
        let mut pr = base_pr();
        pr.checks.push(check_raw(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Unknown,
            Some("FUTURE_X"),
        ));
        pr.checks.push(check_raw(
            "ci2",
            "aaa111",
            CheckStatus::Unknown,
            Conclusion::Unknown,
            Some("FUTURE_X"),
        ));
        pr.checks.push(check_raw(
            "ci3",
            "aaa111",
            CheckStatus::Unknown,
            Conclusion::Unknown,
            Some("PAUSED_NEW"),
        ));
        // Recognised checks never log.
        pr.checks.push(check(
            "ok",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Success,
        ));
        app.note_unknown_check_states(&pr);
        app.note_unknown_check_states(&pr);
        let warnings: Vec<_> = app
            .logs
            .iter()
            .filter(|e| e.message.contains("unrecognised CI check state"))
            .collect();
        assert_eq!(
            warnings.len(),
            2,
            "one per distinct raw value: {:?}",
            app.logs
        );
        assert!(
            warnings[0].message.contains("FUTURE_X"),
            "{}",
            warnings[0].message
        );
        assert!(
            warnings[1].message.contains("PAUSED_NEW"),
            "{}",
            warnings[1].message
        );
        assert_eq!(warnings[0].pr, Some(pr.number));
        // A different PR with an already-seen value does not re-log.
        let mut pr2 = base_pr();
        pr2.number = 43;
        pr2.checks.push(check_raw(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Unknown,
            Some("FUTURE_X"),
        ));
        app.note_unknown_check_states(&pr2);
        assert_eq!(
            app.logs
                .iter()
                .filter(|e| e.message.contains("unrecognised CI check state"))
                .count(),
            2
        );
    }

    #[test]
    fn waiting_filter_includes_unusual_terminal_prs() {
        use crate::domain::test_support::*;
        let (mut app, _dir) = test_app();
        let mut pr = base_pr();
        pr.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Cancelled,
        ));
        assert!(app.filter_matches(Filter::Waiting, &pr));
        let mut clean = base_pr();
        clean.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Success,
        ));
        assert!(!app.filter_matches(Filter::Waiting, &clean));
        // ACTION_REQUIRED (#20 finding 3, decided in #18): a worker
        // cannot approve an environment gate, so it waits — in the
        // Waiting filter, never Needs Attention.
        let mut gated = base_pr();
        gated.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::ActionRequired,
        ));
        app.evaluations.insert(gated.number, evaluate(&gated, "me"));
        assert!(app.filter_matches(Filter::Waiting, &gated));
        assert!(!app.filter_matches(Filter::NeedsAttention, &gated));
    }

    #[test]
    fn exhausted_filter_matches_phase_exhausted_only() {
        use crate::domain::test_support::*;
        let (mut app, _dir) = test_app();
        let pr = base_pr();
        // No tracker: never matches.
        assert!(!app.filter_matches(Filter::Exhausted, &pr));
        // Matches: tracker in Phase::Exhausted (existing helper).
        app.trackers.insert(42, exhausted_tracker(42));
        assert!(app.filter_matches(Filter::Exhausted, &pr));
        // Does not match: every other phase — including an Active
        // tracker merely at the round limit (phase-only predicate,
        // #46 Q1: never derived from counters).
        for phase in [
            Phase::Active,
            Phase::Settling,
            Phase::WaitingReReview,
            Phase::WaitingMerge,
            Phase::Merged,
            Phase::Closed,
        ] {
            let mut t = exhausted_tracker(42);
            t.phase = phase;
            app.trackers.insert(42, t);
            assert!(
                !app.filter_matches(Filter::Exhausted, &pr),
                "{phase:?} must not match Exhausted"
            );
        }
        // Does not match after reset_rounds(): Exhausted -> Active (#15).
        let mut t = exhausted_tracker(42);
        t.reset_rounds();
        assert_eq!(t.phase, Phase::Active);
        app.trackers.insert(42, t);
        assert!(!app.filter_matches(Filter::Exhausted, &pr));
        // Phase-only (#46 Q2/Q5): a non-actionable, details-degraded
        // PR whose tracker is Exhausted still matches.
        app.trackers.insert(42, exhausted_tracker(42));
        let mut degraded = base_pr();
        degraded.details_ok = false;
        degraded.is_draft = true;
        app.evaluations.insert(42, evaluate(&degraded, "me"));
        assert!(app.filter_matches(Filter::Exhausted, &degraded));
        // Overlaps are intended: exhausted + CI-failed actionable is
        // also Needs Attention / CI Failed.
        let mut failed = base_pr();
        failed.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Failure,
        ));
        app.evaluations.insert(42, evaluate(&failed, "me"));
        assert!(app.filter_matches(Filter::Exhausted, &failed));
        assert!(app.filter_matches(Filter::NeedsAttention, &failed));
        assert!(app.filter_matches(Filter::CiFailed, &failed));
        // Exhausted + pending is also Waiting.
        let mut pending = base_pr();
        pending.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::InProgress,
            Conclusion::Unknown,
        ));
        app.evaluations.insert(42, evaluate(&pending, "me"));
        assert!(app.filter_matches(Filter::Exhausted, &pending));
        assert!(app.filter_matches(Filter::Waiting, &pending));
        assert!(!app.filter_matches(Filter::NeedsAttention, &pending));
    }

    #[test]
    fn unusual_ci_filter_matches_current_head_unusual_terminal_only() {
        use crate::domain::test_support::*;
        fn pr_with(checks: Vec<Check>) -> PullRequestSnapshot {
            let mut pr = base_pr();
            pr.checks = checks;
            pr
        }
        fn unusual(app: &mut App, pr: &PullRequestSnapshot) -> bool {
            app.trackers.remove(&pr.number);
            app.evaluations.insert(pr.number, evaluate(pr, "me"));
            app.filter_matches(Filter::UnusualCi, pr)
        }
        let (mut app, _dir) = test_app();
        // Matches: current-head ACTION_REQUIRED / CANCELLED / STALE,
        // a completed check with unknown/missing conclusion, and an
        // unknown status (raw state preserved).
        for conclusion in [
            Conclusion::ActionRequired,
            Conclusion::Cancelled,
            Conclusion::Stale,
            Conclusion::Unknown,
        ] {
            let pr = pr_with(vec![check(
                "ci",
                "aaa111",
                CheckStatus::Completed,
                conclusion,
            )]);
            assert!(unusual(&mut app, &pr), "{conclusion:?} must match");
        }
        let unknown_status = pr_with(vec![check_raw(
            "ci",
            "aaa111",
            CheckStatus::Unknown,
            Conclusion::Unknown,
            Some("FUTURE_STATE"),
        )]);
        assert!(unusual(&mut app, &unknown_status));
        // Does not match: passing and failing conclusions.
        for conclusion in [
            Conclusion::Success,
            Conclusion::Skipped,
            Conclusion::Neutral,
            Conclusion::Failure,
            Conclusion::TimedOut,
            Conclusion::StartupFailure,
        ] {
            let pr = pr_with(vec![check(
                "ci",
                "aaa111",
                CheckStatus::Completed,
                conclusion,
            )]);
            assert!(!unusual(&mut app, &pr), "{conclusion:?} must not match");
        }
        // Does not match: pending (Pending dominates classification,
        // even with an unknown conclusion), old-SHA unusual, empty.
        for status in [CheckStatus::InProgress, CheckStatus::Queued] {
            let pr = pr_with(vec![check("ci", "aaa111", status, Conclusion::Unknown)]);
            assert!(!unusual(&mut app, &pr), "{status:?} must not match");
        }
        let old_sha = pr_with(vec![check(
            "ci",
            "old999",
            CheckStatus::Completed,
            Conclusion::Cancelled,
        )]);
        assert!(!unusual(&mut app, &old_sha));
        assert!(!unusual(&mut app, &base_pr()));
        // Overlaps are intended: failing+unusual is in CI Failed too.
        let both = pr_with(vec![
            check("a", "aaa111", CheckStatus::Completed, Conclusion::Failure),
            check("b", "aaa111", CheckStatus::Completed, Conclusion::Cancelled),
        ]);
        app.evaluations.insert(both.number, evaluate(&both, "me"));
        assert!(app.filter_matches(Filter::UnusualCi, &both));
        assert!(app.filter_matches(Filter::CiFailed, &both));
        assert!(app.filter_matches(Filter::NeedsAttention, &both));
        // Pending+unusual is in Unusual CI and Waiting.
        let pending = pr_with(vec![
            check("a", "aaa111", CheckStatus::InProgress, Conclusion::Unknown),
            check("b", "aaa111", CheckStatus::Completed, Conclusion::Stale),
        ]);
        app.evaluations
            .insert(pending.number, evaluate(&pending, "me"));
        assert!(app.filter_matches(Filter::UnusualCi, &pending));
        assert!(app.filter_matches(Filter::Waiting, &pending));
        // Unusual-only: Waiting, never Needs Attention / CI Failed /
        // Ready to Merge.
        let only = pr_with(vec![check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::ActionRequired,
        )]);
        app.evaluations.insert(only.number, evaluate(&only, "me"));
        assert!(app.filter_matches(Filter::UnusualCi, &only));
        assert!(app.filter_matches(Filter::Waiting, &only));
        assert!(!app.filter_matches(Filter::NeedsAttention, &only));
        assert!(!app.filter_matches(Filter::CiFailed, &only));
        assert!(!app.filter_matches(Filter::ReadyToMerge, &only));
        // Drafts / degraded rows are not excluded.
        let mut degraded = only.clone();
        degraded.is_draft = true;
        degraded.details_ok = false;
        assert!(unusual(&mut app, &degraded));
    }

    #[test]
    fn changes_requested_filter_is_current_head_only() {
        use crate::domain::test_support::*;
        let (app, _dir) = test_app();
        // Current-head CHANGES_REQUESTED matches.
        let mut current = base_pr();
        current.review_decision = ReviewDecision::ChangesRequested;
        current
            .reviews
            .push(review("rev", "CHANGES_REQUESTED", "aaa111"));
        assert!(app.filter_matches(Filter::ChangesRequested, &current));
        // Old-SHA request-changes is carry-over, not current.
        let mut old = base_pr();
        old.review_decision = ReviewDecision::ChangesRequested;
        old.reviews
            .push(review("rev", "CHANGES_REQUESTED", "old999"));
        assert!(!app.filter_matches(Filter::ChangesRequested, &old));
        // An unresolved thread alone does not qualify.
        let mut threaded = base_pr();
        threaded.threads.push(thread("t1", "other", Some("aaa111")));
        assert!(!app.filter_matches(Filter::ChangesRequested, &threaded));
        // ReviewRequired does not qualify.
        let mut required = base_pr();
        required.review_decision = ReviewDecision::ReviewRequired;
        assert!(!app.filter_matches(Filter::ChangesRequested, &required));
    }

    #[test]
    fn conflicted_filter_matches_former_conflict_set() {
        use crate::domain::test_support::*;
        let (mut app, _dir) = test_app();
        let mut conflicting = base_pr();
        conflicting.mergeable = Mergeable::Conflicting;
        app.evaluations
            .insert(conflicting.number, evaluate(&conflicting, "me"));
        assert!(app.filter_matches(Filter::Conflicted, &conflicting));
        let clean = base_pr();
        app.evaluations.insert(clean.number, evaluate(&clean, "me"));
        assert!(!app.filter_matches(Filter::Conflicted, &clean));
        assert!(app.filter_matches(Filter::AllPRs, &clean));
    }

    #[test]
    fn ready_for_review_filter_excludes_drafts_and_actionable() {
        use crate::domain::test_support::*;
        fn ready(app: &App, pr: &PullRequestSnapshot) -> bool {
            app.filter_matches(Filter::ReadyForReview, pr)
        }
        let (mut app, _dir) = test_app();
        let mut check_case = |pr: &PullRequestSnapshot| {
            app.trackers.remove(&pr.number);
            app.evaluations.insert(pr.number, evaluate(pr, "me"));
            ready(&app, pr)
        };
        // Non-draft, non-actionable ReviewRequired matches.
        let mut required = base_pr();
        required.review_decision = ReviewDecision::ReviewRequired;
        assert!(check_case(&required));
        // A draft is not ready for review.
        let mut draft = base_pr();
        draft.is_draft = true;
        draft.review_decision = ReviewDecision::ReviewRequired;
        assert!(!check_case(&draft));
        // Carry-over onto a fresh head awaits re-review.
        let mut carry = base_pr();
        carry.review_decision = ReviewDecision::ChangesRequested;
        carry
            .reviews
            .push(review("rev", "CHANGES_REQUESTED", "old999"));
        assert!(check_case(&carry));
        // Carry-over whose new head then failed CI is actionable, not ready.
        let mut failed_carry = carry.clone();
        failed_carry.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Failure,
        ));
        assert!(!check_case(&failed_carry));
        assert!(app.filter_matches(Filter::NeedsAttention, &failed_carry));
        // WaitingReReview tracker phase matches on its own.
        let waiting = base_pr();
        app.evaluations
            .insert(waiting.number, evaluate(&waiting, "me"));
        let mut t = TrackerState::new(waiting.number);
        t.phase = Phase::WaitingReReview;
        app.trackers.insert(waiting.number, t);
        assert!(ready(&app, &waiting));
    }

    #[test]
    fn ready_to_merge_filter_each_blocker_excludes() {
        use crate::domain::test_support::*;
        fn clean_pr() -> PullRequestSnapshot {
            let mut pr = base_pr();
            pr.checks.push(check(
                "ci",
                "aaa111",
                CheckStatus::Completed,
                Conclusion::Success,
            ));
            pr
        }
        fn blocked(app: &mut App, pr: &PullRequestSnapshot, why: &str) {
            app.trackers.remove(&pr.number);
            app.evaluations.insert(pr.number, evaluate(pr, "me"));
            assert!(
                !app.filter_matches(Filter::ReadyToMerge, pr),
                "{why} must exclude from Ready to Merge"
            );
        }
        let (mut app, _dir) = test_app();
        // Clean, no review decision: matches ("Approved or None" bar).
        let clean = clean_pr();
        app.evaluations.insert(clean.number, evaluate(&clean, "me"));
        assert!(app.filter_matches(Filter::ReadyToMerge, &clean));
        let mut approved = clean_pr();
        approved.review_decision = ReviewDecision::Approved;
        app.evaluations
            .insert(approved.number, evaluate(&approved, "me"));
        assert!(app.filter_matches(Filter::ReadyToMerge, &approved));
        // WaitingMerge is allowed: settled, simply awaiting a human merge.
        let mut waiting_merge = TrackerState::new(clean.number);
        waiting_merge.phase = Phase::WaitingMerge;
        app.trackers.insert(clean.number, waiting_merge);
        assert!(app.filter_matches(Filter::ReadyToMerge, &clean));
        app.trackers.clear();

        for why in [
            "draft",
            "conflicting",
            "unknown mergeable",
            "pending check",
            "failing check",
            "unusual-terminal check",
            "unresolved thread",
            "current-head changes-requested",
            "old-SHA carry-over",
            "ReviewRequired",
            "details unavailable",
        ] {
            let mut pr = clean_pr();
            match why {
                "draft" => pr.is_draft = true,
                "conflicting" => pr.mergeable = Mergeable::Conflicting,
                "unknown mergeable" => pr.mergeable = Mergeable::Unknown,
                "pending check" => {
                    pr.checks = vec![check(
                        "ci",
                        "aaa111",
                        CheckStatus::InProgress,
                        Conclusion::Unknown,
                    )]
                }
                "failing check" => {
                    pr.checks = vec![check(
                        "ci",
                        "aaa111",
                        CheckStatus::Completed,
                        Conclusion::Failure,
                    )]
                }
                "unusual-terminal check" => {
                    pr.checks = vec![check(
                        "ci",
                        "aaa111",
                        CheckStatus::Completed,
                        Conclusion::Cancelled,
                    )]
                }
                "unresolved thread" => pr.threads.push(thread("t1", "other", Some("aaa111"))),
                "current-head changes-requested" => {
                    pr.review_decision = ReviewDecision::ChangesRequested;
                    pr.reviews
                        .push(review("rev", "CHANGES_REQUESTED", "aaa111"));
                }
                "old-SHA carry-over" => {
                    pr.review_decision = ReviewDecision::ChangesRequested;
                    pr.reviews
                        .push(review("rev", "CHANGES_REQUESTED", "old999"));
                }
                "ReviewRequired" => pr.review_decision = ReviewDecision::ReviewRequired,
                "details unavailable" => pr.details_ok = false,
                _ => unreachable!(),
            }
            blocked(&mut app, &pr, why);
        }
        // Settling tracker excludes.
        let settling = clean_pr();
        app.evaluations
            .insert(settling.number, evaluate(&settling, "me"));
        let mut t = TrackerState::new(settling.number);
        t.phase = Phase::Settling;
        app.trackers.insert(settling.number, t);
        assert!(!app.filter_matches(Filter::ReadyToMerge, &settling));
    }

    #[tokio::test]
    async fn dashboard_filter_keys_single_select_and_removed_keys_fall_through() {
        let (mut app, _dir) = test_app();
        for (key, expected) in [
            ('n', Filter::NeedsAttention),
            ('h', Filter::ChangesRequested),
            ('i', Filter::CiFailed),
            ('t', Filter::UnusualCi),
            ('c', Filter::Conflicted),
            ('w', Filter::Waiting),
            ('v', Filter::ReadyForReview),
            ('m', Filter::ReadyToMerge),
            ('e', Filter::Exhausted),
        ] {
            app.selected = 5;
            app.detail_scroll = 7;
            press_key(&mut app, KeyCode::Char(key)).await;
            assert_eq!(app.active_filter, expected, "key `{key}` selects its chip");
            assert_eq!(app.selected, 0, "key `{key}` resets selection");
            assert_eq!(app.detail_scroll, 0, "key `{key}` resets detail scroll");
            // Re-selecting the active chip returns to All PRs.
            app.selected = 5;
            app.detail_scroll = 7;
            press_key(&mut app, KeyCode::Char(key)).await;
            assert_eq!(
                app.active_filter,
                Filter::AllPRs,
                "re-press `{key}` -> All PRs"
            );
            assert_eq!(app.selected, 0);
            assert_eq!(app.detail_scroll, 0);
        }
        // Space returns to All PRs from any chip.
        press_key(&mut app, KeyCode::Char('n')).await;
        assert_eq!(app.active_filter, Filter::NeedsAttention);
        press_key(&mut app, KeyCode::Char(' ')).await;
        assert_eq!(app.active_filter, Filter::AllPRs);
        // Space also returns to All PRs from Unusual CI.
        press_key(&mut app, KeyCode::Char('t')).await;
        assert_eq!(app.active_filter, Filter::UnusualCi);
        press_key(&mut app, KeyCode::Char(' ')).await;
        assert_eq!(app.active_filter, Filter::AllPRs);
        // Space also returns to All PRs from Exhausted (#46).
        press_key(&mut app, KeyCode::Char('e')).await;
        assert_eq!(app.active_filter, Filter::Exhausted);
        press_key(&mut app, KeyCode::Char(' ')).await;
        assert_eq!(app.active_filter, Filter::AllPRs);
        // Removed Dashboard keys p/d/g: no-action status, filter unchanged.
        press_key(&mut app, KeyCode::Char('i')).await;
        for removed in ['p', 'd', 'g'] {
            press_key(&mut app, KeyCode::Char(removed)).await;
            assert_eq!(
                app.active_filter,
                Filter::CiFailed,
                "`{removed}` must not filter"
            );
            let expected_status =
                format!("key `{removed}` has no action on Dashboard — press ? for help");
            assert_eq!(
                app.status_message.as_deref(),
                Some(expected_status.as_str())
            );
        }
        // Logs-tab `p` is a different handler and is unchanged.
        use crate::domain::test_support::base_pr;
        let pr = base_pr();
        app.evaluations.insert(pr.number, evaluate(&pr, "me"));
        app.prs = vec![pr];
        app.active_filter = Filter::AllPRs;
        app.tab = Tab::Logs;
        press_key(&mut app, KeyCode::Char('p')).await;
        assert_eq!(app.log_filter_pr, Some(42));
    }

    #[tokio::test]
    async fn search_composes_with_filter_and_letters_are_text_in_search() {
        use crate::domain::test_support::base_pr;
        let (mut app, _dir) = test_app();
        let mut a = base_pr();
        a.title = "Fix the thing".into();
        let mut b = base_pr();
        b.number = 43;
        b.title = "Other work".into();
        b.head_ref = "other-branch".into();
        for pr in [&a, &b] {
            app.evaluations.insert(pr.number, evaluate(pr, "me"));
        }
        app.prs = vec![a, b];
        app.active_filter = Filter::ReadyToMerge;
        app.search = "fix".into();
        let shown: Vec<u64> = app.filtered_prs().iter().map(|p| p.number).collect();
        assert_eq!(shown, vec![42], "search narrows within the active filter");
        // In search mode letters are query text, not filter keys.
        press_key(&mut app, KeyCode::Char('/')).await;
        assert!(app.search_active);
        press_key(&mut app, KeyCode::Char('n')).await;
        assert_eq!(app.search, "fixn");
        assert_eq!(app.active_filter, Filter::ReadyToMerge);
        // `t` (Unusual CI) is likewise query text in search mode.
        press_key(&mut app, KeyCode::Char('t')).await;
        assert_eq!(app.search, "fixnt");
        assert_eq!(app.active_filter, Filter::ReadyToMerge);
        // `e` (Exhausted, #46) is likewise query text in search mode.
        press_key(&mut app, KeyCode::Char('e')).await;
        assert_eq!(app.search, "fixnte");
        assert_eq!(app.active_filter, Filter::ReadyToMerge);
    }

    #[tokio::test]
    async fn dashboard_a_and_uppercase_a_toggle_auto_with_transition_status() {
        let (mut app, _dir) = test_app();
        assert!(!app.settings.auto_resolve_enabled);
        press_key(&mut app, KeyCode::Char('a')).await;
        assert!(
            app.settings.auto_resolve_enabled,
            "lowercase a must toggle on Dashboard"
        );
        assert_eq!(
            app.status_message.as_deref(),
            Some("AUTO: OFF → ON — automatic dispatch resumed")
        );
        press_key(&mut app, KeyCode::Char('A')).await;
        assert!(!app.settings.auto_resolve_enabled);
        assert_eq!(
            app.status_message.as_deref(),
            Some("AUTO: ON → OFF — manual only (r still works)")
        );
    }

    #[tokio::test]
    async fn settings_backend_row_cycles_wraps_and_preserves_budgets() {
        let (mut app, _dir) = test_app();
        app.tab = Tab::Settings;
        app.settings_selected = 9;
        let mut t = TrackerState::new(42);
        t.auto_rounds_used = 2;
        t.manual_extra_rounds = 1;
        t.suppress_signature = true;
        t.last_signature = Some("abc|ci:x".into());
        app.trackers.insert(42, t);
        press_key(&mut app, KeyCode::Right).await;
        assert_eq!(app.settings.worker_backend, WorkerBackend::ClaudeCode);
        press_key(&mut app, KeyCode::Right).await;
        assert_eq!(app.settings.worker_backend, WorkerBackend::Codex);
        press_key(&mut app, KeyCode::Right).await;
        assert_eq!(app.settings.worker_backend, WorkerBackend::Copilot);
        press_key(&mut app, KeyCode::Right).await;
        assert_eq!(
            app.settings.worker_backend,
            WorkerBackend::OpenCode,
            "cycling wraps past the last backend"
        );
        press_key(&mut app, KeyCode::Left).await;
        assert_eq!(
            app.settings.worker_backend,
            WorkerBackend::Copilot,
            "left wraps below the first backend"
        );
        // Selection clamp knows row 9 exists and stops there.
        press_key(&mut app, KeyCode::Down).await;
        assert_eq!(app.settings_selected, 9);
        // Backend changes never reset budgets or dedup suppression.
        let t = &app.trackers[&42];
        assert_eq!(t.auto_rounds_used, 2);
        assert_eq!(t.manual_extra_rounds, 1);
        assert!(t.suppress_signature);
        assert_eq!(t.last_signature.as_deref(), Some("abc|ci:x"));
    }

    #[test]
    fn auto_resolve_eligible_any_match_reuses_filter_predicates() {
        use crate::domain::test_support::*;
        let (mut app, _dir) = test_app();
        app.me = Some("me".into());
        let mut failed = base_pr();
        failed.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Failure,
        ));
        let mut changes = base_pr();
        changes.review_decision = ReviewDecision::ChangesRequested;
        changes
            .reviews
            .push(review("rev", "CHANGES_REQUESTED", "aaa111"));
        let mut conflicted = base_pr();
        conflicted.mergeable = Mergeable::Conflicting;
        let mut threaded = base_pr();
        threaded.threads.push(thread("t1", "other", Some("aaa111")));
        let mut unusual = base_pr();
        unusual.checks.push(check(
            "gate",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::ActionRequired,
        ));
        let eligible = |app: &mut App, pr: &PullRequestSnapshot| {
            app.evaluations.insert(pr.number, evaluate(pr, "me"));
            app.auto_resolve_eligible(pr)
        };
        // CI Failed only: the CI PR matches; review/conflict/thread
        // PRs wait (a lone thread is covered by no specific kind).
        app.settings.auto_resolve_categories = vec![AutoResolveKind::CiFailed];
        assert!(eligible(&mut app, &failed));
        assert!(!eligible(&mut app, &changes));
        assert!(!eligible(&mut app, &conflicted));
        assert!(!eligible(&mut app, &threaded));
        assert!(!eligible(&mut app, &unusual));
        // Any-match union: CI + Conflicted admits both, still not CR.
        app.settings.auto_resolve_categories =
            vec![AutoResolveKind::CiFailed, AutoResolveKind::Conflicted];
        assert!(eligible(&mut app, &failed));
        assert!(eligible(&mut app, &conflicted));
        assert!(!eligible(&mut app, &changes));
        // Needs Attention (the default) admits every actionable PR,
        // including the thread-only one — but never unusual-only.
        app.settings.auto_resolve_categories = vec![AutoResolveKind::NeedsAttention];
        for pr in [&failed, &changes, &conflicted, &threaded] {
            assert!(eligible(&mut app, pr), "NA must admit actionable PRs");
        }
        assert!(!eligible(&mut app, &unusual));
        // Empty scope admits nothing, whatever the view state is.
        app.settings.auto_resolve_categories = vec![];
        app.active_filter = Filter::Waiting;
        app.search = "zzz-no-match".into();
        assert!(!eligible(&mut app, &failed));
        // ...and a matching scope still admits under a non-matching
        // chip/search: the view never narrows or widens the scope.
        app.settings.auto_resolve_categories = vec![AutoResolveKind::CiFailed];
        assert!(eligible(&mut app, &failed));
    }

    #[tokio::test]
    async fn settings_scope_rows_toggle_preserve_state_and_persist() {
        let (mut app, _dir) = test_app();
        app.tab = Tab::Settings;
        let mut t = TrackerState::new(42);
        t.auto_rounds_used = 2;
        t.manual_extra_rounds = 1;
        t.suppress_signature = true;
        t.last_signature = Some("abc|ci:x".into());
        t.episode = 2;
        app.trackers.insert(42, t);
        // Row 2 = CI Failed (rows: 0 master, 1 NA, 2 CI, 3 CR, 4 Conf).
        app.settings_selected = 2;
        press_key(&mut app, KeyCode::Right).await;
        assert!(
            !app.settings
                .auto_resolve_includes(AutoResolveKind::CiFailed),
            "right arrow flips the kind off"
        );
        assert_eq!(
            app.status_message.as_deref(),
            Some("AUTO scope → Needs Attention (all actionable)")
        );
        // Enter flips it back on (bool row, direction ignored).
        press_key(&mut app, KeyCode::Enter).await;
        assert!(
            app.settings
                .auto_resolve_includes(AutoResolveKind::CiFailed)
        );
        // Toggling kinds never resets budgets/dedup/episode state.
        let t = &app.trackers[&42];
        assert_eq!(t.auto_rounds_used, 2);
        assert_eq!(t.manual_extra_rounds, 1);
        assert!(t.suppress_signature);
        assert_eq!(t.last_signature.as_deref(), Some("abc|ci:x"));
        assert_eq!(t.episode, 2);
        // Persisted immediately: a reload sees the flipped-off kind.
        press_key(&mut app, KeyCode::Left).await;
        let loaded = app.storage.load().expect("state must reload");
        assert!(
            !loaded
                .settings
                .auto_resolve_includes(AutoResolveKind::CiFailed),
            "kind toggle must persist to state.json"
        );
        assert!(
            loaded
                .settings
                .auto_resolve_includes(AutoResolveKind::NeedsAttention)
        );
    }

    #[tokio::test]
    async fn manual_r_queues_pr_outside_auto_scope() {
        use crate::domain::test_support::*;
        let (mut app, _dir) = test_app();
        app.settings.auto_resolve_categories = vec![AutoResolveKind::CiFailed];
        let mut pr = base_pr();
        pr.review_decision = ReviewDecision::ChangesRequested;
        pr.reviews
            .push(review("rev", "CHANGES_REQUESTED", "aaa111"));
        app.me = Some("me".into());
        app.last_refresh = Some(app.now());
        app.evaluations.insert(pr.number, evaluate(&pr, "me"));
        assert!(
            !app.auto_resolve_eligible(&pr),
            "precondition: out of scope"
        );
        app.client = Some(Arc::new(GithubClient::new(
            Arc::new(crate::command::fake::FakeRunner::new()),
            RepositoryId::new("github.com", "me", "repo"),
        )));
        app.prs = vec![pr];
        press_key(&mut app, KeyCode::Char('r')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("PR #42 queued (manual) — revalidating…"),
            "manual r must ignore the category scope (#43)"
        );
        assert_eq!(app.revalidating, 1);
    }

    #[test]
    fn queued_auto_worker_drops_uncounted_when_scope_narrows() {
        use crate::domain::test_support::*;
        let (mut app, _dir) = test_app();
        app.me = Some("me".into());
        // Scope = CI Failed only; the revalidated snapshot is a
        // changes-requested PR enqueued as Auto before narrowing.
        app.settings.auto_resolve_enabled = true;
        app.settings.auto_resolve_categories = vec![AutoResolveKind::CiFailed];
        let mut pr = base_pr();
        pr.review_decision = ReviewDecision::ChangesRequested;
        pr.reviews
            .push(review("rev", "CHANGES_REQUESTED", "aaa111"));
        app.prs = vec![pr.clone()];
        app.evaluations.insert(pr.number, evaluate(&pr, "me"));
        let (worker_tx, _worker_rx) = mpsc::unbounded_channel();
        app.handle_revalidation(
            RevalMsg {
                pr_number: pr.number,
                source: DispatchSource::Auto,
                result: Ok(pr),
            },
            &worker_tx,
        );
        assert!(
            app.workers.is_empty(),
            "now-ineligible queued auto worker must not start"
        );
        let t = &app.trackers[&42];
        assert_eq!(
            t.auto_rounds_used, 0,
            "dropped at revalidation = not counted"
        );
        assert_eq!(
            t.last_stop_reason.as_deref(),
            Some("auto-resolve disabled for this category — scope: CI Failed")
        );
        assert_eq!(
            app.status_message.as_deref(),
            Some("PR #42 not started: auto-resolve not enabled for this category")
        );
    }

    #[tokio::test]
    async fn start_worker_snapshots_backend_against_later_setting_changes() {
        let (mut app, _dir) = test_app();
        app.runner = Arc::new(crate::command::fake::FakeRunner::new());
        app.settings.worker_backend = WorkerBackend::Codex;
        let pr = crate::domain::test_support::base_pr();
        let ev = crate::domain::evaluate(&pr, "me");
        let (tx, _rx) = mpsc::unbounded_channel();
        app.start_worker(pr, ev, DispatchSource::Manual, &tx);
        assert_eq!(app.workers[0].backend, WorkerBackend::Codex);
        app.settings.worker_backend = WorkerBackend::Copilot;
        assert_eq!(
            app.workers[0].backend,
            WorkerBackend::Codex,
            "a running worker keeps the backend snapshotted at start"
        );
    }

    #[tokio::test]
    async fn dashboard_page_keys_jump_selection_and_scroll_expanded_details() {
        let (mut app, _dir) = test_app();
        app.prs = (0..15u64)
            .map(|i| {
                let mut pr = crate::domain::test_support::base_pr();
                pr.number = i + 1;
                pr
            })
            .collect();
        press_key(&mut app, KeyCode::PageDown).await;
        assert_eq!(app.selected, PAGE_STEP, "PgDn jumps a page");
        press_key(&mut app, KeyCode::End).await;
        assert_eq!(app.selected, 14, "End jumps to the last PR");
        press_key(&mut app, KeyCode::Home).await;
        assert_eq!(app.selected, 0, "Home jumps to the first PR");
        // Expanded Details: paging scrolls the details text instead.
        app.detail_expanded = true;
        press_key(&mut app, KeyCode::PageDown).await;
        assert_eq!(app.detail_scroll, PAGE_STEP);
        assert_eq!(
            app.selected, 0,
            "selection untouched while scrolling details"
        );
        press_key(&mut app, KeyCode::PageUp).await;
        assert_eq!(app.detail_scroll, 0);
    }

    #[tokio::test]
    async fn help_scroll_keys_and_esc_closes() {
        let (mut app, _dir) = test_app();
        app.help = true;
        press_key(&mut app, KeyCode::PageDown).await;
        assert_eq!(app.help_scroll, PAGE_STEP);
        press_key(&mut app, KeyCode::End).await;
        assert_eq!(app.help_scroll, 10_000);
        press_key(&mut app, KeyCode::Home).await;
        assert_eq!(app.help_scroll, 0);
        press_key(&mut app, KeyCode::Esc).await;
        assert!(!app.help, "Esc closes help");
    }

    #[tokio::test]
    async fn logs_scroll_keys_follow_standard_mapping() {
        let (mut app, _dir) = test_app();
        app.tab = Tab::Logs;
        app.log_viewport.set(10);
        for i in 0..30 {
            app.logs.push_back(LogEntry::new(
                LogLevel::Info,
                (i % 3 == 0).then_some(42),
                format!("entry-{i}"),
            ));
        }
        assert!(app.log_follow, "logs start following (#38)");
        assert_eq!(app.log_max_offset(), 20);

        // Down while following stays pinned to the bottom.
        press_key(&mut app, KeyCode::Down).await;
        assert!(app.log_follow);
        assert_eq!(app.log_scroll, 20);

        // Up/k decrease toward older entries and freeze follow.
        press_key(&mut app, KeyCode::Up).await;
        assert!(!app.log_follow);
        assert_eq!(app.log_scroll, 19);
        press_key(&mut app, KeyCode::Char('k')).await;
        assert_eq!(app.log_scroll, 18);

        // Down/j increase toward newer entries; reaching the bottom
        // re-engages follow.
        press_key(&mut app, KeyCode::Down).await;
        assert_eq!(app.log_scroll, 19);
        assert!(!app.log_follow);
        press_key(&mut app, KeyCode::Char('j')).await;
        assert_eq!(app.log_scroll, 20);
        assert!(app.log_follow);

        // PgUp/PgDn page by PAGE_STEP in the standard directions.
        press_key(&mut app, KeyCode::PageUp).await;
        assert!(!app.log_follow);
        assert_eq!(app.log_scroll, 20 - PAGE_STEP);
        press_key(&mut app, KeyCode::PageDown).await;
        assert_eq!(app.log_scroll, 20);
        assert!(app.log_follow);

        // Home = oldest (top), End = newest (bottom, following).
        press_key(&mut app, KeyCode::Home).await;
        assert_eq!(app.log_scroll, 0);
        assert!(!app.log_follow);
        press_key(&mut app, KeyCode::End).await;
        assert_eq!(app.log_scroll, 20);
        assert!(app.log_follow);

        // p/a reset to follow under the new filter.
        app.prs = vec![crate::domain::test_support::base_pr()];
        press_key(&mut app, KeyCode::Home).await;
        press_key(&mut app, KeyCode::Char('p')).await;
        assert_eq!(app.log_filter_pr, Some(42));
        assert!(app.log_follow);
        assert_eq!(app.log_scroll, app.log_max_offset());
        press_key(&mut app, KeyCode::Char('a')).await;
        assert_eq!(app.log_filter_pr, None);
        assert!(app.log_follow);
        assert_eq!(app.log_scroll, 20);

        // Re-entering the Logs tab re-pins to the bottom.
        press_key(&mut app, KeyCode::Home).await;
        assert!(!app.log_follow);
        press_key(&mut app, KeyCode::Char('1')).await;
        press_key(&mut app, KeyCode::Char('3')).await;
        assert_eq!(app.tab, Tab::Logs);
        assert!(app.log_follow);
        assert_eq!(app.log_scroll, 20);

        // A stale overshoot (resize before the tick clamp) scrolls
        // from the visible bottom page, not from the stored value.
        app.log_scroll = 500;
        press_key(&mut app, KeyCode::Up).await;
        assert!(!app.log_follow);
        assert_eq!(app.log_scroll, 19);

        // Everything fits (max = 0): scroll keys cannot move the
        // view, so they must not silently drop follow mode.
        app.log_viewport.set(100);
        assert_eq!(app.log_max_offset(), 0);
        press_key(&mut app, KeyCode::Home).await;
        assert!(app.log_follow);
        assert_eq!(app.log_scroll, 0);
        press_key(&mut app, KeyCode::Up).await;
        assert!(app.log_follow);
        press_key(&mut app, KeyCode::PageUp).await;
        assert!(app.log_follow);
    }

    #[test]
    fn log_cap_eviction_keeps_frozen_window_on_same_entries() {
        let (mut app, _dir) = test_app();
        for i in 0..2000 {
            app.push_log(LogLevel::Info, None, format!("entry-{i}"));
        }
        app.log_follow = false;
        app.log_scroll = 5;
        app.push_log(LogLevel::Info, None, "entry-2000");
        assert_eq!(app.logs.len(), 2000);
        assert_eq!(app.log_scroll, 4, "eviction shifts indices down by one");
        assert_eq!(
            app.logs[4].message, "entry-5",
            "frozen window top stays on the same entry"
        );

        // Evicting an entry the filter excludes does not shift it.
        app.log_filter_pr = Some(42);
        app.push_log(LogLevel::Info, None, "entry-2001");
        assert_eq!(app.log_scroll, 4);
    }

    #[test]
    fn clamp_scrolls_normalizes_end_sentinels() {
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.help_scroll = 10_000;
        app.detail_scroll = 10_000;
        app.log_scroll = 500;
        let detail_total = ui::detail_line_count(&app);
        app.clamp_scrolls();
        assert_eq!(
            app.help_scroll,
            ui::help_total_lines(app.viewport_width),
            "help sentinel clamps to the true last page"
        );
        assert!(app.help_scroll < 1_000, "clamped, not sentinel-sized");
        assert_eq!(app.detail_scroll, detail_total);
        assert_eq!(app.log_scroll, 0, "no logs -> scroll clamps to 0");

        // Logs (#38): clamp is to the last full page, not the full
        // filtered length; following pins to that page even when the
        // stored offset overshoots (appends keep advancing it).
        app.log_viewport.set(10);
        for i in 0..30 {
            app.logs
                .push_back(LogEntry::new(LogLevel::Info, None, format!("entry-{i}")));
        }
        app.log_follow = true;
        app.log_scroll = 500;
        app.clamp_scrolls();
        assert_eq!(app.log_scroll, 20, "following pins to the last page");
        app.log_follow = false;
        app.log_scroll = 500;
        app.clamp_scrolls();
        assert_eq!(app.log_scroll, 20, "frozen overshoot clamps to last page");
        app.log_scroll = 5;
        app.clamp_scrolls();
        assert_eq!(app.log_scroll, 5, "frozen in-page offset is preserved");
        app.logs.clear();
        app.log_scroll = 5;
        app.clamp_scrolls();
        assert_eq!(app.log_scroll, 0, "empty filtered view clamps to 0");
    }

    #[tokio::test]
    async fn logs_lowercase_a_keeps_log_meaning_and_uppercase_a_toggles() {
        let (mut app, _dir) = test_app();
        app.tab = Tab::Logs;
        app.log_filter_pr = Some(42);
        press_key(&mut app, KeyCode::Char('a')).await;
        assert_eq!(app.log_filter_pr, None);
        assert!(
            !app.settings.auto_resolve_enabled,
            "lowercase a on Logs must not toggle auto-resolve"
        );
        press_key(&mut app, KeyCode::Char('A')).await;
        assert!(
            app.settings.auto_resolve_enabled,
            "uppercase A is global and toggles from Logs"
        );
    }

    #[tokio::test]
    async fn action_keys_while_preparing_set_status_without_toggling() {
        let (mut app, _dir) = test_app();
        app.init_in_flight = true;
        press_key(&mut app, KeyCode::Char('A')).await;
        assert!(!app.settings.auto_resolve_enabled);
        assert_eq!(
            app.status_message.as_deref(),
            Some("not ready — still preparing… (q to quit)")
        );
        press_key(&mut app, KeyCode::Char('r')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("not ready — still preparing… (q to quit)")
        );
        assert!(app.queue.is_empty());
    }

    #[tokio::test]
    async fn r_with_no_pr_selected_sets_status_on_any_tab() {
        let (mut app, _dir) = test_app();
        app.tab = Tab::Logs;
        press_key(&mut app, KeyCode::Char('r')).await;
        assert_eq!(app.status_message.as_deref(), Some("No PR selected"));
    }

    #[tokio::test]
    async fn help_open_action_key_sets_status_instead_of_silence() {
        let (mut app, _dir) = test_app();
        app.help = true;
        press_key(&mut app, KeyCode::Char('r')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("help open — press ? to close, then retry")
        );
    }

    /// Replace the browser opener with a recording stub so `o` tests
    /// never launch a real browser. Returns the URLs it was given.
    fn stub_opener(app: &mut App, fail: bool) -> Arc<std::sync::Mutex<Vec<String>>> {
        let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = Arc::clone(&opened);
        app.browser_opener = Arc::new(move |url: &str| {
            recorder.lock().unwrap().push(url.to_string());
            if fail {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "stub opener failure",
                ))
            } else {
                Ok(())
            }
        });
        opened
    }

    #[tokio::test]
    async fn open_with_no_pr_selected_warns_and_logs_without_opening() {
        let (mut app, _dir) = test_app();
        let opened = stub_opener(&mut app, false);
        press_key(&mut app, KeyCode::Char('o')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ No PR selected — nothing to open")
        );
        let entry = app.logs.back().expect("no-selection must be logged");
        assert_eq!(entry.level, LogLevel::Warn);
        assert_eq!(entry.pr, None);
        assert!(
            entry.message.contains("no PR selected"),
            "log should explain: {}",
            entry.message
        );
        assert!(opened.lock().unwrap().is_empty(), "opener must not run");
    }

    #[tokio::test]
    async fn open_selected_pr_success_calls_opener_with_selected_url_and_status() {
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        let opened = stub_opener(&mut app, false);
        press_key(&mut app, KeyCode::Char('o')).await;
        assert_eq!(
            opened.lock().unwrap().as_slice(),
            ["https://github.com/me/repo/pull/42"],
            "only the selected PR's URL may be opened"
        );
        assert_eq!(
            app.status_message.as_deref(),
            Some("Opening PR #42 in browser…")
        );
        assert!(
            app.logs
                .iter()
                .all(|e| !(e.level == LogLevel::Error && e.pr == Some(42))),
            "success must not log an error for PR #42"
        );
    }

    #[tokio::test]
    async fn open_selected_pr_failure_logs_error_and_warns() {
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        let opened = stub_opener(&mut app, true);
        press_key(&mut app, KeyCode::Char('o')).await;
        assert_eq!(
            opened.lock().unwrap().as_slice(),
            ["https://github.com/me/repo/pull/42"],
            "the selected PR's URL was attempted"
        );
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ Failed to open PR #42 in browser — see Logs")
        );
        let entry = app.logs.back().expect("opener failure must be logged");
        assert_eq!(entry.level, LogLevel::Error);
        assert_eq!(entry.pr, Some(42));
        assert!(
            entry.message.contains("#42") && entry.message.contains("stub opener failure"),
            "log should name the PR and the platform error: {}",
            entry.message
        );
    }

    #[tokio::test]
    async fn open_key_in_guarded_states_sets_status_without_opening() {
        assert!(is_action_key(KeyCode::Char('o')));
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        let opened = stub_opener(&mut app, false);

        app.init_in_flight = true;
        press_key(&mut app, KeyCode::Char('o')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("not ready — still preparing… (q to quit)")
        );

        app.init_in_flight = false;
        app.help = true;
        press_key(&mut app, KeyCode::Char('o')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("help open — press ? to close, then retry")
        );

        app.help = false;
        app.shutting_down = true;
        press_key(&mut app, KeyCode::Char('o')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("shutting down — actions unavailable (q again to force)")
        );

        app.shutting_down = false;
        app.fatal_error = Some("no repo".into());
        press_key(&mut app, KeyCode::Char('o')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("unavailable — repository error (r retry · q quit)")
        );

        assert!(
            opened.lock().unwrap().is_empty(),
            "guards must answer `o` without opening anything"
        );
    }

    fn exhausted_tracker(number: u64) -> TrackerState {
        let mut t = TrackerState::new(number);
        t.episode = 2;
        t.auto_rounds_used = 3;
        t.manual_extra_rounds = 2;
        t.suppress_signature = true;
        t.last_signature = Some("aaa111|ci:x".into());
        t.last_dispatch_sha = Some("aaa111".into());
        t.last_stop_reason = Some("auto round budget exhausted (3/3)".into());
        t.phase = Phase::Exhausted;
        t
    }

    #[tokio::test]
    async fn dashboard_r_resets_selected_pr_only_and_persists() {
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.settings.auto_round_limit = 5;
        app.trackers.insert(42, exhausted_tracker(42));
        let mut other = TrackerState::new(43);
        other.auto_rounds_used = 1;
        other.manual_extra_rounds = 1;
        other.suppress_signature = true;
        other.last_signature = Some("bbb222|ci:x".into());
        app.trackers.insert(43, other);
        press_key(&mut app, KeyCode::Char('R')).await;
        let t = &app.trackers[&42];
        assert_eq!(t.auto_rounds_used, 0);
        assert_eq!(t.manual_extra_rounds, 0);
        assert!(!t.suppress_signature);
        assert_eq!(t.last_signature, None);
        assert_eq!(t.last_stop_reason, None);
        assert_eq!(t.phase, Phase::Active);
        assert_eq!(t.episode, 2, "reset stays within the current episode");
        assert_eq!(t.last_dispatch_sha.as_deref(), Some("aaa111"));
        let other = &app.trackers[&43];
        assert_eq!(other.auto_rounds_used, 1);
        assert_eq!(other.manual_extra_rounds, 1);
        assert!(other.suppress_signature);
        assert_eq!(app.settings.auto_round_limit, 5);
        assert_eq!(
            app.status_message.as_deref(),
            Some("Round budget reset for PR #42 — auto rounds 0/5")
        );
        let entry = app.logs.back().expect("reset must be logged");
        assert_eq!(entry.level, LogLevel::Info);
        assert_eq!(entry.pr, Some(42));
        assert!(
            entry.message.contains("round budget reset for PR #42"),
            "log should name the reset: {}",
            entry.message
        );
        assert!(app.queue.is_empty(), "reset itself must not enqueue");
        // Persisted: a fresh load from the tempdir storage sees 0 rounds.
        let loaded = app.storage.load().expect("state must reload");
        let reloaded = loaded
            .trackers
            .iter()
            .find(|t| t.number == 42)
            .expect("tracker 42 persisted");
        assert_eq!(reloaded.auto_rounds_used, 0);
        assert_eq!(reloaded.manual_extra_rounds, 0);
        assert!(!reloaded.suppress_signature);
    }

    #[tokio::test]
    async fn dashboard_r_kicks_refresh_and_revalidations() {
        // The reset must re-arm dispatch without waiting for the next
        // poll: `spawn_refresh` (whose completion re-decides every PR
        // through `decide(Auto)` and pumps revalidations) plus
        // `spawn_revalidations` for anything already queued. Both set
        // their in-flight markers synchronously, so they are observable
        // right after the key press (same pattern as the manual-`r`
        // queue test); the spawned fetches run against FakeRunner.
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.trackers.insert(42, exhausted_tracker(42));
        app.queue.push(QueuedDispatch {
            pr_number: 43,
            source: DispatchSource::Auto,
            enqueued_at: Utc::now(),
            categories: "ci".into(),
        });
        app.client = Some(Arc::new(GithubClient::new(
            Arc::new(crate::command::fake::FakeRunner::new()),
            RepositoryId::new("github.com", "me", "repo"),
        )));
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(app.trackers[&42].auto_rounds_used, 0);
        assert!(
            app.refresh_in_flight,
            "reset must kick spawn_refresh so the next Auto decision \
             happens without waiting for the poll"
        );
        assert_eq!(
            app.revalidating, 1,
            "reset must kick spawn_revalidations for queued entries"
        );
        assert!(app.queue.is_empty(), "queued entry moved to revalidation");
    }

    #[tokio::test]
    async fn dashboard_r_guards_warn_without_changing_state() {
        // No PR selected.
        let (mut app, _dir) = test_app();
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ No PR selected — nothing to reset")
        );
        assert_eq!(app.logs.back().expect("guard logged").level, LogLevel::Warn);

        // PR selected but no tracker yet: warn, and create nothing.
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ PR #42 has no tracker yet — nothing to reset")
        );
        assert!(!app.trackers.contains_key(&42));

        // Waiting Merge: episode already ended, nothing to reset.
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        let mut ended = exhausted_tracker(42);
        ended.phase = Phase::WaitingMerge;
        ended.episode_ended = true;
        app.trackers.insert(42, ended);
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ PR #42 is Waiting Merge (episode ended) — nothing to reset")
        );
        assert_eq!(app.trackers[&42].auto_rounds_used, 3);
        assert_eq!(app.trackers[&42].phase, Phase::WaitingMerge);

        // Merged snapshot.
        let (mut app, _dir) = test_app();
        let mut merged_pr = crate::domain::test_support::base_pr();
        merged_pr.state = PrState::Merged;
        app.prs = vec![merged_pr];
        app.trackers.insert(42, exhausted_tracker(42));
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ PR #42 is merged/closed — nothing to reset")
        );
        assert_eq!(app.trackers[&42].auto_rounds_used, 3);

        // Running worker for this PR: same refusal.
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.trackers.insert(42, exhausted_tracker(42));
        app.workers.push(WorkerInfo {
            id: "w1-pr42".into(),
            pr_number: 42,
            source: DispatchSource::Auto,
            reasons: vec!["ci".into()],
            dispatch_reasons: vec![],
            dispatch_sha: "aaa111".into(),
            started_at: Utc::now(),
            status: WorkerStatus::Running,
            worktree_path: PathBuf::from("/data/pr42"),
            log_path: PathBuf::from("/data/worker-1.log"),
            tail: Arc::new(std::sync::Mutex::new(vec![])),
            cancel: Arc::new(AtomicBool::new(false)),
            round_label: "r1".into(),
            backend: WorkerBackend::OpenCode,
            pid: None,
        });
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ PR #42 has a running/queued worker — reset after its outcome")
        );
        assert_eq!(app.trackers[&42].auto_rounds_used, 3);

        // Queued worker for this PR: never reset counters mid-round.
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.trackers.insert(42, exhausted_tracker(42));
        app.queue.push(QueuedDispatch {
            pr_number: 42,
            source: DispatchSource::Auto,
            enqueued_at: Utc::now(),
            categories: "ci".into(),
        });
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ PR #42 has a running/queued worker — reset after its outcome")
        );
        assert_eq!(app.trackers[&42].auto_rounds_used, 3);
        assert_eq!(app.queue.len(), 1);
    }

    #[tokio::test]
    async fn r_key_in_guarded_states_sets_status_without_resetting() {
        assert!(is_action_key(KeyCode::Char('R')));
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.trackers.insert(42, exhausted_tracker(42));

        app.init_in_flight = true;
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("not ready — still preparing… (q to quit)")
        );

        app.init_in_flight = false;
        app.help = true;
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("help open — press ? to close, then retry")
        );

        app.help = false;
        app.shutting_down = true;
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("shutting down — actions unavailable (q again to force)")
        );

        app.shutting_down = false;
        app.fatal_error = Some("no repo".into());
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("unavailable — repository error (r retry · q quit)"),
            "fatal-error `R` must explain unavailability, not retry discovery"
        );
        assert_eq!(app.trackers[&42].auto_rounds_used, 3);
        assert_eq!(app.trackers[&42].phase, Phase::Exhausted);
    }

    fn update_test_app() -> (
        App,
        tempfile::TempDir,
        Arc<crate::command::fake::FakeRunner>,
    ) {
        let (mut app, dir) = test_app();
        let runner = Arc::new(crate::command::fake::FakeRunner::new());
        runner.on("gh", crate::command::fake::FakeRunner::ok(""));
        app.client = Some(Arc::new(GithubClient::new(
            runner.clone(),
            RepositoryId::new("github.com", "me", "repo"),
        )));
        (app, dir, runner)
    }

    #[tokio::test]
    async fn dashboard_u_sets_in_flight_once_and_second_press_is_answered() {
        let (mut app, _dir, _runner) = update_test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("Updating PR #42 with main…")
        );
        assert_eq!(app.branch_update_in_flight, Some(42));
        // Second press while pending: answered, not re-sent. The
        // spawned task reports to press_key's dropped channel, so
        // only the handler (driven directly in the tests below)
        // can clear the flag — exactly like the real run loop.
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ Already updating PR #42 with its base — wait for it to finish")
        );
        assert_eq!(app.branch_update_in_flight, Some(42));
        let entry = app.logs.back().expect("second press must be logged");
        assert_eq!(entry.level, LogLevel::Warn);
        assert!(
            entry.message.contains("already in flight"),
            "log should explain: {}",
            entry.message
        );
    }

    #[tokio::test]
    async fn dashboard_u_guards_warn_without_api_call() {
        // No PR selected.
        let (mut app, _dir, runner) = update_test_app();
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ No PR selected — nothing to update")
        );
        assert_eq!(app.logs.back().expect("guard logged").level, LogLevel::Warn);
        assert_eq!(app.branch_update_in_flight, None);
        assert!(runner.calls.lock().unwrap().is_empty(), "no API call");

        // Merged and closed snapshots.
        for state in [PrState::Merged, PrState::Closed] {
            let (mut app, _dir, runner) = update_test_app();
            let mut pr = crate::domain::test_support::base_pr();
            pr.state = state;
            app.prs = vec![pr];
            press_key(&mut app, KeyCode::Char('u')).await;
            assert_eq!(
                app.status_message.as_deref(),
                Some("⚠ PR #42 is merged/closed — nothing to update"),
                "{state:?}"
            );
            assert_eq!(app.branch_update_in_flight, None);
            assert!(runner.calls.lock().unwrap().is_empty(), "no API call");
        }

        // Display-only snapshot (details fetch failed): head info
        // may be missing/stale, so no optimistic-concurrency call.
        let (mut app, _dir, runner) = update_test_app();
        let mut pr = crate::domain::test_support::base_pr();
        pr.details_ok = false;
        app.prs = vec![pr];
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ PR #42 details unavailable (display-only) — refresh (f) first")
        );
        assert_eq!(app.branch_update_in_flight, None);
        assert!(runner.calls.lock().unwrap().is_empty(), "no API call");

        // No GitHub client (repository/deps problem).
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ No GitHub client (repository/deps problem) — update unavailable")
        );
        assert_eq!(app.branch_update_in_flight, None);

        // Running worker for this PR: an update would race its push.
        let (mut app, _dir, runner) = update_test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.workers
            .push(test_worker(42, PathBuf::from("/data/worktrees/pr42-x")));
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ PR #42 has a running/queued worker — update after its outcome")
        );
        assert_eq!(app.branch_update_in_flight, None);
        assert!(runner.calls.lock().unwrap().is_empty(), "no API call");

        // Queued worker for this PR: same refusal, queue untouched.
        let (mut app, _dir, runner) = update_test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.queue.push(test_queued(42));
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ PR #42 has a running/queued worker — update after its outcome")
        );
        assert_eq!(app.branch_update_in_flight, None);
        assert_eq!(app.queue.len(), 1);
        assert!(runner.calls.lock().unwrap().is_empty(), "no API call");

        // A running worker on a *different* PR does not block.
        let (mut app, _dir, _runner) = update_test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.workers
            .push(test_worker(43, PathBuf::from("/data/worktrees/pr43-x")));
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("Updating PR #42 with main…")
        );
        assert_eq!(app.branch_update_in_flight, Some(42));
    }

    #[tokio::test]
    async fn branch_update_success_refreshes_without_touching_bookkeeping() {
        let (mut app, _dir, _runner) = update_test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.settings.auto_resolve_enabled = true;
        app.trackers.insert(42, exhausted_tracker(42));
        app.branch_update_in_flight = Some(42);
        let (refresh_tx, _refresh_rx) = mpsc::unbounded_channel();
        app.handle_branch_update(
            BranchUpdateMsg {
                number: 42,
                base_ref: "main".into(),
                result: Ok(()),
            },
            &refresh_tx,
        );
        assert_eq!(app.branch_update_in_flight, None);
        assert_eq!(
            app.status_message.as_deref(),
            Some("PR #42 updated with main — refreshing…")
        );
        let entry = app.logs.back().expect("success must be logged");
        assert_eq!(entry.level, LogLevel::Info);
        assert_eq!(entry.pr, Some(42));
        assert!(
            entry.message.contains("updated PR #42 with main"),
            "log should name the update: {}",
            entry.message
        );
        assert!(
            app.refresh_in_flight,
            "success must kick spawn_refresh so the new head is re-fetched"
        );
        // The update itself dispatches nothing and changes nothing,
        // even with auto-resolve ON: dispatch still has to pass
        // `decide()` on the refresh path.
        assert!(app.queue.is_empty(), "update must not enqueue");
        assert!(app.workers.is_empty(), "update must not start a worker");
        let t = &app.trackers[&42];
        assert_eq!(t.auto_rounds_used, 3);
        assert_eq!(t.manual_extra_rounds, 2);
        assert!(t.suppress_signature);
        assert_eq!(t.last_signature.as_deref(), Some("aaa111|ci:x"));
        assert_eq!(t.episode, 2);
        assert_eq!(t.phase, Phase::Exhausted);
        assert_eq!(t.last_dispatch_sha.as_deref(), Some("aaa111"));
    }

    #[tokio::test]
    async fn branch_update_failure_warns_logs_and_allows_retry() {
        let (mut app, _dir, _runner) = update_test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.branch_update_in_flight = Some(42);
        let (refresh_tx, _refresh_rx) = mpsc::unbounded_channel();
        app.handle_branch_update(
            BranchUpdateMsg {
                number: 42,
                base_ref: "main".into(),
                result: Err("gh: Head branch is out of sync (HTTP 422)".into()),
            },
            &refresh_tx,
        );
        assert_eq!(app.branch_update_in_flight, None);
        assert!(!app.refresh_in_flight, "failure must not kick a refresh");
        let status = app.status_message.clone().expect("failure must set status");
        assert!(
            status.starts_with("⚠ PR #42 update with main failed:") && status.contains("422"),
            "sticky status should carry GitHub's message: {status}"
        );
        let entry = app.logs.back().expect("failure must be logged");
        assert_eq!(entry.level, LogLevel::Error);
        assert_eq!(entry.pr, Some(42));
        assert!(
            entry.message.contains("422"),
            "log should carry the full error: {}",
            entry.message
        );
        // Retry is possible immediately after a failure.
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("Updating PR #42 with main…")
        );
        assert_eq!(app.branch_update_in_flight, Some(42));
    }

    #[tokio::test]
    async fn u_key_in_guarded_states_sets_status_without_updating() {
        assert!(is_action_key(KeyCode::Char('u')));
        let (mut app, _dir, runner) = update_test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];

        app.init_in_flight = true;
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("not ready — still preparing… (q to quit)")
        );

        app.init_in_flight = false;
        app.help = true;
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("help open — press ? to close, then retry")
        );

        app.help = false;
        app.shutting_down = true;
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("shutting down — actions unavailable (q again to force)")
        );

        app.shutting_down = false;
        app.fatal_error = Some("no repo".into());
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("unavailable — repository error (r retry · q quit)"),
            "fatal-error `u` must come from its explicit list, not is_action_key"
        );

        assert_eq!(app.branch_update_in_flight, None);
        assert!(
            runner.calls.lock().unwrap().is_empty(),
            "guards must answer `u` without any API call"
        );
    }

    #[tokio::test]
    async fn u_in_search_mode_is_query_text() {
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.search_active = true;
        press_key(&mut app, KeyCode::Char('u')).await;
        assert_eq!(app.search, "u");
        assert_eq!(app.branch_update_in_flight, None);
    }

    #[tokio::test]
    async fn r_key_on_non_dashboard_tab_does_not_reset() {
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.trackers.insert(42, exhausted_tracker(42));
        app.tab = Tab::Logs;
        press_key(&mut app, KeyCode::Char('R')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("key `R` has no action here — press ? for help")
        );
        assert_eq!(app.trackers[&42].auto_rounds_used, 3);
    }

    #[tokio::test]
    async fn open_key_preserves_search_typing_and_cleanup_modal() {
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        let opened = stub_opener(&mut app, false);

        // While searching, `o` is query text, not the open action.
        app.search_active = true;
        press_key(&mut app, KeyCode::Char('o')).await;
        assert_eq!(app.search, "o");
        assert!(opened.lock().unwrap().is_empty());

        // In the cleanup modal, any non-confirm key cancels it.
        app.search_active = false;
        app.show_cleanup_confirm = true;
        press_key(&mut app, KeyCode::Char('o')).await;
        assert!(!app.show_cleanup_confirm);
        assert_eq!(app.status_message.as_deref(), Some("cleanup cancelled"));
        assert!(opened.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn open_key_on_non_dashboard_tab_gives_feedback_without_opening() {
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        let opened = stub_opener(&mut app, false);
        app.tab = Tab::Logs;
        press_key(&mut app, KeyCode::Char('o')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("key `o` has no action here — press ? for help")
        );
        assert!(opened.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unknown_dashboard_key_sets_hint_status() {
        let (mut app, _dir) = test_app();
        press_key(&mut app, KeyCode::Char('z')).await;
        let msg = app.status_message.expect("unbound key must give feedback");
        assert!(msg.contains("`z`"), "status should name the key: {msg}");
        assert!(msg.contains("no action"), "status should explain: {msg}");
    }

    #[tokio::test]
    async fn manual_r_queues_actionable_pr_with_status() {
        use crate::domain::test_support::*;
        let (mut app, _dir) = test_app();
        let mut pr = base_pr();
        pr.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Failure,
        ));
        app.me = Some("me".into());
        app.last_refresh = Some(app.now());
        app.evaluations.insert(pr.number, evaluate(&pr, "me"));
        app.client = Some(Arc::new(GithubClient::new(
            Arc::new(crate::command::fake::FakeRunner::new()),
            RepositoryId::new("github.com", "me", "repo"),
        )));
        app.prs = vec![pr];
        press_key(&mut app, KeyCode::Char('r')).await;
        // Dispatch enqueues, then spawn_revalidations immediately
        // moves the entry queue -> in-flight revalidation (a slot is
        // free and a client exists), so the queue drains synchronously.
        assert_eq!(app.revalidating, 1);
        assert!(app.queue.is_empty());
        assert_eq!(
            app.status_message.as_deref(),
            Some("PR #42 queued (manual) — revalidating…")
        );
    }

    #[test]
    fn revalidation_wait_sets_status() {
        use crate::domain::test_support::*;
        let (mut app, _dir) = test_app();
        app.me = Some("me".into());
        let snapshot = base_pr();
        let (worker_tx, _worker_rx) = mpsc::unbounded_channel();
        app.handle_revalidation(
            RevalMsg {
                pr_number: snapshot.number,
                source: DispatchSource::Manual,
                result: Ok(snapshot),
            },
            &worker_tx,
        );
        assert_eq!(
            app.status_message.as_deref(),
            Some("PR #42 not started: waiting merge")
        );
    }

    #[test]
    fn closed_revalidation_removes_evaluation() {
        use crate::domain::test_support::*;
        let (mut app, _dir) = test_app();
        app.me = Some("me".into());
        let mut pr = base_pr();
        pr.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Failure,
        ));
        app.evaluations.insert(pr.number, evaluate(&pr, "me"));
        app.prs = vec![pr];
        assert!(
            app.evaluation_of(42)
                .map(|e| e.is_actionable())
                .unwrap_or(false)
        );
        let mut closed = base_pr();
        closed.state = PrState::Merged;
        let (worker_tx, _worker_rx) = mpsc::unbounded_channel();
        app.handle_revalidation(
            RevalMsg {
                pr_number: closed.number,
                source: DispatchSource::Manual,
                result: Ok(closed),
            },
            &worker_tx,
        );
        assert!(app.prs.is_empty(), "closed PR must leave the dashboard");
        assert!(
            !app.evaluations.contains_key(&42),
            "closed revalidation must drop the evaluation, or the \
             dashboard badge diverges from the header count (#20)"
        );
        assert_eq!(app.needs_attention_count(), 0);
    }

    #[test]
    fn refresh_prune_removes_orphaned_evaluations() {
        let (mut app, _dir) = test_app();
        app.evaluations.insert(
            99,
            Evaluation {
                reasons: vec![ActionableReason::Conflict],
                carry_over: false,
            },
        );
        let (worker_tx, _worker_rx) = mpsc::unbounded_channel();
        app.handle_refresh(Ok(vec![]), &worker_tx);
        assert!(
            app.evaluations.is_empty(),
            "refresh must self-heal evaluations with no matching PR (#20)"
        );
    }

    #[test]
    fn cancel_with_nothing_sets_status() {
        let (mut app, _dir) = test_app();
        app.cancel_selected_worker();
        assert_eq!(
            app.status_message.as_deref(),
            Some("no running or queued worker to cancel")
        );
    }

    #[tokio::test]
    async fn in_progress_down_crosses_into_queue_and_x_cancels_selected_queued() {
        let (mut app, _dir) = test_app();
        app.tab = Tab::InProgress;
        app.workers
            .push(test_worker(42, PathBuf::from("/data/worktrees/pr42-x")));
        app.queue = vec![test_queued(7), test_queued(8), test_queued(9)];
        // Index 0 is the running worker; Down twice lands on queued PR #8.
        press_key(&mut app, KeyCode::Down).await;
        assert_eq!(app.selected_queued().map(|(_, q)| q.pr_number), Some(7));
        press_key(&mut app, KeyCode::Down).await;
        assert_eq!(app.selected_queued().map(|(_, q)| q.pr_number), Some(8));
        press_key(&mut app, KeyCode::Char('x')).await;
        let queued: Vec<u64> = app.queue.iter().map(|q| q.pr_number).collect();
        assert_eq!(queued, vec![7, 9], "only the selected queued PR is removed");
        assert_eq!(
            app.status_message.as_deref(),
            Some("cancelled queued PR #8")
        );
        // The running worker is untouched, and selection clamps onto #9.
        let w = &app.workers[0];
        assert!(!w.cancel.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(w.status, WorkerStatus::Running);
        assert_eq!(app.selected_queued().map(|(_, q)| q.pr_number), Some(9));
    }

    #[tokio::test]
    async fn in_progress_x_on_running_cancels_worker_not_queue() {
        let (mut app, _dir) = test_app();
        app.tab = Tab::InProgress;
        app.workers
            .push(test_worker(42, PathBuf::from("/data/worktrees/pr42-x")));
        app.queue = vec![test_queued(7)];
        press_key(&mut app, KeyCode::Char('x')).await;
        let w = &app.workers[0];
        assert!(w.cancel.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(w.status, WorkerStatus::Cancelling);
        assert_eq!(app.queue.len(), 1, "queue entry must survive");
        assert_eq!(app.status_message.as_deref(), Some("cancelling w1-pr42…"));
    }

    #[tokio::test]
    async fn in_progress_x_with_no_running_cancels_queue_head() {
        let (mut app, _dir) = test_app();
        app.tab = Tab::InProgress;
        app.queue = vec![test_queued(7), test_queued(8)];
        press_key(&mut app, KeyCode::Char('x')).await;
        let queued: Vec<u64> = app.queue.iter().map(|q| q.pr_number).collect();
        assert_eq!(queued, vec![8]);
        assert_eq!(
            app.status_message.as_deref(),
            Some("cancelled queued PR #7")
        );
    }

    #[tokio::test]
    async fn in_progress_c_no_longer_cancels() {
        let (mut app, _dir) = test_app();
        app.tab = Tab::InProgress;
        app.workers
            .push(test_worker(42, PathBuf::from("/data/worktrees/pr42-x")));
        app.queue = vec![test_queued(7)];
        press_key(&mut app, KeyCode::Char('c')).await;
        let w = &app.workers[0];
        assert!(!w.cancel.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(w.status, WorkerStatus::Running);
        assert_eq!(app.queue.len(), 1, "queue entry must survive");
        assert_eq!(
            app.status_message.as_deref(),
            Some("key `c` has no action here — press ? for help")
        );
    }

    #[tokio::test]
    async fn x_key_in_guarded_states_sets_status_without_cancelling() {
        assert!(is_action_key(KeyCode::Char('x')));
        let (mut app, _dir) = test_app();
        app.tab = Tab::InProgress;
        app.workers
            .push(test_worker(42, PathBuf::from("/data/worktrees/pr42-x")));
        app.queue = vec![test_queued(7)];

        app.init_in_flight = true;
        press_key(&mut app, KeyCode::Char('x')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("not ready — still preparing… (q to quit)")
        );

        app.init_in_flight = false;
        app.help = true;
        press_key(&mut app, KeyCode::Char('x')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("help open — press ? to close, then retry")
        );

        app.help = false;
        app.shutting_down = true;
        press_key(&mut app, KeyCode::Char('x')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("shutting down — actions unavailable (q again to force)")
        );

        app.shutting_down = false;
        app.fatal_error = Some("no repo".into());
        press_key(&mut app, KeyCode::Char('x')).await;
        assert_eq!(
            app.status_message.as_deref(),
            Some("unavailable — repository error (r retry · q quit)"),
            "fatal-error `x` must come from its explicit list, not is_action_key"
        );

        let w = &app.workers[0];
        assert!(!w.cancel.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(w.status, WorkerStatus::Running);
        assert_eq!(
            app.queue.len(),
            1,
            "guards must answer `x` without cancelling"
        );
    }

    #[tokio::test]
    async fn x_in_search_mode_is_query_text() {
        let (mut app, _dir) = test_app();
        app.prs = vec![crate::domain::test_support::base_pr()];
        app.tab = Tab::InProgress;
        app.workers
            .push(test_worker(42, PathBuf::from("/data/worktrees/pr42-x")));
        app.search_active = true;
        press_key(&mut app, KeyCode::Char('x')).await;
        assert_eq!(app.search, "x");
        let w = &app.workers[0];
        assert!(!w.cancel.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn in_progress_end_and_home_span_running_and_queued() {
        let (mut app, _dir) = test_app();
        app.tab = Tab::InProgress;
        app.workers
            .push(test_worker(42, PathBuf::from("/data/worktrees/pr42-x")));
        app.queue = vec![test_queued(7), test_queued(8)];
        press_key(&mut app, KeyCode::End).await;
        assert!(app.selected_worker().is_none());
        assert_eq!(app.selected_queued().map(|(_, q)| q.pr_number), Some(8));
        // Down/PageDown after End must saturate on the sentinel, not
        // overflow (debug panic / release wrap to the top).
        press_key(&mut app, KeyCode::Down).await;
        press_key(&mut app, KeyCode::PageDown).await;
        assert_eq!(app.selected_queued().map(|(_, q)| q.pr_number), Some(8));
        press_key(&mut app, KeyCode::Home).await;
        assert_eq!(
            app.selected_worker().map(|w| w.pr_number),
            Some(42),
            "Home returns to the first running worker"
        );
        assert!(app.selected_queued().is_none());
        // Down into the queue, then Up crosses back to the running worker.
        press_key(&mut app, KeyCode::Down).await;
        assert_eq!(app.selected_queued().map(|(_, q)| q.pr_number), Some(7));
        press_key(&mut app, KeyCode::Up).await;
        assert_eq!(app.selected_worker().map(|w| w.pr_number), Some(42));
    }

    #[test]
    fn info_status_expires_but_warning_persists() {
        let (mut app, _dir) = test_app();
        let now = std::time::Instant::now();
        app.set_status(StatusKind::Info, "refreshing…");
        app.expire_status_at(now + STATUS_INFO_TTL + Duration::from_secs(1));
        assert_eq!(app.status_message, None);
        app.set_status(StatusKind::Warning, "⚠ GitHub refresh failed — state stale");
        app.expire_status_at(now + Duration::from_secs(3600));
        assert_eq!(
            app.status_message.as_deref(),
            Some("⚠ GitHub refresh failed — state stale")
        );
        // AUTO transitions carry their own kind but expire like info
        // (only warnings persist); the kind is not sniffed from text.
        for kind in [StatusKind::AutoOn, StatusKind::AutoOff] {
            app.set_status(kind, "AUTO: …");
            assert_eq!(app.status_kind, kind);
            app.expire_status_at(now + Duration::from_secs(7200));
            assert_eq!(app.status_message, None, "{kind:?} must expire");
            assert_eq!(app.status_kind, StatusKind::Info);
        }
    }

    #[test]
    fn banner_visible_only_while_prep_or_fetch_in_flight() {
        let mut app = App::new(PathBuf::from("."));
        assert!(!app.banner_visible());
        app.init_in_flight = true;
        assert!(app.banner_visible());
        app.init_in_flight = false;
        app.refresh_in_flight = true;
        assert!(app.banner_visible());
        app.refresh_in_flight = false;
        assert!(!app.banner_visible());
        app.shutting_down = true;
        assert!(app.banner_visible());
    }
}
