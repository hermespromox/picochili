mod common;

use common::{msg, private, run, Handler, MemStore, OWNER, OWNER_CHAT};
use pico_gateway::{
    ChatKind, Command, IgnoreReason, RejectionKind, TelegramProcessor, UpdateStatus,
};

#[test]
fn owner_message_is_accepted_and_dedupe_precedes_offset() {
    let mut proc = TelegramProcessor::new(OWNER, OWNER_CHAT);
    let (store, handler, out) = run(&mut proc, vec![private(10, "/status")]);
    assert_eq!(handler.calls.len(), 1);
    assert_eq!(handler.calls[0].1, Some(Command::Status));
    assert_eq!(store.accepted.len(), 1);
    assert_eq!(out.next_offset, Some(11));
    assert_eq!(
        store.events,
        vec![
            "persist_accepted:10".to_string(),
            "persist_key:tg-update:10".to_string(),
            "advance:11".to_string(),
        ]
    );
    assert_eq!(
        out.statuses,
        vec![UpdateStatus::Executed {
            update_id: 10,
            command: Some(Command::Status),
        }]
    );
}

#[test]
fn wrong_sender_is_rejected_without_retaining_text() {
    let mut proc = TelegramProcessor::new(OWNER, OWNER_CHAT);
    let secret = "secret-owner-token-123";
    let update = msg(11, 999, OWNER_CHAT, ChatKind::Private, secret);
    let (store, handler, out) = run(&mut proc, vec![update]);
    assert!(handler.calls.is_empty());
    assert!(store.accepted.is_empty());
    assert_eq!(store.rejections, vec![(11, RejectionKind::Unauthorized)]);
    assert!(store.keys.contains("tg-update:11"));
    assert!(store.events.iter().all(|e| !e.contains(secret)));
    assert!(!format!("{:?}", out).contains(secret));
    assert_eq!(
        out.statuses,
        vec![UpdateStatus::Rejected {
            update_id: 11,
            kind: RejectionKind::Unauthorized,
        }]
    );
    assert_eq!(store.offset, Some(12));
}

#[test]
fn wrong_chat_is_rejected_even_with_owner_sender() {
    let mut proc = TelegramProcessor::new(OWNER, OWNER_CHAT);
    let update = msg(12, OWNER, 888, ChatKind::Private, "hello");
    let (store, handler, _) = run(&mut proc, vec![update]);
    assert!(handler.calls.is_empty());
    assert_eq!(store.rejections, vec![(12, RejectionKind::Unauthorized)]);
}

#[test]
fn oversized_text_is_rejected_without_retaining_text() {
    let mut proc = TelegramProcessor::new(OWNER, OWNER_CHAT);
    let big = "x".repeat(4097);
    let (store, handler, out) = run(&mut proc, vec![private(13, &big)]);
    assert!(handler.calls.is_empty());
    assert!(store.accepted.is_empty());
    assert_eq!(store.rejections, vec![(13, RejectionKind::Oversized)]);
    assert!(store.events.iter().all(|e| !e.contains("xxxx")));
    assert_eq!(
        out.statuses[0],
        UpdateStatus::Rejected {
            update_id: 13,
            kind: RejectionKind::Oversized,
        }
    );
}

#[test]
fn oversized_update_bytes_is_rejected() {
    let mut proc = TelegramProcessor::new(OWNER, OWNER_CHAT).with_max_update_bytes(80);
    let (store, handler, out) = run(
        &mut proc,
        vec![private(14, "a short but too big json body")],
    );
    assert!(handler.calls.is_empty());
    assert_eq!(store.rejections, vec![(14, RejectionKind::Oversized)]);
    assert_eq!(
        out.statuses[0],
        UpdateStatus::Rejected {
            update_id: 14,
            kind: RejectionKind::Oversized,
        }
    );
}

#[test]
fn edited_messages_are_ignored() {
    let mut proc = TelegramProcessor::new(OWNER, OWNER_CHAT);
    let mut update = private(15, "/status");
    update.edited_message = update.message.clone();
    update.message = None;
    let (store, handler, out) = run(&mut proc, vec![update]);
    assert!(handler.calls.is_empty());
    assert!(store.accepted.is_empty());
    assert!(store.rejections.is_empty());
    assert_eq!(store.offset, Some(16));
    assert_eq!(
        out.statuses[0],
        UpdateStatus::Ignored {
            update_id: 15,
            reason: IgnoreReason::EditedMessage,
        }
    );
}

#[test]
fn group_chats_are_ignored() {
    let mut proc = TelegramProcessor::new(OWNER, OWNER_CHAT);
    let update = msg(16, OWNER, OWNER_CHAT, ChatKind::Group, "/status");
    let (store, handler, out) = run(&mut proc, vec![update]);
    assert!(handler.calls.is_empty());
    assert!(store.rejections.is_empty());
    assert_eq!(
        out.statuses[0],
        UpdateStatus::Ignored {
            update_id: 16,
            reason: IgnoreReason::GroupChat,
        }
    );
}

#[test]
fn duplicate_update_is_not_executed_twice() {
    let mut proc = TelegramProcessor::new(OWNER, OWNER_CHAT);
    let mut store = MemStore::default();
    let mut handler = Handler::default();
    let first = proc
        .process_batch(vec![private(20, "/help")], &mut store, &mut handler)
        .unwrap();
    let second = proc
        .process_batch(vec![private(20, "/help")], &mut store, &mut handler)
        .unwrap();
    assert_eq!(handler.calls.len(), 1);
    assert_eq!(store.accepted.len(), 1);
    assert_eq!(
        first.statuses[0],
        UpdateStatus::Executed {
            update_id: 20,
            command: Some(Command::Help),
        }
    );
    assert_eq!(
        second.statuses[0],
        UpdateStatus::Duplicate { update_id: 20 }
    );
    assert_eq!(second.next_offset, Some(21));
    assert_eq!(store.offset, Some(21));
}

#[test]
fn batch_advances_offset_to_last_update_plus_one() {
    let mut proc = TelegramProcessor::new(OWNER, OWNER_CHAT);
    let updates = vec![
        private(30, "/status"),
        private(31, "hello"),
        private(32, "/cancel"),
    ];
    let (store, handler, out) = run(&mut proc, updates);
    assert_eq!(handler.calls.len(), 3);
    assert_eq!(handler.calls[1].1, None);
    assert_eq!(handler.calls[2].1, Some(Command::Cancel));
    assert_eq!(out.next_offset, Some(33));
    assert_eq!(store.offset, Some(33));
    assert_eq!(store.keys.len(), 3);
}

#[test]
fn empty_batch_does_not_advance_offset() {
    let mut proc = TelegramProcessor::new(OWNER, OWNER_CHAT);
    let (store, handler, out) = run(&mut proc, vec![]);
    assert!(handler.calls.is_empty());
    assert_eq!(out.next_offset, None);
    assert_eq!(store.offset, None);
    assert!(store.events.is_empty());
}
