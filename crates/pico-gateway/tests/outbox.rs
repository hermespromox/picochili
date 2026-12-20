use pico_gateway::{
    classify_http_status, DeadReason, DeliveryFailure, DeliveryStatus, Outbox, OutboxError,
    OutboxRecord, OutboxState, RetryDecision, DELIVERY_SEMANTICS,
};

#[test]
fn enqueue_is_due_and_delivers() {
    let mut o = Outbox::new();
    let id = o.enqueue("inc:1", "OPENED alert", 100, 1000);
    assert_eq!(id, "msg-1");
    let rec = o.record(&id).unwrap();
    assert_eq!(rec.incident_id, "inc:1");
    assert_eq!(rec.attempts, 0);
    assert_eq!(rec.next_retry_at, 100);
    assert!(o.due(99).is_empty());
    assert_eq!(o.due(100).len(), 1);
    o.record_delivered(&id).unwrap();
    assert!(o.due(200).is_empty());
    assert_eq!(o.record(&id).unwrap().state, OutboxState::Delivered);
    assert_eq!(o.record_delivered(&id), Err(OutboxError::NotPending));
    assert!(DELIVERY_SEMANTICS.contains("at-least-once"));
}

#[test]
fn classifies_http_statuses() {
    assert_eq!(classify_http_status(200), DeliveryStatus::Delivered);
    assert_eq!(classify_http_status(429), DeliveryStatus::RateLimited);
    assert_eq!(classify_http_status(500), DeliveryStatus::Retryable);
    assert_eq!(classify_http_status(503), DeliveryStatus::Retryable);
    assert_eq!(classify_http_status(400), DeliveryStatus::Permanent);
    assert_eq!(classify_http_status(403), DeliveryStatus::Permanent);
    assert_eq!(classify_http_status(404), DeliveryStatus::Permanent);
}

#[test]
fn rate_limit_honors_retry_after() {
    let mut o = Outbox::new().with_policy(1, 10, 5);
    let id = o.enqueue("inc:1", "text", 0, 1000).to_string();
    let failure = DeliveryFailure {
        status: Some(429),
        retry_after_secs: Some(30),
    };
    let decision = o.record_failure(&id, failure, 100).unwrap();
    assert_eq!(decision, RetryDecision::Rescheduled { next_retry_at: 130 });
    let rec = o.record(&id).unwrap();
    assert_eq!(rec.attempts, 1);
    assert_eq!(rec.next_retry_at, 130);
    assert_eq!(rec.state, OutboxState::Pending);
    assert!(o.due(129).is_empty());
    assert_eq!(o.due(130).len(), 1);
}

#[test]
fn server_errors_use_capped_exponential_backoff() {
    let mut o = Outbox::new().with_policy(5, 12, 6);
    let id = o.enqueue("inc:2", "text", 0, 10_000).to_string();
    let d1 = o
        .record_failure(&id, DeliveryFailure::status(500), 0)
        .unwrap();
    assert_eq!(d1, RetryDecision::Rescheduled { next_retry_at: 5 });
    let d2 = o
        .record_failure(&id, DeliveryFailure::status(502), 5)
        .unwrap();
    assert_eq!(d2, RetryDecision::Rescheduled { next_retry_at: 15 });
    // 5 * 2^2 = 20, capped to 12.
    let d3 = o
        .record_failure(&id, DeliveryFailure::status(503), 15)
        .unwrap();
    assert_eq!(d3, RetryDecision::Rescheduled { next_retry_at: 27 });
    assert_eq!(o.record(&id).unwrap().attempts, 3);
}

#[test]
fn retry_after_beyond_deadline_is_dead() {
    let mut o = Outbox::new().with_policy(5, 300, 10);
    let id = o.enqueue("inc:3", "text", 0, 100).to_string();
    let failure = DeliveryFailure {
        status: Some(429),
        retry_after_secs: Some(200),
    };
    let d = o.record_failure(&id, failure, 10).unwrap();
    assert_eq!(
        d,
        RetryDecision::Dead {
            reason: DeadReason::Deadline
        }
    );
    assert_eq!(o.record(&id).unwrap().state, OutboxState::Dead);
    assert!(o.due(500).is_empty());
}

