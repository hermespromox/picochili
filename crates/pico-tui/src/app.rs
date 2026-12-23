//! Pure TUI state machine and ratatui rendering.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use crate::backend::BackendEvent;

/// Maximum number of logical lines kept in scrollback.
pub const MAX_SCROLLBACK_LINES: usize = 2000;
/// Maximum number of lines stored for a single message.
pub const MAX_MESSAGE_LINES: usize = 400;
/// Maximum number of bytes stored for a single message.
pub const MAX_MESSAGE_BYTES: usize = 32 * 1024;

const TRUNCATION_MARKER: &str = "\n… [truncated]";

const HELP_TEXT: &str = "Commands:\n  /help     show this help\n  /clear    clear scrollback\n  /new      start a new conversation\n  /quit     exit\n  /status   show model and status\n  /approve <id>  approve a pending tool request\n  /deny <id>     deny a pending tool request\n  /agents [list|show|stop|steer|resume]  manage child agents\n  /update [--check]  check for a safe update\n  /sessions [page]  list sessions\n  /tasks [page]     task board\n  /agents [page]    agent state board\n  /approvals [page] pending approvals\n  /usage            compact usage counters\n  /capabilities     enabled/disabled features and target limits\n  /debug local      redacted local diagnostics (never uploaded)\n  Ctrl+1..5         open sessions/tasks/agents/approvals/usage";

/// Result of handling a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    /// Nothing for the event loop to do.
    None,
    /// Submit the contained prompt to the chat backend.
    Submit(String),
    /// Leave the TUI.
    Quit,
    /// Pass a command through to the host application.
    Command(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
    Tool,
    Approval,
    System,
    Error,
}

impl Role {
    fn prefix(self) -> &'static str {
        match self {
            Role::User => "you> ",
            Role::Assistant => "bot> ",
            Role::Tool => "tool> ",
            Role::Approval => "approval> ",
            Role::System => "sys> ",
            Role::Error => "err> ",
        }
    }
}

#[derive(Debug, Clone)]
struct Message {
    role: Role,
    text: String,
}

/// TUI application state, testable without a terminal.
#[derive(Debug, Clone)]
pub struct TuiApp {
    title: String,
    model: String,
    status: String,
    messages: Vec<Message>,
    input: String,
    cursor: usize,
    scroll: usize,
    streaming: bool,
    viewport_height: usize,
}

impl Default for TuiApp {
    fn default() -> Self {
        Self::new()
    }
}

impl TuiApp {
    /// Create an empty application.
    pub fn new() -> Self {
        Self {
            title: "PicoChili".to_string(),
            model: "default".to_string(),
            status: "ready".to_string(),
            messages: Vec::new(),
            input: String::new(),
            cursor: 0,
            scroll: 0,
            streaming: false,
            viewport_height: 20,
        }
    }

    /// Set the header title.
    pub fn set_title(&mut self, title: impl Into<String>) {
        self.title = title.into();
    }

    /// Header title.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Set the model name shown in the status line.
    pub fn set_model(&mut self, model: impl Into<String>) {
        self.model = model.into();
    }

