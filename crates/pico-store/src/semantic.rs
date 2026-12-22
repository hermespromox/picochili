//! Bounded in-memory semantic index with JSON persistence.
//!
//! Entries hold a caller-supplied id, bounded text, a fixed-dimension `f32`
//! vector and optional metadata. Search ranks by cosine similarity. Saving
//! uses the store's atomic temp+rename helper with 0600 permissions; loading
//! refuses files larger than 64 MiB and re-validates every entry.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::StoreError;
use crate::fsutil::{atomic_write, ensure_dir_700, read_file_capped};

/// Default and maximum number of stored entries.
pub const DEFAULT_MAX_ENTRIES: usize = 10_000;
/// Maximum bytes of a stored text.
pub const MAX_TEXT_BYTES: usize = 4096;
/// Maximum bytes of a stored metadata string.
pub const MAX_META_BYTES: usize = 4096;
/// Maximum bytes of an entry id.
pub const MAX_ID_BYTES: usize = 256;
/// Maximum dimensions accepted for a semantic vector.
pub const MAX_DIMS: usize = 4096;
/// Maximum number of hits returned by [`SemanticIndex::search`].
pub const MAX_TOP_K: usize = 20;
/// Maximum index file size accepted by [`SemanticIndex::load`] (64 MiB).
pub const MAX_LOAD_BYTES: usize = 64 * 1024 * 1024;

const FILE_VERSION: u32 = 1;

/// One ranked search result.
#[derive(Debug, Clone, PartialEq)]
pub struct SemanticHit {
    pub id: String,
    pub text: String,
    /// Cosine similarity between the query vector and this entry.
    pub score: f32,
    pub meta: Option<String>,
}

#[derive(Debug, Clone)]
struct SemanticEntry {
    id: String,
    text: String,
    vector: Vec<f32>,
    meta: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct IndexFile {
    version: u32,
    dims: usize,
    entries: Vec<EntryFile>,
}

#[derive(Debug, Serialize, Deserialize)]
struct EntryFile {
    id: String,
    text: String,
    vector: Vec<f32>,
    #[serde(default)]
    meta: Option<String>,
}

/// Semantic vector index persisted as a JSON file.
#[derive(Debug, Clone)]
pub struct SemanticIndex {
    /// JSON file used by [`SemanticIndex::save`] and [`SemanticIndex::load`].
    pub path: PathBuf,
    /// Entry capacity; defaults to [`DEFAULT_MAX_ENTRIES`].
    pub max_entries: usize,
    /// Expected vector dimension.
    pub dims: usize,
    entries: Vec<SemanticEntry>,
}

impl SemanticIndex {
    /// Create an empty index for `dims`-dimensional vectors.
    pub fn new(path: impl Into<PathBuf>, dims: usize) -> Self {
        Self {
            path: path.into(),
            max_entries: DEFAULT_MAX_ENTRIES,
            dims,
            entries: Vec::new(),
        }
    }

    /// Insert or replace an entry.
    ///
    /// Rejects empty/oversized ids, text or metadata, wrong dimensions,
    /// non-finite vector components, and new entries beyond `max_entries`.
    pub fn upsert(
        &mut self,
        id: &str,
        text: &str,
        vector: &[f32],
        meta: Option<String>,
    ) -> Result<(), StoreError> {
        validate_id(id)?;
        validate_text(text)?;
        if let Some(meta) = &meta {
            if meta.len() > MAX_META_BYTES {
                return Err(StoreError::invalid(format!(
                    "semantic metadata exceeds {MAX_META_BYTES} bytes: {}",
                    meta.len()
                )));
            }
        }
        if self.dims == 0 || self.dims > MAX_DIMS {
            return Err(StoreError::invalid(format!(
                "invalid semantic index dimensions: {}",
                self.dims
            )));
        }
        if vector.len() != self.dims {
            return Err(StoreError::invalid(format!(
                "vector dimension mismatch: expected {}, got {}",
                self.dims,
                vector.len()
            )));
        }
        if vector.iter().any(|v| !v.is_finite()) {
            return Err(StoreError::invalid(
                "semantic vector contains non-finite values",
            ));
        }
        let entry = SemanticEntry {
            id: id.to_owned(),
            text: text.to_owned(),
            vector: vector.to_vec(),
            meta,
        };
        if let Some(existing) = self.entries.iter_mut().find(|e| e.id == id) {
            *existing = entry;
            return Ok(());
        }
        if self.entries.len() >= self.max_entries {
            return Err(StoreError::invalid(format!(
                "semantic index is full: max_entries={}",
                self.max_entries
            )));
        }
        self.entries.push(entry);
        Ok(())
    }

