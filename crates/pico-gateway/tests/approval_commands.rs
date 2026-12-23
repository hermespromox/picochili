#[path = "common/async_fakes.rs"]
mod fakes;

use fakes::{update, FakeApi, FakeDedupe, TestClock, CHAT, OWNER};
use pico_gateway::{
    parse_approval_command, ApprovalCommand, ApprovalParse, BoxFuture, Clock, Command,
    DurableOutbox, RejectionKind, TelegramHandler, TelegramService, UpdateStatus,
    MAX_APPROVAL_NONCE_BYTES,
};
use std::sync::Arc;
use tempfile::tempdir;

#[derive(Default)]
struct RecordingHandler {
    texts: Vec<String>,
    commands: Vec<Command>,
    approves: Vec<String>,
    denies: Vec<String>,
    invalids: Vec<String>,
}

impl TelegramHandler for RecordingHandler {
    fn on_text(&mut self, text: &str) -> BoxFuture<'_, Result<Vec<String>, String>> {
        let text = text.to_string();
        Box::pin(async move {
            self.texts.push(text);
            Ok(vec!["text-ok".to_string()])
        })
    }
    fn on_command(&mut self, command: Command) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async move {
            self.commands.push(command);
            Ok(Some("cmd-ok".to_string()))
        })
    }
    fn on_approve(&mut self, nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let nonce = nonce.to_string();
        Box::pin(async move {
            self.approves.push(nonce);
            Ok(Some("approved".to_string()))
        })
    }
    fn on_deny(&mut self, nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let nonce = nonce.to_string();
        Box::pin(async move {
            self.denies.push(nonce);
            Ok(Some("denied".to_string()))
        })
    }
    fn on_invalid_approval(&mut self, name: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let name = name.to_string();
        Box::pin(async move {
            self.invalids.push(name);
            Ok(Some("invalid".to_string()))
        })
    }
}

fn service(clock: &Arc<TestClock>) -> TelegramService {
    let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
    TelegramService::new(OWNER, CHAT, dyn_clock)
}

#[test]
fn parser_recognizes_approve_and_deny() {
    assert_eq!(
        parse_approval_command("/approve abc123"),
        ApprovalParse::Command(ApprovalCommand::Approve {
            nonce: "abc123".to_string()
        })
    );
    assert_eq!(
        parse_approval_command("/deny@mybot nonce-1_2"),
        ApprovalParse::Command(ApprovalCommand::Deny {
            nonce: "nonce-1_2".to_string()
        })
    );
    assert_eq!(
        parse_approval_command("/status"),
        ApprovalParse::NotApproval
    );
    assert_eq!(
        parse_approval_command("/approve"),
        ApprovalParse::Invalid {
            name: "approve".to_string()
        }
    );
    assert_eq!(
        parse_approval_command("/deny abc def"),
        ApprovalParse::Invalid {
            name: "deny".to_string()
        }
    );
}

#[test]
fn too_long_nonce_is_rejected_without_retaining_text() {
    let nonce = "z".repeat(MAX_APPROVAL_NONCE_BYTES + 1);
    let parsed = parse_approval_command(&format!("/approve {nonce}"));
    assert_eq!(
        parsed,
        ApprovalParse::Invalid {
            name: "approve".to_string()
        }
    );
    assert!(!format!("{parsed:?}").contains(&nonce));
}

#[tokio::test(flavor = "current_thread")]
async fn service_dispatches_approve_and_deny_to_handler_hooks() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![
        update(50, OWNER, CHAT, "private", "/approve nonce-abc"),
        update(51, OWNER, CHAT, "private", "/deny nonce-def"),
        update(52, OWNER, CHAT, "private", "/status"),
        update(53, OWNER, CHAT, "private", "plain"),
    ]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = RecordingHandler::default();
    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(handler.approves, vec!["nonce-abc".to_string()]);
    assert_eq!(handler.denies, vec!["nonce-def".to_string()]);
    assert_eq!(handler.commands, vec![Command::Status]);
    assert_eq!(handler.texts, vec!["plain".to_string()]);
    assert_eq!(report.replies_enqueued, 4);
    assert_eq!(report.next_offset, Some(54));
    assert!(report
        .statuses
        .iter()
        .any(|s| matches!(s, UpdateStatus::Executed { update_id: 50, .. })));
}

