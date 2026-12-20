use pico_core::{CancellationToken, Cancelled};
use std::sync::Arc;
use std::thread;

#[test]
fn cancel_is_idempotent_and_reports_first_call_only() {
    let token = CancellationToken::new();
    assert!(!token.is_cancelled());
    assert!(token.check().is_ok());
    assert!(token.cancel());
    assert!(token.is_cancelled());
    assert!(!token.cancel());
    assert!(!token.cancel());
    assert!(token.is_cancelled());
}

#[test]
fn clones_share_the_same_cancellation_flag() {
    let token = CancellationToken::new();
    let clone = token.clone();
    let other = token.clone();
    assert!(!other.is_cancelled());
    assert!(token.cancel());
    assert!(clone.is_cancelled());
    assert!(other.is_cancelled());
    assert!(
        !clone.cancel(),
        "second handle must observe already cancelled"
    );
    assert_eq!(clone.check(), Err(Cancelled));
    assert_eq!(Cancelled.to_string(), "cancelled");
}

#[test]
fn check_polls_without_async_runtime_and_cancel_silent_works() {
    let token = CancellationToken::new();
    for _ in 0..3 {
        assert!(token.check().is_ok());
    }
    token.cancel_silent();
    token.cancel_silent();
    assert_eq!(token.check(), Err(Cancelled));
    assert!(token.is_cancelled());
}

#[test]
fn token_is_send_sync_and_shared_across_threads() {
    fn assert_send_sync<T: Send + Sync + Clone>() {}
    assert_send_sync::<CancellationToken>();

    let token = CancellationToken::new();
    let shared = Arc::new(token.clone());
    let mut handles = Vec::new();
    for _ in 0..8 {
        let t = token.clone();
        handles.push(thread::spawn(move || {
            while t.check().is_ok() {
                thread::yield_now();
            }
            t.is_cancelled()
        }));
    }
    thread::sleep(std::time::Duration::from_millis(5));
    shared.cancel();
    for h in handles {
        assert!(h.join().unwrap());
    }
    assert!(token.is_cancelled());
}
