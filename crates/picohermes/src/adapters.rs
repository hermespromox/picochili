//! Adapters between `pico-wire`/`pico-store` and the agent/gateway traits.

use std::path::Path;
use std::time::Duration;

use pico_agent::turn::{ModelClient, ModelError, ModelFuture};
use pico_agent::{Completion, StreamEvent, Usage};
use pico_store::{CancelFlag, SearchQuery, Store, StoreConfig};
use pico_tools::{SearchHit, SearchSource};
use pico_wire::openai::{ChatRequest, OpenAiClient, ProviderEvent};
use pico_wire::{HttpClient, HttpError, HttpLimits};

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
