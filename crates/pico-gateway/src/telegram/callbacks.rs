//! Bounded, TTL-bound inline-keyboard callback registry.
//!
//! Callback payloads are opaque short ids mapped to an action bound to the
//! owner, chat, session and action digest. Resolution is one-shot: a successful
//! resolve removes the entry, so a replayed button fails closed. Wrong
//! owner/chat/session keep the entry intact and fail closed; expired entries
//! are pruned and rejected.

use std::collections::BTreeMap;

/// Maximum pending callback bindings retained in memory.
pub const MAX_PENDING_CALLBACKS: usize = 128;
/// Lifetime of a pending callback binding in seconds.
pub const CALLBACK_TTL_SECS: u64 = 300;
/// Length of generated callback ids (lowercase hex characters).
pub const CALLBACK_ID_HEX_LEN: usize = 16;

/// Action encoded by a callback button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackAction {
    Approve { nonce: String },
    Deny { nonce: String },
    Clarification { question_id: String, choice: usize },
}

/// One registered callback binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackBinding {
    pub id: String,
    pub owner: String,
    pub chat_id: i64,
    pub session: String,
    pub action_digest: String,
    pub expires_at_unix: u64,
    pub action: CallbackAction,
}

/// Result of resolving a callback: the action plus the digest it was bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCallback {
    pub action: CallbackAction,
    pub action_digest: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackError {
    Unknown,
    Unauthorized,
    Expired,
    Mismatch,
}

impl std::fmt::Display for CallbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallbackError::Unknown => f.write_str("action is unknown or already handled"),
            CallbackError::Unauthorized => f.write_str("action is not bound to this chat"),
            CallbackError::Expired => f.write_str("action has expired"),
            CallbackError::Mismatch => {
                f.write_str("callback label does not match the stored action")
            }
        }
    }
}

impl std::error::Error for CallbackError {}

/// Bounded map of pending inline-keyboard actions.
#[derive(Debug, Default)]
pub struct PendingCallbacks {
    entries: BTreeMap<String, CallbackBinding>,
    counter: u64,
}

