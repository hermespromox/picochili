//! Bounded embeddings client.
//!
//! Posts batch embedding requests to an OpenAI-compatible
//! `{base_url}/embeddings` endpoint and parses the indexed response. All
//! bounds are enforced before allocating: at most 64 texts per batch, 8192
//! bytes per text and 4096 dimensions per embedding. Non-finite values are
//! rejected.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};

use crate::client::{error_for_status, HttpClient};
use crate::error::{HttpError, HttpLimits};

/// Maximum number of texts per request batch.
pub const MAX_EMBED_BATCH: usize = 64;
/// Maximum bytes of a single input text.
pub const MAX_EMBED_TEXT_BYTES: usize = 8192;
/// Maximum number of dimensions in one embedding vector.
pub const MAX_EMBED_DIMS: usize = 4096;
/// Maximum trusted CA bundle size read from `ca_file`.
const MAX_CA_FILE_BYTES: u64 = 1024 * 1024;
/// Request cap: 64 texts of 8192 bytes plus JSON framing/escaping.
const REQUEST_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Response cap: 64 embeddings of up to 4096 dimensions in JSON.
const RESPONSE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Default auth header template when `api_key_header` is omitted.
const DEFAULT_AUTH_TEMPLATE: &str = "Authorization: Bearer {key}";

/// Embeddings endpoint configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingConfig {
    /// API base URL (for example `https://api.openai.com/v1`).
    pub base_url: String,
    /// Embedding model name.
    pub model: String,
    /// Optional header template; `{key}` is replaced with the API key.
    /// Defaults to `Authorization: Bearer {key}`.
    pub api_key_header: Option<String>,
    /// Optional PEM file with extra trust roots.
    pub ca_file: Option<PathBuf>,
    /// Overall request timeout in seconds (default 30).
    pub timeout_secs: u64,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            model: String::new(),
            api_key_header: None,
            ca_file: None,
            timeout_secs: 30,
        }
    }
}

/// Embedding client bound to one endpoint and API key.
#[derive(Debug, Clone)]
pub struct EmbeddingClient {
    http: HttpClient,
    config: EmbeddingConfig,
    auth_header: (String, String),
    timeout: Duration,
}

impl EmbeddingClient {
    /// Build a client from `config` and a secret `key`.
    ///
    /// The key is substituted into the configured header template and is never
    /// logged or included in error messages.
    pub fn new(config: EmbeddingConfig, key: String) -> Result<Self, HttpError> {
        if config.base_url.trim().is_empty() {
            return Err(HttpError::Protocol(
                "embedding base_url is empty".to_owned(),
            ));
        }
        if config.model.trim().is_empty() {
            return Err(HttpError::Protocol("embedding model is empty".to_owned()));
        }
        let template = config
            .api_key_header
            .clone()
            .unwrap_or_else(|| DEFAULT_AUTH_TEMPLATE.to_owned());
        let rendered = template.replace("{key}", &key);
        let (name, value) = rendered.split_once(':').ok_or_else(|| {
            HttpError::Protocol("embedding api_key_header must be 'Name: value'".to_owned())
        })?;
        let name = name.trim();
        let value = value.trim();
        if name.is_empty()
            || value.is_empty()
            || name.contains(['\r', '\n'])
            || value.contains(['\r', '\n'])
        {
            return Err(HttpError::Protocol(
                "embedding api_key_header is invalid".to_owned(),
            ));
        }
        let ca_pem = match &config.ca_file {
            Some(path) => {
                let meta = fs::metadata(path).map_err(|e| {
                    HttpError::Protocol(format!("cannot read embedding ca_file: {e}"))
                })?;
                if meta.len() > MAX_CA_FILE_BYTES {
                    return Err(HttpError::TooLarge(format!(
                        "embedding ca_file exceeds {MAX_CA_FILE_BYTES} bytes"
                    )));
                }
                Some(fs::read(path).map_err(|e| {
                    HttpError::Protocol(format!("cannot read embedding ca_file: {e}"))
                })?)
            }
            None => None,
        };
        let timeout_secs = config.timeout_secs.max(1);
        let timeout = Duration::from_secs(timeout_secs);
        let limits = HttpLimits {
            connect_timeout: Duration::from_secs(5).min(timeout),
            stream_idle: timeout,
            request_max: REQUEST_MAX_BYTES,
            response_max: RESPONSE_MAX_BYTES,
            ..HttpLimits::default()
        };
        let http = HttpClient::new(limits, ca_pem)?;
        let mut config = config;
        config.base_url = config.base_url.trim_end_matches('/').to_owned();
        config.timeout_secs = timeout_secs;
        Ok(Self {
            http,
            config,
            auth_header: (name.to_owned(), value.to_owned()),
            timeout,
        })
    }

