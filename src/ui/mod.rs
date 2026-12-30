use crate::app::{App, Filter, PrepStage, SHUTDOWN_GRACE, StatusKind, WorktreeKind};
use crate::config::settings::AutoResolveKind;
use crate::domain::*;
use crate::logging::event::LogLevel;
use crate::tracking::engine::Phase;
use crate::worker::backend::WorkerBackend;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, Borders, Clear, Gauge, HighlightSpacing, List, ListItem, ListState, Paragraph,
        Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap,
    },
};
use unicode_width::UnicodeWidthChar;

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

/// Display width of `s` (CJK chars count 2, unlike `chars().count()`).
fn text_width(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// Truncate to at most `max` display columns, with an ellipsis when
/// `max` leaves room for one.
pub(crate) fn truncate(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text_width(s) <= max {
        return s.to_string();
    }
    let budget = if max > 3 { max - 3 } else { max };
    let mut out = String::new();
    let mut used = 0usize;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(c);
        used += w;
    }
    if max > 3 {
        out.push_str("...");
    }
    out
}

const FETCHING_LABEL: &str = "Fetching PRs…";

/// Greedy word-wrap `text` to `width` display columns. Used where an
/// exact line count matters for scroll clamping (the help modal).
fn wrap_to_lines(text: &str, width: usize) -> Vec<String> {
    let width = width.max(10);
    let mut out: Vec<String> = Vec::new();
    for logical in text.lines() {
        if logical.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut line = String::new();
        for word in logical.split_whitespace() {
            let w = text_width(word);
            if w > width {
                if !line.is_empty() {
                    out.push(std::mem::take(&mut line));
                }
                let mut rest = word;
                while text_width(rest) > width {
                    let cut = truncate(rest, width + 1).trim_end_matches("...").len();
                    let cut = if cut == 0 { width } else { cut };
                    out.push(rest[..cut].to_string());
                    rest = &rest[cut..];
                }
                line = rest.to_string();
                continue;
            }
            if line.is_empty() {
                line = word.to_string();
            } else if text_width(&line) + 1 + w <= width {
                line.push(' ');
                line.push_str(word);
            } else {
                out.push(std::mem::take(&mut line));
                line = word.to_string();
            }
        }
        out.push(line);
    }
    out
}

/// Vertical scrollbar pinned to the right edge of `area` (the block
/// area; the bar overlays the border column, ratatui-style).
fn draw_scrollbar(frame: &mut Frame, area: Rect, total: usize, offset: usize, viewport: usize) {
    // Inset past the block's top/bottom borders so the thumb never
    // overwrites the corners.
    let area = if area.height > 2 {
        Rect {
            y: area.y + 1,
            height: area.height - 2,
            ..area
        }
    } else {
        area
    };
    if total <= viewport || area.width == 0 || area.height == 0 {
        return;
    }
    let mut state = ScrollbarState::new(total)
        .position(offset)
        .viewport_content_length(viewport);
    frame.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│")),
        area,
        &mut state,
    );
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Collapsible progress banner under the header/tab bar, shown while
/// preparation or a PR fetch is in flight. Replaces the old startup
/// splash: the normal TUI renders from the first frame and this
/// strip carries the stage, counts, elapsed time, and a bar.
fn draw_banner(frame: &mut Frame, app: &App, area: Rect, compact: bool) {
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
            None => (" Fetching PRs ", format!("{spinner} {FETCHING_LABEL}"), 10),
        }
    };
    let block = styled_block(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if compact {
        // One interior row in compact chrome: text carries the
        // percent instead of a separate gauge row.
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("{line} · {percent}%"),
                Style::default().add_modifier(Modifier::BOLD),
            ))),
            inner,
        );
        return;
    }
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
        let mut lines = vec![
            Line::from(Span::styled(
                "Prloom cannot start in this directory",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(err.clone()),
            Line::from(""),
            Line::from(
                "Prloom must run inside a cloned GitHub repository with an `upstream` or `origin` remote.",
            ),
            Line::from("Press `r` to retry detection, `q` to quit."),
        ];
        // Action keys answered in this state (A/a/f/o) set a status
        // message; the status bar is not drawn here, so surface it
        // in the fatal screen itself or the feedback is invisible.
        if let Some(msg) = &app.status_message {
            // Colour from the typed kind, exactly as the status bar
            // does; the message is folded in here because the fatal
            // screen replaces the normal chrome wholesale.
            let style = match app.status_kind {
                StatusKind::Warning | StatusKind::AutoOff => Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
                StatusKind::AutoOn => Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
                StatusKind::Info => Style::default().fg(Color::Cyan),
            };
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(msg.clone(), style)));
        }
        let p = Paragraph::new(lines)
            .block(styled_block(" Repository error "))
            .wrap(Wrap { trim: false });
        frame.render_widget(p, size);
        return;
    }

    let banner = app.banner_visible();
    // Compact chrome on short/narrow terminals: 1-line footer instead
    // of the 3-high block, and a 3-high banner (text only, no gauge).
    // The status row is always present (1 line, full width) so action
    // feedback is never clipped behind the header line.
    let compact = size.height < 30 || size.width < 100;
    let footer_compact = size.height < 30 || size.width < 140;
    let banner_h = if size.height < 30 { 3 } else { 4 };
    let footer_h = if footer_compact { 1 } else { 3 };
    // The header block needs 4 rows for its 2 text lines (3 rows
    // silently clipped line 2 — Refresh/AUTO/Deps were invisible).
    // Compact chrome merges it to one line in the usual 3 rows.
    let header_h = if compact { 3 } else { 4 };
    // header / tabs / status bar / [banner] / body / footer.
    let mut constraints = vec![
        Constraint::Length(header_h),
        Constraint::Length(1),
        Constraint::Length(1),
    ];
    if banner {
        constraints.push(Constraint::Length(banner_h));
    }
    constraints.push(Constraint::Min(5));
    constraints.push(Constraint::Length(footer_h));
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(size);

    // One derived snapshot for the whole top chrome: counts, the
    // checking-deps suppression, and the AUTO/deps/refresh states
    // are each computed once here instead of per-widget copies.
    let chrome = top_chrome_snapshot(app);
    frame.render_widget(header(&chrome, compact, chunks[0].width), chunks[0]);
    frame.render_widget(tab_bar(&chrome, app), chunks[1]);
    draw_status_bar(frame, app, &chrome, chunks[2]);
    let (body_idx, footer_idx) = if banner { (4, 5) } else { (3, 4) };
    if banner {
        draw_banner(frame, app, chunks[3], size.height < 30);
    }
    match app.tab {
        Tab::Dashboard => draw_dashboard(frame, app, chunks[body_idx]),
        Tab::InProgress => draw_in_progress(frame, app, chunks[body_idx]),
        Tab::Logs => draw_logs(frame, app, chunks[body_idx]),
        Tab::Settings => draw_settings(frame, app, chunks[body_idx]),
    }
    frame.render_widget(footer(app, &chrome, footer_compact), chunks[footer_idx]);

    if app.help {
        draw_help(frame, app, size);
    }
    if app.show_cleanup_confirm {
        draw_cleanup_confirm(frame, app, size);
    }
}

/// Poll/refresh state for the header line, derived once in
/// `top_chrome_snapshot`. Precedence mirrors the old `header()`
/// logic: first-fetch > stale > refreshing > updated.
#[derive(Debug, Clone)]
enum RefreshState {
    Fetching,
    Refreshing,
    Stale { last_ok: Option<String> },
    Updated { at: Option<String> },
}

impl RefreshState {
    fn text(&self) -> String {
        match self {
            RefreshState::Fetching => FETCHING_LABEL.to_string(),
            RefreshState::Refreshing => "refreshing…".to_string(),
            RefreshState::Stale { last_ok } => {
                format!("STALE (last ok {})", last_ok.as_deref().unwrap_or("-"))
            }
            RefreshState::Updated { at } => {
                format!("updated {}", at.as_deref().unwrap_or("-"))
            }
        }
    }

    fn style(&self) -> Style {
        match self {
            // Stale means auto-dispatch is paused: caution yellow.
            RefreshState::Stale { .. } => Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            RefreshState::Fetching | RefreshState::Refreshing => Style::default().fg(Color::Cyan),
            RefreshState::Updated { .. } => Style::default(),
        }
    }
}

/// Selected-backend deps state for the header + Settings badge.
/// `Checking` is the single suppression guard: while the initial
/// probe runs, no false MISSING is shown anywhere in the chrome.
#[derive(Debug, Clone)]
enum DepsState {
    Checking,
    /// `summary` is the full `DepsStatus::summary` (pinned at wide
    /// sizes); `short` names only the missing programs and is the
    /// tier used under width pressure.
    Missing {
        summary: String,
        short: String,
    },
    Ok {
        summary: String,
    },
}

impl DepsState {
    fn is_missing(&self) -> bool {
        matches!(self, DepsState::Missing { .. })
    }
}

/// The top chrome's derived display state, computed once per frame
/// in `draw()` and consumed by `header`, `tab_bar`,
/// `draw_status_bar`, and `footer`. Pure rendering from `App`
/// state — no IO here (the needs count still comes from
/// `App::needs_attention_count()` over the listed PRs, #20).
#[derive(Debug, Clone)]
struct TopChrome {
    repo: String,
    me: String,
    pr_count: usize,
    needs: usize,
    running: usize,
    queued: usize,
    concurrency: usize,
    refresh: RefreshState,
    auto_enabled: bool,
    /// `auto_resolve_header_suffix()` verbatim (`""` = default scope).
    auto_suffix: String,
    deps: DepsState,
    log_problems: usize,
    stale: bool,
}

fn top_chrome_snapshot(app: &App) -> TopChrome {
    let backend = app.settings.worker_backend;
    let checking_deps =
        app.init_in_flight && matches!(app.prep_snapshot().stage, PrepStage::CheckingDeps);
    let deps = if checking_deps {
        DepsState::Checking
    } else if app.deps.required_present(backend) {
        DepsState::Ok {
            summary: app.deps.summary(backend),
        }
    } else {
        let mut missing: Vec<String> = Vec::new();
        if app.deps.git.is_none() {
            missing.push("git".to_string());
        }
        if app.deps.gh.is_none() {
            missing.push("gh".to_string());
        }
        if !app.deps.backend_present(backend) {
            missing.push(format!("{} MISSING", backend.program()));
        }
        // `required_present` is false, so at least one entry exists;
        // the fallback keeps the tier honest if that ever changes.
        let short = if missing.is_empty() {
            format!("{} MISSING", backend.program())
        } else {
            missing.join(", ")
        };
        DepsState::Missing {
            summary: app.deps.summary(backend),
            short,
        }
    };
    let last_refresh = || app.last_refresh.map(|t| t.format("%H:%M:%S").to_string());
    let refresh = if app.refresh_in_flight && app.last_refresh.is_none() {
        RefreshState::Fetching
    } else if app.stale {
        RefreshState::Stale {
            last_ok: last_refresh(),
        }
    } else if app.refresh_in_flight {
        RefreshState::Refreshing
    } else {
        RefreshState::Updated { at: last_refresh() }
    };
    TopChrome {
        repo: app
            .repo
            .as_ref()
            .map(|r| r.repo.full())
            .unwrap_or_else(|| "-".into()),
        me: app.me.as_deref().unwrap_or("me").to_string(),
        pr_count: app.prs.len(),
        needs: app.needs_attention_count(),
        running: app.workers.iter().filter(|w| w.status.is_running()).count(),
        queued: app.queue.len(),
        concurrency: app.settings.worker_concurrency,
        refresh,
        auto_enabled: app.settings.auto_resolve_enabled,
        auto_suffix: app
            .settings
            .auto_resolve_header_suffix()
            .unwrap_or_default(),
        deps,
        log_problems: app
            .logs
            .iter()
            .filter(|e| !matches!(e.level, LogLevel::Info))
            .count(),
        stale: app.stale,
    }
}

/// One header segment for `fit_line`: display text plus its
/// width-pressure behaviour. `shed` ranks sheddability (higher
/// sheds/truncates earlier; 0 is protected). A segment with `short`
/// first falls back to that tier (its shed rank then drops so it is
/// shed again only late); a `droppable` segment is removed once its
/// short tier is used (or immediately without one).
struct ChromeSeg {
    text: String,
    style: Style,
    short: Option<String>,
    droppable: bool,
    shed: usize,
}

/// Fit `segs` (joined by `sep`) into `max` display columns by
/// shedding/truncating low-priority segments — measured with
/// `text_width()` via `truncate()`, never `len()`. Protected
/// segments (AUTO state, needs count) keep their text unless the
/// width cannot hold even them, in which case they truncate last.
fn fit_line(segs: Vec<ChromeSeg>, sep: &str, max: usize) -> Line<'static> {
    fn total(segs: &[ChromeSeg], sep_w: usize) -> usize {
        let body: usize = segs.iter().map(|s| text_width(&s.text)).sum();
        body + sep_w * segs.len().saturating_sub(1)
    }
    let sep_w = text_width(sep);
    let mut segs = segs;
    // Unified shedding loop: at each step apply the available
    // action (drop > short tier > truncate) on the most-sheddable
    // segment. Ranks make the long identity segment truncate
    // before the needs/AUTO short tiers engage, while droppable
    // bookkeeping (workers, PR count, deps-OK) sheds first of all.
    // Every action strictly shrinks the total, so this terminates.
    while total(&segs, sep_w) > max {
        // (index, action priority) — drop=3, short=2, truncate=1.
        let pick = segs
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let prio = if s.short.is_some() {
                    2
                } else if s.droppable {
                    3
                } else {
                    1
                };
                (i, (s.shed, prio))
            })
            .max_by_key(|(_, key)| *key)
            .map(|(i, _)| i);
        let Some(i) = pick else { break };
        if let Some(short) = segs[i].short.take() {
            segs[i].text = short;
            // Shedding further (drop/truncate) is now a late resort,
            // below segments that have not shed at all yet.
            segs[i].shed /= 4;
        } else if segs[i].droppable {
            segs.remove(i);
        } else {
            let overflow = total(&segs, sep_w) - max;
            let w = text_width(&segs[i].text);
            let budget = w.saturating_sub(overflow);
            if budget == 0 {
                segs.remove(i);
            } else {
                segs[i].text = truncate(&segs[i].text, budget);
            }
        }
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (i, seg) in segs.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(sep.to_string()));
        }
        spans.push(Span::styled(seg.text, seg.style));
    }
    Line::from(spans)
}

/// AUTO header segment: full text carries the narrowed-scope
/// suffix (#43) or `— MANUAL ONLY`; the short tier keeps just the
/// state word under width pressure.
fn auto_seg(snap: &TopChrome, shed: usize) -> ChromeSeg {
    let (text, short) = if snap.auto_enabled {
        (
            format!("AUTO ON{}", snap.auto_suffix),
            "AUTO ON".to_string(),
        )
    } else {
        ("AUTO OFF — MANUAL ONLY".to_string(), "AUTO OFF".to_string())
    };
    let style = if snap.auto_enabled {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    };
    ChromeSeg {
        text,
        style,
        short: Some(short),
        droppable: false,
        shed,
    }
}

/// Dedicated 1-line status bar under the tab bar: confirms every
/// action (queued/refused resolve, AUTO ON↔OFF transition, ignored
/// keys) at full width so feedback is never clipped off the header
/// line. Colour comes from the typed `StatusKind` set at the call
/// site: warnings yellow/bold, AUTO transitions green (→ ON) /
/// yellow (→ OFF), other info cyan. With no message it shows a
/// quiet ready hint (auto state only — key hints live in the
/// footer) instead of a blank row.
fn draw_status_bar(frame: &mut Frame, app: &App, snap: &TopChrome, area: Rect) {
    let width = area.width as usize;
    let (text, style) = match &app.status_message {
        Some(msg) => {
            let style = match app.status_kind {
                StatusKind::Warning | StatusKind::AutoOff => Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
                StatusKind::AutoOn => Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
                StatusKind::Info => Style::default().fg(Color::Cyan),
            };
            (msg.clone(), style)
        }
        None => (
            format!(
                "Ready · auto {}",
                if snap.auto_enabled { "ON" } else { "OFF" }
            ),
            Style::default().fg(Color::DarkGray),
        ),
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(truncate(&text, width), style))),
        area,
    );
}

fn header(snap: &TopChrome, compact: bool, width: u16) -> Paragraph<'static> {
    // Inner width excludes the block borders; segments are fitted
    // into it by priority (see `fit_line`) instead of silently
    // clipping whatever runs off the right edge.
    let inner = width.saturating_sub(2) as usize;
    let bold = Style::default().add_modifier(Modifier::BOLD);
    // Needs-attention is the top triage signal: red-bold (matching
    // the tab badge and PR-row labels) when any PR is actionable,
    // neutral when none is.
    let needs_style = if snap.needs > 0 {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let identity = ChromeSeg {
        text: format!("Prloom · {} · @{}", snap.repo, snap.me),
        style: bold,
        short: None,
        droppable: false,
        // Truncates before needs/AUTO in phase 2, but never drops
        // to a tier in phase 1.
        shed: 50,
    };
    let prs_seg = ChromeSeg {
        text: format!("{} PRs", snap.pr_count),
        style: Style::default(),
        short: None,
        droppable: true,
        shed: 90,
    };
    let needs_seg = ChromeSeg {
        text: format!("{} need attention", snap.needs),
        style: needs_style,
        short: Some(format!("{} attention", snap.needs)),
        droppable: false,
        shed: 40,
    };
    let workers_seg = ChromeSeg {
        text: format!(
            "workers {}/{} · queue {}",
            snap.running, snap.concurrency, snap.queued
        ),
        style: Style::default(),
        short: None,
        droppable: true,
        shed: 100,
    };
    if compact {
        // Single header line: counts + AUTO state. Refresh/deps
        // detail lives in the banner, tab badges, and Settings.
        let line = fit_line(
            vec![
                identity,
                prs_seg,
                needs_seg,
                workers_seg,
                auto_seg(snap, 30),
            ],
            " · ",
            inner,
        );
        return Paragraph::new(line).block(styled_block(""));
    }
    let line1 = fit_line(
        vec![identity, prs_seg, needs_seg, workers_seg],
        " · ",
        inner,
    );
    let refresh_text = snap.refresh.text();
    let refresh_seg = ChromeSeg {
        text: format!("Refresh: {refresh_text}"),
        style: snap.refresh.style(),
        short: Some(refresh_text),
        droppable: false,
        shed: 45,
    };
    // Deps: quiet (dim) full summary when the selected backend is
    // present — it sheds first under width pressure. When missing,
    // yellow with the Logs/Settings pointer and a short tier
    // naming only the missing programs.
    let deps_seg = match &snap.deps {
        DepsState::Checking => ChromeSeg {
            text: "Deps: checking…".to_string(),
            style: Style::default().fg(Color::DarkGray),
            short: None,
            droppable: true,
            shed: 100,
        },
        DepsState::Missing { summary, short } => ChromeSeg {
            text: format!("Deps: {summary} — see Logs/Settings"),
            style: Style::default().fg(Color::Yellow),
            short: Some(format!("Deps: {short} — see Logs/Settings")),
            droppable: true,
            shed: 80,
        },
        DepsState::Ok { summary } => ChromeSeg {
            text: format!("Deps: {summary}"),
            style: Style::default().fg(Color::DarkGray),
            short: None,
            droppable: true,
            shed: 100,
        },
    };
    let line2 = fit_line(vec![refresh_seg, auto_seg(snap, 30), deps_seg], "  ", inner);
    Paragraph::new(vec![line1, line2]).block(styled_block(""))
}

