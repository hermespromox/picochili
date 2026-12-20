#[path = "common/async_fakes.rs"]
mod fakes;

use fakes::{update, FakeApi, FakeDedupe, FakeHandler, TestClock, CHAT, OWNER};
use pico_gateway::{Clock, DurableOutbox, StopToken, TelegramService};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;

fn service_with_clock(clock: &Arc<TestClock>) -> TelegramService {
    let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
    TelegramService::new(OWNER, CHAT, dyn_clock)
}

#[tokio::test(flavor = "current_thread")]
async fn outbox_delivery_retries_with_retry_after_then_succeeds() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(1000));
    let mut svc = service_with_clock(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![update(50, OWNER, CHAT, "private", "hi")]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();
    svc.poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    let id = outbox.records()[0].message_id.clone();
    api.push_send(Err("429 Too Many Requests Retry-After: 15".to_string()));
    api.push_send(Ok(json!({"ok": true})));

    let r1 = svc.deliver_due(&api, &mut outbox).await.unwrap();
    assert_eq!((r1.attempted, r1.delivered, r1.failed), (1, 0, 1));
    let rec = outbox.get(&id).unwrap();
    assert_eq!(rec.attempts, 1);
    assert_eq!(rec.next_retry_unix, 1015);
    assert!(outbox.due(1014).is_empty());

    clock.set(1015);
    let r2 = svc.deliver_due(&api, &mut outbox).await.unwrap();
    assert_eq!((r2.attempted, r2.delivered, r2.failed), (1, 1, 0));
    assert!(outbox.get(&id).unwrap().delivered);
    assert_eq!(api.sent.lock().unwrap().len(), 2);
    assert_eq!(api.sent.lock().unwrap()[0].0, CHAT);
}

#[tokio::test(flavor = "current_thread")]
async fn long_poll_429_backoff_uses_paused_time_and_stops() {
    tokio::time::pause();
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(1000));
    let mut svc = service_with_clock(&clock).with_backoff(1, 5);
    let api = FakeApi::default();
    api.push_updates(Err("429 Retry-After: 30".to_string()));
    api.push_updates(Ok(Vec::new()));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FakeHandler::default();
    let (stop_handle, token) = StopToken::new();
    let driver = async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(api.call_count(), 1);
        tokio::time::advance(Duration::from_secs(29)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.call_count(), 1, "must respect Retry-After");
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(api.call_count(), 2);
        stop_handle.stop();
    };
    let run = svc.run(&api, &mut dedupe, &mut handler, &mut outbox, token);
    let (run_result, ()) = tokio::join!(run, driver);
    assert!(run_result.is_ok());
}
