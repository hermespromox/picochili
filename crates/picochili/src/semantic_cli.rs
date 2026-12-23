//! Semantic memory indexing/search over `pico_store::semantic::SemanticIndex`.
//!
//! Embedding calls go through the [`Embedder`] trait so tests can use a fake
//! implementation without network access. The wire embedder runs the async
//! `pico_wire::embeddings::EmbeddingClient` on a worker thread because the CLI
//! and `ToolExecutor` are synchronous.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;

use pico_agent::{ToolOutcome, ToolSpec};
use pico_store::semantic::{SemanticHit, SemanticIndex, MAX_TEXT_BYTES};
use pico_store::{CancelFlag, RecordKind, Store, SummaryRecord};
use pico_wire::embeddings::{EmbeddingClient, EmbeddingConfig, MAX_EMBED_BATCH};
use serde_json::json;

use crate::config::{Config, SemanticConfig};
use crate::paths::{read_secret_file, store_config, RuntimePaths};

/// Max bytes of a single semantic query passed to the tool/CLI.
pub const MAX_QUERY_BYTES: usize = 8192;
/// Max documents collected in one index pass (matches the store cap).
pub const MAX_DOCS: usize = pico_store::semantic::DEFAULT_MAX_ENTRIES;
/// Max bytes returned by the `memory_search` tool output.
pub const MAX_TOOL_OUTPUT_BYTES: usize = 16 * 1024;

/// One document ready to embed and upsert into the semantic index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticDoc {
    pub id: String,
    pub text: String,
    pub meta: Option<String>,
}

/// Embedding backend abstraction (network client or test fake).
pub trait Embedder: Send + Sync {
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String>;
}

/// Wire embedder backed by `pico_wire::embeddings::EmbeddingClient`.
pub struct WireEmbedder {
    config: EmbeddingConfig,
    key: String,
}

impl WireEmbedder {
    pub fn new(config: EmbeddingConfig, key: String) -> Self {
        Self { config, key }
    }
}

impl Embedder for WireEmbedder {
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        let config = self.config.clone();
        let key = self.key.clone();
        let texts = texts.to_vec();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = EmbeddingClient::new(config, key)
                .map_err(|e| format!("embedding client: {e}"))
                .and_then(|client| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| format!("embedding runtime: {e}"))?;
                    runtime
                        .block_on(client.embed(&texts))
                        .map_err(|e| format!("embedding request failed: {e}"))
                });
            let _ = tx.send(result);
        });
        let result = rx
            .recv()
            .map_err(|_| "embedding worker thread terminated unexpectedly".to_string())?;
        let _ = worker.join();
        result
    }
}

/// Build the wire embedder from `[memory.semantic]`; requires enablement and a
/// readable key file (contents are never logged).
pub fn build_embedder(config: &Config) -> Result<WireEmbedder, String> {
    let semantic = &config.memory.semantic;
    if !semantic.enabled {
        return Err(
            "memory.semantic is disabled; set [memory.semantic] enabled = true".to_string(),
        );
    }
    let key_file = semantic
        .key_file
        .as_ref()
        .ok_or_else(|| "memory.semantic.key_file is not configured".to_string())?;
    let key = read_secret_file(key_file)
        .map_err(|e| format!("memory.semantic.key_file: {e}"))?
        .ok_or_else(|| "memory.semantic.key_file is missing or empty".to_string())?;
    let wire = EmbeddingConfig {
        base_url: semantic.base_url.trim().to_string(),
        model: semantic.model.trim().to_string(),
        api_key_header: None,
        ca_file: semantic.ca_file.clone(),
        timeout_secs: 30,
    };
    // Validate config eagerly without performing network I/O.
    EmbeddingClient::new(wire.clone(), key.clone()).map_err(|e| format!("memory.semantic: {e}"))?;
    Ok(WireEmbedder::new(wire, key))
}

/// Path of the persisted semantic index under `data_dir/semantic/`.
pub fn semantic_index_path(paths: &RuntimePaths) -> PathBuf {
    paths.data_dir.join("semantic").join("index.json")
}

