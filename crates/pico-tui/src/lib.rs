//! Interactive terminal UI for PicoChili.
#![forbid(unsafe_code)]

mod app;
mod backend;
mod run;

pub use app::{
    is_approval_command, TuiAction, TuiApp, MAX_MESSAGE_BYTES, MAX_MESSAGE_LINES,
    MAX_SCROLLBACK_LINES,
};
pub use backend::{
    BackendEvent, ChatBackend, DashboardAgent, DashboardApproval, DashboardCapability,
    DashboardSession, DashboardSnapshot, DashboardTask, DashboardUsage,
};
pub use run::{handle_command, run};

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
        app.set_title("PicoChili TUI");
        app.set_model("test-model");
        app.set_status("idle");
        app.push_user("hello render");
        app.apply_event(BackendEvent::Done {
            text: "world response".to_string(),
        });
        type_str(&mut app, "draft");

        let screen = render(&mut app, 80, 20);
        assert!(screen.contains("PicoChili TUI"), "screen:\n{screen}");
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

    struct MockBackend {
        submits: Vec<String>,
        commands: Vec<String>,
        result: Result<String, String>,
    }

    impl MockBackend {
        fn with_result(result: Result<String, String>) -> Self {
            Self {
                submits: Vec::new(),
                commands: Vec::new(),
                result,
            }
        }
    }

    impl ChatBackend for MockBackend {
        fn submit(&mut self, prompt: &str, on_event: &mut dyn FnMut(BackendEvent)) {
            self.submits.push(prompt.to_string());
            on_event(BackendEvent::Done {
                text: "model reply".to_string(),
            });
        }

        fn submit_command(&mut self, command: &str) -> Result<String, String> {
            self.commands.push(command.to_string());
            self.result.clone()
        }
    }

    struct DefaultBackend {
        submits: Vec<String>,
    }

    impl ChatBackend for DefaultBackend {
        fn submit(&mut self, prompt: &str, _on_event: &mut dyn FnMut(BackendEvent)) {
            self.submits.push(prompt.to_string());
        }
    }

    fn submit_line(app: &mut TuiApp, line: &str) -> TuiAction {
        type_str(app, line);
        app.on_key(key(KeyCode::Enter))
    }

    #[test]
    fn approve_command_routes_to_submit_command_not_submit() {
        let mut app = TuiApp::new();
        let mut backend = MockBackend::with_result(Ok("approved abc".to_string()));
        let action = submit_line(&mut app, "  /approve abc  ");
        assert_eq!(action, TuiAction::Command("/approve abc".to_string()));
        handle_command(&mut app, &mut backend, "/approve abc");
        assert_eq!(backend.commands, vec!["/approve abc".to_string()]);
        assert!(backend.submits.is_empty());
        let rendered = app.render_lines(80).join("\n");
        assert!(rendered.contains("approved abc"), "rendered:\n{rendered}");
    }

    #[test]
    fn deny_command_routes_to_submit_command_not_submit() {
        let mut app = TuiApp::new();
        let mut backend = MockBackend::with_result(Ok("denied xyz".to_string()));
        let action = submit_line(&mut app, "/deny xyz");
        assert_eq!(action, TuiAction::Command("/deny xyz".to_string()));
        handle_command(&mut app, &mut backend, "/deny xyz");
        assert_eq!(backend.commands, vec!["/deny xyz".to_string()]);
        assert!(backend.submits.is_empty());
        let rendered = app.render_lines(80).join("\n");
        assert!(rendered.contains("denied xyz"), "rendered:\n{rendered}");
    }

    #[test]
    fn unsupported_backend_shows_error_line() {
        let mut app = TuiApp::new();
        let mut backend = DefaultBackend {
            submits: Vec::new(),
        };
        handle_command(&mut app, &mut backend, "/approve abc");
        assert!(backend.submits.is_empty());
        let rendered = app.render_lines(80).join("\n");
        assert!(
            rendered.contains("err> command not supported by this backend"),
            "rendered:\n{rendered}"
        );
    }

    #[test]
    fn normal_prompt_and_other_slash_commands_unchanged() {
        let mut app = TuiApp::new();
        let mut backend = MockBackend::with_result(Ok("unused".to_string()));
        assert_eq!(
            submit_line(&mut app, "hello there"),
            TuiAction::Submit("hello there".to_string())
        );
        // Malformed approval commands and unrelated slash commands keep the
        // legacy pass-through behavior and never hit submit_command.
        assert_eq!(
            submit_line(&mut app, "/deny"),
            TuiAction::Command("/deny".to_string())
        );
        assert_eq!(
            submit_line(&mut app, "/approve a b"),
            TuiAction::Command("/approve a b".to_string())
        );
        assert_eq!(
            submit_line(&mut app, "/other arg"),
            TuiAction::Command("/other arg".to_string())
        );
        handle_command(&mut app, &mut backend, "/other arg");
        assert!(backend.commands.is_empty());
        assert!(backend.submits.is_empty());
        let rendered = app.render_lines(80).join("\n");
        assert!(
            rendered.contains("sys> unhandled command: /other arg"),
            "rendered:\n{rendered}"
        );
    }

    #[test]
    fn tool_and_approval_events_render_with_distinct_prefixes_and_are_bounded() {
        let mut app = TuiApp::new();
        app.apply_event(BackendEvent::ToolCall {
            name: "shell".to_string(),
            summary: "ls".to_string(),
        });
        app.apply_event(BackendEvent::ApprovalRequest {
            id: "ap-1".to_string(),
            summary: "shell: ls".to_string(),
        });
        let rendered = app.render_lines(80).join("\n");
        assert!(
            rendered.contains("tool> shell: ls"),
            "rendered:\n{rendered}"
        );
        assert!(
            rendered.contains("approval> ap-1: shell: ls"),
            "rendered:\n{rendered}"
        );

        let huge = (0..5000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.apply_event(BackendEvent::ToolCall {
            name: "shell".to_string(),
            summary: huge.clone(),
        });
        app.apply_event(BackendEvent::ApprovalRequest {
            id: "ap-2".to_string(),
            summary: huge,
        });
        assert!(app.line_count() <= MAX_SCROLLBACK_LINES);
        assert!(app.last_message_text().expect("message").len() <= MAX_MESSAGE_BYTES);
        let rendered = app.render_lines(80).join("\n");
        assert!(rendered.contains("[truncated]"));
    }

    struct DashboardBackend {
        snapshot: DashboardSnapshot,
        diagnostics: Result<String, String>,
    }

    impl ChatBackend for DashboardBackend {
        fn submit(&mut self, _prompt: &str, _on_event: &mut dyn FnMut(BackendEvent)) {}

        fn dashboard(&mut self) -> DashboardSnapshot {
            self.snapshot.clone()
        }

        fn diagnostics(&mut self, scope: &str) -> Result<String, String> {
            if scope != "local" {
                return Err("only local diagnostics are supported".to_string());
            }
            self.diagnostics.clone()
        }
    }

    fn dashboard_backend() -> DashboardBackend {
        DashboardBackend {
            snapshot: DashboardSnapshot {
                sessions: (1..=25)
                    .map(|i| DashboardSession {
                        id: format!("s-{i}"),
                        summary: format!("turns={i}"),
                    })
                    .collect(),
                tasks: vec![DashboardTask {
                    id: "t-1".to_string(),
                    title: "demo task".to_string(),
                    status: "running".to_string(),
                }],
                agents: vec![DashboardAgent {
                    id: "main".to_string(),
                    role: "primary".to_string(),
                    state: "blocked (approval pending)".to_string(),
                    detail: "pending_approvals=1".to_string(),
                }],
                approvals: vec![DashboardApproval {
                    id: "a-1".to_string(),
                    summary: "terminal: echo hi".to_string(),
                }],
                usage: DashboardUsage {
                    turns: 25,
                    input_tokens: 0,
                    output_tokens: 0,
                    detail: "tokens not persisted".to_string(),
                },
                capabilities: vec![DashboardCapability {
                    name: "webui".to_string(),
                    enabled: false,
                    detail: "disabled in config".to_string(),
                }],
            },
            diagnostics: Ok("LOCAL DIAGNOSTICS token=[REDACTED]".to_string()),
        }
    }

    #[test]
    fn dashboard_views_paginate_and_show_agents_usage_capabilities() {
        let mut app = TuiApp::new();
        let mut backend = dashboard_backend();
        handle_command(&mut app, &mut backend, "/sessions");
        let rendered = app.render_lines(120).join("\n");
        assert!(rendered.contains("page 1/3"), "{rendered}");
        assert!(rendered.contains("s-1 — turns=1"), "{rendered}");
        assert!(!rendered.contains("s-11"), "{rendered}");

        handle_command(&mut app, &mut backend, "/sessions 3");
        let rendered = app.render_lines(120).join("\n");
        assert!(rendered.contains("page 3/3"), "{rendered}");
        assert!(rendered.contains("s-25 — turns=25"), "{rendered}");
        assert!(!rendered.contains("s-21 — turns=21\ns-31"), "{rendered}");

        handle_command(&mut app, &mut backend, "/sessions 0");
        assert!(app
            .render_lines(120)
            .join("\n")
            .contains("page must be a positive integer"));

        handle_command(&mut app, &mut backend, "/tasks");
        handle_command(&mut app, &mut backend, "/agents");
        handle_command(&mut app, &mut backend, "/approvals");
        handle_command(&mut app, &mut backend, "/usage");
        handle_command(&mut app, &mut backend, "/capabilities");
        let rendered = app.render_lines(120).join("\n");
        assert!(rendered.contains("t-1 [running] demo task"), "{rendered}");
        assert!(rendered.contains("main [primary] blocked"), "{rendered}");
        assert!(rendered.contains("a-1: terminal: echo hi"), "{rendered}");
        assert!(rendered.contains("Usage: turns=25"), "{rendered}");
        assert!(rendered.contains("webui: disabled"), "{rendered}");
    }

    #[test]
    fn debug_local_requires_explicit_scope_and_shows_review_notice() {
        let mut app = TuiApp::new();
        let mut backend = dashboard_backend();
        handle_command(&mut app, &mut backend, "/debug");
        let rendered = app.render_lines(120).join("\n");
        assert!(rendered.contains("usage: /debug local"), "{rendered}");

        handle_command(&mut app, &mut backend, "/debug remote");
        let rendered = app.render_lines(120).join("\n");
        assert!(rendered.contains("only local diagnostics"), "{rendered}");

        handle_command(&mut app, &mut backend, "/debug local");
        let rendered = app.render_lines(120).join("\n");
        assert!(rendered.contains("LOCAL DIAGNOSTICS"), "{rendered}");
        assert!(rendered.contains("never uploaded"), "{rendered}");
    }

    #[test]
    fn ctrl_number_shortcuts_open_dashboard_views_and_help_lists_commands() {
        let mut app = TuiApp::new();
        assert_eq!(
            app.on_key(ctrl('1')),
            TuiAction::Command("/sessions 1".to_string())
        );
        assert_eq!(
            app.on_key(ctrl('2')),
            TuiAction::Command("/tasks 1".to_string())
        );
        assert_eq!(
            app.on_key(ctrl('4')),
            TuiAction::Command("/approvals 1".to_string())
        );
        assert_eq!(
            app.on_key(ctrl('5')),
            TuiAction::Command("/usage".to_string())
        );
        type_str(&mut app, "/help");
        assert_eq!(app.on_key(key(KeyCode::Enter)), TuiAction::None);
        let rendered = app.render_lines(120).join("\n");
        assert!(rendered.contains("/debug local"), "{rendered}");
        assert!(rendered.contains("Ctrl+1..5"), "{rendered}");
    }
}
