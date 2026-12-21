//! Durable segmented JSONL store: open/recovery, append path, quotas, snapshots.

use crate::error::StoreError;
use crate::fsutil::{atomic_write, create_file_600, dir_sync, ensure_dir_700, open_append_600};
use crate::index::{
    append_index_entries, encode_index, index_path_for, load_index, write_index, IndexEntry,
    INDEX_ENTRY_LEN, INDEX_HEADER_LEN,
};
use crate::record::{
    header_line, sha256_hex, valid_header, Record, RecordKind, TerminalState, MAX_RECORD_BYTES,
};
use crate::summary::{SummaryInput, SummaryRecord, MAX_SUMMARY_BYTES};
use crate::time::{unix_now, utc_now_rfc3339};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Default storage quota: 64 MiB.
pub const DEFAULT_QUOTA_BYTES: u64 = 64 * 1024 * 1024;
/// Default maximum segment size before rolling: 4 MiB.
pub const DEFAULT_MAX_SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
/// Raw chunk size target before JSON escaping; shrunk further if needed to fit.
const CHUNK_TARGET_BYTES: usize = 8 * 1024;
const LOCK_FILE: &str = ".writer.lock";
const QUARANTINE_DIR: &str = "quarantine";
const ENOSPC: i32 = 28;
const EDQUOT: i32 = 122;

/// Store configuration.
#[derive(Clone, Debug)]
pub struct StoreConfig {
    pub quota_bytes: u64,
    pub max_segment_bytes: u64,
    pub max_record_bytes: usize,
    pub sync_on_append: bool,
}

impl Default for StoreConfig {
    fn default() -> Self {
        StoreConfig {
            quota_bytes: DEFAULT_QUOTA_BYTES,
            max_segment_bytes: DEFAULT_MAX_SEGMENT_BYTES,
            max_record_bytes: MAX_RECORD_BYTES,
            sync_on_append: true,
        }
    }
}

/// A torn tail that was detected at the end of the last segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TornTail {
    pub segment: String,
    pub offset: u64,
    pub truncated_bytes: u64,
    pub quarantined_to: Option<PathBuf>,
}

/// An interior corruption finding. The original segment is left untouched and
/// a copy of the affected segment is placed in the quarantine directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantineEntry {
    pub segment: String,
    pub offset: u64,
    pub length: u64,
    pub reason: String,
    pub original: PathBuf,
    pub quarantine_path: PathBuf,
}

/// Report produced by opening/recovering a store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub segments_scanned: usize,
    pub records_valid: u64,
    pub torn_tails: Vec<TornTail>,
    pub quarantined: Vec<QuarantineEntry>,
    pub rebuilt_indexes: Vec<PathBuf>,
}

/// Result of an append transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Appended {
    pub first_sequence: u64,
    pub last_sequence: u64,
    /// Number of data chunks; 0 for a single-record append.
    pub chunks: usize,
    /// Sequence of the final commit record for a chunked append.
    pub commit_sequence: Option<u64>,
}

/// Segment filename for a 1-based segment number.
pub fn segment_name(number: u64) -> String {
    format!("seg-{number:06}.jsonl")
}

fn parse_segment_number(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("seg-")?.strip_suffix(".jsonl")?;
    rest.parse::<u64>().ok()
}

/// List segment files in ascending segment-number order.
pub fn list_segments(root: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let mut out = Vec::new();
    if !root.exists() {
        return Ok(out);
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(n) = parse_segment_number(name) {
            out.push((n, path));
        }
    }
    out.sort_by_key(|(n, _)| *n);
    Ok(out)
}

fn quarantine_dir(root: &Path) -> PathBuf {
    root.join(QUARANTINE_DIR)
}

fn copy_to_quarantine(src: &Path, dest: &Path) -> Result<(), StoreError> {
    if let Some(parent) = dest.parent() {
        ensure_dir_700(parent)?;
    }
    let bytes = fs::read(src)?;
    atomic_write(dest, &bytes)
}

/// Outcome of scanning one segment during recovery.
struct SegmentScan {
    number: u64,
    path: PathBuf,
    header_ok: bool,
    entries: Vec<IndexEntry>,
}

