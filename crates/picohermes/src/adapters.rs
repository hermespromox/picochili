//! Adapters between `pico-wire`/`pico-store` and the agent/gateway traits.

use std::path::{Path, PathBuf};
use std::time::Duration;

use pico_agent::turn::{ModelClient, ModelError, ModelFuture};
use pico_agent::{Completion, StreamEvent, Usage};
use pico_gateway::chat::{ChatApi, ChatBatch, ChatMessage, ChatState};
use pico_gateway::BoxFuture;
use pico_store::{CancelFlag, SearchQuery, Store, StoreConfig};
use pico_tools::{SearchHit, SearchSource};
use pico_wire::anthropic::AnthropicClient;
use pico_wire::discord::DiscordClient;
use pico_wire::gemini::GeminiClient;
use pico_wire::matrix::MatrixClient;
use pico_wire::mattermost::MattermostClient;
use pico_wire::openai::{ChatRequest, OpenAiClient, ProviderEvent};
use pico_wire::slack::SlackClient;
use pico_wire::{HttpClient, HttpError, HttpLimits};
use serde::{Deserialize, Serialize};

use crate::config::{normalize_provider_kind, ChannelConfig, ProviderConfig};

/// Build a bounded HTTP client, optionally trusting one extra PEM root.
pub fn http_client_with_ca(ca_file: Option<&Path>) -> Result<HttpClient, String> {
    let extra = match ca_file {
        Some(path) => Some(
            std::fs::read(path)
                .map_err(|e| format!("cannot read CA file {}: {e}", path.display()))?,
        ),
        None => None,
    };
    HttpClient::new(HttpLimits::default(), extra).map_err(|e| e.to_string())
}

/// `pico-agent` model client backed by the streaming OpenAI-compatible wire
/// adapter. Only the transport mapping lives here; retries and budgets stay in
/// `pico_agent::run_turn`.
pub struct OpenAiModelClient {
    client: OpenAiClient,
    model: String,
    max_tokens: Option<u32>,
    max_text_bytes: usize,
}

impl OpenAiModelClient {
    pub fn new(client: OpenAiClient, model: String, max_tokens: Option<u32>) -> Self {
        Self {
            client,
            model,
            max_tokens,
            max_text_bytes: pico_agent::stream::MAX_ASSEMBLED_TEXT_BYTES,
        }
    }
}

fn map_http_error(error: HttpError) -> ModelError {
    match error {
        HttpError::Auth(message) => ModelError::auth(message),
        HttpError::Transient(message) => match pico_gateway::parse_retry_after(&message) {
            Some(secs) => {
                ModelError::transient_with_retry_after(message, Duration::from_secs(secs.min(30)))
            }
            None => ModelError::transient(message),
        },
        HttpError::TooLarge(message) => ModelError::protocol(message),
        HttpError::Protocol(message) => ModelError::protocol(message),
        HttpError::Dns(message) | HttpError::Connect(message) | HttpError::Tls(message) => {
            ModelError::transient(message)
        }
        HttpError::Timeout => ModelError::transient("model request timed out"),
    }
}

fn map_provider_event(event: ProviderEvent) -> StreamEvent {
    match event {
        ProviderEvent::TextDelta(delta) => StreamEvent::TextDelta(delta),
        ProviderEvent::ToolCallDelta {
            index,
            id,
            name,
            arguments_fragment,
        } => StreamEvent::ToolCallDelta {
            index,
            id,
            name,
            arguments_fragment,
        },
        ProviderEvent::Usage {
            input_tokens,
            output_tokens,
        } => StreamEvent::Usage(Usage {
            input_tokens: u64::from(input_tokens),
            output_tokens: u64::from(output_tokens),
        }),
        ProviderEvent::Completion { finish_reason } => {
            StreamEvent::Completion(Completion { finish_reason })
        }
    }
}

impl ModelClient for OpenAiModelClient {
    fn stream_chat<'a>(
        &'a self,
        messages: &'a [serde_json::Value],
        tools: &'a [serde_json::Value],
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            let request = ChatRequest {
                model: self.model.clone(),
                messages: messages.to_vec(),
                tools: tools.to_vec(),
                max_tokens: self.max_tokens,
            };
            let mut buffer = String::new();
            let mut bridge = |event: ProviderEvent| {
                let mapped = map_provider_event(event);
                if let StreamEvent::TextDelta(delta) = &mapped {
                    if buffer.len() + delta.len() <= self.max_text_bytes {
                        buffer.push_str(delta);
                    }
                }
                on_event(mapped);
            };
            self.client
                .stream_chat(request, &mut bridge)
                .await
                .map_err(map_http_error)
        })
    }
}

