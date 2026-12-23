#![allow(dead_code)]

use pico_gateway::{
    AlertPayload, AlertSink, BoxFuture, CallbackQuery, CallbackResponse, CheckStatus, Clock,
    Command, DedupeStore, Dimension, MediaAttachment, MediaKind, Probe, ProbeOutcome,
    RejectionKind, TelegramApi, TelegramHandler,
};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub const OWNER: i64 = 42;
pub const CHAT: i64 = 77;

pub struct TestClock(AtomicU64);
impl TestClock {
    pub fn new(v: u64) -> Self {
        Self(AtomicU64::new(v))
    }
    pub fn set(&self, v: u64) {
        self.0.store(v, Ordering::SeqCst);
    }
    pub fn advance(&self, secs: u64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}
impl Clock for TestClock {
    fn now_secs(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
pub struct FakeApi {
    updates: Mutex<VecDeque<Result<Vec<Value>, String>>>,
    calls: Mutex<Vec<(Option<i64>, u64, usize)>>,
    pub sent: Mutex<Vec<(i64, String)>>,
    send_results: Mutex<VecDeque<Result<Value, String>>>,
    pub get_file_results: Mutex<Option<Result<Value, String>>>,
    pub download_results: Mutex<Option<Result<Vec<u8>, String>>>,
    pub get_file_calls: Mutex<Vec<String>>,
    pub download_calls: Mutex<Vec<(String, usize)>>,
    pub callback_answers: Mutex<Vec<(String, Option<String>, bool)>>,
    pub edits: Mutex<Vec<(i64, i64, String)>>,
    pub keyboards: Mutex<Vec<KeyboardCall>>,
}

pub type KeyboardCall = (i64, String, Vec<Vec<(String, String)>>);

impl FakeApi {
    pub fn push_updates(&self, result: Result<Vec<Value>, String>) {
        self.updates.lock().unwrap().push_back(result);
    }
    pub fn push_send(&self, result: Result<Value, String>) {
        self.send_results.lock().unwrap().push_back(result);
    }
    pub fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl TelegramApi for FakeApi {
    fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_secs: u64,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push((offset, timeout_secs, limit));
            self.updates
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(Vec::new()))
        })
    }
    fn send_message(&self, chat_id: i64, text: &str) -> BoxFuture<'_, Result<Value, String>> {
        let text = text.to_string();
        Box::pin(async move {
            self.sent.lock().unwrap().push((chat_id, text));
            self.send_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(json!({"ok": true})))
        })
    }

    fn get_file(&self, file_id: &str) -> BoxFuture<'_, Result<Value, String>> {
        let result = {
            self.get_file_calls
                .lock()
                .unwrap()
                .push(file_id.to_string());
            self.get_file_results
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| {
                    Ok(json!({
                        "file_id": file_id,
                        "file_path": "voice/file_1.oga",
                    }))
                })
        };
        Box::pin(async move { result })
    }

    fn download_file(
        &self,
        file_path: &str,
        max_bytes: usize,
    ) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        let result = {
            self.download_calls
                .lock()
                .unwrap()
                .push((file_path.to_string(), max_bytes));
            self.download_results
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| Ok(b"OggS".to_vec()))
        };
        Box::pin(async move { result })
    }

    fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: Option<&str>,
        show_alert: bool,
    ) -> BoxFuture<'_, Result<(), String>> {
        self.callback_answers.lock().unwrap().push((
            callback_query_id.to_string(),
            text.map(str::to_string),
            show_alert,
        ));
        Box::pin(async { Ok(()) })
    }

    fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
    ) -> BoxFuture<'_, Result<Value, String>> {
        self.edits
            .lock()
            .unwrap()
            .push((chat_id, message_id, text.to_string()));
        Box::pin(async move { Ok(serde_json::json!({ "message_id": message_id })) })
    }

    fn send_message_with_keyboard(
        &self,
        chat_id: i64,
        text: &str,
        buttons: Vec<Vec<(String, String)>>,
        _reply_to_message_id: Option<i64>,
    ) -> BoxFuture<'_, Result<Value, String>> {
        self.keyboards
            .lock()
            .unwrap()
            .push((chat_id, text.to_string(), buttons));
        Box::pin(async { Ok(json!({"ok": true})) })
    }
}

#[derive(Default)]
pub struct FakeDedupe {
    pub seen: HashSet<i64>,
    pub rejections: Vec<(i64, RejectionKind)>,
    pub offset: Option<i64>,
    pub events: Vec<String>,
}

impl DedupeStore for FakeDedupe {
    fn has_seen(&self, update_id: i64) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async move { Ok(self.seen.contains(&update_id)) })
    }
    fn record_seen(&mut self, update_id: i64) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.seen.insert(update_id);
            self.events.push(format!("record_seen:{update_id}"));
            Ok(())
        })
    }
    fn record_rejection(
        &mut self,
        update_id: i64,
        kind: RejectionKind,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.rejections.push((update_id, kind));
            self.events.push(format!("reject:{update_id}:{kind:?}"));
            Ok(())
        })
    }
    fn offset(&self) -> BoxFuture<'_, Result<Option<i64>, String>> {
        Box::pin(async move { Ok(self.offset) })
    }
    fn set_offset(&mut self, next_offset: i64) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.offset = Some(next_offset);
            self.events.push(format!("set_offset:{next_offset}"));
            Ok(())
        })
    }
}

