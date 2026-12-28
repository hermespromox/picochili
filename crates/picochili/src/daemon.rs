//! Continuous daemon: Telegram polling, durable outbox delivery, deterministic
//! Proxmox monitoring, scheduling and a bounded single-turn model worker.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pico_agent::CancelToken;
use pico_gateway::chat::{ChatApi, ChatHandler, ChatMessage, ChatService};
use pico_gateway::webhook_channel::{ChatSender, WebhookChannel};
use pico_gateway::{
    chunk_text, parse_callback_data, parse_retry_after, progress_loop, AlertPayload, AlertSink,
    BoxFuture, CallbackData, CallbackQuery, CallbackResponse, Clock, Command, CommandFeatures,
    DedupeStore, DurableOutbox, DurableRecord, GoalAction, Job, JobKind, MediaAttachment,
    MediaKind, MonitorService, Probe, ProbeOutcome, ProgressEvent, ProgressHandle, ProgressOutcome,
    ProgressSettings, ProgressVerbosity, PromptQueue, QueueCommand, QueueError, RejectionKind,
    Schedule, Scheduler, SchedulerHandler, SchedulerService, SchedulerState, SpendCap, StopHandle,
    StopToken, TaskAction, TelegramApi, TelegramHandler, TelegramService, Tokens,
    DEFAULT_EDIT_INTERVAL, DEFAULT_FINALIZE_TIMEOUT,
};
use pico_wire::email::{EmailClient, EmailConfig as WireEmailConfig};
use pico_wire::google_chat::GoogleChatClient;
use pico_wire::irc::{IrcClient, IrcConfig as WireIrcConfig};
use pico_wire::line::LineClient;
use pico_wire::ntfy::NtfyClient;
use pico_wire::sms::TwilioClient;
use pico_wire::teams::TeamsClient;
use pico_wire::telegram::Bot;
use pico_wire::webhook::{WebhookConfig, WebhookHandler};
use pico_wire::whatsapp_cloud::WhatsAppCloudClient;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::oneshot;

use crate::a2a_web::A2aWebhookHandler;
use crate::adapters::{
    build_chat_api, http_client_with_ca, ChannelWebhookHandler, EmailChatApi, FileChatState,
    GoogleChatSender, IrcChatApi, LineSender, NtfyChatApi, SmsSender, TeamsSender,
    WebhookChannelKind, WhatsAppCloudSender, WEBHOOK_MESSAGE_QUEUE,
};
use crate::approvals::{ApprovalBroker, ApprovalNotice, ClarificationBroker, WriteGate};
use crate::config::{
    ChannelConfig, Config, EmailChannelConfig, GoogleChatConfig, HostConfig, IrcChannelConfig,
    LineConfig, NtfyConfig, SmsConfig, TeamsConfig, WhatsAppCloudConfig,
};
use crate::exit::ExitCode;
use crate::mcp::McpRuntime;
use crate::paths::{generate_session_id, now_unix, read_secret_file, RuntimePaths};
use crate::probe_cli::{gateway_outcome, run_host_probe};
use crate::run::{execute_turn_events, TurnEvent, TurnExtras};
use crate::session_controls::{
    apply_model_override, apply_think_override, estimate_cost_micros, handle_model_command,
    handle_think_command, handle_usage_command, SessionControls,
};
use crate::status::{write_status, StatusSnapshot};
use crate::turn_runner::{DaemonTurnRunner, ReadOnlyTurnRunner};
use crate::voice_prefs::{VoiceMode, VoicePrefs};
use crate::webui_web::build_webui_with_broker_and_agents;
/// Shared per-turn steering buffer (owner `/steer`).
type SteeringBuffer = Arc<Mutex<Vec<String>>>;
/// Maximum pending steering messages kept for one active turn.
const MAX_STEERING_MESSAGES: usize = 4;
/// Maximum bytes accepted for one steering message.
const MAX_STEERING_BYTES: usize = 2048;

#[derive(Debug)]
pub struct DaemonError {
    pub exit: ExitCode,
    pub kind: &'static str,
    pub message: String,
}

impl DaemonError {
    fn new(exit: ExitCode, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            exit,
            kind,
            message: message.into(),
        }
    }

    fn storage(message: impl Into<String>) -> Self {
        Self::new(ExitCode::StorageRecovery, "storage", message)
    }

    fn config(message: impl Into<String>) -> Self {
        Self::new(ExitCode::UsageConfig, "config", message)
    }
}

struct SystemClock;

impl Clock for SystemClock {
    fn now_secs(&self) -> u64 {
        now_unix()
    }
}

enum TurnNotify {
    None,
    TelegramOutbox {
        chat_id: i64,
        /// True when the originating message was a voice note and
        /// `[channels.telegram] voice_replies = true`.
        voice_reply: bool,
    },
    /// Reply text is delivered back to the originating generic chat channel.
    ChatReply {
        reply: oneshot::Sender<String>,
    },
}

struct TurnRequest {
    prompt: String,
    session: Option<String>,
    notify: TurnNotify,
    /// True for timer-triggered or manual `/cron run` executions: the turn
    /// worker strips consequential tools and uses the read-only gate.
    scheduled: bool,
    schedule_id: Option<String>,
    budget_tokens: u64,
    /// `/retry` attempt: runs with read-only config and denied writes so
    /// side-effecting tools are not replayed automatically.
    retry: bool,
    attachments: Option<pico_wire::attach::UserContent>,
}

#[derive(Debug)]
enum OutboxCommand {
    Enqueue {
        chat_id: i64,
        incident_id: String,
        text: String,
        now: u64,
        coalesce: bool,
    },
}

fn status_update(status: &Arc<Mutex<StatusSnapshot>>, f: impl FnOnce(&mut StatusSnapshot)) {
    if let Ok(mut snapshot) = status.lock() {
        f(&mut snapshot);
        snapshot.updated_at = now_unix();
    }
}

fn preview_text(text: &str, max_chars: usize) -> String {
    let one_line = text.replace(['\n', '\r'], " ");
    let trimmed = one_line.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn sessions_page_reply(config: &Config, paths: &RuntimePaths, page: usize) -> String {
    match crate::sessions::paged_sessions(config, paths, page, crate::sessions::SESSIONS_PAGE_SIZE)
    {
        Ok((items, total)) => {
            if total == 0 {
                return "no sessions".to_string();
            }
            if items.is_empty() {
                return format!("no sessions on page {} (total {total})", page + 1);
            }
            let mut out = format!(
                "sessions page {} ({} of {total} tracked; metadata only):",
                page + 1,
                items.len()
            );
            for item in items {
                out.push_str(&format!(
                    "\n{}\tturns={}\tlast={}",
                    item.session, item.turns, item.last
                ));
                if let Some(name) = item.display_name {
                    out.push_str(&format!("\tname={name}"));
                }
            }
            if (page + 1) * crate::sessions::SESSIONS_PAGE_SIZE < total {
                out.push_str(&format!("\nnext: /sessions {}", page + 2));
            }
            out
        }
        Err(err) => format!("error: could not list sessions: {err}"),
    }
}

fn sessions_search_reply(
    config: &Config,
    paths: &RuntimePaths,
    query: &str,
    cursor: Option<u64>,
) -> String {
    if query.trim().is_empty() {
        return "usage: /sessions search <text> [cursor]".to_string();
    }
    match crate::sessions::search_sessions(config, paths, query.trim(), cursor, 5) {
        Ok(page) => {
            if page.matches.is_empty() {
                return "no matching session events".to_string();
            }
            let mut out = format!("session search results ({}):", page.matches.len());
            for item in page.matches {
                out.push_str(&format!(
                    "\n{} turn={} {}: {}",
                    item.session,
                    item.turn,
                    item.kind.as_str(),
                    item.snippet
                ));
            }
            if let Some(next) = page.next_cursor {
                out.push_str(&format!("\nnext cursor: {next} (pass as last argument)"));
            }
            out
        }
        Err(err) => format!("error: session search failed: {err}"),
    }
}

fn sessions_command_reply(config: &Config, paths: &RuntimePaths, arg: Option<&str>) -> String {
    let arg = arg.map(str::trim).filter(|s| !s.is_empty());
    match arg {
        None => sessions_page_reply(config, paths, 0),
        Some(text) if text.eq_ignore_ascii_case("search") => {
            "usage: /sessions search <text> [cursor]".to_string()
        }
        Some(text) if text.to_ascii_lowercase().starts_with("search ") => {
            let rest = text[7..].trim();
            let (query, cursor) = match rest.rsplit_once(char::is_whitespace) {
                Some((head, tail)) if tail.parse::<u64>().is_ok() => {
                    (head.trim(), Some(tail.parse::<u64>().unwrap_or(0)))
                }
                _ => (rest, None),
            };
            sessions_search_reply(config, paths, query, cursor)
        }
        Some(text) => match text.parse::<usize>() {
            Ok(page) if page >= 1 => sessions_page_reply(config, paths, page - 1),
            _ => "usage: /sessions [page|search <text> [cursor]]".to_string(),
        },
    }
}

fn rename_command_reply(paths: &RuntimePaths, current: &str, name: Option<&str>) -> String {
    match name.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            let display = crate::sessions::load_display_names(paths)
                .get(current)
                .cloned();
            match display {
                Some(name) => format!("session {current} name: {name}"),
                None => format!("session {current} has no display name; use /rename <name>"),
            }
        }
        Some(name) => match crate::sessions::set_display_name(paths, current, name) {
            Ok(name) => format!("renamed session {current} to {name}"),
            Err(err) => format!("error: {err}"),
        },
    }
}

fn resume_reference_reply(
    config: &Config,
    paths: &RuntimePaths,
    reference: &str,
) -> Result<String, String> {
    let reference = reference.trim();
    if crate::paths::validate_session_id(reference).is_ok()
        && crate::sessions::session_exists(config, paths, reference).unwrap_or(false)
    {
        return Ok(reference.to_string());
    }
    if let Some(id) = crate::sessions::resolve_display_name(paths, reference) {
        if crate::sessions::session_exists(config, paths, &id).unwrap_or(false) {
            crate::paths::validate_session_id(&id).map_err(|(_, _, msg)| msg)?;
            return Ok(id);
        }
    }
    match crate::paths::validate_session_id(reference) {
        Err((_, _, message)) => Err(message),
        Ok(()) => Err(format!("session not found: {reference}")),
    }
}

fn undo_command_reply(config: &Config, paths: &RuntimePaths, session: &str) -> String {
    match crate::sessions::undo_last_turn(config, paths, session) {
        Ok(Some(turn)) => format!(
            "undid turn {turn} from context for session {session}; history records are retained append-only (reversible/backed up) and external actions already performed are NOT reverted"
        ),
        Ok(None) => format!("nothing to undo in session {session}"),
        Err(err) => format!("error: undo failed: {err}"),
    }
}

async fn enqueue_outbox(
    tx: &mpsc::Sender<OutboxCommand>,
    chat_id: i64,
    incident_id: impl Into<String>,
    text: impl Into<String>,
    coalesce: bool,
) -> Result<(), String> {
    tx.send(OutboxCommand::Enqueue {
        chat_id,
        incident_id: incident_id.into(),
        text: text.into(),
        now: now_unix(),
        coalesce,
    })
    .await
    .map_err(|_| "outbox actor is unavailable".to_string())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DedupeState {
    offset: Option<i64>,
    seen: Vec<i64>,
    rejected: Vec<i64>,
}

/// Durable dedupe/offset store persisted atomically as JSON.
struct FileDedupe {
    path: PathBuf,
    state: DedupeState,
}

const MAX_DEDUPE_SEEN: usize = 4096;
const MAX_DEDUPE_REJECTED: usize = 1024;

impl FileDedupe {
    fn open(path: PathBuf) -> Result<Self, String> {
        let state = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("invalid telegram dedupe state: {e}"))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => DedupeState::default(),
            Err(err) => return Err(format!("cannot read telegram dedupe state: {err}")),
        };
        Ok(Self { path, state })
    }

    fn save(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let bytes = serde_json::to_vec(&self.state).map_err(|e| e.to_string())?;
        pico_store::fsutil::atomic_write(&self.path, &bytes).map_err(|e| e.to_string())
    }

    fn trim_seen(&mut self) {
        if self.state.seen.len() > MAX_DEDUPE_SEEN {
            let excess = self.state.seen.len() - MAX_DEDUPE_SEEN;
            self.state.seen.drain(0..excess);
        }
        if self.state.rejected.len() > MAX_DEDUPE_REJECTED {
            let excess = self.state.rejected.len() - MAX_DEDUPE_REJECTED;
            self.state.rejected.drain(0..excess);
        }
    }
}

impl DedupeStore for FileDedupe {
    fn has_seen(&self, update_id: i64) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async move { Ok(self.state.seen.binary_search(&update_id).is_ok()) })
    }

    fn record_seen(&mut self, update_id: i64) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if let Err(pos) = self.state.seen.binary_search(&update_id) {
                self.state.seen.insert(pos, update_id);
                self.trim_seen();
            }
            self.save()
        })
    }

    fn record_rejection(
        &mut self,
        update_id: i64,
        _kind: RejectionKind,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if let Err(pos) = self.state.rejected.binary_search(&update_id) {
                self.state.rejected.insert(pos, update_id);
                self.trim_seen();
            }
            self.save()
        })
    }

    fn offset(&self) -> BoxFuture<'_, Result<Option<i64>, String>> {
        Box::pin(async move { Ok(self.state.offset) })
    }

    fn set_offset(&mut self, next_offset: i64) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.state.offset = Some(next_offset);
            self.save()
        })
    }
}

struct BotApi {
    bot: Bot,
    media: crate::telegram_voice::TelegramMedia,
}

impl TelegramApi for BotApi {
    fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_secs: u64,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        let bot = self.bot.clone();
        Box::pin(async move {
            bot.get_updates(offset, timeout_secs, limit)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn send_message(&self, chat_id: i64, text: &str) -> BoxFuture<'_, Result<Value, String>> {
        let bot = self.bot.clone();
        let text = text.to_string();
        Box::pin(async move {
            bot.send_message(chat_id, &text)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
    ) -> BoxFuture<'_, Result<Value, String>> {
        let bot = self.bot.clone();
        let text = text.to_string();
        Box::pin(async move {
            bot.edit_message_text(chat_id, message_id, &text, true)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn send_chat_action(&self, chat_id: i64, action: &str) -> BoxFuture<'_, Result<(), String>> {
        let bot = self.bot.clone();
        let action = action.to_string();
        Box::pin(async move {
            bot.send_chat_action(chat_id, &action)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn set_my_commands(
        &self,
        commands: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<(), String>> {
        let bot = self.bot.clone();
        Box::pin(async move {
            bot.set_my_commands_list(&commands)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn get_file(&self, file_id: &str) -> BoxFuture<'_, Result<Value, String>> {
        let media = self.media.clone();
        let file_id = file_id.to_string();
        Box::pin(async move { media.get_file(&file_id).await })
    }

    fn download_file(
        &self,
        file_path: &str,
        max_bytes: usize,
    ) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        let media = self.media.clone();
        let file_path = file_path.to_string();
        Box::pin(async move { media.download_file(&file_path, max_bytes).await })
    }

    fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: Option<&str>,
        show_alert: bool,
    ) -> BoxFuture<'_, Result<(), String>> {
        let bot = self.bot.clone();
        let id = callback_query_id.to_string();
        let text = text.map(str::to_string);
        Box::pin(async move {
            bot.answer_callback_query(&id, text.as_deref(), show_alert)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn send_message_with_keyboard(
        &self,
        chat_id: i64,
        text: &str,
        buttons: Vec<Vec<(String, String)>>,
        reply_to_message_id: Option<i64>,
    ) -> BoxFuture<'_, Result<Value, String>> {
        let bot = self.bot.clone();
        let text = text.to_string();
        Box::pin(async move {
            bot.send_message_with_keyboard(chat_id, &text, &buttons, reply_to_message_id)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// Shared `/cron` command runner for Telegram and generic chat handlers.
/// `run <id>` enqueues a restricted scheduled turn through the single turn
/// worker; all other subcommands operate directly on the bounded schedule
/// store.
async fn run_cron_command(
    config: &Config,
    paths: &RuntimePaths,
    args: &str,
    turn_tx: &mpsc::Sender<TurnRequest>,
) -> Result<Vec<String>, String> {
    let tokens = crate::cron_cli::split_args(args).map_err(|e| format!("error: {e}"))?;
    if tokens.first().map(String::as_str) == Some("run") {
        let Some(id) = tokens.get(1) else {
            return Err("error: usage: /cron run <id>".to_string());
        };
        let run =
            crate::cron_cli::manual_run(config, paths, id).map_err(|e| format!("error: {e}"))?;
        let request = TurnRequest {
            prompt: run.prompt,
            session: Some(run.session),
            notify: TurnNotify::TelegramOutbox {
                chat_id: run.chat_id,
                voice_reply: false,
            },
            scheduled: true,
            schedule_id: Some(run.schedule_id.clone()),
            budget_tokens: run.budget_tokens,

            retry: false,
            attachments: None,
        };
        return match turn_tx.try_send(request) {
            Ok(()) => Ok(vec![format!("manual run queued for {}", run.schedule_id)]),
            Err(TrySendError::Full(_)) => {
                Err("error: PicoChili is busy: the turn queue is full".to_string())
            }
            Err(TrySendError::Closed(_)) => Err("error: turn worker is unavailable".to_string()),
        };
    }
    crate::cron_cli::execute_text(config, paths, args).map_err(|e| format!("error: {e}"))
}

/// Shared `/tasks` command runner (paged board and workflow actions).
async fn run_tasks_command(
    config: &Config,
    paths: &RuntimePaths,
    args: &str,
    turn_tx: &mpsc::Sender<TurnRequest>,
) -> Result<Vec<String>, String> {
    let _ = turn_tx;
    let action = crate::workflow_cli::parse_tasks_command(config, paths, args)?;
    match action {
        crate::workflow_cli::TasksAction::Reply(lines) => Ok(lines),
        other => {
            crate::workflow_cli::spawn_run_and_wait(config.clone(), paths.clone(), other).await
        }
    }
}

/// Racine du dépôt utilisée par le flux AIDV : le dossier de travail du
/// daemon (`config.workspace`) ; s'il est vide, on retombe sur le répertoire
/// courant du processus.
fn aidv_repo_root(config: &Config) -> PathBuf {
    if config.workspace.as_os_str().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        config.workspace.clone()
    }
}

/// Étiquette courte du dépôt (dernier composant du chemin).
fn aidv_repo_label(repo_root: &Path) -> String {
    repo_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("repo")
        .to_string()
}

/// Racine des worktrees AIDV : `config.aidv.worktree_root` s'il est renseigné
/// (relatif → résolu sous `data_dir`), sinon `<data_dir>/aidv/worktrees`.
fn aidv_worktree_root(config: &Config, data_dir: &Path) -> PathBuf {
    match config.aidv.worktree_root.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let path = PathBuf::from(raw.trim());
            if path.is_absolute() {
                path
            } else {
                data_dir.join(path)
            }
        }
        _ => data_dir.join("aidv").join("worktrees"),
    }
}

/// Vrai si le texte libre de la conversation doit être intercepté par la
/// conversation AIDV naturelle (mode `Aidv`) plutôt que par un tour direct.
fn aidv_should_intercept_text(mode: crate::aidv_mode::AidvMode) -> bool {
    mode == crate::aidv_mode::AidvMode::Aidv
}

/// Construit les options de conversation AIDV pour le daemon : store
/// `<data_dir>/aidv`, dépôt de travail du daemon, racine des worktrees, clés
/// de conversation et horodatage fourni par l'appelant.
fn aidv_chat_options(
    config: &Config,
    data_dir: &Path,
    owner: String,
    chat: String,
    now_epoch_secs: u64,
) -> crate::aidv_chat::ChatOptions {
    let store_root = data_dir.join("aidv");
    let repo_root = aidv_repo_root(config);
    let worktree_root = aidv_worktree_root(config, data_dir);
    let repo_label = aidv_repo_label(&repo_root);
    crate::aidv_chat::ChatOptions {
        store_root,
        repo_root,
        worktree_root,
        repo_label,
        owner,
        chat,
        mission_prefix: "M".to_string(),
        max_attempts: crate::aidv_flow::AIDV_MAX_ATTEMPTS,
        require_gates: config.aidv.require_gates,
        now_epoch_secs,
    }
}

/// Exécute un message texte libre en mode AIDV (`aidv_chat::handle_text`)
/// hors du runtime async : les complétions par phase du turn runner sont
/// synchrones. Une erreur est renvoyée comme réponse lisible `AIDV: ...`.
async fn aidv_chat_reply(
    config: Config,
    paths: RuntimePaths,
    data_dir: PathBuf,
    owner: String,
    chat: String,
    text: String,
) -> String {
    match tokio::task::spawn_blocking(move || {
        let opts = aidv_chat_options(&config, &data_dir, owner.clone(), chat.clone(), now_unix());
        let repo_key = opts.repo_root.to_string_lossy().to_string();
        let service = crate::aidv_flow::build_service(
            &opts.store_root,
            &opts.repo_root,
            &opts.worktree_root,
        )?;
        let model = crate::aidv_phase_model::TurnRunnerPhaseModel::new(
            config, paths, data_dir, owner, chat, repo_key,
        )
        .with_timeout(300);
        crate::aidv_chat::handle_text(&service, &model, &opts, &text)
    })
    .await
    {
        Ok(Ok(reply)) => reply,
        Ok(Err(message)) => format!("AIDV: {message}"),
        Err(error) => format!("AIDV: tâche interrompue ({error})"),
    }
}

/// Exécute `/feature <demande>` hors du runtime async (le runner modèle est
/// synchrone) et renvoie le texte destiné au canal.
async fn aidv_feature_reply(
    data_dir: PathBuf,
    repo_root: PathBuf,
    owner: String,
    runner: Arc<dyn ReadOnlyTurnRunner>,
    request: String,
) -> String {
    match tokio::task::spawn_blocking(move || {
        let store_dir = data_dir.join("aidv");
        let worktree_root = store_dir.join("worktrees");
        let service = crate::aidv_flow::build_service(&store_dir, &repo_root, &worktree_root)?;
        let model = crate::aidv_flow::TurnRunnerModel::new(runner);
        let label = aidv_repo_label(&repo_root);
        crate::aidv_flow::feature_start(&service, &model, &label, &owner, &repo_root, &request)
    })
    .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(message)) => format!("erreur AIDV: {message}"),
        Err(error) => format!("erreur AIDV: tâche interrompue ({error})"),
    }
}

/// Exécute `/aidv answer <mission> <question_id> <texte>`.
async fn aidv_answer_reply(
    data_dir: PathBuf,
    repo_root: PathBuf,
    mission_id: String,
    question_id: String,
    answer: String,
) -> String {
    match tokio::task::spawn_blocking(move || {
        let store_dir = data_dir.join("aidv");
        let worktree_root = store_dir.join("worktrees");
        let service = crate::aidv_flow::build_service(&store_dir, &repo_root, &worktree_root)?;
        crate::aidv_flow::answer_record(&service, &mission_id, &question_id, &answer)
    })
    .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(message)) => format!("erreur AIDV: {message}"),
        Err(error) => format!("erreur AIDV: tâche interrompue ({error})"),
    }
}

/// Exécute `/aidv go <mission> [reste]` : itemize par le modèle → phase Do.
async fn aidv_go_reply(
    data_dir: PathBuf,
    repo_root: PathBuf,
    runner: Arc<dyn ReadOnlyTurnRunner>,
    mission_id: String,
    request: String,
) -> String {
    match tokio::task::spawn_blocking(move || {
        let store_dir = data_dir.join("aidv");
        let worktree_root = store_dir.join("worktrees");
        let service = crate::aidv_flow::build_service(&store_dir, &repo_root, &worktree_root)?;
        let model = crate::aidv_flow::TurnRunnerModel::new(runner);
        crate::aidv_flow::itemize_start(&service, &model, &mission_id, &request)
    })
    .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(message)) => format!("erreur AIDV: {message}"),
        Err(error) => format!("erreur AIDV: tâche interrompue ({error})"),
    }
}

/// Exécute `/aidv draft <mission> [demande]` : rédige un brouillon hors journal.
async fn aidv_draft_reply(
    data_dir: PathBuf,
    repo_root: PathBuf,
    worktree_root: PathBuf,
    runner: Arc<dyn ReadOnlyTurnRunner>,
    mission_id: String,
    request: String,
) -> String {
    match tokio::task::spawn_blocking(move || {
        let store_dir = data_dir.join("aidv");
        let service = crate::aidv_flow::build_service(&store_dir, &repo_root, &worktree_root)?;
        let model = crate::aidv_flow::TurnRunnerModel::new(runner);
        crate::aidv_flow::draft_start(&service, &store_dir, &model, &mission_id, &request)
    })
    .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(message)) => format!("erreur AIDV: {message}"),
        Err(error) => format!("erreur AIDV: tâche interrompue ({error})"),
    }
}

/// Exécute `/aidv confirm <mission> [demande]` : enregistre le brouillon.
async fn aidv_confirm_reply(
    data_dir: PathBuf,
    repo_root: PathBuf,
    worktree_root: PathBuf,
    runner: Arc<dyn ReadOnlyTurnRunner>,
    mission_id: String,
    request: String,
) -> String {
    match tokio::task::spawn_blocking(move || {
        let store_dir = data_dir.join("aidv");
        let service = crate::aidv_flow::build_service(&store_dir, &repo_root, &worktree_root)?;
        let model = crate::aidv_flow::TurnRunnerModel::new(runner);
        crate::aidv_flow::confirm_start(&service, &store_dir, &model, &mission_id, &request)
    })
    .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(message)) => format!("erreur AIDV: {message}"),
        Err(error) => format!("erreur AIDV: tâche interrompue ({error})"),
    }
}

/// Exécute `/aidv reject <mission> [raison]` : supprime le brouillon.
async fn aidv_reject_reply(data_dir: PathBuf, mission_id: String, reason: String) -> String {
    match tokio::task::spawn_blocking(move || {
        let store_dir = data_dir.join("aidv");
        crate::aidv_flow::reject_start(&store_dir, &mission_id, &reason)
    })
    .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(message)) => format!("erreur AIDV: {message}"),
        Err(error) => format!("erreur AIDV: tâche interrompue ({error})"),
    }
}

/// Exécute `/aidv run <mission>` : Do parallèle par vagues avec `LlmCoder`.
async fn aidv_run_reply(
    data_dir: PathBuf,
    repo_root: PathBuf,
    worktree_root: PathBuf,
    runner: Arc<dyn ReadOnlyTurnRunner>,
    mission_id: String,
) -> String {
    match tokio::task::spawn_blocking(move || {
        let store_dir = data_dir.join("aidv");
        let service = crate::aidv_flow::build_service(&store_dir, &repo_root, &worktree_root)?;
        let model = crate::aidv_flow::TurnRunnerModel::new(runner);
        crate::aidv_flow::run_start(
            &service,
            &model,
            &mission_id,
            crate::aidv_flow::AIDV_MAX_ATTEMPTS,
        )
    })
    .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(message)) => format!("erreur AIDV: {message}"),
        Err(error) => format!("erreur AIDV: tâche interrompue ({error})"),
    }
}

struct DaemonTelegramHandler {
    config: Config,
    paths: RuntimePaths,
    turn_tx: mpsc::Sender<TurnRequest>,
    outbox_tx: mpsc::Sender<OutboxCommand>,
    background_tx: mpsc::Sender<String>,
    background_cancels: Arc<Mutex<BTreeMap<String, CancelToken>>>,
    goal_tx: mpsc::Sender<String>,
    btw_runner: Option<Arc<dyn ReadOnlyTurnRunner>>,
    chat_id: i64,
    session: Arc<Mutex<String>>,
    active_cancel: Arc<Mutex<Option<CancelToken>>>,
    status: Arc<Mutex<StatusSnapshot>>,
    broker: Arc<ApprovalBroker>,
    clarifications: Arc<ClarificationBroker>,
    voice: crate::config::VoiceConfig,
    voice_replies: bool,
    progress_settings: Arc<Mutex<ProgressSettings>>,
    agents: Option<Arc<crate::agent_runs::AgentRunManager>>,
    owner: String,
    controls: Arc<Mutex<SessionControls>>,
    queue: Arc<Mutex<PromptQueue>>,
    queue_notify: Arc<tokio::sync::Notify>,
    active_steer: Arc<Mutex<Option<SteeringBuffer>>>,
    voice_prefs: Arc<Mutex<VoicePrefs>>,
}

