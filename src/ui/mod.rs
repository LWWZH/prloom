use crate::app::{App, Filter, PrepStage, WorktreeKind, SHUTDOWN_GRACE};
use crate::domain::*;
use crate::logging::event::LogLevel;
use crate::tracking::engine::Phase;
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap},
    Frame,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Dashboard,
    InProgress,
    Logs,
    Settings,
}

impl Tab {
    pub fn next(self) -> Tab {
        match self {
            Tab::Dashboard => Tab::InProgress,
            Tab::InProgress => Tab::Logs,
            Tab::Logs => Tab::Settings,
            Tab::Settings => Tab::Dashboard,
        }
    }
    pub fn prev(self) -> Tab {
        match self {
            Tab::Dashboard => Tab::Settings,
            Tab::Settings => Tab::Logs,
            Tab::Logs => Tab::InProgress,
            Tab::InProgress => Tab::Dashboard,
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Tab::Dashboard => "Dashboard",
            Tab::InProgress => "In Progress",
            Tab::Logs => "Logs",
            Tab::Settings => "Settings",
        }
    }
}

fn styled_block(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            title.to_string(),
            Style::default().add_modifier(Modifier::BOLD),
        ))
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else if max > 3 {
        format!("{}...", s.chars().take(max - 3).collect::<String>())
    } else {
        s.chars().take(max).collect()
    }
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Collapsible progress banner under the header/tab bar, shown while
/// preparation or a PR fetch is in flight. Replaces the old startup
/// splash: the normal TUI renders from the first frame and this
/// strip carries the stage, counts, elapsed time, and a bar.
fn draw_banner(frame: &mut Frame, app: &App, area: Rect) {
    let spinner = SPINNER[(app.tick % 10) as usize];
    let (title, line, percent) = if app.init_in_flight {
        let p = app.prep_snapshot();
        (
            " Preparation — not ready ",
            format!("{spinner} {}  ·  {}s", p.label(), p.elapsed_secs()),
            p.percent(),
        )
    } else if app.shutting_down {
        let running = app.workers.iter().filter(|w| w.status.is_running()).count();
        let elapsed = app
            .shutdown_started_at
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        let percent = ((elapsed * 100) / SHUTDOWN_GRACE.as_secs().max(1)).min(100) as u16;
        (
            " Shutting down ",
            format!("{spinner} Stopping {running} worker(s)…  ·  {elapsed}s  ·  q again to force"),
            percent,
        )
    } else {
        match app.fetch_snapshot() {
            Some(f) => (
                " Fetching PRs ",
                format!("{spinner} {}  ·  {}s", f.label(), f.elapsed_secs()),
                f.percent(),
            ),
            None => (" Fetching PRs ", format!("{spinner} 正在拉取 PR…"), 10),
        }
    };
    let block = styled_block(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(inner);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            line,
            Style::default().add_modifier(Modifier::BOLD),
        ))),
        rows[0],
    );
    frame.render_widget(
        Gauge::default()
            .percent(percent)
            .label(format!("{percent}%"))
            .gauge_style(Style::default().fg(Color::Cyan)),
        rows[1],
    );
}

pub fn draw(frame: &mut Frame, app: &App) {
    let size = frame.area();
    if let Some(err) = &app.fatal_error {
        let p = Paragraph::new(vec![
            Line::from(Span::styled("Prloom cannot start in this directory", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD))),
            Line::from(""),
            Line::from(err.clone()),
            Line::from(""),
            Line::from("Prloom must run inside a cloned GitHub repository with an `upstream` or `origin` remote."),
            Line::from("Press `r` to retry detection, `q` to quit."),
        ])
        .block(styled_block(" Repository error "))
        .wrap(Wrap { trim: false });
        frame.render_widget(p, size);
        return;
    }

    let banner = app.banner_visible();
    // header / tabs / status bar / [banner] / body / footer. The
    // status row is always present (1 line, full width) so action
    // feedback is never clipped behind the header line.
    let mut constraints = vec![
        Constraint::Length(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ];
    if banner {
        constraints.push(Constraint::Length(4));
    }
    constraints.push(Constraint::Min(5));
    constraints.push(Constraint::Length(3));
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(size);

    frame.render_widget(header(app), chunks[0]);
    frame.render_widget(tab_bar(app), chunks[1]);
    draw_status_bar(frame, app, chunks[2]);
    let (body_idx, footer_idx) = if banner { (4, 5) } else { (3, 4) };
    if banner {
        draw_banner(frame, app, chunks[3]);
    }
    match app.tab {
        Tab::Dashboard => draw_dashboard(frame, app, chunks[body_idx]),
        Tab::InProgress => draw_in_progress(frame, app, chunks[body_idx]),
        Tab::Logs => draw_logs(frame, app, chunks[body_idx]),
        Tab::Settings => draw_settings(frame, app, chunks[body_idx]),
    }
    frame.render_widget(footer(app), chunks[footer_idx]);

    if app.help {
        draw_help(frame, size);
    }
    if app.show_cleanup_confirm {
        draw_cleanup_confirm(frame, app, size);
    }
}

