//! Read-only Proxmox VE API client with token authentication.

use serde_json::Value;

use crate::client::{error_for_status, parse_json_body, HttpClient};
use crate::error::HttpError;

/// Proxmox API client using `Authorization: PVEAPIToken=ID=SECRET`.
#[derive(Debug, Clone)]
pub struct Client {
    http: HttpClient,
    base_url: String,
    auth: String,
}

impl Client {
    /// `base_url` is the API root (for example
    /// `https://host:8006/api2/json`).
    pub fn new(http: HttpClient, base_url: String, token_id: String, token_secret: String) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            auth: format!("PVEAPIToken={token_id}={token_secret}"),
        }
    }

    fn validate_segment(segment: &str) -> Result<(), HttpError> {
        if segment.is_empty()
            || !segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(HttpError::Protocol(format!(
                "invalid Proxmox path segment: {segment}"
            )));
        }
        Ok(())
    }

    async fn get(&self, path: &str) -> Result<Value, HttpError> {
        let url = format!("{}{path}", self.base_url);
        let headers = vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            ("Authorization".to_owned(), self.auth.clone()),
        ];
        let response = self.http.send("GET", &url, &headers, None).await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        parse_json_body(&response.body)
    }

    /// `GET /nodes/{node}/status`
    pub async fn node_status(&self, node: &str) -> Result<Value, HttpError> {
        Self::validate_segment(node)?;
        let path = format!("/nodes/{node}/status");
        self.get(&path).await
    }

    /// `GET /nodes/{node}/resources`
    pub async fn node_resources(&self, node: &str) -> Result<Value, HttpError> {
        Self::validate_segment(node)?;
        let path = format!("/nodes/{node}/resources");
        self.get(&path).await
    }

    /// `GET /nodes/{node}/{kind}/{vmid}/status/current` (`kind` is `qemu` or
    /// `lxc`).
    pub async fn vm_status(&self, node: &str, kind: &str, vmid: u64) -> Result<Value, HttpError> {
        Self::validate_segment(node)?;
        Self::validate_segment(kind)?;
        let path = format!("/nodes/{node}/{kind}/{vmid}/status/current");
        self.get(&path).await
    }
}