/// Scan one segment, truncating a torn tail on the last segment and recording
/// quarantine entries for interior corruption. Never deletes an original file.
fn scan_segment(
    root: &Path,
    number: u64,
    path: &Path,
    is_last: bool,
    report: &mut RecoveryReport,
) -> Result<SegmentScan, StoreError> {
    report.segments_scanned += 1;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(16 * 1024, file);
    let mut offset: u64 = 0;
    let mut line: Vec<u8> = Vec::new();
    let mut entries: Vec<IndexEntry> = Vec::new();
    let mut header_seen = false;
    let mut header_ok = false;
    let mut corrupt_copy: Option<PathBuf> = None;
    let mut torn = false;

    loop {
        line.clear();
        let line_start = offset;
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        offset += n as u64;
        // Detect whether more bytes follow this line.
        let has_more = !reader.fill_buf()?.is_empty();
        let has_newline = line.ends_with(b"\n");
        let text_bytes = if has_newline {
            &line[..line.len() - 1]
        } else {
            &line[..]
        };

        if !header_seen {
            header_seen = true;
            let ok = has_newline
                && std::str::from_utf8(text_bytes)
                    .map(valid_header)
                    .unwrap_or(false);
            if !ok {
                // Whole segment header is bad: quarantine a copy, leave original.
                let qpath = quarantine_dir(root).join(format!("{name}.quarantine"));
                copy_to_quarantine(path, &qpath)?;
                report.quarantined.push(QuarantineEntry {
                    segment: name.clone(),
                    offset: 0,
                    length: offset,
                    reason: "invalid magic/version header".to_string(),
                    original: path.to_path_buf(),
                    quarantine_path: qpath,
                });
                return Ok(SegmentScan {
                    number,
                    path: path.to_path_buf(),
                    header_ok: false,
                    entries: Vec::new(),
                });
            }
            header_ok = true;
            continue;
        }

        let valid = if has_newline {
            std::str::from_utf8(text_bytes)
                .ok()
                .and_then(|s| Record::from_line(s).ok())
        } else {
            None
        };
        match valid {
            Some(rec) => {
                report.records_valid += 1;
                let line_len = line.len();
                entries.push(IndexEntry::new(
                    line_start,
                    line_len as u32,
                    rec.sequence,
                    rec.kind,
                ));
            }
            None => {
                let is_tail = is_last && !has_more;
                if is_tail {
                    // Torn tail: quarantine the raw trailing bytes and truncate.
                    let _ = ensure_dir_700(&quarantine_dir(root));
                    let qpath = quarantine_dir(root).join(format!("{name}.torn-{line_start}.bin"));
                    atomic_write(&qpath, &line)?;
                    let truncated = offset - line_start;
                    let f = OpenOptions::new().write(true).open(path)?;
                    f.set_len(line_start)?;
                    f.sync_all()?;
                    report.torn_tails.push(TornTail {
                        segment: name.clone(),
                        offset: line_start,
                        truncated_bytes: truncated,
                        quarantined_to: Some(qpath),
                    });
                    torn = true;
                    break;
                } else {
                    // Interior corruption: copy whole segment once, keep original.
                    let qpath = match &corrupt_copy {
                        Some(p) => p.clone(),
                        None => {
                            let qp = quarantine_dir(root).join(format!("{name}.quarantine"));
                            copy_to_quarantine(path, &qp)?;
                            corrupt_copy = Some(qp.clone());
                            qp
                        }
                    };
                    let reason = if !has_newline {
                        "incomplete interior line".to_string()
                    } else if std::str::from_utf8(text_bytes).is_err() {
                        "invalid utf-8".to_string()
                    } else {
                        "malformed record or checksum mismatch".to_string()
                    };
                    report.quarantined.push(QuarantineEntry {
                        segment: name.clone(),
                        offset: line_start,
                        length: n as u64,
                        reason,
                        original: path.to_path_buf(),
                        quarantine_path: qpath,
                    });
                }
            }
        }
    }

    let _ = torn;
    Ok(SegmentScan {
        number,
        path: path.to_path_buf(),
        header_ok,
        entries,
    })
}

/// Run recovery over all segments and validate/rebuild index sidecars.
fn recover_all(root: &Path, report: &mut RecoveryReport) -> Result<Vec<SegmentScan>, StoreError> {
    let segments = list_segments(root)?;
    let last_num = segments.last().map(|(n, _)| *n);
    let mut scans = Vec::new();
    for (number, path) in segments {
        let is_last = Some(number) == last_num;
        let scan = scan_segment(root, number, &path, is_last, report)?;
        if scan.header_ok {
            let idx_path = index_path_for(&path);
            let loaded = load_index(&idx_path);
            if loaded.as_deref() != Some(scan.entries.as_slice()) {
                write_index(&idx_path, &scan.entries)?;
                report.rebuilt_indexes.push(idx_path);
            }
        }
        scans.push(scan);
    }
    Ok(scans)
}