    /// Embed `texts` in one bounded batch.
    ///
    /// An empty input returns an empty vector without a network request.
    pub async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, HttpError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        if texts.len() > MAX_EMBED_BATCH {
            return Err(HttpError::Protocol(format!(
                "embedding batch exceeds {MAX_EMBED_BATCH} texts: {}",
                texts.len()
            )));
        }
        for (i, text) in texts.iter().enumerate() {
            if text.len() > MAX_EMBED_TEXT_BYTES {
                return Err(HttpError::TooLarge(format!(
                    "embedding text {i} exceeds {MAX_EMBED_TEXT_BYTES} bytes: {}",
                    text.len()
                )));
            }
        }
        let payload = json!({ "model": self.config.model, "input": texts });
        let body = serde_json::to_vec(&payload)
            .map_err(|e| HttpError::Protocol(format!("cannot encode embedding request: {e}")))?;
        let url = format!("{}/embeddings", self.config.base_url);
        let headers = vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            ("Content-Type".to_owned(), "application/json".to_owned()),
            self.auth_header.clone(),
        ];
        let response = tokio::time::timeout(
            self.timeout,
            self.http.send("POST", &url, &headers, Some(body)),
        )
        .await
        .map_err(|_| HttpError::Timeout)??;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        parse_embeddings_response(&response.body, texts.len())
    }
}

