//! Fixed-width offset index sidecars (`seg-XXXXXX.idx`).
//!
//! Layout:
//! - 16-byte header: magic `PIDX` (4 bytes), version (u8), entry size (u8),
//!   reserved (u16), entry count (u64).
//! - `count` fixed 24-byte little-endian entries:
//!   offset (u64), len (u32), sequence (u64), kind (u8), flags (u8),
//!   reserved (u16).

use crate::error::StoreError;
use crate::fsutil::{atomic_write, dir_sync, open_read};
use crate::record::{sha256_hex, Record, RecordKind};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const INDEX_MAGIC: &[u8; 4] = b"PIDX";
pub const INDEX_VERSION: u8 = 1;
pub const INDEX_HEADER_LEN: usize = 16;
pub const INDEX_ENTRY_LEN: usize = 24;

/// One fixed-width index entry pointing at a record line inside a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    /// Absolute byte offset of the line within the segment file.
    pub offset: u64,
    /// Length of the line in bytes, including trailing newline.
    pub len: u32,
    /// Record sequence number.
    pub sequence: u64,
    /// Record kind code.
    pub kind: u8,
    /// Reserved flags (zero).
    pub flags: u8,
}

impl IndexEntry {
    pub fn new(offset: u64, len: u32, sequence: u64, kind: RecordKind) -> Self {
        IndexEntry {
            offset,
            len,
            sequence,
            kind: kind.code(),
            flags: 0,
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.len.to_le_bytes());
        out.extend_from_slice(&self.sequence.to_le_bytes());
        out.push(self.kind);
        out.push(self.flags);
        out.extend_from_slice(&[0u8, 0u8]);
    }

    fn decode(buf: &[u8]) -> Self {
        let offset = u64::from_le_bytes(buf[0..8].try_into().unwrap());
        let len = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        let sequence = u64::from_le_bytes(buf[12..20].try_into().unwrap());
        let kind = buf[20];
        let flags = buf[21];
        IndexEntry {
            offset,
            len,
            sequence,
            kind,
            flags,
        }
    }
}

/// Encode a complete index file image.
pub fn encode_index(entries: &[IndexEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(INDEX_HEADER_LEN + entries.len() * INDEX_ENTRY_LEN);
    out.extend_from_slice(INDEX_MAGIC);
    out.push(INDEX_VERSION);
    out.push(INDEX_ENTRY_LEN as u8);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for e in entries {
        e.encode(&mut out);
    }
    out
}

/// Decode and validate an index file image. Returns `None` on any mismatch.
pub fn decode_index(bytes: &[u8]) -> Option<Vec<IndexEntry>> {
    if bytes.len() < INDEX_HEADER_LEN {
        return None;
    }
    if &bytes[0..4] != INDEX_MAGIC {
        return None;
    }
    if bytes[4] != INDEX_VERSION || bytes[5] != INDEX_ENTRY_LEN as u8 {
        return None;
    }
    let count = u64::from_le_bytes(bytes[8..16].try_into().ok()?) as usize;
    let expected = INDEX_HEADER_LEN.checked_add(count.checked_mul(INDEX_ENTRY_LEN)?)?;
    if bytes.len() != expected {
        return None;
    }
    let mut entries = Vec::with_capacity(count);
    for chunk in bytes[INDEX_HEADER_LEN..].chunks_exact(INDEX_ENTRY_LEN) {
        let entry = IndexEntry::decode(chunk);
        if entry.flags != 0 || RecordKind::from_code(entry.kind).is_none() {
            return None;
        }
        entries.push(entry);
    }
    Some(entries)
}

/// Load an index sidecar. Any structural problem yields `None`.
pub fn load_index(path: &Path) -> Option<Vec<IndexEntry>> {
    let bytes = fs::read(path).ok()?;
    decode_index(&bytes)
}

/// Atomically replace the index file with `entries` (temp file + fsync + rename + dir fsync).
pub fn write_index(path: &Path, entries: &[IndexEntry]) -> Result<(), StoreError> {
    let bytes = encode_index(entries);
    atomic_write(path, &bytes)
}

/// Append encoded entries to an existing index file, patching its header count.
pub fn append_index_entries(path: &Path, entries: &[IndexEntry]) -> Result<(), StoreError> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    let len = file.metadata()?.len();
    if len < INDEX_HEADER_LEN as u64 {
        return Err(StoreError::corruption("index shorter than header"));
    }
    let mut header = [0u8; INDEX_HEADER_LEN];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut header)?;
    if &header[0..4] != INDEX_MAGIC
        || header[4] != INDEX_VERSION
        || header[5] != INDEX_ENTRY_LEN as u8
    {
        return Err(StoreError::corruption("index header invalid"));
    }
    let old_count = u64::from_le_bytes(header[8..16].try_into().unwrap());
    if len != INDEX_HEADER_LEN as u64 + old_count * INDEX_ENTRY_LEN as u64 {
        return Err(StoreError::corruption("index length does not match count"));
    }
    let new_count = old_count + entries.len() as u64;
    let mut buf = Vec::with_capacity(entries.len() * INDEX_ENTRY_LEN);
    for e in entries {
        e.encode(&mut buf);
    }
    file.seek(SeekFrom::End(0))?;
    file.write_all(&buf)?;
    file.seek(SeekFrom::Start(8))?;
    file.write_all(&new_count.to_le_bytes())?;
    file.sync_data()?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Stream a segment file and produce its index entries. Malformed lines are
