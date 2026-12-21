//! Integration tests for pico-store: format, chunking, recovery, indexes,
//! quotas, locking, snapshots, search and recent complete turns.

use pico_store::index::{index_path_for, load_index};
use pico_store::{
    list_segments, rebuild_indexes_at, CancelFlag, LogicalEvent, Record, RecordKind, SearchQuery,
    Store, StoreConfig, TerminalState, MAX_RECORD_BYTES,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn open(dir: &TempDir) -> Store {
    Store::open(dir.path(), StoreConfig::default()).expect("open store")
}

fn open_with(dir: &TempDir, cfg: StoreConfig) -> Store {
    Store::open(dir.path(), cfg).expect("open store")
}

fn events(store: &Store) -> Vec<LogicalEvent> {
    let cancel = CancelFlag::new();
    let mut out = Vec::new();
    store
        .for_each_logical_event(&cancel, |ev| {
            out.push(ev.clone());
            Ok(())
        })
        .expect("scan events");
    out
}

fn read_segments_bytes(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    list_segments(root)
        .unwrap()
        .into_iter()
        .map(|(_, p)| {
            let bytes = fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

fn index_entries_for(path: &Path) -> Vec<pico_store::IndexEntry> {
    let idx = index_path_for(path);
    load_index(&idx).expect("index loads")
}

fn line_offsets(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'\n' {
            out.push((start, i + 1));
            start = i + 1;
        }
    }
    out
}

#[test]
fn append_and_read_round_trip() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        let a = store
            .append("s1", 1, RecordKind::User, json!({"text": "hello"}))
            .unwrap();
        assert_eq!(a.first_sequence, 1);
        assert_eq!(a.last_sequence, 1);
        assert_eq!(a.chunks, 0);
        assert_eq!(a.commit_sequence, None);
        let b = store
            .append("s1", 1, RecordKind::Assistant, json!({"text": "hi there"}))
            .unwrap();
        assert_eq!(b.first_sequence, 2);
        let c = store
            .commit_turn("s1", 1, TerminalState::Completed)
            .unwrap();
        assert_eq!(c.first_sequence, 3);
        assert_eq!(store.next_sequence(), 4);
    }
    // Reopen: full round trip from disk.
    let store = open(&dir);
    let evs = events(&store);
    assert_eq!(evs.len(), 3);
    assert_eq!(evs[0].kind, RecordKind::User);
    assert_eq!(evs[0].payload, json!({"text": "hello"}));
    assert_eq!(evs[0].session, "s1");
    assert_eq!(evs[0].turn, 1);
    assert_eq!(evs[0].sequence, 1);
    assert_eq!(evs[1].kind, RecordKind::Assistant);
    assert_eq!(evs[2].kind, RecordKind::Commit);
    assert_eq!(evs[2].payload, json!({"terminal": "completed"}));
    assert_eq!(store.next_sequence(), 4);
    assert!(store.recovery_report().torn_tails.is_empty());
    assert!(store.recovery_report().quarantined.is_empty());
}

#[test]
fn record_format_header_fields_and_checksum() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        store
            .append("sess-42", 7, RecordKind::Note, json!({"k": "v"}))
            .unwrap();
    }
    let segs = read_segments_bytes(dir.path());
    assert_eq!(segs.len(), 1);
    let bytes = &segs[0].1;
    let text = std::str::from_utf8(bytes).unwrap();
    let mut lines = text.lines();
    let header_line = lines.next().unwrap();
    let header: Value = serde_json::from_str(header_line).unwrap();
    assert_eq!(header["magic"], "pico-store");
    assert_eq!(header["version"], 1);

    let rec_line = lines.next().unwrap();
    let raw: Value = serde_json::from_str(rec_line).unwrap();
    for key in [
        "sequence",
        "session",
        "turn",
        "kind",
        "timestamp",
        "payload",
        "checksum",
    ] {
        assert!(raw.get(key).is_some(), "missing field {key}");
    }
    assert_eq!(raw["sequence"], 1);
    assert_eq!(raw["session"], "sess-42");
    assert_eq!(raw["turn"], 7);
    assert_eq!(raw["kind"], "note");
    let ts = raw["timestamp"].as_str().unwrap();
    assert!(
        pico_store::time::parse_utc_rfc3339(ts).is_some(),
        "timestamp {ts}"
    );
    assert_eq!(raw["checksum"].as_str().unwrap().len(), 64);

    let rec = Record::from_line(rec_line).expect("valid record line");
    assert!(rec.verify());

    // Tamper with payload: checksum must fail.
    let tampered = rec_line.replace("\"v\"", "\"X\"");
    assert!(Record::from_line(&tampered).is_err());
    // Tamper with checksum field.
    let mut bad = rec.clone();
    bad.checksum = "0".repeat(64);
    assert!(!bad.verify());
    assert!(Record::from_line(&serde_json::to_string(&bad).unwrap()).is_err());
}

#[test]
fn malformed_line_rejected_by_parser() {
    assert!(Record::from_line("{not json").is_err());
    assert!(Record::from_line("{\"sequence\":1}").is_err());
    let dir = TempDir::new().unwrap();
    let _store = open(&dir);
    // Empty header/version check.
    assert!(!pico_store::record::valid_header("garbage"));
    assert!(pico_store::record::valid_header(
        "{\"magic\":\"pico-store\",\"version\":1}"
    ));
}