fn media_prompt(base: &str, caption: Option<&str>, reply_to: Option<&str>) -> String {
    let mut out = match caption {
        Some(caption) if !caption.trim().is_empty() => caption.trim().to_string(),
        _ => base.to_string(),
    };
    if let Some(reply) = reply_to {
        out.push_str("\n[reply to] ");
        out.push_str(reply);
    }
    out
}

/// Decide whether a queued plain-text turn should reply with synthesized voice,
/// honoring the per-session `/voice` preference.
fn queued_voice_reply(
    voice_prefs: &Arc<Mutex<VoicePrefs>>,
    config: &Config,
    session: &str,
) -> bool {
    voice_prefs
        .lock()
        .map(|prefs| prefs.get(session))
        .unwrap_or_default()
        .voice_for_text(config.voice.configured())
}

async fn queue_turn(
    turn_tx: &mpsc::Sender<TurnRequest>,
    outbox_tx: &mpsc::Sender<OutboxCommand>,
    chat_id: i64,
    request: TurnRequest,
) {
    match turn_tx.try_send(request) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            let _ = enqueue_outbox(
                outbox_tx,
                chat_id,
                "control:busy",
                "PicoChili is busy: the turn queue is full. Health checks continue.",
                false,
            )
            .await;
        }
        Err(TrySendError::Closed(_)) => {
            let _ = enqueue_outbox(
                outbox_tx,
                chat_id,
                "control:error",
                "error: turn worker is unavailable",
                false,
            )
            .await;
        }
    }
}

impl DaemonTelegramHandler {
    fn current_session(&self) -> String {
        self.session
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "telegram".to_string())
    }

    fn status_summary(&self) -> String {
        let Ok(snapshot) = self.status.lock() else {
            return "PicoChili status unavailable".to_string();
        };
        format!(
            "PicoChili state={} model_turns={} telegram={} hosts={} active_turn={} queued={}/{}",
            if snapshot.running {
                "running"
            } else {
                "stopped"
            },
            if snapshot.model_turns_enabled {
                "enabled"
            } else {
                "disabled"
            },
            if snapshot.telegram_configured {
                "configured"
            } else {
                "disabled"
            },
            snapshot.hosts.join(","),
            snapshot.active_turn,
            snapshot.queued_turns,
            snapshot.queue_depth
        )
    }
}

impl TelegramHandler for DaemonTelegramHandler {
    fn on_text(&mut self, text: &str) -> BoxFuture<'_, Result<Vec<String>, String>> {
        let prompt = text.to_string();
        let session = self.current_session();
        let queue = self.queue.clone();
        let notify = self.queue_notify.clone();
        let clarifications = self.clarifications.clone();
        let owner = self.broker.owner().to_string();
        let chat_id = self.chat_id;
        let outbox_tx = self.outbox_tx.clone();
        // Clés identiques au bras `Command::Mode` : (owner, chat_key, dépôt).
        let aidv_owner = self.owner.clone();
        let chat_key = chat_id.to_string();
        let aidv_data_dir = self.config.data_dir.clone();
        let aidv_repo_key = aidv_repo_root(&self.config).to_string_lossy().to_string();
        let aidv_mode = crate::aidv_mode::get_mode(
            &aidv_data_dir,
            &aidv_owner,
            &chat_key,
            &aidv_repo_key,
        );
        let aidv_config = self.config.clone();
        let aidv_paths = self.paths.clone();
        Box::pin(async move {
            // Mode AIDV : le texte libre alimente la conversation naturelle
            // au lieu de lancer un tour direct.
            if aidv_should_intercept_text(aidv_mode) {
                let reply = aidv_chat_reply(
                    aidv_config,
                    aidv_paths,
                    aidv_data_dir,
                    aidv_owner,
                    chat_key,
                    prompt,
                )
                .await;
                return Ok(vec![reply]);
            }
            // Typed-text fallback: when a clarification is pending for this
            // session, route the owner's reply to it instead of starting a turn.
            if let Some(answer) =
                clarifications.resolve_typed(&owner, chat_id, &session, &prompt, now_unix())
            {
                let reply = match answer {
                    Ok(text) => text,
                    Err(err) => format!("clarification failed: {err}"),
                };
                let _ =
                    enqueue_outbox(&outbox_tx, chat_id, "clarification:answer", reply, false).await;
                return Ok(Vec::new());
            }
            let enqueue = match queue.lock() {
                Ok(mut guard) => Some(guard.enqueue(&prompt, &session)),
                Err(_) => None,
            };
            let Some(result) = enqueue else {
                let _ = enqueue_outbox(
                    &outbox_tx,
                    chat_id,
                    "control:error",
                    "error: prompt queue is unavailable",
                    false,
                )
                .await;
                return Ok(Vec::new());
            };
            match result {
                Ok(_) => notify.notify_one(),
                Err(QueueError::Full { depth, capacity }) => {
                    let busy = format!(
                        "PicoChili is busy: the turn queue is full ({depth}/{capacity} pending). Health checks continue."
                    );
                    let _ = enqueue_outbox(&outbox_tx, chat_id, "control:busy", busy, false).await;
                }
                Err(QueueError::EmptyText) => {
                    let _ = enqueue_outbox(
                        &outbox_tx,
                        chat_id,
                        "control:error",
                        "error: empty prompt was not queued",
                        false,
                    )
                    .await;
                }
                Err(QueueError::TooLong { bytes, max }) => {
                    let message = format!(
                        "error: prompt is {bytes} bytes, exceeds the {max}-byte queue limit"
                    );
                    let _ =
                        enqueue_outbox(&outbox_tx, chat_id, "control:error", message, false).await;
                }
                Err(QueueError::NotFound(_)) => {}
            }
            // Every reply is routed through the canonical durable outbox actor.
            Ok(Vec::new())
        })
    }

    fn on_command(&mut self, command: Command) -> BoxFuture<'_, Result<Option<String>, String>> {
        let outbox_tx = self.outbox_tx.clone();
        let chat_id = self.chat_id;
        let session_handle = self.session.clone();
        let cancel_handle = self.active_cancel.clone();
        let progress_settings = self.progress_settings.clone();
        let summary = self.status_summary();
        let current = self.current_session();
        let agents = self.agents.clone();
        let owner = self.owner.clone();
        let background_tx = self.background_tx.clone();
        let background_cancels = self.background_cancels.clone();
        let goal_tx = self.goal_tx.clone();
        let data_dir = self.config.data_dir.clone();
        let background_timeout_secs = self.config.tasks.background_timeout_secs;
        let btw_runner: Arc<dyn ReadOnlyTurnRunner> =
            self.btw_runner.clone().unwrap_or_else(|| {
                Arc::new(DaemonTurnRunner::new(&self.config, &self.paths, "btw", 30))
            });
        let aidv_ask_config =
            crate::aidv_mode::apply_phase_model(&self.config, crate::aidv_mode::AidvPhase::Ask);
        let aidv_itemize_config =
            crate::aidv_mode::apply_phase_model(&self.config, crate::aidv_mode::AidvPhase::Itemize);
        let aidv_ask_runner: Arc<dyn ReadOnlyTurnRunner> =
            self.btw_runner.clone().unwrap_or_else(|| {
                Arc::new(DaemonTurnRunner::new(&aidv_ask_config, &self.paths, "aidv", 120))
            });
        let aidv_itemize_runner: Arc<dyn ReadOnlyTurnRunner> =
            self.btw_runner.clone().unwrap_or_else(|| {
                Arc::new(DaemonTurnRunner::new(
                    &aidv_itemize_config,
                    &self.paths,
                    "aidv",
                    120,
                ))
            });
        let aidv_gate_config =
            crate::aidv_mode::apply_phase_model(&self.config, crate::aidv_mode::AidvPhase::Itemize);
        let aidv_gate_runner: Arc<dyn ReadOnlyTurnRunner> =
            self.btw_runner.clone().unwrap_or_else(|| {
                Arc::new(DaemonTurnRunner::new(
                    &aidv_gate_config,
                    &self.paths,
                    "aidv",
                    300,
                ))
            });
        let aidv_do_config =
            crate::aidv_mode::apply_phase_model(&self.config, crate::aidv_mode::AidvPhase::Do);
        let aidv_do_runner: Arc<dyn ReadOnlyTurnRunner> =
            self.btw_runner.clone().unwrap_or_else(|| {
                Arc::new(DaemonTurnRunner::new(&aidv_do_config, &self.paths, "aidv", 300))
            });
        let aidv_repo = aidv_repo_root(&self.config);
        let aidv_worktrees = aidv_worktree_root(&self.config, &data_dir);
        // Identifiant de conversation pour la clé de mode `owner|chat|repo`.
        let chat_key = chat_id.to_string();
        let cron_config = self.config.clone();
        let cron_paths = self.paths.clone();
        let cron_turn_tx = self.turn_tx.clone();
        let tasks_config = self.config.clone();
        let tasks_paths = self.paths.clone();
        let tasks_turn_tx = self.turn_tx.clone();
        let compact_config = self.config.clone();
        let compact_paths = self.paths.clone();
        let broker = self.broker.clone();
        let config = self.config.clone();
        let controls = self.controls.clone();
        let queue = self.queue.clone();
        let queue_notify = self.queue_notify.clone();
        let active_steer = self.active_steer.clone();
        let paths = self.paths.clone();
        let turn_tx = self.turn_tx.clone();
        let voice_prefs = self.voice_prefs.clone();
        Box::pin(async move {
            let (incident, reply): (String, String) = match command {
                Command::Status => (
                    "control:status".to_string(),
                    format!(
                        "{summary}\n{}",
                        crate::monitoring::status_brief_scoped(&data_dir, &current, &owner)
                    ),
                ),
                Command::Agents(cmd) => {
                    let reply = match &agents {
                        Some(manager) => {
                            crate::agent_runs::handle_agents_command_text(
                                manager, &owner, &current, &cmd,
                            )
                        }
                        None => "agents registry is unavailable".to_string(),
                    };
                    ("control:agents".to_string(), reply)
                }
                Command::Cancel => {
                    let cancelled = match cancel_handle.lock() {
                        Ok(guard) => {
                            if let Some(token) = guard.as_ref() {
                                token.cancel();
                                true
                            } else {
                                false
                            }
                        }
                        Err(_) => false,
                    };
                    (
                        "control:cancel".to_string(),
                        if cancelled {
                            "cancel requested for the active turn".to_string()
                        } else {
                            "no active model turn to cancel".to_string()
                        },
                    )
                }
                Command::New => {
                    let fresh = generate_session_id("telegram");
                    if let Ok(mut guard) = session_handle.lock() {
                        *guard = fresh.clone();
                    }
                    (
                        "control:new".to_string(),
                        format!("new session: {fresh}"),
                    )
                }
                Command::Reset => {
                    let fresh = generate_session_id("telegram");
                    if let Ok(mut guard) = session_handle.lock() {
                        *guard = fresh.clone();
                    }
                    ("control:reset".to_string(), format!("reset session: {fresh}"))
                }
                Command::Resume { session } => match session {
                    Some(id) => match resume_reference_reply(&config, &paths, &id) {
                        Ok(id) => {
                            if let Ok(mut guard) = session_handle.lock() {
                                *guard = id.clone();
                            }
                            (
                                "control:resume".to_string(),
                                format!("resumed session: {id}"),
                            )
                        }
                        Err(message) => ("control:resume".to_string(), format!("error: {message}")),
                    },
                    None => (
                        "control:resume".to_string(),
                        format!("current session: {current}"),
                    ),
                },
                Command::Verbose { mode } => {
                    let reply = match progress_settings.lock() {
                        Ok(mut settings) => match mode {
                            None => format!("progress verbosity: {}", settings.verbosity.as_str()),
                            Some(mode) => match ProgressVerbosity::parse(&mode) {
                                Some(verbosity) => {
                                    settings.verbosity = verbosity;
                                    format!("progress verbosity set to {}", verbosity.as_str())
                                }
                                None => "usage: /verbose off|summary|tools".to_string(),
                            },
                        },
                        Err(_) => "progress settings unavailable".to_string(),
                    };
                    ("control:verbose".to_string(), reply)
                }
                Command::Streaming { mode } => {
                    let reply = match progress_settings.lock() {
                        Ok(mut settings) => match mode.as_deref() {
                            None => format!(
                                "streaming progress: {}",
                                if settings.streaming { "on" } else { "off" }
                            ),
                            Some("on" | "true" | "1") => {
                                settings.streaming = true;
                                "streaming progress set to on".to_string()
                            }
                            Some("off" | "false" | "0") => {
                                settings.streaming = false;
                                "streaming progress set to off".to_string()
                            }
                            Some(_) => "usage: /streaming on|off".to_string(),
                        },
                        Err(_) => "progress settings unavailable".to_string(),
                    };
                    ("control:streaming".to_string(), reply)
                }
                Command::Background { prompt } => {
                    let now = now_unix();
                    match crate::tasks_cli::add_background_task(
                        &data_dir,
                        &prompt,
                        chat_id,
                        now,
                        background_timeout_secs,
                    ) {
                        Ok(task) => match background_tx.try_send(task.id.clone()) {
                            Ok(()) => (
                                format!("task:{}", task.id),
                                format!(
                                    "background task {} started; /task status {}",
                                    task.id, task.id
                                ),
                            ),
                            Err(_) => {
                                if let Ok(store) = crate::tasks_cli::open_store(&data_dir) {
                                    let _ = store.remove(&task.id);
                                }
                                (
                                    "control:busy".to_string(),
                                    "background task queue is full (sequential minimal profile); try again later".to_string(),
                                )
                            }
                        },
                        Err(err) => (
                            "control:background".to_string(),
                            format!("error: {err}"),
                        ),
                    }
                }
                Command::Btw { question } => {
                    let question = question.trim().to_string();
                    if question.is_empty() {
                        (
                            "control:btw".to_string(),
                            "usage: /btw <question>".to_string(),
                        )
                    } else {
                        let runner = btw_runner.clone();
                        let btw_outbox = outbox_tx.clone();
                        let prompt = format!(
                            "Side question (do not perform side effects or change active tasks): {question}"
                        );
                        std::thread::spawn(move || {
                            let answer = match runner.run(&prompt) {
                                Ok(answer) => answer,
                                Err(err) => format!("error: {err}"),
                            };
                            let mut text = format!("btw: {answer}");
                            let mut end = text.len().min(4000);
                            while end > 0 && !text.is_char_boundary(end) {
                                end -= 1;
                            }
                            text.truncate(end);
                            for chunk in chunk_text(&text, pico_gateway::TELEGRAM_MAX_UTF16) {
                                let _ = btw_outbox.blocking_send(OutboxCommand::Enqueue {
                                    chat_id,
                                    incident_id: format!("btw:{}", now_unix()),
                                    text: chunk,
                                    now: now_unix(),
                                    coalesce: false,
                                });
                            }
                        });
                        // Reply arrives through the outbox without blocking polling.
                        return Ok(None);
                    }
                }
                Command::Task { action } => {
                    let now = now_unix();
                    let text = match action {
                        TaskAction::Status { id: Some(id) } => {
                            match crate::tasks_cli::open_store(&data_dir)
                                .and_then(|store| store.get(&id))
                            {
                                Ok(task) => crate::tasks_cli::task_status_text(&task),
                                Err(err) => format!("error: {err}"),
                            }
                        }
                        TaskAction::Status { id: None } => {
                            match crate::tasks_cli::open_store(&data_dir) {
                                Ok(store) => {
                                    let tasks: Vec<_> = store
                                        .list()
                                        .into_iter()
                                        .filter(|t| t.notify_chat_id.is_some())
                                        .take(5)
                                        .collect();
                                    if tasks.is_empty() {
                                        "no background tasks".to_string()
                                    } else {
                                        tasks
                                            .iter()
                                            .map(crate::tasks_cli::task_status_text)
                                            .collect::<Vec<_>>()
                                            .join("\n")
                                    }
                                }
                                Err(err) => format!("error: {err}"),
                            }
                        }
                        TaskAction::Stop { id } => {
                            if let Ok(guard) = background_cancels.lock() {
                                if let Some(token) = guard.get(&id) {
                                    token.cancel();
                                }
                            }
                            match crate::tasks_cli::stop_task(&data_dir, &id, now) {
                                Ok(lines) => lines.join("\n"),
                                Err(err) => format!("error: {err}"),
                            }
                        }
                        TaskAction::Resume { id } => {
                            let previous = crate::tasks_cli::open_store(&data_dir)
                                .and_then(|store| store.get(&id))
                                .map(|t| t.status);
                            match crate::tasks_cli::prepare_resume_task(&data_dir, &id, now) {
                                Ok(task) => match background_tx.try_send(task.id.clone()) {
                                    Ok(()) => format!("resumed {}; queued in background", task.id),
                                    Err(_) => {
                                        if let Ok(previous) = previous {
                                            let _ = crate::tasks_cli::restore_task_status(
                                                &data_dir, &id, previous, now,
                                            );
                                        }
                                        "background task queue is full; not resumed".to_string()
                                    }
                                },
                                Err(err) => format!("error: {err}"),
                            }
                        }
                    };
                    ("control:task".to_string(), text)
                }
                Command::Goal { action } => {
                    let now = now_unix();
                    let text = match action {
                        GoalAction::Set {
                            objective,
                            criteria,
                        } => {
                            let budget = pico_store::goals::GoalBudget::new(
                                pico_store::goals::DEFAULT_GOAL_MAX_TURNS,
                                pico_store::goals::DEFAULT_GOAL_MAX_SECONDS,
                                pico_store::goals::DEFAULT_GOAL_MAX_TOKENS,
                                pico_store::goals::DEFAULT_GOAL_MAX_RETRIES,
                                now,
                            );
                            match crate::goals_cli::set_goal(
                                &data_dir,
                                &objective,
                                &criteria,
                                budget,
                                Some(chat_id),
                                now,
                            ) {
                                Ok(goal) => match goal_tx.try_send(goal.id.clone()) {
                                    Ok(()) => {
                                        format!(
                                            "goal {} started with {} criteria; /goal status",
                                            goal.id,
                                            goal.criteria.len()
                                        )
                                    }
                                    Err(_) => {
                                        if let Ok(store) =
                                            crate::goals_cli::open_store(&data_dir)
                                        {
                                            let _ = store.remove(&goal.id);
                                        }
                                        "goal worker is busy; try again later".to_string()
                                    }
                                },
                                Err(err) => format!("error: {err}"),
                            }
                        }
                        GoalAction::Status => match crate::goals_cli::status(&data_dir, now) {
                            Ok(lines) => lines.join("\n"),
                            Err(err) => format!("error: {err}"),
                        },
                        GoalAction::Pause => match crate::goals_cli::pause(&data_dir, now) {
                            Ok(lines) => lines.join("\n"),
                            Err(err) => format!("error: {err}"),
                        },
                        GoalAction::Resume => match crate::goals_cli::resume(&data_dir, now) {
                            Ok(lines) => {
                                let goal_id = crate::goals_cli::open_store(&data_dir)
                                    .ok()
                                    .and_then(|store| store.current())
                                    .filter(|g| g.status == pico_store::goals::GoalStatus::Active)
                                    .map(|g| g.id);
                                match goal_id {
                                    Some(id) => match goal_tx.try_send(id) {
                                        Ok(()) => lines.join("\n"),
                                        Err(_) => {
                                            let _ = crate::goals_cli::pause(&data_dir, now);
                                            "goal worker is busy; goal paused again".to_string()
                                        }
                                    },
                                    None => lines.join("\n"),
                                }
                            }
                            Err(err) => format!("error: {err}"),
                        },
                        GoalAction::Clear => match crate::goals_cli::clear(&data_dir) {
                            Ok(lines) => lines.join("\n"),
                            Err(err) => format!("error: {err}"),
                        },
                    };
                    ("control:goal".to_string(), text)
                }
                Command::Cron { args } => {
                    let reply =
                        match run_cron_command(&cron_config, &cron_paths, &args, &cron_turn_tx)
                            .await
                        {
                            Ok(lines) => lines.join("\n"),
                            Err(message) => message,
                        };
                    ("cron:command".to_string(), reply)
                }
                Command::Tasks { args } => {
                    let reply =
                        match run_tasks_command(&tasks_config, &tasks_paths, &args, &tasks_turn_tx)
                            .await
                        {
                            Ok(lines) => lines.join("\n"),
                            Err(message) => message,
                        };
                    ("tasks:command".to_string(), reply)
                }
                Command::Aidv { args } => {
                    let reply = if let Some(action) =
                        crate::aidv_telegram::parse_aidv_control(&args)
                    {
                        let repo_key = aidv_repo.to_string_lossy().to_string();
                        crate::aidv_telegram::aidv_control_reply(
                            &config,
                            &data_dir,
                            &owner,
                            &chat_key,
                            &repo_key,
                            &action,
                        )
                    } else {
                        let store_dir = data_dir.join("aidv");
                        match crate::aidv_telegram::parse_aidv_flow(&args) {
                            Some(crate::aidv_telegram::AidvFlowAction::Answer {
                                mission_id,
                                question_id,
                                answer,
                            }) => {
                                aidv_answer_reply(
                                    data_dir.clone(),
                                    aidv_repo.clone(),
                                    mission_id,
                                    question_id,
                                    answer,
                                )
                                .await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Go {
                                mission_id,
                                request,
                            }) => {
                                aidv_go_reply(
                                    data_dir.clone(),
                                    aidv_repo.clone(),
                                    aidv_itemize_runner.clone(),
                                    mission_id,
                                    request,
                                )
                                .await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Draft {
                                mission_id,
                                request,
                            }) => {
                                aidv_draft_reply(
                                    data_dir.clone(),
                                    aidv_repo.clone(),
                                    aidv_worktrees.clone(),
                                    aidv_gate_runner.clone(),
                                    mission_id,
                                    request,
                                )
                                .await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Confirm {
                                mission_id,
                                request,
                            }) => {
                                aidv_confirm_reply(
                                    data_dir.clone(),
                                    aidv_repo.clone(),
                                    aidv_worktrees.clone(),
                                    aidv_gate_runner.clone(),
                                    mission_id,
                                    request,
                                )
                                .await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Reject {
                                mission_id,
                                reason,
                            }) => {
                                aidv_reject_reply(data_dir.clone(), mission_id, reason).await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Run { mission_id }) => {
                                aidv_run_reply(
                                    data_dir.clone(),
                                    aidv_repo.clone(),
                                    aidv_worktrees.clone(),
                                    aidv_do_runner.clone(),
                                    mission_id,
                                )
                                .await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Invalid) => {
                                crate::aidv_telegram::AIDV_FLOW_USAGE.to_string()
                            }
                            None => crate::aidv_telegram::aidv_text_command(&args, &store_dir),
                        }
                    };
                    ("aidv:command".to_string(), reply)
                }
                Command::Mode { args } => {
                    let repo_key = aidv_repo.to_string_lossy().to_string();
                    let reply = crate::aidv_mode::mode_reply(
                        &config,
                        &data_dir,
                        &owner,
                        &chat_key,
                        &repo_key,
                        &args,
                    );
                    ("control:mode".to_string(), reply)
                }
                Command::Feature { request } => {
                    let request = request.trim().to_string();
                    if request.is_empty() {
                        (
                            "aidv:feature".to_string(),
                            "usage: /feature <demande>".to_string(),
                        )
                    } else {
                        let repo_key = aidv_repo.to_string_lossy().to_string();
                        if crate::aidv_mode::get_mode(&data_dir, &owner, &chat_key, &repo_key)
                            != crate::aidv_mode::AidvMode::Aidv
                        {
                            (
                                "aidv:feature".to_string(),
                                crate::aidv_mode::FEATURE_MODE_REQUIRED.to_string(),
                            )
                        } else {
                            let reply = aidv_feature_reply(
                                data_dir.clone(),
                                aidv_repo.clone(),
                                owner.clone(),
                                aidv_ask_runner.clone(),
                                request,
                            )
                            .await;
                            ("aidv:feature".to_string(), reply)
                        }
                    }
                }
                Command::Update { apply } => {
                    let text = if apply {
                        let (text, updated) = tokio::task::spawn_blocking(
                            crate::update::apply_summary_for_daemon,
                        )
                        .await
                        .unwrap_or_else(|error| {
                            (
                                format!("update failed: {error} (system not modified)"),
                                false,
                            )
                        });
                        if updated {
                            crate::update::schedule_restart_after_reply();
                        }
                        text
                    } else {
                        tokio::task::spawn_blocking(crate::update::check_summary_for_chat)
                            .await
                            .unwrap_or_else(|error| {
                                format!("update check failed: {error} (system not modified)")
                            })
                    };
                    ("control:update".to_string(), text)
                }
                Command::ToolsList => ("control:tools".to_string(), broker.tools_report(None)),
                Command::ToolsShow { name } => {
                    ("control:tools".to_string(), broker.tools_report(Some(&name)))
                }
                Command::Help => (
                    "control:help".to_string(),
                    pico_gateway::command_help_text(&CommandFeatures::default(), None),
                ),
                Command::HelpTopic(topic) => (
                    "control:help".to_string(),
                    pico_gateway::command_help_text(&CommandFeatures::default(), Some(&topic)),
                ),
                Command::Start => (
                    "control:start".to_string(),
                    format!(
                        "PicoChili {} ready. Send a message to start a turn, or /help for commands.",
                        env!("CARGO_PKG_VERSION")
                    ),
                ),
                Command::Version => (
                    "control:version".to_string(),
                    format!("PicoChili version {}", env!("CARGO_PKG_VERSION")),
                ),
                Command::Model { arg } => {
                    let reply = match controls.lock() {
                        Ok(mut guard) => handle_model_command(
                            &config,
                            &mut guard,
                            &current,
                            arg.as_deref(),
                        ),
                        Err(_) => "error: session controls are unavailable".to_string(),
                    };
                    ("control:model".to_string(), reply)
                }
                Command::Think { arg } => {
                    let reply = match controls.lock() {
                        Ok(mut guard) => handle_think_command(
                            &config,
                            &mut guard,
                            &current,
                            arg.as_deref(),
                        ),
                        Err(_) => "error: session controls are unavailable".to_string(),
                    };
                    ("control:think".to_string(), reply)
                }
                Command::Usage { arg } => {
                    let reply = match controls.lock() {
                        Ok(guard) => handle_usage_command(
                            &guard,
                            &current,
                            arg.as_deref(),
                            now_unix() / 86_400,
                        ),
                        Err(_) => "error: session controls are unavailable".to_string(),
                    };
                    ("control:usage".to_string(), reply)
                }
                Command::Queue(action) => {
                    let reply = match queue.lock() {
                        Ok(mut guard) => match action {
                            QueueCommand::List => {
                                let items = guard.list();
                                if items.is_empty() {
                                    format!(
                                        "queue is empty (0/{} pending; /queue add <text>)",
                                        guard.capacity()
                                    )
                                } else {
                                    let mut out = format!(
                                        "queue ({}/{} pending, FIFO):",
                                        items.len(),
                                        guard.capacity()
                                    );
                                    for item in items {
                                        out.push_str(&format!(
                                            "\n#{} [{}] {}",
                                            item.id,
                                            item.session,
                                            preview_text(&item.text, 80)
                                        ));
                                    }
                                    out
                                }
                            }
                            QueueCommand::Add(text) => match guard.enqueue(&text, &current) {
                                Ok(id) => {
                                    let position = guard.position(id).unwrap_or(guard.len());
                                    queue_notify.notify_one();
                                    format!(
                                        "queued as #{} at position {}/{} pending",
                                        id,
                                        position,
                                        guard.capacity()
                                    )
                                }
                                Err(QueueError::Full { depth, capacity }) => format!(
                                    "queue is full ({depth}/{capacity} pending); prompt rejected"
                                ),
                                Err(QueueError::EmptyText) => "error: empty prompt".to_string(),
                                Err(QueueError::TooLong { bytes, max }) => format!(
                                    "error: prompt is {bytes} bytes, exceeds the {max}-byte queue limit"
                                ),
                                Err(QueueError::NotFound(_)) => {
                                    "error: queued prompt not found".to_string()
                                }
                            },
                            QueueCommand::Edit { id, text } => match guard.edit(id, &text) {
                                Ok(()) => format!("queue entry #{id} updated (pending only)"),
                                Err(QueueError::NotFound(_)) => format!(
                                    "error: queued prompt #{id} not found (in-flight and finished prompts cannot be edited)"
                                ),
                                Err(QueueError::EmptyText) => "error: empty prompt".to_string(),
                                Err(QueueError::TooLong { bytes, max }) => format!(
                                    "error: prompt is {bytes} bytes, exceeds the {max}-byte queue limit"
                                ),
                                Err(QueueError::Full { depth, capacity }) => {
                                    format!("queue is full ({depth}/{capacity} pending)")
                                }
                            },
                            QueueCommand::Remove(id) => match guard.remove(id) {
                                Ok(item) => format!(
                                    "removed queue entry #{}: {}",
                                    item.id,
                                    preview_text(&item.text, 80)
                                ),
                                Err(QueueError::NotFound(_)) => format!(
                                    "error: queued prompt #{id} not found (in-flight prompts cannot be removed; use /stop)"
                                ),
                                Err(_) => "error: could not remove queue entry".to_string(),
                            },
                            QueueCommand::Clear => {
                                let removed = guard.clear();
                                format!(
                                    "cleared {removed} queued prompt(s); the in-flight turn is not cancelled (use /stop)"
                                )
                            }
                            QueueCommand::Invalid => {
                                "usage: /queue list|add <text>|edit <id> <text>|rm <id>|clear"
                                    .to_string()
                            }
                        },
                        Err(_) => "error: prompt queue is unavailable".to_string(),
                    };
                    ("control:queue".to_string(), reply)
                }
                Command::Steer { message } => {
                    let reply = match message.map(|m| m.trim().to_string()) {
                        None => "usage: /steer <message>".to_string(),
                        Some(text) if text.is_empty() => "usage: /steer <message>".to_string(),
                        Some(text) if text.len() > MAX_STEERING_BYTES => format!(
                            "error: steering message is {} bytes, exceeds the {MAX_STEERING_BYTES}-byte limit",
                            text.len()
                        ),
                        Some(text) => match active_steer.lock() {
                            Ok(guard) => match guard.as_ref() {
                                Some(buffer) => match buffer.lock() {
                                    Ok(mut pending) => {
                                        if pending.len() >= MAX_STEERING_MESSAGES {
                                            format!(
                                                "steering buffer full ({MAX_STEERING_MESSAGES} pending); existing steering kept"
                                            )
                                        } else {
                                            pending.push(text);
                                            "steering queued for the next safe tool/model boundary"
                                                .to_string()
                                        }
                                    }
                                    Err(_) => "error: steering buffer is unavailable".to_string(),
                                },
                                None => {
                                    "no active turn to steer; send it as a normal message".to_string()
                                }
                            },
                            Err(_) => "error: steering state is unavailable".to_string(),
                        },
                    };
                    ("control:steer".to_string(), reply)
                }
                Command::Sessions { arg } => (
                    "control:sessions".to_string(),
                    sessions_command_reply(&config, &paths, arg.as_deref()),
                ),
                Command::Rename { name } => (
                    "control:rename".to_string(),
                    rename_command_reply(&paths, &current, name.as_deref()),
                ),
                Command::Retry => {
                    let (incident, reply) = match crate::sessions::last_user_prompt(
                        &config, &paths, &current,
                    ) {
                        Ok(Some(prompt)) => {
                            let request = TurnRequest {
                                prompt,
                                session: Some(current.clone()),
                                notify: TurnNotify::TelegramOutbox {
                                    chat_id,
                                    voice_reply: false,
                                },
                                scheduled: false,
                                schedule_id: None,
                                budget_tokens: 0,
                                retry: true,
                                attachments: None,
                            };
                            match turn_tx.try_send(request) {
                                Ok(()) => (
                                    "control:retry",
                                    "retrying the last prompt (read-only: side-effecting tools are disabled to avoid duplicate actions)".to_string(),
                                ),
                                Err(TrySendError::Full(_)) => (
                                    "control:busy",
                                    "PicoChili is busy: the turn queue is full; retry not started"
                                        .to_string(),
                                ),
                                Err(TrySendError::Closed(_)) => (
                                    "control:error",
                                    "error: turn worker is unavailable".to_string(),
                                ),
                            }
                        }
                        Ok(None) => (
                            "control:retry",
                            format!("no previous prompt to retry in session {current}"),
                        ),
                        Err(err) => ("control:retry", format!("error: retry lookup failed: {err}")),
                    };
                    (incident.to_string(), reply)
                }
                Command::Undo => (
                    "control:undo".to_string(),
                    undo_command_reply(&config, &paths, &current),
                ),
                Command::Compact => {
                    let text = match crate::run::compact_session(
                        &compact_config,
                        &compact_paths,
                        &current,
                    ) {
                        Ok(lines) => lines.join("\n"),
                        Err(err) => format!("compact failed: {}", err.message),
                    };
                    ("control:compact".to_string(), text)
                }
                Command::Memory { args } => {
                    let text = match crate::memory_cli::handle_command(
                        &compact_config,
                        &compact_paths,
                        &owner,
                        &args,
                    ) {
                        Ok(lines) => lines.join("\n"),
                        Err(err) => format!("memory failed: {err}"),
                    };
                    ("control:memory".to_string(), text)
                }
                Command::Skills { args } => {
                    let text = match crate::skills_cli::handle_command(
                        &compact_config,
                        &compact_paths,
                        &args,
                    ) {
                        Ok(lines) => lines.join("\n"),
                        Err(err) => format!("skills failed: {err}"),
                    };
                    ("control:skills".to_string(), text)
                }
                Command::Voice { arg } => {
                    let current_mode = voice_prefs
                        .lock()
                        .map(|p| p.get(&current))
                        .unwrap_or_default();
                    match arg.as_deref() {
                        None => (
                            "control:voice".to_string(),
                            format!(
                                "voice mode: {} (session {current}); use /voice on|off|auto",
                                current_mode.as_str()
                            ),
                        ),
                        Some(value) => match VoiceMode::parse(value) {
                            Some(mode) => {
                                let saved = voice_prefs
                                    .lock()
                                    .map_err(|_| "voice preference state unavailable".to_string())
                                    .and_then(|mut prefs| prefs.set(&current, mode));
                                match saved {
                                    Ok(()) => (
                                        "control:voice".to_string(),
                                        format!(
                                            "voice mode set to {} (session {current})",
                                            mode.as_str()
                                        ),
                                    ),
                                    Err(err) => ("control:voice".to_string(), format!("error: {err}")),
                                }
                            }
                            None => (
                                "control:voice".to_string(),
                                "usage: /voice on|off|auto".to_string(),
                            ),
                        },
                    }
                }
                Command::Send { path } => match path {
                    Some(rel) if !rel.trim().is_empty() => {
                        let cfg = config.clone();
                        let paths = paths.clone();
                        let outbox = outbox_tx.clone();
                        tokio::task::spawn_local(async move {
                            let reply = match crate::run::build_tool_workspace(&cfg, &paths) {
                                Ok(workspace) => crate::telegram_voice::send_outbound_file(
                                    &cfg, &workspace, chat_id, &rel,
                                )
                                .await
                                .unwrap_or_else(|err| format!("send failed: {err}")),
                                Err(err) => format!("send failed: {}", err.message),
                            };
                            let _ = enqueue_outbox(&outbox, chat_id, "control:send", reply, false)
                                .await;
                        });
                        ("control:send".to_string(), String::new())
                    }
                    _ => (
                        "control:send".to_string(),
                        "usage: /send <workspace-relative path>".to_string(),
                    ),
                },
                Command::Unknown(name) => (
                    "control:unknown".to_string(),
                    format!("unknown command /{name}; try /help"),
                ),
            };
            let _ = enqueue_outbox(&outbox_tx, chat_id, incident, reply, false).await;
            Ok(None)
        })
    }

    fn on_approve(&mut self, nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let broker = self.broker.clone();
        let outbox_tx = self.outbox_tx.clone();
        let chat_id = self.chat_id;
        let nonce = nonce.to_string();
        Box::pin(async move {
            let text = match broker.approve(broker.owner(), &nonce, now_unix()) {
                Ok(confirmation) => confirmation,
                Err(err) => format!("approval failed: {err}"),
            };
            let _ = enqueue_outbox(
                &outbox_tx,
                chat_id,
                format!("approval:{nonce}"),
                text,
                false,
            )
            .await;
            Ok(None)
        })
    }

    fn on_deny(&mut self, nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let broker = self.broker.clone();
        let outbox_tx = self.outbox_tx.clone();
        let chat_id = self.chat_id;
        let nonce = nonce.to_string();
        Box::pin(async move {
            let text = match broker.deny(broker.owner(), &nonce, now_unix()) {
                Ok(confirmation) => confirmation,
                Err(err) => format!("deny failed: {err}"),
            };
            let _ = enqueue_outbox(
                &outbox_tx,
                chat_id,
                format!("approval:{nonce}"),
                text,
                false,
            )
            .await;
            Ok(None)
        })
    }

    fn on_voice(
        &mut self,
        audio: Vec<u8>,
        filename: &str,
        mime: &str,
    ) -> BoxFuture<'_, Result<Vec<String>, String>> {
        let voice = self.voice.clone();
        let session = self.current_session();
        let mode = self
            .voice_prefs
            .lock()
            .map(|p| p.get(&session))
            .unwrap_or_default();
        let voice_replies = mode.voice_for_voice(voice.configured(), self.voice_replies);
        let turn_tx = self.turn_tx.clone();
        let outbox_tx = self.outbox_tx.clone();
        let chat_id = self.chat_id;
        let filename = filename.to_string();
        let mime = mime.to_string();
        Box::pin(async move {
            if !voice.configured() {
                let _ = enqueue_outbox(
                    &outbox_tx,
                    chat_id,
                    "voice:error",
                    "voice messages are not configured",
                    false,
                )
                .await;
                return Ok(Vec::new());
            }
            let transcript =
                match crate::telegram_voice::transcribe(&voice, &audio, &filename, &mime).await {
                    Ok(text) if !text.trim().is_empty() => text,
                    Ok(_) => {
                        let _ = enqueue_outbox(
                            &outbox_tx,
                            chat_id,
                            "voice:error",
                            "voice transcription was empty",
                            false,
                        )
                        .await;
                        return Ok(Vec::new());
                    }
                    Err(_) => {
                        let _ = enqueue_outbox(
                            &outbox_tx,
                            chat_id,
                            "voice:error",
                            "voice transcription failed",
                            false,
                        )
                        .await;
                        return Ok(Vec::new());
                    }
                };
            let request = TurnRequest {
                prompt: format!("[voice] {}", transcript.trim()),
                session: Some(session),
                notify: TurnNotify::TelegramOutbox {
                    chat_id,
                    voice_reply: voice_replies,
                },
                scheduled: false,
                schedule_id: None,
                budget_tokens: 0,
                retry: false,
                attachments: None,
            };
            queue_turn(&turn_tx, &outbox_tx, chat_id, request).await;
            Ok(Vec::new())
        })
    }

    fn on_voice_error(&mut self, _reason: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let outbox_tx = self.outbox_tx.clone();
        let chat_id = self.chat_id;
        Box::pin(async move {
            let _ = enqueue_outbox(
                &outbox_tx,
                chat_id,
                "voice:error",
                "voice message could not be processed",
                false,
            )
            .await;
            Ok(None)
        })
    }

    fn on_media(&mut self, media: MediaAttachment) -> BoxFuture<'_, Result<Vec<String>, String>> {
        let config = self.config.clone();
        let paths = self.paths.clone();
        let session = self.current_session();
        let voice_mode = self
            .voice_prefs
            .lock()
            .map(|p| p.get(&session))
            .unwrap_or_default();
        let voice_reply = voice_mode.voice_for_text(config.voice.configured());
        let turn_tx = self.turn_tx.clone();
        let outbox_tx = self.outbox_tx.clone();
        let chat_id = self.chat_id;
        Box::pin(async move {
            let now = now_unix();
            // Reserve a queue slot BEFORE persisting anything: an attachment
            // or inbox copy for a turn that cannot be queued must not consume
            // the bounded attachment quota. The permit is consumed by `send`.
            let permit = match turn_tx.try_reserve() {
                Ok(permit) => permit,
                Err(TrySendError::Full(_)) => {
                    let _ = enqueue_outbox(
                        &outbox_tx,
                        chat_id,
                        "control:busy",
                        "PicoChili is busy: the turn queue is full. Health checks continue.",
                        false,
                    )
                    .await;
                    return Ok(Vec::new());
                }
                Err(TrySendError::Closed(_)) => {
                    let _ = enqueue_outbox(
                        &outbox_tx,
                        chat_id,
                        "control:error",
                        "error: turn worker is unavailable",
                        false,
                    )
                    .await;
                    return Ok(Vec::new());
                }
            };
            let stored = crate::telegram_media::store_inbound_attachment(
                &paths,
                &media.bytes,
                &media.mime,
                &media.filename,
                now,
            );
            let meta = match stored {
                Ok(meta) => meta,
                Err(err) => {
                    let _ = enqueue_outbox(
                        &outbox_tx,
                        chat_id,
                        "media:error",
                        format!("media refused: {err}"),
                        false,
                    )
                    .await;
                    return Ok(Vec::new());
                }
            };
            match media.kind {
                MediaKind::Photo => {
                    if !config.provider_supports_vision() {
                        let _ = enqueue_outbox(
                            &outbox_tx,
                            chat_id,
                            "media:unsupported",
                            format!(
                                "image received and stored as attachment {} but the configured model does not support image input; not forwarded",
                                &meta.id[..16]
                            ),
                            false,
                        )
                        .await;
                        return Ok(Vec::new());
                    }
                    let prompt = media_prompt(
                        "[image]",
                        media.caption.as_deref(),
                        media.reply_to_text.as_deref(),
                    );
                    let attachment = crate::telegram_media::wire_attachment(&meta, &media.bytes);
                    let content =
                        crate::attachments_cli::build_user_content(&prompt, &[attachment]);
                    let request = TurnRequest {
                        prompt: prompt.clone(),
                        session: Some(session),
                        notify: TurnNotify::TelegramOutbox {
                            chat_id,
                            voice_reply,
                        },
                        retry: false,
                        attachments: content,
                        scheduled: false,
                        schedule_id: None,
                        budget_tokens: 0,
                    };
                    permit.send(request);
                }
                MediaKind::Document => {
                    let rel = match crate::telegram_media::write_workspace_inbox(
                        &config,
                        &meta.id,
                        &media.filename,
                        &media.bytes,
                    ) {
                        Ok(rel) => rel,
                        Err(err) => {
                            let _ = enqueue_outbox(
                                &outbox_tx,
                                chat_id,
                                "media:error",
                                format!("document could not be saved: {err}"),
                                false,
                            )
                            .await;
                            return Ok(Vec::new());
                        }
                    };
                    let mut prompt = format!("[document] {} saved at {rel}", media.filename);
                    if let Some(caption) = media
                        .caption
                        .as_deref()
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                    {
                        prompt.push('\n');
                        prompt.push_str(caption);
                    }
                    if let Some(reply) = media.reply_to_text.as_deref() {
                        prompt.push_str("\n[reply to] ");
                        prompt.push_str(reply);
                    }
                    let request = TurnRequest {
                        prompt: prompt.clone(),
                        session: Some(session),
                        notify: TurnNotify::TelegramOutbox {
                            chat_id,
                            voice_reply,
                        },
                        retry: false,
                        attachments: None,
                        scheduled: false,
                        schedule_id: None,
                        budget_tokens: 0,
                    };
                    permit.send(request);
                }
            }
            Ok(Vec::new())
        })
    }

    fn on_media_error(&mut self, reason: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let outbox_tx = self.outbox_tx.clone();
        let chat_id = self.chat_id;
        let reason = reason.to_string();
        Box::pin(async move {
            let _ = enqueue_outbox(
                &outbox_tx,
                chat_id,
                "media:error",
                format!("media message could not be processed: {reason}"),
                false,
            )
            .await;
            Ok(None)
        })
    }

    fn on_callback(
        &mut self,
        query: CallbackQuery,
    ) -> BoxFuture<'_, Result<CallbackResponse, String>> {
        let broker = self.broker.clone();
        let clarifications = self.clarifications.clone();
        let outbox_tx = self.outbox_tx.clone();
        let owner = broker.owner().to_string();
        let session = self.current_session();
        let chat_id = self.chat_id;
        let now = now_unix();
        Box::pin(async move {
            let outcome = match parse_callback_data(&query.data) {
                CallbackData::Approve { id } => broker
                    .resolve_callback_checked(&owner, chat_id, &session, &id, now, Some(true))
                    .map(|text| ("approval processed", text)),
                CallbackData::Deny { id } => broker
                    .resolve_callback_checked(&owner, chat_id, &session, &id, now, Some(false))
                    .map(|text| ("approval processed", text)),
                CallbackData::Clarification { id, .. } => clarifications
                    .resolve_callback(&owner, chat_id, &session, &id, now)
                    .map(|text| ("clarification answered", text)),
                CallbackData::Invalid => Err("invalid action".to_string()),
            };
            match outcome {
                Ok((status, detail)) => {
                    let _ = enqueue_outbox(&outbox_tx, chat_id, "callback:approval", detail, false)
                        .await;
                    Ok(CallbackResponse {
                        ack_text: Some(status.to_string()),
                        show_alert: false,
                        edit_message: Some(status.to_string()),
                        reply: None,
                    })
                }
                Err(err) => Ok(CallbackResponse::alert(format!(
                    "action failed: {}",
                    pico_gateway::truncate_utf16(&err, 160)
                ))),
            }
        })
    }
}

