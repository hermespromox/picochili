use pico_tools::approval::{Approval, ApprovalError, ApprovalStore, Clock, FixedClock};
use pico_tools::PendingApprovals;

const DIGEST: &str = "abababababababababababababababababababababababababababababababab";

fn template(operation: &str, owner: &str, expires_at_unix: u64) -> Approval {
    Approval {
        operation: operation.to_string(),
        args_digest: DIGEST.to_string(),
        owner: owner.to_string(),
        expires_at_unix,
        nonce: String::new(),
    }
}

#[test]
fn request_approve_then_use_through_approval_store() {
    let clock = FixedClock::new(100);
    let mut pending = PendingApprovals::new();
    let nonce = pending
        .request(template("write_file", "owner-1", 1000))
        .unwrap();
    assert_eq!(nonce.len(), 64);
    assert!(pending.contains(&nonce));

    let approval = pending
        .approve("owner-1", &nonce, clock.now_unix())
        .expect("approved");
    assert_eq!(approval.nonce, nonce);
    assert_eq!(approval.operation, "write_file");
    assert_eq!(approval.args_digest, DIGEST);
    assert_eq!(approval.owner, "owner-1");
    assert!(!pending.contains(&nonce));

    let mut used = ApprovalStore::new();
    used.verify_and_consume_digest(&approval, "write_file", DIGEST, "owner-1", &clock)
        .expect("usable once");
    assert_eq!(
        used.verify_and_consume_digest(&approval, "write_file", DIGEST, "owner-1", &clock),
        Err(ApprovalError::NonceReused)
    );
    assert_eq!(
        pending.approve("owner-1", &nonce, clock.now_unix()),
        Err(ApprovalError::UnknownNonce)
    );
}

#[test]
fn deny_removes_pending_request() {
    let mut pending = PendingApprovals::new();
    let nonce = pending
        .request(template("patch_file", "owner-1", 1000))
        .unwrap();
    pending.deny("owner-1", &nonce).unwrap();
    assert!(!pending.contains(&nonce));
    assert_eq!(
        pending.deny("owner-1", &nonce),
        Err(ApprovalError::UnknownNonce)
    );
    assert_eq!(
        pending.approve("owner-1", &nonce, 100),
        Err(ApprovalError::UnknownNonce)
    );
}

#[test]
fn expiry_is_checked_with_injected_clock_and_polled() {
    let mut clock = FixedClock::new(100);
    let mut pending = PendingApprovals::new();
    let nonce = pending
        .request(template("write_file", "owner-1", 200))
        .unwrap();
    clock.set(199);
    assert!(pending.poll_expired(clock.now_unix()).is_empty());
    clock.set(200);
    assert_eq!(
        pending.approve("owner-1", &nonce, clock.now_unix()),
        Err(ApprovalError::Expired)
    );
    assert!(!pending.contains(&nonce));

    let n2 = pending
        .request(template("write_file", "owner-1", 300))
        .unwrap();
    let n3 = pending
        .request(template("patch_file", "owner-1", 400))
        .unwrap();
    assert_eq!(pending.poll_expired(350), vec![n2]);
    assert_eq!(pending.len(), 1);
    assert!(pending.contains(&n3));
}

#[test]
fn unknown_nonce_is_rejected() {
    let mut pending = PendingApprovals::new();
    let _ = pending
        .request(template("write_file", "owner-1", 1000))
        .unwrap();
    assert_eq!(
        pending.approve("owner-1", "deadbeef", 100),
        Err(ApprovalError::UnknownNonce)
    );
    assert_eq!(
        pending.deny("owner-1", "deadbeef"),
        Err(ApprovalError::UnknownNonce)
    );
}

#[test]
fn cap_evicts_oldest_entry() {
    let mut pending = PendingApprovals::with_capacity(2);
    let a = pending
        .request(template("write_file", "owner-1", 1000))
        .unwrap();
    let b = pending
        .request(template("write_file", "owner-1", 1000))
        .unwrap();
    let c = pending
        .request(template("patch_file", "owner-1", 1000))
        .unwrap();
    assert_eq!(pending.len(), 2);
    assert!(!pending.contains(&a));
    assert!(pending.contains(&b) && pending.contains(&c));
    assert_eq!(
        pending.approve("owner-1", &a, 100),
        Err(ApprovalError::UnknownNonce)
    );
    assert!(pending.approve("owner-1", &c, 100).is_ok());
}

#[test]
fn wrong_owner_is_rejected_without_consuming_entry() {
    let mut pending = PendingApprovals::new();
    let nonce = pending
        .request(template("write_file", "owner-1", 1000))
        .unwrap();
    assert_eq!(
        pending.approve("intruder", &nonce, 100),
        Err(ApprovalError::OwnerMismatch)
    );
    assert_eq!(
        pending.deny("intruder", &nonce),
        Err(ApprovalError::OwnerMismatch)
    );
    assert!(pending.contains(&nonce));
    assert_eq!(
        pending.approve("owner-1", &nonce, 100).unwrap().nonce,
        nonce
    );
}

#[test]
fn nonce_derivation_is_deterministic_from_operation_digest_and_counter() {
    let mut first = PendingApprovals::new();
    let mut second = PendingApprovals::new();
    let a1 = first
        .request(template("write_file", "owner-1", 1000))
        .unwrap();
    let a2 = second
        .request(template("write_file", "owner-1", 1000))
        .unwrap();
    assert_eq!(a1, a2);
    let b1 = first
        .request(template("patch_file", "owner-1", 1000))
        .unwrap();
    let b2 = second
        .request(template("patch_file", "owner-1", 1000))
        .unwrap();
    assert_eq!(b1, b2);
    assert_ne!(a1, b1);
    // Raw arguments are never part of the store: only the digest is held.
    let debug = format!("{first:?}");
    assert!(!debug.contains("secret"));
}
