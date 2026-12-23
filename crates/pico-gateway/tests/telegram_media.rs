#[path = "common/async_fakes.rs"]
mod fakes;

use fakes::{FakeApi, FakeDedupe, FakeHandler, TestClock, CHAT, OWNER};
use pico_gateway::telegram::MAX_MEDIA_DOWNLOAD_BYTES;
use pico_gateway::{Clock, DurableOutbox, MediaKind, RejectionKind, TelegramService, UpdateStatus};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::tempdir;

fn service(clock: &Arc<TestClock>) -> TelegramService {
    let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
    TelegramService::new(OWNER, CHAT, dyn_clock)
}

fn base_message(id: i64, user: i64, chat: i64) -> Value {
    json!({
        "update_id": id,
        "message": {
            "message_id": id,
            "from": {"id": user},
            "chat": {"id": chat, "type": "private"},
            "date": 5,
        }
    })
}

fn photo_update(id: i64, caption: &str, reply: Option<&str>) -> Value {
    let mut update = base_message(id, OWNER, CHAT);
    update["message"]["caption"] = json!(caption);
    update["message"]["photo"] = json!([
        {"file_id": "photo-small", "file_unique_id": "s", "width": 10, "height": 10, "file_size": 4},
        {"file_id": "photo-large", "file_unique_id": "l", "width": 100, "height": 100, "file_size": 4}
    ]);
    if let Some(reply) = reply {
        update["message"]["reply_to_message"] = json!({
            "message_id": 3,
            "from": {"id": OWNER},
            "chat": {"id": CHAT, "type": "private"},
            "date": 4,
            "text": reply
        });
    }
    update
}

fn document_update(id: i64, name: &str, mime: &str, size: Option<u64>, caption: &str) -> Value {
    let mut update = base_message(id, OWNER, CHAT);
    update["message"]["caption"] = json!(caption);
    let mut doc = json!({
        "file_id": format!("doc-{id}"),
        "file_unique_id": format!("u-{id}"),
        "file_name": name,
        "mime_type": mime,
    });
    if let Some(size) = size {
        doc["file_size"] = json!(size);
    }
    update["message"]["document"] = doc;
    update
}

#[tokio::test(flavor = "current_thread")]
async fn photo_with_caption_and_reply_context_is_downloaded_and_dispatched() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    *api.download_results.lock().unwrap() = Some(Ok(b"\x89PNG\r\n\x1a\n".to_vec()));
    api.push_updates(Ok(vec![photo_update(
        110,
        "what is this?",
        Some("earlier question"),
    )]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();

    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();

    assert_eq!(
        report.statuses,
        vec![UpdateStatus::Executed {
            update_id: 110,
            command: None
        }]
    );
    assert_eq!(*api.get_file_calls.lock().unwrap(), vec!["photo-large"]);
    assert_eq!(
        api.download_calls.lock().unwrap().clone(),
        vec![("voice/file_1.oga".to_string(), MAX_MEDIA_DOWNLOAD_BYTES)]
    );
    assert_eq!(handler.media.len(), 1);
    let media = &handler.media[0];
    assert_eq!(media.kind, MediaKind::Photo);
    assert_eq!(media.filename, "photo.jpg");
    assert_eq!(media.mime, "image/jpeg");
    assert_eq!(media.caption.as_deref(), Some("what is this?"));
    assert_eq!(media.reply_to_text.as_deref(), Some("earlier question"));
    assert_eq!(media.bytes, b"\x89PNG\r\n\x1a\n");
    let records = outbox.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].text, "media-ack:photo");
}

#[tokio::test(flavor = "current_thread")]
async fn document_with_sanitized_name_is_accepted_and_unsupported_types_are_explicit() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![
        document_update(
            111,
            "../../report.txt",
            "text/plain",
            Some(4),
            "please read",
        ),
        document_update(112, "tool.exe", "application/x-msdownload", Some(4), ""),
        document_update(
            113,
            "big.pdf",
            "application/pdf",
            Some(MAX_MEDIA_DOWNLOAD_BYTES as u64 + 1),
            "",
        ),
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
            UpdateStatus::Executed {
                update_id: 111,
                command: None
            },
            UpdateStatus::Executed {
                update_id: 112,
                command: None
            },
            UpdateStatus::Rejected {
                update_id: 113,
                kind: RejectionKind::Oversized
            }
        ]
    );
    assert_eq!(handler.media.len(), 1);
    assert_eq!(handler.media[0].kind, MediaKind::Document);
    assert_eq!(handler.media[0].filename, "report.txt");
    assert_eq!(handler.media[0].mime, "text/plain");
    assert_eq!(handler.media[0].caption.as_deref(), Some("please read"));
    assert_eq!(
        handler.media_error_reasons,
        vec!["document type is not supported".to_string()]
    );
    assert_eq!(api.get_file_calls.lock().unwrap().len(), 1);
    let records = outbox.records();
    assert_eq!(records.len(), 2);
    assert!(records[1].text.contains("not supported"));
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_file_path_and_download_failures_are_bounded_without_secrets() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    *api.get_file_results.lock().unwrap() =
        Some(Ok(json!({"file_id": "x", "file_path": "../escape.txt"})));
    api.push_updates(Ok(vec![photo_update(114, "", None)]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();
    svc.poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(
        handler.media_error_reasons,
        vec!["invalid file path".to_string()]
    );
    assert!(api.download_calls.lock().unwrap().is_empty());

    *api.get_file_results.lock().unwrap() = Some(Err("token=SECRET-TOKEN".to_string()));
    let mut handler2 = FakeHandler::default();
    api.push_updates(Ok(vec![photo_update(115, "", None)]));
    svc.poll_once(&api, &mut dedupe, &mut handler2, &mut outbox)
        .await
        .unwrap();
    assert_eq!(
        handler2.media_error_reasons,
        vec!["getFile failed".to_string()]
    );
    let texts: Vec<String> = outbox.records().iter().map(|r| r.text.clone()).collect();
    assert!(texts.iter().all(|t| !t.contains("SECRET-TOKEN")));
}

#[tokio::test(flavor = "current_thread")]
async fn unauthorized_media_is_rejected_before_getfile() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    let mut update = photo_update(116, "secret", None);
    update["message"]["from"]["id"] = json!(999);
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
            update_id: 116,
            kind: RejectionKind::Unauthorized
        }]
    );
    assert!(api.get_file_calls.lock().unwrap().is_empty());
    assert!(handler.media.is_empty());
}