#[test]
fn chunking_large_payload_reassembles() {
    let dir = TempDir::new().unwrap();
    let big: String = "abcdefghij".repeat(30_000); // 300 KiB
    {
        let mut store = open(&dir);
        let appended = store
            .append("s1", 1, RecordKind::Assistant, json!({"text": big.clone()}))
            .unwrap();
        assert!(appended.chunks > 1, "expected multiple chunks");
        assert_eq!(appended.commit_sequence, Some(appended.last_sequence));
        assert_eq!(
            appended.last_sequence,
            appended.first_sequence + appended.chunks as u64
        );
    }
    // Every physical line must respect the 64 KiB cap.
    for (_, bytes) in read_segments_bytes(dir.path()) {
        for (start, end) in line_offsets(&bytes) {
            assert!(
                end - start <= MAX_RECORD_BYTES,
                "line of {} bytes exceeds cap",
                end - start
            );
        }
    }
    let store = open(&dir);
    let evs = events(&store);
    assert_eq!(evs.len(), 1, "chunks collapse into one logical event");
    assert_eq!(evs[0].kind, RecordKind::Assistant);
    assert_eq!(evs[0].payload["text"].as_str().unwrap(), big);
}

#[test]
fn chunking_unicode_payload_preserves_characters() {
    let dir = TempDir::new().unwrap();
    let big = "é漢😀\"\\\n".repeat(12_000);
    {
        let mut store = open(&dir);
        let appended = store
            .append(
                "s1",
                2,
                RecordKind::ToolResult,
                json!({"blob": big.clone()}),
            )
            .unwrap();
        assert!(appended.chunks > 1);
    }
    let store = open(&dir);
    let evs = events(&store);
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].kind, RecordKind::ToolResult);
    assert_eq!(evs[0].payload["blob"].as_str().unwrap(), big);
}

#[test]
fn chunking_respects_smaller_record_cap() {
    let dir = TempDir::new().unwrap();
    let cfg = StoreConfig {
        max_record_bytes: 1024,
        ..StoreConfig::default()
    };
    let payload = json!({"text": "z".repeat(5000)});
    {
        let mut store = open_with(&dir, cfg.clone());
        let appended = store
            .append("s1", 1, RecordKind::User, payload.clone())
            .unwrap();
        assert!(appended.chunks >= 6, "chunks={}", appended.chunks);
    }
    for (_, bytes) in read_segments_bytes(dir.path()) {
        for (start, end) in line_offsets(&bytes) {
            assert!(end - start <= 1024, "line {} > 1024", end - start);
        }
    }
    let store = open_with(&dir, cfg);
    let evs = events(&store);
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].payload, payload);
}

#[test]
fn small_payload_stays_single_record() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        let a = store
            .append("s", 1, RecordKind::Note, json!({"x": "y".repeat(1000)}))
            .unwrap();
        assert_eq!(a.chunks, 0);
        assert_eq!(a.commit_sequence, None);
    }
    let store = open(&dir);
    assert_eq!(events(&store).len(), 1);
    // One header + one record line.
    let seg = &read_segments_bytes(dir.path())[0].1;
    assert_eq!(line_offsets(seg).len(), 2);
}

#[test]
fn torn_tail_truncation_at_every_record_boundary() {
    let dir = TempDir::new().unwrap();
    // Build a reference store with 5 separate durable appends.
    {
        let mut store = open(&dir);
        for i in 0..5u64 {
            store
                .append(
                    "s1",
                    i + 1,
                    RecordKind::Note,
                    json!({"i": i, "pad": "x".repeat(50)}),
                )
                .unwrap();
        }
    }
    let (seg_path, seg_bytes) = read_segments_bytes(dir.path()).into_iter().next().unwrap();
    let offsets = line_offsets(&seg_bytes);
    // offsets[0] is the header line; record line offsets start at index 1.
    assert_eq!(offsets.len(), 6);

    // For every record boundary k in 1..=5, truncate mid-next-line and at the
    // exact boundary in fresh directories.
    for k in 1..=5usize {
        let boundary = offsets[k].1 as u64; // end of k-th record line
                                            // Exact boundary: no torn tail, exactly k records.
        let d_exact = TempDir::new().unwrap();
        fs::write(
            d_exact.path().join(seg_path.file_name().unwrap()),
            &seg_bytes[..boundary as usize],
        )
        .unwrap();
        let store = open(&d_exact);
        assert!(store.recovery_report().torn_tails.is_empty(), "k={k} exact");
        let evs = events(&store);
        assert_eq!(evs.len(), k, "k={k} exact record count");
        for (i, ev) in evs.iter().enumerate() {
            assert_eq!(ev.payload["i"], i as u64);
        }
        assert_eq!(store.next_sequence(), k as u64 + 1);
        // Appending after recovery continues the sequence.
        let mut store = store;
        let appended = store
            .append("s1", 99, RecordKind::Note, json!({"after": true}))
            .unwrap();
        assert_eq!(appended.first_sequence, k as u64 + 1);
        drop(store);
        let store = open(&d_exact);
        assert_eq!(events(&store).len(), k + 1);

        if k < 5 {
            // Partial next line: torn tail truncated and quarantined.
            let next_start = boundary as usize;
            let next_end = offsets[k + 1].1;
            let partial_end = next_start + (next_end - next_start) / 2;
            let d_torn = TempDir::new().unwrap();
            fs::write(
                d_torn.path().join(seg_path.file_name().unwrap()),
                &seg_bytes[..partial_end],
            )
            .unwrap();
            let store = open(&d_torn);
            let report = store.recovery_report();
            assert_eq!(report.torn_tails.len(), 1, "k={k} torn tail detected");
            assert_eq!(report.torn_tails[0].offset, boundary);
            assert_eq!(
                report.torn_tails[0].truncated_bytes,
                partial_end as u64 - boundary
            );
            assert!(report.torn_tails[0]
                .quarantined_to
                .as_ref()
                .unwrap()
                .exists());
            let evs = events(&store);
            assert_eq!(evs.len(), k, "k={k} torn recovery keeps {k} records");
            // File was physically truncated to the boundary.
            let len = fs::metadata(store.current_segment()).unwrap().len();
            assert_eq!(len, boundary);
            assert!(store.recovery_report().quarantined.is_empty());
        }
    }
}