#[derive(Default)]
pub struct FakeHandler {
    pub texts: Vec<String>,
    pub commands: Vec<Command>,
    pub text_replies: VecDeque<Vec<String>>,
    pub command_replies: VecDeque<Option<String>>,
    pub voices: Vec<(usize, String, String)>,
    pub voice_replies: VecDeque<Vec<String>>,
    pub voice_errors: Vec<String>,
    pub callbacks: Vec<CallbackQuery>,
    pub callback_replies: VecDeque<Result<CallbackResponse, String>>,
    pub callback_errors: Vec<String>,
    pub media: Vec<MediaAttachment>,
    pub media_error_reasons: Vec<String>,
}

impl TelegramHandler for FakeHandler {
    fn on_text(&mut self, text: &str) -> BoxFuture<'_, Result<Vec<String>, String>> {
        let text = text.to_string();
        Box::pin(async move {
            self.texts.push(text);
            Ok(self
                .text_replies
                .pop_front()
                .unwrap_or_else(|| vec!["ack".to_string()]))
        })
    }
    fn on_command(&mut self, command: Command) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async move {
            self.commands.push(command);
            Ok(self
                .command_replies
                .pop_front()
                .unwrap_or(Some("cmd-ok".to_string())))
        })
    }

    fn on_voice(
        &mut self,
        audio: Vec<u8>,
        filename: &str,
        mime: &str,
    ) -> BoxFuture<'_, Result<Vec<String>, String>> {
        let filename = filename.to_string();
        let mime = mime.to_string();
        Box::pin(async move {
            self.voices.push((audio.len(), filename, mime));
            Ok(self
                .voice_replies
                .pop_front()
                .unwrap_or_else(|| vec!["voice-ack".to_string()]))
        })
    }

    fn on_voice_error(&mut self, reason: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let reason = reason.to_string();
        Box::pin(async move {
            self.voice_errors.push(reason.clone());
            Ok(Some(format!("voice error: {reason}")))
        })
    }

    fn on_callback(
        &mut self,
        query: CallbackQuery,
    ) -> BoxFuture<'_, Result<CallbackResponse, String>> {
        Box::pin(async move {
            self.callbacks.push(query);
            self.callback_replies
                .pop_front()
                .unwrap_or_else(|| Ok(CallbackResponse::ack("ok")))
        })
    }

    fn on_callback_error(
        &mut self,
        reason: &str,
    ) -> BoxFuture<'_, Result<CallbackResponse, String>> {
        let reason = reason.to_string();
        Box::pin(async move {
            self.callback_errors.push(reason);
            Ok(CallbackResponse::alert("invalid or expired action"))
        })
    }

    fn on_media(&mut self, media: MediaAttachment) -> BoxFuture<'_, Result<Vec<String>, String>> {
        Box::pin(async move {
            let kind = media.kind;
            self.media.push(media);
            let label = match kind {
                MediaKind::Photo => "photo",
                MediaKind::Document => "document",
            };
            Ok(vec![format!("media-ack:{label}")])
        })
    }

    fn on_media_error(&mut self, reason: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let reason = reason.to_string();
        Box::pin(async move {
            self.media_error_reasons.push(reason.clone());
            Ok(Some(format!("media error: {reason}")))
        })
    }
}

pub fn update(id: i64, user: i64, chat: i64, kind: &str, text: &str) -> Value {
    json!({
        "update_id": id,
        "message": {
            "message_id": id,
            "from": {"id": user},
            "chat": {"id": chat, "type": kind},
            "date": 5,
            "text": text
        }
    })
}

pub enum Step {
    Outcome(ProbeOutcome),
    Hang,
}

pub struct FakeProbe {
    steps: Mutex<VecDeque<Step>>,
}

impl FakeProbe {
    pub fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
        }
    }
    pub fn repeating(step: Step, times: usize) -> Self {
        let mut q = VecDeque::new();
        for _ in 0..times {
            q.push_back(match &step {
                Step::Outcome(o) => Step::Outcome(o.clone()),
                Step::Hang => Step::Hang,
            });
        }
        Self {
            steps: Mutex::new(q),
        }
    }
}

impl Probe for FakeProbe {
    fn probe(&self) -> BoxFuture<'_, Result<ProbeOutcome, String>> {
        let step = self.steps.lock().unwrap().pop_front();
        Box::pin(async move {
            match step {
                Some(Step::Outcome(o)) => Ok(o),
                Some(Step::Hang) | None => {
                    std::future::pending::<()>().await;
                    unreachable!()
                }
            }
        })
    }
}

#[derive(Default)]
pub struct FakeSink {
    pub alerts: Vec<AlertPayload>,
    pub fail: bool,
}

impl AlertSink for FakeSink {
    fn enqueue_alert(&mut self, alert: AlertPayload) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if self.fail {
                Err("telegram down".to_string())
            } else {
                self.alerts.push(alert);
                Ok(())
            }
        })
    }
}

pub fn outcome(dims: &[(Dimension, CheckStatus)]) -> ProbeOutcome {
    let mut o = ProbeOutcome::all_ok();
    for (d, s) in dims {
        match d {
            Dimension::Dns => o.dns = *s,
            Dimension::Tcp => o.tcp = *s,
            Dimension::Tls => o.tls = *s,
            Dimension::Auth => o.auth = *s,
            Dimension::Api => o.api = *s,
            Dimension::Workload => o.workload = *s,
        }
    }
    o
}

pub fn api_fail() -> Step {
    Step::Outcome(outcome(&[(Dimension::Api, CheckStatus::Fail)]))
}

pub fn all_ok() -> Step {
    Step::Outcome(ProbeOutcome::all_ok())
}