    /// Rank entries by cosine similarity to `query_vector`, best first.
    ///
    /// `top_k` is clamped to [`MAX_TOP_K`]. Entries with mismatched
    /// dimensions are skipped; ties are ordered by id.
    pub fn search(&self, query_vector: &[f32], top_k: usize) -> Vec<SemanticHit> {
        let top_k = top_k.min(MAX_TOP_K);
        if top_k == 0
            || self.dims == 0
            || query_vector.len() != self.dims
            || query_vector.iter().any(|v| !v.is_finite())
        {
            return Vec::new();
        }
        let mut hits = Vec::new();
        for entry in &self.entries {
            if entry.vector.len() != query_vector.len() {
                continue;
            }
            let score = cosine(query_vector, &entry.vector);
            if !score.is_finite() {
                continue;
            }
            hits.push(SemanticHit {
                id: entry.id.clone(),
                text: entry.text.clone(),
                score,
                meta: entry.meta.clone(),
            });
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
        hits.truncate(top_k);
        hits
    }

    /// Remove an entry by id; returns `true` if it existed.
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.entries.len() != before
    }

    /// Number of stored entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the index contains no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Atomically write the index to `self.path` (temp + rename, 0600).
    pub fn save(&self) -> Result<(), StoreError> {
        let file = IndexFile {
            version: FILE_VERSION,
            dims: self.dims,
            entries: self
                .entries
                .iter()
                .map(|entry| EntryFile {
                    id: entry.id.clone(),
                    text: entry.text.clone(),
                    vector: entry.vector.clone(),
                    meta: entry.meta.clone(),
                })
                .collect(),
        };
        let bytes = serde_json::to_vec(&file)?;
        if bytes.len() > MAX_LOAD_BYTES {
            return Err(StoreError::invalid(format!(
                "semantic index serializes to {} bytes, exceeding {MAX_LOAD_BYTES}",
                bytes.len()
            )));
        }
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_dir_700(parent)?;
            }
        }
        atomic_write(&self.path, &bytes)
    }

    /// Load and validate an index written by [`SemanticIndex::save`].
    ///
    /// Refuses files larger than [`MAX_LOAD_BYTES`] (64 MiB) and any entry
    /// with invalid bounds, dimensions, or non-finite vector values.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        let meta = fs::metadata(&path)?;
        if meta.len() > MAX_LOAD_BYTES as u64 {
            return Err(StoreError::invalid(format!(
                "semantic index file exceeds {MAX_LOAD_BYTES} bytes: {}",
                meta.len()
            )));
        }
        let bytes = read_file_capped(&path, MAX_LOAD_BYTES + 1)?;
        if bytes.len() > MAX_LOAD_BYTES {
            return Err(StoreError::invalid(format!(
                "semantic index file exceeds {MAX_LOAD_BYTES} bytes"
            )));
        }
        let file: IndexFile = serde_json::from_slice(&bytes)?;
        if file.version != FILE_VERSION {
            return Err(StoreError::corruption(format!(
                "unsupported semantic index version: {}",
                file.version
            )));
        }
        if file.dims == 0 && !file.entries.is_empty() {
            return Err(StoreError::corruption("semantic index has zero dims"));
        }
        if file.dims > MAX_DIMS {
            return Err(StoreError::corruption(format!(
                "semantic index dims exceed {MAX_DIMS}: {}",
                file.dims
            )));
        }
        if file.entries.len() > DEFAULT_MAX_ENTRIES {
            return Err(StoreError::corruption(format!(
                "semantic index has too many entries: {}",
                file.entries.len()
            )));
        }
        let mut seen = HashSet::with_capacity(file.entries.len());
        let mut entries = Vec::with_capacity(file.entries.len());
        for item in file.entries {
            validate_id(&item.id).map_err(|e| StoreError::corruption(e.to_string()))?;
            validate_text(&item.text).map_err(|e| StoreError::corruption(e.to_string()))?;
            if let Some(meta) = &item.meta {
                if meta.len() > MAX_META_BYTES {
                    return Err(StoreError::corruption(format!(
                        "semantic metadata exceeds {MAX_META_BYTES} bytes"
                    )));
                }
            }
            if item.vector.len() != file.dims {
                return Err(StoreError::corruption(format!(
                    "semantic entry {:?} dimension mismatch: expected {}, got {}",
                    item.id,
                    file.dims,
                    item.vector.len()
                )));
            }
            if item.vector.iter().any(|v| !v.is_finite()) {
                return Err(StoreError::corruption(format!(
                    "semantic entry {:?} contains non-finite values",
                    item.id
                )));
            }
            if !seen.insert(item.id.clone()) {
                return Err(StoreError::corruption(format!(
                    "duplicate semantic entry id: {:?}",
                    item.id
                )));
            }
            entries.push(SemanticEntry {
                id: item.id,
                text: item.text,
                vector: item.vector,
                meta: item.meta,
            });
        }
        Ok(Self {
            path,
            max_entries: DEFAULT_MAX_ENTRIES,
            dims: file.dims,
            entries,
        })
    }
}

