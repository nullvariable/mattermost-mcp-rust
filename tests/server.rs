mod common;
use common::*;
use mattermost_mcp::{
    client::{Client, Posted},
    server::Server,
};
use rmcp::model::CustomNotification;
use serde_json::{Value, json};
use std::time::Duration;
fn text(result: rmcp::model::CallToolResult) -> String {
    serde_json::to_value(result).unwrap()["content"][0]["text"]
        .as_str()
        .unwrap()
        .into()
}
#[tokio::test]
async fn tools_use_real_rest_with_auth_bodies_limits_cache_and_errors() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let server = Server::new(Client::new(mm.config(dir.path(), 0)).unwrap());
    for name in ["reply", "post"] {
        for body in [json!({}), json!({"text":" \n "})] {
            let result = server.tool(name, body).await;
            assert_eq!(result.is_error, Some(true));
            assert_eq!(
                text(result),
                format!(
                    "error: {name} text is empty. Do not call the {name} tool with empty text — stay silent instead."
                )
            );
        }
    }
    assert!(mm.requests("/api/v4/posts").is_empty());
    assert_eq!(
        text(server.tool("post", json!({"text":"hello"})).await),
        "sent"
    );
    assert_eq!(
        text(
            server
                .tool(
                    "reply",
                    json!({"channel_id":"reply-channel","text":"reply"})
                )
                .await
        ),
        "sent"
    );
    let posts = mm.requests("/api/v4/posts");
    assert_eq!(
        posts[0].body,
        json!({"channel_id":"channel-placeholder","message":"hello"})
    );
    assert_eq!(posts[1].body["channel_id"], "reply-channel");
    assert_eq!(
        text(
            server
                .tool("react", json!({"post_id":"p1","emoji":":bookmark:"}))
                .await
        ),
        "reacted"
    );
    assert_eq!(
        mm.requests("/api/v4/reactions")[0].body,
        json!({"user_id":"bot-placeholder","post_id":"p1","emoji_name":"bookmark"})
    );
    assert_eq!(
        server.tool("react", json!({"post_id":"p1"})).await.is_error,
        Some(true)
    );
    *mm.state.posts.lock().unwrap() = vec![post("old", 100), post("new", 200)];
    assert!(
        text(server.tool("history", json!({"limit":999})).await).contains("alice: message old")
    );
    assert!(
        mm.requests("/api/v4/channels")[0]
            .path
            .ends_with("per_page=200")
    );
    server.tool("history", json!({})).await;
    server.tool("history", json!({"limit":-5})).await;
    server.tool("history", json!({"limit":2.9})).await;
    let req = mm.requests("/api/v4/channels");
    assert!(req[1].path.ends_with("per_page=50"));
    assert!(req[2].path.ends_with("per_page=1"));
    assert!(req[3].path.ends_with("per_page=2"));
    let mut other = post("other", 300);
    other.channel_id = "other-channel".into();
    mm.state.posts.lock().unwrap().push(other);
    let result = text(server.tool("search", json!({"query":" words "})).await);
    assert!(result.starts_with("2 match(es) for \"words\":\n"));
    assert!(!result.contains("message other"));
    server.tool("search", json!({"query":"again"})).await;
    assert_eq!(
        mm.requests("/api/v4/channels/channel-placeholder")
            .iter()
            .filter(|r| !r.path.contains("/posts"))
            .count(),
        1
    );
    assert_eq!(
        mm.requests("/api/v4/teams")[0].body,
        json!({"terms":"words","is_or_search":false})
    );
    assert_eq!(
        server.tool("search", json!({"query":" "})).await.is_error,
        Some(true)
    );
    *mm.state.fail.lock().unwrap() = Some("/posts".into());
    let error = server.tool("post", json!({"text":"failed"})).await;
    assert_eq!(error.is_error, Some(true));
    assert_eq!(text(error), "error: Mattermost returned HTTP 500");
    assert!(
        mm.state
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.auth == "Bearer token-placeholder")
    );
}
#[tokio::test]
async fn inbound_gating_precedes_claim_typing_and_permission_routing() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let mut config = mm.config(dir.path(), 0);
    config.inbound_prefix = "Follow the spec.".into();
    let client = Client::new(config.clone()).unwrap();
    client.bot_id().await.unwrap();
    let server = Server::new(client);
    let event = |p| Posted {
        post: p,
        sender_name: "alice".into(),
    };
    let mut system = post("system", 100);
    system.kind = "system_join_channel".into();
    assert!(server.inbound(event(system)).await.is_none());
    assert!(!config.dedup_dir.exists());
    std::fs::write(
        config.state_dir.join("access.json"),
        r#"{"policy":"allowlist","allowFrom":[]}"#,
    )
    .unwrap();
    assert!(server.inbound(event(post("denied", 100))).await.is_none());
    assert!(!config.dedup_dir.exists());
    std::fs::remove_file(config.state_dir.join("access.json")).unwrap();
    let n = server.inbound(event(post("chat", 100))).await.unwrap();
    assert_eq!(n.method, "notifications/claude/channel");
    assert_eq!(
        n.params.unwrap(),
        json!({"content":"Follow the spec.\n\nmessage chat","meta":{"channel_id":"channel-placeholder","post_id":"chat","user_id":"user-placeholder","username":"alice","ts":"1970-01-01T00:00:00.100Z"}})
    );
    assert!(server.inbound(event(post("chat", 100))).await.is_none());
    let mut p = post("verdict", 200);
    p.message = "yes ABCDE".into();
    let n = server.inbound(event(p)).await.unwrap();
    assert_eq!(n.method, "notifications/claude/channel/permission");
    assert_eq!(
        n.params.unwrap(),
        json!({"request_id":"abcde","behavior":"allow"})
    );
    server.stop_typing().await;
    assert!(mm.requests("/api/v4/users/bot-placeholder/typing").len() <= 2);
}
#[tokio::test]
async fn permission_request_posts_prompt_and_failure_is_nonfatal() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let server = Server::new(Client::new(mm.config(dir.path(), 0)).unwrap());
    let n = CustomNotification::new(
        "notifications/claude/channel/permission_request",
        Some(
            json!({"request_id":"abcde","tool_name":"example","description":"example action","input_preview":"{}"}),
        ),
    );
    server.permission_request(n.clone()).await;
    assert_eq!(
        mm.requests("/api/v4/posts")[0].body["message"],
        "🔒 Claude wants to run **example**: example action\n\nReply `yes abcde` or `no abcde`"
    );
    *mm.state.fail.lock().unwrap() = Some("/posts".into());
    server.permission_request(n).await;
}
#[tokio::test]
async fn typing_every_four_seconds_stops_at_five_minutes_and_on_all_write_tools() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let client = Client::new(mm.config(dir.path(), 0)).unwrap();
    client.bot_id().await.unwrap();
    let server = Server::new(client);
    server.start_typing().await;
    wait(|| {
        !mm.requests("/api/v4/users/bot-placeholder/typing")
            .is_empty()
    })
    .await;
    tokio::time::pause();
    // Yield real network readiness without advancing Tokio's paused clock.
    for second in 1..=76 {
        tokio::time::advance(Duration::from_secs(4)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        if second == 1 {
            assert!(mm.requests("/api/v4/users/bot-placeholder/typing").len() >= 2);
        }
    }
    let at_deadline = mm.requests("/api/v4/users/bot-placeholder/typing").len();
    assert_eq!(at_deadline, 75);
    tokio::time::advance(Duration::from_secs(12)).await;
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        mm.requests("/api/v4/users/bot-placeholder/typing").len(),
        at_deadline
    );
    tokio::time::resume();
    for tool in ["reply", "post", "react"] {
        let before = mm.requests("/api/v4/users/bot-placeholder/typing").len();
        server.start_typing().await;
        wait(|| mm.requests("/api/v4/users/bot-placeholder/typing").len() > before).await;
        server.tool(tool, Value::Null).await;
        let count = mm.requests("/api/v4/users/bot-placeholder/typing").len();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(8)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            mm.requests("/api/v4/users/bot-placeholder/typing").len(),
            count
        );
        tokio::time::resume();
    }
}