/// Dedicated 1-line status bar under the tab bar: confirms every
/// action (queued/refused resolve, AUTO ON↔OFF transition, ignored
/// keys) at full width so feedback is never clipped off the header
/// line. ⚠ warnings are yellow/bold; AUTO transitions are
/// green (→ ON) / yellow (→ OFF); other info is cyan. With no
/// message it shows a quiet ready hint instead of a blank row.
fn draw_status_bar(frame: &mut Frame, app: &App, area: Rect) {
    let width = area.width as usize;
    let (text, style) = match &app.status_message {
        Some(msg) if msg.starts_with('⚠') => (
            msg.clone(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Some(msg) if msg.starts_with("AUTO:") && msg.contains("→ ON") => (
            msg.clone(),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Some(msg) if msg.starts_with("AUTO:") && msg.contains("→ OFF") => (
            msg.clone(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Some(msg) => (msg.clone(), Style::default().fg(Color::Cyan)),
        None => (
            format!(
                "Ready · auto {} (A toggles, a on Dashboard) · r resolve · f refresh · ? help",
                if app.settings.auto_resolve_enabled {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            Style::default().fg(Color::DarkGray),
        ),
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(truncate(&text, width), style))),
        area,
    );
}

fn header(app: &App) -> Paragraph<'_> {
    let repo = app
        .repo
        .as_ref()
        .map(|r| r.repo.full())
        .unwrap_or_else(|| "-".into());
    let me = app.me.as_deref().unwrap_or("@me");
    let needs = app
        .prs
        .iter()
        .filter(|p| {
            app.evaluation_of(p.number)
                .map(|e| e.is_actionable())
                .unwrap_or(false)
        })
        .count();
    let refresh = if app.refresh_in_flight && app.last_refresh.is_none() {
        "正在拉取 PR…".to_string()
    } else if app.stale {
        format!(
            "STALE (last ok {})",
            app.last_refresh
                .map(|t| t.format("%H:%M:%S").to_string())
                .unwrap_or_else(|| "-".into())
        )
    } else if app.refresh_in_flight {
        "正在刷新…".to_string()
    } else {
        format!(
            "updated {}",
            app.last_refresh
                .map(|t| t.format("%H:%M:%S").to_string())
                .unwrap_or_else(|| "-".into())
        )
    };
    let running = app.workers.iter().filter(|w| w.status.is_running()).count();
    let line1 = Line::from(vec![
        Span::styled(
            format!("Prloom · {repo} · @{me} "),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "· {} PRs · {needs} need attention · workers {running}/{} · queue {}",
            app.prs.len(),
            app.settings.worker_concurrency,
            app.queue.len()
        )),
    ]);
    let auto_span = if app.settings.auto_resolve_enabled {
        Span::styled(
            "AUTO ON  ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            "AUTO OFF — MANUAL ONLY  ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    };
    let mut line2_spans = vec![Span::raw(format!("Refresh: {refresh}  ")), auto_span];
    let checking_deps =
        app.init_in_flight && matches!(app.prep_snapshot().stage, PrepStage::CheckingDeps);
    if checking_deps {
        // DepsStatus is still the all-None default; don't flash a
        // false MISSING warning on the first frames.
        line2_spans.push(Span::styled(
            "Deps: checking… ",
            Style::default().fg(Color::DarkGray),
        ));
    } else if !app.deps.all_present() {
        line2_spans.push(Span::styled(
            format!("Deps: {} — see Logs/Settings ", app.deps.summary()),
            Style::default().fg(Color::Yellow),
        ));
    } else {
        line2_spans.push(Span::styled(
            format!("Deps: {} ", app.deps.summary()),
            Style::default().fg(Color::DarkGray),
        ));
    }
    Paragraph::new(vec![line1, Line::from(line2_spans)]).block(styled_block(""))
}

fn tab_bar(app: &App) -> Paragraph<'_> {
    let tabs = [Tab::Dashboard, Tab::InProgress, Tab::Logs, Tab::Settings];
    let mut spans = Vec::new();
    for (i, t) in tabs.iter().enumerate() {
        let extra = match t {
            Tab::InProgress => format!(
                " ({}/{})",
                app.workers.iter().filter(|w| w.status.is_running()).count(),
                app.queue.len()
            ),
            _ => String::new(),
        };
        let label = format!(" [{}] {}{extra} ", i + 1, t.label());
        let style = if *t == app.tab {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        spans.push(Span::styled(label, style));
    }
    Paragraph::new(Line::from(spans))
}

fn footer(app: &App) -> Paragraph<'_> {
    let stale = if app.stale {
        " STATE STALE — auto dispatch paused "
    } else {
        ""
    };
    let keys = if app.search_active {
        "Search: type to filter · Enter/Esc to finish"
    } else {
        match app.tab {
            Tab::Dashboard => "↑↓ select · Enter detail · r resolve · A/a auto on/off · f refresh · o open PR · / search · 1-4 tabs · ? help · C cleanup · q quit",
            Tab::InProgress => "↑↓ select · r resolve · A auto on/off · x cancel worker · Enter toggle log · 1-4 tabs · ? help · C cleanup · q quit",
            Tab::Logs => "↑↓ scroll · r resolve · A auto on/off · p filter by selected PR · a all logs · 1-4 tabs · ? help · C cleanup · q quit",
            Tab::Settings => "↑↓ select · ←→ adjust · r resolve · A auto on/off · 1-4 tabs · ? help · C cleanup · q quit",
        }
    };
    Paragraph::new(vec![
        Line::from(Span::styled(
            format!("{keys}{stale}"),
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::raw(format!(
            "auto {} (A toggles; a on Dashboard) · poll {}s · auto rounds ≤{} · settling timeout {}m",
            if app.settings.auto_resolve_enabled {
                "ON"
            } else {
                "OFF"
            },
            app.settings.poll_interval_seconds,
            app.settings.auto_round_limit,
            app.settings.settlement_timeout_minutes
        ))),
    ])
    .block(styled_block(""))
}

const FILTERS: [Filter; 8] = [
    Filter::NeedsAttention,
    Filter::CiFailed,
    Filter::Conflict,
    Filter::PendingReview,
    Filter::Waiting,
    Filter::Mergeable,
    Filter::Draft,
    Filter::InProgress,
];

fn draw_dashboard(frame: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(4),
            Constraint::Length(if app.detail_expanded { 14 } else { 9 }),
        ])
        .split(area);

    // Filter chips with counts.
    let mut spans: Vec<Span> = Vec::new();
    let all_active = app.filters.is_empty();
    let all_style = if all_active {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    spans.push(Span::styled(
        format!(" [All:{}] ", app.prs.len()),
        all_style,
    ));
    for f in FILTERS {
        let count = app.prs.iter().filter(|p| app.filter_matches(f, p)).count();
        let active = app.filters.contains(&f);
        let style = if active {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else if count > 0 {
            Style::default().fg(Color::White)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let mark = if active { "*" } else { "" };
        spans.push(Span::styled(
            format!(" [{}{mark}:{}] ", f.label(), count),
            style,
        ));
    }
    if !app.search.is_empty() {
        spans.push(Span::styled(
            format!(" search:\"{}\" ", app.search),
            Style::default().fg(Color::Cyan),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), chunks[0]);

    let filtered = app.filtered_prs();
    let width = chunks[1].width as usize;
    let mut items: Vec<ListItem> = Vec::new();
    if filtered.is_empty() {
        let loading = app.prs.is_empty() && (app.refresh_in_flight || app.last_refresh.is_none());
        let dots = ".".repeat(((app.now().timestamp() % 4) + 1) as usize);
        items.push(ListItem::new(if app.init_in_flight {
            "Preparing… — progress shown in the banner above.".to_string()
        } else if loading {
            format!("正在拉取 @me 的 Open PR{dots}（进度见上方 banner）")
        } else if app.prs.is_empty() {
            "No open @me PRs found. Press f to refresh.".to_string()
        } else {
            "No PRs match the current filters/search.".to_string()
        }));
    }
    for pr in &filtered {
        items.push(ListItem::new(Line::from(Span::raw(row_text(
            app,
            pr,
            width.saturating_sub(4),
        )))));
    }
    let mut state = ListState::default();
    if !filtered.is_empty() {
        state.select(Some(app.selected.min(filtered.len() - 1)));
    }
    let list = List::new(items)
        .block(styled_block(
            " Pull Requests (↑↓ · Enter detail · r resolve) ",
        ))
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_stateful_widget(list, chunks[1], &mut state);

    let detail = app
        .selected_pr()
        .map(|p| detail_text(app, p))
        .unwrap_or_else(|| "Select a PR…".to_string());
    frame.render_widget(
        Paragraph::new(detail)
            .block(styled_block(" Details "))
            .wrap(Wrap { trim: false }),
        chunks[2],
    );
}

fn row_text(app: &App, pr: &PullRequestSnapshot, width: usize) -> String {
    let ev = app.evaluation_of(pr.number);
    let tracker = app.trackers.get(&pr.number);
    let status = pr_status_label(app, pr);
    let failed = pr.failed_current_checks().len();
    let total = pr.current_checks().count();
    let checks = if failed > 0 {
        format!("✗{failed}/{total}")
    } else if pr.has_pending_current_checks() {
        format!("…{total}")
    } else {
        format!("✓{total}")
    };
    let rounds = tracker
        .map(|t| format!("{}/{}", t.auto_rounds_used, app.settings.auto_round_limit))
        .unwrap_or_else(|| format!("0/{}", app.settings.auto_round_limit));
    let worker = if app
        .workers
        .iter()
        .any(|w| w.pr_number == pr.number && w.status.is_running())
    {
        "Running"
    } else if app.queue.iter().any(|q| q.pr_number == pr.number) {
        "Queued"
    } else {
        "-"
    };
    let _ = ev;
    let draft = if pr.is_draft { " [draft]" } else { "" };
    let title_budget = width.saturating_sub(64).max(8);
    format!(
        "#{:<5} {}{} | {} ← {} | {} | checks {} | review {} | rounds {} | {}",
        pr.number,
        truncate(&pr.title, title_budget),
        draft,
        truncate(&pr.head_ref, 18),
        truncate(&pr.base_ref, 12),
        status,
        checks,
        pr.review_decision.label(),
        rounds,
        worker,
    )
}

pub fn pr_status_label(app: &App, pr: &PullRequestSnapshot) -> String {
    let tracker = app.trackers.get(&pr.number);
    if let Some(t) = tracker {
        if t.is_settling() {
            let to = if t.settling_timed_out(app.now(), app.settings.settlement_timeout_minutes) {
                "Settling Timeout"
            } else {
                "Settling"
            };
            return to.to_string();
        }
        match t.phase {
            Phase::WaitingReReview => return "Waiting ReReview".into(),
            Phase::WaitingMerge => return "Waiting Merge".into(),
            Phase::Exhausted
                if app
                    .evaluation_of(pr.number)
                    .map(|e| e.is_actionable())
                    .unwrap_or(false) =>
            {
                return "Needs Attention (budget exhausted)".into();
            }
            _ => {}
        }
    }
    let ev = app.evaluation_of(pr.number);
    if ev.map(|e| e.is_actionable()).unwrap_or(false) {
        return "Needs Attention".into();
    }
    if pr.has_pending_current_checks() {
        return "Waiting CI".into();
    }
    if pr.mergeable == Mergeable::Unknown {
        return "Waiting (mergeable unknown)".into();
    }
    if pr.mergeable == Mergeable::Mergeable
        && pr.review_decision != ReviewDecision::ChangesRequested
    {
        return "Mergeable".into();
    }
    "Waiting".into()
}

fn detail_text(app: &App, pr: &PullRequestSnapshot) -> String {
    let ev = app.evaluation_of(pr.number);
    let tracker = app.trackers.get(&pr.number);
    let mut s = String::new();
    s.push_str(&format!("#{} {} {}\n", pr.number, pr.title, pr.url));
    s.push_str(&format!(
        "Head {} @ {} ({}/{}) ← Base {} · {} · draft={} · mergeable={} ({}) · review={}\n",
        pr.head_ref,
        &pr.head_sha[..pr.head_sha.len().min(10)],
        pr.head_owner.as_deref().unwrap_or("-"),
        pr.head_repo.as_deref().unwrap_or("-"),
        pr.base_ref,
        pr.state_label(),
        pr.is_draft,
        pr.mergeable.label(),
        pr.merge_state_status,
        pr.review_decision.label(),
    ));
    s.push_str(&format!(
        "Status: {} · pushable={} · details_ok={} · fetched {}\n",
        pr_status_label(app, pr),
        pr.head_can_push,
        pr.details_ok,
        pr.fetched_at.format("%H:%M:%S")
    ));
    match ev {
        Some(e) => {
            if e.is_actionable() {
                s.push_str(&format!(
                    "Actionable: {}\n",
                    e.reasons
                        .iter()
                        .map(|r| r.key())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            } else if e.carry_over {
                s.push_str(
                    "Actionable: none (old Request-Changes carry-over → Waiting ReReview)\n",
                );
            } else {
                s.push_str("Actionable: none\n");
            }
        }
        None => s.push_str("Actionable: not evaluated yet\n"),
    }
    if !pr.checks.is_empty() {
        let mut line = "Checks: ".to_string();
        for c in pr.current_checks() {
            let mark = if c.conclusion.is_failure() {
                "✗"
            } else if c.status == CheckStatus::Completed {
                "✓"
            } else {
                "…"
            };
            line.push_str(&format!("{mark}{} ", truncate(&c.name, 28)));
        }
        s.push_str(&line);
        s.push('\n');
        for c in pr.failed_current_checks() {
            s.push_str(&format!("  failed: {}\n", c.name));
        }
    }
    let eff = pr.effective_threads();
    if !eff.is_empty() {
        s.push_str(&format!(
            "Open review threads ({}): {}\n",
            eff.len(),
            eff.iter()
                .take(4)
                .map(|t| format!("{} by {}", t.path.as_deref().unwrap_or("?"), t.author))
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    if let Some(t) = tracker {
        s.push_str(&format!(
            "Episode {} · auto rounds {}/{} · manual extra {} · phase {}\n",
            t.episode,
            t.auto_rounds_used,
            app.settings.auto_round_limit,
            t.manual_extra_rounds,
            t.phase.label()
        ));
        if let Some(r) = &t.last_stop_reason {
            s.push_str(&format!("Stop/wait reason: {r}\n"));
        }
        if !t.last_dispatch_reasons.is_empty() {
            s.push_str(&format!(
                "Last dispatch: sha {} reasons [{}]\n",
                t.last_dispatch_sha.as_deref().unwrap_or("-"),
                t.last_dispatch_reasons.join(", ")
            ));
        }
        if t.is_settling() {
            let elapsed = t
                .settling_started_at
                .map(|st| app.now().signed_duration_since(st).num_minutes())
                .unwrap_or(0);
            s.push_str(&format!(
                "Settling since {}m (timeout {}m)\n",
                elapsed, app.settings.settlement_timeout_minutes
            ));
        }
        if !app.settings.auto_resolve_enabled {
            s.push_str("Auto-resolve: OFF (press A/a to enable · r to resolve manually)\n");
        }
    }
    s
}

fn draw_in_progress(frame: &mut Frame, app: &App, area: Rect) {
    let running: Vec<_> = app
        .workers
        .iter()
        .filter(|w| w.status.is_running())
        .collect();
    let list_h = if app.show_full_log { 6 } else { 8 };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(list_h),
            Constraint::Min(3),
            Constraint::Length(list_h),
            Constraint::Length(3),
        ])
        .split(area);

    let mut items: Vec<ListItem> = Vec::new();
    if running.is_empty() {
        items.push(ListItem::new("No running workers."));
    }
    for (i, w) in running.iter().enumerate() {
        let dur = w.duration(app.now());
        let line = format!(
            "{}. PR #{} · {} · {} · round {} · [{}] · {} · {}s · log {}",
            i + 1,
            w.pr_number,
            w.id,
            w.source.label(),
            w.round_label,
            w.reasons.join(","),
            w.status.label(),
            dur.num_seconds(),
            w.log_path.display(),
        );
        items.push(ListItem::new(truncate(&line, chunks[0].width as usize)));
    }
    let mut state = ListState::default();
    if !running.is_empty() {
        state.select(Some(app.worker_selected.min(running.len() - 1)));
    }
    frame.render_stateful_widget(
        List::new(items)
            .block(styled_block(&format!(
                " Running Workers ({}/{}) ",
                running.len(),
                app.settings.worker_concurrency
            )))
            .highlight_style(Style::default().bg(Color::DarkGray)),
        chunks[0],
        &mut state,
    );

    let mut qitems: Vec<ListItem> = Vec::new();
    if app.queue.is_empty() {
        qitems.push(ListItem::new("Queue empty. Entries are revalidated against fresh GitHub state right before starting."));
    }
    for (i, q) in app.queue.iter().enumerate() {
        qitems.push(ListItem::new(format!("{}. PR #{} · {} · enqueued {} · categories: {} · waiting for a free slot / revalidation", i + 1, q.pr_number, q.source.label(), q.enqueued_at.format("%H:%M:%S"), q.categories)));
    }
    frame.render_widget(
        List::new(qitems).block(styled_block(" Queued Workers (revalidated at start) ")),
        chunks[1],
    );

    draw_worktrees(frame, app, chunks[2]);

    let tail_text = app
        .selected_worker()
        .map(|w| {
            let tail = w.tail.lock().map(|t| t.clone()).unwrap_or_default();
            let shown: Vec<String> = if app.show_full_log {
                tail
            } else {
                tail.into_iter()
                    .rev()
                    .take(8)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect()
            };
            if shown.is_empty() {
                format!("(no output yet — full log at {})", w.log_path.display())
            } else {
                shown.join("\n")
            }
        })
        .unwrap_or_else(|| "Select a running worker to see its output tail.".to_string());
    frame.render_widget(
        Paragraph::new(tail_text)
            .block(styled_block(
                " Worker output (Enter: full tail · x: cancel) ",
            ))
            .wrap(Wrap { trim: false }),
        chunks[3],
    );
}

/// All Prloom-managed worktrees (under the storage root): live
/// workers, in-flight deletions, on-disk orphans, and git
/// registrations whose directory is gone. The user's own manual
/// git worktrees outside the storage root are never shown here.
fn draw_worktrees(frame: &mut Frame, app: &App, area: Rect) {
    let rows = app.worktree_rows();
    let count =
        |pred: &dyn Fn(&WorktreeKind) -> bool| rows.iter().filter(|r| pred(&r.kind)).count();
    let title = format!(
        " Worktrees ({}: {} running · {} deleting · {} orphan · {} missing) ",
        rows.len(),
        count(&|k| matches!(k, WorktreeKind::Running { .. })),
        count(&|k| matches!(k, WorktreeKind::Deleting)),
        count(&|k| matches!(k, WorktreeKind::Orphan)),
        count(&|k| matches!(k, WorktreeKind::RegisteredMissing)),
    );
    let width = area.width.saturating_sub(2) as usize;
    let mut items: Vec<ListItem> = Vec::new();
    if app.repo.is_none() {
        items.push(ListItem::new("(no repository loaded)"));
    } else if rows.is_empty() {
        if app.worktrees_scanned {
            items.push(ListItem::new("No Prloom worktrees on disk."));
        } else {
            items.push(ListItem::new("Scanning worktrees…"));
        }
    }
    for r in &rows {
        let name = r
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| r.path.display().to_string());
        let label = match &r.kind {
            WorktreeKind::Running {
                pr_number,
                worker_id,
            } => format!("PR #{pr_number} · {worker_id} · running"),
            WorktreeKind::Deleting => "deleting…".to_string(),
            WorktreeKind::Orphan => "orphan — press C to clean".to_string(),
            WorktreeKind::RegisteredMissing => {
                "registered — missing on disk (C prunes)".to_string()
            }
        };
        items.push(ListItem::new(truncate(&format!("{name} · {label}"), width)));
    }
    frame.render_widget(List::new(items).block(styled_block(&title)), area);
}

fn draw_logs(frame: &mut Frame, app: &App, area: Rect) {
    let filter = app
        .log_filter_pr
        .map(|n| format!("PR #{n}"))
        .unwrap_or_else(|| "all".into());
    let current: Vec<&crate::logging::event::LogEntry> = app
        .logs
        .iter()
        .rev()
        .filter(|e| app.log_filter_pr.map(|n| e.pr == Some(n)).unwrap_or(true))
        .collect();
    let height = area.height.saturating_sub(2) as usize;
    let start = app.log_scroll.min(current.len());
    let items: Vec<ListItem> = current
        .iter()
        .skip(start)
        .take(height.max(1))
        .map(|e| {
            let style = match e.level {
                LogLevel::Error => Style::default().fg(Color::Red),
                LogLevel::Warn => Style::default().fg(Color::Yellow),
                LogLevel::Info => Style::default().fg(Color::Gray),
            };
            ListItem::new(Line::from(Span::styled(
                truncate(&e.render(), area.width as usize),
                style,
            )))
        })
        .collect();
    frame.render_stateful_widget(
        List::new(items).block(styled_block(&format!(
            " Logs (newest first, filter: {filter}) — p: selected PR · a: all "
        ))),
        area,
        &mut ListState::default(),
    );
}

fn draw_settings(frame: &mut Frame, app: &App, area: Rect) {
    let s = &app.settings;
    let rows = [
        format!(
            "Auto-resolve workers: {}   (←→/Enter/A toggle, default OFF — OFF = manual r only)",
            if s.auto_resolve_enabled { "ON" } else { "OFF" }
        ),
        format!(
            "Worker concurrency: {}   (←→ adjust, default 3)",
            s.worker_concurrency
        ),
        format!(
            "Automatic round limit: {}   (←→ adjust, default 3)",
            s.auto_round_limit
        ),
        format!(
            "PR poll interval: {}s   (←→ adjust, default 15s)",
            s.poll_interval_seconds
        ),
        format!(
            "Settlement timeout: {}m (warning only, default 30m)",
            s.settlement_timeout_minutes
        ),
    ];
    let mut items: Vec<ListItem> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let style = if i == app.settings_selected {
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        items.push(ListItem::new(Line::from(Span::styled(
            format!("> {r}"),
            style,
        ))));
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(7), Constraint::Min(4)])
        .split(area);
    let mut state = ListState::default();
    state.select(Some(app.settings_selected));
    frame.render_stateful_widget(
        List::new(items)
            .block(styled_block(" Settings (saved immediately) "))
            .highlight_style(Style::default()),
        chunks[0],
        &mut state,
    );

    let repo = app.repo.as_ref();
    let lines = vec![
        format!(
            "Repository: {}",
            repo.map(|r| r.repo.full()).unwrap_or_else(|| "-".into())
        ),
        format!(
            "Remote source: {}",
            repo.map(|r| format!("{} ({})", r.remote_name, r.remote_url))
                .unwrap_or_else(|| "-".into())
        ),
        format!(
            "Local checkout: {}",
            repo.map(|r| r.root.display().to_string())
                .unwrap_or_else(|| "-".into())
        ),
        format!("State file: {}", app.storage.state_path().display()),
        format!("Logs dir: {}", app.storage.logs_dir().display()),
        format!("Worktree root: {}", app.storage.worktrees_dir().display()),
        format!(
            "git: {}",
            app.deps.git.clone().unwrap_or_else(|| app
                .deps
                .git_err
                .clone()
                .unwrap_or_else(|| "missing".into()))
        ),
        format!(
            "gh: {}",
            app.deps.gh.clone().unwrap_or_else(|| app
                .deps
                .gh_err
                .clone()
                .unwrap_or_else(|| "missing".into()))
        ),
        format!(
            "opencode: {}",
            app.deps.opencode.clone().unwrap_or_else(|| app
                .deps
                .opencode_err
                .clone()
                .unwrap_or_else(|| "missing".into()))
        ),
        format!("Logged in as: {}", app.me.as_deref().unwrap_or("-")),
    ];
    frame.render_widget(
        Paragraph::new(lines.join("\n"))
            .block(styled_block(" Read-only "))
            .wrap(Wrap { trim: false }),
        chunks[1],
    );
}

fn draw_cleanup_confirm(frame: &mut Frame, app: &App, size: Rect) {
    let area = centered(size, 78, 60);
    let width = area.width.saturating_sub(4) as usize;
    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(
            format!(
                "Remove {} orphan/stale Prloom worktree(s)?",
                app.pending_cleanup.len()
            ),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    for p in app.pending_cleanup.iter().take(8) {
        lines.push(Line::from(truncate(&p.display().to_string(), width)));
    }
    if app.pending_cleanup.len() > 8 {
        lines.push(Line::from(format!(
            "+{} more…",
            app.pending_cleanup.len() - 8
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(
        "Running workers' worktrees are never touched. Unfinished agent work in an orphan will be lost.",
    ));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "y confirm · n/Esc cancel",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(styled_block(" Cleanup worktrees (C) "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_help(frame: &mut Frame, size: Rect) {
    let area = centered(size, 78, 80);
    let text = "\
Prloom — @me PR tracker + OpenCode worker dispatcher

Tabs: 1 Dashboard · 2 In Progress · 3 Logs · 4 Settings (←→ adjust in Settings)

Dashboard: ↑↓/j/k select · Enter details · r manual Resolve (same gates as auto)
           A toggle auto-resolve (global, persisted, default OFF; lowercase a also works on Dashboard) · f/F5 refresh · o open PR
           / search (number/title/branches) · 1..8 filter chips toggle, All clears
In Progress: ↑↓ select · x cancel (queued: no round counted; running: counted, same-signature auto suppressed)
           The Worktrees pane lists all Prloom worktrees: running / deleting / orphan / missing.
Logs: ↑↓ scroll · p filter to selected PR · a show all (A still toggles auto-resolve)
Global: r resolve selected PR · A toggle auto-resolve (both work on every tab) · ? help · C cleanup · q quit
Status bar (under the tabs) confirms every action: AUTO ON↔OFF transitions, queued/refused
           resolves, and keys pressed while not ready. Info fades after ~10s; ⚠ warnings stick.
Cleanup: C scans Prloom worktrees and asks y/n before removing orphans + stale registrations
         (running workers excluded; unfinished agent work in an orphan is lost).
Quit: q or Ctrl+C stops workers first — running workers are cancelled (OpenCode process tree
      killed, outcome recorded), queued dropped; q again forces immediate exit.

Actionable = conflict (mergeable=CONFLICTING) · failed completed checks on current head SHA
         · Request-Changes review on current head SHA · unresolved non-outdated review threads (not yours)
Old-SHA Request-Changes = carry-over → Waiting ReReview (episode continues, budget not reset).

Post-push settlement: after a worker pushes, no new dispatch (auto or manual) until all
checks on the new head are terminal AND mergeable != UNKNOWN. 30m timeout only warns.

Auto-resolve OFF (A anywhere, a on Dashboard, or Settings row 1): no new automatic dispatch. Running workers
finish; queued auto workers are dropped at revalidation (not counted); manual r still
works. Polling, settlement, and episode bookkeeping continue, and budgets/dedup are
preserved — turning it back ON resumes the same episode (and refreshes immediately).

Rounds: auto budget default 3 per episode. First manual dispatch counts toward it;
manual extras beyond the budget are counted separately and never restore it.
A round counts only once OpenCode actually starts. Same head SHA + same reasons
never auto-redispatches after no-change/crash/cancel.

Worker prompt is minimal (`Resolve PR #N: <categories>`); the agent investigates
CI logs/reviews itself. Prloom never merges, approves, replies, or touches draft state,
and never force-pushes or pushes to the base branch.";
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(text)
            .block(styled_block(" Help (? to close) "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn centered(size: Rect, pct_x: u16, pct_y: u16) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - pct_y) / 2),
            Constraint::Percentage(pct_y),
            Constraint::Percentage((100 - pct_y) / 2),
        ])
        .split(size);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - pct_x) / 2),
            Constraint::Percentage(pct_x),
            Constraint::Percentage((100 - pct_x) / 2),
        ])
        .split(vertical[1])[1]
}

trait PrStateLabel {
    fn state_label(&self) -> &'static str;
}
impl PrStateLabel for PullRequestSnapshot {
    fn state_label(&self) -> &'static str {
        match self.state {
            PrState::Open => "OPEN",
            PrState::Closed => "CLOSED",
            PrState::Merged => "MERGED",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    use std::path::PathBuf;

    fn rendered_row(app: &App, width: u16, y: u16) -> String {
        let backend = TestBackend::new(width, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut row = String::new();
        for x in 0..width {
            row.push_str(buffer[(x, y)].symbol());
        }
        row
    }

    #[test]
    fn status_bar_shows_transition_at_narrow_width() {
        let mut app = App::new(PathBuf::from("."));
        app.status_message = Some("AUTO: ON → OFF — manual only (r still works)".into());
        // Status row: header (3) + tab bar (1) => y = 4, no banner up.
        let row = rendered_row(&app, 40, 4);
        assert!(
            row.contains("AUTO: ON → OFF"),
            "status must be visible, not clipped into the header: {row:?}"
        );
    }

    #[test]
    fn status_bar_shows_ready_hint_without_message() {
        let app = App::new(PathBuf::from("."));
        let row = rendered_row(&app, 80, 4);
        assert!(row.contains("Ready"), "ready hint: {row:?}");
        assert!(row.contains("auto OFF"), "ready hint shows state: {row:?}");
    }
}