/// `pico-agent` model client backed by the streaming Anthropic wire adapter.
pub struct AnthropicModelClient {
    client: AnthropicClient,
    model: String,
    max_tokens: Option<u32>,
    max_text_bytes: usize,
}

impl AnthropicModelClient {
    pub fn new(client: AnthropicClient, model: String, max_tokens: Option<u32>) -> Self {
        Self {
            client,
            model,
            max_tokens,
            max_text_bytes: pico_agent::stream::MAX_ASSEMBLED_TEXT_BYTES,
        }
    }
}

impl ModelClient for AnthropicModelClient {
    fn stream_chat<'a>(
        &'a self,
        messages: &'a [serde_json::Value],
        tools: &'a [serde_json::Value],
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            let request = ChatRequest {
                model: self.model.clone(),
                messages: messages.to_vec(),
                tools: tools.to_vec(),
                max_tokens: self.max_tokens,
            };
            let mut buffer = String::new();
            let mut bridge = |event: ProviderEvent| {
                let mapped = map_provider_event(event);
                if let StreamEvent::TextDelta(delta) = &mapped {
                    if buffer.len() + delta.len() <= self.max_text_bytes {
                        buffer.push_str(delta);
                    }
                }
                on_event(mapped);
            };
            self.client
                .stream_chat(request, &mut bridge)
                .await
                .map_err(map_http_error)
        })
    }
}

/// `pico-agent` model client backed by the streaming Gemini wire adapter.
pub struct GeminiModelClient {
    client: GeminiClient,
    model: String,
    max_tokens: Option<u32>,
    max_text_bytes: usize,
}

impl GeminiModelClient {
    pub fn new(client: GeminiClient, model: String, max_tokens: Option<u32>) -> Self {
        Self {
            client,
            model,
            max_tokens,
            max_text_bytes: pico_agent::stream::MAX_ASSEMBLED_TEXT_BYTES,
        }
    }
}

impl ModelClient for GeminiModelClient {
    fn stream_chat<'a>(
        &'a self,
        messages: &'a [serde_json::Value],
        tools: &'a [serde_json::Value],
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            let request = ChatRequest {
                model: self.model.clone(),
                messages: messages.to_vec(),
                tools: tools.to_vec(),
                max_tokens: self.max_tokens,
            };
            let mut buffer = String::new();
            let mut bridge = |event: ProviderEvent| {
                let mapped = map_provider_event(event);
                if let StreamEvent::TextDelta(delta) = &mapped {
                    if buffer.len() + delta.len() <= self.max_text_bytes {
                        buffer.push_str(delta);
                    }
                }
                on_event(mapped);
            };
            self.client
                .stream_chat(request, &mut bridge)
                .await
                .map_err(map_http_error)
        })
    }
}

/// Build the configured provider's model client without reading any secrets.
pub fn build_model_client(
    http: &HttpClient,
    provider: &ProviderConfig,
    key: Option<String>,
) -> Result<Box<dyn ModelClient>, String> {
    let Some(key) = key else {
        return Err(
            "model turns are disabled: provider key file is missing or unreadable".to_string(),
        );
    };
    let base_url = provider.effective_base_url().map_err(|e| e.to_string())?;
    let max_tokens = u32::try_from(provider.reserve_output_tokens).ok();
    let model = provider.model.clone();
    match normalize_provider_kind(&provider.kind).as_str() {
        "openai-compatible" => Ok(Box::new(OpenAiModelClient::new(
            OpenAiClient::new(http.clone(), base_url, key),
            model,
            max_tokens,
        ))),
        "anthropic" => Ok(Box::new(AnthropicModelClient::new(
            AnthropicClient::new(http.clone(), base_url, key),
            model,
            max_tokens,
        ))),
        "gemini" => Ok(Box::new(GeminiModelClient::new(
            GeminiClient::new(http.clone(), base_url, key),
            model,
            max_tokens,
        ))),
        other => Err(format!("unsupported provider.kind `{other}`")),
    }
}

const CHAT_FETCH_LIMIT: usize = 50;