#[test]
fn torn_tail_with_unterminated_line_is_truncated() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        store
            .append("s", 1, RecordKind::User, json!({"m": "one"}))
            .unwrap();
        store
            .append("s", 1, RecordKind::Assistant, json!({"m": "two"}))
            .unwrap();
    }
    let (seg_path, seg_bytes) = read_segments_bytes(dir.path()).into_iter().next().unwrap();
    // Chop off the last 3 bytes (including newline).
    let cut = seg_bytes.len() - 3;
    fs::write(
        dir.path().join(seg_path.file_name().unwrap()),
        &seg_bytes[..cut],
    )
    .unwrap();
    let store = open(&dir);
    assert_eq!(store.recovery_report().torn_tails.len(), 1);
    assert_eq!(store.recovery_report().records_valid, 1);
    assert_eq!(events(&store).len(), 1);
    // Original file preserved? Torn tail truncation modifies the last segment,
    // but the torn bytes are preserved in quarantine.
    let q = store.recovery_report().torn_tails[0]
        .quarantined_to
        .clone()
        .unwrap();
    let torn_offset = store.recovery_report().torn_tails[0].offset as usize;
    assert_eq!(fs::read(q).unwrap(), &seg_bytes[torn_offset..cut]);
}

#[test]
fn interior_corruption_quarantined_without_deleting_original() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        for i in 0..4u64 {
            store
                .append("s1", 1, RecordKind::Note, json!({"n": i}))
                .unwrap();
        }
    }
    let (seg_path, seg_bytes) = read_segments_bytes(dir.path()).into_iter().next().unwrap();
    let offsets = line_offsets(&seg_bytes);
    // Corrupt the 2nd record line (index 2 in offsets, after header).
    let (bad_start, bad_end) = offsets[2];
    let mut corrupted = seg_bytes.clone();
    // Flip a byte inside the payload region without changing JSON syntax length.
    let needle = b"\"n\":1";
    let pos = corrupted[bad_start..bad_end]
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("payload present")
        + bad_start;
    corrupted[pos + 2] = b'9'; // n:1 -> n:9, checksum now mismatches
    fs::write(dir.path().join(seg_path.file_name().unwrap()), &corrupted).unwrap();

    let store = open(&dir);
    let report = store.recovery_report();
    assert_eq!(report.quarantined.len(), 1, "one interior corruption entry");
    let q = &report.quarantined[0];
    assert_eq!(q.offset, bad_start as u64);
    assert_eq!(q.length, (bad_end - bad_start) as u64);
    assert_eq!(q.original, seg_path);
    assert!(q.quarantine_path.exists());
    assert_eq!(fs::read(&q.quarantine_path).unwrap(), corrupted);
    // Original segment is not deleted and bytes are unchanged.
    assert_eq!(fs::read(&seg_path).unwrap(), corrupted);
    // Valid records survive; corrupt line is skipped.
    let evs = events(&store);
    assert_eq!(evs.len(), 3);
    let ns: Vec<u64> = evs
        .iter()
        .map(|e| e.payload["n"].as_u64().unwrap())
        .collect();
    assert_eq!(ns, vec![0, 2, 3]);
    assert_eq!(report.records_valid, 3);
}

#[test]
fn corrupt_header_quarantined_and_new_segment_created() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        store
            .append("s1", 1, RecordKind::User, json!({"x": 1}))
            .unwrap();
    }
    let (seg_path, orig) = read_segments_bytes(dir.path()).into_iter().next().unwrap();
    let bad = b"{\"magic\":\"other\",\"version\":9}\n";
    fs::write(&seg_path, bad).unwrap();
    let store = open(&dir);
    let report = store.recovery_report();
    assert_eq!(report.quarantined.len(), 1);
    assert!(report.quarantined[0].reason.contains("header"));
    assert_eq!(fs::read(&seg_path).unwrap(), bad);
    assert!(report.quarantined[0].quarantine_path.exists());
    // A fresh segment was created for new writes.
    assert_ne!(store.current_segment(), seg_path.as_path());
    assert!(fs::read(store.current_segment())
        .unwrap()
        .starts_with(b"{\"magic\":\"pico-store\""));
    let _ = orig;
    let mut store = store;
    store
        .append("s1", 2, RecordKind::Note, json!({"y": 2}))
        .unwrap();
    assert_eq!(events(&store).len(), 1);
}

