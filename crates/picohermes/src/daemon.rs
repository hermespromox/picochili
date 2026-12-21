//! Continuous daemon: Telegram polling, durable outbox delivery, deterministic
//! Proxmox monitoring, scheduling and a bounded single-turn model worker.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pico_agent::CancelToken;
use pico_gateway::chat::{ChatHandler, ChatService};
use pico_gateway::{
    chunk_text, parse_retry_after, AlertPayload, AlertSink, BoxFuture, Clock, Command, DedupeStore,
    DurableOutbox, DurableRecord, Job, JobKind, MonitorService, Probe, ProbeOutcome, RejectionKind,
    Schedule, Scheduler, SchedulerHandler, SchedulerService, SchedulerState, SpendCap, StopHandle,
    StopToken, TelegramApi, TelegramHandler, TelegramService, Tokens,
};
use pico_wire::telegram::Bot;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::oneshot;

use crate::adapters::{build_chat_api, http_client_with_ca, FileChatState};
use crate::approvals::{ApprovalBroker, WriteGate};
use crate::config::{ChannelConfig, Config, HostConfig};
use crate::exit::ExitCode;
use crate::paths::{
    generate_session_id, now_unix, read_secret_file, validate_session_id, RuntimePaths,
};
use crate::probe_cli::{gateway_outcome, run_host_probe};
use crate::run::execute_turn_with;
use crate::status::{write_status, StatusSnapshot};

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
}

