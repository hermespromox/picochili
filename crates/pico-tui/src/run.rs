//! Interactive crossterm + ratatui event loop.

use std::io;
use std::time::Duration;

use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use crate::app::{is_backend_command, TuiAction, TuiApp};
use crate::backend::ChatBackend;

/// Rows shown per dashboard page in the TUI.
pub const DASHBOARD_PAGE_SIZE: usize = 10;

fn parse_page(arg: Option<&str>) -> Result<usize, String> {
    match arg {
        None => Ok(1),
        Some(raw) => match raw.parse::<usize>() {
            Ok(page) if page >= 1 => Ok(page),
            _ => Err("page must be a positive integer".to_string()),
        },
    }
}

fn render_page<T>(
    title: &str,
    items: &[T],
    page: usize,
    empty: &str,
    row: impl Fn(&T) -> String,
) -> String {
    let total = items.len();
    let pages = if total == 0 {
        0
    } else {
        total.div_ceil(DASHBOARD_PAGE_SIZE)
    };
    let start = page.saturating_sub(1).saturating_mul(DASHBOARD_PAGE_SIZE);
    let mut lines = vec![format!(
        "{title} — page {page}/{pages} ({total} total{}; /{name} <page>)",
        if total > 0 && pages > 0 && page <= pages {
            ""
        } else if total > 0 {
            "; page out of range"
        } else {
            ""
        },
        name = title.to_ascii_lowercase()
    )];
    let slice: Vec<String> = items
        .iter()
        .skip(start)
        .take(DASHBOARD_PAGE_SIZE)
        .map(&row)
        .collect();
    if slice.is_empty() {
        lines.push(empty.to_string());
    } else {
        lines.extend(slice);
    }
    lines.join("\n")
}

/// Apply a slash command routed by the TUI against `backend`.
///
/// Approval commands (`/approve <id>`, `/deny <id>`) and `/agents ...`
/// supervision commands go through [`ChatBackend::submit_command`] and never
/// start a model turn; dashboard commands use the read-only
/// [`ChatBackend::dashboard`] snapshot and `/debug local` uses
/// [`ChatBackend::diagnostics`]. Any other command keeps the legacy
/// "unhandled command" transcript line.
pub fn handle_command(app: &mut TuiApp, backend: &mut dyn ChatBackend, command: &str) {
    if is_backend_command(command) {
        match backend.submit_command(command) {
            Ok(result) => app.push_system(result),
            Err(error) => app.push_error(error),
        }
        return;
    }
    let mut parts = command.split_whitespace();
    let name = parts.next().unwrap_or("").to_ascii_lowercase();
    let arg = parts.next();
    let extra = parts.next();
    if extra.is_some() {
        app.push_error(format!("usage: {name} [page]"));
        return;
    }
    let render = |app: &mut TuiApp, text: String| app.push_system(text);
    match name.as_str() {
        "/sessions" => match parse_page(arg) {
            Ok(page) => {
                let snapshot = backend.dashboard();
                let text =
                    render_page("Sessions", &snapshot.sessions, page, "no sessions", |row| {
                        format!("{} — {}", row.id, row.summary)
                    });
                render(app, text);
            }
            Err(err) => app.push_error(format!("{err}; usage: /sessions [page]")),
        },
        "/tasks" => match parse_page(arg) {
            Ok(page) => {
                let snapshot = backend.dashboard();
                let text = render_page("Tasks", &snapshot.tasks, page, "no tasks", |row| {
                    format!("{} [{}] {}", row.id, row.status, row.title)
                });
                render(app, text);
            }
            Err(err) => app.push_error(format!("{err}; usage: /tasks [page]")),
        },
        "/agents" => match parse_page(arg) {
            Ok(page) => {
                let snapshot = backend.dashboard();
                let text = render_page("Agents", &snapshot.agents, page, "no agents", |row| {
                    format!("{} [{}] {} — {}", row.id, row.role, row.state, row.detail)
                });
                render(app, text);
            }
            Err(err) => app.push_error(format!("{err}; usage: /agents [page]")),
        },
        "/approvals" => match parse_page(arg) {
            Ok(page) => {
                let snapshot = backend.dashboard();
                let text = render_page(
                    "Approvals",
                    &snapshot.approvals,
                    page,
                    "no pending approvals",
                    |row| format!("{}: {}", row.id, row.summary),
                );
                render(app, text);
            }
            Err(err) => app.push_error(format!("{err}; usage: /approvals [page]")),
        },
        "/usage" => {
            if arg.is_some() {
                app.push_error("usage: /usage");
                return;
            }
            let usage = backend.dashboard().usage;
            app.push_system(format!(
                "Usage: turns={} input_tokens={} output_tokens={} — {}",
                usage.turns, usage.input_tokens, usage.output_tokens, usage.detail
            ));
        }
        "/capabilities" => {
            if arg.is_some() {
                app.push_error("usage: /capabilities");
                return;
            }
            let snapshot = backend.dashboard();
            if snapshot.capabilities.is_empty() {
                app.push_system("Capabilities: none reported by this backend");
            } else {
                let mut lines = vec!["Capabilities (disabled features shown clearly):".to_string()];
                for row in &snapshot.capabilities {
                    lines.push(format!(
                        "{}: {} — {}",
                        row.name,
                        if row.enabled { "enabled" } else { "disabled" },
                        row.detail
                    ));
                }
                app.push_system(lines.join("\n"));
            }
        }
        "/debug" => {
            let scope = arg.unwrap_or("");
            if scope != "local" || extra.is_some() {
                app.push_error(
                    "usage: /debug local (only local diagnostics are supported; never uploaded)",
                );
                return;
            }
            match backend.diagnostics("local") {
                Ok(text) => app.push_system(format!(
                    "{text}\n\n[review before sharing; `/debug local` is never uploaded automatically]"
                )),
                Err(error) => app.push_error(error),
            }
        }
        "/update" => match backend.submit_command(command) {
            Ok(result) => app.push_system(result),
            Err(error) => app.push_error(error),
        },
        _ => app.push_system(format!("unhandled command: {command}")),
    }
}

/// Restores the terminal on drop, including on early error returns.
struct RestoreGuard;

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
    }
}

/// Run the interactive TUI with the given backend until the user quits.
pub fn run(mut backend: impl ChatBackend + 'static, title: &str) -> io::Result<()> {
    let mut app = TuiApp::new();
    app.set_title(title);

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(err) = execute!(stdout, EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(err);
    }
    let _guard = RestoreGuard;

    let terminal_backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(terminal_backend)?;
    terminal.clear()?;

    loop {
        terminal.draw(|frame| {
            let area = frame.area();
            app.draw(frame, area);
        })?;

        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => match app.on_key(key) {
                    TuiAction::None => {}
                    TuiAction::Quit => break,
                    TuiAction::Submit(prompt) => {
                        app.push_user(&prompt);
                        app.set_status("thinking…");
                        terminal.draw(|frame| {
                            let area = frame.area();
                            app.draw(frame, area);
                        })?;
                        backend.submit(&prompt, &mut |event| app.apply_event(event));
                        app.set_status("ready");
                    }
                    TuiAction::Command(command) => {
                        handle_command(&mut app, &mut backend, &command);
                    }
                },
                _ => {}
            }
        }
    }

    Ok(())
}