#[test]
fn deadline_checked_before_scheduling() {
    let mut o = Outbox::new();
    let id = o.enqueue("inc:4", "text", 0, 50).to_string();
    let d = o
        .record_failure(&id, DeliveryFailure::transport(), 50)
        .unwrap();
    assert_eq!(
        d,
        RetryDecision::Dead {
            reason: DeadReason::Deadline
        }
    );
    assert_eq!(o.record(&id).unwrap().attempts, 1);
}

#[test]
fn permanent_4xx_never_retries() {
    let mut o = Outbox::new();
    let id = o.enqueue("inc:5", "text", 0, 1000).to_string();
    let d = o
        .record_failure(&id, DeliveryFailure::status(403), 10)
        .unwrap();
    assert_eq!(
        d,
        RetryDecision::Dead {
            reason: DeadReason::Permanent
        }
    );
    let rec = o.record(&id).unwrap();
    assert_eq!(rec.state, OutboxState::Dead);
    assert_eq!(rec.last_status, Some(403));
    assert!(o.due(1000).is_empty());
}

#[test]
fn max_attempts_stops_retries() {
    let mut o = Outbox::new().with_policy(1, 1, 3);
    let id = o.enqueue("inc:6", "text", 0, 10_000).to_string();
    let d1 = o
        .record_failure(&id, DeliveryFailure::transport(), 0)
        .unwrap();
    assert_eq!(d1, RetryDecision::Rescheduled { next_retry_at: 1 });
    let d2 = o
        .record_failure(&id, DeliveryFailure::transport(), 1)
        .unwrap();
    assert_eq!(d2, RetryDecision::Rescheduled { next_retry_at: 2 });
    let d3 = o
        .record_failure(&id, DeliveryFailure::transport(), 2)
        .unwrap();
    assert_eq!(
        d3,
        RetryDecision::Dead {
            reason: DeadReason::MaxAttempts
        }
    );
    assert_eq!(o.record(&id).unwrap().state, OutboxState::Dead);
    assert_eq!(o.record(&id).unwrap().attempts, 3);
}

#[test]
fn stale_transitions_coalesce_into_one_timeline_message() {
    let mut o = Outbox::new();
    let id1 = o.enqueue_transition("inc:9", "OPENED", 100, 100, 1000);
    let id2 = o.enqueue_transition("inc:9", "RECOVERING", 110, 110, 1000);
    let id3 = o.enqueue_transition("inc:9", "RESOLVED", 120, 120, 1000);
    assert_eq!(id1, id2);
    assert_eq!(id1, id3);
    assert_eq!(o.records().len(), 1);
    let rec = o.record(&id1).unwrap();
    assert_eq!(rec.timeline.len(), 3);
    assert!(rec.text.contains("incident=inc:9"));
    assert!(rec.text.contains("- 100: OPENED"));
    assert!(rec.text.contains("- 110: RECOVERING"));
    assert!(rec.text.contains("- 120: RESOLVED"));
    assert_eq!(o.due(120).len(), 1);
    // A delivered incident starts a fresh message; other incidents never merge.
    o.record_delivered(&id1).unwrap();
    let next = o.enqueue_transition("inc:9", "REOPENED", 130, 130, 2000);
    assert_ne!(next, id1);
    let other = o.enqueue_transition("inc:10", "OPENED", 130, 130, 2000);
    assert_ne!(other, next);
    assert_eq!(o.records().len(), 3);
}

#[test]
fn outbox_record_round_trips_through_serde() {
    let mut o = Outbox::new();
    let id = o.enqueue_transition("inc:7", "OPENED", 10, 10, 500);
    o.record_failure(&id, DeliveryFailure::status(500), 10)
        .unwrap();
    let rec: OutboxRecord = o.record(&id).unwrap().clone();
    let json = serde_json::to_string(&rec).unwrap();
    let back: OutboxRecord = serde_json::from_str(&json).unwrap();
    assert_eq!(rec, back);
    assert_eq!(back.attempts, 1);
    assert_eq!(back.state, OutboxState::Pending);
}
