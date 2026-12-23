//! Debounced background re-indexing for semantic memory.
//!
//! A completed turn schedules a refresh. The first trigger starts a debounce
//! window (default 60 s); triggers arriving inside the window are coalesced
//! through a bounded (capacity 1) channel into a single re-index on one worker
//! thread. The reply path only pushes a non-blocking signal, so it never waits
//! on embeddings or disk I/O. Failures are logged at debug level without
//! secrets.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::paths::RuntimePaths;
use crate::semantic_cli::{build_embedder, index_with_embedder, Embedder};

/// Default debounce window used to coalesce bursts of turn completions.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_secs(60);
/// Bounded queue capacity for refresh signals.
pub const QUEUE_CAPACITY: usize = 1;

/// Work performed by the background worker (testable with fakes).
pub trait RefreshBackend: Send + Sync {
    fn reindex(&self) -> Result<(), String>;
}

/// Backend that re-indexes memories and session summaries through an injectable
/// [`Embedder`].
pub struct EmbedderRefreshBackend {
    config: Config,
    paths: RuntimePaths,
    embedder: Arc<dyn Embedder>,
}

impl EmbedderRefreshBackend {
    pub fn new(config: Config, paths: RuntimePaths, embedder: Arc<dyn Embedder>) -> Self {
        Self {
            config,
            paths,
            embedder,
        }
    }
}

impl RefreshBackend for EmbedderRefreshBackend {
    fn reindex(&self) -> Result<(), String> {
        index_with_embedder(&self.config, &self.paths, &*self.embedder).map(|_| ())
    }
}

struct WorkerState {
    runs: AtomicUsize,
}

/// Shared handle to the single debounced refresh worker.
pub struct SemanticRefresher {
    tx: SyncSender<()>,
    state: Arc<WorkerState>,
    debounce: Duration,
}

impl SemanticRefresher {
    /// Build a refresher around a backend and debounce window.
    pub fn new(backend: Arc<dyn RefreshBackend>, debounce: Duration) -> Self {
        let (tx, rx) = sync_channel::<()>(QUEUE_CAPACITY);
        let state = Arc::new(WorkerState {
            runs: AtomicUsize::new(0),
        });
        let worker_state = state.clone();
        let _ = thread::Builder::new()
            .name("pico-semantic-refresh".to_string())
            .spawn(move || {
                while rx.recv().is_ok() {
                    let deadline = Instant::now() + debounce;
                    let mut disconnected = false;
                    loop {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        match rx.recv_timeout(deadline - now) {
                            Ok(()) => continue,
                            Err(RecvTimeoutError::Timeout) => break,
                            Err(RecvTimeoutError::Disconnected) => {
                                disconnected = true;
                                break;
                            }
                        }
                    }
                    // Drop any signals queued while the debounce window was open.
                    while rx.try_recv().is_ok() {}
                    worker_state.runs.fetch_add(1, Ordering::SeqCst);
                    if let Err(error) = backend.reindex() {
                        debug_log(&format!("semantic auto-refresh failed: {error}"));
                    }
                    if disconnected {
                        break;
                    }
                }
            });
        Self {
            tx,
            state,
            debounce,
        }
    }

    /// Build a refresher from config using the wire embedder. Returns `None`
    /// when semantic memory is disabled or `auto_refresh = false`.
    pub fn from_config(config: &Config, paths: &RuntimePaths) -> Option<Self> {
        if !config.memory.semantic.enabled || !config.memory.semantic.auto_refresh {
            return None;
        }
        let embedder = match build_embedder(config) {
            Ok(embedder) => Arc::new(embedder) as Arc<dyn Embedder>,
            Err(error) => {
                debug_log(&format!("semantic auto-refresh disabled: {error}"));
                return None;
            }
        };
        let backend = EmbedderRefreshBackend::new(config.clone(), paths.clone(), embedder);
        Some(Self::new(Arc::new(backend), DEFAULT_DEBOUNCE))
    }

    /// Build a refresher with an injected embedder (used by tests).
    pub fn with_embedder(
        config: Config,
        paths: RuntimePaths,
        embedder: Arc<dyn Embedder>,
        debounce: Duration,
    ) -> Self {
        let backend = EmbedderRefreshBackend::new(config, paths, embedder);
        Self::new(Arc::new(backend), debounce)
    }

    /// Schedule a refresh. Non-blocking; bursts coalesce into one worker run.
    pub fn schedule(&self) {
        let _ = self.tx.try_send(());
    }

    /// Number of refresh runs started by the worker.
    pub fn runs(&self) -> usize {
        self.state.runs.load(Ordering::SeqCst)
    }

    /// Debounce window this refresher was built with.
    pub fn debounce(&self) -> Duration {
        self.debounce
    }
}