/// Acquire the exclusive single-writer lock. Stale locks from dead processes are
/// reclaimed; a live holder yields [`StoreError::Locked`].
fn acquire_lock(root: &Path) -> Result<File, StoreError> {
    let lock_path = root.join(LOCK_FILE);
    for _attempt in 0..2 {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)
        {
            Ok(mut f) => {
                f.write_all(format!("{}\n", std::process::id()).as_bytes())?;
                f.sync_all()?;
                return Ok(f);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let stale = match fs::read_to_string(&lock_path) {
                    Ok(s) => match s.trim().parse::<u32>() {
                        Ok(pid) => !Path::new(&format!("/proc/{pid}")).exists(),
                        Err(_) => true,
                    },
                    Err(_) => true,
                };
                if stale {
                    let _ = fs::remove_file(&lock_path);
                    continue;
                }
                return Err(StoreError::Locked { path: lock_path });
            }
            Err(e) => return Err(StoreError::Io(e)),
        }
    }
    Err(StoreError::Locked { path: lock_path })
}

/// Create a fresh segment plus empty index sidecar, returning the append handle
/// and byte sizes.
fn create_segment_files(
    root: &Path,
    number: u64,
) -> Result<(File, PathBuf, PathBuf, u64, u64), StoreError> {
    let path = root.join(segment_name(number));
    let idx_path = index_path_for(&path);
    let header = header_line();
    let mut f = create_file_600(&path)?;
    f.write_all(&header)?;
    f.sync_all()?;
    drop(f);
    let idx_bytes = encode_index(&[]);
    atomic_write(&idx_path, &idx_bytes)?;
    dir_sync(root)?;
    let file = open_append_600(&path)?;
    Ok((
        file,
        path,
        idx_path,
        header.len() as u64,
        idx_bytes.len() as u64,
    ))
}

/// The single-writer durable store handle.
#[derive(Debug)]
pub struct Store {
    root: PathBuf,
    config: StoreConfig,
    lock_path: PathBuf,
    file: File,
    segment_path: PathBuf,
    index_path: PathBuf,
    current_segment_number: u64,
    current_size: u64,
    next_sequence: u64,
    used_bytes: u64,
    report: RecoveryReport,
}

impl Store {
    /// Open (and recover) a store rooted at `root`.
    pub fn open(root: impl AsRef<Path>, config: StoreConfig) -> Result<Store, StoreError> {
        if config.max_record_bytes == 0 || config.max_record_bytes > MAX_RECORD_BYTES {
            return Err(StoreError::invalid(format!(
                "max_record_bytes must be in 1..={MAX_RECORD_BYTES}"
            )));
        }
        if config.quota_bytes == 0 {
            return Err(StoreError::invalid("quota must be greater than zero"));
        }
        if config.max_segment_bytes == 0 {
            return Err(StoreError::invalid(
                "max_segment_bytes must be greater than zero",
            ));
        }
        let root = root.as_ref().to_path_buf();
        ensure_dir_700(&root)?;
        ensure_dir_700(&quarantine_dir(&root))?;
        let lock_file = acquire_lock(&root)?;
        let lock_path = root.join(LOCK_FILE);

        let result = (|| -> Result<Store, StoreError> {
            let mut report = RecoveryReport::default();
            let scans = recover_all(&root, &mut report)?;

            let all_segments = list_segments(&root)?;
            let max_existing = all_segments.last().map(|(n, _)| *n).unwrap_or(0);
            let last_scan = scans.last();
            let can_append_last = match (&last_scan, all_segments.last()) {
                (Some(scan), Some((num, _))) => scan.header_ok && scan.number == *num,
                _ => false,
            };

            let mut used_bytes: u64 = 0;
            for (_, path) in &all_segments {
                used_bytes += fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                if let Ok(m) = fs::metadata(index_path_for(path)) {
                    used_bytes += m.len();
                }
            }

            let (file, segment_path, index_path, current_segment_number, current_size) =
                if can_append_last {
                    let scan = last_scan.unwrap();
                    let file = open_append_600(&scan.path)?;
                    let len = file.metadata()?.len();
                    let idx = index_path_for(&scan.path);
                    (file, scan.path.clone(), idx, scan.number, len)
                } else {
                    let number = max_existing + 1;
                    let (file, path, idx, seg_size, idx_size) =
                        create_segment_files(&root, number)?;
                    used_bytes += seg_size + idx_size;
                    (file, path, idx, number, seg_size)
                };

            let next_sequence = scans
                .iter()
                .flat_map(|s| s.entries.iter())
                .map(|e| e.sequence)
                .max()
                .map(|m| m + 1)
                .unwrap_or(1);

            Ok(Store {
                root,
                config,
                lock_path: lock_path.clone(),
                file,
                segment_path,
                index_path,
                current_segment_number,
                current_size,
                next_sequence,
                used_bytes,
                report,
            })
        })();

        if result.is_err() {
            let _ = fs::remove_file(&lock_path);
        } else {
            // Keep the lock file handle alive only through the path; close it now
            // (the lock is represented by the file's existence while we live).
            drop(lock_file);
        }
        result
    }

