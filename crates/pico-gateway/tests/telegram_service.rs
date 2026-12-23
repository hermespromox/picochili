#[path = "common/async_fakes.rs"]
mod fakes;

use fakes::{update, FakeApi, FakeDedupe, FakeHandler, TestClock, CHAT, OWNER};
use pico_gateway::{
    Clock, Command, DurableOutbox, IgnoreReason, RejectionKind, TelegramService, UpdateStatus,
};
use serde_json::json;
use std::sync::Arc;
use tempfile::tempdir;

fn service_with_clock(clock: &Arc<TestClock>) -> TelegramService {
    let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
    TelegramService::new(OWNER, CHAT, dyn_clock)
}

#[tokio::test(flavor = "current_thread")]
async fn unauthorized_sender_rejected_without_retaining_text() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service_with_clock(&clock);
    let api = FakeApi::default();
    let secret = "secret-owner-token-123";
    api.push_updates(Ok(vec![update(11, 999, CHAT, "private", secret)]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();
    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(
        report.statuses,
        vec![UpdateStatus::Rejected {
            update_id: 11,
            kind: RejectionKind::Unauthorized
        }]
    );
    assert!(handler.texts.is_empty());
    assert_eq!(dedupe.rejections, vec![(11, RejectionKind::Unauthorized)]);
    assert!(dedupe.events.iter().all(|e| !e.contains(secret)));
    assert!(!format!("{:?}", outbox.records()).contains(secret));
    assert_eq!(dedupe.offset, Some(12));
    assert!(outbox.records().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn wrong_chat_rejected_even_with_owner_sender() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service_with_clock(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![update(12, OWNER, 888, "private", "hello")]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();
    svc.poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert!(handler.texts.is_empty());
    assert_eq!(dedupe.rejections, vec![(12, RejectionKind::Unauthorized)]);
}

#[tokio::test(flavor = "current_thread")]
async fn edited_messages_and_groups_are_ignored() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service_with_clock(&clock);
    let api = FakeApi::default();
    let edited = json!({
        "update_id": 13,
        "edited_message": update(13, OWNER, CHAT, "private", "/status")["message"].clone()
    });
    api.push_updates(Ok(vec![
        edited,
        update(14, OWNER, CHAT, "group", "/status"),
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
                update_id: 13,
                reason: IgnoreReason::EditedMessage
            },
            UpdateStatus::Ignored {
                update_id: 14,
                reason: IgnoreReason::GroupChat
            }
        ]
    );
    assert!(handler.texts.is_empty() && handler.commands.is_empty());
    assert!(dedupe.rejections.is_empty());
    assert_eq!(dedupe.offset, Some(15));
}

#[tokio::test(flavor = "current_thread")]
async fn dedupe_persisted_before_offset_and_repeat_not_dispatched() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service_with_clock(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![update(20, OWNER, CHAT, "private", "hello")]));
    api.push_updates(Ok(vec![update(20, OWNER, CHAT, "private", "hello")]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();
    let first = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(
        first.statuses[0],
        UpdateStatus::Executed {
            update_id: 20,
            command: None,
        }
    );
    let pos_record = dedupe
        .events
        .iter()
        .position(|e| e == "record_seen:20")
        .unwrap();
    let pos_offset = dedupe
        .events
        .iter()
        .position(|e| e == "set_offset:21")
        .unwrap();
    assert!(pos_record < pos_offset, "dedupe must precede offset");
    let second = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(
        second.statuses,
        vec![UpdateStatus::Duplicate { update_id: 20 }]
    );
    assert_eq!(handler.texts.len(), 1);
    assert_eq!(outbox.records().len(), 1);
    assert_eq!(dedupe.offset, Some(21));
}

#[tokio::test(flavor = "current_thread")]
async fn unauthorized_command_is_rejected_before_dispatch() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service_with_clock(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![
        update(51, 999, CHAT, "private", "/start"),
        update(52, OWNER, 888, "private", "/help@my_pico_bot"),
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
            UpdateStatus::Rejected {
                update_id: 51,
                kind: RejectionKind::Unauthorized
            },
            UpdateStatus::Rejected {
                update_id: 52,
                kind: RejectionKind::Unauthorized
            }
        ]
    );
    assert!(handler.commands.is_empty());
    assert!(outbox.records().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn command_is_parsed_and_dispatched_to_callback() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service_with_clock(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![
        update(30, OWNER, CHAT, "private", "/status"),
        update(31, OWNER, CHAT, "private", "/cancel"),
        update(32, OWNER, CHAT, "private", "/new"),
        update(33, OWNER, CHAT, "private", "/resume abc"),
        update(34, OWNER, CHAT, "private", "/help@mybot"),
    ]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();
    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(
        handler.commands,
        vec![
            Command::Status,
            Command::Cancel,
            Command::New,
            Command::Resume {
                session: Some("abc".to_string())
            },
            Command::Help,
        ]
    );
    assert_eq!(report.replies_enqueued, 5);
    assert_eq!(outbox.records().len(), 5);
    assert_eq!(report.next_offset, Some(35));
}

#[tokio::test(flavor = "current_thread")]
async fn plain_text_reply_is_chunked_into_outbox() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(555));
    let mut svc = service_with_clock(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![update(40, OWNER, CHAT, "private", "question")]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();
    handler
        .text_replies
        .push_back(vec!["x".repeat(4097), String::new()]);
    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(report.replies_enqueued, 2);
    let recs = outbox.records();
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].text.len(), 4096);
    assert_eq!(recs[1].text.len(), 1);
    assert_eq!(recs[0].chat_id, CHAT);
    assert_eq!(recs[0].incident_id, "tg-update:40");
    assert_eq!(recs[0].next_retry_unix, 555);
}
