//! Adapters between `pico-wire`/`pico-store` and the agent/gateway traits.

use std::path::{Path, PathBuf};
use std::time::Duration;

use pico_agent::turn::{ModelClient, ModelError, ModelFuture};
use pico_agent::{Completion, StreamEvent, Usage};
use pico_gateway::chat::{ChatApi, ChatBatch, ChatMessage, ChatState};
use pico_gateway::webhook_channel::ChatSender;
use pico_gateway::BoxFuture;
use pico_store::{CancelFlag, SearchQuery, Store, StoreConfig};
use pico_tools::{SearchHit, SearchSource};
use pico_wire::anthropic::AnthropicClient;
use pico_wire::attach::UserContent;
use pico_wire::channel::ChannelMessage;
use pico_wire::discord::DiscordClient;
use pico_wire::email::EmailClient;
use pico_wire::gemini::GeminiClient;
use pico_wire::google_chat::GoogleChatClient;
use pico_wire::irc::{IrcClient, IrcError};
use pico_wire::line::LineClient;
use pico_wire::matrix::MatrixClient;
use pico_wire::mattermost::MattermostClient;
use pico_wire::ntfy::NtfyClient;
use pico_wire::openai::{ChatRequest, OpenAiClient, ProviderEvent};
use pico_wire::slack::SlackClient;
use pico_wire::sms::TwilioClient;
use pico_wire::teams::TeamsClient;
use pico_wire::webhook::{WebhookHandler, WebhookRequest};
use pico_wire::whatsapp_cloud::WhatsAppCloudClient;
use pico_wire::{HttpClient, HttpError, HttpLimits};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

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
    user_content: Option<UserContent>,
}

impl OpenAiModelClient {
    pub fn new(client: OpenAiClient, model: String, max_tokens: Option<u32>) -> Self {
        Self {
            client,
            model,
            max_tokens,
            max_text_bytes: pico_agent::stream::MAX_ASSEMBLED_TEXT_BYTES,
            user_content: None,
        }
    }

    pub fn with_user_content(mut self, user_content: Option<UserContent>) -> Self {
        self.user_content = user_content;
        self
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
                user_content: self.user_content.clone(),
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
    user_content: Option<UserContent>,
}

impl AnthropicModelClient {
    pub fn new(client: AnthropicClient, model: String, max_tokens: Option<u32>) -> Self {
        Self {
            client,
            model,
            max_tokens,
            max_text_bytes: pico_agent::stream::MAX_ASSEMBLED_TEXT_BYTES,
            user_content: None,
        }
    }

    pub fn with_user_content(mut self, user_content: Option<UserContent>) -> Self {
        self.user_content = user_content;
        self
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
                user_content: self.user_content.clone(),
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
    user_content: Option<UserContent>,
}

impl GeminiModelClient {
    pub fn new(client: GeminiClient, model: String, max_tokens: Option<u32>) -> Self {
        Self {
            client,
            model,
            max_tokens,
            max_text_bytes: pico_agent::stream::MAX_ASSEMBLED_TEXT_BYTES,
            user_content: None,
        }
    }