fn validate_id(id: &str) -> Result<(), StoreError> {
    if id.is_empty() || id.len() > MAX_ID_BYTES {
        return Err(StoreError::invalid(format!(
            "invalid semantic entry id length: {}",
            id.len()
        )));
    }
    Ok(())
}

fn validate_text(text: &str) -> Result<(), StoreError> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(StoreError::invalid(format!(
            "semantic text exceeds {MAX_TEXT_BYTES} bytes: {}",
            text.len()
        )));
    }
    Ok(())
}

/// Cosine similarity of two equal-length vectors.
///
/// Returns `0.0` for mismatched/empty inputs, non-finite inputs or zero-norm
/// vectors so the result is always finite.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    if a.iter().any(|v| !v.is_finite()) || b.iter().any(|v| !v.is_finite()) {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut norm_a = 0.0f64;
    let mut norm_b = 0.0f64;
    for (x, y) in a.iter().zip(b) {
        let x = f64::from(*x);
        let y = f64::from(*y);
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom == 0.0 || !denom.is_finite() {
        return 0.0;
    }
    let score = (dot / denom) as f32;
    if score.is_finite() {
        score.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(dims: usize) -> (tempfile::TempDir, SemanticIndex) {
        let dir = tempfile::tempdir().expect("tempdir");
        let index = SemanticIndex::new(dir.path().join("semantic.json"), dims);
        (dir, index)
    }

    #[test]
    fn cosine_handles_basic_and_degenerate_inputs() {
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
        assert!((cosine(&[1.0, 0.0], &[-1.0, 0.0]) + 1.0).abs() < 1e-6);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 0.0]), 0.0);
        assert_eq!(cosine(&[1.0], &[1.0, 2.0]), 0.0);
        assert_eq!(cosine(&[], &[]), 0.0);
        assert_eq!(cosine(&[f32::NAN], &[1.0]), 0.0);
    }

    #[test]
    fn search_ranks_by_cosine_similarity() {
        let (_dir, mut idx) = index(2);
        idx.upsert("x", "x axis", &[1.0, 0.0], None).expect("x");
        idx.upsert("y", "y axis", &[0.0, 1.0], Some("m".to_owned()))
            .expect("y");
        idx.upsert("xy", "diagonal", &[1.0, 1.0], None).expect("xy");

        let hits = idx.search(&[1.0, 0.0], 3);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].id, "x");
        assert!((hits[0].score - 1.0).abs() < 1e-6);
        assert_eq!(hits[1].id, "xy");
        assert!((hits[1].score - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-5);
        assert_eq!(hits[2].id, "y");
        assert!(hits[2].score.abs() < 1e-6);
        assert_eq!(hits[2].meta.as_deref(), Some("m"));

        // top_k is capped at 20.
        for i in 0..30 {
            idx.upsert(&format!("e{i}"), "e", &[1.0, 0.0], None)
                .expect("entry");
        }
        assert_eq!(idx.search(&[1.0, 0.0], 100).len(), MAX_TOP_K);
        assert!(idx.search(&[1.0, 0.0], 0).is_empty());
    }

    #[test]
    fn search_skips_dimension_mismatch_and_bad_queries() {
        let (_dir, mut idx) = index(2);
        idx.upsert("a", "a", &[1.0, 0.0], None).expect("a");
        assert!(idx.search(&[1.0, 0.0, 0.0], 5).is_empty());
        assert!(idx.search(&[1.0], 5).is_empty());
        assert!(idx.search(&[f32::NAN, 0.0], 5).is_empty());
        assert!(idx.search(&[], 5).is_empty());
    }

    #[test]
    fn upsert_validates_dims_text_and_vector() {
        let (_dir, mut idx) = index(2);
        assert!(matches!(
            idx.upsert("a", "ok", &[1.0], None),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            idx.upsert("a", "ok", &[1.0, f32::NAN], None),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            idx.upsert("a", "ok", &[1.0, f32::INFINITY], None),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            idx.upsert("", "ok", &[1.0, 0.0], None),
            Err(StoreError::InvalidInput(_))
        ));
        let long = "é".repeat(MAX_TEXT_BYTES);
        assert!(long.len() > MAX_TEXT_BYTES);
        assert!(matches!(
            idx.upsert("a", &long, &[1.0, 0.0], None),
            Err(StoreError::InvalidInput(_))
        ));
        assert_eq!(idx.len(), 0);

        let exact = "a".repeat(MAX_TEXT_BYTES);
        idx.upsert("a", &exact, &[1.0, 0.0], None).expect("exact");
        assert_eq!(idx.len(), 1);
    }

    #[test]
    fn enforces_max_entries_but_allows_replacement() {
        let (_dir, mut idx) = index(1);
        idx.max_entries = 2;
        idx.upsert("a", "a", &[1.0], None).expect("a");
        idx.upsert("b", "b", &[2.0], None).expect("b");
        assert!(matches!(
            idx.upsert("c", "c", &[3.0], None),
            Err(StoreError::InvalidInput(_))
        ));
        assert_eq!(idx.len(), 2);
        // Replacing an existing id does not exceed the cap.
        idx.upsert("a", "a2", &[4.0], None).expect("replace");
        assert_eq!(idx.len(), 2);
        let hits = idx.search(&[4.0], 5);
        assert_eq!(hits[0].id, "a");
        assert_eq!(hits[0].text, "a2");
    }

    #[test]
    fn remove_and_len() {
        let (_dir, mut idx) = index(1);
        idx.upsert("a", "a", &[1.0], None).expect("a");
        idx.upsert("b", "b", &[1.0], None).expect("b");
        assert!(idx.remove("a"));
        assert!(!idx.remove("a"));
        assert_eq!(idx.len(), 1);
        assert!(!idx.is_empty());
        assert_eq!(idx.search(&[1.0], 5)[0].id, "b");
    }

    #[test]
    fn persistence_round_trip_preserves_entries_and_metadata() {
        let (_dir, mut idx) = index(3);
        idx.upsert("a", "alpha", &[1.0, 0.0, 0.0], None).expect("a");
        idx.upsert(
            "b",
            "beta",
            &[0.0, 1.0, 0.0],
            Some("{\"source\":\"test\"}".to_owned()),
        )
        .expect("b");
        idx.save().expect("save");

        let loaded = SemanticIndex::load(&idx.path).expect("load");
        assert_eq!(loaded.dims, 3);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.max_entries, DEFAULT_MAX_ENTRIES);
        let hits = loaded.search(&[0.0, 1.0, 0.0], 5);
        assert_eq!(hits[0].id, "b");
        assert_eq!(hits[0].text, "beta");
        assert_eq!(hits[0].meta.as_deref(), Some("{\"source\":\"test\"}"));
        assert_eq!(hits[1].id, "a");
    }

    #[cfg(unix)]
    #[test]
    fn save_writes_0600_file() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, mut idx) = index(1);
        idx.upsert("a", "a", &[1.0], None).expect("a");
        idx.save().expect("save");
        let mode = fs::metadata(&idx.path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn empty_index_round_trips() {
        let (_dir, idx) = index(4);
        idx.save().expect("save");
        let loaded = SemanticIndex::load(&idx.path).expect("load");
        assert_eq!(loaded.dims, 4);
        assert!(loaded.is_empty());
        assert_eq!(loaded.len(), 0);
    }

    #[test]
    fn load_rejects_oversized_and_malformed_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let big = dir.path().join("big.json");
        let file = fs::File::create(&big).expect("create");
        file.set_len(MAX_LOAD_BYTES as u64 + 1).expect("sparse");
        drop(file);
        assert!(matches!(
            SemanticIndex::load(&big),
            Err(StoreError::InvalidInput(_))
        ));

        let bad = dir.path().join("bad.json");
        fs::write(&bad, b"not json").expect("write");
        assert!(SemanticIndex::load(&bad).is_err());

        let wrong_dims = dir.path().join("dims.json");
        fs::write(
            &wrong_dims,
            br#"{"version":1,"dims":2,"entries":[{"id":"a","text":"a","vector":[1.0],"meta":null}]}"#,
        )
        .expect("write");
        assert!(SemanticIndex::load(&wrong_dims).is_err());

        let dup_id = dir.path().join("dup.json");
        fs::write(
            &dup_id,
            br#"{"version":1,"dims":1,"entries":[{"id":"a","text":"a","vector":[1.0],"meta":null},{"id":"a","text":"b","vector":[1.0],"meta":null}]}"#,
        )
        .expect("write");
        assert!(SemanticIndex::load(&dup_id).is_err());
    }

    #[test]
    fn load_rejects_non_finite_vectors_in_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nan.json");
        // serde_json rejects NaN literals, so the parse itself fails.
        fs::write(
            &path,
            br#"{"version":1,"dims":1,"entries":[{"id":"a","text":"a","vector":[NaN],"meta":null}]}"#,
        )
        .expect("write");
        assert!(SemanticIndex::load(&path).is_err());
    }
}
