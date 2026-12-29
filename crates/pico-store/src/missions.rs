//! Persistence of the AIDV mission journal (spec §4 "Resume" and §5:
//! `pico-store` extends its journal to missions).
//!
//! One JSONL file per mission (`<root>/missions/<mission_id>.jsonl`), one
//! line = one serialized `Event`. Every append is followed by a `sync_all`.
//! On load, a trailing incomplete line (crash during write, without a final
//! `\n` or truncated JSON) is treated as a *torn tail*: ignored on
//! load and truncated on disk by `repair`. Idempotence and order
//! validation are delegated to the `pico-aidv` engine (`journal.rs`).
//! A single writer per mission (the scheduler): no lock in v1.
//!
//! Documented corruption conventions:
//! - any *complete* line (ending with `\n`) that is not a valid JSON `Event`,
//!   including an interspersed empty line, is corruption;
//! - the trailing portion without `\n` is a candidate torn tail, ignored on
//!   load;
//! - an empty journal is not replayable: `replay` returns
//!   `StoreError::Corruption`.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use pico_aidv::journal;
use pico_aidv::journal::AppendOutcome;
use pico_aidv::model::{Event, MissionRecord};

use crate::error::StoreError;

/// Maximum length of a mission identifier.
const MAX_MISSION_ID_LEN: usize = 64;

/// Validity of a mission identifier for a file name:
/// `[A-Za-z0-9_-]{1,64}`, otherwise `StoreError::InvalidInput` (no
/// path traversal).
pub fn validate_mission_id(mission_id: &str) -> Result<(), StoreError> {
    if mission_id.is_empty()
        || mission_id.len() > MAX_MISSION_ID_LEN
        || !mission_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(StoreError::InvalidInput(format!(
            "invalid mission id: {mission_id:?} (expected [A-Za-z0-9_-]{{1,64}})"
        )));
    }
    Ok(())
}

/// Repair report for a mission file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairReport {
    /// Valid events retained.
    pub events_kept: u64,
    /// Bytes removed from the file (torn tail / invalid lines at the end).
    pub bytes_truncated: u64,
}

/// Persistent journal of AIDV missions.
pub struct MissionStore {
    root: PathBuf,
}

impl MissionStore {
    /// Opens (and creates if needed) the journal root directory.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StoreError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("missions"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path of a mission's file (`<root>/missions/<id>.jsonl`).
    pub fn mission_path(&self, mission_id: &str) -> Result<PathBuf, StoreError> {
        validate_mission_id(mission_id)?;
        Ok(self
            .root
            .join("missions")
            .join(format!("{mission_id}.jsonl")))
    }

    /// Loads a mission's events (missing file → `Ok(vec![])`).
    /// A trailing incomplete line is ignored; a complete line with invalid JSON
    /// → `StoreError::Corruption`.
    pub fn load(&self, mission_id: &str) -> Result<Vec<Event>, StoreError> {
        let path = self.mission_path(mission_id)?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(StoreError::Io(e)),
        };