/// Parse an OpenAI-compatible embeddings response, ordering by `index`.
///
/// Rejects malformed JSON, missing/duplicate/out-of-range indices, count
/// mismatches, empty or oversized embeddings, and non-finite values.
pub fn parse_embeddings_response(
    body: &[u8],
    expected_count: usize,
) -> Result<Vec<Vec<f32>>, HttpError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| HttpError::Protocol(format!("malformed embeddings JSON response: {e}")))?;
    let data = value.get("data").and_then(Value::as_array).ok_or_else(|| {
        HttpError::Protocol("embeddings response is missing data array".to_owned())
    })?;
    if data.len() != expected_count {
        return Err(HttpError::Protocol(format!(
            "embeddings response count mismatch: expected {expected_count}, got {}",
            data.len()
        )));
    }
    let mut slots: Vec<Option<Vec<f32>>> = vec![None; expected_count];
    for item in data {
        let index = item
            .get("index")
            .and_then(Value::as_u64)
            .ok_or_else(|| HttpError::Protocol("embedding entry is missing index".to_owned()))?;
        let index = usize::try_from(index)
            .map_err(|_| HttpError::Protocol("embedding index out of range".to_owned()))?;
        if index >= expected_count {
            return Err(HttpError::Protocol(format!(
                "embedding index {index} out of range for {} items",
                expected_count
            )));
        }
        if slots[index].is_some() {
            return Err(HttpError::Protocol(format!(
                "duplicate embedding index {index}"
            )));
        }
        let embedding = item
            .get("embedding")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                HttpError::Protocol(format!(
                    "embedding entry {index} is missing embedding array"
                ))
            })?;
        if embedding.is_empty() || embedding.len() > MAX_EMBED_DIMS {
            return Err(HttpError::Protocol(format!(
                "embedding {index} has invalid dimension count {}",
                embedding.len()
            )));
        }
        let mut vector = Vec::with_capacity(embedding.len());
        for value in embedding {
            let number = value.as_f64().ok_or_else(|| {
                HttpError::Protocol(format!("embedding {index} contains a non-numeric value"))
            })?;
            let narrowed = number as f32;
            if !number.is_finite() || !narrowed.is_finite() {
                return Err(HttpError::Protocol(format!(
                    "embedding {index} contains a non-finite value"
                )));
            }
            vector.push(narrowed);
        }
        slots[index] = Some(vector);
    }
    let mut out = Vec::with_capacity(expected_count);
    for (index, slot) in slots.into_iter().enumerate() {
        let vector = slot
            .ok_or_else(|| HttpError::Protocol(format!("missing embedding for index {index}")))?;
        out.push(vector);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_sorts_by_index() {
        let body = br#"{
            "data": [
                {"embedding": [0.5, -1.0], "index": 1},
                {"embedding": [0.25, 2.0], "index": 0}
            ]
        }"#;
        let vectors = parse_embeddings_response(body, 2).expect("parse");
        assert_eq!(vectors, vec![vec![0.25f32, 2.0], vec![0.5, -1.0]]);
    }

    #[test]
    fn rejects_count_mismatch_and_missing_entries() {
        let body = br#"{"data":[{"embedding":[1.0],"index":0}]}"#;
        assert!(parse_embeddings_response(body, 2).is_err());
        assert!(parse_embeddings_response(body, 0).is_err());
        let empty = br#"{"data":[{"embedding":[1.0],"index":0},{"embedding":[2.0],"index":0}]}"#;
        assert!(parse_embeddings_response(empty, 2).is_err());
        let gap = br#"{"data":[{"embedding":[1.0],"index":0},{"embedding":[2.0],"index":2}]}"#;
        assert!(parse_embeddings_response(gap, 2).is_err());
    }

    #[test]
    fn rejects_non_finite_and_invalid_values() {
        // JSON cannot carry NaN/Infinity literals; both forms must be rejected.
        for body in [
            &br#"{"data":[{"embedding":[NaN],"index":0}]}"#[..],
            &br#"{"data":[{"embedding":[Infinity],"index":0}]}"#[..],
            &br#"{"data":[{"embedding":[1e999],"index":0}]}"#[..],
            &br#"{"data":[{"embedding":["1.0"],"index":0}]}"#[..],
        ] {
            let result = parse_embeddings_response(body, 1);
            assert!(
                result.is_err(),
                "accepted {:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn rejects_empty_and_oversized_embeddings() {
        let empty = br#"{"data":[{"embedding":[],"index":0}]}"#;
        assert!(parse_embeddings_response(empty, 1).is_err());
        let too_wide = format!(
            r#"{{"data":[{{"embedding":[{}],"index":0}}]}}"#,
            vec!["0.1"; MAX_EMBED_DIMS + 1].join(",")
        );
        assert!(parse_embeddings_response(too_wide.as_bytes(), 1).is_err());
        let exact = format!(
            r#"{{"data":[{{"embedding":[{}],"index":0}}]}}"#,
            vec!["0.1"; MAX_EMBED_DIMS].join(",")
        );
        assert_eq!(
            parse_embeddings_response(exact.as_bytes(), 1)
                .expect("exact cap")
                .len(),
            1
        );
    }

    #[test]
    fn rejects_malformed_json_and_missing_data() {
        assert!(parse_embeddings_response(b"not json", 1).is_err());
        assert!(parse_embeddings_response(br#"{"model":"m"}"#, 1).is_err());
        assert!(parse_embeddings_response(br#"{"data":{}}"#, 1).is_err());
    }

    fn client() -> EmbeddingClient {
        let config = EmbeddingConfig {
            base_url: "https://example.invalid/v1/".to_owned(),
            model: "test-embed".to_owned(),
            api_key_header: None,
            ca_file: None,
            timeout_secs: 30,
        };
        EmbeddingClient::new(config, "secret-key".to_owned()).expect("client")
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn validates_batch_and_text_bounds_without_network() {
        let client = client();
        assert_eq!(
            block_on(client.embed(&[])).expect("empty batch"),
            Vec::<Vec<f32>>::new()
        );
        let too_many = vec!["a".to_owned(); MAX_EMBED_BATCH + 1];
        assert!(matches!(
            block_on(client.embed(&too_many)),
            Err(HttpError::Protocol(_))
        ));
        let text = "a".repeat(MAX_EMBED_TEXT_BYTES + 1);
        assert!(matches!(
            block_on(client.embed(&[text])),
            Err(HttpError::TooLarge(_))
        ));
    }

    #[test]
    fn config_and_header_validation() {
        let mut config = EmbeddingConfig {
            base_url: "https://example.invalid/v1".to_owned(),
            model: "m".to_owned(),
            api_key_header: Some("X-Api-Key: {key}".to_owned()),
            ca_file: None,
            timeout_secs: 0,
        };
        assert!(EmbeddingClient::new(config.clone(), "k".to_owned()).is_ok());
        config.api_key_header = Some("no-colon".to_owned());
        assert!(EmbeddingClient::new(config.clone(), "k".to_owned()).is_err());
        config.api_key_header = Some("X-Key: {key}\r\nEvil: 1".to_owned());
        assert!(EmbeddingClient::new(config, "k".to_owned()).is_err());

        let missing_url = EmbeddingConfig::default();
        assert!(EmbeddingClient::new(missing_url, "k".to_owned()).is_err());
    }
}
