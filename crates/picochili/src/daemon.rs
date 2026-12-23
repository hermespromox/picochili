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
    chunk_text, parse_retry_after, progress_loop, AlertPayload, AlertSink, BoxFuture, Clock,
    Command, DedupeStore, DurableOutbox, DurableRecord, GoalAction, Job, JobKind, MonitorService,
    Probe, ProbeOutcome, ProgressEvent, ProgressHandle, ProgressOutcome, ProgressSettings,
    ProgressVerbosity, RejectionKind, Schedule, Scheduler, SchedulerHandler, SchedulerService,
    SchedulerState, SpendCap, StopHandle, StopToken, TaskAction, TelegramApi, TelegramHandler,
    TelegramService, Tokens, DEFAULT_EDIT_INTERVAL, DEFAULT_FINALIZE_TIMEOUT,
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
use crate::approvals::{ApprovalBroker, WriteGate};
use crate::config::{
    ChannelConfig, Config, EmailChannelConfig, GoogleChatConfig, HostConfig, IrcChannelConfig,
    LineConfig, NtfyConfig, SmsConfig, TeamsConfig, WhatsAppCloudConfig,
};
use crate::exit::ExitCode;
use crate::mcp::McpRuntime;
use crate::paths::{
    generate_session_id, now_unix, read_secret_file, validate_session_id, RuntimePaths,
};
use crate::probe_cli::{gateway_outcome, run_host_probe};
use crate::run::{execute_turn_events, TurnEvent, TurnExtras};
use crate::status::{write_status, StatusSnapshot};
use crate::turn_runner::{DaemonTurnRunner, ReadOnlyTurnRunner};
use crate::webui_web::build_webui_with_broker_and_agents;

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
            bot.edit_message_text(chat_id, message_id, &text)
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

    fn set_my_commands(&self) -> BoxFuture<'_, Result<(), String>> {
        let bot = self.bot.clone();
        Box::pin(async move {
            bot.set_my_commands()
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

struct DaemonTelegramHandler {
    turn_tx: mpsc::Sender<TurnRequest>,
    outbox_tx: mpsc::Sender<OutboxCommand>,
    background_tx: mpsc::Sender<String>,
    background_cancels: Arc<Mutex<BTreeMap<String, CancelToken>>>,
    goal_tx: mpsc::Sender<String>,
    config: Config,
    paths: RuntimePaths,
    btw_runner: Option<Arc<dyn ReadOnlyTurnRunner>>,
    chat_id: i64,
    session: Arc<Mutex<String>>,
    active_cancel: Arc<Mutex<Option<CancelToken>>>,
    status: Arc<Mutex<StatusSnapshot>>,
    broker: Arc<ApprovalBroker>,
    voice: crate::config::VoiceConfig,
    voice_replies: bool,
    progress_settings: Arc<Mutex<ProgressSettings>>,
    agents: Option<Arc<crate::agent_runs::AgentRunManager>>,
    owner: String,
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
        let request = TurnRequest {
            prompt,
            session: Some(session),
            notify: TurnNotify::TelegramOutbox {
                chat_id: self.chat_id,
                voice_reply: false,
            },
            scheduled: false,
            schedule_id: None,
            budget_tokens: 0,
        };
        let turn_tx = self.turn_tx.clone();
        let outbox_tx = self.outbox_tx.clone();
        let chat_id = self.chat_id;
        Box::pin(async move {
            match turn_tx.try_send(request) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    let busy = "PicoChili is busy: the turn queue is full. Health checks continue.";
                    let _ = enqueue_outbox(&outbox_tx, chat_id, "control:busy", busy, false).await;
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
                }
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
        let cron_config = self.config.clone();
        let cron_paths = self.paths.clone();
        let cron_turn_tx = self.turn_tx.clone();
        let tasks_config = self.config.clone();
        let tasks_paths = self.paths.clone();
        let tasks_turn_tx = self.turn_tx.clone();
        let compact_config = self.config.clone();
        let compact_paths = self.paths.clone();
        let broker = self.broker.clone();
        Box::pin(async move {
            let (incident, reply): (String, String) = match command {
                Command::Status => ("control:status".to_string(), summary),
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
                Command::Resume { session } => match session {
                    Some(id) => match validate_session_id(&id) {
                        Ok(()) => {
                            if let Ok(mut guard) = session_handle.lock() {
                                *guard = id.clone();
                            }
                            (
                                "control:resume".to_string(),
                                format!("resumed session: {id}"),
                            )
                        }
                        Err((_, _, message)) => (
                            "control:resume".to_string(),
                            format!("error: {message}"),
                        ),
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
                Command::Update => {
                    let text = tokio::task::spawn_blocking(crate::update::check_summary_for_chat)
                        .await
                        .unwrap_or_else(|error| {
                            format!("update check failed: {error} (system not modified)")
                        });
                    ("control:update".to_string(), text)
                }
                Command::ToolsList => ("control:tools".to_string(), broker.tools_report(None)),
                Command::ToolsShow { name } => {
                    ("control:tools".to_string(), broker.tools_report(Some(&name)))
                }
                Command::Help => (
                    "control:help".to_string(),
                    "PicoChili commands: /status /cancel /new /resume [id] /help /update /verbose /streaming /compact /memory /skills /tools [list|show <name>] /agents [list|show|stop|steer|resume] (also /background <prompt> /btw <question> /task status|stop|resume [id] /goal set|status|pause|resume|clear /cron list|add|update|pause|resume|run|remove /tasks board|show|run|block|unblock|approve|deny)".to_string(),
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
        let voice_replies = self.voice_replies && voice.configured();
        let session = self.current_session();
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
            };
            match turn_tx.try_send(request) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    let _ = enqueue_outbox(
                        &outbox_tx,
                        chat_id,
                        "control:busy",
                        "PicoChili is busy: the turn queue is full. Health checks continue.",
                        false,
                    )
                    .await;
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
                }
            }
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
        };
        let turn_tx = self.turn_tx.clone();
        let timeout = Duration::from_secs(self.reply_timeout_secs.max(1));
        Box::pin(async move {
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
        let agents = self.agents.clone();
        let owner = self.owner.clone();
        let cron_config = self.config.clone();
        let cron_paths = self.paths.clone();
        let cron_turn_tx = self.turn_tx.clone();
        let compact_config = self.config.clone();
        let compact_paths = self.paths.clone();
        let broker = self.broker.clone();
        Box::pin(async move {
            let reply = match command {
                Command::Status => summary,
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
                Command::Resume { session } => match session {
                    Some(id) => match validate_session_id(&id) {
                        Ok(()) => {
                            if let Ok(mut guard) = session_handle.lock() {
                                *guard = id.clone();
                            }
                            format!("resumed session: {id}")
                        }
                        Err((_, _, message)) => format!("error: {message}"),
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
                Command::Update => {
                    tokio::task::spawn_blocking(crate::update::check_summary_for_chat)
                        .await
                        .unwrap_or_else(|error| {
                            format!("update check failed: {error} (system not modified)")
                        })
                }
                Command::ToolsList => broker.tools_report(None),
                Command::ToolsShow { name } => broker.tools_report(Some(&name)),
                Command::Help => {
                    "PicoChili commands: /status /cancel /new /resume [id] /help /update /verbose /streaming /compact /memory /skills /tools [list|show <name>] /agents [list|show|stop|steer|resume] /cron /tasks".to_string()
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
        turn_tx,
        outbox_tx,
        background_tx,
        background_cancels,
        goal_tx,
        config: config.clone(),
        paths: paths.clone(),
        btw_runner: None,
        chat_id: config.telegram.chat_id,
        session,
        active_cancel,
        status: status.clone(),
        broker,
        voice: config.voice.clone(),
        voice_replies: config.channels.telegram.voice_replies,
        progress_settings,
        agents: Some(agents),
        owner: config.telegram.owner_id.to_string(),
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
    // Publish the bot command menu (best effort; polling works without it).
    if let Err(err) = api.set_my_commands().await {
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
            bot.edit_message_text(chat_id, message_id, &text)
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
) {
    while let Some(request) = rx.recv().await {
        let cancel = CancelToken::new();
        if let Ok(mut guard) = active_cancel.lock() {
            *guard = Some(cancel.clone());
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
            }
        } else {
            TurnExtras {
                attachments: None,
                mcp: mcp.clone(),
                preconnected_mcp: true,
                channel: "daemon".to_string(),
                refresh: refresh.clone(),
                step_hooks: None,
                agent_runs: Some(Arc::clone(&agent_runs)),
            }
        };
        let scoped_config;
        let (turn_config, write_gate) = if scheduled {
            scoped_config = crate::cron_cli::scheduled_config(&config, budget_tokens);
            (&scoped_config, WriteGate::Denied)
        } else {
            (&config, WriteGate::Broker(broker.clone()))
        };
        let result = {
            let mut on_event = |event: TurnEvent| {
                if let Some(progress) = &progress {
                    let compact = match event {
                        TurnEvent::TextDelta(delta) => ProgressEvent::TextDelta(delta),
                        TurnEvent::ToolStarted { name } => ProgressEvent::ToolStarted(name),
                        TurnEvent::ToolSucceeded { name } => ProgressEvent::ToolSucceeded(name),
                        TurnEvent::ToolFailed { name } => ProgressEvent::ToolFailed(name),
                    };
                    progress.push(compact);
                }
            };
            execute_turn_events(
                turn_config,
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
        if let Ok(mut guard) = active_cancel.lock() {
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
        for (chat_id, notice) in broker.drain_notices() {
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
                let text = telegram_reply_text(result);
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
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = ctrl_c => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = ctrl_c.await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = ctrl_c.await;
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
    let broker = Arc::new(ApprovalBroker::new(&config, &paths));
    let refresher =
        crate::semantic_refresh::SemanticRefresher::from_config(&config, &paths).map(Arc::new);

    let mut handles = Vec::new();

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
            turn_tx,
            outbox_tx,
            background_tx,
            background_cancels: Arc::new(Mutex::new(BTreeMap::new())),
            goal_tx,
            config: config.clone(),
            paths: paths.clone(),
            btw_runner: None,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("telegram".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker: broker.clone(),
            voice: config.voice.clone(),
            voice_replies: false,
            progress_settings: Arc::new(Mutex::new(ProgressSettings::default())),
            agents: None,
            owner: "1".to_string(),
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
            config: config.clone(),
            paths: paths.clone(),
            btw_runner: None,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("telegram".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker,
            voice: config.voice.clone(),
            voice_replies: false,
            progress_settings: settings.clone(),
            agents: None,
            owner: "1".to_string(),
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
            config: config.clone(),
            paths: paths.clone(),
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
            config: config.clone(),
            paths: paths.clone(),
            btw_runner: None,
            chat_id: config.telegram.chat_id,
            session: Arc::new(Mutex::new("telegram".to_string())),
            active_cancel: Arc::new(Mutex::new(None)),
            status,
            broker: Arc::new(ApprovalBroker::new(&config, &paths)),
            voice: config.voice.clone(),
            voice_replies: false,
            progress_settings: Arc::new(Mutex::new(ProgressSettings::default())),
            agents: Some(manager.clone()),
            owner: config.telegram.owner_id.to_string(),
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
}

#[cfg(test)]
mod bot_menu_tests {
    #[test]
    fn published_telegram_menu_matches_supported_commands() {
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
    }
}
