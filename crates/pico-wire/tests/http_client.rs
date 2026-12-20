mod common;

use common::{block_on, MockResponse, TestServer};
use pico_wire::HttpLimits;

#[test]
fn buffered_get_returns_status_headers_and_body() {
    block_on(async {
        let server = TestServer::start(|_| {
            MockResponse::json(200, br#"{"ok":true}"#.to_vec()).with_header("X-Custom", "yes")
        })
        .await;
        let client = server.client();
        let response = client
            .send(
                "GET",
                &server.url("/v1/test?x=1"),
                &[("Accept".to_owned(), "application/json".to_owned())],
                None,
            )
            .await
            .expect("GET");
        assert_eq!(response.status, 200);
        assert_eq!(response.body, br#"{"ok":true}"#);
        assert!(response
            .headers
            .iter()
            .any(|(name, value)| name == "x-custom" && value == "yes"));
        assert!(response
            .headers
            .iter()
            .any(|(name, _)| name == "content-type"));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/v1/test?x=1");
        assert_eq!(requests[0].header("accept-encoding"), Some("identity"));
        assert_eq!(requests[0].header("connection"), Some("close"));
        assert_eq!(requests[0].header("accept"), Some("application/json"));
    });
}

#[test]
fn buffered_post_sends_body_and_content_length() {
    block_on(async {
        let server = TestServer::start(|req| {
            let echoed = format!("echo:{}", String::from_utf8_lossy(&req.body));
            MockResponse::json(201, echoed.into_bytes())
        })
        .await;
        let client = server.client();
        let response = client
            .send(
                "POST",
                &server.url("/echo"),
                &[
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                    ("Content-Length".to_owned(), "999".to_owned()),
                ],
                Some(br#"{"a":1}"#.to_vec()),
            )
            .await
            .expect("POST");
        assert_eq!(response.status, 201);
        assert_eq!(response.body, br#"echo:{"a":1}"#);
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/echo");
        assert_eq!(requests[0].header("content-type"), Some("application/json"));
        assert_eq!(requests[0].header("content-length"), Some("7"));
        assert_eq!(requests[0].body, br#"{"a":1}"#);
    });
}

#[test]
fn oversized_response_is_rejected() {
    block_on(async {
        let server = TestServer::start(|_| MockResponse::json(200, vec![b'a'; 600_000])).await;
        let client = server.client();
        let error = client
            .send("GET", &server.url("/big"), &[], None)
            .await
            .expect_err("oversized response must be rejected");
        assert!(
            matches!(error, pico_wire::HttpError::TooLarge(_)),
            "unexpected error: {error:?}"
        );
    });
}

#[test]
fn configured_response_limit_applies_to_chunked_bodies() {
    block_on(async {
        let server =
            TestServer::start(|_| MockResponse::json(200, b"0123456789".to_vec()).chunked(4)).await;
        let limits = HttpLimits {
            response_max: 8,
            ..Default::default()
        };
        let client = server.client_with_limits(limits);
        let error = client
            .send("GET", &server.url("/limited"), &[], None)
            .await
            .expect_err("body over configured limit must be rejected");
        assert!(
            matches!(error, pico_wire::HttpError::TooLarge(_)),
            "unexpected error: {error:?}"
        );
    });
}