macro_rules! chat_api_adapter {
    ($name:ident, $client:ty) => {
        pub struct $name {
            client: $client,
        }

        impl $name {
            pub fn new(client: $client) -> Self {
                Self { client }
            }
        }

        impl ChatApi for $name {
            fn fetch(&self, cursor: Option<String>) -> BoxFuture<'_, Result<ChatBatch, String>> {
                Box::pin(async move {
                    let (messages, next) = self
                        .client
                        .fetch(cursor.as_deref(), CHAT_FETCH_LIMIT)
                        .await
                        .map_err(|e| e.to_string())?;
                    let next_cursor =
                        next.or_else(|| messages.last().map(|message| message.id.clone()));
                    let messages = messages
                        .into_iter()
                        .map(|message| ChatMessage {
                            id: message.id,
                            sender_id: message.sender_id,
                            chat_id: message.chat_id,
                            text: message.text,
                            edited: message.edited,
                        })
                        .collect();
                    Ok(ChatBatch {
                        messages,
                        next_cursor,
                    })
                })
            }

            fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>> {
                Box::pin(async move {
                    self.client
                        .send(&chat_id, &text)
                        .await
                        .map_err(|e| e.to_string())
                })
            }
        }
    };
}

chat_api_adapter!(SlackChatApi, SlackClient);
chat_api_adapter!(DiscordChatApi, DiscordClient);
chat_api_adapter!(MattermostChatApi, MattermostClient);
chat_api_adapter!(MatrixChatApi, MatrixClient);

/// Build a channel's `ChatApi` transport from its configuration and token.
pub fn build_chat_api(
    channel: &str,
    config: &ChannelConfig,
    token: String,
) -> Result<Box<dyn ChatApi>, String> {
    let http = http_client_with_ca(config.ca_file.as_deref())?;
    let base_url = config
        .effective_base_url(channel)
        .map_err(|e| e.to_string())?;
    match channel {
        "slack" => Ok(Box::new(SlackChatApi::new(
            SlackClient::new(http, base_url, token).with_chat_id(config.chat_id.clone()),
        ))),
        "discord" => Ok(Box::new(DiscordChatApi::new(
            DiscordClient::new(http, base_url, token).with_chat_id(config.chat_id.clone()),
        ))),
        "mattermost" => Ok(Box::new(MattermostChatApi::new(
            MattermostClient::new(http, base_url, token).with_chat_id(config.chat_id.clone()),
        ))),
        "matrix" => Ok(Box::new(MatrixChatApi::new(MatrixClient::new(
            http, base_url, token,
        )))),
        other => Err(format!("unknown channel `{other}`")),
    }
}

/// Maximum number of message ids retained in a channel dedupe state file.
pub const MAX_CHAT_SEEN: usize = 4096;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ChatStateFile {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    seen: Vec<String>,
}

/// Durable per-channel cursor and dedupe state stored as JSON (0600 atomic).
pub struct FileChatState {
    path: PathBuf,
    state: ChatStateFile,
    max_seen: usize,
}

impl FileChatState {
    pub fn open(path: PathBuf) -> Result<Self, String> {
        Self::open_with_cap(path, MAX_CHAT_SEEN)
    }

    pub fn open_with_cap(path: PathBuf, max_seen: usize) -> Result<Self, String> {
        let state = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("invalid channel state {}: {e}", path.display()))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => ChatStateFile::default(),
            Err(err) => {
                return Err(format!(
                    "cannot read channel state {}: {err}",
                    path.display()
                ))
            }
        };
        Ok(Self {
            path,
            state,
            max_seen: max_seen.max(1),
        })
    }

    fn save(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            pico_store::fsutil::ensure_dir_700(parent).map_err(|e| e.to_string())?;
        }
        let bytes = serde_json::to_vec(&self.state).map_err(|e| e.to_string())?;
        pico_store::fsutil::atomic_write(&self.path, &bytes).map_err(|e| e.to_string())
    }

    fn trim_seen(&mut self) {
        if self.state.seen.len() > self.max_seen {
            let excess = self.state.seen.len() - self.max_seen;
            self.state.seen.drain(0..excess);
        }
    }
}

impl ChatState for FileChatState {
    fn has_seen(&self, id: &str) -> BoxFuture<'_, Result<bool, String>> {
        let seen = self.state.seen.iter().any(|entry| entry == id);
        Box::pin(async move { Ok(seen) })
    }

    fn record_seen(&mut self, id: &str) -> BoxFuture<'_, Result<(), String>> {
        let result = {
            if !self.state.seen.iter().any(|entry| entry == id) {
                self.state.seen.push(id.to_string());
                self.trim_seen();
            }
            self.save()
        };
        Box::pin(async move { result })
    }

    fn cursor(&self) -> BoxFuture<'_, Result<Option<String>, String>> {
        let cursor = self.state.cursor.clone();
        Box::pin(async move { Ok(cursor) })
    }

    fn set_cursor(&mut self, cursor: String) -> BoxFuture<'_, Result<(), String>> {
        let result = {
            self.state.cursor = Some(cursor);
            self.save()
        };
        Box::pin(async move { result })
    }
}