/// Command/turn/approval handler shared by generic chat channels. Unlike the
/// Telegram handler, replies are returned to `ChatService` (sent on the
/// originating channel) rather than queued through Telegram's outbox.
struct DaemonChatHandler {
    turn_tx: mpsc::Sender<TurnRequest>,
    session: Arc<Mutex<String>>,
    active_cancel: Arc<Mutex<Option<CancelToken>>>,
    status: Arc<Mutex<StatusSnapshot>>,
    broker: Arc<ApprovalBroker>,
    channel_name: String,
    reply_timeout_secs: u64,
    agents: Option<Arc<crate::agent_runs::AgentRunManager>>,
    owner: String,
    config: Config,
    controls: Arc<Mutex<SessionControls>>,
    paths: RuntimePaths,
}

impl DaemonChatHandler {
    fn current_session(&self) -> String {
        self.session
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| self.channel_name.clone())
    }

    fn status_summary(&self) -> String {
        let Ok(snapshot) = self.status.lock() else {
            return "PicoChili status unavailable".to_string();
        };
        format!(
            "PicoChili state={} model_turns={} telegram={} hosts={} active_turn={} queued={}/{}",
            if snapshot.running {
                "running"
            } else {
                "stopped"
            },
            if snapshot.model_turns_enabled {
                "enabled"
            } else {
                "disabled"
            },
            if snapshot.telegram_configured {
                "configured"
            } else {
                "disabled"
            },
            snapshot.hosts.join(","),
            snapshot.active_turn,
            snapshot.queued_turns,
            snapshot.queue_depth
        )
    }
}

impl ChatHandler for DaemonChatHandler {
    fn on_text(&mut self, text: &str) -> BoxFuture<'_, Result<Vec<String>, String>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let request = TurnRequest {
            prompt: text.to_string(),
            session: Some(self.current_session()),
            notify: TurnNotify::ChatReply { reply: reply_tx },
            scheduled: false,
            schedule_id: None,
            budget_tokens: 0,
            retry: false,
            attachments: None,
        };
        let turn_tx = self.turn_tx.clone();
        let timeout = Duration::from_secs(self.reply_timeout_secs.max(1));
        // Clés identiques au bras `Command::Mode` du handler chat : la session
        // courante sert de clé de conversation.
        let chat_key = self.current_session();
        let owner = self.owner.clone();
        let data_dir = self.config.data_dir.clone();
        let repo_key = aidv_repo_root(&self.config).to_string_lossy().to_string();
        let aidv_mode = crate::aidv_mode::get_mode(&data_dir, &owner, &chat_key, &repo_key);
        let aidv_config = self.config.clone();
        let aidv_paths = self.paths.clone();
        let aidv_text = text.to_string();
        Box::pin(async move {
            // Mode AIDV : le texte libre alimente la conversation naturelle
            // au lieu de lancer un tour direct.
            if aidv_should_intercept_text(aidv_mode) {
                let reply = aidv_chat_reply(
                    aidv_config,
                    aidv_paths,
                    data_dir,
                    owner,
                    chat_key,
                    aidv_text,
                )
                .await;
                return Ok(vec![reply]);
            }
            match turn_tx.try_send(request) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    return Ok(vec![
                        "PicoChili is busy: the turn queue is full. Health checks continue."
                            .to_string(),
                    ]);
                }
                Err(TrySendError::Closed(_)) => {
                    return Ok(vec!["error: turn worker is unavailable".to_string()]);
                }
            }
            match tokio::time::timeout(timeout, reply_rx).await {
                Ok(Ok(text)) => Ok(vec![text]),
                Ok(Err(_)) => Ok(vec!["error: turn worker dropped the reply".to_string()]),
                Err(_) => Ok(vec![
                    "error: timed out waiting for the model turn".to_string()
                ]),
            }
        })
    }

    fn on_command(&mut self, command: Command) -> BoxFuture<'_, Result<Option<String>, String>> {
        let session_handle = self.session.clone();
        let cancel_handle = self.active_cancel.clone();
        let summary = self.status_summary();
        let current = self.current_session();
        let channel_name = self.channel_name.clone();
        // Pour les canaux génériques, l'identifiant de conversation est la
        // session courante (initialisée au nom du canal, changée par /new).
        let chat_key = current.clone();
        let agents = self.agents.clone();
        let owner = self.owner.clone();
        let cron_config = self.config.clone();
        let cron_paths = self.paths.clone();
        let cron_turn_tx = self.turn_tx.clone();
        let compact_config = self.config.clone();
        let compact_paths = self.paths.clone();
        let broker = self.broker.clone();
        let config = self.config.clone();
        let controls = self.controls.clone();
        let paths = self.paths.clone();
        Box::pin(async move {
            let reply = match command {
                Command::Status => format!(
                    "{summary}\n{}",
                    crate::monitoring::status_brief_scoped(&config.data_dir, &current, &owner)
                ),
                Command::Agents(cmd) => match &agents {
                    Some(manager) => crate::agent_runs::handle_agents_command_text(
                        manager, &owner, &current, &cmd,
                    ),
                    None => "agents registry is unavailable".to_string(),
                },
                Command::Cancel => {
                    let cancelled = match cancel_handle.lock() {
                        Ok(guard) => {
                            if let Some(token) = guard.as_ref() {
                                token.cancel();
                                true
                            } else {
                                false
                            }
                        }
                        Err(_) => false,
                    };
                    if cancelled {
                        "cancel requested for the active turn".to_string()
                    } else {
                        "no active model turn to cancel".to_string()
                    }
                }
                Command::New => {
                    let fresh = generate_session_id(&channel_name);
                    if let Ok(mut guard) = session_handle.lock() {
                        *guard = fresh.clone();
                    }
                    format!("new session: {fresh}")
                }
                Command::Reset => {
                    let fresh = generate_session_id(&channel_name);
                    if let Ok(mut guard) = session_handle.lock() {
                        *guard = fresh.clone();
                    }
                    format!("reset session: {fresh}")
                }
                Command::Resume { session } => match session {
                    Some(id) => match resume_reference_reply(&config, &paths, &id) {
                        Ok(id) => {
                            if let Ok(mut guard) = session_handle.lock() {
                                *guard = id.clone();
                            }
                            format!("resumed session: {id}")
                        }
                        Err(message) => format!("error: {message}"),
                    },
                    None => format!("current session: {current}"),
                },
                Command::Cron { args } => {
                    match run_cron_command(&cron_config, &cron_paths, &args, &cron_turn_tx).await {
                        Ok(lines) => lines.join("\n"),
                        Err(message) => message,
                    }
                }
                Command::Tasks { args } => {
                    match run_tasks_command(&cron_config, &cron_paths, &args, &cron_turn_tx).await {
                        Ok(lines) => lines.join("\n"),
                        Err(message) => message,
                    }
                }
                Command::Aidv { args } => {
                    let reply = if let Some(action) =
                        crate::aidv_telegram::parse_aidv_control(&args)
                    {
                        let repo_key = aidv_repo_root(&config).to_string_lossy().to_string();
                        crate::aidv_telegram::aidv_control_reply(
                            &config,
                            &config.data_dir,
                            &owner,
                            &chat_key,
                            &repo_key,
                            &action,
                        )
                    } else {
                        let store_dir = config.data_dir.join("aidv");
                        match crate::aidv_telegram::parse_aidv_flow(&args) {
                            Some(crate::aidv_telegram::AidvFlowAction::Answer {
                                mission_id,
                                question_id,
                                answer,
                            }) => {
                                aidv_answer_reply(
                                    config.data_dir.clone(),
                                    aidv_repo_root(&config),
                                    mission_id,
                                    question_id,
                                    answer,
                                )
                                .await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Go {
                                mission_id,
                                request,
                            }) => {
                                let phase_config = crate::aidv_mode::apply_phase_model(
                                    &config,
                                    crate::aidv_mode::AidvPhase::Itemize,
                                );
                                let runner: Arc<dyn ReadOnlyTurnRunner> =
                                    Arc::new(DaemonTurnRunner::new(&phase_config, &paths, "aidv", 120));
                                aidv_go_reply(
                                    config.data_dir.clone(),
                                    aidv_repo_root(&config),
                                    runner,
                                    mission_id,
                                    request,
                                )
                                .await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Draft {
                                mission_id,
                                request,
                            }) => {
                                let phase_config = crate::aidv_mode::apply_phase_model(
                                    &config,
                                    crate::aidv_mode::AidvPhase::Itemize,
                                );
                                let runner: Arc<dyn ReadOnlyTurnRunner> =
                                    Arc::new(DaemonTurnRunner::new(&phase_config, &paths, "aidv", 300));
                                aidv_draft_reply(
                                    config.data_dir.clone(),
                                    aidv_repo_root(&config),
                                    aidv_worktree_root(&config, &config.data_dir),
                                    runner,
                                    mission_id,
                                    request,
                                )
                                .await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Confirm {
                                mission_id,
                                request,
                            }) => {
                                let phase_config = crate::aidv_mode::apply_phase_model(
                                    &config,
                                    crate::aidv_mode::AidvPhase::Itemize,
                                );
                                let runner: Arc<dyn ReadOnlyTurnRunner> =
                                    Arc::new(DaemonTurnRunner::new(&phase_config, &paths, "aidv", 300));
                                aidv_confirm_reply(
                                    config.data_dir.clone(),
                                    aidv_repo_root(&config),
                                    aidv_worktree_root(&config, &config.data_dir),
                                    runner,
                                    mission_id,
                                    request,
                                )
                                .await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Reject {
                                mission_id,
                                reason,
                            }) => {
                                aidv_reject_reply(config.data_dir.clone(), mission_id, reason).await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Run { mission_id }) => {
                                let phase_config = crate::aidv_mode::apply_phase_model(
                                    &config,
                                    crate::aidv_mode::AidvPhase::Do,
                                );
                                let runner: Arc<dyn ReadOnlyTurnRunner> =
                                    Arc::new(DaemonTurnRunner::new(&phase_config, &paths, "aidv", 300));
                                aidv_run_reply(
                                    config.data_dir.clone(),
                                    aidv_repo_root(&config),
                                    aidv_worktree_root(&config, &config.data_dir),
                                    runner,
                                    mission_id,
                                )
                                .await
                            }
                            Some(crate::aidv_telegram::AidvFlowAction::Invalid) => {
                                crate::aidv_telegram::AIDV_FLOW_USAGE.to_string()
                            }
                            None => {
                                crate::aidv_telegram::aidv_text_command(&args, &store_dir)
                            }
                        }
                    };
                    reply
                }
                Command::Mode { args } => {
                    let repo_root = aidv_repo_root(&config);
                    let repo_key = repo_root.to_string_lossy().to_string();
                    crate::aidv_mode::mode_reply(
                        &config,
                        &config.data_dir,
                        &owner,
                        &chat_key,
                        &repo_key,
                        &args,
                    )
                }
                Command::Feature { request } => {
                    let request = request.trim().to_string();
                    if request.is_empty() {
                        "usage: /feature <demande>".to_string()
                    } else {
                        let repo_root = aidv_repo_root(&config);
                        let repo_key = repo_root.to_string_lossy().to_string();
                        if crate::aidv_mode::get_mode(
                            &config.data_dir,
                            &owner,
                            &chat_key,
                            &repo_key,
                        ) != crate::aidv_mode::AidvMode::Aidv
                        {
                            crate::aidv_mode::FEATURE_MODE_REQUIRED.to_string()
                        } else {
                            let phase_config = crate::aidv_mode::apply_phase_model(
                                &config,
                                crate::aidv_mode::AidvPhase::Ask,
                            );
                            let runner: Arc<dyn ReadOnlyTurnRunner> = Arc::new(
                                DaemonTurnRunner::new(&phase_config, &paths, "aidv", 120),
                            );
                            aidv_feature_reply(
                                config.data_dir.clone(),
                                repo_root,
                                owner.clone(),
                                runner,
                                request,
                            )
                            .await
                        }
                    }
                }
                Command::Update { apply } => {
                    if apply {
                        let (text, updated) = tokio::task::spawn_blocking(
                            crate::update::apply_summary_for_daemon,
                        )
                        .await
                        .unwrap_or_else(|error| {
                            (
                                format!("update failed: {error} (system not modified)"),
                                false,
                            )
                        });
                        if updated {
                            crate::update::schedule_restart_after_reply();
                        }
                        text
                    } else {
                        tokio::task::spawn_blocking(crate::update::check_summary_for_chat)
                            .await
                            .unwrap_or_else(|error| {
                                format!("update check failed: {error} (system not modified)")
                            })
                    }
                }
                Command::ToolsList => broker.tools_report(None),
                Command::ToolsShow { name } => broker.tools_report(Some(&name)),
                Command::Help => pico_gateway::command_help_text(&CommandFeatures::default(), None),
                Command::HelpTopic(topic) => {
                    pico_gateway::command_help_text(&CommandFeatures::default(), Some(&topic))
                }
                Command::Verbose { .. } => {
                    "progress verbosity is configured per Telegram chat".to_string()
                }
                Command::Streaming { .. } => {
                    "streaming progress is configured per Telegram chat".to_string()
                }
                Command::Background { .. }
                | Command::Btw { .. }
                | Command::Task { .. }
                | Command::Goal { .. } => {
                    "background tasks, side questions and goals are available in the Telegram private chat".to_string()
                }
                Command::Compact => {
                    match crate::run::compact_session(&compact_config, &compact_paths, &current) {
                        Ok(lines) => lines.join("\n"),
                        Err(err) => format!("compact failed: {}", err.message),
                    }
                }
                Command::Memory { args } => match crate::memory_cli::handle_command(
                    &compact_config,
                    &compact_paths,
                    &owner,
                    &args,
                ) {
                    Ok(lines) => lines.join("\n"),
                    Err(err) => format!("memory failed: {err}"),
                },
                Command::Skills { args } => match crate::skills_cli::handle_command(
                    &compact_config,
                    &compact_paths,
                    &args,
                ) {
                    Ok(lines) => lines.join("\n"),
                    Err(err) => format!("skills failed: {err}"),
                },
                Command::Start => format!(
                    "PicoChili {} ready. Send a message to start a turn, or /help for commands.",
                    env!("CARGO_PKG_VERSION")
                ),
                Command::Version => format!("PicoChili version {}", env!("CARGO_PKG_VERSION")),
                Command::Model { arg } => match controls.lock() {
                    Ok(mut guard) => {
                        handle_model_command(&config, &mut guard, &current, arg.as_deref())
                    }
                    Err(_) => "error: session controls are unavailable".to_string(),
                },
                Command::Think { arg } => match controls.lock() {
                    Ok(mut guard) => {
                        handle_think_command(&config, &mut guard, &current, arg.as_deref())
                    }
                    Err(_) => "error: session controls are unavailable".to_string(),
                },
                Command::Usage { arg } => match controls.lock() {
                    Ok(guard) => {
                        handle_usage_command(&guard, &current, arg.as_deref(), now_unix() / 86_400)
                    }
                    Err(_) => "error: session controls are unavailable".to_string(),
                },
                Command::Queue(_) => {
                    "queue management is only available on the Telegram channel".to_string()
                }
                Command::Steer { .. } => {
                    "mid-turn steering is only available on the Telegram channel".to_string()
                }
                Command::Sessions { arg } => {
                    sessions_command_reply(&config, &paths, arg.as_deref())
                }
                Command::Rename { name } => rename_command_reply(&paths, &current, name.as_deref()),
                Command::Retry => "retry is only available on the Telegram channel".to_string(),
                Command::Undo => undo_command_reply(&config, &paths, &current),
                Command::Voice { .. } => {
                    "voice preferences are managed from Telegram: /voice on|off|auto".to_string()
                }
                Command::Send { .. } => {
                    "file sending is only available on Telegram: /send <path>".to_string()
                }
                Command::Unknown(name) => format!("unknown command /{name}; try /help"),
            };
            Ok(Some(reply))
        })
    }

    fn on_approve(&mut self, nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let broker = self.broker.clone();
        let nonce = nonce.to_string();
        Box::pin(async move {
            let text = match broker.approve(broker.owner(), &nonce, now_unix()) {
                Ok(confirmation) => confirmation,
                Err(err) => format!("approval failed: {err}"),
            };
            Ok(Some(text))
        })
    }

    fn on_deny(&mut self, nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let broker = self.broker.clone();
        let nonce = nonce.to_string();
        Box::pin(async move {
            let text = match broker.deny(broker.owner(), &nonce, now_unix()) {
                Ok(confirmation) => confirmation,
                Err(err) => format!("deny failed: {err}"),
            };
            Ok(Some(text))
        })
    }
}