#[test]
fn corrupt_index_is_rebuilt_on_open_and_explicitly() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        for i in 0..6u64 {
            store
                .append("s1", 1, RecordKind::Note, json!({"i": i}))
                .unwrap();
        }
        store
            .commit_turn("s1", 1, TerminalState::Completed)
            .unwrap();
    }
    let seg_path = list_segments(dir.path()).unwrap()[0].1.clone();
    let idx_path = index_path_for(&seg_path);
    let good = load_index(&idx_path).expect("index valid initially");
    assert_eq!(good.len(), 7);
    // Fixed-width layout: 16-byte header + 24 bytes per entry.
    assert_eq!(fs::metadata(&idx_path).unwrap().len(), 16 + 24 * 7);

    // 1) Corrupt the sidecar (truncate + garbage), reopen -> rebuilt.
    fs::write(&idx_path, b"garbage").unwrap();
    let store = open(&dir);
    assert!(store
        .recovery_report()
        .rebuilt_indexes
        .iter()
        .any(|p| p == &idx_path));
    assert_eq!(load_index(&idx_path), Some(good.clone()));
    let evs_before = events(&store);
    drop(store);

    // 2) Delete the sidecar, reopen -> rebuilt.
    fs::remove_file(&idx_path).unwrap();
    let mut store = open(&dir);
    assert!(store
        .recovery_report()
        .rebuilt_indexes
        .iter()
        .any(|p| p == &idx_path));
    assert_eq!(load_index(&idx_path), Some(good.clone()));
    assert_eq!(events(&store), evs_before);

    // 3) Explicit rebuild via the Store handle after corrupting again.
    fs::write(&idx_path, b"not-an-index").unwrap();
    assert!(load_index(&idx_path).is_none());
    let rebuilt = store.rebuild_indexes().unwrap();
    assert!(rebuilt.contains(&idx_path));
    assert_eq!(load_index(&idx_path), Some(good.clone()));

    // 4) Offline streaming rebuild via index entries matches segment scan.
    fs::remove_file(&idx_path).unwrap();
    let rebuilt = rebuild_indexes_at(dir.path()).unwrap();
    assert_eq!(rebuilt, vec![idx_path.clone()]);
    assert_eq!(load_index(&idx_path), Some(good));
}

#[test]
fn quota_exceeded_preserves_committed_state() {
    let dir = TempDir::new().unwrap();
    let cfg = StoreConfig {
        quota_bytes: 4096,
        ..StoreConfig::default()
    };
    let mut committed = 0u64;
    {
        let mut store = open_with(&dir, cfg.clone());
        let mut hit = false;
        for i in 0..100u64 {
            match store.append(
                "s1",
                1,
                RecordKind::Note,
                json!({"i": i, "p": "x".repeat(120)}),
            ) {
                Ok(_) => committed += 1,
                Err(pico_store::StoreError::QuotaExceeded { .. }) => {
                    hit = true;
                    break;
                }
                Err(e) => panic!("unexpected error: {e}"),
            }
        }
        assert!(hit, "quota was never exceeded");
        assert!(committed > 0);
        let used = store.used_bytes();
        // Failed append left used bytes, next sequence, and file untouched.
        let err = store
            .append("s1", 1, RecordKind::Note, json!({"big": "y".repeat(1000)}))
            .unwrap_err();
        assert!(matches!(err, pico_store::StoreError::QuotaExceeded { .. }));
        assert_eq!(store.used_bytes(), used);
        assert_eq!(store.next_sequence(), committed + 1);
        assert_eq!(events(&store).len(), committed as usize);
    }
    // Reopen: no torn tail, all committed records readable, quota respected.
    let store = open_with(&dir, cfg);
    let report = store.recovery_report();
    assert!(report.torn_tails.is_empty());
    assert!(report.quarantined.is_empty());
    assert_eq!(report.records_valid, committed);
    let evs = events(&store);
    assert_eq!(evs.len(), committed as usize);
    for (i, ev) in evs.iter().enumerate() {
        assert_eq!(ev.payload["i"], i as u64);
    }
}

#[test]
fn quota_rejects_oversized_chunked_append_without_partial_write() {
    let dir = TempDir::new().unwrap();
    let cfg = StoreConfig {
        quota_bytes: 2048,
        ..StoreConfig::default()
    };
    {
        let mut store = open_with(&dir, cfg.clone());
        let err = store
            .append(
                "s1",
                1,
                RecordKind::Assistant,
                json!({"blob": "a".repeat(100_000)}),
            )
            .unwrap_err();
        assert!(matches!(err, pico_store::StoreError::QuotaExceeded { .. }));
        assert_eq!(store.next_sequence(), 1);
    }
    let seg = &read_segments_bytes(dir.path())[0].1;
    assert_eq!(line_offsets(seg).len(), 1, "only header line present");
    let store = open_with(&dir, cfg);
    assert!(events(&store).is_empty());
}

#[test]
fn concurrent_writer_lock_and_stale_lock_recovery() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let err = Store::open(dir.path(), StoreConfig::default()).unwrap_err();
    match err {
        pico_store::StoreError::Locked { path } => assert!(path.ends_with(".writer.lock")),
        other => panic!("expected Locked, got {other}"),
    }
    drop(store);
    // After drop the lock is free again.
    let store = open(&dir);
    drop(store);

    // Stale lock from a dead pid is reclaimed.
    let lock = dir.path().join(".writer.lock");
    fs::write(&lock, "4294967\n").unwrap();
    let store = open(&dir);
    drop(store);
    assert!(!lock.exists(), "lock removed on drop");
}

