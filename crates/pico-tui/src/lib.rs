//! Interactive terminal UI for PicoHermes.
#![forbid(unsafe_code)]

mod app;
mod backend;
mod run;

pub use app::{TuiAction, TuiApp, MAX_MESSAGE_BYTES, MAX_MESSAGE_LINES, MAX_SCROLLBACK_LINES};
pub use backend::{BackendEvent, ChatBackend};
pub use run::run;

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn type_str(app: &mut TuiApp, s: &str) {
        for ch in s.chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
    }

    fn render(app: &mut TuiApp, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| {
                let area = frame.area();
                app.draw(frame, area);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let area = *buffer.area();
        let mut rows = Vec::new();
        for y in area.top()..area.bottom() {
            let mut row = String::new();
            for x in area.left()..area.right() {
                row.push_str(buffer[(x, y)].symbol());
            }
            rows.push(row);
        }
        rows.join("\n")
    }

    #[test]
    fn typing_cursor_and_editing() {
        let mut app = TuiApp::new();
        type_str(&mut app, "helo");
        assert_eq!(app.input(), "helo");
        assert_eq!(app.cursor(), 4);

        app.on_key(key(KeyCode::Left));
        assert_eq!(app.cursor(), 3);
        app.on_key(key(KeyCode::Char('l')));
        assert_eq!(app.input(), "hello");
        assert_eq!(app.cursor(), 4);

        app.on_key(key(KeyCode::Backspace));
        assert_eq!(app.input(), "helo");
        app.on_key(key(KeyCode::Delete));
        assert_eq!(app.input(), "hel");
        app.on_key(key(KeyCode::Home));
        assert_eq!(app.cursor(), 0);
        app.on_key(key(KeyCode::End));
        assert_eq!(app.cursor(), 3);

        app.on_key(ctrl('u'));
        assert_eq!(app.input(), "");
        assert_eq!(app.cursor(), 0);
    }

    #[test]
    fn enter_submits_prompt_and_clears_input() {
        let mut app = TuiApp::new();
        assert_eq!(app.on_key(key(KeyCode::Enter)), TuiAction::None);
        type_str(&mut app, "  hello world  ");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            TuiAction::Submit("hello world".to_string())
        );
        assert_eq!(app.input(), "");
        assert_eq!(app.cursor(), 0);
    }

    #[test]
    fn ctrl_c_and_ctrl_d_quit() {
        let mut app = TuiApp::new();
        assert_eq!(app.on_key(ctrl('c')), TuiAction::Quit);
        assert_eq!(app.on_key(ctrl('d')), TuiAction::Quit);
        // Plain characters still type.
        let action = app.on_key(key(KeyCode::Char('c')));
        assert_eq!(action, TuiAction::None);
        assert_eq!(app.input(), "c");
    }

    #[test]
    fn slash_commands_are_handled_locally_or_passed_through() {
        let mut app = TuiApp::new();
        app.push_user("existing");
        let before = app.line_count();
        assert!(before > 0);

        type_str(&mut app, "/help");
        assert_eq!(app.on_key(key(KeyCode::Enter)), TuiAction::None);
        assert!(app.line_count() > before);

        let before_clear = app.line_count();
        assert!(before_clear > 1);
        type_str(&mut app, "/clear");
        assert_eq!(app.on_key(key(KeyCode::Enter)), TuiAction::None);
        assert_eq!(app.line_count(), 0);
        assert_eq!(app.message_count(), 0);

        type_str(&mut app, "/status");
        assert_eq!(app.on_key(key(KeyCode::Enter)), TuiAction::None);
        assert!(app.line_count() >= 1);

        type_str(&mut app, "/new");
        assert_eq!(app.on_key(key(KeyCode::Enter)), TuiAction::None);
        assert_eq!(app.message_count(), 1);

        type_str(&mut app, "/quit");
        assert_eq!(app.on_key(key(KeyCode::Enter)), TuiAction::Quit);

        type_str(&mut app, "/approve call-1");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            TuiAction::Command("/approve call-1".to_string())
        );
        type_str(&mut app, "/deny");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            TuiAction::Command("/deny".to_string())
        );
    }

    #[test]
    fn backend_events_build_transcript() {
        let mut app = TuiApp::new();
        app.push_user("hi");
        app.apply_event(BackendEvent::ToolCall {
            name: "read_file".to_string(),
            summary: "Cargo.toml".to_string(),
        });
        app.apply_event(BackendEvent::Delta("Hel".to_string()));
        app.apply_event(BackendEvent::Delta("lo".to_string()));
        app.apply_event(BackendEvent::Done {
            text: String::new(),
        });
        app.apply_event(BackendEvent::Error("boom".to_string()));

        let rendered = app.render_lines(80).join("\n");
        assert!(rendered.contains("you> hi"));
        assert!(rendered.contains("tool> read_file: Cargo.toml"));
        assert!(rendered.contains("bot> Hello"));
        assert!(rendered.contains("err> boom"));
        assert_eq!(app.message_count(), 4);
    }

    #[test]
    fn done_text_overrides_streamed_deltas() {
        let mut app = TuiApp::new();
        app.apply_event(BackendEvent::Delta("partial".to_string()));
        app.apply_event(BackendEvent::Done {
            text: "final answer".to_string(),
        });
        let rendered = app.render_lines(80).join("\n");
        assert!(rendered.contains("bot> final answer"));
        assert!(!rendered.contains("partial"));

        app.apply_event(BackendEvent::Done {
            text: "second".to_string(),
        });
        assert!(app.render_lines(80).join("\n").contains("bot> second"));
    }

    #[test]
    fn scrollback_is_bounded_to_max_lines() {
        let mut app = TuiApp::new();
        for i in 0..50 {
            let text = (0..300)
                .map(|j| format!("msg {i} line {j}"))
                .collect::<Vec<_>>()
                .join("\n");
            app.push_user(&text);
        }
        assert!(app.line_count() <= MAX_SCROLLBACK_LINES);
        assert!(app.message_count() < 50);
        let rendered = app.render_lines(40);
        assert!(rendered.len() <= MAX_SCROLLBACK_LINES + 1);
    }

    #[test]
    fn long_output_is_capped_per_message() {
        let mut app = TuiApp::new();
        let chunk = "x".repeat(1000);
        for _ in 0..100 {
            app.apply_event(BackendEvent::Delta(chunk.clone()));
        }
        let rendered = app.render_lines(80).join("\n");
        assert!(rendered.contains("[truncated]"));
        assert!(app.last_message_text().expect("message").len() <= MAX_MESSAGE_BYTES);
        assert!(app.line_count() <= MAX_MESSAGE_LINES);

        let mut app2 = TuiApp::new();
        let many = (0..5000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app2.push_user(&many);
        assert!(app2.line_count() <= MAX_MESSAGE_LINES);
        assert!(app2.render_lines(80).join("\n").contains("[truncated]"));
    }

    #[test]
    fn renders_title_text_and_status_into_test_backend() {
        let mut app = TuiApp::new();
        app.set_title("PicoHermes TUI");
        app.set_model("test-model");
        app.set_status("idle");
        app.push_user("hello render");
        app.apply_event(BackendEvent::Done {
            text: "world response".to_string(),
        });
        type_str(&mut app, "draft");

        let screen = render(&mut app, 80, 20);
        assert!(screen.contains("PicoHermes TUI"), "screen:\n{screen}");
        assert!(screen.contains("hello render"), "screen:\n{screen}");
        assert!(screen.contains("world response"), "screen:\n{screen}");
        assert!(screen.contains("test-model"), "screen:\n{screen}");
        assert!(screen.contains("idle"), "screen:\n{screen}");
        assert!(screen.contains("draft"), "screen:\n{screen}");
    }

    #[test]
    fn help_text_renders_into_buffer() {
        let mut app = TuiApp::new();
        type_str(&mut app, "/help");
        assert_eq!(app.on_key(key(KeyCode::Enter)), TuiAction::None);
        let screen = render(&mut app, 80, 24);
        assert!(screen.contains("Commands"), "screen:\n{screen}");
        assert!(screen.contains("/clear"), "screen:\n{screen}");
    }

    #[test]
    fn page_keys_scroll_within_bounds() {
        let mut app = TuiApp::new();
        for i in 0..40 {
            let text = (0..10)
                .map(|j| format!("block {i} line {j}"))
                .collect::<Vec<_>>()
                .join("\n");
            app.push_user(&text);
        }
        let _ = render(&mut app, 80, 10);
        app.on_key(key(KeyCode::PageUp));
        let page = app.scroll();
        assert!(page > 0);
        app.on_key(key(KeyCode::PageDown));
        assert_eq!(app.scroll(), 0);
        for _ in 0..1000 {
            app.on_key(key(KeyCode::PageUp));
        }
        assert!(app.scroll() <= app.line_count());
    }
}
