use pico_gateway::{
    BatchOutcome, Chat, ChatKind, Command, Message, RawUpdate, RejectionKind, StoreError,
    TelegramProcessor, UpdateHandler, UpdateStore, User,
};
use std::collections::HashSet;

pub const OWNER: i64 = 42;
pub const OWNER_CHAT: i64 = 77;

#[derive(Default)]
pub struct MemStore {
    pub keys: HashSet<String>,
    pub accepted: Vec<(i64, String)>,
    pub rejections: Vec<(i64, RejectionKind)>,
    pub events: Vec<String>,
    pub offset: Option<i64>,
}

impl UpdateStore for MemStore {
    fn has_dedupe_key(&self, key: &str) -> bool {
        self.keys.contains(key)
    }
    fn persist_accepted(&mut self, update_id: i64, text: &str) -> Result<(), StoreError> {
        self.accepted.push((update_id, text.to_string()));
        self.events.push(format!("persist_accepted:{update_id}"));
        Ok(())
    }
    fn persist_dedupe_key(&mut self, key: &str) -> Result<(), StoreError> {
        self.keys.insert(key.to_string());
        self.events.push(format!("persist_key:{key}"));
        Ok(())
    }
    fn advance_offset(&mut self, next_offset: i64) -> Result<(), StoreError> {
        self.offset = Some(next_offset);
        self.events.push(format!("advance:{next_offset}"));
        Ok(())
    }
    fn record_rejection(&mut self, update_id: i64, kind: RejectionKind) -> Result<(), StoreError> {
        self.rejections.push((update_id, kind));
        self.events.push(format!("reject:{update_id}:{kind:?}"));
        Ok(())
    }
}

#[derive(Default)]
pub struct Handler {
    pub calls: Vec<(i64, Option<Command>, String)>,
}

impl UpdateHandler for Handler {
    fn handle_message(&mut self, update_id: i64, command: Option<Command>, text: &str) {
        self.calls.push((update_id, command, text.to_string()));
    }
}

pub fn msg(update_id: i64, user: i64, chat: i64, kind: ChatKind, text: &str) -> RawUpdate {
    RawUpdate {
        update_id,
        message: Some(Message {
            message_id: update_id,
            chat: Chat { id: chat, kind },
            from: Some(User { id: user }),
            date: 0,
            text: Some(text.to_string()),
        }),
        edited_message: None,
    }
}

pub fn private(update_id: i64, text: &str) -> RawUpdate {
    msg(update_id, OWNER, OWNER_CHAT, ChatKind::Private, text)
}

pub fn run(
    proc: &mut TelegramProcessor,
    updates: Vec<RawUpdate>,
) -> (MemStore, Handler, BatchOutcome) {
    let mut store = MemStore::default();
    let mut handler = Handler::default();
    let out = proc
        .process_batch(updates, &mut store, &mut handler)
        .unwrap();
    (store, handler, out)
}