#[test]
fn restrictive_permissions_for_dirs_files_and_snapshots() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        store
            .append("s1", 1, RecordKind::User, json!({"a": 1}))
            .unwrap();
        let snap = store.write_snapshot("state.json", b"{}").unwrap();
        assert_eq!(
            fs::metadata(&snap).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let root_mode = fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(root_mode, 0o700);
        let q_mode = fs::metadata(dir.path().join("quarantine"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(q_mode, 0o700);
        let seg = store.current_segment().to_path_buf();
        assert_eq!(
            fs::metadata(&seg).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let idx = index_path_for(&seg);
        assert_eq!(
            fs::metadata(&idx).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    // Reopening also keeps permissions restrictive.
    let store = open(&dir);
    let seg = store.current_segment().to_path_buf();
    assert_eq!(
        fs::metadata(&seg).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn snapshot_atomic_replacement() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let p1 = store.write_snapshot("summary.json", br#"{"v":1}"#).unwrap();
    assert_eq!(fs::read(&p1).unwrap(), br#"{"v":1}"#);
    let p2 = store
        .write_snapshot("summary.json", br#"{"v":2,"more":true}"#)
        .unwrap();
    assert_eq!(p1, p2);
    assert_eq!(
        store.read_snapshot("summary.json").unwrap(),
        br#"{"v":2,"more":true}"#
    );
    // No temp siblings left behind.
    let leftovers: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    // Invalid snapshot names are rejected.
    for bad in ["", "..", ".hidden", "a/b", "a\\b"] {
        assert!(store.write_snapshot(bad, b"x").is_err(), "name {bad:?}");
    }
}

#[test]
fn segmentation_rollover_and_reopen() {
    let dir = TempDir::new().unwrap();
    let cfg = StoreConfig {
        max_segment_bytes: 1200,
        ..StoreConfig::default()
    };
    {
        let mut store = open_with(&dir, cfg.clone());
        for i in 0..12u64 {
            store
                .append(
                    "s1",
                    i / 3 + 1,
                    RecordKind::Note,
                    json!({"i": i, "pad": "p".repeat(120)}),
                )
                .unwrap();
        }
    }
    let segs = list_segments(dir.path()).unwrap();
    assert!(
        segs.len() >= 2,
        "expected segment rollover, got {}",
        segs.len()
    );
    // Segment numbers are ascending and contiguous.
    for (i, (n, _)) in segs.iter().enumerate() {
        assert_eq!(*n, i as u64 + 1);
        let bytes = fs::read(segs[i].1.as_path()).unwrap();
        assert!(bytes.starts_with(b"{\"magic\":\"pico-store\",\"version\":1}\n"));
    }
    let store = open_with(&dir, cfg);
    assert!(store.recovery_report().rebuilt_indexes.is_empty());
    let evs = events(&store);
    assert_eq!(evs.len(), 12);
    let seqs: Vec<u64> = evs.iter().map(|e| e.sequence).collect();
    assert_eq!(seqs, (1..=12).collect::<Vec<_>>());
    for (i, ev) in evs.iter().enumerate() {
        assert_eq!(ev.payload["i"], i as u64);
    }
}

#[test]
fn search_pagination_and_session_filter() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        store
            .append(
                "s1",
                1,
                RecordKind::User,
                json!({"text": "The quick brown fox jumps"}),
            )
            .unwrap();
        store
            .append(
                "s1",
                1,
                RecordKind::Assistant,
                json!({"text": "nothing relevant"}),
            )
            .unwrap();
        store
            .commit_turn("s1", 1, TerminalState::Completed)
            .unwrap();
        store
            .append(
                "s1",
                2,
                RecordKind::Note,
                json!({"text": "another FOX sighting"}),
            )
            .unwrap();
        store
            .append(
                "s2",
                3,
                RecordKind::Note,
                json!({"text": "Fox capital letters"}),
            )
            .unwrap();
        store.commit_turn("s2", 3, TerminalState::Failed).unwrap();
    }
    let store = open(&dir);
    let cancel = CancelFlag::new();
    let mut all = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let q = SearchQuery {
            text: "fox".to_string(),
            session: None,
            page_size: 2,
            cursor,
        };
        let page = store.search(&q, &cancel).unwrap();
        pages += 1;
        assert!(page.matches.len() <= 2);
        for m in &page.matches {
            let lower = m.snippet.to_ascii_lowercase();
            assert!(
                lower.contains("fox"),
                "snippet missing keyword: {}",
                m.snippet
            );
            all.push(m.clone());
        }
        match page.next_cursor {
            Some(c) => {
                assert!(c > cursor.unwrap_or(0), "cursor must advance");
                cursor = Some(c);
            }
            None => break,
        }
        assert!(pages < 10, "pagination loop did not terminate");
    }
    assert!(pages >= 2, "expected multiple pages, got {pages}");
    let seqs: Vec<u64> = all.iter().map(|m| m.sequence).collect();
    let uniq: HashSet<u64> = seqs.iter().copied().collect();
    assert_eq!(uniq.len(), seqs.len(), "no duplicates across pages");
    // Assert exact expected sequences: 1 (user), 4 (s1 note), 5 (s2 note), 6 (s2 commit terminal payload has no fox -> not match)
    // Recompute expected dynamically from a single full scan.
    let cancel = CancelFlag::new();
    let mut expected = Vec::new();
    store
        .for_each_logical_event(&cancel, |ev| {
            let hay = format!(
                "{} {} {} {}",
                ev.session,
                ev.kind.as_str(),
                ev.turn,
                ev.payload
            );
            if hay.to_ascii_lowercase().contains("fox") {
                expected.push(ev.sequence);
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(seqs, expected);
    assert_eq!(seqs.len(), 3);

    // Session filter: only s2 note.
    let q = SearchQuery {
        text: "FOX".to_string(),
        session: Some("s2".to_string()),
        page_size: 10,
        cursor: None,
    };
    let page = store.search(&q, &cancel).unwrap();
    assert_eq!(page.matches.len(), 1);
    assert_eq!(page.matches[0].session, "s2");
    assert_eq!(page.matches[0].turn, 3);
    assert!(page.next_cursor.is_none());

    // No matches.
    let q = SearchQuery::new("zzzz-not-present", 5);
    let page = store.search(&q, &cancel).unwrap();
    assert!(page.matches.is_empty());
    assert!(page.next_cursor.is_none());
}

#[test]
fn search_snippet_has_bounded_context() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        let text = format!("{}NEEDLE{}", "a".repeat(400), "b".repeat(400));
        store
            .append("s1", 1, RecordKind::Assistant, json!({"text": text}))
            .unwrap();
    }
    let store = open(&dir);
    let cancel = CancelFlag::new();
    let page = store
        .search(&SearchQuery::new("needle", 5), &cancel)
        .unwrap();
    assert_eq!(page.matches.len(), 1);
    let snip = &page.matches[0].snippet;
    assert!(snip.to_ascii_lowercase().contains("needle"));
    assert!(
        snip.starts_with('…'),
        "snippet should be trimmed on the left: {snip}"
    );
    assert!(
        snip.ends_with('…'),
        "snippet should be trimmed on the right: {snip}"
    );
    assert!(
        snip.chars().count() < 200,
        "snippet too long: {}",
        snip.len()
    );
    // Invalid query rejected.
    assert!(store.search(&SearchQuery::new("", 5), &cancel).is_err());
    assert!(store.search(&SearchQuery::new("x", 0), &cancel).is_err());
}

#[test]
fn search_and_scan_cancellation() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        for i in 0..20u64 {
            store
                .append(
                    "s1",
                    1,
                    RecordKind::Note,
                    json!({"i": i, "text": "keyword"}),
                )
                .unwrap();
        }
    }
    let store = open(&dir);
    // Pre-cancelled flag fails immediately.
    let cancel = CancelFlag::new();
    cancel.cancel();
    assert!(matches!(
        store.search(&SearchQuery::new("keyword", 5), &cancel),
        Err(pico_store::StoreError::Cancelled)
    ));
    // Mid-scan cancellation via event callback.
    let cancel = CancelFlag::new();
    let mut seen = 0;
    let res = store.for_each_logical_event(&cancel, |_| {
        seen += 1;
        cancel.cancel();
        Ok(())
    });
    assert!(matches!(res, Err(pico_store::StoreError::Cancelled)));
    assert_eq!(seen, 1);

    // A fresh flag completes normally.
    let cancel = CancelFlag::new();
    let page = store
        .search(&SearchQuery::new("keyword", 50), &cancel)
        .unwrap();
    assert_eq!(page.matches.len(), 20);
}

#[test]
fn recent_complete_turns_only_terminal_and_reverse_ordered() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        // Turn 1: complete.
        store
            .append("s1", 1, RecordKind::User, json!({"text": "t1 user"}))
            .unwrap();
        store
            .append("s1", 1, RecordKind::Assistant, json!({"text": "t1 answer"}))
            .unwrap();
        store
            .commit_turn("s1", 1, TerminalState::Completed)
            .unwrap();
        // Turn 2: incomplete (no terminal commit).
        store
            .append("s1", 2, RecordKind::User, json!({"text": "t2 hanging"}))
            .unwrap();
        // Turn 3: complete, with a chunked assistant payload.
        store
            .append("s1", 3, RecordKind::User, json!({"text": "t3 user"}))
            .unwrap();
        store
            .append(
                "s1",
                3,
                RecordKind::Assistant,
                json!({"text": "big ".repeat(30_000)}),
            )
            .unwrap();
        store.commit_turn("s1", 3, TerminalState::Failed).unwrap();
        // Turn 4 in another session: complete.
        store
            .append("s2", 4, RecordKind::User, json!({"text": "t4 user"}))
            .unwrap();
        store
            .commit_turn("s2", 4, TerminalState::Cancelled)
            .unwrap();
    }
    let store = open(&dir);
    let recent = store.recent_complete_turns(2).unwrap();
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].session, "s2");
    assert_eq!(recent[0].turn, 4);
    assert_eq!(recent[0].terminal, "cancelled");
    assert_eq!(recent[0].events.len(), 1);
    assert_eq!(recent[0].events[0].kind, RecordKind::User);
    assert_eq!(recent[1].session, "s1");
    assert_eq!(recent[1].turn, 3);
    assert_eq!(recent[1].terminal, "failed");
    // Chunked event collapsed into one logical event, terminal excluded.
    assert_eq!(recent[1].events.len(), 2);
    assert_eq!(recent[1].events[1].kind, RecordKind::Assistant);
    assert!(recent[1].events[1].payload["text"]
        .as_str()
        .unwrap()
        .starts_with("big big"));

    let all = store.recent_complete_turns(10).unwrap();
    let turns: Vec<(String, u64)> = all.iter().map(|t| (t.session.clone(), t.turn)).collect();
    assert_eq!(
        turns,
        vec![
            ("s2".to_string(), 4),
            ("s1".to_string(), 3),
            ("s1".to_string(), 1)
        ]
    );
    // Incomplete turn 2 never appears.
    assert!(!all.iter().any(|t| t.turn == 2));
    // Turn 1 events preserved without terminal commit.
    assert_eq!(all[2].events.len(), 2);
    assert_eq!(all[2].terminal, "completed");
    assert!(store.recent_complete_turns(0).unwrap().is_empty());
}

