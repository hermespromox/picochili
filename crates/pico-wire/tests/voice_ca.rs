mod common;

use std::fs;

use common::{block_on, MockResponse, TestServer};
use pico_wire::voice::{VoiceClient, VoiceConfig};
use pico_wire::HttpError;

fn temp_ca_path() -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "picohermes-voice-ca-{}-{nanos}.pem",
        std::process::id()
    ))
}

#[test]
fn loopback_https_succeeds_with_custom_ca_and_fails_without_it() {
    block_on(async {
        let server = TestServer::start(|req| {
            assert_eq!(req.method, "POST");
            assert_eq!(req.header("authorization"), Some("Bearer test-key"));
            match req.path.as_str() {
                "/v1/audio/transcriptions" => {
                    assert!(req
                        .header("content-type")
                        .unwrap_or("")
                        .starts_with("multipart/form-data; boundary="));
                    MockResponse::json(200, br#"{"text":"hello from stt"}"#.to_vec())
                }
                "/v1/audio/speech" => MockResponse::text(200, "audio/mpeg", b"mp3-bytes".to_vec()),
                other => panic!("unexpected request path: {other}"),
            }
        })
        .await;

        let base_url = server.url("/v1");

        // Without the custom CA, the self-signed loopback certificate must be
        // rejected by TLS verification (never silently trusted).
        let no_ca = VoiceClient::new(VoiceConfig::with_base_url(&base_url), "test-key");
        let error = no_ca
            .transcribe(b"audio-bytes", "clip.wav", "audio/wav")
            .await
            .expect_err("self-signed cert without CA must fail");
        assert!(
            matches!(error, HttpError::Tls(_)),
            "unexpected error: {error:?}"
        );
        assert!(server.requests().is_empty());

        let ca_path = temp_ca_path();
        fs::write(&ca_path, server.pem()).expect("write ca pem");
        let config = VoiceConfig::with_base_url(&base_url)
            .with_ca_file(ca_path.to_string_lossy().into_owned());
        let client = VoiceClient::new(config, "test-key");

        let transcript = client
            .transcribe(b"audio-bytes", "clip.wav", "audio/wav")
            .await
            .expect("transcribe with custom CA");
        assert_eq!(transcript, "hello from stt");

        let audio = client
            .speak("hello world")
            .await
            .expect("speak with custom CA");
        assert_eq!(audio, b"mp3-bytes");

        let _ = fs::remove_file(&ca_path);

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/v1/audio/transcriptions");
        assert_eq!(requests[1].path, "/v1/audio/speech");
    });
}
