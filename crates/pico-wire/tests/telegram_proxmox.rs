mod common;

use common::{block_on, MockResponse, TestServer};
use pico_wire::proxmox::Client as ProxmoxClient;
use pico_wire::telegram::Bot;

#[test]
fn telegram_get_updates_and_send_message() {
    block_on(async {
        let server = TestServer::start(|req| {
            assert_eq!(req.method, "POST");
            assert_eq!(req.header("content-type"), Some("application/json"));
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            match req.path.as_str() {
                "/bot123:ABC/getUpdates" => {
                    assert_eq!(body["offset"], 42);
                    assert_eq!(body["timeout"], 5);
                    assert_eq!(body["limit"], 10);
                    MockResponse::json(
                        200,
                        br#"{"ok":true,"result":[{"update_id":42,"message":{"text":"hi"}}]}"#
                            .to_vec(),
                    )
                }
                "/bot123:ABC/sendMessage" => {
                    assert_eq!(body["chat_id"], 99);
                    assert_eq!(body["text"], "pong");
                    MockResponse::json(
                        200,
                        br#"{"ok":true,"result":{"message_id":7,"text":"pong"}}"#.to_vec(),
                    )
                }
                "/bot123:ABC/editMessageText" => {
                    assert_eq!(body["chat_id"], 99);
                    assert_eq!(body["message_id"], 7);
                    assert_eq!(body["text"], "pong edited");
                    assert!(body.get("parse_mode").is_none());
                    MockResponse::json(
                        200,
                        br#"{"ok":true,"result":{"message_id":7,"text":"pong edited"}}"#.to_vec(),
                    )
                }
                _ => MockResponse::json(404, br#"{"ok":false}"#.to_vec()),
            }
        })
        .await;
        let bot = Bot::with_base_url(server.client(), server.url(""), "123:ABC".to_owned());
        let updates = bot.get_updates(Some(42), 5, 10).await.expect("get_updates");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0]["update_id"], 42);
        assert_eq!(updates[0]["message"]["text"], "hi");
        let sent = bot.send_message(99, "pong").await.expect("send_message");
        assert_eq!(sent["message_id"], 7);
        let edited = bot
            .edit_message_text(99, 7, "pong edited", false)
            .await
            .expect("edit_message_text");
        assert_eq!(edited["text"], "pong edited");
        assert_eq!(server.requests().len(), 3);
    });
}

#[test]
fn telegram_edit_message_surfaces_429_retry_after() {
    block_on(async {
        let server = TestServer::start(|_req| {
            MockResponse::json(
                429,
                br#"{"ok":false,"description":"Too Many Requests"}"#.to_vec(),
            )
        })
        .await;
        let bot = Bot::with_base_url(server.client(), server.url(""), "123:ABC".to_owned());
        let err = bot
            .edit_message_text(99, 7, "edit", false)
            .await
            .expect_err("429 must fail");
        assert!(matches!(err, pico_wire::HttpError::Transient(_)), "{err:?}");
    });
}

#[test]
fn proxmox_node_status_with_token_header() {
    block_on(async {
        let server = TestServer::start(|req| {
            assert_eq!(req.method, "GET");
            assert_eq!(req.path, "/api2/json/nodes/pve1/status");
            assert_eq!(
                req.header("authorization"),
                Some("PVEAPIToken=root@pam!monitor=secret-uuid")
            );
            MockResponse::json(200, br#"{"data":{"uptime":1234,"cpu":0.1}}"#.to_vec())
        })
        .await;
        let client = ProxmoxClient::new(
            server.client(),
            server.url("/api2/json"),
            "root@pam!monitor".to_owned(),
            "secret-uuid".to_owned(),
        );
        let status = client.node_status("pve1").await.expect("node_status");
        assert_eq!(status["data"]["uptime"], 1234);
        assert_eq!(server.requests().len(), 1);
    });
}

#[test]
fn proxmox_other_endpoints_and_auth_error_mapping() {
    block_on(async {
        let server = TestServer::start(|req| match req.path.as_str() {
            "/api2/json/nodes/pve1/resources" => {
                MockResponse::json(200, br#"{"data":[]}"#.to_vec())
            }
            "/api2/json/nodes/pve1/qemu/101/status/current" => {
                MockResponse::json(200, br#"{"data":{"status":"running"}}"#.to_vec())
            }
            "/api2/json/nodes/pve2/status" => {
                MockResponse::json(401, br#"{"errors":"authentication failure"}"#.to_vec())
            }
            _ => MockResponse::json(404, br#"{"data":null}"#.to_vec()),
        })
        .await;
        let client = ProxmoxClient::new(
            server.client(),
            server.url("/api2/json/"),
            "root@pam!monitor".to_owned(),
            "secret-uuid".to_owned(),
        );
        let resources = client.node_resources("pve1").await.expect("node_resources");
        assert!(resources["data"].is_array());
        let vm = client
            .vm_status("pve1", "qemu", 101)
            .await
            .expect("vm_status");
        assert_eq!(vm["data"]["status"], "running");
        let error = client.node_status("pve2").await.expect_err("401 must fail");
        assert!(
            matches!(error, pico_wire::HttpError::Auth(_)),
            "unexpected error: {error:?}"
        );
    });
}
