//! Markdown memory documents and explicit proposals (Phase 4 P4.1).
//!
//! MEMORY.md and USER.md are separate scopes. Edits are explicit `Add`,
//! `Replace` or `Remove` actions and require a matching document revision.
//! Edits whose result exceeds the 8 KiB per-document cap fail instead of being
//! silently truncated (in particular a correction is never partially applied).
//! Durable edits proposed by the model are always returned as a
//! [`PendingMemoryProposal`]; only an explicit confirmation (owner approval)
//! mutates the document. Owner edits still supply an expected revision.

use std::fmt;

pub const MAX_MEMORY_DOC_BYTES: usize = 8 * 1024;
/// Alias matching context planner naming.
pub const MAX_MEMORY_BYTES: usize = MAX_MEMORY_DOC_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryFile {
    Memory,
    User,
}

impl MemoryFile {
    pub fn filename(self) -> &'static str {
        match self {
            Self::Memory => "MEMORY.md",
            Self::User => "USER.md",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryAction {
    Add { content: String },
    Replace { old_text: String, new_text: String },
    Remove { old_text: String },
}

/// A model-proposed durable edit awaiting explicit owner confirmation.
/// It does not mutate any document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMemoryProposal {
    pub file: MemoryFile,
    pub action: MemoryAction,
    /// Document revision observed when the proposal was created.
    pub base_revision: u64,
    /// Resulting content if confirmed, for review/diff display.
    pub proposed_content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDocument {
    pub file: MemoryFile,
    content: String,
    revision: u64,
}

impl MemoryDocument {
    pub fn new(file: MemoryFile, content: impl Into<String>) -> Result<Self, MemoryError> {
        let content = content.into();
        if content.len() > MAX_MEMORY_DOC_BYTES {
            return Err(MemoryError::DocumentTooLarge {
                file,
                bytes: content.len(),
                limit: MAX_MEMORY_DOC_BYTES,
            });
        }
        Ok(Self {
            file,
            content,
            revision: 1,
        })
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn len(&self) -> usize {
        self.content.len()
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryError {
    DocumentTooLarge {
        file: MemoryFile,
        bytes: usize,
        limit: usize,
    },
    ActionTooLarge {
        file: MemoryFile,
        bytes: usize,
        limit: usize,
    },
    RevisionConflict {
        file: MemoryFile,
        expected: u64,
        actual: u64,
    },
    EmptyAction,
    NoChange {
        file: MemoryFile,
    },
    NotFound {
        file: MemoryFile,
        old_text: String,
    },
    AmbiguousMatch {
        file: MemoryFile,
        old_text: String,
        count: usize,
    },
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DocumentTooLarge { file, bytes, limit } => write!(
                f,
                "{} is {bytes} bytes, exceeds cap of {limit} bytes; refusing to truncate",
                file.filename()
            ),
            Self::ActionTooLarge { file, bytes, limit } => write!(
                f,
                "proposed edit to {} would be {bytes} bytes, exceeds cap of {limit} bytes; refusing to truncate",
                file.filename()
            ),
            Self::RevisionConflict {
                file,
                expected,
                actual,
            } => write!(
                f,
                "revision conflict on {}: expected {expected}, current is {actual}",
                file.filename()
            ),
            Self::EmptyAction => write!(f, "memory action must not be empty"),
            Self::NoChange { file } => write!(f, "memory action makes no change to {}", file.filename()),
            Self::NotFound { file, old_text } => write!(
                f,
                "text to replace/remove was not found in {}: {old_text:?}",
                file.filename()
            ),
            Self::AmbiguousMatch {
                file,
                old_text,
                count,
            } => write!(
                f,
                "text to replace/remove matches {count} times in {}; only a unique match is accepted: {old_text:?}",
                file.filename()
            ),
        }
    }
}

impl std::error::Error for MemoryError {}

fn simulate(file: MemoryFile, current: &str, action: &MemoryAction) -> Result<String, MemoryError> {
    let next = match action {
        MemoryAction::Add { content } => {
            if content.is_empty() {
                return Err(MemoryError::EmptyAction);
            }
            if current.is_empty() {
                content.clone()
            } else if current.ends_with('\n') {
                format!("{current}{content}")
            } else {
                format!("{current}\n{content}")
            }
        }
        MemoryAction::Replace { old_text, new_text } => {
            if old_text.is_empty() {
                return Err(MemoryError::EmptyAction);
            }
            let count = current.matches(old_text.as_str()).count();
            if count == 0 {
                return Err(MemoryError::NotFound {
                    file,
                    old_text: old_text.clone(),
                });
            }
            if count > 1 {
                return Err(MemoryError::AmbiguousMatch {
                    file,
                    old_text: old_text.clone(),
                    count,
                });
            }
            current.replacen(old_text.as_str(), new_text, 1)
        }
        MemoryAction::Remove { old_text } => {
            if old_text.is_empty() {
                return Err(MemoryError::EmptyAction);
            }
            let count = current.matches(old_text.as_str()).count();
            if count == 0 {
                return Err(MemoryError::NotFound {
                    file,
                    old_text: old_text.clone(),
                });
            }
            if count > 1 {
                return Err(MemoryError::AmbiguousMatch {
                    file,
                    old_text: old_text.clone(),
                    count,
                });
            }
            current.replacen(old_text.as_str(), "", 1)
        }
    };
    if next == current {
        return Err(MemoryError::NoChange { file });
    }
    if next.len() > MAX_MEMORY_DOC_BYTES {
        return Err(MemoryError::ActionTooLarge {
            file,
            bytes: next.len(),
            limit: MAX_MEMORY_DOC_BYTES,
        });
    }
    Ok(next)
}

/// In-memory view of the two approved memory documents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryStore {
    memory: MemoryDocument,
    user: MemoryDocument,
}

impl MemoryStore {
    pub fn new(memory_md: &str, user_md: &str) -> Result<Self, MemoryError> {
        Ok(Self {
            memory: MemoryDocument::new(MemoryFile::Memory, memory_md)?,
            user: MemoryDocument::new(MemoryFile::User, user_md)?,
        })
    }

    pub fn document(&self, file: MemoryFile) -> &MemoryDocument {
        match file {
            MemoryFile::Memory => &self.memory,
            MemoryFile::User => &self.user,
        }
    }

    fn document_mut(&mut self, file: MemoryFile) -> &mut MemoryDocument {
        match file {
            MemoryFile::Memory => &mut self.memory,
            MemoryFile::User => &mut self.user,
        }
    }

    /// Create a pending proposal for a durable edit proposed by the model.
    /// Validates revision, match and size immediately, but never mutates.
    pub fn propose_model(
        &self,
        file: MemoryFile,
        action: MemoryAction,
    ) -> Result<PendingMemoryProposal, MemoryError> {
        let document = self.document(file);
        let proposed_content = simulate(file, &document.content, &action)?;
        Ok(PendingMemoryProposal {
            file,
            action,
            base_revision: document.revision,
            proposed_content,
        })
    }

    /// Confirm a pending model proposal after explicit owner approval.
    /// Rejects if the document changed since the proposal was created.
    pub fn confirm_proposal(
        &mut self,
        proposal: PendingMemoryProposal,
    ) -> Result<MemoryDocument, MemoryError> {
        let document = self.document(proposal.file);
        if document.revision != proposal.base_revision {
            return Err(MemoryError::RevisionConflict {
                file: proposal.file,
                expected: proposal.base_revision,
                actual: document.revision,
            });
        }
        let next = simulate(
            proposal.file,
            &self.document(proposal.file).content,
            &proposal.action,
        )?;
        let document = self.document_mut(proposal.file);
        document.content = next;
        document.revision += 1;
        Ok(document.clone())
    }

    /// Apply an owner-authored edit immediately, still checking the supplied
    /// expected revision to prevent lost updates.
    pub fn apply_owner(
        &mut self,
        file: MemoryFile,
        expected_revision: u64,
        action: MemoryAction,
    ) -> Result<MemoryDocument, MemoryError> {
        let actual = self.document(file).revision;
        if actual != expected_revision {
            return Err(MemoryError::RevisionConflict {
                file,
                expected: expected_revision,
                actual,
            });
        }
        let next = simulate(file, &self.document(file).content, &action)?;
        let document = self.document_mut(file);
        document.content = next;
        document.revision += 1;
        Ok(document.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_add_replace_remove_with_revision_checks() {
        let mut store = MemoryStore::new("host lab is pve\n", "owner likes detail").unwrap();
        assert_eq!(store.document(MemoryFile::Memory).revision(), 1);

        let doc = store
            .apply_owner(
                MemoryFile::Memory,
                1,
                MemoryAction::Add {
                    content: "check API first".into(),
                },
            )
            .unwrap();
        assert_eq!(doc.content(), "host lab is pve\ncheck API first");
        assert_eq!(doc.revision(), 2);

        // Stale revision is rejected and content is unchanged.
        let err = store
            .apply_owner(
                MemoryFile::Memory,
                1,
                MemoryAction::Remove {
                    old_text: "check API first".into(),
                },
            )
            .unwrap_err();
        assert!(matches!(err, MemoryError::RevisionConflict { .. }));

        let doc = store
            .apply_owner(
                MemoryFile::Memory,
                2,
                MemoryAction::Replace {
                    old_text: "check API first".into(),
                    new_text: "check API and TLS first".into(),
                },
            )
            .unwrap();
        assert!(doc.content().contains("check API and TLS first"));
        assert_eq!(doc.revision(), 3);

        let doc = store
            .apply_owner(
                MemoryFile::Memory,
                3,
                MemoryAction::Remove {
                    old_text: "check API and TLS first".into(),
                },
            )
            .unwrap();
        assert!(!doc.content().contains("TLS"));
        assert_eq!(doc.revision(), 4);

        // Scopes are independent.
        assert_eq!(
            store.document(MemoryFile::User).content(),
            "owner likes detail"
        );
        assert_eq!(store.document(MemoryFile::User).revision(), 1);
    }

    #[test]
    fn model_edit_returns_pending_and_requires_confirmation() {
        let mut store = MemoryStore::new("old fact", "").unwrap();
        let proposal = store
            .propose_model(
                MemoryFile::Memory,
                MemoryAction::Replace {
                    old_text: "old fact".into(),
                    new_text: "new fact".into(),
                },
            )
            .unwrap();
        assert_eq!(proposal.base_revision, 1);
        assert_eq!(proposal.proposed_content, "new fact");
        // Not applied yet.
        assert_eq!(store.document(MemoryFile::Memory).content(), "old fact");
        assert_eq!(store.document(MemoryFile::Memory).revision(), 1);

        // If another edit lands first, confirmation fails closed.
        let mut concurrent = store.clone();
        concurrent
            .apply_owner(
                MemoryFile::Memory,
                1,
                MemoryAction::Add {
                    content: "concurrent".into(),
                },
            )
            .unwrap();
        let conflict = concurrent.confirm_proposal(proposal.clone()).unwrap_err();
        assert!(matches!(conflict, MemoryError::RevisionConflict { .. }));
        assert_eq!(
            concurrent.document(MemoryFile::Memory).content(),
            "old fact\nconcurrent"
        );

        // Confirming against the unchanged store applies and bumps revision.
        let applied = store.confirm_proposal(proposal).unwrap();
        assert_eq!(applied.content(), "new fact");
        assert_eq!(applied.revision(), 2);
    }

    #[test]
    fn oversized_edits_are_rejected_and_never_truncated() {
        let mut store = MemoryStore::new("seed", "").unwrap();
        let huge = "x".repeat(MAX_MEMORY_DOC_BYTES + 1);
        let err = store
            .apply_owner(
                MemoryFile::Memory,
                1,
                MemoryAction::Replace {
                    old_text: "seed".into(),
                    new_text: huge,
                },
            )
            .unwrap_err();
        match err {
            MemoryError::ActionTooLarge { bytes, limit, .. } => {
                assert!(bytes > limit);
                assert_eq!(limit, MAX_MEMORY_DOC_BYTES);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        // Unchanged, no silent truncation.
        assert_eq!(store.document(MemoryFile::Memory).content(), "seed");
        assert_eq!(store.document(MemoryFile::Memory).revision(), 1);

        // Model proposal of an oversized correction is rejected up front.
        let err = store
            .propose_model(
                MemoryFile::Memory,
                MemoryAction::Add {
                    content: "y".repeat(MAX_MEMORY_DOC_BYTES + 1),
                },
            )
            .unwrap_err();
        assert!(matches!(err, MemoryError::ActionTooLarge { .. }));

        // Oversized initial document is rejected instead of truncated.
        assert!(matches!(
            MemoryStore::new(&"m".repeat(MAX_MEMORY_DOC_BYTES + 1), ""),
            Err(MemoryError::DocumentTooLarge { .. })
        ));
    }

    #[test]
    fn replace_and_remove_require_one_unique_match() {
        let mut store = MemoryStore::new("a b a", "").unwrap();
        let err = store
            .apply_owner(
                MemoryFile::Memory,
                1,
                MemoryAction::Replace {
                    old_text: "a".into(),
                    new_text: "c".into(),
                },
            )
            .unwrap_err();
        assert!(matches!(err, MemoryError::AmbiguousMatch { count: 2, .. }));
        let err = store
            .apply_owner(
                MemoryFile::Memory,
                1,
                MemoryAction::Remove {
                    old_text: "missing".into(),
                },
            )
            .unwrap_err();
        assert!(matches!(err, MemoryError::NotFound { .. }));
        let err = store
            .apply_owner(
                MemoryFile::Memory,
                1,
                MemoryAction::Replace {
                    old_text: "a b a".into(),
                    new_text: "a b a".into(),
                },
            )
            .unwrap_err();
        assert!(matches!(err, MemoryError::NoChange { .. }));
    }
}