#[tokio::test(flavor = "current_thread")]
async fn handler_error_does_not_consume_update_or_advance_offset() {
    struct FailOnce {
        fail: bool,
        seen: Vec<String>,
    }
    impl TelegramHandler for FailOnce {
        fn on_text(&mut self, _text: &str) -> BoxFuture<'_, Result<Vec<String>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn on_command(
            &mut self,
            _command: Command,
        ) -> BoxFuture<'_, Result<Option<String>, String>> {
            Box::pin(async { Ok(None) })
        }
        fn on_approve(&mut self, nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
            let nonce = nonce.to_string();
            Box::pin(async move {
                self.seen.push(nonce);
                if self.fail {
                    self.fail = false;
                    Err("transient approval failure".to_string())
                } else {
                    Ok(Some("approved".to_string()))
                }
            })
        }
    }
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    api.push_updates(Ok(vec![update(
        80,
        OWNER,
        CHAT,
        "private",
        "/approve nonce-retry",
    )]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = FailOnce {
        fail: true,
        seen: Vec::new(),
    };
    let err = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap_err();
    assert!(err.contains("transient approval failure"), "{err}");
    assert_eq!(
        dedupe.offset, None,
        "offset must not advance on handler error"
    );
    assert!(
        !dedupe.events.iter().any(|e| e.contains("80")),
        "update 80 must not be durably marked seen: {:?}",
        dedupe.events
    );
    api.push_updates(Ok(vec![update(
        80,
        OWNER,
        CHAT,
        "private",
        "/approve nonce-retry",
    )]));
    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(
        handler.seen,
        vec!["nonce-retry".to_string(), "nonce-retry".to_string()]
    );
    assert_eq!(report.next_offset, Some(81));
    assert_eq!(dedupe.offset, Some(81));
}

#[tokio::test(flavor = "current_thread")]
async fn unauthorized_approve_is_rejected_without_retaining_text() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    let secret = "approve-secret-nonce-xyz";
    api.push_updates(Ok(vec![
        update(60, 999, CHAT, "private", &format!("/approve {secret}")),
        update(61, OWNER, 888, "private", &format!("/approve {secret}")),
    ]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = RecordingHandler::default();
    let report = svc
        .poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert_eq!(
        report.statuses,
        vec![
            UpdateStatus::Rejected {
                update_id: 60,
                kind: RejectionKind::Unauthorized
            },
            UpdateStatus::Rejected {
                update_id: 61,
                kind: RejectionKind::Unauthorized
            }
        ]
    );
    assert!(handler.approves.is_empty() && handler.commands.is_empty());
    assert!(dedupe.events.iter().all(|e| !e.contains(secret)));
    assert!(!format!("{:?}", outbox.records()).contains(secret));
    assert!(outbox.records().is_empty());
    assert_eq!(dedupe.offset, Some(62));
}

#[tokio::test(flavor = "current_thread")]
async fn service_routes_too_long_nonce_to_invalid_hook() {
    let dir = tempdir().unwrap();
    let mut outbox = DurableOutbox::open(dir.path().join("o.jsonl")).unwrap();
    let clock = Arc::new(TestClock::new(100));
    let mut svc = service(&clock);
    let api = FakeApi::default();
    let nonce = "q".repeat(MAX_APPROVAL_NONCE_BYTES + 20);
    api.push_updates(Ok(vec![update(
        70,
        OWNER,
        CHAT,
        "private",
        &format!("/approve {nonce}"),
    )]));
    let mut dedupe = FakeDedupe::default();
    let mut handler = RecordingHandler::default();
    svc.poll_once(&api, &mut dedupe, &mut handler, &mut outbox)
        .await
        .unwrap();
    assert!(handler.approves.is_empty());
    assert_eq!(handler.invalids, vec!["approve".to_string()]);
    assert!(!format!("{:?}", outbox.records()).contains(&nonce));
}