/// skipped (recovery is responsible for truncating/quarantining them).
pub fn build_index_from_segment(segment: &Path) -> Result<Vec<IndexEntry>, StoreError> {
    let file = open_read(segment)?;
    let mut reader = BufReader::with_capacity(16 * 1024, file);
    let mut entries = Vec::new();
    let mut offset: u64 = 0;
    let mut line = Vec::new();
    let mut header_seen = false;
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        let line_offset = offset;
        offset += n as u64;
        let mut text_bytes: &[u8] = &line;
        if text_bytes.ends_with(b"\n") {
            text_bytes = &text_bytes[..text_bytes.len() - 1];
        }
        if !header_seen {
            header_seen = true;
            let Ok(s) = std::str::from_utf8(text_bytes) else {
                return Err(StoreError::corruption(format!(
                    "segment {} has non-utf8 header",
                    segment.display()
                )));
            };
            if crate::record::valid_header(s) {
                continue;
            }
            return Err(StoreError::corruption(format!(
                "segment {} has invalid header",
                segment.display()
            )));
        }
        let Ok(text) = std::str::from_utf8(text_bytes) else {
            continue;
        };
        let Ok(rec) = Record::from_line(text) else {
            continue;
        };
        entries.push(IndexEntry::new(
            line_offset,
            n as u32,
            rec.sequence,
            rec.kind,
        ));
    }
    Ok(entries)
}

/// Rebuild the index sidecar for a segment by streaming it, atomically
/// replacing the old sidecar. Returns the rebuilt entries.
pub fn rebuild_index(segment: &Path, index: &Path) -> Result<Vec<IndexEntry>, StoreError> {
    let entries = build_index_from_segment(segment)?;
    write_index(index, &entries)?;
    Ok(entries)
}

/// Derive the index sidecar path for a segment path.
pub fn index_path_for(segment: &Path) -> PathBuf {
    let mut name = segment
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".idx");
    segment.with_file_name(name)
}

/// Compute a content digest over the index entries for quick equivalence checks.
pub fn index_digest(entries: &[IndexEntry]) -> String {
    let bytes = encode_index(entries);
    sha256_hex(&bytes)
}

/// Ensure the directory containing `path` is synced after creating files there.
#[allow(dead_code)]
pub fn sync_index_dir(path: &Path) -> Result<(), StoreError> {
    if let Some(parent) = path.parent() {
        dir_sync(parent)?;
    }
    Ok(())
}

/// Wrapper used by small tests/tools to force a file sync through io::Result.
#[allow(dead_code)]
pub fn sync_file(file: &fs::File) -> io::Result<()> {
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip() {
        let entries = vec![
            IndexEntry::new(42, 100, 1, RecordKind::User),
            IndexEntry::new(142, 120, 2, RecordKind::Assistant),
        ];
        let bytes = encode_index(&entries);
        assert_eq!(bytes.len(), INDEX_HEADER_LEN + 2 * INDEX_ENTRY_LEN);
        assert_eq!(decode_index(&bytes), Some(entries));
    }

    #[test]
    fn decode_rejects_corruption() {
        let entries = vec![IndexEntry::new(42, 100, 1, RecordKind::User)];
        let mut bytes = encode_index(&entries);
        assert!(decode_index(&bytes).is_some());
        assert!(decode_index(&bytes[..bytes.len() - 1]).is_none());
        bytes[0] = b'X';
        assert!(decode_index(&bytes).is_none());
        let mut bytes = encode_index(&entries);
        bytes[4] = 99;
        assert!(decode_index(&bytes).is_none());
    }
}