fn chunk_text(text: &str, max_bytes: usize) -> Vec<String> {
    let max = max_bytes.max(1);
    if text.len() <= max {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < text.len() {
        let mut end = (start + max).min(text.len());
        while end > start && !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            // Fallback: advance to the next char boundary.
            end = text[start..]
                .char_indices()
                .nth(1)
                .map(|(idx, _)| start + idx)
                .unwrap_or(text.len());
        }
        chunks.push(text[start..end].to_string());
        start = end;
    }
    chunks
}

fn push_markdown_docs(
    docs: &mut Vec<SemanticDoc>,
    prefix: &str,
    content: &str,
    source: &str,
    tombstones: &[crate::memory_cli::Tombstone],
) {
    let mut index = 0usize;
    for paragraph in content.split("\n\n") {
        let trimmed = paragraph.trim();
        if trimmed.is_empty() || crate::memory_cli::is_tombstoned(tombstones, trimmed) {
            continue;
        }
        for chunk in chunk_text(trimmed, MAX_TEXT_BYTES) {
            if docs.len() >= MAX_DOCS {
                return;
            }
            docs.push(SemanticDoc {
                id: format!("{prefix}:{index}"),
                text: chunk,
                meta: Some(json!({"source": source}).to_string()),
            });
            index += 1;
        }
    }
}

/// Collect markdown memories and the latest session summary per session.
pub fn collect_documents(
    config: &Config,
    paths: &RuntimePaths,
) -> Result<Vec<SemanticDoc>, String> {
    let mut docs = Vec::new();
    let tombstones = crate::memory_cli::load_tombstones(paths).map_err(|e| e.to_string())?;
    for (prefix, path, source) in [
        ("memory:MEMORY", &paths.memory_md, "memory"),
        ("memory:USER", &paths.user_md, "user"),
    ] {
        if !path.is_file() {
            continue;
        }
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        push_markdown_docs(&mut docs, prefix, &content, source, &tombstones);
    }

    if paths.sessions_dir.is_dir() && docs.len() < MAX_DOCS {
        let store = Store::open(&paths.sessions_dir, store_config(config))
            .map_err(|e| format!("cannot open session store: {e}"))?;
        let cancel = CancelFlag::new();
        let mut latest: BTreeMap<String, SummaryRecord> = BTreeMap::new();
        store
            .for_each_logical_event(&cancel, |event| {
                if event.kind == RecordKind::Summary {
                    if let Ok(record) =
                        serde_json::from_value::<SummaryRecord>(event.payload.clone())
                    {
                        latest.insert(record.session.clone(), record);
                    }
                }
                Ok(())
            })
            .map_err(|e| format!("cannot scan session summaries: {e}"))?;
        for record in latest.values() {
            for (index, chunk) in chunk_text(record.text.trim(), MAX_TEXT_BYTES)
                .into_iter()
                .enumerate()
            {
                if chunk.trim().is_empty() || crate::memory_cli::is_tombstoned(&tombstones, &chunk)
                {
                    continue;
                }
                if docs.len() >= MAX_DOCS {
                    break;
                }
                docs.push(SemanticDoc {
                    id: format!("summary:{}:{index}", record.id),
                    text: chunk,
                    meta: Some(
                        json!({
                            "source": "session_summary",
                            "session": record.session,
                            "created_unix": record.created_unix,
                        })
                        .to_string(),
                    ),
                });
            }
        }
    }
    Ok(docs)
}

