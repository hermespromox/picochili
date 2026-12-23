#[path = "common/async_fakes.rs"]
mod fakes;

use fakes::{FakeApi, FakeDedupe, FakeHandler, TestClock, CHAT, OWNER};
use pico_gateway::telegram::{
    approve_callback_data, clarification_callback_data, deny_callback_data, parse_callback_data,
    CallbackData, MAX_CALLBACK_DATA_BYTES,
};
use pico_gateway::{
    CallbackResponse, Clock, DurableOutbox, RejectionKind, TelegramService, UpdateStatus,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::tempdir;

fn service(clock: &Arc<TestClock>) -> TelegramService {
    let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
    TelegramService::new(OWNER, CHAT, dyn_clock)
}

fn callback_update(id: i64, user: i64, chat: i64, data: &str) -> Value {
    json!({
        "update_id": id,
        "callback_query": {
            "id": format!("cbq-{id}"),
            "from": {"id": user},
            "chat_instance": "-1",
            "data": data,
            "message": {
                "message_id": 500 + id,
                "from": {"id": 1},
                "chat": {"id": chat, "type": "private"},
                "date": 5,
                "text": "approval required"
            }
        }
    })
}

#[test]
fn callback_payload_parser_accepts_only_bounded_known_shapes() {
    let id = "0123456789abcdef";
    assert_eq!(
        parse_callback_data(&approve_callback_data(id)),
        CallbackData::Approve { id: id.to_string() }
    );
    assert_eq!(
        parse_callback_data(&deny_callback_data(id)),
        CallbackData::Deny { id: id.to_string() }
    );
    assert_eq!(
        parse_callback_data(&clarification_callback_data(id, 2)),
        CallbackData::Clarification {
            id: id.to_string(),
            choice: 2
        }
    );
    for bad in [
        "",
        "ap:",
        "ap:short",
        "ap:0123456789ABCDEF",
        "ap:0123456789abcdef:extra",
        "cl:0123456789abcdef",
        "cl:0123456789abcdef:1000",
        "cl:0123456789abcdef:-1",
        "rm:0123456789abcdef",
        "ap:0123456789abcdef\x00",
    ] {
        assert_eq!(parse_callback_data(bad), CallbackData::Invalid, "{bad:?}");
    }
    let long = format!("ap:{}", "a".repeat(MAX_CALLBACK_DATA_BYTES));
    assert_eq!(parse_callback_data(&long), CallbackData::Invalid);
}

#[tokio::test(flavor = "current_thread")]
async fn callback_is_acknowledged_edited_and_replied_while_turn_queue_untouched() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    let data = approve_callback_data("0123456789abcdef");
    api.push_updates(Ok(vec![callback_update(90, OWNER, CHAT, &data)]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();
    handler.callback_replies.push_back(Ok(CallbackResponse {
        ack_text: Some("approved".to_string()),
        show_alert: false,
        edit_message: Some("approval processed".to_string()),
        reply: Some("approval nonce approved; executed".to_string()),
    }));

    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();

    assert_eq!(
        report.statuses,
        vec![UpdateStatus::Executed {
            update_id: 90,
            command: None
        }]
    );
    assert_eq!(handler.callbacks.len(), 1);
    assert_eq!(handler.callbacks[0].data, data);
    assert_eq!(handler.callbacks[0].user_id, OWNER);
    assert_eq!(handler.callbacks[0].chat_id, CHAT);
    assert_eq!(handler.callbacks[0].message_id, 590);
    assert!(handler.texts.is_empty());
    assert_eq!(
        *api.callback_answers.lock().unwrap(),
        vec![("cbq-90".to_string(), Some("approved".to_string()), false)]
    );
    assert_eq!(
        *api.edits.lock().unwrap(),
        vec![(CHAT, 590, "approval processed".to_string())]
    );
    let records = outbox.records();
    assert_eq!(records.len(), 1);
    assert!(records[0].text.contains("executed"));
    // Callback data is not persisted in dedupe events.
    assert!(dedupe.events.iter().all(|e| !e.contains("ap:")));
}

#[tokio::test(flavor = "current_thread")]
async fn malformed_callback_routes_to_error_hook_and_still_acks_alert() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![callback_update(91, OWNER, CHAT, "bogus-payload")]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();

    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();

    assert_eq!(report.statuses.len(), 1);
    assert_eq!(handler.callback_errors, vec!["invalid payload".to_string()]);
    assert!(handler.callbacks.is_empty());
    let answers = api.callback_answers.lock().unwrap().clone();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].0, "cbq-91");
    assert!(answers[0].2, "invalid callbacks must alert");
    assert!(!format!("{answers:?}").contains("bogus-payload"));
}

#[tokio::test(flavor = "current_thread")]
async fn wrong_user_or_chat_callback_is_rejected_without_ack_or_handler() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    let data = approve_callback_data("0123456789abcdef");
    api.push_updates(Ok(vec![
        callback_update(92, 999, CHAT, &data),
        callback_update(93, OWNER, 888, &data),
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
                update_id: 92,
                kind: RejectionKind::Unauthorized
            },
            UpdateStatus::Rejected {
                update_id: 93,
                kind: RejectionKind::Unauthorized
            }
        ]
    );
    assert!(handler.callbacks.is_empty());
    assert!(api.callback_answers.lock().unwrap().is_empty());
    assert!(dedupe.events.iter().all(|e| !e.contains(&data)));
}

#[tokio::test(flavor = "current_thread")]
async fn oversized_callback_data_is_rejected_before_dispatch() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    let oversized = format!("ap:{}", "a".repeat(200));
    api.push_updates(Ok(vec![callback_update(94, OWNER, CHAT, &oversized)]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();

    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(
        report.statuses,
        vec![UpdateStatus::Rejected {
            update_id: 94,
            kind: RejectionKind::Oversized
        }]
    );
    assert!(handler.callbacks.is_empty());
    assert!(api.callback_answers.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn callback_update_dedupe_prevents_replay() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    let data = deny_callback_data("0123456789abcdef");
    api.push_updates(Ok(vec![callback_update(95, OWNER, CHAT, &data)]));
    api.push_updates(Ok(vec![callback_update(95, OWNER, CHAT, &data)]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();

    let first = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    let second = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(first.statuses.len(), 1);
    assert_eq!(handler.callbacks.len(), 1);
    assert_eq!(
        second.statuses,
        vec![UpdateStatus::Duplicate { update_id: 95 }]
    );
    assert_eq!(api.callback_answers.lock().unwrap().len(), 1);
}
