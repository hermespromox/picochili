//! Best-effort chat activity heartbeat (`sendChatAction`) for an active turn.
//!
//! The heartbeat is transient: it is never persisted, never touches the durable
//! outbox, and every failure is swallowed into the error callback. It only runs
//! while an authorized turn is actually executing.

use std::time::Duration;

use tokio::sync::Notify;

use crate::telegram::TelegramApi;

/// Telegram chat action used while the agent is thinking or calling tools.
pub const TYPING_ACTION: &str = "typing";

/// Telegram keeps a chat action visible for about five seconds, so refresh a
/// little faster than that.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(4);

/// Send `action` immediately, then every `interval`, until `stop` is notified.
///
/// Errors are reported through `on_error` and never stop the loop or propagate:
/// a transient Telegram failure must not block the turn or its final reply.
pub async fn activity_loop<A: TelegramApi + ?Sized>(
    api: &A,
    chat_id: i64,
    action: &str,
    interval: Duration,
    stop: &Notify,
    on_error: &mut (dyn FnMut(&str) + Send),
) {
    loop {
        if let Err(err) = api.send_chat_action(chat_id, action).await {
            on_error(&err);
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = stop.notified() => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::BoxFuture;
    use serde_json::Value;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct RecordingApi {
        failed: AtomicUsize,
        fail_next: AtomicUsize,
        calls: Mutex<Vec<(i64, String)>>,
        polled: AtomicUsize,
    }

    impl TelegramApi for RecordingApi {
        fn get_updates(
            &self,
            _offset: Option<i64>,
            _timeout_secs: u64,
            _limit: usize,
        ) -> BoxFuture<'_, Result<Vec<Value>, String>> {
            self.polled.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(Vec::new()) })
        }

        fn send_message(&self, _chat_id: i64, _text: &str) -> BoxFuture<'_, Result<Value, String>> {
            Box::pin(async { Ok(Value::Null) })
        }

        fn send_chat_action(
            &self,
            chat_id: i64,
            action: &str,
        ) -> BoxFuture<'_, Result<(), String>> {
            let action = action.to_string();
            Box::pin(async move {
                let remaining = self.fail_next.load(Ordering::SeqCst);
                if remaining > 0 {
                    self.fail_next.fetch_sub(1, Ordering::SeqCst);
                    self.failed.fetch_add(1, Ordering::SeqCst);
                    return Err("network down".to_string());
                }
                self.calls.lock().unwrap().push((chat_id, action));
                Ok(())
            })
        }
    }

    fn spawn_loop(
        api: Arc<RecordingApi>,
        stop: Arc<Notify>,
        errors: Arc<AtomicUsize>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            activity_loop(
                api.as_ref(),
                42,
                TYPING_ACTION,
                DEFAULT_HEARTBEAT_INTERVAL,
                &stop,
                &mut |_| {
                    errors.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await;
        })
    }

    fn assert_send<T: Future + Send>(_: &T) {}

    #[test]
    fn activity_loop_future_is_send() {
        let api = RecordingApi::default();
        let stop = Notify::new();
        let mut on_error = |_: &str| {};
        let fut = activity_loop(
            &api,
            1,
            TYPING_ACTION,
            DEFAULT_HEARTBEAT_INTERVAL,
            &stop,
            &mut on_error,
        );
        let boxed: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(fut);
        assert_send(&boxed);
    }

    #[tokio::test(start_paused = true)]
    async fn sends_immediately_then_every_interval_and_stops() {
        let api = Arc::new(RecordingApi::default());
        let stop = Arc::new(Notify::new());
        let errors = Arc::new(AtomicUsize::new(0));
        let handle = spawn_loop(api.clone(), stop.clone(), errors.clone());

        tokio::task::yield_now().await;
        assert_eq!(
            api.calls.lock().unwrap().as_slice(),
            &[(42, "typing".to_string())]
        );

        tokio::time::sleep(Duration::from_secs(9)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.calls.lock().unwrap().len(), 3);

        stop.notify_one();
        handle.await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(
            api.calls.lock().unwrap().len(),
            3,
            "no heartbeat after stop"
        );
        assert_eq!(errors.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn failures_are_best_effort_and_do_not_stop_the_loop() {
        let api = Arc::new(RecordingApi::default());
        api.fail_next.store(2, Ordering::SeqCst);
        let stop = Arc::new(Notify::new());
        let errors = Arc::new(AtomicUsize::new(0));
        let handle = spawn_loop(api.clone(), stop.clone(), errors.clone());

        tokio::task::yield_now().await;
        assert_eq!(errors.load(Ordering::SeqCst), 1, "first attempt fails");
        assert!(api.calls.lock().unwrap().is_empty());

        tokio::time::sleep(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert_eq!(errors.load(Ordering::SeqCst), 2, "second attempt fails");

        tokio::time::sleep(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.failed.load(Ordering::SeqCst), 2);
        assert_eq!(
            api.calls.lock().unwrap().as_slice(),
            &[(42, "typing".to_string())],
            "loop recovers after failures"
        );

        stop.notify_one();
        handle.await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(api.calls.lock().unwrap().len(), 1);
    }
}
