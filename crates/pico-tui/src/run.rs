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

/// Apply a slash command routed by the TUI against `backend`.
///
/// Approval commands (`/approve <id>`, `/deny <id>`) and `/agents ...`
/// supervision commands go through [`ChatBackend::submit_command`] and never
/// start a model turn; any other command keeps the legacy "unhandled command"
/// transcript line.
pub fn handle_command(app: &mut TuiApp, backend: &mut dyn ChatBackend, command: &str) {
    if is_backend_command(command) {
        match backend.submit_command(command) {
            Ok(result) => app.push_system(result),
            Err(error) => app.push_error(error),
        }
    } else {
        app.push_system(format!("unhandled command: {command}"));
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