impl PendingCallbacks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Remove all entries expired at `now`.
    pub fn prune(&mut self, now: u64) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, binding| now < binding.expires_at_unix);
        before - self.entries.len()
    }

    /// Register a binding and return its opaque callback id.
    ///
    /// The id is derived from a hash of the binding plus a monotonic counter;
    /// it never exposes the nonce, question id or action data.
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &mut self,
        owner: &str,
        chat_id: i64,
        session: &str,
        action_digest: &str,
        action: CallbackAction,
        now: u64,
    ) -> String {
        self.prune(now);
        if self.entries.len() >= MAX_PENDING_CALLBACKS {
            if let Some(first) = self.entries.keys().next().cloned() {
                self.entries.remove(&first);
            }
        }
        let expires_at_unix = now.saturating_add(CALLBACK_TTL_SECS);
        let id = loop {
            let nonce = self.counter;
            self.counter = self.counter.wrapping_add(1);
            let seed = format!(
                "{owner}\0{chat_id}\0{session}\0{action_digest}\0{nonce}\0{action:?}\0{expires_at_unix}"
            );
            let id = format!("{:016x}", fnv1a64(seed.as_bytes()));
            if !self.entries.contains_key(&id) {
                break id;
            }
        };
        self.entries.insert(
            id.clone(),
            CallbackBinding {
                id: id.clone(),
                owner: owner.to_string(),
                chat_id,
                session: session.to_string(),
                action_digest: action_digest.to_string(),
                expires_at_unix,
                action,
            },
        );
        id
    }

    /// Resolve a callback id, enforcing owner/chat/session binding, TTL and
    /// one-shot consumption. Nothing is removed on unauthorized/unknown errors.
    pub fn resolve(
        &mut self,
        id: &str,
        owner: &str,
        chat_id: i64,
        session: &str,
        now: u64,
    ) -> Result<ResolvedCallback, CallbackError> {
        self.resolve_checked(id, owner, chat_id, session, now, None)
    }

    /// Like [`resolve`], but when `expect_approve` is `Some`, the stored action
    /// must also match the visible callback label (`ap:` = true, `dn:` = false).
    /// A mismatch fails closed **without** consuming the binding.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_checked(
        &mut self,
        id: &str,
        owner: &str,
        chat_id: i64,
        session: &str,
        now: u64,
        expect_approve: Option<bool>,
    ) -> Result<ResolvedCallback, CallbackError> {
        let Some(binding) = self.entries.get(id) else {
            return Err(CallbackError::Unknown);
        };
        if now >= binding.expires_at_unix {
            self.entries.remove(id);
            return Err(CallbackError::Expired);
        }
        if binding.owner != owner || binding.chat_id != chat_id || binding.session != session {
            return Err(CallbackError::Unauthorized);
        }
        let kind_matches = match (expect_approve, &binding.action) {
            (Some(true), CallbackAction::Approve { .. }) => true,
            (Some(false), CallbackAction::Deny { .. }) => true,
            (Some(_), _) => false,
            (None, _) => true,
        };
        if !kind_matches {
            return Err(CallbackError::Mismatch);
        }
        let binding = self.entries.remove(id).ok_or(CallbackError::Unknown)?;
        Ok(ResolvedCallback {
            action: binding.action,
            action_digest: binding.action_digest,
        })
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x00000100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action() -> CallbackAction {
        CallbackAction::Approve {
            nonce: "a".repeat(64),
        }
    }

    #[test]
    fn generated_id_is_short_hex_and_hides_nonce() {
        let mut reg = PendingCallbacks::new();
        let id = reg.register("42", 77, "telegram", "digest", action(), 100);
        assert_eq!(id.len(), CALLBACK_ID_HEX_LEN);
        assert!(id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert!(!id.contains("aaaa"));
    }

    #[test]
    fn resolve_is_one_shot() {
        let mut reg = PendingCallbacks::new();
        let id = reg.register("42", 77, "telegram", "digest", action(), 100);
        let resolved = reg.resolve(&id, "42", 77, "telegram", 101).unwrap();
        assert_eq!(resolved.action, action());
        assert_eq!(resolved.action_digest, "digest");
        assert_eq!(
            reg.resolve(&id, "42", 77, "telegram", 102),
            Err(CallbackError::Unknown)
        );
        assert_eq!(reg.len(), 0);
    }

    #[test]
    fn wrong_owner_chat_or_session_fails_closed_without_consuming() {
        let mut reg = PendingCallbacks::new();
        let id = reg.register("42", 77, "telegram", "digest", action(), 100);
        assert_eq!(
            reg.resolve(&id, "999", 77, "telegram", 101),
            Err(CallbackError::Unauthorized)
        );
        assert_eq!(
            reg.resolve(&id, "42", 88, "telegram", 101),
            Err(CallbackError::Unauthorized)
        );
        assert_eq!(
            reg.resolve(&id, "42", 77, "other-session", 101),
            Err(CallbackError::Unauthorized)
        );
        assert_eq!(reg.len(), 1);
        assert!(reg.resolve(&id, "42", 77, "telegram", 101).is_ok());
    }

    #[test]
    fn expiry_prunes_and_rejects() {
        let mut reg = PendingCallbacks::new();
        let id = reg.register("42", 77, "telegram", "digest", action(), 100);
        assert_eq!(
            reg.resolve(&id, "42", 77, "telegram", 100 + CALLBACK_TTL_SECS),
            Err(CallbackError::Expired)
        );
        assert!(reg.is_empty());
    }

    #[test]
    fn capacity_is_bounded() {
        let mut reg = PendingCallbacks::new();
        for i in 0..(MAX_PENDING_CALLBACKS + 10) {
            reg.register(
                "42",
                77,
                "telegram",
                "digest",
                CallbackAction::Deny {
                    nonce: format!("deny-{i}"),
                },
                100,
            );
        }
        assert_eq!(reg.len(), MAX_PENDING_CALLBACKS);
    }
}