async fn sleep_or_stop(secs: u64, stop: &mut StopToken) {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(secs.max(1))) => {}
        _ = stop.stopped() => {}
    }
}

struct TelegramTaskArgs {
    config: Config,
    bot: Bot,
    paths: RuntimePaths,
    turn_tx: mpsc::Sender<TurnRequest>,
    outbox_tx: mpsc::Sender<OutboxCommand>,
    background_tx: mpsc::Sender<String>,
    background_cancels: Arc<Mutex<BTreeMap<String, CancelToken>>>,
    goal_tx: mpsc::Sender<String>,
    session: Arc<Mutex<String>>,
    active_cancel: Arc<Mutex<Option<CancelToken>>>,
    status: Arc<Mutex<StatusSnapshot>>,
    broker: Arc<ApprovalBroker>,
    progress_settings: Arc<Mutex<ProgressSettings>>,
    controls: Arc<Mutex<SessionControls>>,
    queue: Arc<Mutex<PromptQueue>>,
    queue_notify: Arc<tokio::sync::Notify>,
    active_steer: Arc<Mutex<Option<SteeringBuffer>>>,
    clarifications: Arc<ClarificationBroker>,
    voice_prefs: Arc<Mutex<VoicePrefs>>,
    stop: StopToken,
    agents: Arc<crate::agent_runs::AgentRunManager>,
}

async fn run_telegram_task(args: TelegramTaskArgs) {
    let TelegramTaskArgs {
        config,
        bot,
        paths,
        turn_tx,
        outbox_tx,
        background_tx,
        background_cancels,
        goal_tx,
        session,
        active_cancel,
        status,
        broker,
        progress_settings,
        controls,
        queue,
        queue_notify,
        active_steer,
        clarifications,
        voice_prefs,
        stop,
        agents,
    } = args;
    let mut stop = stop;
    let clock: Arc<dyn Clock + Send + Sync> = Arc::new(SystemClock);
    let mut service =
        TelegramService::new(config.telegram.owner_id, config.telegram.chat_id, clock)
            .with_poll_timeout(25)
            .with_backoff(1, 5);
    let media = match crate::telegram_voice::TelegramMedia::from_config(&config) {
        Ok(media) => media,
        Err(err) => {
            status_update(&status, |s| {
                s.last_error = Some(format!("telegram media transport: {err}"))
            });
            return;
        }
    };
    let api = BotApi { bot, media };
    let dedupe_path = paths.telegram_state_path.clone();
    let mut dedupe = match FileDedupe::open(dedupe_path) {
        Ok(dedupe) => dedupe,
        Err(err) => {
            status_update(&status, |s| s.last_error = Some(err));
            return;
        }
    };
    let mut handler = DaemonTelegramHandler {
        config: config.clone(),
        paths: paths.clone(),
        turn_tx,
        outbox_tx,
        background_tx,
        background_cancels,
        goal_tx,
        btw_runner: None,
        chat_id: config.telegram.chat_id,
        session,
        active_cancel,
        status: status.clone(),
        broker,
        clarifications,
        voice: config.voice.clone(),
        voice_replies: config.channels.telegram.voice_replies,
        progress_settings,
        agents: Some(agents),
        owner: config.telegram.owner_id.to_string(),
        controls,
        queue,
        queue_notify,
        active_steer,
        voice_prefs,
    };
    // TelegramService requires an outbox reference. All replies are forwarded
    // to the shared outbox actor, so this per-service file stays empty.
    let scratch_path = paths.data_dir.join(".telegram-scratch.jsonl");
    let mut scratch = match DurableOutbox::open(&scratch_path) {
        Ok(outbox) => outbox,
        Err(err) => {
            status_update(&status, |s| {
                s.last_error = Some(format!("telegram scratch outbox: {err:?}"))
            });
            return;
        }
    };
    status_update(&status, |s| s.telegram_polling = true);
    // Publish the bot command menu from the typed registry (best effort;
    // polling works without it).
    let menu = pico_gateway::command_menu_entries(&CommandFeatures::default());
    if let Err(err) = api.set_my_commands(menu).await {
        eprintln!("telegram setMyCommands failed: {err}");
    }
    loop {
        if stop.is_stopped() {
            break;
        }
        match service
            .poll_once(&api, &mut dedupe, &mut handler, &mut scratch)
            .await
        {
            Ok(report) => {
                if report.statuses.is_empty() {
                    sleep_or_stop(1, &mut stop).await;
                }
            }
            Err(err) => {
                if stop.is_stopped() {
                    break;
                }
                let delay = parse_retry_after(&err).unwrap_or(5).min(60);
                sleep_or_stop(delay, &mut stop).await;
            }
        }
    }
    status_update(&status, |s| s.telegram_polling = false);
}

async fn process_outbox_command(
    outbox: &mut DurableOutbox,
    command: OutboxCommand,
) -> Result<(), String> {
    let OutboxCommand::Enqueue {
        chat_id,
        incident_id,
        text,
        now,
        coalesce,
    } = command;
    if text.is_empty() {
        return Ok(());
    }
    if coalesce && text.len() <= 4096 {
        outbox
            .coalesce(chat_id, incident_id, text, now, now)
            .map_err(|e| format!("outbox coalesce failed: {e:?}"))?;
        return Ok(());
    }
    for chunk in chunk_text(&text, pico_gateway::TELEGRAM_MAX_UTF16) {
        outbox
            .enqueue(chat_id, incident_id.clone(), chunk, now)
            .map_err(|e| format!("outbox enqueue failed: {e:?}"))?;
    }
    Ok(())
}

/// Merge stale undelivered transitions per incident into one combined timeline
/// message before delivery. Returns the number of incidents coalesced.
fn coalesce_stale_timelines(outbox: &mut DurableOutbox) -> Result<usize, String> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for record in outbox.records() {
        if !record.delivered && !record.superseded {
            *counts.entry(record.incident_id.clone()).or_default() += 1;
        }
    }
    let mut merged = 0usize;
    for (incident_id, count) in counts {
        if count > 1
            && outbox
                .coalesce_timeline(&incident_id)
                .map_err(|e| format!("outbox coalesce_timeline failed: {e:?}"))?
                .is_some()
        {
            merged += 1;
        }
    }
    Ok(merged)
}

async fn deliver_due(
    outbox: &mut DurableOutbox,
    bot: Option<&Bot>,
    status: &Arc<Mutex<StatusSnapshot>>,
) {
    let Some(bot) = bot else {
        return;
    };
    if let Err(err) = coalesce_stale_timelines(outbox) {
        status_update(status, |s| s.last_error = Some(err));
    }
    let now = now_unix();
    let due: Vec<DurableRecord> = outbox.due(now).into_iter().cloned().collect();
    for record in due {
        if record.attempts >= outbox.max_attempts() {
            continue;
        }
        match bot.send_message(record.chat_id, &record.text).await {
            Ok(_) => {
                if let Err(err) = outbox.mark_delivered(&record.message_id) {
                    status_update(status, |s| {
                        s.last_error = Some(format!("outbox mark_delivered: {err:?}"))
                    });
                }
            }
            Err(err) => {
                let message = err.to_string();
                let retry_after = parse_retry_after(&message);
                if let Err(mark_err) =
                    outbox.mark_retry(&record.message_id, record.attempts + 1, now, retry_after)
                {
                    status_update(status, |s| {
                        s.last_error = Some(format!("outbox mark_retry: {mark_err:?}"))
                    });
                }
            }
        }
    }
}

async fn run_outbox_task(
    path: PathBuf,
    bot: Option<Bot>,
    mut rx: mpsc::Receiver<OutboxCommand>,
    status: Arc<Mutex<StatusSnapshot>>,
    stop: StopToken,
) {
    let mut stop = stop;
    let mut outbox = match DurableOutbox::open(&path) {
        Ok(outbox) => outbox,
        Err(err) => {
            status_update(&status, |s| {
                s.last_error = Some(format!("durable outbox open failed: {err:?}"))
            });
            return;
        }
    };
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = stop.stopped() => break,
            maybe = rx.recv() => {
                match maybe {
                    Some(command) => {
                        if let Err(err) = process_outbox_command(&mut outbox, command).await {
                            status_update(&status, |s| s.last_error = Some(err));
                        }
                    }
                    None => break,
                }
            }
            _ = ticker.tick() => {
                deliver_due(&mut outbox, bot.as_ref(), &status).await;
            }
        }
    }
    while let Ok(command) = rx.try_recv() {
        if let Err(err) = process_outbox_command(&mut outbox, command).await {
            status_update(&status, |s| s.last_error = Some(err));
        }
    }
    deliver_due(&mut outbox, bot.as_ref(), &status).await;
}

struct DaemonAlertSink {
    outbox_tx: mpsc::Sender<OutboxCommand>,
    chat_id: i64,
    clock: Arc<dyn Clock + Send + Sync>,
}

impl AlertSink for DaemonAlertSink {
    fn enqueue_alert(&mut self, alert: AlertPayload) -> BoxFuture<'_, Result<(), String>> {
        let tx = self.outbox_tx.clone();
        let chat_id = self.chat_id;
        let now = self.clock.now_secs();
        let safe_kind = alert.kind.as_str().to_ascii_lowercase();
        let incident_id = format!("{}:{}", alert.incident_id, safe_kind);
        let text = alert.render();
        Box::pin(async move {
            tx.send(OutboxCommand::Enqueue {
                chat_id,
                incident_id,
                text,
                now,
                coalesce: true,
            })
            .await
            .map_err(|_| "outbox actor is unavailable".to_string())
        })
    }
}

struct HostProbe {
    config: Config,
    host: HostConfig,
}

impl Probe for HostProbe {
    fn probe(&self) -> BoxFuture<'_, Result<ProbeOutcome, String>> {
        let config = self.config.clone();
        let host = self.host.clone();
        Box::pin(async move {
            let run = run_host_probe(&config, &host).await?;
            Ok(gateway_outcome(&run.result))
        })
    }
}

struct DaemonSchedulerHandler {
    monitors: BTreeMap<String, MonitorService>,
    probes: BTreeMap<String, HostProbe>,
    sink: DaemonAlertSink,
    turn_tx: mpsc::Sender<TurnRequest>,
    daily_prompt: Option<String>,
    status: Arc<Mutex<StatusSnapshot>>,
    config: Config,
    paths: RuntimePaths,
}

impl SchedulerHandler for DaemonSchedulerHandler {
    fn on_run(&mut self, run: pico_gateway::ScheduledRun) -> BoxFuture<'_, Result<(), String>> {
        let DaemonSchedulerHandler {
            monitors,
            probes,
            sink,
            turn_tx,
            daily_prompt,
            status,
            config,
            paths,
        } = self;
        Box::pin(async move {
            match run.kind {
                JobKind::Probe => {
                    let alias = run
                        .job_id
                        .strip_prefix("probe:")
                        .ok_or_else(|| format!("unexpected probe job id: {}", run.job_id))?;
                    let monitor = monitors
                        .get_mut(alias)
                        .ok_or_else(|| format!("no monitor for host {alias}"))?;
                    let probe = probes
                        .get(alias)
                        .ok_or_else(|| format!("no probe transport for host {alias}"))?;
                    let report = monitor.probe_once(probe, sink).await?;
                    if report.alerts_failed > 0 {
                        status_update(status, |s| {
                            s.last_error = Some(format!("alert enqueue failed for host {alias}"))
                        });
                    }
                    Ok(())
                }
                JobKind::Model => {
                    if let Some(schedule_id) = run.job_id.strip_prefix("user:") {
                        let store = crate::cron_cli::ScheduleStore::open(&paths.schedules_path)
                            .map_err(|e| format!("schedule store: {e}"))?;
                        let schedule = store
                            .get(schedule_id)
                            .map_err(|e| format!("schedule {schedule_id:?}: {e}"))?
                            .clone();
                        if !schedule.runnable() {
                            return Ok(());
                        }
                        if schedule.notify_chat_id != config.telegram.chat_id {
                            return Err(
                                "schedule notification destination is not the authorized owner chat"
                                    .to_string(),
                            );
                        }
                        let request = TurnRequest {
                            prompt: schedule.effective_prompt(),
                            session: Some(schedule.session.clone()),
                            notify: TurnNotify::TelegramOutbox {
                                chat_id: schedule.notify_chat_id,
                                voice_reply: false,
                            },
                            scheduled: true,
                            schedule_id: Some(schedule.id.clone()),
                            budget_tokens: schedule.budget_tokens,

                            retry: false,
                            attachments: None,
                        };
                        return turn_tx.try_send(request).map_err(|e| match e {
                            TrySendError::Full(_) => "turn queue is full".to_string(),
                            TrySendError::Closed(_) => "turn worker is closed".to_string(),
                        });
                    }
                    let Some(prompt) = daily_prompt.clone() else {
                        return Ok(());
                    };
                    let request = TurnRequest {
                        prompt,
                        session: Some("scheduler".to_string()),
                        notify: TurnNotify::None,
                        scheduled: true,
                        schedule_id: None,
                        budget_tokens: crate::cron_cli::DEFAULT_BUDGET_TOKENS,
                        retry: false,
                        attachments: None,
                    };
                    turn_tx.try_send(request).map_err(|e| match e {
                        TrySendError::Full(_) => "turn queue is full".to_string(),
                        TrySendError::Closed(_) => "turn worker is closed".to_string(),
                    })
                }
            }
        })
    }
}

fn load_scheduler_state(path: &Path) -> SchedulerState {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_scheduler_state(path: &Path, state: &SchedulerState) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    pico_store::fsutil::atomic_write(path, &bytes).map_err(|e| e.to_string())
}

/// Build a host monitor honoring the configured incident thresholds.
fn build_monitor(
    host: &HostConfig,
    paths: &RuntimePaths,
    clock: Arc<dyn Clock + Send + Sync>,
) -> MonitorService {
    MonitorService::new(host.node.clone(), clock)
        .with_alias(host.alias.clone())
        .with_probe_interval(host.interval_secs)
        .with_probe_timeout(5)
        .with_thresholds(host.failures_to_open, host.successes_to_close)
        .with_state_path(paths.monitor_state_path(&host.alias))
}

async fn run_scheduler_task(
    config: Config,
    paths: RuntimePaths,
    outbox_tx: mpsc::Sender<OutboxCommand>,
    turn_tx: mpsc::Sender<TurnRequest>,
    status: Arc<Mutex<StatusSnapshot>>,
    stop: StopToken,
) {
    let mut stop = stop;
    let clock: Arc<dyn Clock + Send + Sync> = Arc::new(SystemClock);
    let mut jobs = Vec::new();
    let mut monitors = BTreeMap::new();
    let mut probes = BTreeMap::new();
    for host in &config.hosts {
        jobs.push(Job::probe(
            format!("probe:{}", host.alias),
            Schedule::interval(host.interval_secs, 0),
        ));
        let monitor = build_monitor(host, &paths, clock.clone());
        monitors.insert(host.alias.clone(), monitor);
        probes.insert(
            host.alias.clone(),
            HostProbe {
                config: config.clone(),
                host: host.clone(),
            },
        );
    }
    let daily_prompt = config
        .daily_model_prompt
        .as_ref()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    let mut daily_job = Job::model("daily-summary", Schedule::utc_daily(2, 0), Tokens(1024));
    if daily_prompt.is_some() {
        daily_job = daily_job.enabled();
    }
    jobs.push(daily_job);
    let base_jobs = jobs.clone();
    let state = load_scheduler_state(&paths.scheduler_state_path);
    let scheduler = Scheduler::new(jobs, state, SpendCap::new(8, 100_000));
    let mut service = SchedulerService::new(scheduler, 1, clock.clone());
    let sink = DaemonAlertSink {
        outbox_tx,
        chat_id: config.telegram.chat_id,
        clock,
    };
    let mut handler = DaemonSchedulerHandler {
        monitors,
        probes,
        sink,
        turn_tx,
        daily_prompt,
        status: status.clone(),
        config: config.clone(),
        paths: paths.clone(),
    };
    let mut cached_sig: Option<String> = None;
    let mut prev_schedules: BTreeMap<String, Schedule> = BTreeMap::new();
    loop {
        if stop.is_stopped() {
            break;
        }
        // Reload user schedules from the bounded store; rebuild the single
        // scheduler job list only when the stored schedules changed.
        let user_schedules = crate::cron_cli::ScheduleStore::open(&paths.schedules_path)
            .map(|store| store.schedules().to_vec())
            .unwrap_or_default();
        let sig = serde_json::to_string(&user_schedules).unwrap_or_default();
        if cached_sig.as_deref() != Some(sig.as_str()) {
            let new_map: BTreeMap<String, Schedule> = user_schedules
                .iter()
                .map(|s| (s.id.clone(), s.schedule.clone()))
                .collect();
            for (id, sched) in &new_map {
                if let Some(old) = prev_schedules.get(id) {
                    if old != sched {
                        service
                            .scheduler_mut()
                            .clear_job_state(&format!("user:{id}"));
                    }
                }
            }
            let mut all_jobs = base_jobs.clone();
            all_jobs.extend(crate::cron_cli::jobs_for_schedules(&user_schedules));
            service.scheduler_mut().set_jobs(all_jobs);
            prev_schedules = new_map;
            cached_sig = Some(sig);
        }
        let _report = service.tick_once(&mut handler).await;
        if let Err(err) = save_scheduler_state(&paths.scheduler_state_path, service.state()) {
            status_update(&status, |s| {
                s.last_error = Some(format!("scheduler state: {err}"))
            });
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = stop.stopped() => {}
        }
    }
    let _ = save_scheduler_state(&paths.scheduler_state_path, service.state());
}

#[allow(clippy::too_many_arguments)]
/// Cancels the transient Telegram activity heartbeat as soon as it is dropped.
struct ActivityGuard {
    stop: Arc<tokio::sync::Notify>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        self.stop.notify_one();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Minimal transport adapter exposing only `send_chat_action` for the
/// heartbeat; polling and message delivery stay with the main Telegram task.
struct ActivityApi(Bot);

impl TelegramApi for ActivityApi {
    fn get_updates(
        &self,
        _offset: Option<i64>,
        _timeout_secs: u64,
        _limit: usize,
    ) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async { Err("activity transport does not poll".to_string()) })
    }

    fn send_message(&self, _chat_id: i64, _text: &str) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async { Err("activity transport does not send messages".to_string()) })
    }

    fn send_chat_action(&self, chat_id: i64, action: &str) -> BoxFuture<'_, Result<(), String>> {
        let bot = self.0.clone();
        let action = action.to_string();
        Box::pin(async move {
            bot.send_chat_action(chat_id, &action)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }
}

/// Minimal transport adapter for streaming progress: only message create/edit.
struct ProgressApi(Bot);