fn tab_bar(snap: &TopChrome, app: &App) -> Paragraph<'static> {
    let tabs = [Tab::Dashboard, Tab::InProgress, Tab::Logs, Tab::Settings];
    let needs = snap.needs;
    let log_problems = snap.log_problems;
    let deps_missing = snap.deps.is_missing();
    let mut spans = Vec::new();
    for (i, t) in tabs.iter().enumerate() {
        let active = *t == app.tab;
        let extra = match t {
            Tab::InProgress => format!(" ({}/{})", snap.running, snap.queued),
            _ => String::new(),
        };
        let label = format!(" [{}] {}{extra} ", i + 1, t.label());
        let style = if active {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        spans.push(Span::styled(label, style));
        // Attention badges: problems visible without visiting the tab.
        let badge: Option<(String, Color)> = match t {
            Tab::Dashboard if needs > 0 => Some((format!("!{needs} "), Color::Red)),
            Tab::Logs if log_problems > 0 => Some((format!("⚠{log_problems} "), Color::Yellow)),
            Tab::Settings if deps_missing => Some(("! ".to_string(), Color::Yellow)),
            _ => None,
        };
        if let Some((text, color)) = badge {
            let style = if active {
                Style::default()
                    .fg(color)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color).add_modifier(Modifier::BOLD)
            };
            spans.push(Span::styled(text, style));
        }
    }
    Paragraph::new(Line::from(spans))
}

fn footer(app: &App, snap: &TopChrome, compact: bool) -> Paragraph<'static> {
    // Stale (auto-dispatch paused) is caution, styled yellow-bold
    // as its own span from the snapshot's refresh state.
    let stale: Vec<Span<'static>> = if snap.stale {
        vec![Span::styled(
            " STATE STALE — auto dispatch paused ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )]
    } else {
        Vec::new()
    };
    let (keys, short_keys) = if app.search_active {
        (
            "Search: type to filter · Enter/Esc to finish",
            "Search · Enter/Esc done",
        )
    } else {
        match app.tab {
            Tab::Dashboard => (
                "↑↓ · PgUp/Dn · Enter detail · r resolve · R reset · u update · A auto · f refresh · o open · / search · 1-4 · ? help · C cleanup · q quit",
                "↑↓ · Enter detail · r · A/auto · f · / · ? · q",
            ),
            Tab::InProgress => (
                "↑↓ select · PgUp/Dn · r resolve · A auto · x cancel · Enter full log · 1-4 tabs · ? help · C cleanup · q quit",
                "↑↓ · x cancel · Enter log · r · A · ? · q",
            ),
            Tab::Logs => (
                "↑↓/PgUp/Dn scroll · Home/End · r resolve · A auto · p PR filter · a all · 1-4 tabs · ? help · C cleanup · q quit",
                "↑↓ scroll · p · a · r · A · ? · q",
            ),
            Tab::Settings => (
                "↑↓ select · ←→ adjust · r resolve · A auto · 1-4 tabs · ? help · C cleanup · q quit",
                "↑↓ · ←→ adjust · A · ? · q",
            ),
        }
    };
    if compact {
        let mut spans = vec![Span::styled(
            short_keys.to_string(),
            Style::default().fg(Color::DarkGray),
        )];
        spans.extend(stale);
        return Paragraph::new(Line::from(spans));
    }
    let mut line1_spans = vec![Span::styled(
        keys.to_string(),
        Style::default().fg(Color::DarkGray),
    )];
    line1_spans.extend(stale);
    Paragraph::new(vec![
        Line::from(line1_spans),
        Line::from(Span::raw(format!(
            "poll {}s · auto rounds ≤{} · settling timeout {}m",
            app.settings.poll_interval_seconds,
            app.settings.auto_round_limit,
            app.settings.settlement_timeout_minutes
        ))),
    ])
    .block(styled_block(""))
}

const FILTERS: [Filter; 10] = [
    Filter::AllPRs,
    Filter::NeedsAttention,
    Filter::ChangesRequested,
    Filter::CiFailed,
    Filter::UnusualCi,
    Filter::Conflicted,
    Filter::Waiting,
    Filter::ReadyForReview,
    Filter::ReadyToMerge,
    Filter::Exhausted,
];

fn filter_label(f: Filter, narrow: bool) -> &'static str {
    if !narrow {
        return f.label();
    }
    match f {
        Filter::AllPRs => "All",
        Filter::NeedsAttention => "Needs",
        Filter::ChangesRequested => "Changes",
        Filter::CiFailed => "CI",
        Filter::UnusualCi => "Unusual",
        Filter::Conflicted => "Conflict",
        Filter::Waiting => "Wait",
        Filter::ReadyForReview => "Review",
        Filter::ReadyToMerge => "Merge",
        Filter::Exhausted => "Exhausted",
    }
}