        let mut events = Vec::new();
        let mut start = 0usize;
        for (pos, &byte) in bytes.iter().enumerate() {
            // Only lines ending with `\n` are complete lines;
            // the trailing portion without `\n` is an ignored torn tail.
            if byte != b'\n' {
                continue;
            }
            let line = &bytes[start..pos];
            start = pos + 1;
            if line.is_empty() {
                return Err(StoreError::Corruption(format!(
                    "empty line in mission journal {mission_id}"
                )));
            }
            let event: Event = serde_json::from_slice(line).map_err(|e| {
                StoreError::Corruption(format!(
                    "invalid JSON event in mission journal {mission_id}: {e}"
                ))
            })?;
            events.push(event);
        }
        Ok(events)
    }

    /// Appends an event: loads, calls `pico_aidv::journal::append_event`
    /// (`operation_id` idempotence + sequence continuity), and if `Appended`
    /// writes the JSON line + `\n` then `sync_all`. If `DuplicateIgnored`,
    /// writes nothing. Engine errors (`AppendError`) become
    /// `StoreError::Corruption` (readable detail).
    ///
    /// A single writer per mission is assumed (the scheduler): no
    /// lock is taken.
    pub fn append(&self, event: Event) -> Result<AppendOutcome, StoreError> {
        let mission_id = event.mission_id.clone();
        let path = self.mission_path(&mission_id)?;
        let mut events = self.load(&mission_id)?;

        let outcome = journal::append_event(&mut events, event).map_err(|e| {
            StoreError::Corruption(format!(
                "append refused by the engine for mission {mission_id}: {e:?}"
            ))
        })?;

        match outcome {
            AppendOutcome::DuplicateIgnored => Ok(AppendOutcome::DuplicateIgnored),
            AppendOutcome::Appended => {
                // The engine pushed the event last.
                let appended = events.last().ok_or_else(|| {
                    StoreError::Corruption(format!(
                        "event missing after append for mission {mission_id}"
                    ))
                })?;
                let mut line = serde_json::to_string(appended)?;
                line.push('\n');

                let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
                file.write_all(line.as_bytes())?;
                file.sync_all()?;
                Ok(AppendOutcome::Appended)
            }
        }
    }

    /// Replays the mission via `pico_aidv::journal::replay`. Engine error →
    /// `StoreError::Corruption`.
    ///
    /// An empty journal (missing file or no event) is also
    /// corruption: there is nothing to replay.
    pub fn replay(&self, mission_id: &str) -> Result<MissionRecord, StoreError> {
        let events = self.load(mission_id)?;
        if events.is_empty() {
            return Err(StoreError::Corruption(format!(
                "empty journal for mission {mission_id}: cannot replay"
            )));
        }
        journal::replay(&events).map_err(|e| {
            StoreError::Corruption(format!(
                "replay impossible for mission {mission_id}: {e:?}"
            ))
        })
    }

    /// Truncates the file through the end of the last complete valid event.
    /// Returns the report (0 bytes if nothing to repair; missing file → 0).
    ///
    /// The kept prefix is the longest prefix of complete
    /// (ending with `\n`) and valid (JSON `Event`) lines. Everything after the
    /// first invalid or incomplete line is removed.
    pub fn repair(&self, mission_id: &str) -> Result<RepairReport, StoreError> {
        let path = self.mission_path(mission_id)?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(RepairReport {
                    events_kept: 0,
                    bytes_truncated: 0,
                })
            }
            Err(e) => return Err(StoreError::Io(e)),
        };

        let mut events_kept: u64 = 0;
        let mut kept_bytes: usize = 0;
        let mut start = 0usize;
        for (pos, &byte) in bytes.iter().enumerate() {
            if byte != b'\n' {
                continue;
            }
            let line = &bytes[start..pos];
            // An empty or non-deserializable line stops the valid prefix.
            if line.is_empty() || serde_json::from_slice::<Event>(line).is_err() {
                break;
            }
            events_kept += 1;
            start = pos + 1;
            kept_bytes = start;
        }

        let total = bytes.len();
        let bytes_truncated = (total - kept_bytes) as u64;
        if kept_bytes < total {
            let file = OpenOptions::new().write(true).open(&path)?;
            file.set_len(kept_bytes as u64)?;
            file.sync_all()?;
        }
        Ok(RepairReport {
            events_kept,
            bytes_truncated,
        })
    }

    /// Identifiers of present missions (`.jsonl` file names, sorted).
    /// Missing directory → `Ok(vec![])`.
    pub fn list_missions(&self) -> Result<Vec<String>, StoreError> {
        let dir = self.root.join("missions");
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(StoreError::Io(e)),
        };

        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
            if !is_file {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                ids.push(stem.to_string());
            }
        }
        ids.sort();
        Ok(ids)
    }
}