impl TelegramApi for ProgressApi {
    fn get_updates(
        &self,
        _offset: Option<i64>,
        _timeout_secs: u64,
        _limit: usize,
    ) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async { Err("progress transport does not poll".to_string()) })
    }

    fn send_message(&self, chat_id: i64, text: &str) -> BoxFuture<'_, Result<Value, String>> {
        let bot = self.0.clone();
        let text = text.to_string();
        Box::pin(async move {
            bot.send_message(chat_id, &text)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
    ) -> BoxFuture<'_, Result<Value, String>> {
        let bot = self.0.clone();
        let text = text.to_string();
        Box::pin(async move {
            bot.edit_message_text(chat_id, message_id, &text, false)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// Stops the transient progress task when the turn ends.
struct ProgressGuard {
    handle: ProgressHandle,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ProgressGuard {
    fn push(&self, event: ProgressEvent) {
        self.handle.push(event);
    }

    async fn finalize(&mut self, outcome: ProgressOutcome) {
        self.handle.set_outcome(outcome);
        self.handle.wait_done(DEFAULT_FINALIZE_TIMEOUT).await;
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Spawn the bounded, throttled progress edit loop for one active Telegram turn.
fn spawn_telegram_progress(bot: Bot, chat_id: i64, settings: ProgressSettings) -> ProgressGuard {
    let handle = ProgressHandle::new(settings);
    let task_handle = handle.clone();
    let task = tokio::task::spawn_local(async move {
        let api = ProgressApi(bot);
        progress_loop(
            &api,
            chat_id,
            task_handle,
            DEFAULT_EDIT_INTERVAL,
            &mut |err| eprintln!("telegram progress failed: {err}"),
        )
        .await;
    });
    ProgressGuard {
        handle,
        task: Some(task),
    }
}

/// Spawn a best-effort `sendChatAction` heartbeat for one active Telegram turn.
fn spawn_telegram_activity(bot: Bot, chat_id: i64) -> ActivityGuard {
    let stop = Arc::new(tokio::sync::Notify::new());
    let stop_for_task = stop.clone();
    let handle = tokio::task::spawn_local(async move {
        let api = ActivityApi(bot);
        pico_gateway::telegram::activity::activity_loop(
            &api,
            chat_id,
            pico_gateway::telegram::activity::TYPING_ACTION,
            pico_gateway::telegram::activity::DEFAULT_HEARTBEAT_INTERVAL,
            &stop_for_task,
            &mut |err| eprintln!("telegram chat action failed: {err}"),
        )
        .await;
    });
    ActivityGuard {
        stop,
        handle: Some(handle),
    }
}

/// Complete final reply for Telegram. Cancelled turns are marked honestly even
/// when partial streamed text exists, so they never look like successes.
fn telegram_reply_text(result: Result<crate::run::RunReport, crate::run::RunError>) -> String {
    match result {
        Ok(report) => report.final_text,
        Err(err) => {
            let cancelled = err.kind == "cancelled";
            let base = err
                .final_text
                .unwrap_or_else(|| format!("error: {}", err.message));
            if cancelled && !base.to_ascii_lowercase().contains("cancel") {
                format!("{base}\n\n[cancelled]")
            } else {
                base
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_turn_worker(
    config: Config,
    paths: RuntimePaths,
    mut rx: mpsc::Receiver<TurnRequest>,
    outbox_tx: mpsc::Sender<OutboxCommand>,
    active_cancel: Arc<Mutex<Option<CancelToken>>>,
    status: Arc<Mutex<StatusSnapshot>>,
    broker: Arc<ApprovalBroker>,
    mcp: Option<McpRuntime>,
    refresh: Option<Arc<crate::semantic_refresh::SemanticRefresher>>,
    telegram_bot: Option<Bot>,
    progress_settings: Arc<Mutex<ProgressSettings>>,
    agent_runs: Arc<crate::agent_runs::AgentRunManager>,
    controls: Arc<Mutex<SessionControls>>,
    queue: Arc<Mutex<PromptQueue>>,
    queue_notify: Arc<tokio::sync::Notify>,
    active_steer: Arc<Mutex<Option<SteeringBuffer>>>,
    voice_prefs: Arc<Mutex<VoicePrefs>>,
) {
    loop {
        let queued = match queue.lock() {
            Ok(mut guard) => guard.pop_next(),
            Err(_) => None,
        };
        let request = match queued {
            Some(prompt) => {
                let voice_reply = queued_voice_reply(&voice_prefs, &config, &prompt.session);
                TurnRequest {
                    prompt: prompt.text,
                    session: Some(prompt.session),
                    notify: TurnNotify::TelegramOutbox {
                        chat_id: config.telegram.chat_id,
                        voice_reply,
                    },
                    retry: false,
                    attachments: None,
                    scheduled: false,
                    schedule_id: None,
                    budget_tokens: 0,
                }
            }
            None => loop {
                tokio::select! {
                                    req = rx.recv() => match req {
                                        Some(req) => break req,
                                        None => return,
                                    },
                                    _ = queue_notify.notified() => {
                                        let next = match queue.lock() {
                                            Ok(mut guard) => guard.pop_next(),
                                            Err(_) => None,
                                        };
                                        if let Some(prompt) = next {
                                            let voice_reply =
                                                queued_voice_reply(&voice_prefs, &config, &prompt.session);
                                            break TurnRequest {
                                                prompt: prompt.text,
                                                session: Some(prompt.session),
                                                notify: TurnNotify::TelegramOutbox {
                                                    chat_id: config.telegram.chat_id,
                                                    voice_reply,
                                                },
                                                retry: false,
                                                attachments: None,
                                                                            scheduled: false,
                                                schedule_id: None,
                                                budget_tokens: 0,
                };
                                        }
                                    }
                                }
            },
        };
        let cancel = CancelToken::new();
        if let Ok(mut guard) = active_cancel.lock() {
            *guard = Some(cancel.clone());
        }
        let steering = Arc::new(Mutex::new(Vec::<String>::new()));
        if let Ok(mut guard) = active_steer.lock() {
            *guard = Some(steering.clone());
        }
        status_update(&status, |s| {
            s.active_turn = true;
            s.queued_turns = rx.len();
        });
        // Only a turn that is actually executing (not one still queued) shows
        // the transient typing indicator, and only for Telegram-originated work.
        let telegram_chat = match &request.notify {
            TurnNotify::TelegramOutbox { chat_id, .. } => Some(*chat_id),
            TurnNotify::None | TurnNotify::ChatReply { .. } => None,
        };
        let activity = match (&telegram_bot, telegram_chat) {
            (Some(bot), Some(chat_id)) => Some(spawn_telegram_activity(bot.clone(), chat_id)),
            _ => None,
        };
        let scheduled = request.scheduled;
        let budget_tokens = request.budget_tokens;
        let schedule_id = request.schedule_id.clone();
        let progress = match (&telegram_bot, telegram_chat) {
            (Some(bot), Some(chat_id)) => {
                let settings = progress_settings
                    .lock()
                    .map(|settings| *settings)
                    .unwrap_or_default();
                if settings.enabled() {
                    Some(spawn_telegram_progress(bot.clone(), chat_id, settings))
                } else {
                    None
                }
            }
            _ => None,
        };
        let extras = if scheduled {
            // Scheduled/manual runs never inherit consequential tools, MCP,
            // hooks or approval-free write access.
            TurnExtras {
                attachments: None,
                mcp: None,
                preconnected_mcp: true,
                channel: "cron".to_string(),
                refresh: None,
                step_hooks: None,
                agent_runs: None,
                steering: None,
            }
        } else {
            TurnExtras {
                attachments: request.attachments.clone(),
                mcp: if request.retry { None } else { mcp.clone() },
                preconnected_mcp: true,
                channel: "daemon".to_string(),
                refresh: refresh.clone(),
                step_hooks: None,
                agent_runs: Some(Arc::clone(&agent_runs)),
                steering: Some(steering.clone()),
            }
        };
        if let Some(session) = &request.session {
            broker.set_session(session);
        }
        // Per-session overrides apply only to this turn's effective config;
        // other sessions keep the configured defaults.
        let mut turn_config = if request.retry {
            crate::turn_runner::read_only_config(&config)
        } else {
            config.clone()
        };
        if !scheduled {
            if let Some(session) = request.session.as_deref() {
                if let Ok(guard) = controls.lock() {
                    if let Some(ov) = guard.model_override(session) {
                        if let Some(effective) = apply_model_override(&turn_config, &ov) {
                            turn_config = effective;
                        }
                    }
                    if let Some(level) = guard.think_level(session) {
                        apply_think_override(&mut turn_config, &level);
                    }
                }
            }
        }
        if scheduled {
            turn_config = crate::cron_cli::scheduled_config(&turn_config, budget_tokens);
        }
        let mut turn_usage: Option<(u64, u64)> = None;
        let write_gate = if request.retry || scheduled {
            WriteGate::Denied
        } else {
            WriteGate::Broker(broker.clone())
        };
        let result = {
            let mut on_event = |event: TurnEvent| match event {
                TurnEvent::Usage {
                    input_tokens,
                    output_tokens,
                } => {
                    let totals = turn_usage.get_or_insert((0, 0));
                    totals.0 = totals.0.saturating_add(input_tokens);
                    totals.1 = totals.1.saturating_add(output_tokens);
                }
                other => {
                    if let Some(progress) = &progress {
                        let compact = match other {
                            TurnEvent::TextDelta(delta) => ProgressEvent::TextDelta(delta),
                            TurnEvent::ToolStarted { name } => ProgressEvent::ToolStarted(name),
                            TurnEvent::ToolSucceeded { name } => ProgressEvent::ToolSucceeded(name),
                            TurnEvent::ToolFailed { name } => ProgressEvent::ToolFailed(name),
                            TurnEvent::Usage { .. } => return,
                        };
                        progress.push(compact);
                    }
                }
            };
            execute_turn_events(
                &turn_config,
                &paths,
                request.session.as_deref(),
                &request.prompt,
                Some(cancel),
                write_gate,
                extras,
                &mut on_event,
            )
            .await
        };
        if let Some(session) = request.session.as_deref() {
            let cost = turn_usage.and_then(|(input, output)| {
                estimate_cost_micros(&turn_config.provider, input, output)
            });
            if let Ok(mut guard) = controls.lock() {
                let _ = guard.record_turn_usage(session, now_unix() / 86_400, turn_usage, cost);
            }
        }
        if let Ok(mut guard) = active_cancel.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = active_steer.lock() {
            *guard = None;
        }
        // Stop the typing indicator before reporting the result.
        drop(activity);
        // Finalize the transient progress status (honest terminal marker; the
        // durable outbox remains the only delivery path for the final reply).
        let outcome = match &result {
            Ok(_) => ProgressOutcome::Completed,
            Err(err) if err.kind == "cancelled" => ProgressOutcome::Cancelled,
            Err(_) => ProgressOutcome::Failed,
        };
        if let Some(mut progress) = progress {
            progress.finalize(outcome).await;
        }
        let keyboard_notices = broker.drain_keyboard_notices();
        for notice in &keyboard_notices {
            match &telegram_bot {
                Some(bot) => {
                    if let Err(err) = bot
                        .send_message_with_keyboard(
                            notice.chat_id,
                            &notice.text,
                            &notice.buttons,
                            None,
                        )
                        .await
                    {
                        eprintln!("notice: approval keyboard delivery failed: {err}");
                        let _ = enqueue_outbox(
                            &outbox_tx,
                            notice.chat_id,
                            format!("approval:{}", notice.nonce),
                            notice.text.clone(),
                            false,
                        )
                        .await;
                    }
                }
                None => {
                    let _ = enqueue_outbox(
                        &outbox_tx,
                        notice.chat_id,
                        format!("approval:{}", notice.nonce),
                        notice.text.clone(),
                        false,
                    )
                    .await;
                }
            }
        }
        for (chat_id, notice) in broker.drain_notices() {
            if keyboard_notices
                .iter()
                .any(|k| k.chat_id == chat_id && k.text == notice)
            {
                continue;
            }
            let _ = enqueue_outbox(
                &outbox_tx,
                chat_id,
                format!("approval:{}", now_unix()),
                notice,
                false,
            )
            .await;
        }
        let notices = match &result {
            Ok(report) => report.notices.clone(),
            Err(err) => err.notices.clone(),
        };
        let run_ok = result.is_ok();
        let run_detail = match &result {
            Ok(report) => report.final_text.clone(),
            Err(err) => format!("{}: {}", err.kind, err.message),
        };
        if let Some(id) = &schedule_id {
            crate::cron_cli::record_run_result(&config, &paths, id, run_ok, &run_detail);
        }
        for notice in &notices {
            eprintln!("notice: {notice}");
        }
        status_update(&status, |s| {
            s.active_turn = false;
            s.queued_turns = rx.len();
            if let Err(err) = &result {
                s.last_error = Some(format!("turn {}: {}", err.kind, err.message));
            }
        });
        let is_retry = request.retry;
        match request.notify {
            TurnNotify::None => {}
            TurnNotify::TelegramOutbox {
                chat_id,
                voice_reply,
            } => {
                // Pending memory/skill proposals notify the owner through the
                // durable outbox with the pending id and how to confirm.
                for notice in &notices {
                    if notice.starts_with("pending memory proposal")
                        || notice.starts_with("pending skill proposal")
                    {
                        let _ = enqueue_outbox(
                            &outbox_tx,
                            chat_id,
                            format!("proposal:{}", now_unix()),
                            notice.clone(),
                            false,
                        )
                        .await;
                    }
                }
                let mut text = telegram_reply_text(result);
                if is_retry {
                    text = format!("retry (read-only, side-effecting tools disabled):\n{text}");
                }
                let mut sent_voice = false;
                if voice_reply {
                    match crate::telegram_voice::send_voice_reply(&config, chat_id, &text).await {
                        Ok(true) => sent_voice = true,
                        Ok(false) => {}
                        Err(err) => {
                            eprintln!("notice: voice reply failed: {err}");
                        }
                    }
                }
                if !sent_voice {
                    let _ = enqueue_outbox(
                        &outbox_tx,
                        chat_id,
                        format!("turn:{}", now_unix()),
                        text,
                        false,
                    )
                    .await;
                }
            }
            TurnNotify::ChatReply { reply } => {
                let mut text = match result {
                    Ok(report) => report.final_text,
                    Err(err) => err
                        .final_text
                        .unwrap_or_else(|| format!("error: {}", err.message)),
                };
                if is_retry {
                    text = format!("retry (read-only, side-effecting tools disabled):\n{text}");
                }
                for notice in &notices {
                    if notice.starts_with("pending memory proposal")
                        || notice.starts_with("pending skill proposal")
                    {
                        text.push_str("\n\n");
                        text.push_str(notice);
                    }
                }
                let _ = reply.send(text);
            }
        }
    }
}

async fn run_channel_task(mut service: ChatService, stop: StopToken) {
    let mut stop = stop;
    loop {
        if stop.is_stopped() {
            break;
        }
        match service.poll_once().await {
            Ok(report) => {
                if report.messages == 0 && !stop.is_stopped() {
                    sleep_or_stop(3, &mut stop).await;
                }
            }
            Err(err) => {
                if stop.is_stopped() {
                    break;
                }
                let delay = parse_retry_after(&err).unwrap_or(5).min(60);
                sleep_or_stop(delay, &mut stop).await;
            }
        }
        tokio::task::yield_now().await;
    }
}

async fn run_polling_channel_task(mut service: ChatService, stop: StopToken, interval_secs: u64) {
    let mut stop = stop;
    loop {
        if stop.is_stopped() {
            break;
        }
        match service.poll_once().await {
            Ok(report) => {
                if report.messages == 0 && !stop.is_stopped() {
                    sleep_or_stop(interval_secs.max(1), &mut stop).await;
                }
            }
            Err(err) => {
                if stop.is_stopped() {
                    break;
                }
                let delay = parse_retry_after(&err).unwrap_or(5).min(60);
                sleep_or_stop(delay, &mut stop).await;
            }
        }
        tokio::task::yield_now().await;
    }
}

async fn run_webhook_channel_task(
    mut channel: WebhookChannel,
    mut rx: mpsc::Receiver<Vec<ChatMessage>>,
    status: Arc<Mutex<StatusSnapshot>>,
    stop: StopToken,
) {
    let mut stop = stop;
    loop {
        if stop.is_stopped() {
            break;
        }
        tokio::select! {
            _ = stop.stopped() => break,
            maybe = rx.recv() => {
                match maybe {
                    Some(messages) => {
                        if let Err(err) = channel.process(messages).await {
                            let name = channel.name().to_string();
                            status_update(&status, |s| {
                                s.last_error = Some(format!("channel {name}: {err}"))
                            });
                        }
                    }
                    None => break,
                }
            }
        }
    }
}

/// Read a required secret/token file: missing, unreadable or empty data means
/// the channel is disabled.
fn required_secret(path: &Path, label: &str) -> Result<String, String> {
    match read_secret_file(path) {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err(format!("{label} is missing or empty")),
        Err(err) => Err(err),
    }
}

fn channel_state_path(paths: &RuntimePaths, name: &str) -> PathBuf {
    paths
        .data_dir
        .join("channels")
        .join(format!("{name}-state.json"))
}

#[allow(clippy::too_many_arguments)]
fn make_chat_handler(
    channel_name: &str,
    config: &Config,
    paths: &RuntimePaths,
    turn_tx: &mpsc::Sender<TurnRequest>,
    active_cancel: &Arc<Mutex<Option<CancelToken>>>,
    status: &Arc<Mutex<StatusSnapshot>>,
    broker: &Arc<ApprovalBroker>,
    agents: &Arc<crate::agent_runs::AgentRunManager>,
    owner: &str,
    controls: &Arc<Mutex<SessionControls>>,
) -> DaemonChatHandler {
    DaemonChatHandler {
        turn_tx: turn_tx.clone(),
        session: Arc::new(Mutex::new(channel_name.to_string())),
        active_cancel: active_cancel.clone(),
        status: status.clone(),
        broker: broker.clone(),
        channel_name: channel_name.to_string(),
        reply_timeout_secs: config.limits.turn_timeout_secs.saturating_add(10),
        agents: Some(Arc::clone(agents)),
        owner: owner.to_string(),
        config: config.clone(),
        controls: controls.clone(),
        paths: paths.clone(),
    }
}

struct ChannelRuntime<'a> {
    config: &'a Config,
    paths: &'a RuntimePaths,
    status: &'a Arc<Mutex<StatusSnapshot>>,
    turn_tx: &'a mpsc::Sender<TurnRequest>,
    active_cancel: &'a Arc<Mutex<Option<CancelToken>>>,
    broker: &'a Arc<ApprovalBroker>,
    controls: &'a Arc<Mutex<SessionControls>>,
    stop: &'a StopToken,
    webhook_stop: &'a Arc<AtomicBool>,
    agent_runs: &'a Arc<crate::agent_runs::AgentRunManager>,
}

#[allow(clippy::too_many_arguments)]
fn start_external_webhook(
    name: &'static str,
    bind: String,
    path: String,
    secret: String,
    handler: Arc<dyn WebhookHandler + Send + Sync>,
    status: &Arc<Mutex<StatusSnapshot>>,
    webhook_stop: &Arc<AtomicBool>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) {
    let webhook_config = WebhookConfig {
        bind,
        path,
        secret,
        ..WebhookConfig::default()
    };
    let status_for_server = status.clone();
    let stop_flag = Arc::clone(webhook_stop);
    handles.push(tokio::task::spawn_local(async move {
        if let Err(err) = pico_wire::webhook::serve(webhook_config, handler, stop_flag).await {
            status_update(&status_for_server, |s| {
                s.last_error = Some(format!("{name} webhook: {err}"));
            });
        }
    }));
}

#[allow(clippy::too_many_arguments)]
fn start_a2a_and_webui(
    config: &Config,
    paths: &RuntimePaths,
    status: &Arc<Mutex<StatusSnapshot>>,
    webhook_stop: &Arc<AtomicBool>,
    broker: &Arc<ApprovalBroker>,
    refresh: Option<&Arc<crate::semantic_refresh::SemanticRefresher>>,
    agent_runs: &Arc<crate::agent_runs::AgentRunManager>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) {
    if config.a2a.enabled {
        let secret_path = config.a2a.secret_file.as_deref();
        let secret = match secret_path {
            Some(path) => required_secret(path, "a2a secret_file"),
            None => Err("a2a.secret_file is not configured".to_string()),
        };
        match secret {
            Ok(secret) => {
                let runner: Option<Arc<dyn ReadOnlyTurnRunner>> = if config.a2a.run_turn {
                    Some(Arc::new(
                        DaemonTurnRunner::new(
                            config,
                            paths,
                            "a2a",
                            config.limits.turn_timeout_secs,
                        )
                        .with_refresh(refresh.cloned()),
                    ))
                } else {
                    None
                };
                let handler: Arc<dyn WebhookHandler + Send + Sync> =
                    Arc::new(A2aWebhookHandler::new(config, runner));
                start_external_webhook(
                    "a2a",
                    config.a2a.bind.clone(),
                    config.a2a.path.clone(),
                    secret,
                    handler,
                    status,
                    webhook_stop,
                    handles,
                );
            }
            Err(err) => {
                status_update(status, |s| {
                    s.last_error = Some(format!("a2a: {err}"));
                });
            }
        }
    }
    if config.webui.enabled {
        let secret_path = config.webui.secret_file.as_deref();
        let secret = match secret_path {
            Some(path) => required_secret(path, "webui secret_file"),
            None => Err("webui.secret_file is not configured".to_string()),
        };
        match secret {
            Ok(secret) => {
                let runner: Arc<dyn ReadOnlyTurnRunner> = Arc::new(
                    DaemonTurnRunner::new(config, paths, "webui", config.limits.turn_timeout_secs)
                        .with_refresh(refresh.cloned()),
                );
                let server_secret = secret.clone();
                let ui = build_webui_with_broker_and_agents(
                    config,
                    secret,
                    runner,
                    Some(broker.clone()),
                    Some(Arc::clone(agent_runs)),
                );
                let handler: Arc<dyn WebhookHandler + Send + Sync> = Arc::new(ui);
                start_external_webhook(
                    "webui",
                    config.webui.bind.clone(),
                    config.webui.path.clone(),
                    server_secret,
                    handler,
                    status,
                    webhook_stop,
                    handles,
                );
            }
            Err(err) => {
                status_update(status, |s| {
                    s.last_error = Some(format!("webui: {err}"));
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn start_webhook_channel(
    name: &'static str,
    owner_id: String,
    chat_id: String,
    bind: String,
    path: String,
    secret: String,
    kind: WebhookChannelKind,
    sender: Arc<dyn ChatSender>,
    ctx: &ChannelRuntime<'_>,
    active_names: &mut Vec<String>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let state = FileChatState::open(channel_state_path(ctx.paths, name))?;
    let handler = make_chat_handler(
        name,
        ctx.config,
        ctx.paths,
        ctx.turn_tx,
        ctx.active_cancel,
        ctx.status,
        ctx.broker,
        ctx.agent_runs,
        &owner_id,
        ctx.controls,
    );
    let (tx, rx) = mpsc::channel::<Vec<ChatMessage>>(WEBHOOK_MESSAGE_QUEUE);
    let webhook_handler: Arc<dyn WebhookHandler + Send + Sync> =
        Arc::new(ChannelWebhookHandler::new(kind, tx));
    let channel = WebhookChannel::new(
        name.to_string(),
        owner_id,
        chat_id,
        Box::new(state),
        Box::new(handler),
        sender,
    );
    let webhook_config = WebhookConfig {
        bind,
        path,
        secret,
        ..WebhookConfig::default()
    };
    handles.push(tokio::task::spawn_local(run_webhook_channel_task(
        channel,
        rx,
        ctx.status.clone(),
        ctx.stop.clone(),
    )));
    let status_for_server = ctx.status.clone();
    let stop_flag = Arc::clone(ctx.webhook_stop);
    handles.push(tokio::task::spawn_local(async move {
        if let Err(err) =
            pico_wire::webhook::serve(webhook_config, webhook_handler, stop_flag).await
        {
            status_update(&status_for_server, |s| {
                s.last_error = Some(format!("channel {name} webhook: {err}"))
            });
        }
    }));
    active_names.push(name.to_string());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn start_polling_channel(
    name: &'static str,
    api: Box<dyn ChatApi>,
    owner_id: String,
    chat_id: String,
    interval_secs: u64,
    ctx: &ChannelRuntime<'_>,
    active_names: &mut Vec<String>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let state = FileChatState::open(channel_state_path(ctx.paths, name))?;
    let handler = make_chat_handler(
        name,
        ctx.config,
        ctx.paths,
        ctx.turn_tx,
        ctx.active_cancel,
        ctx.status,
        ctx.broker,
        ctx.agent_runs,
        &owner_id,
        ctx.controls,
    );
    let service = ChatService::new(
        name.to_string(),
        api,
        Box::new(state),
        Box::new(handler),
        owner_id,
        chat_id,
    );
    let stop = ctx.stop.clone();
    handles.push(tokio::task::spawn_local(run_polling_channel_task(
        service,
        stop,
        interval_secs,
    )));
    active_names.push(name.to_string());
    Ok(())
}

fn start_whatsapp_cloud_channel(
    cfg: &WhatsAppCloudConfig,
    ctx: &ChannelRuntime<'_>,
    active_names: &mut Vec<String>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let token = required_secret(&cfg.token_file, "whatsapp_cloud token_file")?;
    let secret = required_secret(&cfg.secret_file, "whatsapp_cloud secret_file")?;
    let http = http_client_with_ca(cfg.ca_file.as_deref())?;
    let client = WhatsAppCloudClient::new(http, cfg.phone_number_id.clone(), token);
    let sender: Arc<dyn ChatSender> = Arc::new(WhatsAppCloudSender::new(client));
    start_webhook_channel(
        "whatsapp_cloud",
        cfg.owner_id.clone(),
        cfg.chat_id.clone(),
        cfg.bind.clone(),
        cfg.path.clone(),
        secret,
        WebhookChannelKind::WhatsAppCloud,
        sender,
        ctx,
        active_names,
        handles,
    )
}

fn start_sms_channel(
    cfg: &SmsConfig,
    ctx: &ChannelRuntime<'_>,
    active_names: &mut Vec<String>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let token = required_secret(&cfg.auth_token_file, "sms auth_token_file")?;
    let secret = required_secret(&cfg.secret_file, "sms secret_file")?;
    let http = http_client_with_ca(cfg.ca_file.as_deref())?;
    let client = TwilioClient::new(http, cfg.account_sid.clone(), token);
    let sender: Arc<dyn ChatSender> = Arc::new(SmsSender::new(client, cfg.from.clone()));
    start_webhook_channel(
        "sms",
        cfg.owner_id.clone(),
        cfg.chat_id.clone(),
        cfg.bind.clone(),
        cfg.path.clone(),
        secret,
        WebhookChannelKind::Sms,
        sender,
        ctx,
        active_names,
        handles,
    )
}

fn start_google_chat_channel(
    cfg: &GoogleChatConfig,
    ctx: &ChannelRuntime<'_>,
    active_names: &mut Vec<String>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let token = required_secret(&cfg.token_file, "google_chat token_file")?;
    let secret = required_secret(&cfg.secret_file, "google_chat secret_file")?;
    let http = http_client_with_ca(cfg.ca_file.as_deref())?;
    let client = GoogleChatClient::new(http, token);
    let sender: Arc<dyn ChatSender> = Arc::new(GoogleChatSender::new(client));
    start_webhook_channel(
        "google_chat",
        cfg.owner_id.clone(),
        cfg.chat_id.clone(),
        cfg.bind.clone(),
        cfg.path.clone(),
        secret,
        WebhookChannelKind::GoogleChat,
        sender,
        ctx,
        active_names,
        handles,
    )
}

fn start_line_channel(
    cfg: &LineConfig,
    ctx: &ChannelRuntime<'_>,
    active_names: &mut Vec<String>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let token = required_secret(
        &cfg.channel_access_token_file,
        "line channel_access_token_file",
    )?;
    let _channel_secret = required_secret(&cfg.channel_secret_file, "line channel_secret_file")?;
    let secret = required_secret(&cfg.secret_file, "line secret_file")?;
    let http = http_client_with_ca(cfg.ca_file.as_deref())?;
    let client = LineClient::new(http, token);
    let sender: Arc<dyn ChatSender> = Arc::new(LineSender::new(client));
    start_webhook_channel(
        "line",
        cfg.owner_id.clone(),
        cfg.chat_id.clone(),
        cfg.bind.clone(),
        cfg.path.clone(),
        secret,
        WebhookChannelKind::Line,
        sender,
        ctx,
        active_names,
        handles,
    )
}

fn start_teams_channel(
    cfg: &TeamsConfig,
    ctx: &ChannelRuntime<'_>,
    active_names: &mut Vec<String>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let _client_secret = required_secret(&cfg.client_secret_file, "teams client_secret_file")?;
    let secret = required_secret(&cfg.secret_file, "teams secret_file")?;
    let http = http_client_with_ca(cfg.ca_file.as_deref())?;
    let client = TeamsClient::new(
        http,
        cfg.tenant_id.clone(),
        cfg.client_id.clone(),
        cfg.client_secret_file.to_string_lossy().into_owned(),
    );
    let sender: Arc<dyn ChatSender> = Arc::new(TeamsSender::new(client));
    start_webhook_channel(
        "teams",
        cfg.owner_id.clone(),
        cfg.chat_id.clone(),
        cfg.bind.clone(),
        cfg.path.clone(),
        secret,
        WebhookChannelKind::Teams,
        sender,
        ctx,
        active_names,
        handles,
    )
}

fn start_ntfy_channel(
    cfg: &NtfyConfig,
    ctx: &ChannelRuntime<'_>,
    active_names: &mut Vec<String>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let token = match &cfg.token_file {
        Some(path) => Some(required_secret(path, "ntfy token_file")?),
        None => None,
    };
    let http = http_client_with_ca(cfg.ca_file.as_deref())?;
    let client = NtfyClient::with_base_url(http, cfg.effective_base_url(), token);
    let api = NtfyChatApi::new(client, cfg.topic.clone());
    start_polling_channel(
        "ntfy",
        Box::new(api),
        cfg.owner_id.clone(),
        cfg.topic.clone(),
        cfg.interval_secs,
        ctx,
        active_names,
        handles,
    )
}

fn start_irc_channel(
    cfg: &IrcChannelConfig,
    ctx: &ChannelRuntime<'_>,
    active_names: &mut Vec<String>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    if let Some(path) = &cfg.password_file {
        let _password = required_secret(path, "irc password_file")?;
    }
    let chat_id = cfg
        .effective_chat_id()
        .ok_or_else(|| "channels.irc.channels must not be empty".to_string())?
        .to_string();
    let wire_config = WireIrcConfig {
        host: cfg.host.clone(),
        port: cfg.port,
        nick: cfg.nick.clone(),
        channels: cfg.channels.clone(),
        password_file: cfg.password_file.clone(),
    };
    let state = FileChatState::open(channel_state_path(ctx.paths, "irc"))?;
    let handler = make_chat_handler(
        "irc",
        ctx.config,
        ctx.paths,
        ctx.turn_tx,
        ctx.active_cancel,
        ctx.status,
        ctx.broker,
        ctx.agent_runs,
        &cfg.owner_id,
        ctx.controls,
    );
    let stop = ctx.stop.clone();
    let status = ctx.status.clone();
    let owner_id = cfg.owner_id.clone();
    let task_chat_id = chat_id.clone();
    handles.push(tokio::task::spawn_local(async move {
        let client = match IrcClient::connect(wire_config).await {
            Ok(client) => client,
            Err(err) => {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel irc: {err}"))
                });
                return;
            }
        };
        let api = IrcChatApi::new(client, task_chat_id.clone());
        let service = ChatService::new(
            "irc".to_string(),
            Box::new(api),
            Box::new(state),
            Box::new(handler),
            owner_id,
            task_chat_id,
        );
        run_polling_channel_task(service, stop, 1).await;
    }));
    active_names.push("irc".to_string());
    Ok(())
}

fn start_email_channel(
    cfg: &EmailChannelConfig,
    ctx: &ChannelRuntime<'_>,
    active_names: &mut Vec<String>,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let _password = required_secret(&cfg.password_file, "email password_file")?;
    let chat_id = cfg.effective_chat_id();
    let email_config = WireEmailConfig {
        imap_host: cfg.imap_host.clone(),
        imap_port: cfg.imap_port,
        smtp_host: cfg.smtp_host.clone(),
        smtp_port: cfg.smtp_port,
        username: cfg.username.clone(),
        password_file: cfg.password_file.clone(),
        mailbox: cfg.mailbox.clone(),
        allowed_senders: vec![cfg.owner_id.clone()],
    };
    let client = EmailClient::new(email_config).map_err(|e| e.to_string())?;
    let api = EmailChatApi::new(client, chat_id.clone());
    start_polling_channel(
        "email",
        Box::new(api),
        cfg.owner_id.clone(),
        chat_id,
        cfg.interval_secs,
        ctx,
        active_names,
        handles,
    )
}

fn configured_channels(config: &Config) -> Vec<(&'static str, &ChannelConfig)> {
    let mut channels = Vec::new();
    if let Some(channel) = &config.channels.discord {
        channels.push(("discord", channel));
    }
    if let Some(channel) = &config.channels.slack {
        channels.push(("slack", channel));
    }
    if let Some(channel) = &config.channels.mattermost {
        channels.push(("mattermost", channel));
    }
    if let Some(channel) = &config.channels.matrix {
        channels.push(("matrix", channel));
    }
    channels
}

async fn run_status_task(path: PathBuf, status: Arc<Mutex<StatusSnapshot>>, stop: StopToken) {
    let mut stop = stop;
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = stop.stopped() => break,
            _ = ticker.tick() => {
                let snapshot = status.lock().map(|s| s.clone()).ok();
                if let Some(snapshot) = snapshot {
                    let _ = write_status(&path, &snapshot);
                }
            }
        }
    }
}

fn build_telegram_bot(config: &Config) -> Result<Option<Bot>, DaemonError> {
    let token = read_secret_file(&config.telegram.token_file)
        .map_err(|e| DaemonError::config(format!("telegram token: {e}")))?;
    let Some(token) = token else {
        return Ok(None);
    };
    let http =
        http_client_with_ca(config.telegram.ca_file.as_deref()).map_err(DaemonError::config)?;
    let base = config
        .telegram
        .base_url
        .clone()
        .unwrap_or_else(|| "https://api.telegram.org".to_string());
    Ok(Some(Bot::with_base_url(http, base, token)))
}

async fn wait_for_shutdown() {
    let ctrl_c = tokio::signal::ctrl_c();
    let restart = crate::update::RESTART_NOTIFY.notified();
    tokio::pin!(restart);
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = ctrl_c => {}
                    _ = term.recv() => {}
                    _ = &mut restart => {}
                }
            }
            Err(_) => {
                tokio::select! {
                    _ = ctrl_c => {}
                    _ = &mut restart => {}
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = ctrl_c => {}
            _ = &mut restart => {}
        }
    }
}

/// Enqueue a task's terminal notification once per dedupe policy.
async fn notify_task_if_pending(
    config: &Config,
    id: &str,
    outbox_tx: &mpsc::Sender<OutboxCommand>,
) {
    let Ok(store) = crate::tasks_cli::open_store(&config.data_dir) else {
        return;
    };
    let Ok(task) = store.get(id) else {
        return;
    };
    if let Some(notice) = crate::tasks_cli::pending_notification(&task) {
        let incident = format!("task:{}", notice.task_id);
        if enqueue_outbox(outbox_tx, notice.chat_id, incident, notice.text, false)
            .await
            .is_ok()
        {
            let _ = crate::tasks_cli::mark_notified(
                &config.data_dir,
                &notice.task_id,
                false,
                now_unix(),
            );
        }
    }
}

/// One-shot restart notices for tasks interrupted by a previous process.
async fn notify_recovered_tasks(config: &Config, outbox_tx: &mpsc::Sender<OutboxCommand>) {
    let Ok(store) = crate::tasks_cli::open_store(&config.data_dir) else {
        return;
    };
    for task in store.list() {
        if let Some(notice) = crate::tasks_cli::pending_restart_notice(&task) {
            let incident = format!("task-restart:{}", notice.task_id);
            if enqueue_outbox(outbox_tx, notice.chat_id, incident, notice.text, false)
                .await
                .is_ok()
            {
                let _ = crate::tasks_cli::mark_notified(
                    &config.data_dir,
                    &notice.task_id,
                    true,
                    now_unix(),
                );
            }
        }
    }
}

/// Sequential background task worker. Minimal profile runs one task at a
/// time; side-effecting tools stay behind the owner approval broker.
async fn run_background_task_worker(
    config: Config,
    paths: RuntimePaths,
    mut rx: mpsc::Receiver<String>,
    outbox_tx: mpsc::Sender<OutboxCommand>,
    broker: Arc<ApprovalBroker>,
    cancels: Arc<Mutex<BTreeMap<String, CancelToken>>>,
    mut stop: StopToken,
) {
    loop {
        let id = tokio::select! {
            maybe = rx.recv() => match maybe {
                Some(id) => id,
                None => break,
            },
            _ = stop.stopped() => break,
        };
        let cancel = CancelToken::new();
        if let Ok(mut guard) = cancels.lock() {
            guard.insert(id.clone(), cancel.clone());
        }
        let result = crate::tasks_cli::run_task_with_cancel(
            &config,
            &paths,
            &id,
            false,
            WriteGate::Broker(broker.clone()),
            Some(cancel),
        )
        .await;
        if let Ok(mut guard) = cancels.lock() {
            guard.remove(&id);
        }
        match result {
            Ok(_) => eprintln!("tasks: background done id={id}"),
            Err(err) => eprintln!("tasks: background stopped id={id}: {err}"),
        }
        notify_task_if_pending(&config, &id, &outbox_tx).await;
    }
}

/// Enqueue the one-shot terminal goal notification (Completed/Failed).
async fn notify_goal_if_pending(
    config: &Config,
    id: &str,
    outbox_tx: &mpsc::Sender<OutboxCommand>,
) {
    let Ok(store) = crate::goals_cli::open_store(&config.data_dir) else {
        return;
    };
    let Ok(goal) = store.get(id) else {
        return;
    };
    if goal.notified {
        return;
    }
    let status = match goal.status {
        pico_store::goals::GoalStatus::Completed => "completed",
        pico_store::goals::GoalStatus::Failed => "failed",
        _ => return,
    };
    let Some(chat_id) = goal.notify_chat_id else {
        return;
    };
    let mut text = format!(
        "goal {} {}: {}",
        goal.id,
        status,
        goal.objective.chars().take(160).collect::<String>()
    );
    if let Some(reason) = &goal.failure_reason {
        text.push_str(&format!(
            " ({})",
            reason.chars().take(160).collect::<String>()
        ));
    }
    let incident = format!("goal:{}", goal.id);
    if enqueue_outbox(outbox_tx, chat_id, incident, text, false)
        .await
        .is_ok()
    {
        let _ = store.update(id, |g| {
            g.notified = true;
            g.updated_at = g.updated_at.max(now_unix());
        });
    }
}

/// Sequential goal worker: advances one bounded criterion turn at a time on
/// a blocking thread so Telegram polling stays responsive. Side effects stay
/// denied by the read-only goal runner; the worker cannot change budgets.
async fn run_goal_worker(
    config: Config,
    paths: RuntimePaths,
    mut rx: mpsc::Receiver<String>,
    outbox_tx: mpsc::Sender<OutboxCommand>,
    mut stop: StopToken,
) {
    loop {
        let id = tokio::select! {
            maybe = rx.recv() => match maybe {
                Some(id) => id,
                None => break,
            },
            _ = stop.stopped() => break,
        };
        loop {
            if stop.is_stopped() {
                break;
            }
            let cfg = config.clone();
            let paths_for_turn = paths.clone();
            let goal_id = id.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let store = crate::goals_cli::open_store(&cfg.data_dir)?;
                let mut runner = crate::goals_cli::DaemonGoalRunner::new(&cfg, &paths_for_turn);
                crate::goals_cli::advance_goal(&store, &goal_id, &mut runner, now_unix())
            })
            .await;
            match outcome {
                Ok(Ok(report)) => {
                    if report.status == pico_store::goals::GoalStatus::Active {
                        continue;
                    }
                    break;
                }
                Ok(Err(err)) => {
                    eprintln!("goals: worker error id={id}: {err}");
                    break;
                }
                Err(err) => {
                    eprintln!("goals: worker task failed id={id}: {err}");
                    break;
                }
            }
        }
        notify_goal_if_pending(&config, &id, &outbox_tx).await;
    }
}

/// Recover tasks left `running` by a previous process before serving starts.
///
/// Logs `tasks: recovered=N` (ids and titles are never printed).
pub(crate) fn recover_tasks_on_start(config: &Config) -> Result<usize, DaemonError> {
    let store = crate::tasks_cli::open_store(&config.data_dir)
        .map_err(|err| DaemonError::storage(format!("tasks: {err}")))?;
    let migration = store
        .migrate_to_current()
        .map_err(|err| DaemonError::storage(format!("tasks migrate: {err}")))?;
    if migration.migrated > 0 {
        eprintln!(
            "tasks: migrated={} backed_up={}",
            migration.migrated, migration.backed_up
        );
    }
    let recovered = store
        .recover_interrupted()
        .map_err(|err| DaemonError::storage(format!("tasks: {err}")))?;
    let count = recovered.len();
    eprintln!("tasks: recovered={count}");
    Ok(count)
}

/// Recover child agent runs left non-terminal by a previous process. In-flight
/// children become explicit `interrupted` states, never false completions.
pub(crate) fn recover_agents_on_start(config: &Config) -> Result<usize, DaemonError> {
    let store = crate::agent_runs::AgentRunStore::new(&config.data_dir)
        .map_err(|err| DaemonError::storage(format!("agents: {err}")))?;
    let recovered = store
        .recover_interrupted()
        .map_err(|err| DaemonError::storage(format!("agents: {err}")))?;
    let count = recovered.len();
    eprintln!("agents: recovered={count}");
    Ok(count)
}

/// Recover workflow nodes left `running` by a previous process.
pub(crate) fn recover_workflows_on_start(config: &Config) -> Result<usize, DaemonError> {
    let count = crate::workflow_cli::recover_on_start(config)
        .map_err(|err| DaemonError::storage(format!("workflows: {err}")))?;
    eprintln!("workflows: recovered={count}");
    Ok(count)
}

/// Sequentially run eligible interrupted/paused tasks after startup recovery.
/// Errors are logged and never propagated so the daemon keeps serving.
pub(crate) async fn auto_resume_tasks(config: &Config, paths: &RuntimePaths) {
    if !config.tasks.auto_resume {
        return;
    }
    let ids = match crate::tasks_cli::auto_resume_ids(&config.data_dir, config.tasks.max_attempts) {
        Ok(ids) => ids,
        Err(err) => {
            eprintln!("tasks: auto-resume scan failed: {err}");
            return;
        }
    };
    if ids.is_empty() {
        return;
    }
    eprintln!("tasks: auto-resume candidates={}", ids.len());
    // Sequential execution is strictly below the 2-concurrent upper bound.
    for id in ids {
        match crate::tasks_cli::run_task(config, paths, &id, false).await {
            Ok(_) => eprintln!("tasks: auto-resume done id={id}"),
            Err(err) => eprintln!("tasks: auto-resume failed id={id}: {err}"),
        }
    }
}

async fn run_daemon_async(
    config: Config,
    config_path: PathBuf,
) -> Result<Vec<String>, DaemonError> {
    let paths = RuntimePaths::from_config(&config);
    paths
        .ensure()
        .map_err(|e| DaemonError::storage(e.to_string()))?;
    recover_tasks_on_start(&config)?;
    recover_agents_on_start(&config)?;
    recover_workflows_on_start(&config)?;
    let status = Arc::new(Mutex::new(StatusSnapshot::new(&config, &config_path)));
    if let Err(err) = write_status(&paths.status_path, &status.lock().unwrap()) {
        return Err(DaemonError::storage(err));
    }

    let bot = build_telegram_bot(&config)?;
    status_update(&status, |s| s.telegram_configured = bot.is_some());

    let (stop_handle, stop_token): (StopHandle, StopToken) = StopToken::new();
    let webhook_stop = Arc::new(AtomicBool::new(false));
    let (outbox_tx, outbox_rx) = mpsc::channel::<OutboxCommand>(64);
    let (turn_tx, turn_rx) = mpsc::channel::<TurnRequest>(config.limits.queue_depth);
    // Coalesced status observer: at most one pending timeline entry per child
    // incident; never a message per token.
    let agent_runs = Arc::new(
        crate::agent_runs::AgentRunManager::open(&config, &paths)
            .map_err(|err| DaemonError::storage(format!("agents: {err}")))?
            .with_observer({
                let outbox_tx = outbox_tx.clone();
                let chat_id = config.telegram.chat_id;
                Arc::new(move |record: &crate::agent_runs::AgentRunRecord| {
                    let now = now_unix();
                    let text = crate::agent_runs::format_agent_summary(record, now);
                    let _ = outbox_tx.try_send(OutboxCommand::Enqueue {
                        chat_id,
                        incident_id: format!("agent:{}", record.id),
                        text,
                        now,
                        coalesce: true,
                    });
                })
            }),
    );

    // Minimal profile: sequential background work, bounded queue depth 1.
    let (background_tx, background_rx) = mpsc::channel::<String>(1);
    let background_cancels = Arc::new(Mutex::new(BTreeMap::new()));
    let (goal_tx, goal_rx) = mpsc::channel::<String>(1);
    let session = Arc::new(Mutex::new("telegram".to_string()));
    let active_cancel = Arc::new(Mutex::new(None::<CancelToken>));
    let progress_settings = Arc::new(Mutex::new(ProgressSettings {
        verbosity: config.channels.telegram.progress,
        streaming: config.channels.telegram.streaming,
    }));
    let controls = Arc::new(Mutex::new(SessionControls::open(
        paths.data_dir.join("session-controls.json"),
    )));
    let prompt_queue = Arc::new(Mutex::new(PromptQueue::new(config.limits.queue_depth)));
    let queue_notify = Arc::new(tokio::sync::Notify::new());
    let active_steer: Arc<Mutex<Option<SteeringBuffer>>> = Arc::new(Mutex::new(None));
    let broker = Arc::new(ApprovalBroker::new(&config, &paths));
    let clarifications = Arc::new(ClarificationBroker::new());
    let voice_prefs = Arc::new(Mutex::new(VoicePrefs::open(
        paths.data_dir.join("telegram-voice-prefs.json"),
    )));
    let refresher =
        crate::semantic_refresh::SemanticRefresher::from_config(&config, &paths).map(Arc::new);

    let mut handles = Vec::new();
    if let Some(notice_bot) = bot.clone() {
        let (notice_tx, mut notice_rx) = mpsc::channel::<ApprovalNotice>(32);
        broker.set_notifier(notice_tx);
        let outbox_tx = outbox_tx.clone();
        let notice_stop = stop_token.clone();
        handles.push(tokio::task::spawn_local(async move {
            let mut notice_stop = notice_stop;
            loop {
                tokio::select! {
                    _ = notice_stop.stopped() => break,
                    maybe = notice_rx.recv() => {
                        let Some(notice) = maybe else { break; };
                        match notice_bot
                            .send_message_with_keyboard(
                                notice.chat_id,
                                &notice.text,
                                &notice.buttons,
                                None,
                            )
                            .await
                        {
                            Ok(_) => {}
                            Err(err) => {
                                eprintln!("notice: approval keyboard delivery failed: {err}");
                                let _ = enqueue_outbox(
                                    &outbox_tx,
                                    notice.chat_id,
                                    format!("approval:{}", notice.nonce),
                                    notice.text,
                                    false,
                                )
                                .await;
                            }
                        }
                    }
                }
            }
        }));
    }

    // Explicit one-shot notices for background tasks interrupted by a restart.
    notify_recovered_tasks(&config, &outbox_tx).await;

    if config.tasks.auto_resume {
        let cfg = config.clone();
        let task_paths = paths.clone();
        handles.push(tokio::task::spawn_local(async move {
            auto_resume_tasks(&cfg, &task_paths).await;
            crate::workflow_cli::auto_resume(&cfg, &task_paths).await;
        }));
    }

    {
        let path = paths.outbox_path.clone();
        let bot_for_outbox = bot.clone();
        let status = status.clone();
        let stop = stop_token.clone();
        handles.push(tokio::task::spawn_local(run_outbox_task(
            path,
            bot_for_outbox,
            outbox_rx,
            status,
            stop,
        )));
    }
    {
        let cfg = config.clone();
        let paths_for_background = paths.clone();
        let tx = outbox_tx.clone();
        let worker_broker = broker.clone();
        let cancels = background_cancels.clone();
        let stop = stop_token.clone();
        handles.push(tokio::task::spawn_local(run_background_task_worker(
            cfg,
            paths_for_background,
            background_rx,
            tx,
            worker_broker,
            cancels,
            stop,
        )));
    }
    {
        let cfg = config.clone();
        let paths_for_goal = paths.clone();
        let tx = outbox_tx.clone();
        let stop = stop_token.clone();
        handles.push(tokio::task::spawn_local(run_goal_worker(
            cfg,
            paths_for_goal,
            goal_rx,
            tx,
            stop,
        )));
    }
    {
        let cfg = config.clone();
        let paths_for_worker = paths.clone();
        let status = status.clone();
        let active_cancel = active_cancel.clone();
        let worker_broker = broker.clone();
        let worker_progress = progress_settings.clone();
        let mcp = crate::mcp::McpRuntime::connect(&config);
        if let Some(runtime) = &mcp {
            for error in runtime.errors() {
                eprintln!("notice: {error}");
            }
        }
        handles.push(tokio::task::spawn_local(run_turn_worker(
            cfg,
            paths_for_worker,
            turn_rx,
            outbox_tx.clone(),
            active_cancel,
            status,
            worker_broker,
            mcp,
            refresher.clone(),
            bot.clone(),
            worker_progress,
            agent_runs.clone(),
            controls.clone(),
            prompt_queue.clone(),
            queue_notify.clone(),
            active_steer.clone(),
            voice_prefs.clone(),
        )));
    }
    {
        let cfg = config.clone();
        let paths_for_sched = paths.clone();
        let status = status.clone();
        let stop = stop_token.clone();
        let tx = outbox_tx.clone();
        let turn = turn_tx.clone();
        handles.push(tokio::task::spawn_local(run_scheduler_task(
            cfg,
            paths_for_sched,
            tx,
            turn,
            status,
            stop,
        )));
    }
    if let Some(bot) = bot.clone() {
        let cfg = config.clone();
        let paths_for_tg = paths.clone();
        let status = status.clone();
        let stop = stop_token.clone();
        let outbox = outbox_tx.clone();
        let turn = turn_tx.clone();
        let session = session.clone();
        let active_cancel = active_cancel.clone();
        let telegram_broker = broker.clone();
        let telegram_progress = progress_settings.clone();
        let background_tx = background_tx.clone();
        let background_cancels = background_cancels.clone();
        let goal_tx = goal_tx.clone();
        let telegram_clarifications = clarifications.clone();
        let telegram_voice_prefs = voice_prefs.clone();
        handles.push(tokio::task::spawn_local(run_telegram_task(
            TelegramTaskArgs {
                config: cfg,
                bot,
                paths: paths_for_tg,
                turn_tx: turn,
                outbox_tx: outbox,
                background_tx,
                background_cancels,
                goal_tx,
                session,
                active_cancel,
                status,
                broker: telegram_broker,
                progress_settings: telegram_progress,
                controls: controls.clone(),
                queue: prompt_queue.clone(),
                queue_notify: queue_notify.clone(),
                active_steer: active_steer.clone(),
                clarifications: telegram_clarifications,
                voice_prefs: telegram_voice_prefs,
                stop,
                agents: agent_runs.clone(),
            },
        )));
    }
    let mut active_channel_names: Vec<String> = Vec::new();
    for (name, channel_cfg) in configured_channels(&config) {
        let token = match read_secret_file(&channel_cfg.token_file) {
            Ok(Some(token)) => token,
            Ok(None) => {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel {name}: token file is missing or empty"))
                });
                continue;
            }
            Err(err) => {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel {name}: {err}"))
                });
                continue;
            }
        };
        let api = match build_chat_api(name, channel_cfg, token) {
            Ok(api) => api,
            Err(err) => {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel {name}: {err}"))
                });
                continue;
            }
        };
        let state_path = paths
            .data_dir
            .join("channels")
            .join(format!("{name}-state.json"));
        let state = match FileChatState::open(state_path) {
            Ok(state) => state,
            Err(err) => {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel {name}: {err}"))
                });
                continue;
            }
        };
        let handler = DaemonChatHandler {
            turn_tx: turn_tx.clone(),
            session: Arc::new(Mutex::new(name.to_string())),
            active_cancel: active_cancel.clone(),
            status: status.clone(),
            broker: broker.clone(),
            channel_name: name.to_string(),
            reply_timeout_secs: config.limits.turn_timeout_secs.saturating_add(10),
            agents: Some(agent_runs.clone()),
            owner: channel_cfg.owner_id.clone(),
            config: config.clone(),
            controls: controls.clone(),
            paths: paths.clone(),
        };
        let service = ChatService::new(
            name.to_string(),
            api,
            Box::new(state),
            Box::new(handler),
            channel_cfg.owner_id.clone(),
            channel_cfg.chat_id.clone(),
        );
        active_channel_names.push(name.to_string());
        let stop = stop_token.clone();
        handles.push(tokio::task::spawn_local(run_channel_task(service, stop)));
    }
    {
        let ctx = ChannelRuntime {
            config: &config,
            paths: &paths,
            status: &status,
            turn_tx: &turn_tx,
            active_cancel: &active_cancel,
            broker: &broker,
            controls: &controls,
            stop: &stop_token,
            webhook_stop: &webhook_stop,
            agent_runs: &agent_runs,
        };
        if let Some(cfg) = &config.channels.whatsapp_cloud {
            if let Err(err) =
                start_whatsapp_cloud_channel(cfg, &ctx, &mut active_channel_names, &mut handles)
            {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel whatsapp_cloud: {err}"))
                });
            }
        }
        if let Some(cfg) = &config.channels.sms {
            if let Err(err) = start_sms_channel(cfg, &ctx, &mut active_channel_names, &mut handles)
            {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel sms: {err}"))
                });
            }
        }
        if let Some(cfg) = &config.channels.google_chat {
            if let Err(err) =
                start_google_chat_channel(cfg, &ctx, &mut active_channel_names, &mut handles)
            {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel google_chat: {err}"))
                });
            }
        }
        if let Some(cfg) = &config.channels.line {
            if let Err(err) = start_line_channel(cfg, &ctx, &mut active_channel_names, &mut handles)
            {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel line: {err}"))
                });
            }
        }
        if let Some(cfg) = &config.channels.teams {
            if let Err(err) =
                start_teams_channel(cfg, &ctx, &mut active_channel_names, &mut handles)
            {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel teams: {err}"))
                });
            }
        }
        if let Some(cfg) = &config.channels.ntfy {
            if let Err(err) = start_ntfy_channel(cfg, &ctx, &mut active_channel_names, &mut handles)
            {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel ntfy: {err}"))
                });
            }
        }
        if let Some(cfg) = &config.channels.irc {
            if let Err(err) = start_irc_channel(cfg, &ctx, &mut active_channel_names, &mut handles)
            {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel irc: {err}"))
                });
            }
        }
        if let Some(cfg) = &config.channels.email {
            if let Err(err) =
                start_email_channel(cfg, &ctx, &mut active_channel_names, &mut handles)
            {
                status_update(&status, |s| {
                    s.last_error = Some(format!("channel email: {err}"))
                });
            }
        }
    }
    start_a2a_and_webui(
        &config,
        &paths,
        &status,
        &webhook_stop,
        &broker,
        refresher.as_ref(),
        &agent_runs,
        &mut handles,
    );
    status_update(&status, |s| {
        s.channels = active_channel_names.clone();
    });
    {
        let mut startup_channels = Vec::new();
        if status
            .lock()
            .map(|s| s.telegram_configured)
            .unwrap_or(false)
        {
            startup_channels.push("telegram".to_string());
        }
        startup_channels.extend(active_channel_names.iter().cloned());
        println!(
            "daemon: channels={} (provider kind={} model={})",
            if startup_channels.is_empty() {
                "none".to_string()
            } else {
                startup_channels.join(",")
            },
            config.provider.kind,
            config.provider.model
        );
    }
    {
        let path = paths.status_path.clone();
        let status = status.clone();
        let stop = stop_token.clone();
        handles.push(tokio::task::spawn_local(run_status_task(
            path, status, stop,
        )));
    }

    wait_for_shutdown().await;
    stop_handle.stop();
    webhook_stop.store(true, Ordering::SeqCst);
    for handle in handles {
        let abort = handle.abort_handle();
        if tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .is_err()
        {
            abort.abort();
        }
    }
    status_update(&status, |s| {
        s.running = false;
        s.telegram_polling = false;
        s.active_turn = false;
    });
    let snapshot = status.lock().map(|s| s.clone()).ok();
    if let Some(snapshot) = snapshot {
        write_status(&paths.status_path, &snapshot).map_err(DaemonError::storage)?;
    }
    Ok(Vec::new())
}