    /// Set the status text shown in the status line.
    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
    }

    /// Current status text.
    pub fn status(&self) -> &str {
        &self.status
    }

    /// Current input buffer.
    pub fn input(&self) -> &str {
        &self.input
    }

    /// Cursor position as a character index into the input buffer.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Current scroll offset in lines from the bottom (0 = follow tail).
    pub fn scroll(&self) -> usize {
        self.scroll
    }

    /// Number of logical lines currently in scrollback.
    pub fn line_count(&self) -> usize {
        self.messages.iter().map(message_lines).sum()
    }

    /// Number of messages currently stored.
    pub fn message_count(&self) -> usize {
        self.messages.len()
    }

    /// Text of the most recent message, if any.
    pub fn last_message_text(&self) -> Option<&str> {
        self.messages.last().map(|m| m.text.as_str())
    }

    fn status_line(&self) -> String {
        format!(
            "model: {} | {} | {} lines",
            self.model,
            self.status,
            self.line_count()
        )
    }

    /// Append a user message to scrollback.
    pub fn push_user(&mut self, text: &str) {
        self.push_message(Role::User, text);
    }

    /// Append a system message to scrollback.
    pub fn push_system(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.push_message(Role::System, &text);
    }

    /// Append an error message to scrollback.
    pub fn push_error(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.push_message(Role::Error, &text);
    }

    fn push_message(&mut self, role: Role, text: &str) {
        self.streaming = false;
        self.messages.push(Message {
            role,
            text: cap_text(text),
        });
        self.prune();
        self.scroll = 0;
    }

    /// Apply a streaming backend event.
    pub fn apply_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::Delta(delta) => {
                let needs_new = !self
                    .messages
                    .last()
                    .is_some_and(|m| self.streaming && m.role == Role::Assistant);
                if needs_new {
                    self.messages.push(Message {
                        role: Role::Assistant,
                        text: String::new(),
                    });
                    self.streaming = true;
                }
                if let Some(last) = self.messages.last_mut() {
                    last.text.push_str(&delta);
                    let capped = cap_text(&last.text);
                    last.text = capped;
                }
                self.prune();
                self.scroll = 0;
            }
            BackendEvent::ToolCall { name, summary } => {
                self.streaming = false;
                self.push_message(Role::Tool, &format!("{name}: {summary}"));
            }
            BackendEvent::ApprovalRequest { id, summary } => {
                self.streaming = false;
                self.push_message(Role::Approval, &format!("{id}: {summary}"));
            }
            BackendEvent::Done { text } => {
                if self.streaming
                    && self
                        .messages
                        .last()
                        .is_some_and(|m| m.role == Role::Assistant)
                {
                    if let Some(last) = self.messages.last_mut() {
                        if !text.is_empty() {
                            last.text = cap_text(&text);
                        }
                    }
                    self.streaming = false;
                } else if !text.is_empty() {
                    self.push_message(Role::Assistant, &text);
                    return;
                }
                self.prune();
                self.scroll = 0;
            }
            BackendEvent::Error(message) => {
                self.streaming = false;
                self.push_message(Role::Error, &message);
            }
        }
    }

    /// Handle a key press, updating state and returning the resulting action.
    pub fn on_key(&mut self, key: KeyEvent) -> TuiAction {
        if key.kind == KeyEventKind::Release {
            return TuiAction::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') | KeyCode::Char('C') if ctrl => TuiAction::Quit,
            KeyCode::Char('d') | KeyCode::Char('D') if ctrl => TuiAction::Quit,
            KeyCode::Char(c @ '1'..='5') if ctrl => TuiAction::Command(
                match c {
                    '1' => "/sessions 1",
                    '2' => "/tasks 1",
                    '3' => "/agents 1",
                    '4' => "/approvals 1",
                    _ => "/usage",
                }
                .to_string(),
            ),
            KeyCode::Char('u') | KeyCode::Char('U') if ctrl => {
                self.input.clear();
                self.cursor = 0;
                TuiAction::None
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.insert_char(c);
                TuiAction::None
            }
            KeyCode::Backspace => {
                self.backspace();
                TuiAction::None
            }
            KeyCode::Delete => {
                self.delete();
                TuiAction::None
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                TuiAction::None
            }
            KeyCode::Right => {
                let len = self.input.chars().count();
                self.cursor = (self.cursor + 1).min(len);
                TuiAction::None
            }
            KeyCode::Home => {
                self.cursor = 0;
                TuiAction::None
            }
            KeyCode::End => {
                self.cursor = self.input.chars().count();
                TuiAction::None
            }
            KeyCode::Enter => self.submit_input(),
            KeyCode::PageUp => {
                let page = self.viewport_height.max(1);
                self.scroll = self.scroll.saturating_add(page).min(self.line_count());
                TuiAction::None
            }
            KeyCode::PageDown => {
                let page = self.viewport_height.max(1);
                self.scroll = self.scroll.saturating_sub(page);
                TuiAction::None
            }
            KeyCode::Esc => {
                self.input.clear();
                self.cursor = 0;
                TuiAction::None
            }
            _ => TuiAction::None,
        }
    }

    fn submit_input(&mut self) -> TuiAction {
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return TuiAction::None;
        }
        if trimmed.starts_with('/') {
            let name = trimmed
                .split_whitespace()
                .next()
                .unwrap_or(trimmed)
                .to_ascii_lowercase();
            match name.as_str() {
                "/help" => {
                    self.push_message(Role::System, HELP_TEXT);
                    TuiAction::None
                }
                "/clear" => {
                    self.messages.clear();
                    self.streaming = false;
                    self.scroll = 0;
                    TuiAction::None
                }
                "/quit" => TuiAction::Quit,
                "/new" => {
                    self.messages.clear();
                    self.streaming = false;
                    self.scroll = 0;
                    self.push_message(Role::System, "new conversation");
                    TuiAction::None
                }
                "/status" => {
                    let line = self.status_line();
                    self.push_message(Role::System, &line);
                    TuiAction::None
                }
                _ => TuiAction::Command(trimmed.to_string()),
            }
        } else {
            TuiAction::Submit(trimmed.to_string())
        }
    }

    fn byte_index(&self, char_idx: usize) -> usize {
        self.input
            .char_indices()
            .nth(char_idx)
            .map(|(i, _)| i)
            .unwrap_or(self.input.len())
    }

    fn insert_char(&mut self, c: char) {
        let idx = self.byte_index(self.cursor);
        self.input.insert(idx, c);
        self.cursor += 1;
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.byte_index(self.cursor);
        let start = self.byte_index(self.cursor - 1);
        self.input.replace_range(start..end, "");
        self.cursor -= 1;
    }

    fn delete(&mut self) {
        let len = self.input.chars().count();
        if self.cursor >= len {
            return;
        }
        let start = self.byte_index(self.cursor);
        let end = self.byte_index(self.cursor + 1);
        self.input.replace_range(start..end, "");
    }

    fn prune(&mut self) {
        let mut total: usize = self.messages.iter().map(message_lines).sum();
        while total > MAX_SCROLLBACK_LINES && self.messages.len() > 1 {
            if let Some(removed) = self.messages.first() {
                total = total.saturating_sub(message_lines(removed));
            }
            self.messages.remove(0);
        }
    }

    /// Render the whole scrollback wrapped to `width` columns.
    pub fn render_lines(&self, width: u16) -> Vec<String> {
        let width = width as usize;
        let mut out = Vec::new();
        for message in &self.messages {
            let prefix = message.role.prefix();
            let prefix_w = prefix.chars().count();
            let indent = " ".repeat(prefix_w);
            let avail = width.saturating_sub(prefix_w).max(1);
            for (i, logical) in message.text.split('\n').enumerate() {
                for (j, piece) in wrap_text(logical, avail).into_iter().enumerate() {
                    if i == 0 && j == 0 {
                        out.push(format!("{prefix}{piece}"));
                    } else {
                        out.push(format!("{indent}{piece}"));
                    }
                }
            }
        }
        out
    }

    /// Draw the UI into `area` using ratatui widgets.
    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(area);

        let header = Paragraph::new(Line::from(Span::styled(
            format!(" {} ", self.title),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )));
        frame.render_widget(header, chunks[0]);

        let viewport = chunks[1];
        let height = (viewport.height as usize).max(1);
        self.viewport_height = height;
        let lines = self.render_lines(viewport.width);
        let total = lines.len();
        let max_offset = total.saturating_sub(height);
        self.scroll = self.scroll.min(max_offset);
        let start = total.saturating_sub(height + self.scroll);
        let end = (start + height).min(total);
        let visible: Vec<Line> = lines[start..end]
            .iter()
            .map(|line| {
                let color = line_color(line);
                Line::from(Span::styled(line.clone(), Style::default().fg(color)))
            })
            .collect();
        frame.render_widget(Paragraph::new(visible), viewport);

        let input_block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray));
        let inner = input_block.inner(chunks[2]);
        frame.render_widget(input_block, chunks[2]);
        let input_line = format!("> {}", self.input);
        frame.render_widget(
            Paragraph::new(input_line).style(Style::default().fg(Color::White)),
            inner,
        );
        if inner.width > 0 && inner.height > 0 {
            let cursor_col = self
                .input
                .chars()
                .take(self.cursor)
                .count()
                .min(inner.width.saturating_sub(1) as usize) as u16;
            let x = inner.x + 2 + cursor_col;
            let x = x.min(inner.x + inner.width.saturating_sub(1));
            frame.set_cursor_position((x, inner.y));
        }

        let status = Paragraph::new(self.status_line()).style(Style::default().fg(Color::DarkGray));
        frame.render_widget(status, chunks[3]);
    }
}

