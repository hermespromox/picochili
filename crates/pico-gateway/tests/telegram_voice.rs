#[path = "common/async_fakes.rs"]
mod fakes;

use fakes::{FakeApi, FakeDedupe, FakeHandler, TestClock, CHAT, OWNER};
use pico_gateway::telegram::MAX_VOICE_DOWNLOAD_BYTES;
use pico_gateway::{
    Clock, DurableOutbox, IgnoreReason, RejectionKind, TelegramService, UpdateStatus,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::tempdir;

fn service(clock: &Arc<TestClock>) -> TelegramService {
    let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
    TelegramService::new(OWNER, CHAT, dyn_clock)
}

fn base_message(id: i64, user: i64, chat: i64, kind: &str) -> Value {
    json!({
        "update_id": id,
        "message": {
            "message_id": id,
            "from": {"id": user},
            "chat": {"id": chat, "type": kind},
            "date": 5,
        }
    })
}

fn voice_update(id: i64, file_size: Option<u64>) -> Value {
    let mut update = base_message(id, OWNER, CHAT, "private");
    let mut voice = json!({
        "file_id": "voice-file-1",
        "file_unique_id": "uniq-1",
        "duration": 2,
        "mime_type": "audio/ogg",
    });
    if let Some(size) = file_size {
        voice["file_size"] = json!(size);
    }
    update["message"]["voice"] = voice;
    update
}

fn audio_update(id: i64, mime: &str, file_name: &str, file_size: Option<u64>) -> Value {
    let mut update = base_message(id, OWNER, CHAT, "private");
    let mut audio = json!({
        "file_id": format!("audio-file-{id}"),
        "file_unique_id": format!("uniq-{id}"),
        "duration": 3,
        "mime_type": mime,
        "file_name": file_name,
    });
    if let Some(size) = file_size {
        audio["file_size"] = json!(size);
    }
    update["message"]["audio"] = audio;
    update
}

#[tokio::test(flavor = "current_thread")]
async fn voice_note_is_getfile_downloaded_and_dispatched() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![voice_update(80, Some(4))]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();

    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();

    assert_eq!(
        report.statuses,
        vec![UpdateStatus::Executed {
            update_id: 80,
            command: None
        }]
    );
    assert_eq!(*api.get_file_calls.lock().unwrap(), vec!["voice-file-1"]);
    let downloads = api.download_calls.lock().unwrap().clone();
    assert_eq!(
        downloads,
        vec![("voice/file_1.oga".to_string(), MAX_VOICE_DOWNLOAD_BYTES)]
    );
    assert_eq!(
        handler.voices,
        vec![(4, "voice.ogg".to_string(), "audio/ogg".to_string())]
    );
    let records = outbox.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].text, "voice-ack");
    assert_eq!(records[0].incident_id, "tg-update:80");
    assert_eq!(dedupe.offset, Some(81));
}

#[tokio::test(flavor = "current_thread")]
async fn audio_requires_audio_mime_and_oversized_voice_is_rejected() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![
        audio_update(81, "video/mp4", "clip.mp4", Some(4)),
        audio_update(82, "audio/mpeg", "clip.mp3", Some(4)),
        voice_update(83, Some(MAX_VOICE_DOWNLOAD_BYTES as u64 + 1)),
    ]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();

    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();

    assert_eq!(
        report.statuses,
        vec![
            UpdateStatus::Ignored {
                update_id: 81,
                reason: IgnoreReason::NoText
            },
            UpdateStatus::Executed {
                update_id: 82,
                command: None
            },
            UpdateStatus::Rejected {
                update_id: 83,
                kind: RejectionKind::Oversized
            },
        ]
    );
    assert_eq!(
        handler.voices,
        vec![(4, "clip.mp3".to_string(), "audio/mpeg".to_string())]
    );
    // Only the accepted audio note hit getFile/download.
    assert_eq!(api.get_file_calls.lock().unwrap().len(), 1);
    assert_eq!(api.download_calls.lock().unwrap().len(), 1);
    assert_eq!(dedupe.rejections, vec![(83, RejectionKind::Oversized)]);
}

#[tokio::test(flavor = "current_thread")]
async fn voice_download_failure_replies_short_error_without_secrets() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    *api.get_file_results.lock().unwrap() = Some(Err("token=SECRET-TG-TOKEN".to_string()));
    api.push_updates(Ok(vec![voice_update(84, Some(4))]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();

    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(report.replies_enqueued, 1);
    assert_eq!(handler.voice_errors, vec!["getFile failed".to_string()]);
    let records = outbox.records();
    assert_eq!(records.len(), 1);
    assert!(records[0].text.contains("voice error"));
    assert!(!records[0].text.contains("SECRET-TG-TOKEN"));
    assert!(handler.voices.is_empty());
    assert_eq!(dedupe.offset, Some(85));
}

#[tokio::test(flavor = "current_thread")]
async fn unauthorized_voice_is_rejected_without_getfile() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    let mut update = base_message(85, 999, CHAT, "private");
    update["message"]["voice"] = json!({
        "file_id": "voice-file-9",
        "duration": 1,
        "mime_type": "audio/ogg",
    });
    api.push_updates(Ok(vec![update]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();

    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(
        report.statuses,
        vec![UpdateStatus::Rejected {
            update_id: 85,
            kind: RejectionKind::Unauthorized
        }]
    );
    assert!(api.get_file_calls.lock().unwrap().is_empty());
    assert!(api.download_calls.lock().unwrap().is_empty());
    assert!(handler.voices.is_empty());
    assert!(outbox.records().is_empty());
}