struct DaemonTelegramHandler {
    turn_tx: mpsc::Sender<TurnRequest>,
    outbox_tx: mpsc::Sender<OutboxCommand>,
    chat_id: i64,
    session: Arc<Mutex<String>>,
    active_cancel: Arc<Mutex<Option<CancelToken>>>,
    status: Arc<Mutex<StatusSnapshot>>,
    broker: Arc<ApprovalBroker>,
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
            return "PicoHermes status unavailable".to_string();
        };
        format!(
            "PicoHermes state={} model_turns={} telegram={} hosts={} active_turn={} queued={}/{}",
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
            },
        };
        let turn_tx = self.turn_tx.clone();
        let outbox_tx = self.outbox_tx.clone();
        let chat_id = self.chat_id;
        Box::pin(async move {
            match turn_tx.try_send(request) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    let busy =
                        "PicoHermes is busy: the turn queue is full. Health checks continue.";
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
        let summary = self.status_summary();
        let current = self.current_session();
        Box::pin(async move {
            let (incident, reply) = match command {
                Command::Status => ("control:status", summary),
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
                        "control:cancel",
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
                    ("control:new", format!("new session: {fresh}"))
                }
                Command::Resume { session } => match session {
                    Some(id) => match validate_session_id(&id) {
                        Ok(()) => {
                            if let Ok(mut guard) = session_handle.lock() {
                                *guard = id.clone();
                            }
                            ("control:resume", format!("resumed session: {id}"))
                        }
                        Err((_, _, message)) => ("control:resume", format!("error: {message}")),
                    },
                    None => ("control:resume", format!("current session: {current}")),
                },
                Command::Help => (
                    "control:help",
                    "PicoHermes commands: /status /cancel /new /resume [id] /help".to_string(),
                ),
                Command::Unknown(name) => (
                    "control:unknown",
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
            return "PicoHermes status unavailable".to_string();
        };
        format!(
            "PicoHermes state={} model_turns={} telegram={} hosts={} active_turn={} queued={}/{}",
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
        };
        let turn_tx = self.turn_tx.clone();
        let timeout = Duration::from_secs(self.reply_timeout_secs.max(1));
        Box::pin(async move {
            match turn_tx.try_send(request) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    return Ok(vec![
                        "PicoHermes is busy: the turn queue is full. Health checks continue."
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
        Box::pin(async move {
            let reply = match command {
                Command::Status => summary,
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
                Command::Help => {
                    "PicoHermes commands: /status /cancel /new /resume [id] /help".to_string()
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
    session: Arc<Mutex<String>>,
    active_cancel: Arc<Mutex<Option<CancelToken>>>,
    status: Arc<Mutex<StatusSnapshot>>,
    broker: Arc<ApprovalBroker>,
    stop: StopToken,
}

async fn run_telegram_task(args: TelegramTaskArgs) {
    let TelegramTaskArgs {
        config,
        bot,
        paths,
        turn_tx,
        outbox_tx,
        session,
        active_cancel,
        status,
        broker,
        stop,
    } = args;
    let mut stop = stop;
    let clock: Arc<dyn Clock + Send + Sync> = Arc::new(SystemClock);
    let mut service =
        TelegramService::new(config.telegram.owner_id, config.telegram.chat_id, clock)
            .with_poll_timeout(25)
            .with_backoff(1, 5);
    let api = BotApi { bot };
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
        chat_id: config.telegram.chat_id,
        session,
        active_cancel,
        status: status.clone(),
        broker,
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
                    let Some(prompt) = daily_prompt.clone() else {
                        return Ok(());
                    };
                    let request = TurnRequest {
                        prompt,
                        session: Some("scheduler".to_string()),
                        notify: TurnNotify::None,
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
    };
    loop {
        if stop.is_stopped() {
            break;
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

async fn run_turn_worker(
    config: Config,
    paths: RuntimePaths,
    mut rx: mpsc::Receiver<TurnRequest>,
    outbox_tx: mpsc::Sender<OutboxCommand>,
    active_cancel: Arc<Mutex<Option<CancelToken>>>,
    status: Arc<Mutex<StatusSnapshot>>,
    broker: Arc<ApprovalBroker>,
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
        let result = execute_turn_with(
            &config,
            &paths,
            request.session.as_deref(),
            &request.prompt,
            Some(cancel),
            WriteGate::Broker(broker.clone()),
        )
        .await;
        if let Ok(mut guard) = active_cancel.lock() {
            *guard = None;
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
            TurnNotify::TelegramOutbox { chat_id } => {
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
                let text = match result {
                    Ok(report) => report.final_text,
                    Err(err) => err
                        .final_text
                        .unwrap_or_else(|| format!("error: {}", err.message)),
                };
                let _ = enqueue_outbox(
                    &outbox_tx,
                    chat_id,
                    format!("turn:{}", now_unix()),
                    text,
                    false,
                )
                .await;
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

async fn run_daemon_async(
    config: Config,
    config_path: PathBuf,
) -> Result<Vec<String>, DaemonError> {
    let paths = RuntimePaths::from_config(&config);
    paths
        .ensure()
        .map_err(|e| DaemonError::storage(e.to_string()))?;
    let status = Arc::new(Mutex::new(StatusSnapshot::new(&config, &config_path)));
    if let Err(err) = write_status(&paths.status_path, &status.lock().unwrap()) {
        return Err(DaemonError::storage(err));
    }

    let bot = build_telegram_bot(&config)?;
    status_update(&status, |s| s.telegram_configured = bot.is_some());

    let (stop_handle, stop_token): (StopHandle, StopToken) = StopToken::new();
    let (outbox_tx, outbox_rx) = mpsc::channel::<OutboxCommand>(64);
    let (turn_tx, turn_rx) = mpsc::channel::<TurnRequest>(config.limits.queue_depth);
    let session = Arc::new(Mutex::new("telegram".to_string()));
    let active_cancel = Arc::new(Mutex::new(None::<CancelToken>));
    let broker = Arc::new(ApprovalBroker::new(&config, &paths));

    let mut handles = Vec::new();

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
        let paths_for_worker = paths.clone();
        let status = status.clone();
        let active_cancel = active_cancel.clone();
        let worker_broker = broker.clone();
        handles.push(tokio::task::spawn_local(run_turn_worker(
            cfg,
            paths_for_worker,
            turn_rx,
            outbox_tx.clone(),
            active_cancel,
            status,
            worker_broker,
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
        handles.push(tokio::task::spawn_local(run_telegram_task(
            TelegramTaskArgs {
                config: cfg,
                bot,
                paths: paths_for_tg,
                turn_tx: turn,
                outbox_tx: outbox,
                session,
                active_cancel,
                status,
                broker: telegram_broker,
                stop,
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
}
