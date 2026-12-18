mod app;
mod command;
mod config;
mod domain;
mod error;
mod git;
mod github;
mod logging;
mod persistence;
mod tracking;
mod ui;
mod worker;

use clap::Parser;
use crossterm::{
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::io::{self, Stdout};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "prloom",
    version,
    about = "Track your own open GitHub PRs and dispatch isolated OpenCode workers to fix actionable problems."
)]
struct Args {
    /// Directory of the cloned GitHub repository to track (default: current directory).
    #[arg(long)]
    cwd: Option<PathBuf>,
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) {
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let args = Args::parse();
    let cwd = args
        .cwd
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    // Enter the TUI immediately; App::run renders the dashboard from
    // the first frame while initialization (dependency checks,
    // discovery, recovery, auth) and the first PR pull run as
    // background tasks, their progress shown in the header banner.
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    // Restore the terminal even on panic.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let mut out = io::stdout();
        let _ = execute!(out, LeaveAlternateScreen);
        hook(info);
    }));

    let mut app = app::App::new(cwd);
    let result = app.run(&mut terminal).await;

    restore_terminal(&mut terminal);
    result
}
