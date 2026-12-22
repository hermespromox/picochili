mod common;

use common::{block_on, MockResponse, TestServer};
use pico_wire::oauth::{self, AuthCodeFlow};
use pico_wire::HttpError;

fn decode_form(body: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8(body.to_vec()).unwrap();
    text.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap();
            out.push(u8::from_str_radix(hex, 16).unwrap());
            index += 3;
        } else if bytes[index] == b'+' {
            out.push(b' ');
            index += 1;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn field<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

#[test]
fn exchanges_code_and_refreshes_against_mock_https_server() {
    block_on(async {
        let server = TestServer::start(|req| {
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/oauth/token");
            assert_eq!(
                req.header("content-type"),
                Some("application/x-www-form-urlencoded")
            );
            let form = decode_form(&req.body);
            match field(&form, "grant_type") {
                Some("authorization_code") => {
                    assert_eq!(field(&form, "code"), Some("auth-code-1"));
                    assert_eq!(field(&form, "code_verifier"), Some("verifier-1"));
                    assert_eq!(
                        field(&form, "redirect_uri"),
                        Some("http://localhost:1455/auth/callback")
                    );
                    assert_eq!(field(&form, "client_id"), Some("codex-client"));
                    MockResponse::json(
                        200,
                        br#"{"access_token":"at-code","refresh_token":"rt-code","expires_in":3600,"token_type":"Bearer"}"#.to_vec(),
                    )
                }
                Some("refresh_token") => {
                    assert_eq!(field(&form, "refresh_token"), Some("rt-code"));
                    assert_eq!(field(&form, "client_id"), Some("codex-client"));
                    MockResponse::json(
                        200,
                        br#"{"access_token":"at-refreshed","expires_in":1800}"#.to_vec(),
                    )
                }
                other => panic!("unexpected grant_type: {other:?}"),
            }
        })
        .await;
        let flow = AuthCodeFlow::new(
            "openai-codex",
            "codex-client",
            server.url("/oauth/authorize"),
            server.url("/oauth/token"),
        );
        let client = server.client();
        let tokens = oauth::exchange_code(&client, &flow, "auth-code-1", "verifier-1")
            .await
            .expect("exchange_code");
        assert_eq!(tokens.access_token, "at-code");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt-code"));
        assert_eq!(tokens.token_type, "Bearer");
        assert!(tokens.expires_at_epoch_secs.is_some());

        let refreshed = oauth::refresh_with(&client, &flow, "rt-code")
            .await
            .expect("refresh_with");
        assert_eq!(refreshed.access_token, "at-refreshed");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("rt-code"));
        assert!(refreshed.expires_at_epoch_secs.is_some());

        assert_eq!(server.requests().len(), 2);
    });
}

#[test]
fn exchange_code_surfaces_oauth_errors_without_leaking_body_secrets() {
    block_on(async {
        let server = TestServer::start(|_| {
            MockResponse::json(
                400,
                br#"{"error":"invalid_grant","error_description":"bad code"}"#.to_vec(),
            )
        })
        .await;
        let flow = AuthCodeFlow::new(
            "openai-codex",
            "codex-client",
            server.url("/oauth/authorize"),
            server.url("/oauth/token"),
        );
        let error = oauth::exchange_code(&server.client(), &flow, "bad", "verifier")
            .await
            .unwrap_err();
        assert!(matches!(error, HttpError::Protocol(_)), "{error:?}");
        assert!(error.to_string().contains("invalid_grant"), "{error}");
    });
}