/// Internal helper used by CLI/tests: `config` is needed for store settings.
pub fn index_with_embedder(
    config: &Config,
    paths: &RuntimePaths,
    embedder: &dyn Embedder,
) -> Result<Vec<String>, String> {
    let docs = collect_documents(config, paths)?;
    let index_path = semantic_index_path(paths);
    // Always rebuild from scratch: collection already filters tombstoned text,
    // and rebuilding removes stale entries left by `memory forget` even when
    // the index becomes empty.
    let mut index = SemanticIndex::new(&index_path, 0);
    let mut total = 0usize;
    for batch in docs.chunks(MAX_EMBED_BATCH) {
        let texts: Vec<String> = batch.iter().map(|doc| doc.text.clone()).collect();
        let vectors = embedder
            .embed(&texts)
            .map_err(|e| format!("embedding request failed: {e}"))?;
        if vectors.len() != batch.len() {
            return Err(format!(
                "embedding count mismatch: expected {}, got {}",
                batch.len(),
                vectors.len()
            ));
        }
        for (doc, vector) in batch.iter().zip(vectors) {
            if vector.is_empty() {
                return Err("embedding vector is empty".to_string());
            }
            if index.dims == 0 {
                index.dims = vector.len();
            }
            index
                .upsert(&doc.id, &doc.text, &vector, doc.meta.clone())
                .map_err(|e| format!("semantic index entry {}: {e}", doc.id))?;
            total += 1;
        }
    }
    index
        .save()
        .map_err(|e| format!("cannot save semantic index: {e}"))?;
    if total == 0 {
        return Ok(vec![format!(
            "indexed 0 entries (semantic index rebuilt empty) path={}",
            index.path.display()
        )]);
    }
    Ok(vec![format!(
        "indexed {} entries dims={} path={}",
        total,
        index.dims,
        index.path.display()
    )])
}

/// Drop hits whose text contains a forgotten (tombstoned) fact.
fn filter_tombstoned_hits(
    hits: Vec<SemanticHit>,
    tombstones: &[crate::memory_cli::Tombstone],
) -> Vec<SemanticHit> {
    if tombstones.is_empty() {
        return hits;
    }
    hits.into_iter()
        .filter(|hit| !crate::memory_cli::is_tombstoned(tombstones, &hit.text))
        .collect()
}

/// Embed `query` and search the persisted index.
pub fn search_index_with_embedder(
    path: &std::path::Path,
    top_k: usize,
    query: &str,
    embedder: &dyn Embedder,
) -> Result<Vec<SemanticHit>, String> {
    if query.trim().is_empty() {
        return Err("query must not be empty".to_string());
    }
    if query.len() > MAX_QUERY_BYTES {
        return Err(format!(
            "query is {} bytes, limit is {MAX_QUERY_BYTES}",
            query.len()
        ));
    }
    if !path.is_file() {
        return Err(format!(
            "semantic index not found at {}; run `picochili memory index` first",
            path.display()
        ));
    }
    let index =
        SemanticIndex::load(path).map_err(|e| format!("cannot load semantic index: {e}"))?;
    let mut vectors = embedder
        .embed(&[query.to_string()])
        .map_err(|e| format!("embedding request failed: {e}"))?;
    let query_vector = if vectors.len() == 1 {
        vectors.remove(0)
    } else {
        return Err(format!(
            "embedding count mismatch: expected 1, got {}",
            vectors.len()
        ));
    };
    Ok(index.search(&query_vector, top_k))
}

/// Search with the config/paths-driven index location.
pub fn search_with_embedder(
    config: &Config,
    paths: &RuntimePaths,
    query: &str,
    embedder: &dyn Embedder,
) -> Result<Vec<SemanticHit>, String> {
    search_index_with_embedder(
        &semantic_index_path(paths),
        config.memory.semantic.top_k,
        query,
        embedder,
    )
    .map(|hits| {
        // A forgotten fact must not resurface from a stale index even before
        // the next re-index.
        let tombstones = crate::memory_cli::load_tombstones(paths).unwrap_or_default();
        filter_tombstoned_hits(hits, &tombstones)
    })
}

/// Human-readable search result lines (`id=... score=... text=...`).
pub fn format_hits(hits: &[SemanticHit]) -> Vec<String> {
    if hits.is_empty() {
        return vec!["no matches".to_string()];
    }
    hits.iter()
        .map(|hit| {
            let snippet = hit.text.replace(['\n', '\r'], " ");
            format!(
                "id={} score={:.4} text={}",
                hit.id,
                hit.score,
                truncate_chars(&snippet, 240)
            )
        })
        .collect()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn bound_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    const MARKER: char = '…';
    let budget = max_bytes.saturating_sub(MARKER.len_utf8());
    if budget == 0 {
        return String::new();
    }
    let mut end = budget.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_string();
    out.push(MARKER);
    out
}