/// Build a current-thread Tokio runtime and run the daemon until ctrl-c/SIGTERM.
pub fn run(config: Config, config_path: &Path) -> Result<Vec<String>, DaemonError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| DaemonError::storage(format!("cannot build runtime: {e}")))?;
    let local = tokio::task::LocalSet::new();
    runtime.block_on(local.run_until(run_daemon_async(config, config_path.to_path_buf())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct FixedTestClock;
    impl Clock for FixedTestClock {
        fn now_secs(&self) -> u64 {
            1_000
        }
    }

    fn test_config(root: &Path) -> Config {
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "/nonexistent/token"
owner_id = 42
chat_id = 77

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4

[[hosts]]
alias = "lab"
url = "https://pve.internalhost.net:8006"
node = "pve"
ca_file = "/etc/pve-ca.pem"
token_file = "/nonexistent/pve-token"
interval_secs = 30
failures_to_open = 5
successes_to_close = 4
"#,
            root.join("data").display(),
            root.join("work").display(),
        );
        Config::parse_str(&text).unwrap()
    }

    #[test]
    fn monitor_builder_honors_host_thresholds() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let host = &config.hosts[0];
        let clock: Arc<dyn Clock + Send + Sync> = Arc::new(FixedTestClock);
        let monitor = build_monitor(host, &paths, clock);
        assert_eq!(monitor.tracker().failures_to_open(), 5);
        assert_eq!(monitor.tracker().successes_to_resolve(), 4);
    }

    #[test]
    fn missing_token_or_secret_file_disables_webhook_channel() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            &config,
            Path::new("/tmp/config.toml"),
        )));
        let (turn_tx, _turn_rx) = mpsc::channel::<TurnRequest>(1);
        let active_cancel = Arc::new(Mutex::new(None::<CancelToken>));
        let controls = Arc::new(Mutex::new(SessionControls::open(
            tmp.path().join("session-controls.json"),
        )));
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let agent_runs =
            Arc::new(crate::agent_runs::AgentRunManager::open(&config, &paths).unwrap());
        let (_stop_handle, stop_token) = StopToken::new();
        let webhook_stop = Arc::new(AtomicBool::new(false));
        let ctx = ChannelRuntime {
            config: &config,
            paths: &paths,
            status: &status,
            turn_tx: &turn_tx,
            active_cancel: &active_cancel,
            broker: &broker,
            controls: &controls,
            stop: &stop_token,
            webhook_stop: &webhook_stop,
            agent_runs: &agent_runs,
        };
        let cfg = WhatsAppCloudConfig {
            phone_number_id: "123".to_string(),
            token_file: tmp.path().join("missing-token"),
            owner_id: "15551230001".to_string(),
            chat_id: "15551230001".to_string(),
            bind: "127.0.0.1:0".to_string(),
            path: "/webhook".to_string(),
            secret_file: tmp.path().join("missing-secret"),
            ca_file: None,
        };
        let mut active = Vec::new();
        let mut handles = Vec::new();
        let err = start_whatsapp_cloud_channel(&cfg, &ctx, &mut active, &mut handles).unwrap_err();
        assert!(
            err.contains("whatsapp_cloud token_file is missing or empty"),
            "{err}"
        );
        assert!(active.is_empty());
        assert!(handles.is_empty());

        // A present token file still leaves the channel disabled when the
        // webhook secret file is missing.
        std::fs::write(&cfg.token_file, "token\n").unwrap();
        let err = start_whatsapp_cloud_channel(&cfg, &ctx, &mut active, &mut handles).unwrap_err();
        assert!(
            err.contains("whatsapp_cloud secret_file is missing or empty"),
            "{err}"
        );
        assert!(active.is_empty());
        assert!(handles.is_empty());
        assert!(required_secret(&tmp.path().join("missing"), "label").is_err());
    }

    #[test]
    fn daemon_start_recovery_marks_running_tasks_interrupted() {
        use pico_store::tasks::{Task, TaskStatus, TaskStore};
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let store = TaskStore::new(crate::tasks_cli::tasks_dir(&config.data_dir)).unwrap();
        let make = |id: &str, status: TaskStatus, attempts: u32| {
            let mut t = Task::new(id, format!("Task {id}"), 100);
            t.status = status;
            t.attempts = attempts;
            t
        };
        store.put(&make("run", TaskStatus::Running, 1)).unwrap();
        store.put(&make("pend", TaskStatus::Pending, 0)).unwrap();

        assert_eq!(recover_tasks_on_start(&config).unwrap(), 1);
        let recovered = store.get("run").unwrap();
        assert_eq!(recovered.status, TaskStatus::Interrupted);
        assert_eq!(recovered.attempts, 2);
        assert_eq!(store.get("pend").unwrap().status, TaskStatus::Pending);
        // Second start recovers nothing.
        assert_eq!(recover_tasks_on_start(&config).unwrap(), 0);
    }

    #[test]
    fn daemon_start_recovery_marks_inflight_agents_interrupted() {
        use crate::agent_runs::{AgentRunRecord, AgentRunStatus, AgentRunStore};
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let store = AgentRunStore::new(&config.data_dir).unwrap();
        let make = |id: &str, status: AgentRunStatus| AgentRunRecord {
            id: id.to_string(),
            parent_id: None,
            session: "sessions/a".to_string(),
            owner: "1".to_string(),
            name: "worker".to_string(),
            task_brief: "task".to_string(),
            status,
            created_at: 100,
            started_at: Some(100),
            updated_at: 100,
            finished_at: if status.is_terminal() {
                Some(100)
            } else {
                None
            },
            turns: 0,
            tool_calls: 0,
            last_tool: None,
            terminal_reason: None,
            result_ref: None,
            result_bytes: 0,
            attempts: 0,
            request_id: None,
            pending_steer: Vec::new(),
            last_steer_seq: 0,
            checkpoint_ref: None,
            resumed: 0,
            spec: None,
        };
        store
            .put(&make("run-active", AgentRunStatus::Running))
            .unwrap();
        store
            .put(&make("run-done", AgentRunStatus::Completed))
            .unwrap();
        assert_eq!(recover_agents_on_start(&config).unwrap(), 1);
        assert_eq!(
            store.get("run-active").unwrap().status,
            AgentRunStatus::Interrupted
        );
        assert_eq!(
            store.get("run-done").unwrap().status,
            AgentRunStatus::Completed
        );
        assert_eq!(recover_agents_on_start(&config).unwrap(), 0);
    }

    #[test]
    fn stale_incident_transitions_are_coalesced_before_delivery() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("outbox.jsonl");
        let mut outbox = DurableOutbox::open(&path).unwrap();
        outbox.enqueue(77, "incident:1", "down at 1", 10).unwrap();
        outbox.enqueue(77, "incident:1", "up at 2", 20).unwrap();
        outbox.enqueue(77, "incident:1", "down at 3", 30).unwrap();
        let merged = coalesce_stale_timelines(&mut outbox).unwrap();
        assert_eq!(merged, 1);
        let active: Vec<_> = outbox
            .records()
            .iter()
            .filter(|r| !r.delivered && !r.superseded)
            .collect();
        assert_eq!(active.len(), 1);
        assert!(active[0].text.contains("down at 1"));
        assert!(active[0].text.contains("down at 3"));
    }

    fn pending_nonce(
        broker: &Arc<ApprovalBroker>,
        config: &Config,
        paths: &RuntimePaths,
        path: &str,
    ) -> String {
        use crate::approvals::GatedWorkspace;
        use pico_agent::ToolExecutor;
        let workspace = crate::run::build_tool_workspace(config, paths).unwrap();
        let mut gated = GatedWorkspace::new(workspace, WriteGate::Broker(broker.clone()), "42");
        let args = serde_json::json!({"path": path, "content": "telegram approved body\n"});
        match gated.execute("write_file", &args.to_string()) {
            pico_agent::ToolOutcome::Denied(reason) => reason
                .split("nonce=")
                .nth(1)
                .expect("denied reason has nonce")
                .split(';')
                .next()
                .unwrap()
                .to_string(),
            other => panic!("expected Denied, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn telegram_handler_approve_and_deny_route_to_approval_broker() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let nonce_ok = pending_nonce(&broker, &config, &paths, "approved-via-telegram.txt");
        let nonce_deny = pending_nonce(&broker, &config, &paths, "denied-via-telegram.txt");
        let _ = broker.drain_notices();

        let (turn_tx, _turn_rx) = mpsc::channel::<TurnRequest>(1);
        let (outbox_tx, mut outbox_rx) = mpsc::channel::<OutboxCommand>(4);
        let (background_tx, _background_rx) = mpsc::channel::<String>(1);
        let (goal_tx, _goal_rx) = mpsc::channel::<String>(1);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            &config,
            Path::new("/tmp/config.toml"),
        )));
        let mut handler = DaemonTelegramHandler {
            config: config.clone(),
            paths: paths.clone(),
            turn_tx,
            outbox_tx,
            background_tx,
            background_cancels: Arc::new(Mutex::new(BTreeMap::new())),
            goal_tx,
            btw_runner: None,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("telegram".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker: broker.clone(),
            voice: config.voice.clone(),
            voice_replies: false,
            clarifications: Arc::new(ClarificationBroker::new()),
            voice_prefs: Arc::new(Mutex::new(VoicePrefs::open(
                paths.data_dir.join("telegram-voice-prefs.json"),
            ))),
            progress_settings: Arc::new(Mutex::new(ProgressSettings::default())),
            agents: None,
            owner: "1".to_string(),
            controls: Arc::new(Mutex::new(SessionControls::open(
                paths.data_dir.join("session-controls.json"),
            ))),
            queue: Arc::new(Mutex::new(PromptQueue::new(4))),
            queue_notify: Arc::new(tokio::sync::Notify::new()),
            active_steer: Arc::new(Mutex::new(None)),
        };

        handler.on_approve(&nonce_ok).await.unwrap();
        match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, chat_id, .. } => {
                assert_eq!(chat_id, 77);
                assert!(
                    text.contains(&format!("approval {nonce_ok} approved")),
                    "{text}"
                );
                assert!(text.contains("executed"), "{text}");
            }
        }
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("work/approved-via-telegram.txt")).unwrap(),
            "telegram approved body\n"
        );

        handler.on_deny(&nonce_deny).await.unwrap();
        match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => {
                assert!(
                    text.contains(&format!("approval {nonce_deny} denied")),
                    "{text}"
                );
                assert!(text.contains("no write was executed"), "{text}");
            }
        }
        assert!(!tmp.path().join("work/denied-via-telegram.txt").exists());
        // Nonces are single-use through the broker.
        assert!(broker.approve("42", &nonce_ok, now_unix()).is_err());
    }

    #[tokio::test]
    async fn telegram_verbose_and_streaming_commands_toggle_settings() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let (turn_tx, _turn_rx) = mpsc::channel::<TurnRequest>(1);
        let (outbox_tx, mut outbox_rx) = mpsc::channel::<OutboxCommand>(8);
        let (background_tx, _background_rx) = mpsc::channel::<String>(1);
        let (goal_tx, _goal_rx) = mpsc::channel::<String>(1);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            &config,
            Path::new("/tmp/config.toml"),
        )));
        let settings = Arc::new(Mutex::new(ProgressSettings::default()));
        let mut handler = DaemonTelegramHandler {
            turn_tx,
            outbox_tx,
            background_tx,
            background_cancels: Arc::new(Mutex::new(BTreeMap::new())),
            goal_tx,
            btw_runner: None,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("telegram".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker,
            voice: config.voice.clone(),
            voice_replies: false,
            clarifications: Arc::new(ClarificationBroker::new()),
            voice_prefs: Arc::new(Mutex::new(VoicePrefs::open(
                paths.data_dir.join("telegram-voice-prefs.json"),
            ))),
            progress_settings: settings.clone(),
            agents: None,
            owner: "1".to_string(),
            config: config.clone(),
            controls: Arc::new(Mutex::new(SessionControls::open(
                paths.data_dir.join("session-controls.json"),
            ))),
            queue: Arc::new(Mutex::new(PromptQueue::new(4))),
            queue_notify: Arc::new(tokio::sync::Notify::new()),
            active_steer: Arc::new(Mutex::new(None)),
            paths: paths.clone(),
        };
        let next_text = |rx: &mut mpsc::Receiver<OutboxCommand>| -> String {
            match rx.try_recv().unwrap() {
                OutboxCommand::Enqueue { text, .. } => text,
            }
        };

        handler
            .on_command(Command::Verbose {
                mode: Some("tools".into()),
            })
            .await
            .unwrap();
        assert!(next_text(&mut outbox_rx).contains("set to tools"));
        assert_eq!(settings.lock().unwrap().verbosity, ProgressVerbosity::Tools);

        handler
            .on_command(Command::Verbose {
                mode: Some("loud".into()),
            })
            .await
            .unwrap();
        assert!(next_text(&mut outbox_rx).contains("usage: /verbose off|summary|tools"));
        assert_eq!(settings.lock().unwrap().verbosity, ProgressVerbosity::Tools);

        handler
            .on_command(Command::Verbose { mode: None })
            .await
            .unwrap();
        assert!(next_text(&mut outbox_rx).contains("progress verbosity: tools"));

        handler
            .on_command(Command::Streaming {
                mode: Some("off".into()),
            })
            .await
            .unwrap();
        assert!(next_text(&mut outbox_rx).contains("set to off"));
        assert!(!settings.lock().unwrap().streaming);
        assert!(!settings.lock().unwrap().enabled());

        handler
            .on_command(Command::Streaming { mode: None })
            .await
            .unwrap();
        assert!(next_text(&mut outbox_rx).contains("streaming progress: off"));
        handler
            .on_command(Command::Streaming {
                mode: Some("on".into()),
            })
            .await
            .unwrap();
        assert!(next_text(&mut outbox_rx).contains("set to on"));
        assert!(settings.lock().unwrap().enabled());
    }

    #[tokio::test]
    async fn refused_media_turn_does_not_consume_attachment_quota() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let (turn_tx, _turn_rx) = mpsc::channel::<TurnRequest>(1);
        let (outbox_tx, mut outbox_rx) = mpsc::channel::<OutboxCommand>(8);
        let (background_tx, _) = mpsc::channel::<String>(1);
        let (goal_tx, _) = mpsc::channel::<String>(1);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            &config,
            Path::new("/tmp/config.toml"),
        )));
        let mut handler = DaemonTelegramHandler {
            turn_tx: turn_tx.clone(),
            outbox_tx,
            background_tx,
            background_cancels: Arc::new(Mutex::new(BTreeMap::new())),
            goal_tx,
            btw_runner: None,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("telegram".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker,
            voice: config.voice.clone(),
            voice_replies: false,
            progress_settings: Arc::new(Mutex::new(ProgressSettings::default())),
            agents: None,
            owner: config.telegram.owner_id.to_string(),
            config: config.clone(),
            paths: paths.clone(),
            clarifications: Arc::new(ClarificationBroker::new()),
            voice_prefs: Arc::new(Mutex::new(VoicePrefs::open(
                paths.data_dir.join("telegram-voice-prefs.json"),
            ))),
            controls: Arc::new(Mutex::new(SessionControls::open(
                paths.data_dir.join("session-controls.json"),
            ))),
            queue: Arc::new(Mutex::new(PromptQueue::new(4))),
            queue_notify: Arc::new(tokio::sync::Notify::new()),
            active_steer: Arc::new(Mutex::new(None)),
        };
        // Fill the single-slot turn queue.
        turn_tx
            .try_send(TurnRequest {
                prompt: "busy".to_string(),
                session: Some("telegram".to_string()),
                notify: TurnNotify::TelegramOutbox {
                    chat_id: config.telegram.chat_id,
                    voice_reply: false,
                },
                retry: false,
                attachments: None,
                scheduled: false,
                schedule_id: None,
                budget_tokens: 0,
            })
            .unwrap();
        for i in 0..3 {
            handler
                .on_media(MediaAttachment {
                    kind: MediaKind::Document,
                    bytes: format!("doc {i}").into_bytes(),
                    filename: format!("doc{i}.txt"),
                    mime: "text/plain".to_string(),
                    caption: None,
                    reply_to_text: None,
                })
                .await
                .unwrap();
        }
        let mut saw_busy = false;
        while let Ok(command) = outbox_rx.try_recv() {
            if format!("{command:?}").contains("turn queue is full") {
                saw_busy = true;
            }
        }
        assert!(saw_busy, "busy reply expected when queue is full");
        let stored = std::fs::read_dir(paths.data_dir.join("attachments"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(stored, 0, "refused media must not consume attachment quota");
        assert!(
            !config.workspace.join("inbox").exists(),
            "refused document must not be copied into the workspace"
        );
    }

    struct FakeSideRunner;

    impl crate::turn_runner::ReadOnlyTurnRunner for FakeSideRunner {
        fn run(&self, prompt: &str) -> Result<String, String> {
            assert!(
                prompt.to_ascii_lowercase().contains("side question"),
                "{prompt}"
            );
            Ok("side answer 42".to_string())
        }
    }

    #[tokio::test]
    async fn telegram_handler_background_task_lifecycle_and_btw() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let (turn_tx, mut turn_rx) = mpsc::channel::<TurnRequest>(1);
        let (outbox_tx, mut outbox_rx) = mpsc::channel::<OutboxCommand>(8);
        let (background_tx, mut background_rx) = mpsc::channel::<String>(1);
        let (goal_tx, mut goal_rx) = mpsc::channel::<String>(1);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            &config,
            Path::new("/tmp/config.toml"),
        )));
        let mut handler = DaemonTelegramHandler {
            turn_tx,
            outbox_tx,
            background_tx,
            background_cancels: Arc::new(Mutex::new(BTreeMap::new())),
            goal_tx,
            btw_runner: Some(Arc::new(FakeSideRunner)),
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("telegram".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker,
            voice: config.voice.clone(),
            voice_replies: false,
            progress_settings: Arc::new(Mutex::new(ProgressSettings::default())),
            agents: None,
            owner: config.telegram.owner_id.to_string(),

            config: config.clone(),
            paths: paths.clone(),
            clarifications: Arc::new(ClarificationBroker::new()),
            voice_prefs: Arc::new(Mutex::new(VoicePrefs::open(
                paths.data_dir.join("telegram-voice-prefs.json"),
            ))),
            controls: Arc::new(Mutex::new(SessionControls::open(
                paths.data_dir.join("session-controls.json"),
            ))),
            queue: Arc::new(Mutex::new(PromptQueue::new(4))),
            queue_notify: Arc::new(tokio::sync::Notify::new()),
            active_steer: Arc::new(Mutex::new(None)),
        };

        // /background creates a task bound to the authorized chat and queues it.
        handler
            .on_command(Command::Background {
                prompt: "Summarize disk".to_string(),
            })
            .await
            .unwrap();
        let reply = match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, chat_id, .. } => {
                assert_eq!(chat_id, 77);
                text
            }
        };
        assert!(reply.contains("background task"), "{reply}");
        let task_id = background_rx.try_recv().unwrap();
        assert!(reply.contains(&task_id), "{reply}");
        let store = crate::tasks_cli::open_store(&config.data_dir).unwrap();
        let task = store.get(&task_id).unwrap();
        assert_eq!(task.notify_chat_id, Some(77));
        assert_eq!(task.status, pico_store::tasks::TaskStatus::Pending);

        // /task status reports it.
        handler
            .on_command(Command::Task {
                action: TaskAction::Status {
                    id: Some(task_id.clone()),
                },
            })
            .await
            .unwrap();
        let reply = match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => text,
        };
        assert!(reply.contains("status=pending"), "{reply}");

        // /task stop marks paused; /task resume re-queues it.
        handler
            .on_command(Command::Task {
                action: TaskAction::Stop {
                    id: task_id.clone(),
                },
            })
            .await
            .unwrap();
        let reply = match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => text,
        };
        assert!(reply.contains("stopped"), "{reply}");
        assert_eq!(
            store.get(&task_id).unwrap().status,
            pico_store::tasks::TaskStatus::Paused
        );
        handler
            .on_command(Command::Task {
                action: TaskAction::Resume {
                    id: task_id.clone(),
                },
            })
            .await
            .unwrap();
        let reply = match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => text,
        };
        assert!(reply.contains("resumed"), "{reply}");
        assert_eq!(background_rx.try_recv().unwrap(), task_id);

        // /btw does not touch the active turn queue and replies via outbox.
        assert!(turn_rx.try_recv().is_err());
        handler
            .on_command(Command::Btw {
                question: "what is 6*7?".to_string(),
            })
            .await
            .unwrap();
        assert!(turn_rx.try_recv().is_err());
        let reply = tokio::time::timeout(Duration::from_secs(5), outbox_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match reply {
            OutboxCommand::Enqueue { text, chat_id, .. } => {
                assert_eq!(chat_id, 77);
                assert!(text.contains("btw: side answer 42"), "{text}");
            }
        }

        // /goal set|status|pause|resume|clear with explicit criteria.
        handler
            .on_command(Command::Goal {
                action: GoalAction::Set {
                    objective: "Ship docs".to_string(),
                    criteria: vec!["tests pass".to_string(), "README updated".to_string()],
                },
            })
            .await
            .unwrap();
        let reply = match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => text,
        };
        assert!(reply.contains("goal "), "{reply}");
        let goal_id = goal_rx.try_recv().unwrap();
        let goal_store = crate::goals_cli::open_store(&config.data_dir).unwrap();
        let goal = goal_store.get(&goal_id).unwrap();
        assert_eq!(goal.criteria.len(), 2);
        assert_eq!(goal.notify_chat_id, Some(77));

        handler
            .on_command(Command::Goal {
                action: GoalAction::Status,
            })
            .await
            .unwrap();
        let reply = match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => text,
        };
        assert!(reply.contains("status=active"), "{reply}");
        assert!(reply.contains("missing: tests pass"), "{reply}");

        handler
            .on_command(Command::Goal {
                action: GoalAction::Pause,
            })
            .await
            .unwrap();
        let reply = match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => text,
        };
        assert!(reply.contains("paused"), "{reply}");
        assert_eq!(
            goal_store.get(&goal_id).unwrap().status,
            pico_store::goals::GoalStatus::Paused
        );

        handler
            .on_command(Command::Goal {
                action: GoalAction::Resume,
            })
            .await
            .unwrap();
        let reply = match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => text,
        };
        assert!(reply.contains("resumed"), "{reply}");
        assert_eq!(goal_rx.try_recv().unwrap(), goal_id);

        handler
            .on_command(Command::Goal {
                action: GoalAction::Clear,
            })
            .await
            .unwrap();
        let reply = match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => text,
        };
        assert!(reply.contains("cleared goal"), "{reply}");
        assert!(goal_store.current().is_none());
    }

    #[tokio::test]
    async fn telegram_agents_command_lists_shows_and_scopes_same_registry() {
        use crate::agent_runs::{AgentRunRecord, AgentRunStatus};
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let manager = Arc::new(crate::agent_runs::AgentRunManager::open(&config, &paths).unwrap());
        let now = now_unix();
        let record = AgentRunRecord {
            id: "run-tg-1".to_string(),
            parent_id: None,
            session: "telegram".to_string(),
            owner: config.telegram.owner_id.to_string(),
            name: "worker".to_string(),
            task_brief: "summarize logs".to_string(),
            status: AgentRunStatus::Running,
            created_at: now,
            started_at: Some(now),
            updated_at: now,
            finished_at: None,
            turns: 1,
            tool_calls: 2,
            last_tool: Some("read_file".to_string()),
            terminal_reason: None,
            result_ref: None,
            result_bytes: 0,
            attempts: 0,
            request_id: None,
            pending_steer: Vec::new(),
            last_steer_seq: 0,
            checkpoint_ref: None,
            resumed: 0,
            spec: None,
        };
        manager.store().put(&record).unwrap();

        let (turn_tx, _turn_rx) = mpsc::channel::<TurnRequest>(1);
        let (outbox_tx, mut outbox_rx) = mpsc::channel::<OutboxCommand>(8);
        let (background_tx, _background_rx) = mpsc::channel::<String>(1);
        let (goal_tx, _goal_rx) = mpsc::channel::<String>(1);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            &config,
            Path::new("/tmp/config.toml"),
        )));
        let mut handler = DaemonTelegramHandler {
            turn_tx,
            outbox_tx,
            background_tx,
            background_cancels: Arc::new(Mutex::new(BTreeMap::new())),
            goal_tx,
            btw_runner: None,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("telegram".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker: Arc::new(ApprovalBroker::new(&config, &paths)),
            config: config.clone(),
            paths: paths.clone(),
            voice: config.voice.clone(),
            voice_replies: false,
            clarifications: Arc::new(ClarificationBroker::new()),
            voice_prefs: Arc::new(Mutex::new(VoicePrefs::open(
                paths.data_dir.join("telegram-voice-prefs.json"),
            ))),
            progress_settings: Arc::new(Mutex::new(ProgressSettings::default())),
            agents: Some(manager.clone()),
            owner: config.telegram.owner_id.to_string(),
            controls: Arc::new(Mutex::new(SessionControls::open(
                paths.data_dir.join("session-controls.json"),
            ))),
            queue: Arc::new(Mutex::new(PromptQueue::new(4))),
            queue_notify: Arc::new(tokio::sync::Notify::new()),
            active_steer: Arc::new(Mutex::new(None)),
        };

        handler
            .on_command(Command::Agents(pico_gateway::AgentsCommand::List {
                offset: 0,
            }))
            .await
            .unwrap();
        match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue {
                text, incident_id, ..
            } => {
                assert_eq!(incident_id, "control:agents");
                assert!(text.contains("run-tg-1"), "{text}");
                assert!(text.contains("status=running"), "{text}");
                assert!(text.contains("last=read_file"), "{text}");
            }
        }

        handler
            .on_command(Command::Agents(pico_gateway::AgentsCommand::Show {
                id: "run-tg-1".to_string(),
            }))
            .await
            .unwrap();
        match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => {
                assert!(text.contains("name: worker"), "{text}");
                assert!(text.contains("status: running"), "{text}");
                assert!(text.contains("task: summarize logs"), "{text}");
                assert!(text.contains("last_tool: read_file"), "{text}");
                // The detail view carries references/metadata only, never a
                // raw reasoning/transcript body.
                assert!(!text.contains("transcript:"), "{text}");
            }
        }

        handler
            .on_command(Command::Agents(pico_gateway::AgentsCommand::Stop {
                id: "run-tg-1".to_string(),
            }))
            .await
            .unwrap();
        match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => {
                assert!(text.contains("stop requested for run-tg-1"), "{text}");
                assert!(text.contains("status=cancelled"), "{text}");
            }
        }
        assert_eq!(
            manager.get("run-tg-1").unwrap().status,
            AgentRunStatus::Cancelled
        );

        // A different session cannot see or stop the run.
        if let Ok(mut guard) = handler.session.lock() {
            *guard = "other-session".to_string();
        }
        handler
            .on_command(Command::Agents(pico_gateway::AgentsCommand::List {
                offset: 0,
            }))
            .await
            .unwrap();
        match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => {
                assert_eq!(text, "no child agents in this session");
            }
        }
    }

    #[tokio::test]
    async fn telegram_handler_model_think_usage_controls_are_per_session() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let controls = Arc::new(Mutex::new(SessionControls::open(
            paths.data_dir.join("session-controls.json"),
        )));
        let (turn_tx, _turn_rx) = mpsc::channel::<TurnRequest>(1);
        let (outbox_tx, mut outbox_rx) = mpsc::channel::<OutboxCommand>(8);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            &config,
            Path::new("/tmp/config.toml"),
        )));
        let mut handler = DaemonTelegramHandler {
            turn_tx,
            outbox_tx,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("session-a".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker: Arc::new(ApprovalBroker::new(&config, &paths)),
            voice: config.voice.clone(),
            voice_replies: false,
            clarifications: Arc::new(ClarificationBroker::new()),
            voice_prefs: Arc::new(Mutex::new(VoicePrefs::open(
                paths.data_dir.join("telegram-voice-prefs.json"),
            ))),
            progress_settings: Arc::new(Mutex::new(ProgressSettings::default())),
            config: config.clone(),
            controls: controls.clone(),
            queue: Arc::new(Mutex::new(PromptQueue::new(4))),
            queue_notify: Arc::new(tokio::sync::Notify::new()),
            active_steer: Arc::new(Mutex::new(None)),
            paths: paths.clone(),
            agents: None,
            owner: config.telegram.owner_id.to_string(),

            background_tx: mpsc::channel::<String>(1).0,
            background_cancels: Arc::new(Mutex::new(BTreeMap::new())),
            goal_tx: mpsc::channel::<String>(1).0,
            btw_runner: None,
        };
        let reply = |rx: &mut mpsc::Receiver<OutboxCommand>| match rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => text,
        };

        handler
            .on_command(Command::Model {
                arg: Some("openai-compatible:switched-model".to_string()),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("model set"));
        assert_eq!(
            controls
                .lock()
                .unwrap()
                .model_override("session-a")
                .unwrap()
                .model,
            "switched-model"
        );

        handler
            .on_command(Command::Think {
                arg: Some("high".to_string()),
            })
            .await
            .unwrap();
        let think = reply(&mut outbox_rx);
        assert!(think.contains("unsupported"), "{think}");
        assert!(controls.lock().unwrap().think_level("session-a").is_none());

        handler
            .on_command(Command::Usage {
                arg: Some("session".to_string()),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("missing"));

        // Switching sessions does not leak the previous session's override.
        handler.on_command(Command::New).await.unwrap();
        assert!(reply(&mut outbox_rx).contains("new session:"));
        let new_session = handler.current_session();
        assert!(controls
            .lock()
            .unwrap()
            .model_override(&new_session)
            .is_none());
        handler
            .on_command(Command::Model { arg: None })
            .await
            .unwrap();
        let current = reply(&mut outbox_rx);
        assert!(current.contains("qwen3-8b-instruct"), "{current}");
        assert!(current.contains("config default"), "{current}");
    }

    #[tokio::test]
    async fn telegram_handler_queue_and_steer_respect_bounds_and_active_turn() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let controls = Arc::new(Mutex::new(SessionControls::open(
            paths.data_dir.join("session-controls.json"),
        )));
        let queue = Arc::new(Mutex::new(PromptQueue::new(2)));
        let queue_notify = Arc::new(tokio::sync::Notify::new());
        let active_steer: Arc<Mutex<Option<SteeringBuffer>>> = Arc::new(Mutex::new(None));
        let (turn_tx, _turn_rx) = mpsc::channel::<TurnRequest>(1);
        let (outbox_tx, mut outbox_rx) = mpsc::channel::<OutboxCommand>(16);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            &config,
            Path::new("/tmp/config.toml"),
        )));
        let mut handler = DaemonTelegramHandler {
            turn_tx,
            outbox_tx,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("session-a".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker: Arc::new(ApprovalBroker::new(&config, &paths)),
            voice: config.voice.clone(),
            voice_replies: false,
            clarifications: Arc::new(ClarificationBroker::new()),
            voice_prefs: Arc::new(Mutex::new(VoicePrefs::open(
                paths.data_dir.join("telegram-voice-prefs.json"),
            ))),
            progress_settings: Arc::new(Mutex::new(ProgressSettings::default())),
            config: config.clone(),
            controls,
            queue: queue.clone(),
            queue_notify,
            active_steer: active_steer.clone(),
            paths: paths.clone(),
            agents: None,
            owner: config.telegram.owner_id.to_string(),

            background_tx: mpsc::channel::<String>(1).0,
            background_cancels: Arc::new(Mutex::new(BTreeMap::new())),
            goal_tx: mpsc::channel::<String>(1).0,
            btw_runner: None,
        };
        let mut reply_index = 0usize;
        let mut reply = |rx: &mut mpsc::Receiver<OutboxCommand>| {
            reply_index += 1;
            match rx.try_recv() {
                Ok(OutboxCommand::Enqueue { text, .. }) => text,
                Err(err) => panic!("missing reply {reply_index}: {err}"),
            }
        };

        handler
            .on_command(Command::Queue(QueueCommand::Add("first".to_string())))
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("queued as #1 at position 1/2"));
        handler
            .on_command(Command::Queue(QueueCommand::Add("second".to_string())))
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("#2"));
        handler
            .on_command(Command::Queue(QueueCommand::Add("third".to_string())))
            .await
            .unwrap();
        let full = reply(&mut outbox_rx);
        assert!(
            full.contains("2/2 pending") && full.contains("rejected"),
            "{full}"
        );

        // Switching the active session does not retarget pending entries.
        handler.on_command(Command::New).await.unwrap();
        assert!(reply(&mut outbox_rx).contains("new session:"));
        assert_eq!(queue.lock().unwrap().list()[0].session, "session-a");

        handler
            .on_command(Command::Queue(QueueCommand::Edit {
                id: 2,
                text: "second edited".to_string(),
            }))
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("#2 updated"));
        handler
            .on_command(Command::Queue(QueueCommand::List))
            .await
            .unwrap();
        let list = reply(&mut outbox_rx);
        assert!(list.contains("#1 [session-a] first"), "{list}");
        assert!(list.contains("#2 [session-a] second edited"), "{list}");
        handler
            .on_command(Command::Queue(QueueCommand::Edit {
                id: 1,
                text: "cannot mutate in-flight".to_string(),
            }))
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("updated"));
        // Pop #1 (in-flight); edits to it are rejected.
        let popped = queue.lock().unwrap().pop_next().unwrap();
        assert_eq!(popped.id, 1);
        handler
            .on_command(Command::Queue(QueueCommand::Edit {
                id: 1,
                text: "mutate in-flight".to_string(),
            }))
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("not found"));
        handler
            .on_command(Command::Queue(QueueCommand::Remove(2)))
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("removed queue entry #2"));
        handler
            .on_command(Command::Queue(QueueCommand::Clear))
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("not cancelled"));

        // Plain text overflow reports the count instead of dropping silently.
        queue
            .lock()
            .unwrap()
            .enqueue("filler-1", "session-a")
            .unwrap();
        queue
            .lock()
            .unwrap()
            .enqueue("filler-2", "session-a")
            .unwrap();
        handler.on_text("overflow text").await.unwrap();
        let busy = reply(&mut outbox_rx);
        assert!(
            busy.contains("turn queue is full") && busy.contains("2/2 pending"),
            "{busy}"
        );
        assert_eq!(
            queue.lock().unwrap().len(),
            2,
            "overflow must not mutate queue"
        );
        queue.lock().unwrap().clear();

        // Steering requires an active turn and a bounded buffer.
        handler
            .on_command(Command::Steer {
                message: Some("early".to_string()),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("no active turn to steer"));
        let buffer: SteeringBuffer = Arc::new(Mutex::new(Vec::new()));
        *active_steer.lock().unwrap() = Some(buffer.clone());
        for index in 0..MAX_STEERING_MESSAGES {
            handler
                .on_command(Command::Steer {
                    message: Some(format!("steer {index}")),
                })
                .await
                .unwrap();
            assert!(reply(&mut outbox_rx).contains("steering queued"));
        }
        handler
            .on_command(Command::Steer {
                message: Some("overflow".to_string()),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("steering buffer full"));
        assert_eq!(buffer.lock().unwrap().len(), MAX_STEERING_MESSAGES);
        // Oversized steering is rejected without touching the buffer.
        handler
            .on_command(Command::Steer {
                message: Some("x".repeat(MAX_STEERING_BYTES + 1)),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("exceeds"));
        assert_eq!(buffer.lock().unwrap().len(), MAX_STEERING_MESSAGES);
    }

    #[tokio::test]
    async fn telegram_handler_sessions_rename_resume_undo_detail() {
        use pico_store::{RecordKind, Store, TerminalState};
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        // Seed a persisted session with one complete turn (as if before reboot).
        {
            let mut store =
                Store::open(&paths.sessions_dir, crate::paths::store_config(&config)).unwrap();
            store
                .append(
                    "persisted-1",
                    1,
                    RecordKind::User,
                    serde_json::json!({"role": "user", "content": "remember the milk"}),
                )
                .unwrap();
            store
                .append(
                    "persisted-1",
                    1,
                    RecordKind::Assistant,
                    serde_json::json!({"role": "assistant", "content": "noted"}),
                )
                .unwrap();
            store
                .commit_turn("persisted-1", 1, TerminalState::Completed)
                .unwrap();
        }
        let controls = Arc::new(Mutex::new(SessionControls::open(
            paths.data_dir.join("session-controls.json"),
        )));
        let (turn_tx, mut turn_rx) = mpsc::channel::<TurnRequest>(4);
        let (outbox_tx, mut outbox_rx) = mpsc::channel::<OutboxCommand>(16);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            &config,
            Path::new("/tmp/config.toml"),
        )));
        let mut handler = DaemonTelegramHandler {
            turn_tx,
            outbox_tx,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("persisted-1".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker: Arc::new(ApprovalBroker::new(&config, &paths)),
            voice: config.voice.clone(),
            voice_replies: false,
            clarifications: Arc::new(ClarificationBroker::new()),
            voice_prefs: Arc::new(Mutex::new(VoicePrefs::open(
                paths.data_dir.join("telegram-voice-prefs.json"),
            ))),
            progress_settings: Arc::new(Mutex::new(ProgressSettings::default())),
            config: config.clone(),
            controls,
            queue: Arc::new(Mutex::new(PromptQueue::new(4))),
            queue_notify: Arc::new(tokio::sync::Notify::new()),
            active_steer: Arc::new(Mutex::new(None)),
            paths: paths.clone(),
            agents: None,
            owner: config.telegram.owner_id.to_string(),

            background_tx: mpsc::channel::<String>(1).0,
            background_cancels: Arc::new(Mutex::new(BTreeMap::new())),
            goal_tx: mpsc::channel::<String>(1).0,
            btw_runner: None,
        };
        let mut reply_index = 0usize;
        let mut reply = |rx: &mut mpsc::Receiver<OutboxCommand>| {
            reply_index += 1;
            match rx.try_recv() {
                Ok(OutboxCommand::Enqueue { text, .. }) => text,
                Err(err) => panic!("missing reply {reply_index}: {err}"),
            }
        };

        handler
            .on_command(Command::Sessions { arg: None })
            .await
            .unwrap();
        let list = reply(&mut outbox_rx);
        assert!(
            list.contains("persisted-1") && list.contains("turns=1"),
            "{list}"
        );
        assert!(
            !list.contains("remember the milk"),
            "list must be metadata only"
        );

        handler
            .on_command(Command::Rename {
                name: Some("Home".to_string()),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("renamed session persisted-1 to Home"));

        // Resume by display alias and reject missing sessions.
        handler
            .on_command(Command::Resume {
                session: Some("home".to_string()),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("resumed session: persisted-1"));
        handler
            .on_command(Command::Resume {
                session: Some("missing-session".to_string()),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("session not found: missing-session"));

        // Retry uses the last user prompt and runs read-only.
        handler.on_command(Command::Retry).await.unwrap();
        assert!(reply(&mut outbox_rx).contains("read-only"));
        let request = turn_rx.try_recv().unwrap();
        assert!(request.retry);
        assert_eq!(request.prompt, "remember the milk");
        assert_eq!(request.session.as_deref(), Some("persisted-1"));

        // Undo appends a reversible marker and states the limitation.
        handler.on_command(Command::Undo).await.unwrap();
        let undo = reply(&mut outbox_rx);
        assert!(undo.contains("undid turn 1"), "{undo}");
        assert!(undo.contains("NOT reverted"), "{undo}");
        handler.on_command(Command::Undo).await.unwrap();
        assert!(reply(&mut outbox_rx).contains("nothing to undo"));

        // Compact now runs the merged PC-21 compaction path; after Undo there
        // are no complete turns left to compact, reported honestly.
        handler.on_command(Command::Compact).await.unwrap();
        let compact = reply(&mut outbox_rx);
        assert!(compact.contains("compact:"), "{compact}");
        assert!(compact.contains("persisted-1"), "{compact}");
    }

    #[tokio::test]
    async fn telegram_dedupe_and_offset_survive_restart() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("telegram-state.json");
        let mut first = FileDedupe::open(path.clone()).unwrap();
        first.record_seen(42).await.unwrap();
        first.set_offset(43).await.unwrap();
        first
            .record_rejection(44, RejectionKind::Unauthorized)
            .await
            .unwrap();
        drop(first);

        // Simulated restart: a replayed update id is still recognized durably.
        let reopened = FileDedupe::open(path).unwrap();
        assert!(reopened.has_seen(42).await.unwrap());
        assert!(!reopened.has_seen(45).await.unwrap());
        assert_eq!(reopened.offset().await.unwrap(), Some(43));
        assert!(reopened.state.rejected.contains(&44));
    }

    #[test]
    fn cancellation_final_reply_is_honest() {
        let partial = crate::run::RunError::new(ExitCode::Policy, "cancelled", "turn cancelled")
            .with_final_text("partial streamed answer");
        let text = telegram_reply_text(Err(partial));
        assert!(text.contains("partial streamed answer"));
        assert!(text.contains("[cancelled]"), "{text}");

        let empty = crate::run::RunError::new(ExitCode::Policy, "cancelled", "turn cancelled")
            .with_final_text("turn cancelled");
        let text = telegram_reply_text(Err(empty));
        assert_eq!(text, "turn cancelled");

        let report = crate::run::RunReport {
            session: "telegram".to_string(),
            turn: 1,
            terminal: "completed".to_string(),
            final_text: "final answer".to_string(),
            limit_explanation: None,
            summary_used: false,
            omitted_turns: 0,
            notices: Vec::new(),
        };
        assert_eq!(telegram_reply_text(Ok(report)), "final answer");
    }

    #[tokio::test]
    async fn telegram_mode_command_and_feature_guard_use_persisted_mode() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let controls = Arc::new(Mutex::new(SessionControls::open(
            paths.data_dir.join("session-controls.json"),
        )));
        let (turn_tx, _turn_rx) = mpsc::channel::<TurnRequest>(1);
        let (outbox_tx, mut outbox_rx) = mpsc::channel::<OutboxCommand>(8);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            &config,
            Path::new("/tmp/config.toml"),
        )));
        let mut handler = DaemonTelegramHandler {
            turn_tx,
            outbox_tx,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("session-a".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker: Arc::new(ApprovalBroker::new(&config, &paths)),
            voice: config.voice.clone(),
            voice_replies: false,
            clarifications: Arc::new(ClarificationBroker::new()),
            voice_prefs: Arc::new(Mutex::new(VoicePrefs::open(
                paths.data_dir.join("telegram-voice-prefs.json"),
            ))),
            progress_settings: Arc::new(Mutex::new(ProgressSettings::default())),
            config: config.clone(),
            controls,
            queue: Arc::new(Mutex::new(PromptQueue::new(4))),
            queue_notify: Arc::new(tokio::sync::Notify::new()),
            active_steer: Arc::new(Mutex::new(None)),
            paths: paths.clone(),
            agents: None,
            owner: config.telegram.owner_id.to_string(),
            background_tx: mpsc::channel::<String>(1).0,
            background_cancels: Arc::new(Mutex::new(BTreeMap::new())),
            goal_tx: mpsc::channel::<String>(1).0,
            btw_runner: None,
        };
        let reply = |rx: &mut mpsc::Receiver<OutboxCommand>| match rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => text,
        };

        handler
            .on_command(Command::Mode {
                args: String::new(),
            })
            .await
            .unwrap();
        let shown = reply(&mut outbox_rx);
        assert!(shown.contains("mode: code"), "{shown}");
        assert!(shown.contains("require_gates: true"), "{shown}");
        assert!(shown.contains("modèle ask: défaut"), "{shown}");

        // /feature hors mode AIDV → garde, aucune mission créée.
        handler
            .on_command(Command::Feature {
                request: "ajouter un export CSV".to_string(),
            })
            .await
            .unwrap();
        assert_eq!(
            reply(&mut outbox_rx),
            crate::aidv_mode::FEATURE_MODE_REQUIRED
        );
        assert!(!paths.data_dir.join("aidv").join("missions").exists());

        handler
            .on_command(Command::Mode {
                args: "aidv".to_string(),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("mode AIDV activé"));
        let repo_key = aidv_repo_root(&config).to_string_lossy().to_string();
        assert_eq!(
            crate::aidv_mode::get_mode(
                &paths.data_dir,
                &config.telegram.owner_id.to_string(),
                &config.telegram.chat_id.to_string(),
                &repo_key,
            ),
            crate::aidv_mode::AidvMode::Aidv
        );
        handler
            .on_command(Command::Mode {
                args: String::new(),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("mode: aidv"));
    }

    #[tokio::test]
    async fn chat_handler_mode_command_and_feature_guard_use_session_as_chat() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let controls = Arc::new(Mutex::new(SessionControls::open(
            paths.data_dir.join("session-controls.json"),
        )));
        let (turn_tx, _turn_rx) = mpsc::channel::<TurnRequest>(1);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            &config,
            Path::new("/tmp/config.toml"),
        )));
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let active_cancel = Arc::new(Mutex::new(None::<CancelToken>));
        let agents = Arc::new(crate::agent_runs::AgentRunManager::open(&config, &paths).unwrap());
        let mut handler = make_chat_handler(
            "slack",
            &config,
            &paths,
            &turn_tx,
            &active_cancel,
            &status,
            &broker,
            &agents,
            &config.telegram.owner_id.to_string(),
            &controls,
        );

        // Garde hors mode AIDV.
        let reply = handler
            .on_command(Command::Feature {
                request: "ajouter un export CSV".to_string(),
            })
            .await
            .unwrap();
        assert_eq!(
            reply.as_deref(),
            Some(crate::aidv_mode::FEATURE_MODE_REQUIRED)
        );
        assert!(!paths.data_dir.join("aidv").join("missions").exists());

        // /mode aidv active pour (owner, session courante, dépôt).
        let activated = handler
            .on_command(Command::Mode {
                args: "aidv".to_string(),
            })
            .await
            .unwrap();
        assert!(
            activated
                .as_deref()
                .is_some_and(|text| text.contains("mode AIDV activé")),
            "{activated:?}"
        );
        let repo_key = aidv_repo_root(&config).to_string_lossy().to_string();
        assert_eq!(
            crate::aidv_mode::get_mode(
                &paths.data_dir,
                &config.telegram.owner_id.to_string(),
                "slack",
                &repo_key,
            ),
            crate::aidv_mode::AidvMode::Aidv
        );
        let shown = handler
            .on_command(Command::Mode {
                args: String::new(),
            })
            .await
            .unwrap();
        assert!(
            shown
                .as_deref()
                .is_some_and(|text| text.contains("mode: aidv")),
            "{shown:?}"
        );
    }

    fn test_telegram_aidv_handler(
        config: &Config,
        paths: &RuntimePaths,
    ) -> (DaemonTelegramHandler, mpsc::Receiver<OutboxCommand>) {
        let controls = Arc::new(Mutex::new(SessionControls::open(
            paths.data_dir.join("session-controls.json"),
        )));
        let (turn_tx, _turn_rx) = mpsc::channel::<TurnRequest>(4);
        let (outbox_tx, outbox_rx) = mpsc::channel::<OutboxCommand>(16);
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            config,
            Path::new("/tmp/config.toml"),
        )));
        let handler = DaemonTelegramHandler {
            turn_tx,
            outbox_tx,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("session-a".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker: Arc::new(ApprovalBroker::new(config, paths)),
            voice: config.voice.clone(),
            voice_replies: false,
            clarifications: Arc::new(ClarificationBroker::new()),
            voice_prefs: Arc::new(Mutex::new(VoicePrefs::open(
                paths.data_dir.join("telegram-voice-prefs.json"),
            ))),
            progress_settings: Arc::new(Mutex::new(ProgressSettings::default())),
            config: config.clone(),
            controls,
            queue: Arc::new(Mutex::new(PromptQueue::new(4))),
            queue_notify: Arc::new(tokio::sync::Notify::new()),
            active_steer: Arc::new(Mutex::new(None)),
            paths: paths.clone(),
            agents: None,
            owner: config.telegram.owner_id.to_string(),
            background_tx: mpsc::channel::<String>(1).0,
            background_cancels: Arc::new(Mutex::new(BTreeMap::new())),
            goal_tx: mpsc::channel::<String>(1).0,
            btw_runner: None,
        };
        (handler, outbox_rx)
    }

    fn test_chat_aidv_handler(
        channel_name: &str,
        config: &Config,
        paths: &RuntimePaths,
    ) -> (DaemonChatHandler, mpsc::Receiver<TurnRequest>) {
        let controls = Arc::new(Mutex::new(SessionControls::open(
            paths.data_dir.join("session-controls.json"),
        )));
        let (turn_tx, turn_rx) = mpsc::channel::<TurnRequest>(4);
        let active_cancel = Arc::new(Mutex::new(None::<CancelToken>));
        let status = Arc::new(Mutex::new(StatusSnapshot::new(
            config,
            Path::new("/tmp/config.toml"),
        )));
        let broker = Arc::new(ApprovalBroker::new(config, paths));
        let agents = Arc::new(crate::agent_runs::AgentRunManager::open(config, paths).unwrap());
        let handler = make_chat_handler(
            channel_name,
            config,
            paths,
            &turn_tx,
            &active_cancel,
            &status,
            &broker,
            &agents,
            &config.telegram.owner_id.to_string(),
            &controls,
        );
        (handler, turn_rx)
    }

    #[tokio::test]
    async fn telegram_aidv_commands_toggle_off_and_model_overrides() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let (mut handler, mut outbox_rx) = test_telegram_aidv_handler(&config, &paths);
        let reply = |rx: &mut mpsc::Receiver<OutboxCommand>| match rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => text,
        };
        let owner = config.telegram.owner_id.to_string();
        let chat = config.telegram.chat_id.to_string();
        let repo_key = aidv_repo_root(&config).to_string_lossy().to_string();

        // /aidv sans argument → bascule AIDV pour cette conversation.
        handler
            .on_command(Command::Aidv {
                args: String::new(),
            })
            .await
            .unwrap();
        let activated = reply(&mut outbox_rx);
        assert!(activated.contains("Mode AIDV activé"), "{activated}");
        assert!(activated.contains(&format!("dépôt {repo_key}")), "{activated}");
        assert_eq!(
            crate::aidv_mode::get_mode(&paths.data_dir, &owner, &chat, &repo_key),
            crate::aidv_mode::AidvMode::Aidv
        );
        // Un autre chat reste Code (isolation par triplet).
        assert_eq!(
            crate::aidv_mode::get_mode(&paths.data_dir, &owner, "999", &repo_key),
            crate::aidv_mode::AidvMode::Code
        );

        // /aidv rejoué → même style « déjà actif ».
        handler
            .on_command(Command::Aidv {
                args: "  ".to_string(),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("déjà actif"));

        // /aidv model → les 4 phases résolues, défaut au départ.
        handler
            .on_command(Command::Aidv {
                args: "model".to_string(),
            })
            .await
            .unwrap();
        let shown = reply(&mut outbox_rx);
        for phase in ["ask", "itemize", "do", "verify"] {
            assert!(shown.contains(&format!("\n{phase}: défaut")), "{shown}");
        }

        // /aidv model ask provider/model → surcharge de la conversation.
        handler
            .on_command(Command::Aidv {
                args: "model ask provider/model".to_string(),
            })
            .await
            .unwrap();
        let set = reply(&mut outbox_rx);
        assert!(set.contains("provider/model"), "{set}");
        assert_eq!(
            crate::aidv_mode::get_phase_override(
                &paths.data_dir,
                &owner,
                &chat,
                &repo_key,
                crate::aidv_mode::AidvPhase::Ask
            ),
            Some("provider/model".to_string())
        );

        // /aidv model signale l'override conversation.
        handler
            .on_command(Command::Aidv {
                args: "model".to_string(),
            })
            .await
            .unwrap();
        let shown = reply(&mut outbox_rx);
        assert!(
            shown.contains("ask: provider/model (override conversation)"),
            "{shown}"
        );
        assert!(shown.contains("do: défaut"), "{shown}");

        // /aidv model reset ask → confirmation, puis « aucun override ».
        handler
            .on_command(Command::Aidv {
                args: "model reset ask".to_string(),
            })
            .await
            .unwrap();
        let reset = reply(&mut outbox_rx);
        assert!(reset.contains("Override du modèle ask supprimé"), "{reset}");
        assert_eq!(
            crate::aidv_mode::get_phase_override(
                &paths.data_dir,
                &owner,
                &chat,
                &repo_key,
                crate::aidv_mode::AidvPhase::Ask
            ),
            None
        );
        handler
            .on_command(Command::Aidv {
                args: "model reset ask".to_string(),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("Aucun override"));

        // Phase inconnue → aide claire, pas de surcharge écrite.
        handler
            .on_command(Command::Aidv {
                args: "model bogus x".to_string(),
            })
            .await
            .unwrap();
        let invalid = reply(&mut outbox_rx);
        assert!(invalid.contains("phase inconnue"), "{invalid}");
        assert!(invalid.contains("usage: /aidv model"), "{invalid}");

        // Les commandes existantes restent routées vers la lecture seule.
        handler
            .on_command(Command::Aidv {
                args: "list".to_string(),
            })
            .await
            .unwrap();
        let listing = reply(&mut outbox_rx);
        assert!(listing.contains("aucune mission"), "{listing}");

        // /aidv off → retour direct, puis déjà désactivé.
        handler
            .on_command(Command::Aidv {
                args: "off".to_string(),
            })
            .await
            .unwrap();
        let off = reply(&mut outbox_rx);
        assert!(
            off.contains("Mode AIDV désactivé (retour au travail direct)"),
            "{off}"
        );
        assert_eq!(
            crate::aidv_mode::get_mode(&paths.data_dir, &owner, &chat, &repo_key),
            crate::aidv_mode::AidvMode::Code
        );
        handler
            .on_command(Command::Aidv {
                args: "off".to_string(),
            })
            .await
            .unwrap();
        assert!(reply(&mut outbox_rx).contains("déjà désactivé"));
    }

    #[tokio::test]
    async fn chat_handler_aidv_commands_use_session_as_chat() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let (mut handler, _turn_rx) = test_chat_aidv_handler("slack", &config, &paths);
        let owner = config.telegram.owner_id.to_string();
        let repo_key = aidv_repo_root(&config).to_string_lossy().to_string();

        // /aidv utilise la session courante (« slack ») comme clé de chat.
        let activated = handler
            .on_command(Command::Aidv {
                args: String::new(),
            })
            .await
            .unwrap();
        assert!(
            activated
                .as_deref()
                .is_some_and(|text| text.contains("Mode AIDV activé")),
            "{activated:?}"
        );
        assert_eq!(
            crate::aidv_mode::get_mode(&paths.data_dir, &owner, "slack", &repo_key),
            crate::aidv_mode::AidvMode::Aidv
        );

        // Surcharge de modèle et affichage via la même clé de conversation.
        handler
            .on_command(Command::Aidv {
                args: "model do openrouter/claude-do".to_string(),
            })
            .await
            .unwrap();
        assert_eq!(
            crate::aidv_mode::get_phase_override(
                &paths.data_dir,
                &owner,
                "slack",
                &repo_key,
                crate::aidv_mode::AidvPhase::Do
            ),
            Some("openrouter/claude-do".to_string())
        );
        let shown = handler
            .on_command(Command::Aidv {
                args: "model".to_string(),
            })
            .await
            .unwrap();
        assert!(
            shown
                .as_deref()
                .is_some_and(|text| text.contains("do: openrouter/claude-do (override conversation)")),
            "{shown:?}"
        );

        // /aidv off depuis le handler chat.
        handler
            .on_command(Command::Aidv {
                args: "off".to_string(),
            })
            .await
            .unwrap();
        assert_eq!(
            crate::aidv_mode::get_mode(&paths.data_dir, &owner, "slack", &repo_key),
            crate::aidv_mode::AidvMode::Code
        );
    }

    #[tokio::test]
    async fn aidv_on_text_intercepts_only_in_aidv_mode() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);

        // Helpers purs : routage et construction des ChatOptions.
        assert!(aidv_should_intercept_text(crate::aidv_mode::AidvMode::Aidv));
        assert!(!aidv_should_intercept_text(crate::aidv_mode::AidvMode::Code));

        let opts = aidv_chat_options(
            &config,
            &paths.data_dir,
            "alice".to_string(),
            "chat-9".to_string(),
            123_456,
        );
        assert_eq!(opts.store_root, paths.data_dir.join("aidv"));
        assert_eq!(opts.repo_root, aidv_repo_root(&config));
        assert_eq!(
            opts.worktree_root,
            aidv_worktree_root(&config, &paths.data_dir)
        );
        assert_eq!(opts.repo_root, config.workspace);
        assert_eq!(opts.repo_label, aidv_repo_label(&config.workspace));
        assert_eq!(opts.owner, "alice");
        assert_eq!(opts.chat, "chat-9");
        assert_eq!(opts.mission_prefix, "M");
        assert_eq!(opts.max_attempts, crate::aidv_flow::AIDV_MAX_ATTEMPTS);
        assert_eq!(opts.require_gates, config.aidv.require_gates);
        assert_eq!(opts.now_epoch_secs, 123_456);

        // worktree_root configuré (relatif → résolu sous data_dir).
        let mut custom = config.clone();
        custom.aidv.worktree_root = Some("wt-custom".to_string());
        let custom_opts =
            aidv_chat_options(&custom, &paths.data_dir, "alice".into(), "chat-9".into(), 1);
        assert_eq!(custom_opts.worktree_root, paths.data_dir.join("wt-custom"));
        custom.aidv.worktree_root = Some(tmp.path().join("abs-wt").display().to_string());
        let abs_opts =
            aidv_chat_options(&custom, &paths.data_dir, "alice".into(), "chat-9".into(), 1);
        assert_eq!(abs_opts.worktree_root, tmp.path().join("abs-wt"));

        // Handler Telegram : en mode Code, le texte part dans la file normale.
        let (mut telegram, mut outbox_rx) = test_telegram_aidv_handler(&config, &paths);
        let replies = telegram.on_text("travail direct").await.unwrap();
        assert!(replies.is_empty(), "{replies:?}");
        assert_eq!(telegram.queue.lock().unwrap().len(), 1);

        // Mode AIDV activé pour les clés du handler (owner, chat_id, dépôt).
        telegram
            .on_command(Command::Aidv {
                args: String::new(),
            })
            .await
            .unwrap();
        match outbox_rx.try_recv().unwrap() {
            OutboxCommand::Enqueue { text, .. } => {
                assert!(text.contains("Mode AIDV activé"), "{text}");
            }
        }
        // Le texte libre est intercepté : réponse AIDV, aucun tour mis en file.
        // (Le workspace de test n'est pas un dépôt git → erreur immédiate sans
        // appel modèle réel.)
        let replies = telegram.on_text("bonjour").await.unwrap();
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert!(replies[0].starts_with("AIDV:"), "{replies:?}");
        assert_eq!(telegram.queue.lock().unwrap().len(), 1);
        // Le store a pu être ouvert, mais aucune mission n'est créée (échec git
        // avant l'appel modèle Ask).
        let mission_files = std::fs::read_dir(paths.data_dir.join("aidv").join("missions"))
            .map(|entries| entries.flatten().count())
            .unwrap_or(0);
        assert_eq!(mission_files, 0);

        // Handler chat : en mode Code, le texte part dans turn_tx comme avant.
        let (mut chat, mut turn_rx) = test_chat_aidv_handler("slack", &config, &paths);
        let task = tokio::spawn(async move { chat.on_text("hello direct").await });
        let request = tokio::time::timeout(Duration::from_secs(5), turn_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request.prompt, "hello direct");
        let TurnNotify::ChatReply { reply } = request.notify else {
            panic!("réponse ChatReply attendue");
        };
        reply.send("réponse normale".to_string()).unwrap();
        let replies = task.await.unwrap().unwrap();
        assert_eq!(replies, vec!["réponse normale".to_string()]);

        // Handler chat : en mode AIDV, le texte est intercepté et aucun tour
        // direct n'est envoyé à turn_tx.
        let (mut chat, mut turn_rx) = test_chat_aidv_handler("slack", &config, &paths);
        let activated = chat
            .on_command(Command::Aidv {
                args: String::new(),
            })
            .await
            .unwrap();
        assert!(
            activated
                .as_deref()
                .is_some_and(|text| text.contains("Mode AIDV activé")),
            "{activated:?}"
        );
        let replies = chat.on_text("bonjour AIDV").await.unwrap();
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert!(replies[0].starts_with("AIDV:"), "{replies:?}");
        assert!(turn_rx.try_recv().is_err(), "aucun tour direct en mode AIDV");
    }
}

#[cfg(test)]
mod bot_menu_tests {
    #[test]
    fn published_telegram_menu_matches_supported_commands() {
        let features = pico_gateway::CommandFeatures::default();
        let menu = pico_gateway::command_menu_entries(&features);
        for (name, description) in pico_wire::telegram::BOT_COMMANDS {
            assert!(!description.is_empty(), "{name} needs a description");
            let cmd = pico_gateway::telegram::command::parse_command(&format!("/{name}"))
                .expect("menu command must parse");
            assert!(
                !matches!(cmd, pico_gateway::telegram::Command::Unknown(_)),
                "/{name} is published in the Telegram menu but not handled"
            );
        }
        assert!(pico_wire::telegram::BOT_COMMANDS
            .iter()
            .any(|(n, _)| *n == "status"));
        // The wire default table and the gateway registry stay in sync.
        let registry: Vec<(String, String)> = menu;
        let wire: Vec<(String, String)> = pico_wire::telegram::BOT_COMMANDS
            .iter()
            .map(|(n, d)| (n.to_string(), d.to_string()))
            .collect();
        assert_eq!(registry, wire, "BOT_COMMANDS drifted from command registry");
    }
}
