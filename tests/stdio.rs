mod common;
use common::*;
use rmcp::{
    ClientHandler, RoleClient, ServiceExt, model::*, service::NotificationContext,
    transport::TokioChildProcess,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
struct Probe(Arc<Mutex<Vec<CustomNotification>>>);
impl ClientHandler for Probe {
    async fn on_custom_notification(
        &self,
        n: CustomNotification,
        _: NotificationContext<RoleClient>,
    ) {
        self.0.lock().unwrap().push(n);
    }
}
#[tokio::test]
async fn official_sdk_client_initializes_lists_calls_and_relays_over_stdio() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mattermost-mcp"));
    command
        .env_clear()
        .env("MATTERMOST_URL", &mm.url)
        .env("MATTERMOST_BOT_TOKEN", "token-placeholder")
        .env("MATTERMOST_CHANNEL_ID", "channel-placeholder")
        .env("MATTERMOST_STATE_DIR", dir.path())
        .env("TMPDIR", dir.path())
        .env("MATTERMOST_PING_INTERVAL_MS", "0");
    let probe = Probe::default();
    let start = Instant::now();
    let client = tokio::time::timeout(
        Duration::from_secs(5),
        probe
            .clone()
            .serve(TokioChildProcess::new(command).unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    eprintln!("stdio SDK initialize: {:?}", start.elapsed());
    let info = serde_json::to_value(client.peer_info().unwrap()).unwrap();
    assert_eq!(info["serverInfo"]["name"], "mattermost");
    assert_eq!(info["serverInfo"]["version"], "0.1.0");
    assert_eq!(
        info["capabilities"]["experimental"]["claude/channel"],
        json!({})
    );
    assert_eq!(
        info["capabilities"]["experimental"]["claude/channel/permission"],
        json!({})
    );
    assert_eq!(
        info["instructions"],
        include_str!("../src/instructions.txt")
    );
    let listed = client.list_tools(None).await.unwrap();
    let expected: Vec<Value> = serde_json::from_str(include_str!("../src/tools.json")).unwrap();
    assert_eq!(listed.tools.len(), 5);
    for (tool, want) in listed.tools.iter().zip(expected) {
        let got = serde_json::to_value(tool).unwrap();
        for key in ["name", "description", "inputSchema"] {
            assert_eq!(got[key], want[key]);
        }
    }
    for (name, args, expected) in [
        (
            "reply",
            json!({"channel_id":"channel-placeholder","text":"reply"}),
            "sent",
        ),
        ("post", json!({"text":"post"}), "sent"),
        (
            "react",
            json!({"post_id":"p1","emoji":"bookmark"}),
            "reacted",
        ),
        ("history", json!({}), "(no messages found)"),
        (
            "search",
            json!({"query":"example"}),
            "0 match(es) for \"example\":\n(no messages found)",
        ),
    ] {
        let request =
            CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone());
        let result = client.call_tool(request).await.unwrap();
        assert_ne!(result.is_error, Some(true));
        assert_eq!(
            serde_json::to_value(result).unwrap()["content"][0]["text"],
            expected
        );
    }
    let error = client
        .call_tool(
            CallToolRequestParams::new("post")
                .with_arguments(json!({"text":" "}).as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    assert_eq!(error.is_error, Some(true));
    wait(|| mm.state.connections.load(Ordering::SeqCst) > 0).await;
    mm.send(&post("stdio-chat", 100));
    wait(|| !probe.0.lock().unwrap().is_empty()).await;
    assert_eq!(
        probe.0.lock().unwrap()[0].method,
        "notifications/claude/channel"
    );
    client.send_notification(ClientNotification::CustomNotification(CustomNotification::new("notifications/claude/channel/permission_request",Some(json!({"request_id":"abcde","tool_name":"example","description":"example action","input_preview":"{}"}))))).await.unwrap();
    wait(|| {
        mm.requests("/api/v4/posts").iter().any(|r| {
            r.body["message"]
                .as_str()
                .unwrap_or("")
                .contains("yes abcde")
        })
    })
    .await;
    let mut verdict = post("stdio-verdict", 200);
    verdict.message = "no abcde".into();
    mm.send(&verdict);
    wait(|| probe.0.lock().unwrap().len() == 2).await;
    let n = probe.0.lock().unwrap()[1].clone();
    assert_eq!(n.method, "notifications/claude/channel/permission");
    assert_eq!(
        n.params.unwrap(),
        json!({"request_id":"abcde","behavior":"deny"})
    );
    client.cancel().await.unwrap();
}
#[tokio::test]
async fn ambient_proxy_environment_is_ignored() {
    let mm = Fake::new().await;
    let dir = tempdir();
    // A dead proxy: if the REST client honoured these, every call would fail
    // (and a plaintext proxy would see the bearer token).
    let dead_proxy = "http://127.0.0.1:9";
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mattermost-mcp"));
    command
        .env_clear()
        .env("MATTERMOST_URL", &mm.url)
        .env("MATTERMOST_BOT_TOKEN", "token-placeholder")
        .env("MATTERMOST_CHANNEL_ID", "channel-placeholder")
        .env("MATTERMOST_STATE_DIR", dir.path())
        .env("TMPDIR", dir.path())
        .env("MATTERMOST_PING_INTERVAL_MS", "0")
        .env("HTTP_PROXY", dead_proxy)
        .env("http_proxy", dead_proxy)
        .env("ALL_PROXY", dead_proxy)
        .env("all_proxy", dead_proxy);
    let client = tokio::time::timeout(
        Duration::from_secs(5),
        Probe::default().serve(TokioChildProcess::new(command).unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    let result = client
        .call_tool(
            CallToolRequestParams::new("post")
                .with_arguments(json!({"text":"direct"}).as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(result).unwrap()["content"][0]["text"],
        "sent"
    );
    assert_eq!(mm.requests("/api/v4/posts").len(), 1);
    client.cancel().await.unwrap();
}
#[test]
fn missing_configuration_exits_one_with_clear_stderr_and_clean_stdout() {
    let dir = tempdir();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_mattermost-mcp"))
        .env_clear()
        .env("MATTERMOST_STATE_DIR", dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("Missing required config: MATTERMOST_CHANNEL_ID")
    );
}