#[test]
fn recent_complete_turns_on_empty_store() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    assert!(store.recent_complete_turns(5).unwrap().is_empty());
    assert!(events(&store).is_empty());
    assert_eq!(store.next_sequence(), 1);
}

#[test]
fn open_creates_segment_and_sequence_continuity() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        assert_eq!(store.current_segment_number(), 1);
        assert!(store.current_segment().ends_with("seg-000001.jsonl"));
        store
            .append("s", 1, RecordKind::User, json!({"a": 1}))
            .unwrap();
    }
    {
        let mut store = open(&dir);
        assert_eq!(store.next_sequence(), 2);
        store
            .append("s", 1, RecordKind::Assistant, json!({"a": 2}))
            .unwrap();
    }
    let store = open(&dir);
    let seqs: Vec<u64> = events(&store).iter().map(|e| e.sequence).collect();
    assert_eq!(seqs, vec![1, 2]);
    assert_eq!(store.next_sequence(), 3);
    // Rejects reserved kinds and empty session.
    let mut store = store;
    assert!(store.append("s", 1, RecordKind::Chunk, json!({})).is_err());
    assert!(store.append("s", 1, RecordKind::Commit, json!({})).is_err());
    assert!(store.append("", 1, RecordKind::Note, json!({})).is_err());
}

