use crate::command::{CommandRunner, TokioCommandRunner};
use crate::config::settings::Settings;
use crate::domain::*;
use crate::git::repository::{check_dependencies, discover, push_url, DepsStatus, RepoDiscovery};
use crate::github::client::{FetchProgress, GithubClient};
use crate::logging::event::{dispatch_log_line, LogEntry, LogLevel};
use crate::persistence::storage::{PersistedState, Storage, WorkerRecord};
use crate::tracking::engine::*;
use crate::ui::{self, Tab};
use crate::worker::executor::{run_worker, WorkerEvent, WorkerJob};
use crate::worker::manager::{QueuedDispatch, WorkerInfo, WorkerStatus};
use chrono::{DateTime, Utc};
use crossterm::event::{Event as CrosstermEvent, KeyCode, KeyEvent};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Filter {
    NeedsAttention,
    CiFailed,
    Conflict,
    PendingReview,
    Waiting,
    Mergeable,
    Draft,
    InProgress,
}

impl Filter {
    pub fn label(&self) -> &'static str {
        match self {
            Filter::NeedsAttention => "Needs Attention",
            Filter::CiFailed => "CI Failed",
            Filter::Conflict => "Conflict",
            Filter::PendingReview => "Pending Review",
            Filter::Waiting => "Waiting",
            Filter::Mergeable => "Mergeable",
            Filter::Draft => "Draft",
            Filter::InProgress => "In Progress",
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
            PrepStage::CheckingDeps => "正在检查依赖（git / gh / opencode）…".to_string(),
            PrepStage::DiscoveringRepo => "正在发现当前 Git 仓库…".to_string(),
            PrepStage::LoadingState => "正在恢复上次状态…".to_string(),
            PrepStage::RecoveringWorktrees { done, total } => {
                format!("正在恢复上次状态（注销孤儿 worktree {done}/{total}，目录删除在后台进行）…")
            }
            PrepStage::Authenticating => "正在向 gh 认证…".to_string(),
            PrepStage::Ready => "正在准备首次拉取…".to_string(),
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
    status_message: Option<String>,
    logs: Vec<LogEntry>,
}

enum PrepMsg {
    Done(Box<PrepOutcome>),
}

pub struct App {
    runner: Arc<dyn CommandRunner>,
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
    pub selected: usize,
    pub filters: BTreeSet<Filter>,
    pub search: String,
    pub search_active: bool,
    pub detail_expanded: bool,
    pub worker_selected: usize,
    pub show_full_log: bool,
    pub log_filter_pr: Option<u64>,
    pub log_scroll: usize,
    pub settings_selected: usize,
    pub help: bool,
    pub should_quit: bool,
    pub refresh_in_flight: bool,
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
}

impl App {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            runner: Arc::new(TokioCommandRunner),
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
            selected: 0,
            filters: BTreeSet::new(),
            search: String::new(),
            search_active: false,
            detail_expanded: false,
            worker_selected: 0,
            show_full_log: false,
            log_filter_pr: None,
            log_scroll: 0,
            settings_selected: 0,
            help: false,
            should_quit: false,
            refresh_in_flight: false,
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

    /// Banner shows while preparation or any PR fetch is in flight.
    pub fn banner_visible(&self) -> bool {
        self.init_in_flight || self.refresh_in_flight
    }

