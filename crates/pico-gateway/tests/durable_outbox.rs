use pico_gateway::{DurableOutbox, OutboxError, MAX_TIMELINE_BYTES};
use std::fs;
use tempfile::tempdir;

#[tokio::test(flavor = "current_thread")]
async fn enqueue_due_deliver_persists_across_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("outbox.jsonl");
    let mut o = DurableOutbox::open(&path).unwrap();
    let a = o.enqueue(77, "inc:1", "OPENED alert", 100).unwrap();
    let b = o.enqueue(77, "inc:2", "SECOND", 150).unwrap();
    assert_eq!(o.due(99).len(), 0);
    assert_eq!(o.due(100).len(), 1);
    assert_eq!(o.due(150).len(), 2);
    o.mark_delivered(&a).unwrap();
    drop(o);

    let reopened = DurableOutbox::open(&path).unwrap();
    assert_eq!(reopened.records().len(), 2);
    let rec_a = reopened.get(&a).unwrap();
    assert_eq!(rec_a.text, "OPENED alert");
    assert_eq!(rec_a.chat_id, 77);
    assert_eq!(rec_a.attempts, 0);
    assert!(rec_a.delivered);
    let due = reopened.due(1000);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].message_id, b);
}

#[tokio::test(flavor = "current_thread")]
async fn bounded_due_batch_respects_limit() {
    let dir = tempdir().unwrap();
    let mut o = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    for i in 0..5 {
        o.enqueue(77, format!("inc:{i}"), "t", 10).unwrap();
    }
    assert_eq!(o.due(10).len(), 5);
    assert_eq!(o.due_with_limit(10, 2).len(), 2);
    assert_eq!(o.due_with_limit(10, 0).len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn mark_retry_honors_retry_after_and_persists() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("o.jsonl");
    let mut o = DurableOutbox::open(&path).unwrap();
    let id = o.enqueue(77, "inc:1", "text", 100).unwrap();
    let next = o.mark_retry(&id, 1, 100, Some(42)).unwrap();
    assert_eq!(next, 142);
    assert_eq!(o.get(&id).unwrap().attempts, 1);
    assert!(o.due(141).is_empty());
    assert_eq!(o.due(142).len(), 1);

    let mut reopened = DurableOutbox::open(&path).unwrap();
    let rec = reopened.get(&id).unwrap();
    assert_eq!(rec.attempts, 1);
    assert_eq!(rec.next_retry_unix, 142);
    // Exponential fallback when no Retry-After is supplied.
    let next2 = reopened.mark_retry(&id, 2, 142, None).unwrap();
    assert_eq!(next2, 152);
}

#[tokio::test(flavor = "current_thread")]
async fn coalesce_merges_stale_transitions_until_delivered() {
    let dir = tempdir().unwrap();
    let mut o = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let id1 = o.coalesce(77, "inc:9", "OPENED", 100, 100).unwrap();
    let id2 = o.coalesce(77, "inc:9", "RESOLVED", 120, 120).unwrap();
    assert_eq!(id1, id2);
    assert_eq!(o.records().len(), 1);
    let text = &o.get(&id1).unwrap().text;
    assert!(text.contains("- 100: OPENED"));
    assert!(text.contains("- 120: RESOLVED"));
    o.mark_delivered(&id1).unwrap();
    let next = o.coalesce(77, "inc:9", "REOPENED", 130, 130).unwrap();
    assert_ne!(next, id1);
    let other = o.coalesce(77, "inc:10", "X", 130, 130).unwrap();
    assert_ne!(other, next);
    assert_eq!(o.records().len(), 3);
}

#[tokio::test(flavor = "current_thread")]
async fn torn_tail_is_recovered_and_truncated_on_open() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("o.jsonl");
    let mut o = DurableOutbox::open(&path).unwrap();
    let id = o.enqueue(77, "inc:1", "good", 10).unwrap();
    drop(o);
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"message_id\":\"msg-2\",\"chat_id\":7")
            .unwrap();
    }
    let reopened = DurableOutbox::open(&path).unwrap();
    assert_eq!(reopened.records().len(), 1);
    assert_eq!(reopened.get(&id).unwrap().text, "good");
    // Torn bytes are gone and the next enqueue continues the sequence.
    let mut reopened = reopened;
    let next = reopened.enqueue(77, "inc:2", "after", 20).unwrap();
    assert_eq!(next, "msg-2");
    drop(reopened);
    assert_eq!(DurableOutbox::open(&path).unwrap().records().len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn coalesce_timeline_merges_three_stale_transitions_into_one() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("o.jsonl");
    let mut o = DurableOutbox::open(&path).unwrap();
    let a = o.enqueue(77, "inc:9", "OPENED", 100).unwrap();
    let b = o.enqueue(77, "inc:9", "REMINDER", 130).unwrap();
    let c = o.enqueue(77, "inc:9", "RESOLVED", 160).unwrap();
    let other = o.enqueue(88, "inc:10", "OTHER", 170).unwrap();

    let combined = o.coalesce_timeline("inc:9").unwrap().expect("combined");
    assert!(combined.contains("OPENED"));
    assert!(combined.contains("REMINDER"));
    assert!(combined.contains("RESOLVED"));
    assert!(combined.len() <= MAX_TIMELINE_BYTES);
    assert_eq!(o.get(&a).unwrap().text, combined);
    assert!(!o.get(&a).unwrap().superseded);
    assert!(o.get(&b).unwrap().superseded);
    assert!(o.get(&c).unwrap().superseded);
    assert!(!o.get(&other).unwrap().superseded);

    // Only the survivor plus the unrelated incident are due for delivery.
    let due: Vec<&str> = o.due(1000).iter().map(|r| r.message_id.as_str()).collect();
    assert_eq!(due, vec![a.as_str(), other.as_str()]);
    assert_eq!(o.coalesce_timeline("missing").unwrap(), None);
    let single = o.coalesce_timeline("inc:10").unwrap().unwrap();
    assert_eq!(single, "OTHER");

    // Superseded marks survive reopen.
    let reopened = DurableOutbox::open(&path).unwrap();
    assert!(reopened.get(&b).unwrap().superseded);
    assert!(reopened.get(&c).unwrap().superseded);
    assert_eq!(reopened.get(&a).unwrap().text, combined);
}

#[tokio::test(flavor = "current_thread")]
async fn coalesce_timeline_text_is_bounded() {
    let dir = tempdir().unwrap();
    let mut o = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let big = "x".repeat(3000);
    o.enqueue(77, "inc:big", &big, 1).unwrap();
    o.enqueue(77, "inc:big", &big, 2).unwrap();
    let combined = o.coalesce_timeline("inc:big").unwrap().unwrap();
    assert_eq!(combined.len(), MAX_TIMELINE_BYTES);
    assert_eq!(o.due(10).len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn mark_delivered_errors_for_missing_or_duplicate() {
    let dir = tempdir().unwrap();
    let mut o = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    assert_eq!(o.mark_delivered("nope"), Err(OutboxError::NotFound));
    let id = o.enqueue(77, "inc:1", "x", 1).unwrap();
    o.mark_delivered(&id).unwrap();
    assert_eq!(o.mark_delivered(&id), Err(OutboxError::NotPending));
    assert_eq!(o.mark_retry("nope", 1, 1, None), Err(OutboxError::NotFound));
}