fn draw_dashboard(frame: &mut Frame, app: &App, area: Rect) {
    // Chip counts first: narrow (short labels) is chosen by whether
    // the wide-label row actually fits this width, not a fixed
    // cutoff — the wide row needs ~175 cols with 1-digit counts and
    // more as counts gain digits, so widths below that switch to the
    // short labels packed onto as many rows as they need.
    let counts: Vec<usize> = FILTERS
        .iter()
        .map(|f| app.prs.iter().filter(|p| app.filter_matches(*f, p)).count())
        .collect();
    let search_w = if app.search_active {
        text_width(&format!(" /{}▌ ", app.search))
    } else if !app.search.is_empty() {
        text_width(&format!(" search:\"{}\" ", app.search))
    } else {
        0
    };
    let wide_w: usize = FILTERS
        .iter()
        .zip(&counts)
        .map(|(f, c)| {
            // " [{label}{mark}:{count}] "
            text_width(f.label()) + 5 + c.to_string().len() + usize::from(app.active_filter == *f)
        })
        .sum::<usize>()
        + search_w;
    let narrow = wide_w > area.width as usize;
    // Build the chip spans first and pack them onto rows by measured
    // width, so the chip area can grow to the packed row count: with
    // a fixed 2-row height, very narrow widths (< ~51 cols) wrapped
    // the ten short labels (~118 cols) onto a third row that was
    // never rendered. Packing manually (instead of Paragraph wrap)
    // makes the row count exact. Details pane height is proportional
    // to the body with a guaranteed list minimum.
    let mut spans: Vec<Span> = Vec::new();
    for (f, &count) in FILTERS.iter().zip(&counts) {
        let active = app.active_filter == *f;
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
            format!(" [{}{mark}:{}] ", filter_label(*f, narrow), count),
            style,
        ));
    }
    if app.search_active {
        spans.push(Span::styled(
            format!(" /{}▌ ", app.search),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    } else if !app.search.is_empty() {
        spans.push(Span::styled(
            format!(" search:\"{}\" ", app.search),
            Style::default().fg(Color::Cyan),
        ));
    }
    let avail = area.width as usize;
    let mut lines: Vec<Line> = Vec::new();
    let mut line: Vec<Span> = Vec::new();
    let mut line_w = 0usize;
    for span in spans {
        let w = span.width();
        if line_w > 0 && line_w + w > avail {
            lines.push(Line::from(std::mem::take(&mut line)));
            line_w = 0;
        }
        line_w += w;
        line.push(span);
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(Line::from(line));
    }
    // Wide fits one row; narrow keeps the historical 2-row minimum
    // (short labels that fit one row at mid widths still reserve 2)
    // and grows past it only when packing needs more. Cap at the
    // area height so absurd sizes cannot over-constrain the layout.
    let filters_h: u16 =
        (if narrow { lines.len().max(2) } else { 1 }).min(area.height.max(1) as usize) as u16;
    let body_h = area.height.saturating_sub(filters_h + 4).max(3);
    let detail_len: u16 = if app.detail_expanded {
        ((area.height as usize * 11) / 20)
            .max(7)
            .min(body_h as usize) as u16
    } else {
        ((area.height as usize) / 3)
            .clamp(6, 9)
            .min(body_h as usize) as u16
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(filters_h),
            Constraint::Min(4),
            Constraint::Length(detail_len),
        ])
        .split(area);

    // Filter chips with counts: single-select, All PRs is first-class.
    // Lines are pre-packed above, so no wrap: the chip area height
    // already matches the line count (capped on absurd sizes).
    frame.render_widget(Paragraph::new(lines), chunks[0]);

    let filtered = app.filtered_prs();
    // Inner width minus block borders (2) and the ">" highlight
    // symbol column (2, always reserved).
    let width = (chunks[1].width as usize).saturating_sub(4);
    let mut items: Vec<ListItem> = Vec::new();
    if filtered.is_empty() {
        let loading = app.prs.is_empty() && (app.refresh_in_flight || app.last_refresh.is_none());
        let dots = ".".repeat(((app.now().timestamp() % 4) + 1) as usize);
        items.push(ListItem::new(if app.init_in_flight {
            "Preparing… — progress shown in the banner above.".to_string()
        } else if loading {
            format!("Fetching your open PRs{dots} (progress in the banner above)")
        } else if app.prs.is_empty() {
            "No open @me PRs found. Press f to refresh.".to_string()
        } else {
            "No PRs match the current filters/search.".to_string()
        }));
    }
    for pr in &filtered {
        items.push(ListItem::new(pr_row(app, pr, width)));
    }
    let list_area = chunks[1];
    let list_viewport = list_area.height.saturating_sub(2) as usize;
    // Seed with last frame's offset so Ratatui's ensure-visible logic
    // keeps the viewport stable while the cursor moves inside it
    // (#36). Clamp to a full last page so a shrunken list cannot
    // strand the view on a mostly blank pane.
    let start = app
        .pr_list_offset
        .get()
        .min(items.len().saturating_sub(list_viewport.max(1)));
    let mut state = ListState::default().with_offset(start);
    if !filtered.is_empty() {
        state.select(Some(app.selected.min(filtered.len() - 1)));
    }
    let list = List::new(items)
        .block(styled_block(
            " Pull Requests (↑↓ · Enter detail · r resolve) ",
        ))
        .highlight_symbol("> ")
        .highlight_spacing(HighlightSpacing::Always)
        .highlight_style(
            Style::default()
                .fg(Color::White)
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_stateful_widget(list, list_area, &mut state);
    let list_offset = state.offset();
    app.pr_list_offset.set(list_offset);
    draw_scrollbar(frame, list_area, filtered.len(), list_offset, list_viewport);

    let detail_inner_w = (chunks[2].width as usize).saturating_sub(2);
    let detail_inner_h = chunks[2].height.saturating_sub(2) as usize;
    let lines: Vec<Line<'static>> = app
        .selected_pr()
        .map(|p| detail_lines(app, p, detail_inner_w))
        .unwrap_or_else(|| vec![Line::from("Select a PR…")]);
    let total = lines.len();
    let max_offset = total.saturating_sub(detail_inner_h.max(1));
    let offset = if app.detail_expanded {
        app.detail_scroll.min(max_offset)
    } else {
        0
    };
    let title = if app.detail_expanded {
        format!(" Details ({total} lines · PgUp/Dn scroll) ")
    } else {
        " Details ".to_string()
    };
    frame.render_widget(
        Paragraph::new(lines)
            .block(styled_block(&title))
            .scroll((offset.min(u16::MAX as usize) as u16, 0)),
        chunks[2],
    );
    draw_scrollbar(frame, chunks[2], total, offset, detail_inner_h);
}

fn status_style(status: &str) -> Style {
    if status.starts_with("Needs Attention") {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else if status.starts_with("Settling") {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else if status == "Waiting CI action" || status.starts_with("CI ") {
        // Unusual-terminal labels (CI cancelled/stale/unknown): needs
        // human/rerun attention, but never dispatchable.
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else if status.starts_with("Mergeable") {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else if status.starts_with("Waiting") {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn short_status(status: &str) -> &str {
    if status.starts_with("Needs Attention") {
        "Attention"
    } else if status.starts_with("Settling Timeout") {
        "Settling…"
    } else if status.starts_with("Settling") {
        "Settling"
    } else if status == "Waiting ReReview" {
        "ReReview"
    } else if status == "Waiting Merge" {
        "Merge wait"
    } else if status == "Waiting CI" {
        "Waiting CI"
    } else if status == "Waiting CI action" {
        "Action req"
    } else if status == "CI cancelled" {
        "Cancelled"
    } else if status == "CI stale" {
        "Stale"
    } else if status == "CI unknown" {
        "CI unknown"
    } else if status.starts_with("Waiting (mergeable") {
        "Waiting?"
    } else {
        status
    }
}

fn review_short(r: ReviewDecision) -> (&'static str, Style) {
    match r {
        ReviewDecision::Approved => ("Approved", Style::default().fg(Color::Green)),
        ReviewDecision::ChangesRequested => (
            "Changes",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        ReviewDecision::ReviewRequired => ("Review req", Style::default().fg(Color::Yellow)),
        ReviewDecision::None => ("-", Style::default().fg(Color::DarkGray)),
    }
}

/// One PR row as styled segments. Columns drop out as width shrinks
/// (refs first, then review, then rounds); the title flexes to fill
/// whatever remains so status/checks/worker are never pushed off.
fn pr_row(app: &App, pr: &PullRequestSnapshot, width: usize) -> Line<'static> {
    let tracker = app.trackers.get(&pr.number);
    let status_full = pr_status_label(app, pr);
    // Style from the *full* label: the short forms below ("Cancelled",
    // "Stale", …) don't match `status_style`'s prefixes and would fall
    // through to the dark-gray default at narrow widths.
    let resolved_style = status_style(&status_full);
    let status = if width < 84 {
        short_status(&status_full).to_string()
    } else {
        status_full
    };
    let failed = pr.failed_current_checks().len();
    let current: Vec<&Check> = pr.current_checks().collect();
    let total = current.len();
    let unusual = pr.unusual_current_checks().len();
    let passed = current
        .iter()
        .filter(|c| c.classification() == CheckClass::Passing)
        .count();
    let succeeded = current
        .iter()
        .filter(|c| {
            c.classification() == CheckClass::Passing && c.conclusion == Conclusion::Success
        })
        .count();
    let other_passing = passed - succeeded;
    // Precedence: failing > pending > unusual-terminal > empty >
    // passing. `✓` means every counted check genuinely succeeded —
    // skipped/neutral get their own `○` marker, unusual checks a
    // yellow `!` count, and an empty rollup `—0`, never `✓0`.
    let (checks, checks_style) = if failed > 0 {
        (
            format!("✗{failed}/{total}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )
    } else if pr.has_pending_current_checks() {
        (format!("…{total}"), Style::default().fg(Color::Yellow))
    } else if unusual > 0 {
        (
            format!("!{unusual}/{total}"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else if total == 0 {
        ("—0".to_string(), Style::default().fg(Color::DarkGray))
    } else if other_passing > 0 && succeeded == 0 {
        (
            format!("○{other_passing}"),
            Style::default().fg(Color::Green),
        )
    } else if other_passing > 0 {
        (
            format!("✓{succeeded}/○{other_passing}"),
            Style::default().fg(Color::Green),
        )
    } else {
        (format!("✓{total}"), Style::default().fg(Color::Green))
    };
    let (worker, worker_style) = if app
        .workers
        .iter()
        .any(|w| w.pr_number == pr.number && w.status.is_running())
    {
        (
            "Running".to_string(),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    } else if app.queue.iter().any(|q| q.pr_number == pr.number) {
        ("Queued".to_string(), Style::default().fg(Color::Yellow))
    } else {
        ("-".to_string(), Style::default().fg(Color::DarkGray))
    };

    let show_refs = width >= 84;
    // A "review -" segment earns its width only when there is no
    // review state to show at wide sizes; below that, absence = none.
    let show_review = width >= 70 && (width >= 100 || pr.review_decision != ReviewDecision::None);
    let show_rounds = width >= 56;
    let num = format!("#{:<5}", pr.number);
    let draft = if pr.is_draft {
        "[draft]".to_string()
    } else {
        String::new()
    };

    // Fixed segments (everything except the title), in row order.
    let mut others: Vec<(String, Style)> = Vec::new();
    if show_refs {
        let head_max = if width >= 130 { 18 } else { 10 };
        let base_max = if width >= 130 { 12 } else { 8 };
        others.push((
            format!(
                "{} ← {}",
                truncate(&pr.head_ref, head_max),
                truncate(&pr.base_ref, base_max)
            ),
            Style::default().fg(Color::DarkGray),
        ));
    }
    others.push((status.clone(), resolved_style));
    others.push((format!("checks {checks}"), checks_style));
    if show_review {
        let (text, style) = review_short(pr.review_decision);
        others.push((format!("review {text}"), style));
    }
    if show_rounds {
        let rounds = tracker
            .map(|t| format!("{}/{}", t.auto_rounds_used, app.settings.auto_round_limit))
            .unwrap_or_else(|| format!("0/{}", app.settings.auto_round_limit));
        others.push((
            format!("rounds {rounds}"),
            Style::default().fg(Color::DarkGray),
        ));
    }
    others.push((worker, worker_style));

    // Segments: num, title, draft?, others… joined by " · ".
    let n_segments = 2 + usize::from(!draft.is_empty()) + others.len();
    let fixed: usize = text_width(&num)
        + text_width(&draft)
        + others.iter().map(|(t, _)| text_width(t)).sum::<usize>()
        + 3 * n_segments.saturating_sub(1);
    let title_budget = width.saturating_sub(fixed).max(4);
    let title = truncate(&pr.title, title_budget);

    let mut spans: Vec<Span<'static>> = Vec::new();
    let push = |spans: &mut Vec<Span<'static>>, text: String, style: Style| {
        if !spans.is_empty() {
            spans.push(Span::styled(
                " · ".to_string(),
                Style::default().fg(Color::DarkGray),
            ));
        }
        spans.push(Span::styled(text, style));
    };
    push(
        &mut spans,
        num,
        Style::default().add_modifier(Modifier::BOLD),
    );
    push(&mut spans, title, Style::default().fg(Color::White));
    if !draft.is_empty() {
        push(&mut spans, draft, Style::default().fg(Color::Yellow));
    }
    for (text, style) in others {
        push(&mut spans, text, style);
    }
    Line::from(spans)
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
            _ => {}
        }
    }
    let ev = app.evaluation_of(pr.number);
    if ev.map(|e| e.is_actionable()).unwrap_or(false) {
        // Display-only mirror of decide()'s hard-gate order (details
        // unavailable, then head not writable, then auto budget):
        // the label says why dispatch is unavailable, while decide()
        // remains the only dispatch gate. Details ranks first
        // because a failed detail fetch also leaves head writability
        // unknown.
        if !pr.details_ok {
            return "Needs Attention (details unavailable)".into();
        }
        if !pr.head_can_push || pr.head_owner.is_none() || pr.head_repo.is_none() {
            return "Needs Attention (head not writable)".into();
        }
        if tracker
            .map(|t| t.phase == Phase::Exhausted)
            .unwrap_or(false)
        {
            return "Needs Attention (budget exhausted)".into();
        }
        return "Needs Attention".into();
    }
    if pr.has_pending_current_checks() {
        return "Waiting CI".into();
    }
    // Unusual-terminal checks name the situation instead of falling
    // through to the `Mergeable` fallback below: GitHub would still
    // block the merge on them, and the engine never settles them clean.
    if let Some(c) = pr.dominant_unusual_check() {
        return match c.conclusion {
            Conclusion::ActionRequired => "Waiting CI action".into(),
            Conclusion::Cancelled => "CI cancelled".into(),
            Conclusion::Stale => "CI stale".into(),
            _ => "CI unknown".into(),
        };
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

fn detail_lines(app: &App, pr: &PullRequestSnapshot, width: usize) -> Vec<Line<'static>> {
    let dim = Style::default().fg(Color::DarkGray);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let push = |lines: &mut Vec<Line<'static>>, text: String, style: Style| {
        lines.push(Line::from(Span::styled(truncate(&text, width), style)));
    };
    push(
        &mut lines,
        format!("#{} {} {}", pr.number, pr.title, pr.url),
        bold,
    );
    if app.detail_expanded {
        // Labelled affordance for the `o` action. Every tier is still
        // exactly one logical line (empty when nothing fits), so
        // `detail_line_count` stays in sync with draw at any width.
        let full = format!("[ Open PR #{} in browser (o) ]", pr.number);
        let label = if text_width(&full) <= width {
            full.as_str()
        } else if text_width("[ Open in browser (o) ]") <= width {
            "[ Open in browser (o) ]"
        } else if text_width("[ Open (o) ]") <= width {
            "[ Open (o) ]"
        } else {
            ""
        };
        lines.push(Line::from(Span::styled(
            truncate(label, width),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )));
        // Labelled affordance for the `u` update-with-base action
        // (#17), next to the `o` button. Shown for every PR when
        // expanded (like `o`); press-time guards in the app explain
        // merged/closed/display-only cases. Every tier is still
        // exactly one logical line (empty when nothing fits), so
        // `detail_line_count` stays in sync with draw at any width.
        let full = format!("[ Update with {} (u) ]", pr.base_ref);
        let label = if text_width(&full) <= width {
            full.as_str()
        } else if text_width("[ Update (u) ]") <= width {
            "[ Update (u) ]"
        } else {
            ""
        };
        lines.push(Line::from(Span::styled(
            truncate(label, width),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )));
    }
    push(
        &mut lines,
        format!(
            "Head {} @ {} ({}/{}) ← Base {} · {} · draft={} · mergeable={} ({}) · review={}",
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
        ),
        dim,
    );
    push(
        &mut lines,
        format!(
            "Status: {} · pushable={} · details_ok={} · fetched {}",
            pr_status_label(app, pr),
            pr.head_can_push,
            pr.details_ok,
            pr.fetched_at.format("%H:%M:%S")
        ),
        Style::default(),
    );
    match app.evaluation_of(pr.number) {
        Some(e) if e.is_actionable() => push(
            &mut lines,
            format!(
                "Actionable: {}",
                e.reasons
                    .iter()
                    .map(|r| r.key())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Some(e) if e.carry_over => push(
            &mut lines,
            "Actionable: none (old Request-Changes carry-over → Waiting ReReview)".into(),
            Style::default().fg(Color::Yellow),
        ),
        Some(_) => push(&mut lines, "Actionable: none".into(), Style::default()),
        None => push(&mut lines, "Actionable: not evaluated yet".into(), dim),
    }
    {
        let current: Vec<&Check> = pr.current_checks().collect();
        if current.is_empty() {
            // Distinct no-checks marker (never a vacuous ✓).
            push(&mut lines, "Checks: none".into(), dim);
        } else {
            let mut line = "Checks: ".to_string();
            for c in &current {
                // ✓ only for a genuine SUCCESS; skipped/neutral,
                // pending and unusual states each get their own mark.
                let mark = match c.classification() {
                    CheckClass::Failing => "✗",
                    CheckClass::Passing if c.conclusion == Conclusion::Skipped => "○",
                    CheckClass::Passing if c.conclusion == Conclusion::Neutral => "◐",
                    CheckClass::Passing => "✓",
                    CheckClass::Pending => "…",
                    CheckClass::UnusualTerminal => {
                        if c.status == CheckStatus::Unknown || c.conclusion == Conclusion::Unknown {
                            "?"
                        } else {
                            "!"
                        }
                    }
                };
                line.push_str(&format!("{mark}{} ", truncate(&c.name, 28)));
            }
            push(&mut lines, line, Style::default());
            let failed = pr.failed_current_checks();
            for c in failed.iter().take(6) {
                push(
                    &mut lines,
                    format!("  failed: {}", c.name),
                    Style::default().fg(Color::Red),
                );
            }
            if failed.len() > 6 {
                push(
                    &mut lines,
                    format!("  … +{} more failed", failed.len() - 6),
                    Style::default().fg(Color::Red),
                );
            }
            // Unusual-terminal checks listed by name with their actual
            // state word — they are neither passes nor failures.
            let unusual = pr.unusual_current_checks();
            for c in unusual.iter().take(6) {
                push(
                    &mut lines,
                    format!("  unusual: {} ({})", c.name, c.state_word()),
                    Style::default().fg(Color::Yellow),
                );
            }
            if unusual.len() > 6 {
                push(
                    &mut lines,
                    format!("  … +{} more unusual", unusual.len() - 6),
                    Style::default().fg(Color::Yellow),
                );
            }
            // Pending checks likewise name their actual pending word
            // (queued/waiting/expected/…) instead of only `…`.
            let pending: Vec<&Check> = current
                .iter()
                .filter(|c| c.classification() == CheckClass::Pending)
                .copied()
                .collect();
            for c in pending.iter().take(6) {
                push(
                    &mut lines,
                    format!("  pending: {} ({})", c.name, c.state_word()),
                    dim,
                );
            }
            if pending.len() > 6 {
                push(
                    &mut lines,
                    format!("  … +{} more pending", pending.len() - 6),
                    dim,
                );
            }
        }
    }
    let eff = pr.effective_threads();
    if !eff.is_empty() {
        push(
            &mut lines,
            format!("Open review threads ({}):", eff.len()),
            Style::default(),
        );
        for t in eff.iter().take(4) {
            push(
                &mut lines,
                format!("  {} by {}", t.path.as_deref().unwrap_or("?"), t.author),
                dim,
            );
        }
        if eff.len() > 4 {
            push(&mut lines, format!("  … +{} more", eff.len() - 4), dim);
        }
    }
    if let Some(t) = app.trackers.get(&pr.number) {
        push(
            &mut lines,
            format!(
                "Episode {} · auto rounds {}/{} · manual extra {} · phase {}",
                t.episode,
                t.auto_rounds_used,
                app.settings.auto_round_limit,
                t.manual_extra_rounds,
                t.phase.label()
            ),
            Style::default(),
        );
        if app.detail_expanded {
            // Labelled affordance for the `R` round reset (#15), shown
            // whenever a tracker exists (not only once exhausted) so it
            // is discoverable before it is needed. Every tier is still
            // exactly one logical line (empty when nothing fits), so
            // `detail_line_count` stays in sync with draw at any width.
            let full = "[ Reset rounds (R) ]";
            let label = if text_width(full) <= width {
                full
            } else if text_width("[ Reset (R) ]") <= width {
                "[ Reset (R) ]"
            } else {
                ""
            };
            lines.push(Line::from(Span::styled(
                truncate(label, width),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
        }
        if let Some(r) = &t.last_stop_reason {
            push(
                &mut lines,
                format!("Stop/wait reason: {r}"),
                Style::default().fg(Color::Yellow),
            );
        }
        if !t.last_dispatch_reasons.is_empty() {
            push(
                &mut lines,
                format!(
                    "Last dispatch: sha {} reasons [{}]",
                    t.last_dispatch_sha.as_deref().unwrap_or("-"),
                    t.last_dispatch_reasons.join(", ")
                ),
                dim,
            );
        }
        if t.is_settling() {
            let elapsed = t
                .settling_started_at
                .map(|st| app.now().signed_duration_since(st).num_minutes())
                .unwrap_or(0);
            push(
                &mut lines,
                format!(
                    "Settling since {}m (timeout {}m)",
                    elapsed, app.settings.settlement_timeout_minutes
                ),
                Style::default().fg(Color::Yellow),
            );
        }
        if !app.settings.auto_resolve_enabled {
            push(
                &mut lines,
                "Auto-resolve: OFF (press A/a to enable · r to resolve manually)".into(),
                Style::default().fg(Color::Yellow),
            );
        } else if app
            .evaluation_of(pr.number)
            .map(|e| e.is_actionable())
            .unwrap_or(false)
            && !app.auto_resolve_eligible(pr)
        {
            // Category scope (#43): AUTO is on, this PR is actionable,
            // but its kind is out of scope, so it waits — named here
            // (and in the stop reason above) rather than silently never
            // dispatching. Non-actionable PRs get no line: they wait for
            // other reasons regardless of scope. Display-only: decide()
            // remains the gate.
            push(
                &mut lines,
                format!(
                    "Auto-resolve: scope {} — this PR waits (r to resolve manually)",
                    app.settings.auto_resolve_scope_label()
                ),
                Style::default().fg(Color::Yellow),
            );
        }
    }
    lines
}

fn fmt_duration(secs: i64) -> String {
    let secs = secs.max(0);
    if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Cap display-only list lines to a pane's interior height, ending
/// with a `… +N more` line when truncated.
fn capped_items(lines: Vec<String>, pane_height: u16) -> Vec<ListItem<'static>> {
    let interior = (pane_height as usize).saturating_sub(2).max(1);
    if lines.len() <= interior {
        return lines.into_iter().map(ListItem::new).collect();
    }
    let shown = interior.saturating_sub(1);
    let hidden = lines.len() - shown;
    let mut out: Vec<ListItem<'static>> =
        lines.into_iter().take(shown).map(ListItem::new).collect();
    out.push(ListItem::new(format!("… +{hidden} more")));
    out
}

fn draw_in_progress(frame: &mut Frame, app: &App, area: Rect) {
    let running: Vec<_> = app
        .workers
        .iter()
        .filter(|w| w.status.is_running())
        .collect();
    // Height-proportional panes: the output tail always gets a real
    // share, and much more in full-log mode.
    let h = area.height as usize;
    let len = |pct: usize, min: usize, max: usize| -> u16 {
        (h * pct / 100).clamp(min, max).min(h) as u16
    };
    let (running_h, queue_h, worktree_h) = if app.show_full_log {
        (len(18, 3, 6), len(14, 3, 6), len(14, 3, 6))
    } else {
        (len(30, 4, 8), len(16, 3, 6), len(16, 3, 6))
    };
    let output_h = (area.height.saturating_sub(running_h + queue_h + worktree_h)).max(3);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(running_h),
            Constraint::Length(queue_h),
            Constraint::Length(worktree_h),
            Constraint::Length(output_h),
        ])
        .split(area);

    let mut items: Vec<ListItem> = Vec::new();
    if running.is_empty() {
        items.push(ListItem::new("No running workers."));
    }
    let row_w = (chunks[0].width as usize).saturating_sub(4);
    for (i, w) in running.iter().enumerate() {
        let dur = fmt_duration(w.duration(app.now()).num_seconds());
        let status_style = match w.status {
            crate::worker::manager::WorkerStatus::Running => Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
            crate::worker::manager::WorkerStatus::Cancelling => Style::default().fg(Color::Yellow),
            crate::worker::manager::WorkerStatus::PreparingWorktree
            | crate::worker::manager::WorkerStatus::Starting
            | crate::worker::manager::WorkerStatus::Finalizing => Style::default().fg(Color::Cyan),
            _ => Style::default().fg(Color::DarkGray),
        };
        let reasons = if w.reasons.is_empty() {
            "-".to_string()
        } else {
            w.reasons.join(",")
        };
        let log_name = w
            .log_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| w.log_path.display().to_string());
        // Fixed segments come first — including status and duration —
        // so they are never pushed off the row. The reasons list is
        // unbounded (one `ci:<check>` key per failed check), so it and
        // the log name are flex segments: truncated to the remaining
        // budget (or skipped when almost no room is left) instead of
        // breaking the row and silently dropping the status after them.
        let fixed: Vec<(String, Style)> = vec![
            (
                format!("{}. PR #{}", i + 1, w.pr_number),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            (w.id.clone(), Style::default().fg(Color::DarkGray)),
            (w.source.label().to_string(), Style::default()),
            (format!("round {}", w.round_label), Style::default()),
            (w.status.label().to_string(), status_style),
            (dur, Style::default()),
        ];
        let flex: Vec<(String, Style)> = vec![
            (w.backend.label().to_string(), Style::default()),
            (format!("[{reasons}]"), Style::default().fg(Color::DarkGray)),
            (
                format!("log {log_name}"),
                Style::default().fg(Color::DarkGray),
            ),
        ];
        let push_seg = |spans: &mut Vec<Span<'static>>, text: String, style: Style| {
            if !spans.is_empty() {
                spans.push(Span::styled(
                    " · ".to_string(),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            spans.push(Span::styled(text, style));
        };
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0usize;
        for (text, style) in fixed {
            let sep = if spans.is_empty() { 0 } else { 3 };
            let avail = row_w.saturating_sub(used + sep);
            if avail == 0 {
                break;
            }
            let text = truncate(&text, avail);
            used += sep + text_width(&text);
            push_seg(&mut spans, text, style);
        }
        for (text, style) in flex {
            let sep = if spans.is_empty() { 0 } else { 3 };
            let avail = row_w.saturating_sub(used + sep);
            if avail < 4 {
                continue;
            }
            let text = truncate(&text, avail);
            used += sep + text_width(&text);
            push_seg(&mut spans, text, style);
        }
        items.push(ListItem::new(Line::from(spans)));
    }
    let running_viewport = chunks[0].height.saturating_sub(2) as usize;
    let mut state = ListState::default().with_offset(
        app.running_list_offset
            .get()
            .min(items.len().saturating_sub(running_viewport.max(1))),
    );
    if let Some(sel) = app.selection_index()
        && sel < running.len()
    {
        state.select(Some(sel));
    }
    frame.render_stateful_widget(
        List::new(items)
            .block(styled_block(&format!(
                " Running Workers ({}/{}) ",
                running.len(),
                app.settings.worker_concurrency
            )))
            .highlight_symbol("> ")
            .highlight_spacing(HighlightSpacing::Always)
            .highlight_style(
                Style::default()
                    .fg(Color::White)
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
        chunks[0],
        &mut state,
    );
    app.running_list_offset.set(state.offset());
    draw_scrollbar(
        frame,
        chunks[0],
        running.len(),
        state.offset(),
        running_viewport,
    );

    let mut qitems: Vec<ListItem> = Vec::new();
    if app.queue.is_empty() {
        qitems.push(ListItem::new(
            "Queue empty. Entries are revalidated against fresh GitHub state right before starting.",
        ));
    }
    let qwidth = (chunks[1].width as usize).saturating_sub(2);
    for (i, q) in app.queue.iter().enumerate() {
        qitems.push(ListItem::new(truncate(
            &format!(
                "{}. PR #{} · {} · enqueued {} · categories: {} · waiting for a free slot / revalidation",
                i + 1,
                q.pr_number,
                q.source.label(),
                q.enqueued_at.format("%H:%M:%S"),
                q.categories
            ),
            qwidth,
        )));
    }
    let queued_viewport = chunks[1].height.saturating_sub(2) as usize;
    let mut qstate = ListState::default().with_offset(
        app.queued_list_offset
            .get()
            .min(qitems.len().saturating_sub(queued_viewport.max(1))),
    );
    if let Some(sel) = app.selection_index()
        && sel >= running.len()
    {
        qstate.select(Some(sel - running.len()));
    }
    frame.render_stateful_widget(
        List::new(qitems)
            .block(styled_block(
                " Queued Workers (revalidated at start · x: cancel selected) ",
            ))
            .highlight_symbol("> ")
            .highlight_spacing(HighlightSpacing::Always)
            .highlight_style(
                Style::default()
                    .fg(Color::White)
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
        chunks[1],
        &mut qstate,
    );
    app.queued_list_offset.set(qstate.offset());
    draw_scrollbar(
        frame,
        chunks[1],
        app.queue.len(),
        qstate.offset(),
        queued_viewport,
    );

    draw_worktrees(frame, app, chunks[2]);

    // Always the latest lines that fit the pane (full-log mode makes
    // the pane taller, so more lines show). Follows the newest output.
    let visible = chunks[3].height.saturating_sub(2) as usize;
    let (tail_text, tail_title) = app
        .selected_worker()
        .map(|w| {
            let tail = w.tail.lock().map(|t| t.clone()).unwrap_or_default();
            let total = tail.len();
            let shown: Vec<String> = if visible == 0 {
                Vec::new()
            } else {
                tail.iter()
                    .skip(total.saturating_sub(visible))
                    .map(|l| truncate(l, (chunks[3].width as usize).saturating_sub(2)))
                    .collect()
            };
            let text = if shown.is_empty() {
                format!("(no output yet — full log at {})", w.log_path.display())
            } else {
                shown.join("\n")
            };
            let mode = if app.show_full_log {
                "Enter: compact"
            } else {
                "Enter: full log"
            };
            (
                text,
                format!(" Worker output (latest {} · {mode} · x: cancel) ", {
                    let n = total.min(visible.max(1));
                    format!("{n}/{total}")
                }),
            )
        })
        .unwrap_or_else(|| {
            if let Some((_, q)) = app.selected_queued() {
                (
                    truncate(
                        &format!(
                            "PR #{} queued via {} · enqueued {} · categories: {} — x cancels this queued entry (no round counted).",
                            q.pr_number,
                            q.source.label(),
                            q.enqueued_at.format("%H:%M:%S"),
                            q.categories
                        ),
                        (chunks[3].width as usize).saturating_sub(2),
                    ),
                    " Queued worker (x: cancel) ".to_string(),
                )
            } else {
                (
                    "Select a running worker to see its output tail.".to_string(),
                    " Worker output (Enter: full log · x: cancel) ".to_string(),
                )
            }
        });
    frame.render_widget(
        Paragraph::new(tail_text)
            .block(styled_block(&tail_title))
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
    let mut lines: Vec<String> = Vec::new();
    if app.repo.is_none() {
        lines.push("(no repository loaded)".to_string());
    } else if rows.is_empty() {
        if app.worktrees_scanned {
            lines.push("No Prloom worktrees on disk.".to_string());
        } else {
            lines.push("Scanning worktrees…".to_string());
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
        lines.push(truncate(&format!("{name} · {label}"), width));
    }
    frame.render_widget(
        List::new(capped_items(lines, area.height)).block(styled_block(&title)),
        area,
    );
}

fn draw_logs(frame: &mut Frame, app: &App, area: Rect) {
    let filter = app
        .log_filter_pr
        .map(|n| format!("PR #{n}"))
        .unwrap_or_else(|| "all".into());
    let current: Vec<&crate::logging::event::LogEntry> = app
        .logs
        .iter()
        .filter(|e| app.log_filter_pr.map(|n| e.pr == Some(n)).unwrap_or(true))
        .collect();
    let height = area.height.saturating_sub(2) as usize;
    // Record the pane height so keys/clamp can compute the last-page
    // offset (#38); App::log_max_offset mirrors this computation.
    app.log_viewport.set(height);
    let total = current.len();
    let max_offset = total.saturating_sub(height.max(1));
    let start = if app.log_follow {
        max_offset
    } else {
        app.log_scroll.min(max_offset)
    };
    let width = (area.width as usize).saturating_sub(2);
    let dim = Style::default().fg(Color::DarkGray);
    let items: Vec<ListItem> = current
        .iter()
        .skip(start)
        .take(height.max(1))
        .map(|e| {
            let lvl_style = match e.level {
                LogLevel::Error => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                LogLevel::Warn => Style::default().fg(Color::Yellow),
                LogLevel::Info => Style::default().fg(Color::Gray),
            };
            let lvl = match e.level {
                LogLevel::Error => "ERROR",
                LogLevel::Warn => "WARN ",
                LogLevel::Info => "INFO ",
            };
            // Fixed-width prefix (`[HH:MM:SS] LEVEL #n `) as separate
            // spans; the message is truncated to the remaining width.
            let mut spans = vec![
                Span::styled(format!("[{}] ", e.ts.format("%H:%M:%S")), dim),
                Span::styled(lvl.to_string(), lvl_style),
            ];
            if let Some(n) = e.pr {
                spans.push(Span::styled(
                    format!("#{n} "),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            let used: usize = spans.iter().map(|s| text_width(&s.content)).sum();
            spans.push(Span::raw(truncate(&e.message, width.saturating_sub(used))));
            ListItem::new(Line::from(spans))
        })
        .collect();
    let problems = current
        .iter()
        .filter(|e| !matches!(e.level, LogLevel::Info))
        .count();
    let pos = if total == 0 {
        "0/0".to_string()
    } else {
        format!("{}/{total}", start + 1)
    };
    let follow = if app.log_follow {
        " · ↓ newest (following)"
    } else {
        " · ↑↓ PgUp/Dn · End = newest"
    };
    let prob = if problems > 0 {
        format!(" · ⚠{problems}")
    } else {
        String::new()
    };
    // Drop the trailing p/a hint when the measured title would
    // overflow the pane (80 cols + warning count / PR filter), so
    // ratatui clips the hint wholesale instead of mid-segment.
    let title = format!(" Logs ({pos}{follow}{prob}, filter: {filter}) — p: selected PR · a: all ");
    let title = if text_width(&title) > (area.width as usize).saturating_sub(2) {
        format!(" Logs ({pos}{follow}{prob}, filter: {filter}) ")
    } else {
        title
    };
    frame.render_stateful_widget(
        List::new(items).block(styled_block(&title)),
        area,
        &mut ListState::default(),
    );
    draw_scrollbar(frame, area, total, start, height);
}

fn draw_settings(frame: &mut Frame, app: &App, area: Rect) {
    let s = &app.settings;
    let dim = Style::default().fg(Color::DarkGray);
    let value = Style::default()
        .fg(Color::White)
        .add_modifier(Modifier::BOLD);
    let row = |label: &str, val: String, val_style: Style, hint: &str| -> Line<'static> {
        Line::from(vec![
            Span::raw(format!("{label}: ")),
            Span::styled(val, val_style),
            Span::styled(format!("   ({hint})"), dim),
        ])
    };
    // ON/OFF bool rows (master switch + scope kinds): green when on,
    // yellow when off — one place so the five rows stay consistent.
    let bool_row = |label: &str, on: bool, hint: &str| -> Line<'static> {
        row(
            label,
            if on { "ON" } else { "OFF" }.to_string(),
            if on {
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            },
            hint,
        )
    };
    let rows: Vec<Line<'static>> = vec![
        bool_row(
            "Auto-resolve workers",
            s.auto_resolve_enabled,
            "←→/Enter/A toggle (default OFF)",
        ),
        // Auto-resolve scope rows (#43): only the dispatchable
        // (actionable) Dashboard kinds are offered — Waiting / Ready
        // for Review / Ready to Merge / Unusual CI can never dispatch
        // alone, so selecting them would be a silent no-op. Any-match:
        // a PR auto-dispatches when it matches at least one ON kind.
        bool_row(
            "Auto-resolve: Needs Attention",
            s.auto_resolve_includes(AutoResolveKind::NeedsAttention),
            "←→/Enter toggle · any actionable, incl. lone review threads",
        ),
        bool_row(
            "Auto-resolve: CI Failed",
            s.auto_resolve_includes(AutoResolveKind::CiFailed),
            "←→/Enter toggle · current-head CI failures",
        ),
        bool_row(
            "Auto-resolve: Changes Requested",
            s.auto_resolve_includes(AutoResolveKind::ChangesRequested),
            "←→/Enter toggle · current-head Request Changes only",
        ),
        bool_row(
            "Auto-resolve: Conflicted",
            s.auto_resolve_includes(AutoResolveKind::Conflicted),
            "←→/Enter toggle · merge conflicts",
        ),
        row(
            "Worker concurrency",
            s.worker_concurrency.to_string(),
            value,
            "←→ adjust, default 2",
        ),
        row(
            "Automatic round limit",
            s.auto_round_limit.to_string(),
            value,
            "←→ adjust, default 3",
        ),
        row(
            "PR poll interval",
            format!("{}s", s.poll_interval_seconds),
            value,
            "←→ adjust, default 180s",
        ),
        row(
            "Settlement timeout",
            format!("{}m", s.settlement_timeout_minutes),
            value,
            "warning only, default 30m",
        ),
        row(
            "Worker backend",
            s.worker_backend.label().to_string(),
            value,
            "←→ cycle",
        ),
    ];
    let items: Vec<ListItem> = rows.into_iter().map(ListItem::new).collect();
    // Block height covers all 10 rows when the terminal is tall
    // enough; at short heights (80x24) it shrinks so the static
    // read-only pane below keeps every line (incl. Tools) visible,
    // and the scrollable settings list absorbs the compression by
    // scrolling to the selection instead.
    let settings_h = area.height.saturating_sub(10).clamp(8, 12);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(settings_h), Constraint::Min(4)])
        .split(area);
    let settings_viewport = chunks[0].height.saturating_sub(2) as usize;
    let mut state = ListState::default().with_offset(
        app.settings_list_offset
            .get()
            .min(items.len().saturating_sub(settings_viewport.max(1))),
    );
    state.select(Some(app.settings_selected));
    frame.render_stateful_widget(
        List::new(items)
            .block(styled_block(" Settings (saved immediately) "))
            .highlight_symbol("> ")
            .highlight_spacing(HighlightSpacing::Always)
            .highlight_style(
                Style::default()
                    .fg(Color::White)
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
        chunks[0],
        &mut state,
    );
    app.settings_list_offset.set(state.offset());

    let repo = app.repo.as_ref();
    let inner_w = (chunks[1].width as usize).saturating_sub(2);
    let kv = |label: &str, val: String| -> Line<'static> {
        Line::from(vec![
            Span::styled(format!("{label}: "), dim),
            Span::raw(truncate(
                &val,
                inner_w.saturating_sub(text_width(label) + 2),
            )),
        ])
    };
    // Compact mode (unselected worker backends) omits the
    // "missing" word and error detail so all four CLIs fit the
    // line at 80 cols; the *selected* backend stays verbose
    // (error detail included) since its absence is the actionable
    // one, and also drives the header warning, tab badge, init log.
    let tool = |spans: &mut Vec<Span<'static>>,
                name: &str,
                present: &Option<String>,
                err: &Option<String>,
                compact: bool| {
        if present.is_some() {
            spans.push(Span::styled(
                format!("{name} ✓"),
                Style::default().fg(Color::Green),
            ));
        } else if compact {
            spans.push(Span::styled(
                format!("{name} ✗"),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(
                format!("{name} ✗ missing"),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
            if let Some(e) = err
                && let Some(first) = e.lines().next()
            {
                spans.push(Span::styled(format!(" ({})", truncate(first, 48)), dim));
            }
        }
    };
    let mut tool_spans: Vec<Span<'static>> = vec![Span::styled("Tools: ", dim)];
    tool(
        &mut tool_spans,
        "git",
        &app.deps.git,
        &app.deps.git_err,
        false,
    );
    tool_spans.push(Span::styled(" · ", dim));
    tool(&mut tool_spans, "gh", &app.deps.gh, &app.deps.gh_err, false);
    for backend in WorkerBackend::ALL {
        tool_spans.push(Span::styled(" · ", dim));
        let (present, err) = app.deps.backend_status(backend);
        let compact = backend != app.settings.worker_backend;
        tool(&mut tool_spans, backend.program(), present, err, compact);
    }
    let lines: Vec<Line<'static>> = vec![
        kv(
            "Repository",
            repo.map(|r| r.repo.full()).unwrap_or_else(|| "-".into()),
        ),
        kv(
            "Remote source",
            repo.map(|r| format!("{} ({})", r.remote_name, r.remote_url))
                .unwrap_or_else(|| "-".into()),
        ),
        kv(
            "Local checkout",
            repo.map(|r| r.root.display().to_string())
                .unwrap_or_else(|| "-".into()),
        ),
        kv("State file", app.storage.state_path().display().to_string()),
        kv("Logs dir", app.storage.logs_dir().display().to_string()),
        kv(
            "Worktree root",
            app.storage.worktrees_dir().display().to_string(),
        ),
        Line::from(tool_spans),
        kv("Logged in as", app.me.as_deref().unwrap_or("-").to_string()),
    ];
    frame.render_widget(
        Paragraph::new(lines).block(styled_block(" Read-only ")),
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

pub const HELP_TEXT: &str = "\
Prloom — @me PR tracker + agent worker dispatcher

Tabs: 1 Dashboard · 2 In Progress · 3 Logs · 4 Settings (←→ adjust in Settings)

Dashboard: ↑↓/j/k select · PgUp/Dn page · Home/End first/last · Enter details (PgUp/Dn scrolls expanded Details)
           A toggle auto-resolve (global, persisted, default OFF; lowercase a also works on Dashboard) · f/F5 refresh · o open PR in browser (button in expanded Details) · u update PR with its base branch (button in expanded Details)
           / search (number/title/branches) · Space/n/h/i/t/c/w/v/m/e select filter chip (re-press or Space = All PRs)
In Progress: ↑↓ select running workers then queued PRs · PgUp/Dn page · x cancel selected (queued: that PR only, no round counted; running: counted, same-signature auto suppressed)
           Enter toggles compact/full worker output (always shows the latest lines).
           The Worktrees pane lists all Prloom worktrees: running / deleting / orphan / missing.
Logs: ↑↓ scroll · PgUp/Dn page · Home oldest · End newest (view pinned to bottom, follows new entries; scrolling up freezes it) · p filter to selected PR · a show all (A still toggles auto-resolve)
Global: r resolve selected PR · A toggle auto-resolve (both work on every tab) · ?/Esc help (↑↓/PgUp/Dn scroll it) · C cleanup · q quit
Status bar (under the tabs) confirms every action: AUTO ON↔OFF transitions, queued/refused
           resolves, and keys pressed while not ready. Info fades after ~10s; ⚠ warnings stick.
           With nothing to confirm it shows `Ready · auto ON|OFF` (key hints live in the footer).
           Header colours: needs-attention red, STALE refresh / AUTO OFF / missing deps yellow, AUTO ON green.
Cleanup: C scans Prloom worktrees and asks y/n before removing orphans + stale registrations
         (running workers excluded; unfinished agent work in an orphan is lost).
Quit: q or Ctrl+C stops workers first — running workers are cancelled (worker process tree
      killed, outcome recorded), queued dropped; q again forces immediate exit.

Actionable = conflict (mergeable=CONFLICTING) · failed completed checks on current head SHA
         · Request-Changes review on current head SHA · unresolved non-outdated review threads (not yours)
Completed cancelled/stale/action-required/unknown checks are not passes and never settle clean
         (they wait, named in Details); skipped/neutral count as passing.
Old-SHA Request-Changes = carry-over → Waiting ReReview (episode continues, budget not reset).

Post-push settlement: after a worker pushes, no new dispatch (auto or manual) until all
checks on the new head are terminal AND mergeable != UNKNOWN. 30m timeout only warns.

Auto-resolve OFF (A anywhere, a on Dashboard, or Settings row 1): no new automatic dispatch. Running workers
finish; queued auto workers are dropped at revalidation (not counted); manual r still
works. Polling, settlement, and episode bookkeeping continue, and budgets/dedup are
preserved — turning it back ON resumes the same episode (and refreshes immediately).

Auto-resolve scope (Settings rows 2–5, ←→/Enter, persisted): with AUTO on, automatic dispatch is limited to
PRs matching at least one ON kind — Needs Attention (any actionable reason, including a lone review thread) ·
CI Failed (current-head failures) · Changes Requested (current-head only) · Conflicted. Kinds overlap; matching
any one is enough. Waiting / Unusual CI / Ready for Review / Ready to Merge are never dispatchable, so they are
not offered as kinds. Narrowing the scope drops queued auto workers for now-ineligible PRs at revalidation
(not counted) and waits with a category stop reason (see Details); budgets/dedup are preserved, running workers
finish, and manual r ignores the scope. The Dashboard's active filter chip and search stay display-only — they
never change the scope.

Rounds: auto budget default 3 per episode. First manual dispatch counts toward it;
manual extras beyond the budget are counted separately and never restore it.
The Exhausted chip (e) lists PRs whose auto budget is spent — press R to reset or r
for a manual extra round. Press R on the Dashboard (button in expanded Details) to reset the selected PR's
counters and same-signature suppression for the current episode; the next auto
decision still passes every gate (fresh state, settlement, AUTO on/off).
A round counts only once the selected worker CLI actually starts (Settings row 10). Same head SHA + same reasons
never auto-redispatches after no-change/crash/cancel.

Worker prompt first line is minimal (`Resolve PR #N: <categories>`); a static scope block
bounds the agent to one fix pass in its worktree — fix in code, then exit. It must not wait
on CI/reviews/mergeability, comment or reply, or edit labels or the PR body. The one
exception: it resolves a review thread its fix addressed (silently, no reply, after
committing the fix) and leaves every other thread open; a worker that cannot reach
GitHub cannot resolve threads. Prloom tracks settlement itself and
redispatches fresh rounds. A worker running over 60m is killed.
Prloom never merges, approves, replies, or touches draft state, and never force-pushes or
pushes to the base branch.";

/// Total wrapped help lines at a given terminal width (the modal
/// is 78% wide minus borders). Used to clamp `help_scroll` in the
/// app tick so paging back from End responds immediately instead
/// of chewing through a sentinel value.
pub fn help_total_lines(term_width: u16) -> usize {
    let modal_w = (term_width as usize * 78 / 100).max(4);
    wrap_to_lines(HELP_TEXT, modal_w.saturating_sub(2)).len()
}

/// Total (logical) lines in the selected PR's Details pane, for
/// clamping `detail_scroll` in the app tick. Line count does not
/// depend on the truncation width.
pub fn detail_line_count(app: &App) -> usize {
    app.selected_pr()
        .map(|pr| detail_lines(app, pr, 1).len())
        .unwrap_or(0)
}

fn draw_help(frame: &mut Frame, app: &App, size: Rect) {
    let area = centered(size, 78, 80);
    let text = HELP_TEXT;
    // Pre-wrap to the modal width so the scroll clamp is exact
    // (Paragraph's own wrap+scroll counts visual rows, which would
    // leave the last lines unreachable).
    let inner_w = (area.width as usize).saturating_sub(2);
    let wrapped = wrap_to_lines(text, inner_w);
    let total = wrapped.len();
    let inner_h = area.height.saturating_sub(2) as usize;
    let max_offset = total.saturating_sub(inner_h.max(1));
    let offset = app.help_scroll.min(max_offset);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(wrapped.join("\n"))
            .block(styled_block(&format!(
                " Help (?/Esc close · ↑↓ PgUp/Dn scroll · {}/{total}) ",
                offset + 1
            )))
            .scroll((offset.min(u16::MAX as usize) as u16, 0)),
        area,
    );
    draw_scrollbar(frame, area, total, offset, inner_h);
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
    use ratatui::{Terminal, backend::TestBackend};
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
        app.set_status(
            StatusKind::AutoOff,
            "AUTO: ON → OFF — manual only (r still works)",
        );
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

    fn rendered_frame(app: &App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut rows = Vec::new();
        for y in 0..height {
            let mut row = String::new();
            for x in 0..width {
                row.push_str(buffer[(x, y)].symbol());
            }
            rows.push(row);
        }
        rows.join("\n")
    }

    fn in_progress_app() -> App {
        use crate::tracking::engine::DispatchSource;
        use crate::worker::manager::{QueuedDispatch, WorkerInfo, WorkerStatus};
        use std::sync::{Arc, Mutex};
        let mut app = App::new(PathBuf::from("."));
        app.tab = Tab::InProgress;
        app.workers.push(WorkerInfo {
            id: "w1-pr42".into(),
            pr_number: 42,
            source: DispatchSource::Auto,
            reasons: vec![],
            dispatch_reasons: vec![],
            dispatch_sha: "abc123".into(),
            started_at: chrono::Utc::now(),
            status: WorkerStatus::Running,
            worktree_path: PathBuf::from("/data/worktrees/pr42-x"),
            log_path: PathBuf::from("/tmp/worker.log"),
            tail: Arc::new(Mutex::new(vec![])),
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            round_label: "r1".into(),
            backend: WorkerBackend::OpenCode,
            pid: Some(1234),
        });
        app.queue = [7, 8]
            .into_iter()
            .map(|pr_number| QueuedDispatch {
                pr_number,
                source: DispatchSource::Auto,
                enqueued_at: chrono::Utc::now(),
                categories: "ci".into(),
            })
            .collect();
        app
    }

    #[test]
    fn in_progress_highlight_moves_from_running_to_queued() {
        let mut app = in_progress_app();
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("> 1. PR #42"),
            "running worker highlighted at index 0:\n{frame}"
        );
        // Unified index 1 is the first queued PR (running count is 1).
        app.worker_selected = 1;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("> 1. PR #7"),
            "queued PR highlighted in the queue pane:\n{frame}"
        );
        assert!(
            frame.contains("PR #7 queued via"),
            "output tail shows the queued placeholder:\n{frame}"
        );
    }

    /// PR numbers visible in the Dashboard list pane, in row order.
    /// The list sits above the Details block, so stop at its title
    /// line (the Details pane repeats the selected PR's number).
    fn visible_dashboard_prs(frame: &str) -> Vec<u64> {
        frame
            .lines()
            .take_while(|line| !line.contains(" Details"))
            .filter_map(|line| {
                line.split_whitespace().find_map(|token| {
                    token
                        .strip_prefix('#')
                        .and_then(|digits| digits.parse::<u64>().ok())
                })
            })
            .collect()
    }

    /// PR numbers visible in the queued-workers pane, in row order.
    /// Queue rows carry a distinctive suffix (wide frames only, so
    /// the suffix is not truncated away).
    fn visible_queued_prs(frame: &str) -> Vec<u64> {
        frame
            .lines()
            .filter(|line| line.contains("waiting for a free slot"))
            .filter_map(|line| line.split("PR #").nth(1))
            .filter_map(|rest| {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                digits.parse::<u64>().ok()
            })
            .collect()
    }

    fn many_pr_app(count: u64) -> App {
        let mut app = App::new(PathBuf::from("."));
        app.prs = (0..count)
            .map(|i| {
                let mut pr = crate::domain::test_support::base_pr();
                pr.number = 100 + i;
                pr.title = format!("Fix thing {}", 100 + i);
                pr
            })
            .collect();
        app
    }

    #[test]
    fn dashboard_list_viewport_stable_when_cursor_moves_inside_it() {
        let mut app = many_pr_app(30);
        // Deep selection: viewport shows the last page.
        app.selected = 29;
        let frame = rendered_frame(&app, 80, 24);
        let visible = visible_dashboard_prs(&frame);
        assert!(
            visible.len() >= 4,
            "need several visible rows to test hysteresis, got {visible:?}:\n{frame}"
        );
        assert_eq!(*visible.last().unwrap(), 129, "deep render:\n{frame}");
        let first_idx = (visible[0] - 100) as usize;

        // Moving up while the cursor stays inside the viewport must
        // not scroll it (#36: previously pinned to the bottom row).
        for sel in (first_idx..29).rev() {
            app.selected = sel;
            let frame = rendered_frame(&app, 80, 24);
            assert_eq!(
                visible_dashboard_prs(&frame),
                visible,
                "viewport scrolled with cursor at index {sel}:\n{frame}"
            );
        }

        // Crossing the top edge scrolls by exactly one row.
        app.selected = first_idx - 1;
        let frame = rendered_frame(&app, 80, 24);
        let shifted = visible_dashboard_prs(&frame);
        assert_eq!(shifted.len(), visible.len(), "top-edge render:\n{frame}");
        assert_eq!(shifted[0], visible[0] - 1, "top-edge render:\n{frame}");

        // Moving down inside the viewport is stable again, and
        // crossing the bottom edge scrolls by exactly one row.
        let bottom_idx = (*shifted.last().unwrap() - 100) as usize;
        for sel in (first_idx - 1)..=bottom_idx {
            app.selected = sel;
            let frame = rendered_frame(&app, 80, 24);
            assert_eq!(
                visible_dashboard_prs(&frame),
                shifted,
                "viewport scrolled with cursor at index {sel}:\n{frame}"
            );
        }
        app.selected = bottom_idx + 1;
        let frame = rendered_frame(&app, 80, 24);
        let shifted = visible_dashboard_prs(&frame);
        assert_eq!(shifted[0], visible[0], "bottom-edge render:\n{frame}");
        assert_eq!(
            *shifted.last().unwrap(),
            100 + bottom_idx as u64 + 1,
            "bottom-edge render:\n{frame}"
        );
    }

    #[test]
    fn dashboard_list_shrink_near_end_keeps_cursor_visible_on_filled_page() {
        let mut app = many_pr_app(30);
        app.selected = 29;
        let frame = rendered_frame(&app, 80, 24);
        let viewport = visible_dashboard_prs(&frame).len();
        assert!(viewport >= 4, "need several visible rows:\n{frame}");

        // List shrinks under a deep selection/offset (e.g. a refresh
        // drops PRs while the cursor sits near the end).
        app.prs.truncate(12);
        for _ in 0..2 {
            let frame = rendered_frame(&app, 80, 24);
            let visible = visible_dashboard_prs(&frame);
            assert_eq!(
                *visible.last().unwrap(),
                111,
                "clamped cursor must stay visible:\n{frame}"
            );
            assert_eq!(
                visible.len(),
                viewport.min(12),
                "pane must stay filled, not stranded on a high offset:\n{frame}"
            );
            assert_eq!(visible[0], 112 - visible.len() as u64, "render:\n{frame}");
        }
    }

    #[test]
    fn in_progress_queue_viewport_stable_when_cursor_moves_inside_it() {
        use crate::tracking::engine::DispatchSource;
        use crate::worker::manager::QueuedDispatch;
        let mut app = App::new(PathBuf::from("."));
        app.tab = Tab::InProgress;
        app.queue = (0..20)
            .map(|i| QueuedDispatch {
                pr_number: 200 + i,
                source: DispatchSource::Auto,
                enqueued_at: chrono::Utc::now(),
                categories: "ci".into(),
            })
            .collect();
        // Wide + tall: the queue pane caps at 6 rows (4 visible) and
        // rows must not truncate before their distinctive suffix.
        app.worker_selected = 19;
        let frame = rendered_frame(&app, 160, 50);
        let visible = visible_queued_prs(&frame);
        assert!(
            visible.len() >= 3,
            "need several visible queue rows, got {visible:?}:\n{frame}"
        );
        assert_eq!(*visible.last().unwrap(), 219, "deep render:\n{frame}");
        let first_idx = (visible[0] - 200) as usize;

        for sel in (first_idx..19).rev() {
            app.worker_selected = sel;
            let frame = rendered_frame(&app, 160, 50);
            assert_eq!(
                visible_queued_prs(&frame),
                visible,
                "queue viewport scrolled with cursor at index {sel}:\n{frame}"
            );
        }
        app.worker_selected = first_idx - 1;
        let frame = rendered_frame(&app, 160, 50);
        let shifted = visible_queued_prs(&frame);
        assert_eq!(shifted[0], visible[0] - 1, "top-edge render:\n{frame}");
    }

    #[test]
    fn in_progress_multiple_workers_show_status_with_long_reasons() {
        use crate::tracking::engine::DispatchSource;
        use crate::worker::manager::{WorkerInfo, WorkerStatus};
        use std::sync::{Arc, Mutex};
        let mut app = App::new(PathBuf::from("."));
        app.tab = Tab::InProgress;
        let worker = |id: &str,
                      pr_number: u64,
                      status: WorkerStatus,
                      round_label: &str,
                      reasons: Vec<String>| WorkerInfo {
            id: id.into(),
            pr_number,
            source: DispatchSource::Manual,
            reasons,
            dispatch_reasons: vec![],
            dispatch_sha: "abc123".into(),
            started_at: chrono::Utc::now(),
            status,
            worktree_path: PathBuf::from(format!("/data/pr{pr_number}")),
            log_path: PathBuf::from(format!("/tmp/worker-{id}.log")),
            tail: Arc::new(Mutex::new(vec![])),
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            round_label: round_label.into(),
            backend: WorkerBackend::ClaudeCode,
            pid: None,
        };
        app.workers.push(worker(
            "w4-pr27328",
            27328,
            WorkerStatus::Running,
            "E1 R2",
            vec!["ci:affected-test (1/1)".into(), "ci:general-test".into()],
        ));
        // The second worker's reason list is longer than the space
        // left after its round segment, and it is still preparing its
        // worktree. Its status must still be shown (regression: the
        // row used to end at `round r1` with no status at all).
        app.workers.push(worker(
            "w5-pr25799",
            25799,
            WorkerStatus::PreparingWorktree,
            "r1",
            vec![
                "ci:affected-test (1/1)".into(),
                "ci:general-test".into(),
                "ci:build-and-test (windows)".into(),
                "ci:lint-and-typecheck".into(),
                "thread:PRRT_kwDOPh9k3s5-example-thread-id".into(),
                "review:changes_requested".into(),
            ],
        ));
        for (width, height) in [(150u16, 40u16), (80, 24)] {
            let frame = rendered_frame(&app, width, height);
            let row_running = frame
                .lines()
                .find(|l| l.contains("PR #27328"))
                .expect("running worker row must render");
            assert!(
                row_running.contains("Running"),
                "first worker row must show its status at {width}x{height}:\n{frame}"
            );
            let row_preparing = frame
                .lines()
                .find(|l| l.contains("PR #25799"))
                .expect("preparing worker row must render");
            assert!(
                row_preparing.contains("Preparing worktree"),
                "second worker row must show its status at {width}x{height}:\n{frame}"
            );
        }
    }

    fn actionable_pr() -> PullRequestSnapshot {
        let mut pr = crate::domain::test_support::base_pr();
        pr.number = 42;
        pr.title = "Fix the very important deployment pipeline thing".into();
        pr.head_sha = "aaa111bbb222".into();
        pr.checks = vec![
            crate::domain::test_support::check(
                "build",
                "aaa111bbb222",
                CheckStatus::Completed,
                Conclusion::Success,
            ),
            crate::domain::test_support::check(
                "tests",
                "aaa111bbb222",
                CheckStatus::Completed,
                Conclusion::Failure,
            ),
        ];
        pr
    }

    #[test]
    fn settings_backend_row_and_all_backend_tools_visible_at_80x24() {
        let mut app = App::new(PathBuf::from("."));
        app.tab = Tab::Settings;
        // At 80x24 the settings block is height-adaptive (#43): the
        // scrollable list shows the last rows when row 9 is selected,
        // keeping the read-only Tools line visible below.
        app.settings_selected = 9;
        app.deps.git = Some("git version 2.0".into());
        app.deps.gh = Some("gh version 2.0".into());
        app.deps.opencode = Some("opencode 1.0".into());
        // claude/codex/copilot remain missing (None).
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("Worker backend"),
            "backend row missing:\n{frame}"
        );
        assert!(
            frame.contains("OpenCode"),
            "default backend value missing:\n{frame}"
        );
        for program in ["opencode ✓", "claude ✗", "codex ✗", "copilot ✗"] {
            assert!(
                frame.contains(program),
                "Tools line missing {program}:\n{frame}"
            );
        }
        // Every backend label (incl. the longest, "Copilot CLI") and
        // the cycle hint must fit at 80 cols (#12 QA row: Settings
        // row 10 not clipped).
        for backend in WorkerBackend::ALL {
            app.settings.worker_backend = backend;
            let frame = rendered_frame(&app, 80, 24);
            assert!(
                frame.contains(backend.label()),
                "backend label {} missing at 80x24:\n{frame}",
                backend.label()
            );
            assert!(
                frame.contains("←→ cycle"),
                "backend hint clipped at 80 cols for {}:\n{frame}",
                backend.label()
            );
        }
        app.settings.worker_backend = WorkerBackend::Copilot;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("Copilot CLI"),
            "selected backend label missing:\n{frame}"
        );
        // The selected (missing) backend is verbose in Tools;
        // unselected ones stay compact.
        assert!(
            frame.contains("copilot ✗ missing"),
            "selected missing backend must show verbose Tools entry:\n{frame}"
        );
        assert!(
            frame.contains("claude ✗"),
            "unselected stays compact:\n{frame}"
        );
    }

    #[test]
    fn settings_tab_badge_fires_only_for_missing_selected_backend() {
        let mut app = App::new(PathBuf::from("."));
        app.deps.git = Some("git version 2.0".into());
        app.deps.gh = Some("gh version 2.0".into());
        app.deps.opencode = Some("opencode 1.0".into());
        // Unselected claude/codex/copilot missing: no badge.
        let tabs = rendered_row(&app, 80, 3);
        assert!(
            !tabs.contains("Settings !"),
            "unselected missing backends must not badge: {tabs:?}"
        );
        // Selected backend missing: badge fires.
        app.settings.worker_backend = WorkerBackend::Copilot;
        let tabs = rendered_row(&app, 80, 3);
        assert!(
            tabs.contains("Settings !"),
            "missing selected backend must badge Settings: {tabs:?}"
        );
    }

    #[test]
    fn in_progress_row_shows_backend_label_at_80x24() {
        // Every backend label, including the longest ("Copilot CLI"),
        // must survive on the row at 80 cols without pushing the
        // status segment off (#12 QA row: In Progress backend label).
        for backend in WorkerBackend::ALL {
            let mut app = in_progress_app();
            app.workers[0].backend = backend;
            let frame = rendered_frame(&app, 80, 24);
            let row = frame
                .lines()
                .find(|l| l.contains("PR #42"))
                .expect("running worker row must render");
            assert!(
                row.contains(backend.label()),
                "backend {} missing from row: {row:?}",
                backend.label()
            );
            assert!(
                row.contains("Running"),
                "status pushed off row for {}: {row:?}",
                backend.label()
            );
        }
    }

    #[test]
    fn header_deps_line_shows_selected_backend_at_noncompact_size() {
        // Non-compact header line 2 carries `Deps: <summary>` for the
        // *selected* backend only (`DepsStatus::summary`). At 80x24 the
        // header compacts to one line and deps detail lives in the
        // banner/badge/Settings instead (covered by the badge test).
        let mut app = App::new(PathBuf::from("."));
        app.deps.git = Some("git 2.0".into());
        app.deps.gh = Some("gh 2.0".into());
        // All four backend CLIs missing (None).
        for backend in WorkerBackend::ALL {
            app.settings.worker_backend = backend;
            let frame = rendered_frame(&app, 150, 40);
            let row = frame
                .lines()
                .find(|l| l.contains("Deps:"))
                .expect("non-compact header must show a Deps line");
            assert!(
                row.contains(&format!("{} MISSING", backend.program())),
                "selected backend {} missing from Deps line: {row:?}",
                backend.program()
            );
        }
    }

    #[test]
    fn help_text_is_backend_generic() {
        // #12 acceptance: no user-facing string may claim OpenCode is
        // the only worker. HELP_TEXT speaks of "the selected worker
        // CLI" + Settings row 10, never a specific backend.
        assert!(
            !HELP_TEXT.contains("OpenCode"),
            "HELP_TEXT must not name a single backend:\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("selected worker CLI"),
            "HELP_TEXT must generalise the round-counting line:\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("Settings row 10"),
            "HELP_TEXT must point at the Worker backend setting:\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("Settings rows 2–5"),
            "HELP_TEXT must document the auto-resolve scope rows (#43):\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("lone review thread"),
            "HELP_TEXT must document that only Needs Attention covers thread-only PRs (#43):\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("manual r ignores the scope"),
            "HELP_TEXT must document that manual r ignores the scope (#43):\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("Press R on the Dashboard"),
            "HELP_TEXT must document the round reset:\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("Exhausted chip (e) lists PRs whose auto budget is spent"),
            "HELP_TEXT must document the Exhausted chip (#46):\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("u update PR with its base branch"),
            "HELP_TEXT must document the update-with-base action:\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("never settle clean"),
            "HELP_TEXT must document unusual-terminal checks (#18):\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("skipped/neutral count as passing"),
            "HELP_TEXT must document skipped/neutral passing (#18):\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("Space/n/h/i/t/c/w/v/m/e select filter chip"),
            "HELP_TEXT must document the single-select filter keys (#21/#46):\n{HELP_TEXT}"
        );
        assert!(
            !HELP_TEXT.contains("1..8"),
            "HELP_TEXT must not claim numeric filter-chip keys (#21):\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("Home oldest"),
            "HELP_TEXT must document the Logs Home key (#38):\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("End newest"),
            "HELP_TEXT must document the Logs End key (#38):\n{HELP_TEXT}"
        );
        assert!(
            !HELP_TEXT.contains("Home newest") && !HELP_TEXT.contains("End oldest"),
            "HELP_TEXT must not keep the inverted Logs keys (#38):\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("resolves a review thread its fix addressed"),
            "HELP_TEXT must document resolving addressed threads (#44):\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("leaves every other thread open"),
            "HELP_TEXT must document leaving unaddressed threads open (#44):\n{HELP_TEXT}"
        );
        assert!(
            HELP_TEXT.contains("cannot reach\nGitHub cannot resolve threads"),
            "HELP_TEXT must document the unreachable-worker limitation (#44):\n{HELP_TEXT}"
        );
    }

    #[test]
    fn header_signals_narrowed_auto_resolve_scope() {
        // #43: AUTO ON with a narrowed scope suffixes the scope in
        // the header; the default all-actionable scope keeps the
        // bare span, and AUTO OFF is unchanged.
        let mut app = App::new(PathBuf::from("."));
        app.settings.auto_resolve_enabled = true;
        let frame = rendered_frame(&app, 150, 40);
        let row = frame
            .lines()
            .find(|l| l.contains("AUTO ON"))
            .expect("header must show AUTO ON");
        assert!(
            !row.contains("AUTO ON ("),
            "default scope must not suffix the header: {row:?}"
        );
        app.settings.auto_resolve_categories = vec![AutoResolveKind::CiFailed];
        let frame = rendered_frame(&app, 150, 40);
        assert!(
            frame.contains("AUTO ON (CI Failed)"),
            "narrowed scope must be signalled in the header:\n{frame}"
        );
        app.settings.auto_resolve_categories = vec![];
        let frame = rendered_frame(&app, 150, 40);
        assert!(
            frame.contains("AUTO ON (none)"),
            "empty scope must read as (none) in the header:\n{frame}"
        );
        app.settings.auto_resolve_enabled = false;
        let frame = rendered_frame(&app, 150, 40);
        assert!(
            frame.contains("AUTO OFF") && !frame.contains("AUTO ON (none)"),
            "OFF header unchanged:\n{frame}"
        );
    }

    /// Style of the first cell of `needle` in the rendered frame:
    /// `(fg, modifier)`. Header needles are ASCII/`·` only (both
    /// single-width), so the char index equals the column.
    fn style_of_text(app: &App, width: u16, height: u16, needle: &str) -> (Color, Modifier) {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        for y in 0..height {
            let mut row = String::new();
            for x in 0..width {
                row.push_str(buffer[(x, y)].symbol());
            }
            if let Some(idx) = row.find(needle) {
                let x = row[..idx].chars().count() as u16;
                let cell = &buffer[(x, y)];
                return (cell.fg, cell.modifier);
            }
        }
        panic!("{needle:?} not rendered at {width}x{height}");
    }

    #[test]
    fn header_hierarchy_styles_needs_stale_and_auto() {
        // #45: the top triage signals are visually distinct from
        // neutral bookkeeping — needs>0 red-bold (like the tab
        // badge / PR rows), STALE yellow-bold, AUTO OFF yellow-bold
        // (caution), AUTO ON green-bold.
        let mut app = App::new(PathBuf::from("."));
        app.prs = vec![actionable_pr()];
        app.evaluations.insert(
            42,
            Evaluation {
                reasons: vec![ActionableReason::Conflict],
                carry_over: false,
            },
        );
        app.deps.git = Some("git 2.0".into());
        app.deps.gh = Some("gh 2.0".into());
        app.deps.opencode = Some("opencode 1.0".into());
        app.stale = true;
        app.last_refresh = Some(chrono::Utc::now());
        let (fg, mods) = style_of_text(&app, 150, 40, "1 need attention");
        assert_eq!(fg, Color::Red, "needs>0 must be red");
        assert!(mods.contains(Modifier::BOLD), "needs>0 must be bold");
        let (fg, mods) = style_of_text(&app, 150, 40, "STALE (last ok");
        assert_eq!(fg, Color::Yellow, "stale refresh must be yellow");
        assert!(mods.contains(Modifier::BOLD), "stale refresh must be bold");
        let (fg, mods) = style_of_text(&app, 150, 40, "AUTO OFF");
        assert_eq!(fg, Color::Yellow, "AUTO OFF is caution yellow");
        assert!(mods.contains(Modifier::BOLD), "AUTO OFF must be bold");
        app.settings.auto_resolve_enabled = true;
        let (fg, mods) = style_of_text(&app, 150, 40, "AUTO ON");
        assert_eq!(fg, Color::Green, "AUTO ON must be green");
        assert!(mods.contains(Modifier::BOLD), "AUTO ON must be bold");
        // Zero needs stays neutral — no red anywhere in the count.
        let bare = App::new(PathBuf::from("."));
        let (fg, _) = style_of_text(&bare, 150, 40, "0 need attention");
        assert_ne!(fg, Color::Red, "zero needs must not render red");
    }

    #[test]
    fn header_truncation_keeps_auto_at_intermediate_width() {
        // #45: between the compact cutoff (100) and 150 cols, a long
        // repo + fully narrowed scope + long deps versions must not
        // silently clip AUTO/deps off the right edge. Priority:
        // deps-OK sheds first; missing deps falls to its short tier
        // naming the missing program — AUTO (+ suffix) survives both.
        fn long_header_app(backend_missing: bool) -> App {
            let mut app = App::new(PathBuf::from("."));
            app.repo = Some(crate::git::repository::RepoDiscovery {
                root: PathBuf::from("."),
                remote_name: "origin".into(),
                remote_url: String::new(),
                repo: RepositoryId::new(
                    "github.com",
                    "a-very-long-owner-name-for-truncation",
                    "a-very-long-repository-name",
                ),
            });
            app.deps.git = Some("git version 2.50.0.windows.1".into());
            app.deps.gh = Some("gh version 2.65.0".into());
            if !backend_missing {
                app.deps.opencode = Some("opencode 1.2.3".into());
            }
            app.settings.auto_resolve_enabled = true;
            app.settings.auto_resolve_categories = vec![
                AutoResolveKind::CiFailed,
                AutoResolveKind::ChangesRequested,
                AutoResolveKind::Conflicted,
            ];
            app
        }
        let suffix = "AUTO ON (CI Failed, Changes Requested, Conflicted)";
        // Deps OK: the dim summary is shed whole before AUTO's
        // suffix is shortened.
        let frame = rendered_frame(&long_header_app(false), 120, 40);
        assert!(
            frame.contains(suffix),
            "AUTO + scope must survive at 120 cols:\n{frame}"
        );
        assert!(
            !frame.contains("Deps:"),
            "deps-OK segment sheds first at 120 cols:\n{frame}"
        );
        // Selected backend missing: short tier keeps the fact and
        // the Logs/Settings pointer at 120 cols.
        let frame = rendered_frame(&long_header_app(true), 120, 40);
        assert!(
            frame.contains(suffix),
            "AUTO + scope must survive missing-deps at 120 cols:\n{frame}"
        );
        assert!(
            frame.contains("opencode MISSING") && frame.contains("see Logs/Settings"),
            "missing-deps short tier must survive at 120 cols:\n{frame}"
        );
    }

    #[test]
    fn compact_header_keeps_auto_and_needs_at_tiny_sizes() {
        // #45: in compact chrome the identity/counts segments yield
        // before AUTO/needs, so both survive in the header itself
        // at 80x24 even with a long repo name.
        let mut app = App::new(PathBuf::from("."));
        app.repo = Some(crate::git::repository::RepoDiscovery {
            root: PathBuf::from("."),
            remote_name: "origin".into(),
            remote_url: String::new(),
            repo: RepositoryId::new(
                "github.com",
                "a-very-long-owner-name-for-truncation",
                "a-very-long-repository-name",
            ),
        });
        app.prs = vec![actionable_pr()];
        app.evaluations.insert(
            42,
            Evaluation {
                reasons: vec![ActionableReason::Conflict],
                carry_over: false,
            },
        );
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("AUTO OFF") && frame.contains("need attention"),
            "AUTO + needs must survive the compact header at 80x24:\n{frame}"
        );
        // At 40x10 / 24x8 the fixed layout constraints sum past the
        // terminal height and ratatui squeezes the header block to
        // its borders (pre-existing; row budget is unchanged by
        // #45), so the documented compact fallbacks carry the
        // facts: the status-bar hint shows the AUTO state and the
        // Dashboard tab badge shows the needs count.
        for (w, h) in [(40u16, 10u16), (24, 8)] {
            let frame = rendered_frame(&app, w, h);
            assert_eq!(frame.lines().count(), h as usize, "tiny {w}x{h} renders");
            assert!(
                frame.contains("auto OFF"),
                "AUTO fallback (status hint) must survive at {w}x{h}:\n{frame}"
            );
            // Which row survives the squeeze varies (tab bar at
            // 40x10, filter chips at 24x8); either fallback pins
            // the needs count.
            assert!(
                frame.contains("!1") || frame.contains("Needs:1"),
                "needs fallback (tab badge / filter chip) must survive at {w}x{h}:\n{frame}"
            );
        }
    }

    #[test]
    fn settings_scope_rows_visible_at_80x24_and_reachable_at_tiny() {
        let mut app = App::new(PathBuf::from("."));
        app.tab = Tab::Settings;
        app.settings.auto_resolve_categories = vec![AutoResolveKind::CiFailed];
        let frame = rendered_frame(&app, 80, 24);
        // At 80x24 the block is height-adaptive: rows 0-7 show at
        // selection 0; the backend row (9) is asserted after
        // selecting it below (the list scrolls to the selection).
        for label in [
            "Auto-resolve workers",
            "Auto-resolve: Needs Attention",
            "Auto-resolve: CI Failed",
            "Auto-resolve: Changes Requested",
            "Auto-resolve: Conflicted",
        ] {
            assert!(
                frame.contains(label),
                "settings row {label:?} missing at 80x24:\n{frame}"
            );
        }
        // Only the dispatchable kinds are offered: no Waiting /
        // Ready / Unusual CI scope rows.
        assert!(!frame.contains("Auto-resolve: Waiting"));
        assert!(!frame.contains("Auto-resolve: Unusual"));
        // Last row still reachable at tiny sizes via list offset.
        app.settings_selected = 9;
        for (w, h) in [(40u16, 10u16), (24, 8)] {
            let frame = rendered_frame(&app, w, h);
            assert_eq!(
                frame.lines().count(),
                h as usize,
                "tiny {w}x{h} must render"
            );
        }
        // And the backend row itself renders with the selection there.
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("Worker backend"),
            "backend row must stay visible with all scope rows:\n{frame}"
        );
    }

    #[test]
    fn details_names_out_of_scope_wait_and_line_count_stays_in_sync() {
        // #43: with AUTO on and this PR out of scope, Details says so
        // (one logical line, so detail_line_count stays in sync).
        let mut app = App::new(PathBuf::from("."));
        let pr = actionable_pr(); // CI failure on current head
        app.prs = vec![pr.clone()];
        app.evaluations.insert(42, evaluate(&pr, "me"));
        app.trackers
            .insert(42, crate::tracking::engine::TrackerState::new(42));
        app.settings.auto_resolve_enabled = true;
        app.settings.auto_resolve_categories = vec![AutoResolveKind::Conflicted];
        app.detail_expanded = true;
        app.detail_scroll = 10_000;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("Auto-resolve: scope Conflicted — this PR waits"),
            "out-of-scope wait must be named in Details:\n{frame}"
        );
        // In scope (CI Failed): no such line.
        app.settings.auto_resolve_categories = vec![AutoResolveKind::CiFailed];
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            !frame.contains("this PR waits"),
            "in-scope PR must not show the scope wait:\n{frame}"
        );
        // Line-count sync: enabling the scope line adds exactly one.
        app.settings.auto_resolve_categories = vec![AutoResolveKind::Conflicted];
        let scoped = detail_line_count(&app);
        app.settings.auto_resolve_categories = vec![AutoResolveKind::CiFailed];
        assert_eq!(
            detail_line_count(&app),
            scoped - 1,
            "scope line must be exactly one logical line at any width"
        );
        // Non-actionable PR: no scope line — it waits for other reasons
        // regardless of scope, and `r` would refuse too.
        let clean = crate::domain::test_support::base_pr();
        app.prs = vec![clean.clone()];
        app.evaluations.insert(clean.number, evaluate(&clean, "me"));
        app.trackers.insert(
            clean.number,
            crate::tracking::engine::TrackerState::new(clean.number),
        );
        app.settings.auto_resolve_categories = vec![AutoResolveKind::Conflicted];
        let clean_lines = detail_line_count(&app);
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            !frame.contains("this PR waits"),
            "non-actionable PR must not show the scope wait:\n{frame}"
        );
        // And switching the scope (or AUTO) adds no line for it either.
        app.settings.auto_resolve_categories = vec![];
        assert_eq!(detail_line_count(&app), clean_lines);
    }

    #[test]
    fn dashboard_row_columns_visible_at_80x24() {
        let mut app = App::new(PathBuf::from("."));
        app.prs = vec![actionable_pr()];
        app.evaluations.insert(
            42,
            Evaluation {
                reasons: vec![ActionableReason::Conflict],
                carry_over: false,
            },
        );
        let frame = rendered_frame(&app, 80, 24);
        assert!(frame.contains("#42"), "number missing:\n{frame}");
        assert!(
            frame.contains("Attention"),
            "status must not be pushed off at 80 cols:\n{frame}"
        );
        assert!(
            frame.contains("checks ✗1/2"),
            "checks column missing:\n{frame}"
        );
        assert!(
            frame.contains("rounds 0/3"),
            "rounds column missing:\n{frame}"
        );
        assert!(
            frame.contains("AUTO OFF"),
            "compact header must show AUTO state:\n{frame}"
        );
        // Tab badge for the actionable PR.
        let tabs = rendered_row(&app, 80, 3);
        assert!(tabs.contains("!1"), "dashboard badge missing: {tabs:?}");
    }

    #[test]
    fn dashboard_filter_chips_ten_in_order_wide_and_narrow() {
        use crate::domain::test_support::{base_pr, check};
        let mut app = App::new(PathBuf::from("."));
        let failing = actionable_pr();
        let mut clean = base_pr();
        clean.number = 43;
        clean.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Success,
        ));
        let mut unusual = base_pr();
        unusual.number = 44;
        unusual.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Cancelled,
        ));
        for pr in [&failing, &clean, &unusual] {
            app.evaluations.insert(pr.number, evaluate(pr, "me"));
        }
        app.prs = vec![failing, clean, unusual];
        // Wide: exactly the ten chips in order, with predicate counts
        // (All PRs = every PR; Needs/CI see the failing PR only;
        // Unusual CI/Waiting see the cancelled-check PR only;
        // Ready to Merge sees the clean PR only; Exhausted sees none —
        // no trackers in this fixture).
        let wide = rendered_frame(&app, 200, 24);
        let chips = [
            "[All PRs*:3]",
            "[Needs Attention:1]",
            "[Changes Requested:0]",
            "[CI Failed:1]",
            "[Unusual CI:1]",
            "[Conflicted:0]",
            "[Waiting:1]",
            "[Ready for Review:0]",
            "[Ready to Merge:1]",
            "[Exhausted:0]",
        ];
        let mut last = 0;
        for chip in chips {
            let at = wide
                .find(chip)
                .unwrap_or_else(|| panic!("wide chip row must contain {chip}:\n{wide}"));
            assert!(at >= last, "chips must appear in order: {chip}:\n{wide}");
            last = at;
        }
        // Mid widths (120): the wide row (~175 cols) does not fit, so
        // short labels must be used — all ten chips stay visible
        // instead of the last chips clipping off the 1-row chip area.
        let mid = rendered_frame(&app, 120, 24);
        for chip in [
            "[All*:3]",
            "[Needs:1]",
            "[Changes:0]",
            "[CI:1]",
            "[Unusual:1]",
            "[Conflict:0]",
            "[Wait:1]",
            "[Review:0]",
            "[Merge:1]",
            "[Exhausted:0]",
        ] {
            assert!(
                mid.contains(chip),
                "120-col chip row must contain {chip}:\n{mid}"
            );
        }
        // 165 cols was just-wide for nine chips; with ten (~175 cols
        // at these counts) it is now narrow (short labels), and 180
        // fits the wide row again.
        let still_narrow = rendered_frame(&app, 165, 24);
        assert!(
            still_narrow.contains("[Merge:1]")
                && still_narrow.contains("[Exhausted:0]")
                && !still_narrow.contains("[Ready to Merge:1]"),
            "165-col chip row must use short labels:\n{still_narrow}"
        );
        let just_wide = rendered_frame(&app, 180, 24);
        assert!(
            just_wide.contains("[Ready to Merge:1]") && just_wide.contains("[Exhausted:0]"),
            "180-col chip row must show the last wide chips:\n{just_wide}"
        );
        // Narrow 80x24: all ten short labels still render (two-row
        // narrow layout) and the PR row keeps its status/checks columns.
        let narrow = rendered_frame(&app, 80, 24);
        for chip in [
            "[All*:3]",
            "[Needs:1]",
            "[Changes:0]",
            "[CI:1]",
            "[Unusual:1]",
            "[Conflict:0]",
            "[Wait:1]",
            "[Review:0]",
            "[Merge:1]",
            "[Exhausted:0]",
        ] {
            assert!(
                narrow.contains(chip),
                "narrow chip row must contain {chip}:\n{narrow}"
            );
        }
        assert!(
            narrow.contains("checks ✗1/2"),
            "checks column must survive at 80x24:\n{narrow}"
        );
        assert!(
            narrow.contains("Attention"),
            "status column must survive at 80x24:\n{narrow}"
        );
        // Very narrow widths: the ten short labels (~117 cols) pack
        // onto 3+ rows and the chip area grows to fit them instead of
        // clipping the trailing chips (review finding on #35).
        for w in [40u16, 30] {
            let tiny = rendered_frame(&app, w, 24);
            for chip in [
                "[All*:3]",
                "[Needs:1]",
                "[Changes:0]",
                "[CI:1]",
                "[Unusual:1]",
                "[Conflict:0]",
                "[Wait:1]",
                "[Review:0]",
                "[Merge:1]",
                "[Exhausted:0]",
            ] {
                assert!(
                    tiny.contains(chip),
                    "{w}-col chip rows must contain {chip}:\n{tiny}"
                );
            }
        }
    }

    fn app_with_current_checks(checks: Vec<Check>) -> App {
        let mut app = App::new(PathBuf::from("."));
        let mut pr = actionable_pr();
        pr.checks = checks;
        let ev = evaluate(&pr, "me");
        app.evaluations.insert(42, ev);
        app.prs = vec![pr];
        app
    }

    fn pr_row_line(app: &App, width: u16, height: u16) -> String {
        let frame = rendered_frame(app, width, height);
        frame
            .lines()
            .find(|l| l.contains("#42") && l.contains("checks"))
            .unwrap_or_else(|| panic!("PR row with checks segment missing:\n{frame}"))
            .to_string()
    }

    fn detail_texts(app: &App, width: usize) -> Vec<String> {
        let pr = app.prs[0].clone();
        detail_lines(app, &pr, width)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn unusual_only_row_and_label_never_show_pass() {
        use crate::domain::test_support::*;
        for (conclusion, short, wide, word) in [
            (
                Conclusion::ActionRequired,
                "Action req",
                "Waiting CI action",
                "action_required",
            ),
            (
                Conclusion::Cancelled,
                "Cancelled",
                "CI cancelled",
                "cancelled",
            ),
            (Conclusion::Stale, "Stale", "CI stale", "stale"),
            (
                Conclusion::Unknown,
                "CI unknown",
                "CI unknown",
                "unknown: FUTURE_X",
            ),
        ] {
            let c = if conclusion == Conclusion::Unknown {
                check_raw(
                    "ci",
                    "aaa111bbb222",
                    CheckStatus::Completed,
                    conclusion,
                    Some("FUTURE_X"),
                )
            } else {
                check("ci", "aaa111bbb222", CheckStatus::Completed, conclusion)
            };
            let app = app_with_current_checks(vec![c]);
            // 80 cols: short status forms (row inner width < 84).
            let row = pr_row_line(&app, 80, 24);
            assert!(
                row.contains("checks !1/1"),
                "{conclusion:?} segment: {row:?}"
            );
            assert!(
                row.contains(short),
                "{conclusion:?} short label {short:?}: {row:?}"
            );
            assert!(
                !row.contains("✓"),
                "{conclusion:?} must not pass-mark the row: {row:?}"
            );
            assert!(
                !row.contains("Mergeable"),
                "{conclusion:?} must not label Mergeable: {row:?}"
            );
            // Wide: full label names the situation.
            let row_wide = pr_row_line(&app, 150, 40);
            assert!(
                row_wide.contains(wide),
                "{conclusion:?} wide label {wide:?}: {row_wide:?}"
            );
            assert!(
                row_wide.contains("checks !1/1"),
                "{conclusion:?} wide segment: {row_wide:?}"
            );
            // Details lists the check by name with its actual word.
            let texts = detail_texts(&app, 80);
            assert!(
                texts
                    .iter()
                    .any(|t| t == &format!("  unusual: ci ({word})")),
                "{conclusion:?} details listing: {texts:?}"
            );
            for (w, h) in [(40u16, 10u16), (24, 8)] {
                let frame = rendered_frame(&app, w, h);
                assert_eq!(
                    frame.lines().count(),
                    h as usize,
                    "tiny {w}x{h} must render"
                );
            }
        }
    }

    #[test]
    fn unusual_status_keeps_yellow_bold_style_at_narrow_width() {
        use crate::domain::test_support::*;
        // Regression: styling must come from the full label, not the
        // short form — "Cancelled"/"Stale"/"Action req" don't match
        // `status_style`'s prefixes and rendered dark gray at <84.
        for (conclusion, short, wide) in [
            (
                Conclusion::ActionRequired,
                "Action req",
                "Waiting CI action",
            ),
            (Conclusion::Cancelled, "Cancelled", "CI cancelled"),
            (Conclusion::Stale, "Stale", "CI stale"),
            (Conclusion::Unknown, "CI unknown", "CI unknown"),
        ] {
            let app = app_with_current_checks(vec![check(
                "ci",
                "aaa111bbb222",
                CheckStatus::Completed,
                conclusion,
            )]);
            let pr = app.prs[0].clone();
            for (width, text) in [(80usize, short), (150, wide)] {
                let line = pr_row(&app, &pr, width);
                let span = line
                    .spans
                    .iter()
                    .find(|s| &*s.content == text)
                    .unwrap_or_else(|| panic!("{conclusion:?} status span {text:?} missing"));
                assert_eq!(
                    span.style.fg,
                    Some(Color::Yellow),
                    "{conclusion:?} at width {width} must be yellow: {span:?}"
                );
                assert!(
                    span.style.add_modifier.contains(Modifier::BOLD),
                    "{conclusion:?} at width {width} must be bold: {span:?}"
                );
            }
        }
    }

    #[test]
    fn skipped_and_neutral_are_visually_distinct_from_success() {
        use crate::domain::test_support::*;
        let success = app_with_current_checks(vec![check(
            "ci",
            "aaa111bbb222",
            CheckStatus::Completed,
            Conclusion::Success,
        )]);
        let row = pr_row_line(&success, 80, 24);
        assert!(row.contains("checks ✓1"), "all-success row: {row:?}");
        assert!(
            !row.contains("○"),
            "all-success row must not show ○: {row:?}"
        );

        let skipped = app_with_current_checks(vec![check(
            "ci",
            "aaa111bbb222",
            CheckStatus::Completed,
            Conclusion::Skipped,
        )]);
        let row = pr_row_line(&skipped, 80, 24);
        assert!(row.contains("checks ○1"), "skipped-only row: {row:?}");
        assert!(
            !row.contains("✓1"),
            "skipped-only must not show ✓1: {row:?}"
        );
        assert!(
            detail_texts(&skipped, 80).iter().any(|t| t.contains("○ci")),
            "details skipped mark: {:?}",
            detail_texts(&skipped, 80)
        );

        let neutral = app_with_current_checks(vec![check(
            "ci",
            "aaa111bbb222",
            CheckStatus::Completed,
            Conclusion::Neutral,
        )]);
        let row = pr_row_line(&neutral, 80, 24);
        assert!(row.contains("checks ○1"), "neutral-only row: {row:?}");
        assert!(
            detail_texts(&neutral, 80).iter().any(|t| t.contains("◐ci")),
            "details neutral mark: {:?}",
            detail_texts(&neutral, 80)
        );

        let mixed = app_with_current_checks(vec![
            check(
                "a",
                "aaa111bbb222",
                CheckStatus::Completed,
                Conclusion::Success,
            ),
            check(
                "b",
                "aaa111bbb222",
                CheckStatus::Completed,
                Conclusion::Skipped,
            ),
        ]);
        let row = pr_row_line(&mixed, 80, 24);
        assert!(row.contains("checks ✓1/○1"), "mixed passing row: {row:?}");
    }

    #[test]
    fn empty_rollup_shows_no_checks_marker_not_a_pass() {
        let app = app_with_current_checks(vec![]);
        let row = pr_row_line(&app, 80, 24);
        assert!(row.contains("checks —0"), "empty rollup row: {row:?}");
        assert!(
            !row.contains("✓0"),
            "empty rollup must not show ✓0: {row:?}"
        );
        // Vacuous clean settle is pinned: mergeable MERGEABLE still
        // labels Mergeable at wide sizes even with no checks.
        let row_wide = pr_row_line(&app, 150, 40);
        assert!(
            row_wide.contains("Mergeable"),
            "empty+mergeable wide row: {row_wide:?}"
        );
        assert!(
            detail_texts(&app, 80).iter().any(|t| t == "Checks: none"),
            "details empty rollup: {:?}",
            detail_texts(&app, 80)
        );
    }

    #[test]
    fn pending_precedence_and_pending_words_in_details() {
        use crate::domain::test_support::*;
        let app = app_with_current_checks(vec![
            check(
                "gate",
                "aaa111bbb222",
                CheckStatus::Waiting,
                Conclusion::Unknown,
            ),
            check(
                "exp",
                "aaa111bbb222",
                CheckStatus::Expected,
                Conclusion::Unknown,
            ),
            check(
                "ci",
                "aaa111bbb222",
                CheckStatus::Completed,
                Conclusion::Cancelled,
            ),
        ]);
        let row = pr_row_line(&app, 80, 24);
        assert!(
            row.contains("checks …3"),
            "pending wins the segment: {row:?}"
        );
        assert!(
            row.contains("Waiting CI"),
            "pending wins the label: {row:?}"
        );
        let texts = detail_texts(&app, 80);
        assert!(
            texts.iter().any(|t| t == "  pending: gate (waiting)"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "  pending: exp (expected)"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "  unusual: ci (cancelled)"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("…gate")),
            "pending mark: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("!ci")),
            "unusual mark: {texts:?}"
        );
        // Listing line counts are width-independent (scroll sync).
        let counts: Vec<usize> = [12usize, 38, 80]
            .iter()
            .map(|w| detail_texts(&app, *w).len())
            .collect();
        assert!(
            counts.windows(2).all(|c| c[0] == c[1]),
            "width-dependent counts: {counts:?}"
        );
    }

    #[test]
    fn failure_plus_unusual_stays_red_and_actionable() {
        use crate::domain::test_support::*;
        let app = app_with_current_checks(vec![
            check(
                "ci",
                "aaa111bbb222",
                CheckStatus::Completed,
                Conclusion::Failure,
            ),
            check(
                "deploy",
                "aaa111bbb222",
                CheckStatus::Completed,
                Conclusion::ActionRequired,
            ),
        ]);
        let row = pr_row_line(&app, 80, 24);
        assert!(row.contains("checks ✗1/2"), "failure segment wins: {row:?}");
        assert!(row.contains("Attention"), "actionable label: {row:?}");
        let texts = detail_texts(&app, 80);
        assert!(texts.iter().any(|t| t == "  failed: ci"), "{texts:?}");
        assert!(
            texts
                .iter()
                .any(|t| t == "  unusual: deploy (action_required)"),
            "{texts:?}"
        );
    }

    #[test]
    fn details_scroll_reveals_bottom_lines_at_24_rows() {
        let mut app = App::new(PathBuf::from("."));
        let mut pr = actionable_pr();
        // 8 failed checks push the episode lines below the fold.
        pr.checks = (0..8)
            .map(|i| {
                crate::domain::test_support::check(
                    &format!("check-{i}"),
                    "aaa111bbb222",
                    CheckStatus::Completed,
                    Conclusion::Failure,
                )
            })
            .collect();
        app.prs = vec![pr];
        let mut tracker = crate::tracking::engine::TrackerState::new(42);
        tracker.last_stop_reason = Some("budget exhausted".into());
        app.trackers.insert(42, tracker);
        app.detail_expanded = true;
        let top = rendered_frame(&app, 80, 24);
        assert!(
            !top.contains("Episode 1"),
            "episode lines should be clipped before scrolling:\n{top}"
        );
        app.detail_scroll = 10_000;
        let scrolled = rendered_frame(&app, 80, 24);
        assert!(
            scrolled.contains("Episode 1"),
            "scrolling must reveal episode lines:\n{scrolled}"
        );
        assert!(
            scrolled.contains("Stop/wait reason"),
            "scrolling must reveal the stop reason:\n{scrolled}"
        );
    }

    #[test]
    fn open_in_browser_button_shows_in_expanded_details_and_retargets() {
        let mut app = App::new(PathBuf::from("."));
        let mut second = actionable_pr();
        second.number = 43;
        second.url = "https://github.com/me/repo/pull/43".into();
        app.prs = vec![actionable_pr(), second];
        app.detail_expanded = true;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("[ Open PR #42 in browser (o) ]"),
            "button for selected PR #42 missing at 80x24:\n{frame}"
        );
        // Collapsed Details preview carries no button.
        app.detail_expanded = false;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            !frame.contains("[ Open PR #42 in browser (o) ]"),
            "button must only show in expanded Details:\n{frame}"
        );
        // Selecting another PR re-targets the button at that PR.
        app.detail_expanded = true;
        app.selected = 1;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("[ Open PR #43 in browser (o) ]"),
            "button must re-target selected PR #43:\n{frame}"
        );
        assert!(
            !frame.contains("[ Open PR #42 in browser (o) ]"),
            "button must not still name PR #42:\n{frame}"
        );
    }

    #[test]
    fn open_in_browser_button_keeps_line_count_in_sync_and_survives_tiny() {
        let mut app = App::new(PathBuf::from("."));
        app.prs = vec![actionable_pr()];
        let collapsed = detail_line_count(&app);
        app.detail_expanded = true;
        assert_eq!(
            detail_line_count(&app),
            collapsed + 2,
            "expanded Details adds exactly the open + update button lines at any width"
        );
        // Full label fits at 40 cols too (inner width 38).
        for width in [80u16, 40] {
            let frame = rendered_frame(&app, width, 24);
            assert!(
                frame.contains("[ Open PR #42 in browser (o) ]"),
                "button missing at {width}x24:\n{frame}"
            );
        }
        // Narrower widths fall back to the shorter label tiers
        // (inner width = terminal width - 2 borders).
        for (width, expected) in [(26u16, "[ Open in browser (o) ]"), (24, "[ Open (o) ]")] {
            let frame = rendered_frame(&app, width, 24);
            assert!(
                frame.contains(expected),
                "short-tier button {expected:?} missing at {width}x24:\n{frame}"
            );
        }
        for (w, h) in [(40u16, 10u16), (24, 8), (120, 3)] {
            let frame = rendered_frame(&app, w, h);
            assert_eq!(
                frame.lines().count(),
                h as usize,
                "tiny {w}x{h} must render"
            );
        }
    }

    fn exhausted_app() -> App {
        let mut app = App::new(PathBuf::from("."));
        app.prs = vec![actionable_pr()];
        app.evaluations.insert(
            42,
            Evaluation {
                reasons: vec![ActionableReason::Conflict],
                carry_over: false,
            },
        );
        let mut tracker = crate::tracking::engine::TrackerState::new(42);
        tracker.auto_rounds_used = 3;
        tracker.phase = crate::tracking::engine::Phase::Exhausted;
        tracker.last_stop_reason = Some("auto round budget exhausted (3/3)".into());
        app.trackers.insert(42, tracker);
        app
    }

    #[test]
    fn reset_rounds_button_shows_in_expanded_details_only_with_tracker() {
        let mut app = exhausted_app();
        app.detail_expanded = true;
        app.detail_scroll = 10_000;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("[ Reset rounds (R) ]"),
            "reset button missing at 80x24:\n{frame}"
        );
        assert!(
            frame.contains("auto rounds 3/3"),
            "exhausted counters missing:\n{frame}"
        );
        // Collapsed Details preview carries no button.
        app.detail_expanded = false;
        app.detail_scroll = 0;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            !frame.contains("[ Reset rounds (R) ]"),
            "button must only show in expanded Details:\n{frame}"
        );
        // No tracker -> no episode line and no button, even expanded.
        app.trackers.remove(&42);
        app.detail_expanded = true;
        app.detail_scroll = 10_000;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            !frame.contains("[ Reset rounds (R) ]"),
            "button must not show without a tracker:\n{frame}"
        );
        assert!(
            !frame.contains("Episode 1"),
            "episode line must not show without a tracker:\n{frame}"
        );
    }

    #[test]
    fn reset_rounds_button_keeps_line_count_in_sync_and_survives_tiny() {
        let mut app = exhausted_app();
        app.detail_expanded = true;
        let expanded_no_tracker = {
            app.trackers.remove(&42);
            detail_line_count(&app)
        };
        let mut tracker = crate::tracking::engine::TrackerState::new(42);
        tracker.auto_rounds_used = 3;
        tracker.phase = crate::tracking::engine::Phase::Exhausted;
        app.trackers.insert(42, tracker);
        // With a tracker, expanded Details adds the episode line, the
        // reset button line and the AUTO-off hint over the bare pane.
        assert_eq!(detail_line_count(&app), expanded_no_tracker + 3);
        // Collapsed drops the open and update buttons (and the
        // reset button needs expanded Details), but keeps the
        // episode line + AUTO-off hint with a tracker present:
        // the two effects cancel against `expanded_no_tracker`.
        app.detail_expanded = false;
        assert_eq!(detail_line_count(&app), expanded_no_tracker);
        app.detail_expanded = true;

        // Width tiers decide the label; the line always exists expanded.
        let pr = actionable_pr();
        let texts = |width: usize| -> Vec<String> {
            detail_lines(&app, &pr, width)
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect()
        };
        assert!(
            texts(38).iter().any(|t| t == "[ Reset rounds (R) ]"),
            "full tier missing at inner width 38: {:?}",
            texts(38)
        );
        assert!(
            texts(18).iter().any(|t| t == "[ Reset (R) ]"),
            "short tier missing at inner width 18: {:?}",
            texts(18)
        );
        assert_eq!(
            texts(12).len(),
            texts(38).len(),
            "button line must exist (empty) even when no tier fits"
        );
        assert!(
            !texts(12).iter().any(|t| t.contains("Reset")),
            "no tier fits at inner width 12: {:?}",
            texts(12)
        );
        for (w, h) in [(40u16, 10u16), (24, 8), (120, 3)] {
            let frame = rendered_frame(&app, w, h);
            assert_eq!(
                frame.lines().count(),
                h as usize,
                "tiny {w}x{h} must render"
            );
        }
        // Non-compact footer (the `R reset` hint fits at width >= 140).
        for width in [140u16, 160] {
            let frame = rendered_frame(&app, width, 40);
            assert!(
                frame.contains("R reset"),
                "footer reset hint missing at {width}x40:\n{frame}"
            );
            assert!(
                frame.contains("q quit"),
                "footer tail must not clip at {width}x40:\n{frame}"
            );
            assert!(
                frame.contains("PgUp/Dn") && frame.contains("r resolve"),
                "footer must keep its page/resolve wording at {width}x40:\n{frame}"
            );
            assert!(
                frame.contains("u update"),
                "footer update hint missing at {width}x40:\n{frame}"
            );
        }
    }

    #[test]
    fn update_with_base_button_shows_in_expanded_details_and_retargets() {
        let mut app = App::new(PathBuf::from("."));
        let mut second = actionable_pr();
        second.number = 43;
        second.base_ref = "release".into();
        second.url = "https://github.com/me/repo/pull/43".into();
        app.prs = vec![actionable_pr(), second];
        app.detail_expanded = true;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("[ Update with main (u) ]"),
            "update button naming the selected PR's base missing at 80x24:\n{frame}"
        );
        assert!(
            frame.contains("[ Open PR #42 in browser (o) ]"),
            "open button must sit next to the update button:\n{frame}"
        );
        // Collapsed Details preview carries no button.
        app.detail_expanded = false;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            !frame.contains("[ Update with main (u) ]"),
            "button must only show in expanded Details:\n{frame}"
        );
        // Selecting another PR re-targets the button at its base.
        app.detail_expanded = true;
        app.selected = 1;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("[ Update with release (u) ]"),
            "button must name PR #43's base:\n{frame}"
        );
        assert!(
            !frame.contains("[ Update with main (u) ]"),
            "button must not still name PR #42's base:\n{frame}"
        );
    }

    #[test]
    fn update_with_base_button_keeps_line_count_in_sync_and_survives_tiny() {
        let mut app = App::new(PathBuf::from("."));
        app.prs = vec![actionable_pr()];
        let collapsed = detail_line_count(&app);
        app.detail_expanded = true;
        assert_eq!(
            detail_line_count(&app),
            collapsed + 2,
            "expanded Details adds exactly the open + update button lines at any width"
        );
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("[ Update with main (u) ]"),
            "button missing at 80x24:\n{frame}"
        );

        // Width tiers decide the label (long base_ref falls back to
        // the short tier); the line always exists expanded.
        let mut pr = actionable_pr();
        pr.base_ref = "a-very-long-release-branch-name".into();
        let texts = |width: usize| -> Vec<String> {
            detail_lines(&app, &pr, width)
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect()
        };
        assert!(
            texts(38).iter().any(|t| t == "[ Update (u) ]"),
            "short tier missing at inner width 38: {:?}",
            texts(38)
        );
        assert!(
            !texts(38).iter().any(|t| t.contains("a-very-long")),
            "full tier must not overflow inner width 38: {:?}",
            texts(38)
        );
        assert!(
            texts(16).iter().any(|t| t == "[ Update (u) ]"),
            "short tier missing at inner width 16: {:?}",
            texts(16)
        );
        assert_eq!(
            texts(12).len(),
            texts(38).len(),
            "button line must exist (empty) even when no tier fits"
        );
        assert!(
            !texts(12).iter().any(|t| t.contains("Update")),
            "no tier fits at inner width 12: {:?}",
            texts(12)
        );
        for (w, h) in [(40u16, 10u16), (24, 8), (120, 3)] {
            let frame = rendered_frame(&app, w, h);
            assert_eq!(
                frame.lines().count(),
                h as usize,
                "tiny {w}x{h} must render"
            );
        }
    }

    #[test]
    fn reset_rounds_flips_status_label_and_counters_in_frame() {
        let mut app = exhausted_app();
        app.detail_expanded = true;
        app.detail_scroll = 10_000;
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("budget exhausted"),
            "exhausted label missing before reset:\n{frame}"
        );
        assert!(frame.contains("auto rounds 3/3"), "before reset:\n{frame}");
        app.trackers.get_mut(&42).unwrap().reset_rounds();
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("auto rounds 0/3"),
            "reset counters missing:\n{frame}"
        );
        assert!(
            !frame.contains("budget exhausted"),
            "stale exhausted label/reason must be gone:\n{frame}"
        );
    }

    #[test]
    fn needs_attention_label_names_hard_dispatch_gates() {
        // #20 finding 2: the label mirrors decide()'s hard-gate order
        // (details unavailable, then head not writable, then — auto
        // only — budget exhausted) so a PR that cannot dispatch says
        // why, instead of a bare "Needs Attention" that looks like a
        // broken `r`. Display-only: decide() still gates dispatch.
        fn gated_app(mutate: fn(&mut PullRequestSnapshot), exhausted: bool) -> App {
            let mut app = App::new(PathBuf::from("."));
            let mut pr = actionable_pr();
            mutate(&mut pr);
            app.evaluations.insert(42, evaluate(&pr, "me"));
            app.prs = vec![pr];
            if exhausted {
                let mut tracker = crate::tracking::engine::TrackerState::new(42);
                tracker.auto_rounds_used = 3;
                tracker.phase = crate::tracking::engine::Phase::Exhausted;
                app.trackers.insert(42, tracker);
            }
            app
        }
        let label = |app: &App| {
            let pr = app.prs[0].clone();
            pr_status_label(app, &pr)
        };
        for (name, mutate, exhausted, want) in [
            (
                "details unavailable",
                (|p: &mut PullRequestSnapshot| p.details_ok = false) as fn(&mut _),
                false,
                "Needs Attention (details unavailable)",
            ),
            (
                "head not pushable",
                (|p: &mut PullRequestSnapshot| p.head_can_push = false) as fn(&mut _),
                false,
                "Needs Attention (head not writable)",
            ),
            (
                "head owner missing",
                (|p: &mut PullRequestSnapshot| p.head_owner = None) as fn(&mut _),
                false,
                "Needs Attention (head not writable)",
            ),
            (
                "head repo missing",
                (|p: &mut PullRequestSnapshot| p.head_repo = None) as fn(&mut _),
                false,
                "Needs Attention (head not writable)",
            ),
            (
                "details beats unwritable (decide() order)",
                (|p: &mut PullRequestSnapshot| {
                    p.details_ok = false;
                    p.head_can_push = false;
                }) as fn(&mut _),
                false,
                "Needs Attention (details unavailable)",
            ),
            (
                "details beats budget exhausted",
                (|p: &mut PullRequestSnapshot| p.details_ok = false) as fn(&mut _),
                true,
                "Needs Attention (details unavailable)",
            ),
            (
                "unwritable beats budget exhausted",
                (|p: &mut PullRequestSnapshot| p.head_can_push = false) as fn(&mut _),
                true,
                "Needs Attention (head not writable)",
            ),
            (
                "exhausted alone keeps budget label",
                (|_p: &mut PullRequestSnapshot| {}) as fn(&mut _),
                true,
                "Needs Attention (budget exhausted)",
            ),
            (
                "plain actionable unchanged",
                (|_p: &mut PullRequestSnapshot| {}) as fn(&mut _),
                false,
                "Needs Attention",
            ),
        ] {
            let app = gated_app(mutate, exhausted);
            assert_eq!(label(&app), want, "{name}");
            // Still matches the red-bold `Needs Attention` styling and
            // the narrow-width short form, so rows never lose status.
            let pr = app.prs[0].clone();
            for (width, text) in [(80usize, "Attention"), (150, want)] {
                let line = pr_row(&app, &pr, width);
                let span = line
                    .spans
                    .iter()
                    .find(|s| &*s.content == text)
                    .unwrap_or_else(|| panic!("{name} status span {text:?} missing"));
                assert_eq!(span.style.fg, Some(Color::Red), "{name} at {width}");
                assert!(
                    span.style.add_modifier.contains(Modifier::BOLD),
                    "{name} at {width} must be bold: {span:?}"
                );
            }
        }
        // Tiny sizes still render with the status segment present.
        let app = gated_app(|p| p.details_ok = false, false);
        for (w, h) in [(40u16, 10u16), (24, 8)] {
            let frame = rendered_frame(&app, w, h);
            assert_eq!(
                frame.lines().count(),
                h as usize,
                "tiny {w}x{h} must render"
            );
            // At 24 cols the status short form truncates to "Atte…";
            // the row (number segment) must still render.
            assert!(
                frame.contains("#42"),
                "tiny {w}x{h} must keep the PR row:\n{frame}"
            );
        }
    }

    #[test]
    fn dashboard_badge_and_header_agree_on_orphaned_evaluation() {
        // #20 finding 1: an evaluation with no matching PR (orphaned
        // by a closed revalidation before the fix) must not inflate
        // the tab badge past the header count.
        let mut app = App::new(PathBuf::from("."));
        app.evaluations.insert(
            99,
            Evaluation {
                reasons: vec![ActionableReason::Conflict],
                carry_over: false,
            },
        );
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("0 need attention"),
            "header must count over prs only:\n{frame}"
        );
        assert!(
            !rendered_row(&app, 80, 3).contains("!1"),
            "badge must not count an orphaned evaluation"
        );
        // Positive control: a listed actionable PR counts in both.
        let pr = actionable_pr();
        app.evaluations.insert(42, evaluate(&pr, "me"));
        app.prs = vec![pr];
        let frame = rendered_frame(&app, 80, 24);
        assert!(frame.contains("1 need attention"), "{frame}");
        assert!(rendered_row(&app, 80, 3).contains("!1"));
    }

    #[test]
    fn action_required_label_yields_to_pending_and_settling() {
        // #20 finding 3 (decided in #18): ACTION_REQUIRED alone is
        // "Waiting CI action", but the pending-first and
        // settling-first precedences (mirroring decide()) still win.
        use crate::domain::test_support::*;
        let app = app_with_current_checks(vec![
            check(
                "gate",
                "aaa111bbb222",
                CheckStatus::Completed,
                Conclusion::ActionRequired,
            ),
            check(
                "run",
                "aaa111bbb222",
                CheckStatus::Waiting,
                Conclusion::Unknown,
            ),
        ]);
        let pr = app.prs[0].clone();
        assert_eq!(pr_status_label(&app, &pr), "Waiting CI");

        let mut app = app_with_current_checks(vec![check(
            "gate",
            "aaa111bbb222",
            CheckStatus::Completed,
            Conclusion::ActionRequired,
        )]);
        let mut tracker = crate::tracking::engine::TrackerState::new(42);
        tracker.phase = crate::tracking::engine::Phase::Settling;
        tracker.settling_started_at = Some(app.now());
        app.trackers.insert(42, tracker);
        let pr = app.prs[0].clone();
        assert_eq!(pr_status_label(&app, &pr), "Settling");
    }

    #[test]
    fn fatal_error_screen_shows_status_message() {
        // The fatal screen replaces the whole frame (no status bar),
        // so guard feedback set there must be rendered inline.
        let mut app = App::new(PathBuf::from("."));
        app.fatal_error = Some("no repository detected".into());
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("Press `r` to retry detection"),
            "fatal screen missing instructions:\n{frame}"
        );
        app.set_status(
            StatusKind::Info,
            "unavailable — repository error (r retry · q quit)",
        );
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("unavailable — repository error (r retry · q quit)"),
            "status set in fatal state must be visible on the fatal screen:\n{frame}"
        );
    }

    #[test]
    fn help_scroll_end_reaches_last_lines_at_24_rows() {
        let mut app = App::new(PathBuf::from("."));
        app.help = true;
        let top = rendered_frame(&app, 80, 24);
        assert!(
            !top.contains("force-push"),
            "help bottom must be out of view initially:\n{top}"
        );
        app.help_scroll = 10_000;
        let end = rendered_frame(&app, 80, 24);
        assert!(
            end.contains("force-push"),
            "scrolling to End must reveal the last help lines:\n{end}"
        );
    }

    #[test]
    fn in_progress_shows_latest_tail_lines_and_full_mode_shows_more() {
        use crate::tracking::engine::DispatchSource;
        use crate::worker::manager::{WorkerInfo, WorkerStatus};
        use chrono::Utc;
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};
        let mut app = App::new(PathBuf::from("."));
        app.tab = Tab::InProgress;
        let tail: Vec<String> = (0..60).map(|i| format!("output-line-{i:02}")).collect();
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
            tail: Arc::new(Mutex::new(tail)),
            cancel: Arc::new(AtomicBool::new(false)),
            round_label: "r1".into(),
            backend: WorkerBackend::OpenCode,
            pid: None,
        });
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("output-line-59"),
            "latest tail line must be visible:\n{frame}"
        );
        assert!(
            !frame.contains("output-line-00"),
            "oldest tail line must not be the visible one:\n{frame}"
        );
        assert!(
            !frame.contains("output-line-53"),
            "compact pane shows only the last few lines:\n{frame}"
        );
        app.show_full_log = true;
        let full = rendered_frame(&app, 80, 24);
        assert!(
            full.contains("output-line-53"),
            "full-log pane must show more tail lines:\n{full}"
        );
    }

    #[test]
    fn logs_print_chronologically_pinned_to_bottom() {
        // #38: oldest at the top, newest on the last visible row
        // while following; scrolling up freezes the window.
        let mut app = App::new(PathBuf::from("."));
        app.tab = Tab::Logs;
        for i in 0..100 {
            app.logs.push_back(crate::logging::event::LogEntry::new(
                // One warning makes the title overflow 80 cols, so
                // the p/a hint is dropped wholesale (see below).
                if i == 99 {
                    LogLevel::Warn
                } else {
                    LogLevel::Info
                },
                None,
                format!("entry-{i:03}"),
            ));
        }
        let visible = |frame: &str, upto: usize| -> Vec<usize> {
            (0..upto)
                .filter(|i| frame.contains(&format!("entry-{i:03}")))
                .collect()
        };

        assert!(app.log_follow, "logs start following");
        let frame = rendered_frame(&app, 80, 24);
        assert!(
            frame.contains("following"),
            "title says following:\n{frame}"
        );
        assert!(
            !frame.contains("selected PR"),
            "overflowing title drops the p/a hint wholesale:\n{frame}"
        );
        let seen = visible(&frame, 100);
        assert!(
            !seen.contains(&0),
            "oldest out of view while following:\n{frame}"
        );
        assert_eq!(*seen.last().unwrap(), 99, "newest entry visible:\n{frame}");
        // Chronological top-to-bottom.
        let pos = |i: usize| frame.find(&format!("entry-{i:03}")).unwrap();
        let first = *seen.first().unwrap();
        assert!(pos(first) < pos(first + 1) && pos(first + 1) < pos(99));

        // Appending while following advances the window by one.
        app.logs.push_back(crate::logging::event::LogEntry::new(
            LogLevel::Info,
            None,
            "entry-100",
        ));
        let frame = rendered_frame(&app, 80, 24);
        let after = visible(&frame, 101);
        assert_eq!(
            *after.first().unwrap(),
            first + 1,
            "window advanced:\n{frame}"
        );
        assert_eq!(*after.last().unwrap(), 100);

        // Home (frozen at top): oldest first, appends do not shift it.
        app.log_follow = false;
        app.log_scroll = 0;
        let frame = rendered_frame(&app, 80, 24);
        let frozen = visible(&frame, 101);
        assert_eq!(
            frozen.first(),
            Some(&0),
            "Home shows oldest first:\n{frame}"
        );
        assert!(
            frame.contains("End = newest"),
            "frozen title offers End back to newest:\n{frame}"
        );
        app.logs.push_back(crate::logging::event::LogEntry::new(
            LogLevel::Info,
            None,
            "entry-101",
        ));
        let frame2 = rendered_frame(&app, 80, 24);
        assert_eq!(
            visible(&frame2, 102),
            frozen,
            "append while frozen must not change the window:\n{frame2}"
        );

        // Tiny size: following still ends on the newest entry.
        app.log_follow = true;
        let tiny = rendered_frame(&app, 40, 10);
        assert!(
            tiny.contains("entry-101"),
            "tiny following shows newest:\n{tiny}"
        );
        assert!(
            !tiny.contains("entry-000"),
            "tiny following hides oldest:\n{tiny}"
        );
    }

    #[test]
    fn tab_badges_show_log_problems_and_missing_deps() {
        let mut app = App::new(PathBuf::from("."));
        app.logs.push_back(crate::logging::event::LogEntry::new(
            LogLevel::Warn,
            Some(42),
            "careful",
        ));
        let tabs = rendered_row(&app, 80, 3);
        assert!(tabs.contains("⚠1"), "logs badge missing: {tabs:?}");
        assert!(tabs.contains('!'), "settings deps badge missing: {tabs:?}");
    }

    #[test]
    fn tiny_terminals_do_not_panic_on_any_tab() {
        let mut app = App::new(PathBuf::from("."));
        app.prs = vec![actionable_pr()];
        app.help = true;
        for tab in [Tab::Dashboard, Tab::InProgress, Tab::Logs, Tab::Settings] {
            app.tab = tab;
            for (w, h) in [(40u16, 10u16), (24, 8), (120, 3)] {
                let frame = rendered_frame(&app, w, h);
                assert_eq!(frame.lines().count(), h as usize);
            }
        }
    }

    #[test]
    fn fetching_labels_are_english() {
        let mut app = App::new(PathBuf::from("."));
        app.refresh_in_flight = true;
        let frame = rendered_frame(&app, 120, 40);
        assert!(
            frame.contains("Fetching PRs"),
            "fetching label missing:\n{frame}"
        );
        assert!(
            !frame.contains("正在"),
            "fetching labels must be English:\n{frame}"
        );
    }
}