    fn push_log(&mut self, level: LogLevel, pr: Option<u64>, message: impl Into<String>) {
        self.logs.push_back(LogEntry::new(level, pr, message));
        if self.logs.len() > 2000 {
            self.logs.pop_front();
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

    pub fn evaluation_of(&self, n: u64) -> Option<Evaluation> {
        self.evaluations.get(&n).cloned()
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
        match f {
            Filter::NeedsAttention => ev.map(|e| e.is_actionable()).unwrap_or(false),
            Filter::CiFailed => ev
                .map(|e| {
                    e.reasons
                        .iter()
                        .any(|r| matches!(r, ActionableReason::CiFailure { .. }))
                })
                .unwrap_or(false),
            Filter::Conflict => ev
                .map(|e| {
                    e.reasons
                        .iter()
                        .any(|r| matches!(r, ActionableReason::Conflict))
                })
                .unwrap_or(false),
            Filter::PendingReview => {
                ev.map(|e| e.carry_over).unwrap_or(false)
                    || tracker
                        .map(|t| t.phase == Phase::WaitingReReview)
                        .unwrap_or(false)
                    || pr.review_decision == ReviewDecision::ReviewRequired
            }
            Filter::Waiting => {
                pr.has_pending_current_checks()
                    || pr.mergeable == Mergeable::Unknown
                    || tracker.map(|t| t.is_settling()).unwrap_or(false)
                    || tracker
                        .map(|t| matches!(t.phase, Phase::WaitingMerge | Phase::WaitingReReview))
                        .unwrap_or(false)
            }
            Filter::Mergeable => pr.mergeable == Mergeable::Mergeable,
            Filter::Draft => pr.is_draft,
            Filter::InProgress => self.has_active_worker(pr.number),
        }
    }

    pub fn filtered_prs(&self) -> Vec<&PullRequestSnapshot> {
        let q = self.search.to_lowercase();
        let mut out: Vec<&PullRequestSnapshot> = self
            .prs
            .iter()
            .filter(|pr| {
                if !self.filters.iter().all(|f| self.filter_matches(*f, pr)) {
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

    pub fn selected_worker(&self) -> Option<&WorkerInfo> {
        let running: Vec<&WorkerInfo> = self
            .workers
            .iter()
            .filter(|w| w.status.is_running())
            .collect();
        running
            .get(self.worker_selected.min(running.len().saturating_sub(1)))
            .copied()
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
                status_message: scratch.status_message.clone(),
                logs: scratch.logs.iter().cloned().collect(),
            };
            let _ = tx.send(PrepMsg::Done(Box::new(outcome)));
        });
    }

    fn apply_prep_outcome(&mut self, out: PrepOutcome) {
        self.init_in_flight = false;
        self.deps = out.deps;
        self.repo = out.repo;
        self.storage = out.storage;
        self.settings = out.settings;
        for (n, t) in out.trackers {
            self.trackers.insert(n, t);
        }
        self.client = out.client;
        self.me = out.me;
        self.fatal_error = out.fatal_error;
        if out.status_message.is_some() {
            self.status_message = out.status_message;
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
        if self.deps.all_present() {
            self.log_info(None, format!("dependencies ok: {}", self.deps.summary()));
        } else {
            self.log_error(
                None,
                format!(
                    "missing dependencies: {} (install git/gh/OpenCode and authenticate gh)",
                    self.deps.summary()
                ),
            );
            self.status_message = Some("⚠ dependency missing — see Logs".into());
        }
        self.set_prep_stage(PrepStage::DiscoveringRepo);
        self.try_discover().await;
        self.set_prep_stage(PrepStage::Ready);
    }

    async fn try_discover(&mut self) {
        // Load global settings first so defaults survive repo failures.
        if self.repo.is_none() {
            if let Ok(s) = Storage::global().load() {
                self.settings = s.settings;
            }
        }
        match discover(self.runner.as_ref(), &self.cwd).await {
            Ok(disc) => {
                let repo_id = disc.repo.clone();
                self.repo = Some(disc);
                self.storage = Storage::for_repo(&repo_id);
                // Recovery: load episode/dedup state; clean orphan worktrees;
                // never resume old dispatch intent.
                self.set_prep_stage(PrepStage::LoadingState);
                match self.storage.load() {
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
                                        crate::git::worktree::unregister_worktree(
                                            self.runner.as_ref(),
                                            &repo_root,
                                            &p,
                                        )
                                        .await;
                                        self.log_info(
                                            rec.pr_number.into(),
                                            format!(
                                                "unregistered orphan worktree {}; directory deletion scheduled in background",
                                                p.display()
                                            ),
                                        );
                                        let cleanup_log =
                                            self.storage.logs_dir().join("cleanup.log");
                                        let dest = p.clone();
                                        tokio::spawn(async move {
                                            let _ = tokio::fs::create_dir_all(
                                                cleanup_log.parent().unwrap_or(&cleanup_log),
                                            )
                                            .await;
                                            let res = tokio::task::spawn_blocking(move || {
                                                crate::git::worktree::delete_worktree_dir(&dest)
                                            })
                                            .await;
                                            let line = match res {
                                                Ok(Ok(())) => {
                                                    format!("deleted orphan {}", p.display())
                                                }
                                                Ok(Err(e)) => format!(
                                                    "FAILED deleting orphan {}: {e}",
                                                    p.display()
                                                ),
                                                Err(e) => format!(
                                                    "cleanup task for {} failed: {e}",
                                                    p.display()
                                                ),
                                            };
                                            use std::io::Write as _;
                                            if let Ok(mut f) = std::fs::OpenOptions::new()
                                                .create(true)
                                                .append(true)
                                                .open(&cleanup_log)
                                            {
                                                let _ = writeln!(f, "{line}");
                                            }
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
                        self.status_message = Some("⚠ state file error — see Logs".into());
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
                            self.status_message = Some("⚠ gh auth failed — see Logs".into());
                        }
                    }
                }
            }
            Err(e) => {
                self.fatal_error = Some(format!("{e}\n\nRun Prloom inside a cloned GitHub repository (upstream/origin remote required)."));
                self.log_error(None, format!("repository discovery failed: {e}"));
            }
        }
    }

    fn spawn_refresh(&mut self, tx: &mpsc::UnboundedSender<RefreshMsg>) {
        if self.refresh_in_flight {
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
                self.status_message = Some("⚠ GitHub refresh failed — state stale".into());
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
                self.prs = prs;
                // Evaluate + auto-dispatch decisions.
                let me = self.me.clone().unwrap_or_default();
                let mut to_enqueue: Vec<u64> = Vec::new();
                for pr_owned in self.prs.clone() {
                    let pr = &pr_owned;
                    let ev = evaluate(pr, &me);
                    self.evaluations.insert(pr.number, ev.clone());
                    let has_worker = self.has_active_worker(pr.number);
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
        let snapshot = match msg.result {
            Err(e) => {
                self.log_warn(Some(msg.pr_number), format!("queue start cancelled for PR #{}: targeted refresh failed ({e}); not counted", msg.pr_number));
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
            let ev = evaluate(&snapshot, self.me.as_deref().unwrap_or(""));
            self.evaluations.insert(snapshot.number, ev.clone());
            let ctx = DecideCtx {
                me: self.me.clone().unwrap_or_default(),
                fresh: true,
                has_active_worker: self
                    .workers
                    .iter()
                    .any(|w| w.pr_number == snapshot.number && w.status.is_running()),
                auto_limit: self.settings.auto_round_limit,
                auto_resolve_enabled: self.settings.auto_resolve_enabled,
                now: Utc::now(),
            };
            let tracker = self
                .trackers
                .entry(snapshot.number)
                .or_insert_with(|| TrackerState::new(snapshot.number));
            match decide(tracker, &snapshot, &ev, &ctx, msg.source) {
                Decision::Dispatch => {
                    self.start_worker(snapshot, ev, msg.source, worker_tx);
                }
                Decision::Wait(why) => {
                    self.log_info(
                        Some(msg.pr_number),
                        format!(
                            "queue start cancelled for PR #{}: {why} (not counted)",
                            msg.pr_number
                        ),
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
            self.prs.retain(|p| p.number != snapshot.number);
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
        let worktree_path = self
            .storage
            .worktrees_dir()
            .join(format!("pr{}-{}-{stamp}", pr.number, wid));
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
            finished_round: tracker_round,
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
        };
        let cancel = info.cancel.clone();
        let tail = info.tail.clone();
        self.workers.push(info);
        self.log_info(
            Some(pr.number),
            format!(
                "worker {wid} preparing for PR #{} via {}",
                pr.number,
                source.label()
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
                if let Some(pos) = self.workers.iter().position(|w| w.id == worker_id) {
                    self.workers.remove(pos);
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
                self.status_message = Some(format!("PR #{pr_number}: {}", outcome.stop_reason()));
                self.save_state();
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
            self.status_message = Some("No PR selected".into());
            return;
        };
        if self.client.is_none() {
            self.status_message =
                Some("No GitHub client (repository/deps problem) — see Logs".into());
            return;
        }
        if self.stale || self.last_refresh.is_none() {
            self.status_message = Some("Refresh first (f) — stale state never dispatches".into());
            self.log_warn(
                Some(pr.number),
                "manual resolve refused: stale state".to_string(),
            );
            return;
        }
        let ev = self.evaluation_of(pr.number).unwrap_or_else(|| {
            let e = evaluate(&pr, self.me.as_deref().unwrap_or(""));
            e
        });
        let ctx = DecideCtx {
            me: self.me.clone().unwrap_or_default(),
            fresh: true,
            has_active_worker: self.has_active_worker(pr.number),
            auto_limit: self.settings.auto_round_limit,
            auto_resolve_enabled: self.settings.auto_resolve_enabled,
            now: Utc::now(),
        };
        let tracker = self
            .trackers
            .entry(pr.number)
            .or_insert_with(|| TrackerState::new(pr.number));
        match decide(tracker, &pr, &ev, &ctx, DispatchSource::Manual) {
            Decision::Dispatch => {
                self.enqueue(pr.number, DispatchSource::Manual, ev);
                self.status_message = Some(format!("PR #{} queued (manual)", pr.number));
                self.spawn_revalidations(reval_tx);
            }
            Decision::Wait(why) => {
                self.status_message = Some(format!("PR #{}: {why}", pr.number));
                self.log_warn(
                    Some(pr.number),
                    format!("manual resolve refused for PR #{}: {why}", pr.number),
                );
            }
        }
    }

    fn cancel_selected_worker(&mut self) {
        if let Some(w) = self.selected_worker() {
            let id = w.id.clone();
            let prn = w.pr_number;
            w.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(wm) = self.workers.iter_mut().find(|w| w.id == id) {
                wm.status = WorkerStatus::Cancelling;
            }
            self.log_warn(Some(prn), format!("cancelling worker {id} for PR #{prn} (running worker counts as a used round; same signature suppressed)"));
            self.status_message = Some(format!("cancelling {id}…"));
            return;
        }
        if let Some(q) = self.queue.first().cloned() {
            self.queue.remove(0);
            self.log_warn(
                Some(q.pr_number),
                format!(
                    "cancelled queued worker for PR #{} (not counted)",
                    q.pr_number
                ),
            );
            self.status_message = Some(format!("cancelled queued PR #{}", q.pr_number));
        }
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
                "auto-resolve ON: automatic dispatch resumed (episode budgets/dedup unchanged)",
            );
            self.status_message = Some("AUTO ON — automatic dispatch resumed".into());
            self.spawn_refresh(refresh_tx);
        } else {
            self.log_info(
                None,
                "auto-resolve OFF: no new automatic dispatch; running workers finish, queued auto workers will be dropped at revalidation (not counted), manual r still works",
            );
            self.status_message = Some("AUTO OFF — manual only (r still works)".into());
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
            1 => {
                let v = self.settings.worker_concurrency as i64 + delta;
                self.settings.worker_concurrency = v.clamp(1, 16) as usize;
            }
            2 => {
                let v = self.settings.auto_round_limit as i64 + delta;
                self.settings.auto_round_limit = v.clamp(0, 20) as u32;
            }
            3 => {
                let v = self.settings.poll_interval_seconds as i64 + delta * 5;
                self.settings.poll_interval_seconds = v.clamp(5, 3600) as u64;
                self.next_poll = tokio::time::Instant::now()
                    + Duration::from_secs(self.settings.poll_interval_seconds);
            }
            _ => {
                let v = self.settings.settlement_timeout_minutes as i64 + delta * 5;
                self.settings.settlement_timeout_minutes = v.clamp(1, 1440) as u64;
            }
        }
        self.settings.sanitize();
        self.save_state();
        self.log_info(
            None,
            format!(
                "settings updated: auto_resolve={} concurrency={} auto_limit={} poll={}s settlement_timeout={}m",
                if self.settings.auto_resolve_enabled {
                    "on"
                } else {
                    "off"
                },
                self.settings.worker_concurrency,
                self.settings.auto_round_limit,
                self.settings.poll_interval_seconds,
                self.settings.settlement_timeout_minutes
            ),
        );
        self.spawn_revalidations(reval_tx);
    }

    fn open_selected_pr(&self) {
        if let Some(pr) = self.selected_pr() {
            let url = pr.url.clone();
            #[cfg(windows)]
            {
                let _ = std::process::Command::new("rundll32")
                    .args(["url.dll,FileProtocolHandler", &url])
                    .spawn();
            }
            #[cfg(target_os = "macos")]
            {
                let _ = std::process::Command::new("open").arg(&url).spawn();
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
            }
        }
    }

    async fn handle_key(
        &mut self,
        key: KeyEvent,
        reval_tx: &mpsc::UnboundedSender<RevalMsg>,
        refresh_tx: &mpsc::UnboundedSender<RefreshMsg>,
        prep_tx: &mpsc::UnboundedSender<PrepMsg>,
    ) {
        // While preparation runs, only quit is honored: applying the
        // outcome would clobber anything toggled against defaults.
        if self.init_in_flight {
            if key.code == KeyCode::Char('q') {
                self.should_quit = true;
            }
            return;
        }
        if self.search_active {
            match key.code {
                KeyCode::Enter | KeyCode::Esc => self.search_active = false,
                KeyCode::Backspace => {
                    self.search.pop();
                    self.selected = 0;
                }
                KeyCode::Char(c) => {
                    self.search.push(c);
                    self.selected = 0;
                }
                _ => {}
            }
            return;
        }
        if self.fatal_error.is_some() {
            match key.code {
                KeyCode::Char('q') => self.should_quit = true,
                KeyCode::Char('r') => {
                    self.spawn_prep(prep_tx);
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Char('?') => {
                self.help = !self.help;
                return;
            }
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('1') => self.tab = Tab::Dashboard,
            KeyCode::Char('2') => self.tab = Tab::InProgress,
            KeyCode::Char('3') => self.tab = Tab::Logs,
            KeyCode::Char('4') => self.tab = Tab::Settings,
            KeyCode::Tab => self.tab = self.tab.next(),
            KeyCode::BackTab => self.tab = self.tab.prev(),
            _ => {}
        }
        if self.help {
            return;
        }
        match self.tab {
            Tab::Dashboard => self.handle_dashboard_key(key, reval_tx, refresh_tx),
            Tab::InProgress => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.worker_selected = self.worker_selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.worker_selected += 1;
                }
                KeyCode::Enter => self.show_full_log = !self.show_full_log,
                KeyCode::Char('x') | KeyCode::Char('c') => self.cancel_selected_worker(),
                _ => {}
            },
            Tab::Logs => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.log_scroll += 1,
                KeyCode::Down | KeyCode::Char('j') => {
                    self.log_scroll = self.log_scroll.saturating_sub(1)
                }
                KeyCode::Char('p') => {
                    self.log_filter_pr = self.selected_pr().map(|p| p.number);
                    self.log_scroll = 0;
                }
                KeyCode::Char('a') => {
                    self.log_filter_pr = None;
                    self.log_scroll = 0;
                }
                _ => {}
            },
            Tab::Settings => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.settings_selected = self.settings_selected.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.settings_selected = (self.settings_selected + 1).min(4)
                }
                KeyCode::Left => self.adjust_setting(-1, reval_tx, refresh_tx),
                KeyCode::Right => self.adjust_setting(1, reval_tx, refresh_tx),
                KeyCode::Enter if self.settings_selected == 0 => {
                    self.toggle_auto_resolve(reval_tx, refresh_tx)
                }
                _ => {}
            },
        }
    }

    fn handle_dashboard_key(
        &mut self,
        key: KeyEvent,
        reval_tx: &mpsc::UnboundedSender<RevalMsg>,
        refresh_tx: &mpsc::UnboundedSender<RefreshMsg>,
    ) {
        let len = self.filtered_prs().len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if len > 0 {
                    self.selected = (self.selected + 1).min(len - 1);
                }
            }
            KeyCode::Enter => self.detail_expanded = !self.detail_expanded,
            KeyCode::Char('r') => self.manual_resolve(reval_tx),
            KeyCode::Char('A') => self.toggle_auto_resolve(reval_tx, refresh_tx),
            KeyCode::Char('f') | KeyCode::F(5) => {
                self.spawn_refresh(refresh_tx);
                self.status_message = Some("refreshing…".into());
            }
            KeyCode::Char('o') => self.open_selected_pr(),
            KeyCode::Char('/') => {
                self.search_active = true;
            }
            KeyCode::Char(' ') => {
                self.filters.clear();
                self.selected = 0;
            }
            KeyCode::Char(c) => {
                let f = match c {
                    'n' => Some(Filter::NeedsAttention),
                    'i' => Some(Filter::CiFailed),
                    'c' => Some(Filter::Conflict),
                    'p' => Some(Filter::PendingReview),
                    'w' => Some(Filter::Waiting),
                    'm' => Some(Filter::Mergeable),
                    'd' => Some(Filter::Draft),
                    'g' => Some(Filter::InProgress),
                    _ => None,
                };
                if let Some(f) = f {
                    if !self.filters.insert(f) {
                        self.filters.remove(&f);
                    }
                    self.selected = 0;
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
        std::thread::spawn(move || loop {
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
        });

        let (refresh_tx, mut refresh_rx) = mpsc::unbounded_channel::<RefreshMsg>();
        let (reval_tx, mut reval_rx) = mpsc::unbounded_channel::<RevalMsg>();
        let (worker_tx, mut worker_rx) = mpsc::unbounded_channel::<WorkerEvent>();
        let (prep_tx, mut prep_rx) = mpsc::unbounded_channel::<PrepMsg>();

        self.spawn_prep(&prep_tx);

        loop {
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
                        }
                    }
                }
                Some(key) = key_rx.recv() => {
                    self.handle_key(key, &reval_tx, &refresh_tx, &prep_tx).await;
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
                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                    self.tick = self.tick.wrapping_add(1);
                    if self.client.is_some() && !self.refresh_in_flight && tokio::time::Instant::now() >= self.next_poll {
                        self.spawn_refresh(&refresh_tx);
                    }
                    // Clamp worker selection.
                    let running = self.workers.iter().filter(|w| w.status.is_running()).count();
                    if running == 0 { self.worker_selected = 0; }
                    self.worker_selected = self.worker_selected.min(running.saturating_sub(1));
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
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
