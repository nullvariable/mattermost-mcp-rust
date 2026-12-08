use crate::{
    client::{Client, Posted},
    inbound, state,
};
use anyhow::{Result, bail};
use rmcp::{
    RoleServer, ServerHandler,
    model::*,
    service::{NotificationContext, RequestContext},
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::{
    sync::Mutex,
    task::JoinHandle,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Server {
    pub client: Client,
    typing: Arc<Mutex<Option<JoinHandle<()>>>>,
    notifications: Option<(
        tokio::sync::broadcast::Sender<CustomNotification>,
        tokio_util::sync::CancellationToken,
    )>,
}
impl Server {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            typing: Arc::default(),
            notifications: None,
        }
    }
    pub fn with_notifications(
        mut self,
        tx: tokio::sync::broadcast::Sender<CustomNotification>,
        stop: tokio_util::sync::CancellationToken,
    ) -> Self {
        self.notifications = Some((tx, stop));
        self
    }
    pub async fn stop_typing(&self) {
        if let Some(task) = self.typing.lock().await.take() {
            task.abort();
        }
    }
    pub async fn start_typing(&self) {
        let mut typing = self.typing.lock().await;
        if let Some(task) = typing.take() {
            task.abort();
        }
        let client = self.client.clone();
        *typing = Some(tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(300);
            let mut ticks = tokio::time::interval(Duration::from_secs(4));
            loop {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(deadline) => break,
                    _ = ticks.tick() => {
                        tokio::select! { _ = tokio::time::sleep_until(deadline) => break, _ = client.typing() => {} }
                    }
                }
            }
        }));
    }
    pub async fn inbound(&self, ev: Posted) -> Option<CustomNotification> {
        let p = ev.post;
        let config = &self.client.config;
        if inbound::suppressed(&p.kind, &config.system_events)
            || !inbound::allowed(&config.state_dir.join("access.json"), &p.user_id)
        {
            return None;
        }
        match state::claim(&config.dedup_dir, &p.id) {
            Ok(false) => return None,
            Err(_) => tracing::warn!("Disk dedupe unavailable; delivering best-effort"),
            _ => {}
        }
        self.start_typing().await;
        if let Some(verdict) = inbound::verdict(&p.message) {
            return Some(CustomNotification::new(
                "notifications/claude/channel/permission",
                Some(verdict),
            ));
        }
        Some(CustomNotification::new(
            "notifications/claude/channel",
            Some(json!({
                "content":inbound::prefix(&p.message,&config.inbound_prefix),
                "meta":{"channel_id":p.channel_id,"post_id":p.id,"user_id":p.user_id,"username":ev.sender_name,"ts":inbound::iso(p.create_at)}
            })),
        ))
    }
    pub async fn tool(&self, name: &str, args: Value) -> CallToolResult {
        if matches!(name, "reply" | "post" | "react") {
            self.stop_typing().await;
        }
        match self.dispatch(name, &args).await {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("error: {e}"))]),
        }
    }
    async fn dispatch(&self, name: &str, args: &Value) -> Result<String> {
        let string = |key: &str| args[key].as_str().unwrap_or("");
        match name {
            "reply" | "post" => {
                let text = string("text");
                if text.trim().is_empty() {
                    bail!(
                        "{name} text is empty. Do not call the {name} tool with empty text — stay silent instead."
                    );
                }
                let channel = if name == "reply" {
                    string("channel_id")
                } else {
                    &self.client.config.channel
                };
                if channel.is_empty() {
                    bail!("reply requires channel_id");
                }
                self.client.post(channel, text).await?;
                Ok("sent".into())
            }
            "react" => {
                let (post_id, emoji) = (string("post_id"), string("emoji"));
                if post_id.is_empty() || emoji.is_empty() {
                    bail!("react requires both post_id and emoji");
                }
                self.client.react(post_id, emoji).await?;
                Ok("reacted".into())
            }
            "history" => {
                let limit = args["limit"].as_f64().unwrap_or(50.0);
                let posts = self.client.posts(limit).await?;
                let names = self.client.usernames(&posts).await;
                Ok(inbound::format_posts(&posts, &names))
            }
            "search" => {
                let query = string("query").trim();
                if query.is_empty() {
                    bail!("search requires a non-empty query");
                }
                let posts = self.client.search(query).await?;
                let names = self.client.usernames(&posts).await;
                Ok(format!(
                    "{} match(es) for \"{query}\":\n{}",
                    posts.len(),
                    inbound::format_posts(&posts, &names)
                ))
            }
            _ => bail!("unknown tool: {name}"),
        }
    }
    pub async fn permission_request(&self, notification: CustomNotification) {
        if notification.method != "notifications/claude/channel/permission_request" {
            return;
        }
        let Some(p) = notification.params else {
            return;
        };
        let (Some(id), Some(tool), Some(description), Some(_)) = (
            p["request_id"].as_str(),
            p["tool_name"].as_str(),
            p["description"].as_str(),
            p["input_preview"].as_str(),
        ) else {
            return;
        };
        let prompt = format!(
            "🔒 Claude wants to run **{tool}**: {description}\n\nReply `yes {id}` or `no {id}`"
        );
        if self
            .client
            .post(&self.client.config.channel, &prompt)
            .await
            .is_err()
        {
            tracing::warn!("Permission prompt could not be posted");
        }
    }
}
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        serde_json::from_value(json!({"protocolVersion":"2025-03-26","serverInfo":{"name":"mattermost","version":"0.1.0"},"capabilities":{"tools":{},"experimental":{"claude/channel":{},"claude/channel/permission":{}}},"instructions":include_str!("instructions.txt")})).expect("static MCP configuration")
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        Ok(serde_json::from_value(
            json!({"tools":serde_json::from_str::<Value>(include_str!("tools.json")).unwrap()}),
        )
        .unwrap())
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        Ok(self
            .tool(&request.name, json!(request.arguments.unwrap_or_default()))
            .await
            .into())
    }
    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        if let Some((tx, stop)) = &self.notifications {
            let mut rx = tx.subscribe();
            let stop = stop.clone();
            tokio::spawn(async move {
                let mut closed_check = tokio::time::interval(Duration::from_secs(1));
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = closed_check.tick() => { if context.peer.is_transport_closed() { break; } },
                        message = rx.recv() => match message {
                            Ok(n) => { if context.peer.send_notification(ServerNotification::CustomNotification(n)).await.is_err() { break; } },
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => { tracing::warn!("[tsnet] slow notification consumer lost events"); },
                            Err(_) => break,
                        }
                    }
                }
            });
        }
    }
    async fn on_custom_notification(
        &self,
        notification: CustomNotification,
        _: NotificationContext<RoleServer>,
    ) {
        self.permission_request(notification).await;
    }
}