/// `session_search` backend backed by the segmented session store.
pub struct StoreSearch {
    root: std::path::PathBuf,
    config: StoreConfig,
}

impl StoreSearch {
    pub fn new(root: impl Into<std::path::PathBuf>, config: StoreConfig) -> Self {
        Self {
            root: root.into(),
            config,
        }
    }
}

impl SearchSource for StoreSearch {
    fn search(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        if query.is_empty() || limit == 0 {
            return Vec::new();
        }
        let Ok(store) = Store::open(&self.root, self.config.clone()) else {
            return Vec::new();
        };
        let mut search = SearchQuery::new(query, limit.min(50));
        search.page_size = limit.clamp(1, 50);
        let cancel = CancelFlag::new();
        let Ok(page) = store.search(&search, &cancel) else {
            return Vec::new();
        };
        page.matches
            .into_iter()
            .take(limit)
            .map(|hit| SearchHit::new(hit.session, hit.snippet).with_turn(hit.turn.to_string()))
            .collect()
    }
}

/// Test helper: build a model client against a locally trusted endpoint.
pub fn openai_client_from_ca(
    base_url: &str,
    api_key: String,
    ca_file: Option<&Path>,
) -> Result<OpenAiClient, String> {
    let http = http_client_with_ca(ca_file)?;
    Ok(OpenAiClient::new(http, base_url.to_string(), api_key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn file_chat_state_round_trips_cursor_and_seen() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("channels").join("discord-state.json");
        let mut state = FileChatState::open(path.clone()).unwrap();
        assert!(!state.has_seen("m1").await.unwrap());
        assert_eq!(state.cursor().await.unwrap(), None);

        state.record_seen("m1").await.unwrap();
        state.record_seen("m2").await.unwrap();
        state.record_seen("m1").await.unwrap();
        state.set_cursor("m2".to_string()).await.unwrap();

        let reopened = FileChatState::open(path).unwrap();
        assert!(reopened.has_seen("m1").await.unwrap());
        assert!(reopened.has_seen("m2").await.unwrap());
        assert!(!reopened.has_seen("m3").await.unwrap());
        assert_eq!(reopened.cursor().await.unwrap().as_deref(), Some("m2"));
    }

    #[tokio::test]
    async fn file_chat_state_caps_seen_keeping_newest() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("state.json");
        let mut state = FileChatState::open_with_cap(path.clone(), 3).unwrap();
        for index in 0..5 {
            state.record_seen(&format!("m{index}")).await.unwrap();
        }
        let reopened = FileChatState::open_with_cap(path, 3).unwrap();
        assert!(!reopened.has_seen("m0").await.unwrap());
        assert!(!reopened.has_seen("m1").await.unwrap());
        assert!(reopened.has_seen("m2").await.unwrap());
        assert!(reopened.has_seen("m3").await.unwrap());
        assert!(reopened.has_seen("m4").await.unwrap());
    }

    #[test]
    fn build_model_client_requires_key_and_expected_kind() {
        let http = http_client_with_ca(None).unwrap();
        let mut provider = ProviderConfig {
            kind: "openai-compatible".to_string(),
            base_url: "https://api.example.invalid/v1".to_string(),
            model: "m".to_string(),
            key_file: PathBuf::from("/nonexistent"),
            context_tokens: 8192,
            reserve_output_tokens: 1024,
            preset: Some("deepseek".to_string()),
            ca_file: None,
        };
        assert!(build_model_client(&http, &provider, None).is_err());
        assert!(build_model_client(&http, &provider, Some("k".to_string())).is_ok());
        provider.kind = "anthropic".to_string();
        provider.preset = None;
        assert!(build_model_client(&http, &provider, Some("k".to_string())).is_ok());
        provider.kind = "gemini".to_string();
        assert!(build_model_client(&http, &provider, Some("k".to_string())).is_ok());
        provider.kind = "unknown".to_string();
        assert!(build_model_client(&http, &provider, Some("k".to_string())).is_err());
    }
}