fn message_lines(message: &Message) -> usize {
    message.text.split('\n').count().max(1)
}

/// True when `command` is exactly `/approve <id>` or `/deny <id>` (trimmed).
pub fn is_approval_command(command: &str) -> bool {
    let mut parts = command.split_whitespace();
    let Some(cmd) = parts.next() else {
        return false;
    };
    let Some(id) = parts.next() else {
        return false;
    };
    if parts.next().is_some() || id.is_empty() {
        return false;
    }
    matches!(cmd.to_ascii_lowercase().as_str(), "/approve" | "/deny")
}

/// True when `command` should be routed to [`crate::backend::ChatBackend::submit_command`]:
/// approval commands and explicit `/agents list|show|stop|steer|resume|help`
/// supervision commands. Bare `/agents [page]` keeps the dashboard view.
pub fn is_backend_command(command: &str) -> bool {
    if is_approval_command(command) {
        return true;
    }
    let mut parts = command.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let name = first
        .split('@')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if name != "/agents" {
        return false;
    }
    matches!(
        parts.next().map(str::to_ascii_lowercase).as_deref(),
        Some("list" | "show" | "stop" | "steer" | "resume" | "help")
    )
}

fn line_color(line: &str) -> Color {
    if line.starts_with("you> ") {
        Color::Yellow
    } else if line.starts_with("bot> ") {
        Color::Green
    } else if line.starts_with("tool> ") {
        Color::Magenta
    } else if line.starts_with("approval> ") {
        Color::LightMagenta
    } else if line.starts_with("err> ") {
        Color::Red
    } else if line.starts_with("sys> ") {
        Color::Cyan
    } else {
        Color::Reset
    }
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        if count >= width {
            out.push(std::mem::take(&mut current));
            count = 0;
        }
        current.push(ch);
        count += 1;
    }
    out.push(current);
    out
}

fn cap_text(text: &str) -> String {
    let mut line_cut: Option<usize> = None;
    let mut offset = 0usize;
    let keep = MAX_MESSAGE_LINES.saturating_sub(1);
    for (idx, line) in text.split_inclusive('\n').enumerate() {
        if idx == keep {
            line_cut = Some(offset);
            break;
        }
        offset += line.len();
    }
    let mut truncated = false;
    let mut result = match line_cut {
        Some(cut) => {
            truncated = true;
            text[..cut].to_string()
        }
        None => text.to_string(),
    };
    if result.len() > MAX_MESSAGE_BYTES {
        let mut cut = MAX_MESSAGE_BYTES.saturating_sub(TRUNCATION_MARKER.len());
        while cut > 0 && !result.is_char_boundary(cut) {
            cut -= 1;
        }
        result.truncate(cut);
        truncated = true;
    }
    if truncated {
        while result.ends_with('\n') {
            result.pop();
        }
        result.push_str(TRUNCATION_MARKER);
    }
    result
}