#[test]
fn index_entries_match_records_and_streaming_rebuild() {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        store
            .append("s1", 1, RecordKind::User, json!({"a": 1}))
            .unwrap();
        store
            .append(
                "s1",
                1,
                RecordKind::Assistant,
                json!({"b": "x".repeat(100)}),
            )
            .unwrap();
        store
            .commit_turn("s1", 1, TerminalState::Completed)
            .unwrap();
    }
    let seg_path = list_segments(dir.path()).unwrap()[0].1.clone();
    let entries = index_entries_for(&seg_path);
    assert_eq!(entries.len(), 3);
    let seg_bytes = fs::read(&seg_path).unwrap();
    for (i, entry) in entries.iter().enumerate() {
        assert_eq!(entry.sequence, i as u64 + 1);
        let off = entry.offset as usize;
        let len = entry.len as usize;
        let line = std::str::from_utf8(&seg_bytes[off..off + len]).unwrap();
        assert!(line.ends_with('\n'));
        let rec = Record::from_line(line.trim_end()).unwrap();
        assert_eq!(rec.sequence, entry.sequence);
        assert_eq!(rec.kind.code(), entry.kind);
    }
    // Offsets are strictly increasing and contiguous after the header.
    for pair in entries.windows(2) {
        assert_eq!(pair[0].offset + pair[0].len as u64, pair[1].offset);
    }
    assert!(entries[0].offset > 0, "header precedes first record");
}

#[test]
fn disk_full_error_mapping_preserves_state_simulation() {
    // Simulate the write path error by making the index sidecar unwritable:
    // segment write succeeds, index append fails, transaction is rolled back so
    // committed state and sequence numbering remain coherent.
    let dir = TempDir::new().unwrap();
    {
        let mut store = open(&dir);
        store
            .append("s1", 1, RecordKind::User, json!({"ok": true}))
            .unwrap();
        let seg = store.current_segment().to_path_buf();
        let idx = index_path_for(&seg);
        // Replace index with a directory so appending entries fails.
        let backup = fs::read(&idx).unwrap();
        fs::remove_file(&idx).unwrap();
        fs::create_dir(&idx).unwrap();
        let res = store.append("s1", 1, RecordKind::Assistant, json!({"nope": true}));
        assert!(
            res.is_err(),
            "append should fail when index cannot be updated"
        );
        // Committed record still intact and sequence did not advance.
        assert_eq!(store.next_sequence(), 2);
        // Restore index (as recovery would rebuild it).
        fs::remove_dir(&idx).unwrap();
        fs::write(&idx, backup).unwrap();
        let count = events(&store).len();
        assert_eq!(count, 1);
        let next = store
            .append("s1", 1, RecordKind::Assistant, json!({"ok": 2}))
            .unwrap();
        assert_eq!(next.first_sequence, 2);
    }
    let store = open(&dir);
    let evs = events(&store);
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].payload, json!({"ok": true}));
    assert_eq!(evs[1].payload, json!({"ok": 2}));
    assert!(store.recovery_report().quarantined.is_empty());
}