    pub fn recovery_report(&self) -> &RecoveryReport {
        &self.report
    }

    pub fn config(&self) -> &StoreConfig {
        &self.config
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    pub fn used_bytes(&self) -> u64 {
        self.used_bytes
    }

    pub fn current_segment(&self) -> &Path {
        &self.segment_path
    }

    pub fn current_segment_number(&self) -> u64 {
        self.current_segment_number
    }

    /// Append one logical record. Oversized payloads are split into ordered
    /// chunk records terminated by a final commit record.
    pub fn append(
        &mut self,
        session: &str,
        turn: u64,
        kind: RecordKind,
        payload: Value,
    ) -> Result<Appended, StoreError> {
        if kind == RecordKind::Chunk || kind == RecordKind::Commit {
            return Err(StoreError::invalid(
                "chunk and commit records are generated internally",
            ));
        }
        self.append_internal(session, turn, kind, payload)
    }

    /// Append a terminal commit record marking `(session, turn)` complete.
    pub fn commit_turn(
        &mut self,
        session: &str,
        turn: u64,
        terminal: TerminalState,
    ) -> Result<Appended, StoreError> {
        let payload = json!({ "terminal": terminal.as_str() });
        self.append_internal(session, turn, RecordKind::Commit, payload)
    }

    fn append_internal(
        &mut self,
        session: &str,
        turn: u64,
        kind: RecordKind,
        payload: Value,
    ) -> Result<Appended, StoreError> {
        if session.is_empty() {
            return Err(StoreError::invalid("session must not be empty"));
        }
        let max_record = self.config.max_record_bytes;
        let start_seq = self.next_sequence;
        let mut records: Vec<(Record, Vec<u8>)> = Vec::new();
        let mut seq = start_seq;
        let mut chunks = 0usize;
        let mut commit_sequence = None;

        // Fast path: single record fits under the cap.
        let ts = utc_now_rfc3339();
        let candidate = Record::new(seq, session, turn, kind, ts, payload.clone());
        let line = candidate.to_line();
        if line.len() <= max_record {
            records.push((candidate, line));
            seq += 1;
        } else {
            // Chunked path: serialize payload text (JSON), split on UTF-8
            // boundaries so every chunk record fits the cap, then commit.
            let payload_text = serde_json::to_string(&payload)?;
            let data_sha = sha256_hex(payload_text.as_bytes());
            let text_len = payload_text.len();
            let mut start = 0usize;
            while start < text_len {
                let mut end = (start + CHUNK_TARGET_BYTES).min(text_len);
                if end < text_len {
                    while end > start && !payload_text.is_char_boundary(end) {
                        end -= 1;
                    }
                }
                loop {
                    let piece = &payload_text[start..end];
                    let rec = Record::new(
                        seq,
                        session,
                        turn,
                        RecordKind::Chunk,
                        utc_now_rfc3339(),
                        json!({ "chunk_index": chunks, "data": piece }),
                    );
                    let line = rec.to_line();
                    if line.len() <= max_record {
                        records.push((rec, line));
                        seq += 1;
                        chunks += 1;
                        start = end;
                        break;
                    }
                    if end == start + 1 {
                        return Err(StoreError::invalid(
                            "record cannot fit within max_record_bytes",
                        ));
                    }
                    // Shrink while preserving valid UTF-8 boundaries.
                    let mut new_end = start + (end - start) / 2;
                    while new_end > start && !payload_text.is_char_boundary(new_end) {
                        new_end -= 1;
                    }
                    if new_end == start {
                        new_end = start
                            + payload_text[start..]
                                .chars()
                                .next()
                                .map(|c| c.len_utf8())
                                .unwrap_or(1);
                    }
                    end = new_end;
                }
            }
            let commit_payload = json!({
                "chunked": true,
                "original_kind": kind.as_str(),
                "chunk_count": chunks,
                "data_sha256": data_sha,
            });
            let commit = Record::new(
                seq,
                session,
                turn,
                RecordKind::Commit,
                utc_now_rfc3339(),
                commit_payload,
            );
            let line = commit.to_line();
            if line.len() > max_record {
                return Err(StoreError::invalid(
                    "commit record exceeds max_record_bytes",
                ));
            }
            commit_sequence = Some(seq);
            records.push((commit, line));
            seq += 1;
        }

        let total_line_bytes: u64 = records.iter().map(|(_, l)| l.len() as u64).sum();
        let entry_bytes = (records.len() * INDEX_ENTRY_LEN) as u64;
        let header_len = header_line().len() as u64;

        // Segment roll before write if this transaction would exceed the segment target.
        let mut rolling = false;
        let mut needed = total_line_bytes + entry_bytes;
        if self.current_size > header_len
            && self.current_size + total_line_bytes > self.config.max_segment_bytes
        {
            rolling = true;
            needed += header_len + INDEX_HEADER_LEN as u64;
        }
        if self.used_bytes.saturating_add(needed) > self.config.quota_bytes {
            return Err(StoreError::QuotaExceeded {
                used: self.used_bytes,
                quota: self.config.quota_bytes,
                needed,
            });
        }

        if rolling {
            self.file.sync_all()?;
            let new_number = self.current_segment_number + 1;
            let (file, path, idx, seg_size, idx_size) =
                create_segment_files(&self.root, new_number)?;
            self.file = file;
            self.segment_path = path;
            self.index_path = idx;
            self.current_segment_number = new_number;
            self.current_size = seg_size;
            self.used_bytes += seg_size + idx_size;
        }

        let seg_orig_len = self.current_size;
        let idx_orig_len = fs::metadata(&self.index_path)?.len();
        let mut entries = Vec::with_capacity(records.len());
        let mut off = seg_orig_len;
        for (rec, l) in &records {
            entries.push(IndexEntry::new(off, l.len() as u32, rec.sequence, rec.kind));
            off += l.len() as u64;
        }

        let write_result = (|| -> Result<(), StoreError> {
            for (_, l) in &records {
                self.file.write_all(l)?;
            }
            if self.config.sync_on_append {
                self.file.sync_data()?;
            }
            append_index_entries(&self.index_path, &entries)?;
            Ok(())
        })();

        if let Err(e) = write_result {
            // Roll back the partial transaction, preserving committed state.
            let _ = self.file.set_len(seg_orig_len);
            let _ = self.file.seek(SeekFrom::End(0));
            let _ = self.file.sync_data();
            if let Ok(f) = OpenOptions::new().write(true).open(&self.index_path) {
                let _ = f.set_len(idx_orig_len);
                let _ = f.sync_all();
            }
            return Err(map_write_error(e, self.used_bytes, self.config.quota_bytes));
        }

        self.current_size = off;
        self.used_bytes += total_line_bytes + entry_bytes;
        self.next_sequence += records.len() as u64;

        Ok(Appended {
            first_sequence: start_seq,
            last_sequence: seq - 1,
            chunks,
            commit_sequence,
        })
    }

    /// Append a bounded session summary as a checksummed `summary` record.
    /// Oversized text is rejected, never truncated.
    pub fn append_summary(
        &mut self,
        input: &SummaryInput<'_>,
    ) -> Result<SummaryRecord, StoreError> {
        if input.session.is_empty() {
            return Err(StoreError::invalid("session must not be empty"));
        }
        if input.text.len() > MAX_SUMMARY_BYTES {
            return Err(StoreError::invalid(format!(
                "summary text is {} bytes, exceeds cap of {MAX_SUMMARY_BYTES} bytes",
                input.text.len()
            )));
        }
        if input.source_seq_start > input.source_seq_end {
            return Err(StoreError::invalid(
                "summary source_seq_start must not exceed source_seq_end",
            ));
        }
        let digest = sha256_hex(
            format!(
                "{}\0{}\0{}\0{}\0{}",
                input.session,
                input.version,
                input.source_seq_start,
                input.source_seq_end,
                input.text
            )
            .as_bytes(),
        );
        let record = SummaryRecord {
            id: format!("sum-{}", &digest[..16]),
            session: input.session.to_string(),
            version: input.version,
            source_seq_start: input.source_seq_start,
            source_seq_end: input.source_seq_end,
            text: input.text.to_string(),
            created_unix: unix_now(),
        };
        let payload = serde_json::to_value(&record)?;
        self.append_internal(input.session, 0, RecordKind::Summary, payload)?;
        Ok(record)
    }

    /// Return the most recently appended summary for `session`, if any.
    pub fn latest_summary(&self, session: &str) -> Result<Option<SummaryRecord>, StoreError> {
        if session.is_empty() {
            return Ok(None);
        }
        let cancel = crate::query::CancelFlag::new();
        let mut latest: Option<SummaryRecord> = None;
        self.for_each_logical_event(&cancel, |ev| {
            if ev.session == session && ev.kind == RecordKind::Summary {
                if let Ok(rec) = serde_json::from_value::<SummaryRecord>(ev.payload.clone()) {
                    latest = Some(rec);
                }
            }
            Ok(())
        })?;
        Ok(latest)
    }

    /// Rebuild every segment's index sidecar by streaming the segments.
    pub fn rebuild_indexes(&mut self) -> Result<Vec<PathBuf>, StoreError> {
        let mut rebuilt = Vec::new();
        for (_, path) in list_segments(&self.root)? {
            let idx = index_path_for(&path);
            // Stream the segment and atomically replace its sidecar.
            let entries = crate::index::build_index_from_segment(&path)?;
            write_index(&idx, &entries)?;
            rebuilt.push(idx);
        }
        Ok(rebuilt)
    }

    /// Atomically replace a small snapshot file inside the store root:
    /// same-filesystem temp file, fsync, rename, directory fsync.
    pub fn write_snapshot(&self, name: &str, contents: &[u8]) -> Result<PathBuf, StoreError> {
        validate_snapshot_name(name)?;
        let path = self.root.join(name);
        atomic_write(&path, contents)?;
        Ok(path)
    }

    /// Read a snapshot written by [`Store::write_snapshot`].
    pub fn read_snapshot(&self, name: &str) -> Result<Vec<u8>, StoreError> {
        validate_snapshot_name(name)?;
        Ok(fs::read(self.root.join(name))?)
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.file.sync_all();
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn validate_snapshot_name(name: &str) -> Result<(), StoreError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.starts_with('.')
    {
        return Err(StoreError::invalid(format!(
            "invalid snapshot name: {name:?}"
        )));
    }
    Ok(())
}

fn map_write_error(e: StoreError, used: u64, quota: u64) -> StoreError {
    match e {
        StoreError::Io(io_err) => {
            let code = io_err.raw_os_error();
            if code == Some(ENOSPC) || code == Some(EDQUOT) {
                StoreError::StorageFull {
                    used,
                    quota,
                    detail: io_err.to_string(),
                }
            } else {
                StoreError::Io(io_err)
            }
        }
        other => other,
    }
}

/// Rebuild all index sidecars in a store directory without opening a writer.
/// Useful for offline repair. Segments with invalid headers are skipped.
pub fn rebuild_indexes_at(root: impl AsRef<Path>) -> Result<Vec<PathBuf>, StoreError> {
    let root = root.as_ref();
    let mut rebuilt = Vec::new();
    for (_, path) in list_segments(root)? {
        let entries = crate::index::build_index_from_segment(&path)?;
        let idx = index_path_for(&path);
        write_index(&idx, &entries)?;
        rebuilt.push(idx);
    }
    Ok(rebuilt)
}

/// Streaming scan of raw physical records in all segments, invoking `f` with
/// each valid record (records are verified before yielding). Corrupt lines are
/// skipped. Returns the number of valid records visited.
#[allow(dead_code)]
pub fn for_each_raw_record<F>(root: &Path, mut f: F) -> Result<u64, StoreError>
where
    F: FnMut(&Record) -> Result<bool, StoreError>,
{
    let mut count = 0u64;
    for (_, path) in list_segments(root)? {
        let file = File::open(&path)?;
        let mut reader = BufReader::with_capacity(16 * 1024, file);
        let mut line = Vec::new();
        let mut header_seen = false;
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            let text_bytes = if line.ends_with(b"\n") {
                &line[..line.len() - 1]
            } else {
                &line[..]
            };
            if !header_seen {
                header_seen = true;
                continue;
            }
            let Ok(text) = std::str::from_utf8(text_bytes) else {
                continue;
            };
            let Ok(rec) = Record::from_line(text) else {
                continue;
            };
            count += 1;
            if !f(&rec)? {
                break;
            }
        }
    }
    Ok(count)
}