fn debug_log(message: &str) {
    let enabled = crate::env_compat::var("RUST_LOG")
        .map(|value| value.to_ascii_lowercase().contains("debug"))
        .unwrap_or(false)
        || crate::env_compat::var("PICO_LOG")
            .map(|value| value.to_ascii_lowercase().contains("debug"))
            .unwrap_or(false);
    if enabled {
        eprintln!("debug: {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::RuntimePaths;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    struct FakeBackend {
        calls: Arc<AtomicUsize>,
        fail: bool,
    }

    impl RefreshBackend for FakeBackend {
        fn reindex(&self) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err("fake failure".to_string())
            } else {
                Ok(())
            }
        }
    }

    struct FakeEmbedder {
        calls: Arc<AtomicUsize>,
        texts: Mutex<Vec<String>>,
    }

    impl Embedder for FakeEmbedder {
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.texts.lock().unwrap().extend(texts.iter().cloned());
            Ok(texts.iter().map(|_| vec![0.1f32, 0.2f32]).collect())
        }
    }

    /// `runs` is bumped just before `backend.reindex()` runs, so tests that
    /// assert embedder calls must wait on the calls themselves.
    fn wait_for_calls(calls: &AtomicUsize, expected: usize) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if calls.load(Ordering::SeqCst) >= expected {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn wait_for_runs(refresher: &SemanticRefresher, expected: usize) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if refresher.runs() >= expected {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn config_enabled(root: &std::path::Path, auto_refresh: bool) -> Config {
        let key = root.join("embed-key");
        std::fs::write(&key, "test-key\n").unwrap();
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "{}"
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
[memory.semantic]
enabled = true
base_url = "https://embed.internalhost.net/v1"
model = "embed"
key_file = "{}"
auto_refresh = {}
"#,
            root.join("data").display(),
            root.join("work").display(),
            root.join("missing-provider-key").display(),
            root.join("missing-token").display(),
            key.display(),
            auto_refresh
        );
        Config::parse_str(&text).unwrap()
    }

    fn seed_memory(paths: &RuntimePaths) {
        std::fs::create_dir_all(&paths.memory_dir).unwrap();
        std::fs::write(
            &paths.memory_md,
            "# Memory\n\nrust refresh test paragraph\n",
        )
        .unwrap();
    }

    #[test]
    fn turn_schedule_invokes_embedder_once() {
        let tmp = tempfile::tempdir().unwrap();
        let config = config_enabled(tmp.path(), true);
        let paths = RuntimePaths::from_config(&config);
        seed_memory(&paths);
        let calls = Arc::new(AtomicUsize::new(0));
        let embedder = Arc::new(FakeEmbedder {
            calls: calls.clone(),
            texts: Mutex::new(Vec::new()),
        });
        let refresher =
            SemanticRefresher::with_embedder(config, paths, embedder, Duration::from_millis(30));
        refresher.schedule();
        assert!(wait_for_runs(&refresher, 1));
        assert!(wait_for_calls(&calls, 1));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn burst_of_schedules_is_coalesced_to_one_run() {
        let tmp = tempfile::tempdir().unwrap();
        let config = config_enabled(tmp.path(), true);
        let paths = RuntimePaths::from_config(&config);
        seed_memory(&paths);
        let calls = Arc::new(AtomicUsize::new(0));
        let embedder = Arc::new(FakeEmbedder {
            calls: calls.clone(),
            texts: Mutex::new(Vec::new()),
        });
        let refresher =
            SemanticRefresher::with_embedder(config, paths, embedder, Duration::from_millis(50));
        for _ in 0..8 {
            refresher.schedule();
        }
        assert!(wait_for_runs(&refresher, 1));
        thread::sleep(Duration::from_millis(80));
        assert_eq!(refresher.runs(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn disabled_or_auto_refresh_off_returns_no_refresher() {
        let tmp = tempfile::tempdir().unwrap();
        let config = config_enabled(tmp.path(), false);
        let paths = RuntimePaths::from_config(&config);
        assert!(SemanticRefresher::from_config(&config, &paths).is_none());

        let config = config_enabled(tmp.path(), true);
        let mut disabled = config.clone();
        disabled.memory.semantic.enabled = false;
        assert!(SemanticRefresher::from_config(&disabled, &paths).is_none());
        assert!(config.memory.semantic.auto_refresh);
        assert!(SemanticRefresher::from_config(&config, &paths).is_some());
    }

    #[test]
    fn fake_backend_failure_is_swallowed_and_next_trigger_still_runs() {
        let calls = Arc::new(AtomicUsize::new(0));
        let refresher = SemanticRefresher::new(
            Arc::new(FakeBackend {
                calls: calls.clone(),
                fail: true,
            }),
            Duration::from_millis(20),
        );
        refresher.schedule();
        assert!(wait_for_runs(&refresher, 1));
        refresher.schedule();
        assert!(wait_for_runs(&refresher, 2));
        assert!(wait_for_calls(&calls, 2));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