    pub fn with_user_content(mut self, user_content: Option<UserContent>) -> Self {
        self.user_content = user_content;
        self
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
                user_content: self.user_content.clone(),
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

/// Model client that tries each configured provider in order, failing over
/// only on transient errors (HTTP 429/5xx, network errors, timeouts).
pub struct FailoverModelClient {
    providers: Vec<Box<dyn ModelClient>>,
}

impl FailoverModelClient {
    pub fn new(providers: Vec<Box<dyn ModelClient>>) -> Self {
        Self { providers }
    }

    pub fn provider_count(&self) -> usize {
        self.providers.len()
    }
}

impl ModelClient for FailoverModelClient {
    fn stream_chat<'a>(
        &'a self,
        messages: &'a [serde_json::Value],
        tools: &'a [serde_json::Value],
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            let mut last_transient: Option<ModelError> = None;
            for client in &self.providers {
                match client.stream_chat(messages, tools, &mut *on_event).await {
                    Ok(()) => return Ok(()),
                    Err(error) if error.is_retry_eligible() => {
                        last_transient = Some(error);
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(last_transient
                .unwrap_or_else(|| ModelError::transient("no provider configured for failover")))
        })
    }
}

fn build_model_client_single(
    http: &HttpClient,
    provider: &ProviderConfig,
    key: Option<String>,
    user_content: Option<UserContent>,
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
        "openai-compatible" | "xai-oauth" => Ok(Box::new(
            OpenAiModelClient::new(
                OpenAiClient::new(http.clone(), base_url, key),
                model,
                max_tokens,
            )
            .with_user_content(user_content),
        )),
        "anthropic" => Ok(Box::new(
            AnthropicModelClient::new(
                AnthropicClient::new(http.clone(), base_url, key),
                model,
                max_tokens,
            )
            .with_user_content(user_content),
        )),
        "gemini" => Ok(Box::new(
            GeminiModelClient::new(
                GeminiClient::new(http.clone(), base_url, key),
                model,
                max_tokens,
            )
            .with_user_content(user_content),
        )),
        other => Err(format!("unsupported provider.kind `{other}`")),
    }
}

/// Build the configured provider's model client without reading any secrets.
pub fn build_model_client(
    http: &HttpClient,
    provider: &ProviderConfig,
    key: Option<String>,
) -> Result<Box<dyn ModelClient>, String> {
    build_model_client_single(http, provider, key, None)
}

/// Build the primary provider plus configured failover chain, resolving key
/// files and OAuth tokens (refreshing expired tokens when needed).
pub async fn build_model_client_for(
    config: &crate::config::Config,
    http: &HttpClient,
    user_content: Option<UserContent>,
) -> Result<Box<dyn ModelClient>, String> {
    let primary_key = crate::auth::resolve_provider_key(config, &config.provider, http).await?;
    let Some(primary_key) = primary_key else {
        return Err(
            "model turns are disabled: provider key file is missing or unreadable".to_string(),
        );
    };
    let mut clients: Vec<Box<dyn ModelClient>> = vec![build_model_client_single(
        http,
        &config.provider,
        Some(primary_key),
        user_content.clone(),
    )?];
    for (index, fallback) in config.provider.fallbacks.iter().enumerate() {
        let key = crate::auth::resolve_provider_key(config, fallback, http)
            .await
            .map_err(|e| format!("provider.fallback[{index}]: {e}"))?;
        let Some(key) = key else {
            return Err(format!(
                "provider.fallback[{index}] key file is missing or unreadable"
            ));
        };
        clients.push(
            build_model_client_single(http, fallback, Some(key), user_content.clone())
                .map_err(|e| format!("provider.fallback[{index}]: {e}"))?,
        );
    }
    if clients.len() == 1 {
        Ok(clients.remove(0))
    } else {
        Ok(Box::new(FailoverModelClient::new(clients)))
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

/// Convert a provider-neutral wire message into a gateway chat message.
pub fn channel_to_chat_message(message: ChannelMessage) -> ChatMessage {
    ChatMessage {
        id: message.id,
        sender_id: message.sender_id,
        chat_id: message.chat_id,
        text: message.text,
        edited: message.edited,
    }
}

/// Bounded inbound queue capacity for webhook-driven channels.
pub const WEBHOOK_MESSAGE_QUEUE: usize = 32;

pub struct WhatsAppCloudSender {
    client: WhatsAppCloudClient,
}

impl WhatsAppCloudSender {
    pub fn new(client: WhatsAppCloudClient) -> Self {
        Self { client }
    }
}

impl ChatSender for WhatsAppCloudSender {
    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.client
                .send(&chat_id, &text)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

pub struct SmsSender {
    client: TwilioClient,
    from: String,
}

impl SmsSender {
    pub fn new(client: TwilioClient, from: String) -> Self {
        Self { client, from }
    }
}

impl ChatSender for SmsSender {
    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.client
                .send(&self.from, &chat_id, &text)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

pub struct GoogleChatSender {
    client: GoogleChatClient,
}

impl GoogleChatSender {
    pub fn new(client: GoogleChatClient) -> Self {
        Self { client }
    }
}

impl ChatSender for GoogleChatSender {
    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.client
                .send(&chat_id, &text)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

pub struct LineSender {
    client: LineClient,
}

impl LineSender {
    pub fn new(client: LineClient) -> Self {
        Self { client }
    }
}

impl ChatSender for LineSender {
    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.client
                .push(&chat_id, &text)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

pub struct TeamsSender {
    client: TeamsClient,
}

impl TeamsSender {
    pub fn new(client: TeamsClient) -> Self {
        Self { client }
    }
}

impl ChatSender for TeamsSender {
    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.client
                .send(&chat_id, &text)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

pub struct NtfySender {
    client: NtfyClient,
}

impl NtfySender {
    pub fn new(client: NtfyClient) -> Self {
        Self { client }
    }
}

impl ChatSender for NtfySender {
    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.client
                .send(&chat_id, &text)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// `ChatApi` adapter for ntfy polling (`fetch` + `send`).
pub struct NtfyChatApi {
    client: NtfyClient,
    topic: String,
}

impl NtfyChatApi {
    pub fn new(client: NtfyClient, topic: String) -> Self {
        Self { client, topic }
    }
}

impl ChatApi for NtfyChatApi {
    fn fetch(&self, cursor: Option<String>) -> BoxFuture<'_, Result<ChatBatch, String>> {
        Box::pin(async move {
            let messages = self
                .client
                .fetch(&self.topic, cursor.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            let next_cursor = messages.last().map(|message| message.id.clone());
            let messages = messages.into_iter().map(channel_to_chat_message).collect();
            Ok(ChatBatch {
                messages,
                next_cursor,
            })
        })
    }

    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let target = if chat_id.trim().is_empty() {
                self.topic.as_str()
            } else {
                chat_id.as_str()
            };
            self.client
                .send(target, &text)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// `ChatApi` adapter for IRC polling (`read_batch` + `PRIVMSG`).
pub struct IrcChatApi {
    client: tokio::sync::Mutex<IrcClient>,
    chat_id: String,
}

impl IrcChatApi {
    pub fn new(client: IrcClient, chat_id: String) -> Self {
        Self {
            client: tokio::sync::Mutex::new(client),
            chat_id,
        }
    }
}

impl ChatApi for IrcChatApi {
    fn fetch(&self, _cursor: Option<String>) -> BoxFuture<'_, Result<ChatBatch, String>> {
        Box::pin(async move {
            let mut client = self.client.lock().await;
            match client.read_batch().await {
                Ok(messages) => Ok(ChatBatch {
                    messages: messages.into_iter().map(channel_to_chat_message).collect(),
                    next_cursor: None,
                }),
                // An idle read timeout is an empty poll, not a channel failure.
                Err(IrcError::Timeout) => Ok(ChatBatch::default()),
                Err(err) => Err(err.to_string()),
            }
        })
    }

    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let target = if chat_id.trim().is_empty() {
                self.chat_id.as_str()
            } else {
                chat_id.as_str()
            };
            let client = self.client.lock().await;
            client.send(target, &text).await.map_err(|e| e.to_string())
        })
    }
}

/// `ChatApi` adapter for IMAP/SMTP email polling.
pub struct EmailChatApi {
    client: EmailClient,
    chat_id: String,
}

impl EmailChatApi {
    pub fn new(client: EmailClient, chat_id: String) -> Self {
        Self { client, chat_id }
    }
}

impl ChatApi for EmailChatApi {
    fn fetch(&self, _cursor: Option<String>) -> BoxFuture<'_, Result<ChatBatch, String>> {
        Box::pin(async move {
            let messages = self
                .client
                .fetch_unseen()
                .await
                .map_err(|e| e.to_string())?;
            let messages = messages
                .into_iter()
                .map(|message| {
                    let sender_id = pico_wire::email::extract_email_address(&message.sender_id)
                        .unwrap_or_else(|| message.sender_id.trim().to_string());
                    ChatMessage {
                        id: message.id,
                        sender_id,
                        chat_id: self.chat_id.clone(),
                        text: message.text,
                        edited: message.edited,
                    }
                })
                .collect();
            Ok(ChatBatch {
                messages,
                next_cursor: None,
            })
        })
    }

    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let target = if chat_id.trim().is_empty() {
                self.chat_id.as_str()
            } else {
                chat_id.as_str()
            };
            self.client
                .send(target, "PicoHermes reply", &text)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// Inbound webhook body parser shape for each webhook-driven channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookChannelKind {
    WhatsAppCloud,
    Sms,
    GoogleChat,
    Line,
    Teams,
}

/// `WebhookHandler` that parses a channel webhook body and forwards the
/// resulting messages to the channel's processing task over a bounded queue.
pub struct ChannelWebhookHandler {
    kind: WebhookChannelKind,
    tx: mpsc::Sender<Vec<ChatMessage>>,
}

impl ChannelWebhookHandler {
    pub fn new(kind: WebhookChannelKind, tx: mpsc::Sender<Vec<ChatMessage>>) -> Self {
        Self { kind, tx }
    }

    fn parse_messages(&self, body: &[u8]) -> Result<Vec<ChannelMessage>, String> {
        let parse_json = |parser: fn(&[u8]) -> Vec<ChannelMessage>| {
            if serde_json::from_slice::<serde_json::Value>(body).is_err() {
                return Err("invalid JSON body".to_string());
            }
            Ok(parser(body))
        };
        match self.kind {
            WebhookChannelKind::WhatsAppCloud => {
                parse_json(pico_wire::whatsapp_cloud::parse_webhook)
            }
            WebhookChannelKind::GoogleChat => parse_json(pico_wire::google_chat::parse_event),
            WebhookChannelKind::Line => parse_json(pico_wire::line::parse_events),
            WebhookChannelKind::Teams => parse_json(pico_wire::teams::parse_activity),
            WebhookChannelKind::Sms => {
                let Ok(text) = std::str::from_utf8(body) else {
                    return Err("invalid form body".to_string());
                };
                let trimmed = text.trim();
                if !trimmed.is_empty() && !trimmed.contains('=') {
                    return Err("invalid form body".to_string());
                }
                Ok(pico_wire::sms::parse_twilio(body))
            }
        }
    }
}

impl WebhookHandler for ChannelWebhookHandler {
    fn handle(&self, req: &WebhookRequest) -> Result<u16, String> {
        if !req.method.eq_ignore_ascii_case("POST") {
            return Ok(405);
        }
        let messages = match self.parse_messages(&req.body) {
            Ok(messages) => messages,
            Err(_) => return Ok(400),
        };
        let messages: Vec<ChatMessage> =
            messages.into_iter().map(channel_to_chat_message).collect();
        if messages.is_empty() {
            return Ok(200);
        }
        match self.tx.try_send(messages) {
            Ok(()) => Ok(200),
            Err(TrySendError::Full(_)) => Ok(503),
            Err(TrySendError::Closed(_)) => Ok(503),
        }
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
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

    const WHATSAPP_SAMPLE: &str = r#"{
        "object": "whatsapp_business_account",
        "entry": [{
            "id": "WABA1",
            "changes": [{
                "field": "messages",
                "value": {
                    "messaging_product": "whatsapp",
                    "messages": [{
                        "id": "wamid.1",
                        "from": "15551230001",
                        "timestamp": "1",
                        "type": "text",
                        "text": {"body": "hello owner"}
                    }]
                }
            }]
        }]
    }"#;

    fn post(path: &str, body: &[u8]) -> WebhookRequest {
        WebhookRequest {
            method: "POST".to_string(),
            path: path.to_string(),
            headers: Vec::new(),
            body: body.to_vec(),
        }
    }

    #[test]
    fn webhook_handler_maps_whatsapp_payload_and_status_codes() {
        let (tx, mut rx) = mpsc::channel::<Vec<ChatMessage>>(1);
        let handler = ChannelWebhookHandler::new(WebhookChannelKind::WhatsAppCloud, tx);

        let mut get = post("/webhook", WHATSAPP_SAMPLE.as_bytes());
        get.method = "GET".to_string();
        assert_eq!(handler.handle(&get).unwrap(), 405);

        assert_eq!(handler.handle(&post("/webhook", b"not json")).unwrap(), 400);
        assert_eq!(handler.handle(&post("/webhook", b"")).unwrap(), 400);

        // Valid JSON with no messages is unsupported content: 200 and nothing queued.
        assert_eq!(
            handler
                .handle(&post("/webhook", br#"{"entry": []}"#))
                .unwrap(),
            200
        );
        assert!(rx.try_recv().is_err());

        assert_eq!(
            handler
                .handle(&post("/webhook", WHATSAPP_SAMPLE.as_bytes()))
                .unwrap(),
            200
        );
        let batch = rx.try_recv().expect("message forwarded");
        assert_eq!(
            batch,
            vec![ChatMessage {
                id: "wamid.1".to_string(),
                sender_id: "15551230001".to_string(),
                chat_id: "15551230001".to_string(),
                text: "hello owner".to_string(),
                edited: false,
            }]
        );

        // Queue cap is one: the next message is accepted, the one after gets 503.
        assert_eq!(
            handler
                .handle(&post("/webhook", WHATSAPP_SAMPLE.as_bytes()))
                .unwrap(),
            200
        );
        assert_eq!(
            handler
                .handle(&post("/webhook", WHATSAPP_SAMPLE.as_bytes()))
                .unwrap(),
            503
        );
        assert!(rx.try_recv().is_ok());
        assert_eq!(
            handler
                .handle(&post("/webhook", WHATSAPP_SAMPLE.as_bytes()))
                .unwrap(),
            200
        );
    }

    #[test]
    fn webhook_handler_maps_sms_form_body() {
        let (tx, mut rx) = mpsc::channel::<Vec<ChatMessage>>(4);
        let handler = ChannelWebhookHandler::new(WebhookChannelKind::Sms, tx);
        let body = b"MessageSid=SM1&From=%2B15551230001&To=%2B15550000000&Body=hi+there";
        assert_eq!(handler.handle(&post("/webhook", body)).unwrap(), 200);
        let batch = rx.try_recv().unwrap();
        assert_eq!(
            batch,
            vec![ChatMessage {
                id: "SM1".to_string(),
                sender_id: "+15551230001".to_string(),
                chat_id: "+15551230001".to_string(),
                text: "hi there".to_string(),
                edited: false,
            }]
        );
        assert_eq!(
            handler
                .handle(&post("/webhook", b"garbage-without-form"))
                .unwrap(),
            400
        );
        assert_eq!(
            handler
                .handle(&post("/webhook", b"From=%2B1&To=%2B2&Body=missing"))
                .unwrap(),
            200
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn webhook_handler_maps_google_chat_line_and_teams_bodies() {
        let cases: [(WebhookChannelKind, &[u8], &str); 3] = [
            (
                WebhookChannelKind::GoogleChat,
                br#"{"type":"MESSAGE","message":{"name":"spaces/AAA/messages/1","sender":{"name":"users/1"},"space":{"name":"spaces/AAA"},"text":"hello gc","createTime":"t1","lastUpdateTime":"t1"}}"#,
                "hello gc",
            ),
            (
                WebhookChannelKind::Line,
                br#"{"events":[{"type":"message","source":{"type":"user","userId":"U1"},"message":{"id":"m1","type":"text","text":"hello line"}}]}"#,
                "hello line",
            ),
            (
                WebhookChannelKind::Teams,
                br#"{"type":"message","id":"act-1","from":{"id":"user-1","role":"user"},"conversation":{"id":"conv-1"},"text":"<at>Pico</at> hello teams"}"#,
                "hello teams",
            ),
        ];
        for (kind, body, expected) in cases {
            let (tx, mut rx) = mpsc::channel::<Vec<ChatMessage>>(2);
            let handler = ChannelWebhookHandler::new(kind, tx);
            assert_eq!(handler.handle(&post("/webhook", body)).unwrap(), 200);
            let batch = rx.try_recv().unwrap();
            assert_eq!(batch.len(), 1, "{kind:?}");
            assert_eq!(batch[0].text, expected, "{kind:?}");
        }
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
            fallbacks: Vec::new(),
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

    struct FakeFailoverClient {
        result: Result<&'static str, ModelError>,
        calls: Arc<AtomicUsize>,
    }

    impl ModelClient for FakeFailoverClient {
        fn stream_chat<'a>(
            &'a self,
            _messages: &'a [serde_json::Value],
            _tools: &'a [serde_json::Value],
            on_event: &'a mut dyn FnMut(StreamEvent),
        ) -> ModelFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let result = self.result.clone();
            Box::pin(async move {
                match result {
                    Ok(text) => {
                        on_event(StreamEvent::TextDelta(text.to_string()));
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            })
        }
    }

    fn failover_chain(
        results: Vec<Result<&'static str, ModelError>>,
    ) -> (FailoverModelClient, Vec<Arc<AtomicUsize>>) {
        let mut counters = Vec::new();
        let mut clients: Vec<Box<dyn ModelClient>> = Vec::new();
        for result in results {
            let calls = Arc::new(AtomicUsize::new(0));
            counters.push(calls.clone());
            clients.push(Box::new(FakeFailoverClient { result, calls }));
        }
        (FailoverModelClient::new(clients), counters)
    }

    fn run_fake_stream(client: &FailoverModelClient) -> (Result<(), ModelError>, Vec<StreamEvent>) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut events = Vec::new();
        let result = runtime.block_on(async {
            let mut cb = |event: StreamEvent| events.push(event);
            client.stream_chat(&[], &[], &mut cb).await
        });
        (result, events)
    }

    #[test]
    fn failover_tries_fallback_on_transient_error() {
        let (client, counters) = failover_chain(vec![
            Err(ModelError::transient("HTTP 500")),
            Ok("from fallback"),
        ]);
        let (result, events) = run_fake_stream(&client);
        assert!(result.is_ok());
        assert_eq!(counters[0].load(Ordering::SeqCst), 1);
        assert_eq!(counters[1].load(Ordering::SeqCst), 1);
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::TextDelta(t) if t == "from fallback")));
        assert_eq!(client.provider_count(), 2);
    }

    #[test]
    fn failover_does_not_retry_auth_or_protocol_errors() {
        for error in [
            ModelError::auth("HTTP 401"),
            ModelError::protocol("HTTP 400"),
        ] {
            let (client, counters) = failover_chain(vec![Err(error), Ok("unused")]);
            let (result, events) = run_fake_stream(&client);
            assert!(result.is_err());
            assert_eq!(counters[0].load(Ordering::SeqCst), 1);
            assert_eq!(counters[1].load(Ordering::SeqCst), 0);
            assert!(events.is_empty());
        }
    }

    #[test]
    fn failover_returns_last_transient_when_all_fail() {
        let (client, counters) = failover_chain(vec![
            Err(ModelError::transient("first")),
            Err(ModelError::transient("second")),
        ]);
        let (result, _) = run_fake_stream(&client);
        match result {
            Err(ModelError::Transient { message, .. }) => assert_eq!(message, "second"),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(counters[0].load(Ordering::SeqCst), 1);
        assert_eq!(counters[1].load(Ordering::SeqCst), 1);
    }
}
