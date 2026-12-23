//! Bounded owner-managed prompt queue for chat channels.
//!
//! Entries are FIFO and identified by monotonically increasing ids. The turn
//! worker pops the head before starting a turn, so `/queue` edits and removals
//! can only touch pending prompts, never the in-flight prompt. On daemon
//! restart the queue starts empty (pending prompts are not replayed); the
//! durable session history and outbox are unaffected.

use std::collections::VecDeque;

/// Hard upper bound on configured queue depth (matches the bounded limits).
pub const MAX_QUEUE_CAPACITY: usize = 256;
/// Maximum bytes accepted for one queued prompt.
pub const MAX_QUEUED_PROMPT_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedPrompt {
    pub id: u64,
    pub text: String,
    pub session: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueError {
    Full { depth: usize, capacity: usize },
    NotFound(u64),
    EmptyText,
    TooLong { bytes: usize, max: usize },
}

/// Bounded FIFO queue with stable ids for pending prompts.
#[derive(Debug, Clone)]
pub struct PromptQueue {
    capacity: usize,
    next_id: u64,
    entries: VecDeque<QueuedPrompt>,
}

impl PromptQueue {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.clamp(1, MAX_QUEUE_CAPACITY),
            next_id: 1,
            entries: VecDeque::new(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn validate_text(text: &str) -> Result<&str, QueueError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(QueueError::EmptyText);
        }
        if trimmed.len() > MAX_QUEUED_PROMPT_BYTES {
            return Err(QueueError::TooLong {
                bytes: trimmed.len(),
                max: MAX_QUEUED_PROMPT_BYTES,
            });
        }
        Ok(trimmed)
    }

    pub fn enqueue(&mut self, text: &str, session: &str) -> Result<u64, QueueError> {
        let text = Self::validate_text(text)?;
        if self.entries.len() >= self.capacity {
            return Err(QueueError::Full {
                depth: self.entries.len(),
                capacity: self.capacity,
            });
        }
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push_back(QueuedPrompt {
            id,
            text: text.to_string(),
            session: session.to_string(),
        });
        Ok(id)
    }

    pub fn edit(&mut self, id: u64, text: &str) -> Result<(), QueueError> {
        let text = Self::validate_text(text)?;
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.id == id)
            .ok_or(QueueError::NotFound(id))?;
        entry.text = text.to_string();
        Ok(())
    }

    pub fn remove(&mut self, id: u64) -> Result<QueuedPrompt, QueueError> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.id == id)
            .ok_or(QueueError::NotFound(id))?;
        self.entries.remove(index).ok_or(QueueError::NotFound(id))
    }

    pub fn clear(&mut self) -> usize {
        let removed = self.entries.len();
        self.entries.clear();
        removed
    }

    /// Snapshot of pending prompts in FIFO order.
    pub fn list(&self) -> Vec<QueuedPrompt> {
        self.entries.iter().cloned().collect()
    }

    /// Pop the oldest pending prompt for execution.
    pub fn pop_next(&mut self) -> Option<QueuedPrompt> {
        self.entries.pop_front()
    }

    /// 1-based position of an id in the pending queue.
    pub fn position(&self, id: u64) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.id == id)
            .map(|index| index + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_order_and_edits_only_affect_pending_entries() {
        let mut queue = PromptQueue::new(3);
        let a = queue.enqueue("first", "s1").unwrap();
        let b = queue.enqueue("second", "s1").unwrap();
        queue.edit(a, "first edited").unwrap();
        let popped = queue.pop_next().unwrap();
        assert_eq!(popped.id, a);
        assert_eq!(popped.text, "first edited");
        // In-flight prompt (popped) cannot be edited or removed.
        assert_eq!(
            queue.edit(a, "mutate in-flight"),
            Err(QueueError::NotFound(a))
        );
        assert_eq!(queue.remove(a), Err(QueueError::NotFound(a)));
        queue.edit(b, "second edited").unwrap();
        assert_eq!(queue.list().len(), 1);
        assert_eq!(queue.position(b), Some(1));
        let removed = queue.remove(b).unwrap();
        assert_eq!(removed.text, "second edited");
        assert!(queue.is_empty());
    }

    #[test]
    fn overflow_is_rejected_with_counts_and_clear_keeps_ids_monotonic() {
        let mut queue = PromptQueue::new(2);
        let first = queue.enqueue("one", "s").unwrap();
        let second = queue.enqueue("two", "s").unwrap();
        assert_eq!(
            queue.enqueue("three", "s"),
            Err(QueueError::Full {
                depth: 2,
                capacity: 2
            })
        );
        assert_eq!(queue.clear(), 2);
        let next = queue.enqueue("four", "s").unwrap();
        assert!(next > second && next > first);
        assert_eq!(queue.list()[0].text, "four");
    }

    #[test]
    fn empty_and_oversized_prompts_are_rejected() {
        let mut queue = PromptQueue::new(1);
        assert_eq!(queue.enqueue("   ", "s"), Err(QueueError::EmptyText));
        let huge = "x".repeat(MAX_QUEUED_PROMPT_BYTES + 1);
        assert_eq!(
            queue.enqueue(&huge, "s"),
            Err(QueueError::TooLong {
                bytes: MAX_QUEUED_PROMPT_BYTES + 1,
                max: MAX_QUEUED_PROMPT_BYTES
            })
        );
        assert!(queue.is_empty());
    }
}