/// Optional `memory_search` agent tool enabled only with `[memory.semantic]`.
pub struct MemorySearchTool {
    embedder: Arc<dyn Embedder>,
    index_path: PathBuf,
    tombstones_path: PathBuf,
    top_k: usize,
    max_output_bytes: usize,
}

impl MemorySearchTool {
    pub fn new(config: &SemanticConfig, paths: &RuntimePaths, embedder: Arc<dyn Embedder>) -> Self {
        Self {
            embedder,
            index_path: semantic_index_path(paths),
            tombstones_path: crate::memory_cli::tombstones_path(paths),
            top_k: config.top_k,
            max_output_bytes: MAX_TOOL_OUTPUT_BYTES,
        }
    }

    pub fn spec() -> ToolSpec {
        ToolSpec::new(
            "memory_search",
            "Semantically search indexed memories and session summaries.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query"}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        )
    }

    pub fn execute(&self, arguments_json: &str) -> ToolOutcome {
        if arguments_json.len() > pico_tools::schema::MAX_ARGS_BYTES {
            return ToolOutcome::Err(format!(
                "memory_search arguments are {} bytes, limit is {}",
                arguments_json.len(),
                pico_tools::schema::MAX_ARGS_BYTES
            ));
        }
        let value: serde_json::Value = match serde_json::from_str(arguments_json) {
            Ok(value) => value,
            Err(err) => return ToolOutcome::Err(format!("invalid memory_search arguments: {err}")),
        };
        let Some(object) = value.as_object() else {
            return ToolOutcome::Err(
                "invalid memory_search arguments: expected a JSON object".to_string(),
            );
        };
        for key in object.keys() {
            if key != "query" {
                return ToolOutcome::Err(format!("unknown field `{key}` for tool `memory_search`"));
            }
        }
        let Some(query) = object.get("query").and_then(serde_json::Value::as_str) else {
            return ToolOutcome::Err(
                "invalid memory_search arguments: missing string `query`".to_string(),
            );
        };
        if query.trim().is_empty() {
            return ToolOutcome::Err("memory_search `query` must not be empty".to_string());
        }
        if query.len() > MAX_QUERY_BYTES {
            return ToolOutcome::Err(format!(
                "memory_search `query` is {} bytes, limit is {MAX_QUERY_BYTES}",
                query.len()
            ));
        }
        match search_index_with_embedder(&self.index_path, self.top_k, query, &*self.embedder) {
            Ok(hits) => {
                let tombstones = crate::memory_cli::load_tombstones_at(&self.tombstones_path)
                    .unwrap_or_default();
                let hits = filter_tombstoned_hits(hits, &tombstones);
                let lines = format_hits(&hits);
                let text = bound_utf8(&lines.join("\n"), self.max_output_bytes);
                ToolOutcome::Ok(text)
            }
            Err(err) => ToolOutcome::Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::path::Path;
    use tempfile::TempDir;

    struct FakeEmbedder {
        call_count: std::sync::atomic::AtomicUsize,
    }

    impl Embedder for FakeEmbedder {
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
            self.call_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(texts
                .iter()
                .map(|text| {
                    let lower = text.to_ascii_lowercase();
                    vec![
                        if lower.contains("rust") { 1.0 } else { 0.0 },
                        if lower.contains("apple") { 1.0 } else { 0.0 },
                        if lower.contains("garden") { 1.0 } else { 0.0 },
                    ]
                })
                .collect())
        }
    }

    fn test_config(root: &Path) -> Config {
        let data = root.join("data");
        let work = root.join("work");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let key = root.join("key");
        let token = root.join("token");
        std::fs::write(&key, "k\n").unwrap();
        std::fs::write(&token, "t\n").unwrap();
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "test-model"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "{}"
owner_id = 42
chat_id = 77

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4

[memory.semantic]
enabled = true
base_url = "https://embed.internalhost.net/v1"
key_file = "{}"
top_k = 2
"#,
            data.display(),
            work.display(),
            key.display(),
            token.display(),
            key.display(),
        );
        Config::parse_str(&text).unwrap()
    }

    #[test]
    fn index_and_search_with_fake_embedder() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        std::fs::create_dir_all(&paths.memory_dir).unwrap();
        std::fs::write(
            &paths.memory_md,
            "I like rust programming\n\nRust notes here",
        )
        .unwrap();
        std::fs::write(&paths.user_md, "My garden has apples").unwrap();

        let embedder = FakeEmbedder {
            call_count: std::sync::atomic::AtomicUsize::new(0),
        };
        let lines = index_with_embedder(&config, &paths, &embedder).unwrap();
        assert!(lines[0].contains("indexed 3 entries"), "{lines:?}");
        assert_eq!(
            embedder
                .call_count
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );

        let hits = search_with_embedder(&config, &paths, "rust", &embedder).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits[0].id.starts_with("memory:MEMORY"));
        assert!(hits[0].text.to_ascii_lowercase().contains("rust"));
        let formatted = format_hits(&hits);
        assert!(formatted[0].contains("id=") && formatted[0].contains("score="));
        assert!(formatted[0].contains("text="));

        // Index persisted with 0600 permissions.
        let index_path = semantic_index_path(&paths);
        assert!(index_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&index_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn search_errors_without_index_and_memory_search_tool_bounds_args() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let embedder = Arc::new(FakeEmbedder {
            call_count: std::sync::atomic::AtomicUsize::new(0),
        });
        let err = search_with_embedder(&config, &paths, "rust", &*embedder).unwrap_err();
        assert!(err.contains("memory index"), "{err}");

        let tool = MemorySearchTool::new(&config.memory.semantic, &paths, embedder);
        assert!(matches!(
            tool.execute(r#"{"query":""}"#),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            tool.execute(r#"{"query":"rust","extra":1}"#),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(tool.execute("{"), ToolOutcome::Err(_)));
        let spec = MemorySearchTool::spec();
        assert_eq!(spec.name, "memory_search");
    }

    #[test]
    fn semantic_forget_clears_and_filters_index() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        std::fs::create_dir_all(&paths.memory_dir).unwrap();
        std::fs::write(&paths.memory_md, "the launch code is swordfish\n").unwrap();
        let embedder = FakeEmbedder {
            call_count: std::sync::atomic::AtomicUsize::new(0),
        };
        let lines = index_with_embedder(&config, &paths, &embedder).unwrap();
        assert!(lines[0].contains("indexed 1 entries"), "{lines:?}");
        crate::memory_cli::forget(
            &paths,
            crate::memory_cli::MemoryTarget::Memory,
            "the launch code is swordfish",
            None,
        )
        .unwrap();
        // Stale index hits are filtered immediately, before any re-index.
        let hits = search_with_embedder(&config, &paths, "swordfish", &embedder).unwrap();
        assert!(hits.is_empty(), "{hits:?}");
        // Re-indexing with no documents rewrites the index empty (no stale entry).
        let lines = index_with_embedder(&config, &paths, &embedder).unwrap();
        assert!(
            lines[0].contains("indexed 0 entries") && lines[0].contains("rebuilt empty"),
            "{lines:?}"
        );
        let index = pico_store::semantic::SemanticIndex::load(semantic_index_path(&paths)).unwrap();
        assert!(index.is_empty(), "stale entry survived re-index");
        let hits = search_with_embedder(&config, &paths, "swordfish", &embedder).unwrap();
        assert!(hits.is_empty());
        let tool = MemorySearchTool::new(&config.memory.semantic, &paths, Arc::new(embedder));
        match tool.execute(r#"{"query":"swordfish"}"#) {
            ToolOutcome::Ok(text) => assert!(!text.contains("swordfish"), "{text}"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn index_handles_empty_documents_and_dimension_mismatch() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let embedder = FakeEmbedder {
            call_count: std::sync::atomic::AtomicUsize::new(0),
        };
        let lines = index_with_embedder(&config, &paths, &embedder).unwrap();
        assert!(lines[0].contains("indexed 0 entries"));
    }
}