#[test]
fn summary_append_and_latest_round_trip() {
    let dir = TempDir::new().unwrap();
    let before = pico_store::time::unix_now();
    let first;
    {
        let mut store = open(&dir);
        first = store
            .append_summary(&pico_store::SummaryInput {
                session: "s1",
                version: 1,
                source_seq_start: 1,
                source_seq_end: 9,
                text: "first summary",
            })
            .unwrap();
        assert_eq!(first.session, "s1");
        assert_eq!(first.version, 1);
        assert_eq!(first.source_seq_start, 1);
        assert_eq!(first.source_seq_end, 9);
        assert_eq!(first.text, "first summary");
        assert!(first.id.starts_with("sum-"));
        assert!(first.created_unix >= before);
        assert_eq!(store.latest_summary("s1").unwrap().as_ref(), Some(&first));

        let second = store
            .append_summary(&pico_store::SummaryInput {
                session: "s1",
                version: 2,
                source_seq_start: 10,
                source_seq_end: 20,
                text: "second summary",
            })
            .unwrap();
        assert_ne!(second.id, first.id);
        assert_eq!(store.latest_summary("s1").unwrap().as_ref(), Some(&second));
        assert_eq!(store.latest_summary("other").unwrap(), None);
    }
    // Reopen: record persisted, checksummed, and latest still resolves.
    let store = open(&dir);
    let latest = store.latest_summary("s1").unwrap().unwrap();
    assert_eq!(latest.version, 2);
    assert_eq!(latest.text, "second summary");
    assert!(latest.created_unix >= before);

    let mut found = false;
    for (_, path) in list_segments(dir.path()).unwrap() {
        let bytes = fs::read(&path).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        for (idx, line) in text.lines().enumerate() {
            if idx == 0 {
                continue;
            }
            let rec = Record::from_line(line).expect("checksummed record");
            if rec.kind == RecordKind::Summary {
                found = true;
                assert!(rec.verify());
            }
        }
    }
    assert!(found, "summary record persisted as summary kind");
}

#[test]
fn summary_text_is_bounded_and_input_validated() {
    let dir = TempDir::new().unwrap();
    let mut store = open(&dir);
    let at_cap = "a".repeat(pico_store::MAX_SUMMARY_BYTES);
    let ok = store
        .append_summary(&pico_store::SummaryInput {
            session: "s1",
            version: 1,
            source_seq_start: 1,
            source_seq_end: 1,
            text: &at_cap,
        })
        .unwrap();
    assert_eq!(ok.text.len(), pico_store::MAX_SUMMARY_BYTES);

    let over = "a".repeat(pico_store::MAX_SUMMARY_BYTES + 1);
    let err = store
        .append_summary(&pico_store::SummaryInput {
            session: "s1",
            version: 2,
            source_seq_start: 1,
            source_seq_end: 1,
            text: &over,
        })
        .unwrap_err();
    assert!(matches!(
        err,
        pico_store::StoreError::InvalidInput(ref m) if m.contains("exceeds cap")
    ));
    // Never truncated: latest remains the accepted, bounded summary.
    assert_eq!(
        store.latest_summary("s1").unwrap().unwrap().text.len(),
        pico_store::MAX_SUMMARY_BYTES
    );

    for bad in [
        pico_store::SummaryInput {
            session: "",
            version: 1,
            source_seq_start: 1,
            source_seq_end: 1,
            text: "x",
        },
        pico_store::SummaryInput {
            session: "s1",
            version: 1,
            source_seq_start: 5,
            source_seq_end: 4,
            text: "x",
        },
    ] {
        assert!(matches!(
            store.append_summary(&bad),
            Err(pico_store::StoreError::InvalidInput(_))
        ));
    }
}

#[test]
fn summary_latest_is_isolated_per_session() {
    let dir = TempDir::new().unwrap();
    let mut store = open(&dir);
    let a = store
        .append_summary(&pico_store::SummaryInput {
            session: "alpha",
            version: 1,
            source_seq_start: 1,
            source_seq_end: 3,
            text: "alpha summary",
        })
        .unwrap();
    let b = store
        .append_summary(&pico_store::SummaryInput {
            session: "beta",
            version: 1,
            source_seq_start: 1,
            source_seq_end: 3,
            text: "beta summary",
        })
        .unwrap();
    assert_eq!(store.latest_summary("alpha").unwrap(), Some(a));
    assert_eq!(store.latest_summary("beta").unwrap(), Some(b));
    assert_eq!(store.latest_summary("gamma").unwrap(), None);
}

#[test]
#[ignore]
fn bench_append_throughput() {
    let dir = TempDir::new().unwrap();
    let mut store = open_with(
        &dir,
        StoreConfig {
            quota_bytes: 256 * 1024 * 1024,
            ..StoreConfig::default()
        },
    );
    let payload = json!({"blob": "a".repeat(60 * 1024)});
    let payload_len = serde_json::to_vec(&payload).unwrap().len() as u64;
    let n = 200u64;
    let started = std::time::Instant::now();
    for i in 0..n {
        store
            .append("bench", i, RecordKind::Assistant, payload.clone())
            .unwrap();
    }
    let elapsed = started.elapsed().as_secs_f64();
    let bytes: u64 = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum();
    let mb_s = (n * payload_len) as f64 / (1024.0 * 1024.0) / elapsed;
    println!(
        "BENCH ignored: {n} x {payload_len} B in {elapsed:.3}s = {mb_s:.2} MiB/s logical payload, disk bytes={bytes}, used={}",
        store.used_bytes()
    );
    assert!(mb_s > 0.0);
}
