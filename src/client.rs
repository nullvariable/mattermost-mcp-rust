use crate::{
    config::Config,
    inbound,
    state::{self, Delivered},
};
use anyhow::{Result, bail};
use futures_util::{SinkExt, StreamExt};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    net::TcpStream,
    sync::{OnceCell, mpsc},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Post {
    pub id: String,
    pub channel_id: String,
    pub user_id: String,
    #[serde(default)]
    pub message: String,
    pub create_at: i64,
    #[serde(default)]
    pub root_id: String,
    #[serde(default, rename = "type")]
    pub kind: String,
}
#[derive(Clone, Debug)]
pub struct Posted {
    pub post: Post,
    pub sender_name: String,
}
#[derive(Clone)]
pub struct Client {
    pub config: Arc<Config>,
    http: reqwest::Client,
    proxy: Option<std::net::SocketAddr>,
    bot: Arc<OnceCell<String>>,
    team: Arc<OnceCell<String>>,
}
impl Client {
    pub fn new(config: Config) -> Result<Self> {
        Self::with_proxy(config, None)
    }
    pub fn with_proxy(config: Config, proxy: Option<std::net::SocketAddr>) -> Result<Self> {
        let mut http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if let Some(address) = proxy {
            http = http.proxy(reqwest::Proxy::https(format!("http://{address}"))?);
        }
        Ok(Self {
            config: Arc::new(config),
            http: http.build()?,
            proxy,
            bot: Arc::new(OnceCell::new()),
            team: Arc::new(OnceCell::new()),
        })
    }
    async fn request(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let mut request = self
            .http
            .request(method, format!("{}/api/v4{path}", self.config.url))
            .bearer_auth(&self.config.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        // Do not include reqwest's URL or remote response body in diagnostics.
        let response = request
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Mattermost request failed"))?;
        if !response.status().is_success() {
            bail!("Mattermost returned HTTP {}", response.status().as_u16());
        }
        let bytes = response.bytes().await?;
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
    pub async fn bot_id(&self) -> Result<&str> {
        self.bot
            .get_or_try_init(|| async {
                let v = self.request(Method::GET, "/users/me", None).await?;
                v["id"]
                    .as_str()
                    .map(String::from)
                    .ok_or_else(|| anyhow::anyhow!("users/me missing id"))
            })
            .await
            .map(String::as_str)
    }
    pub async fn post(&self, channel: &str, text: &str) -> Result<()> {
        self.request(
            Method::POST,
            "/posts",
            Some(json!({"channel_id":channel,"message":text})),
        )
        .await?;
        Ok(())
    }
    pub async fn react(&self, post: &str, emoji: &str) -> Result<()> {
        let body = json!({
            "user_id": self.bot_id().await?,
            "post_id": post,
            "emoji_name": emoji.trim_matches(':'),
        });
        self.request(Method::POST, "/reactions", Some(body)).await?;
        Ok(())
    }
    pub async fn posts(&self, limit: f64) -> Result<Vec<Post>> {
        let limit = if !limit.is_finite() || limit.floor() == 0.0 {
            50.0
        } else {
            limit.floor().clamp(1.0, 200.0)
        };
        let v = self
            .request(
                Method::GET,
                &format!("/channels/{}/posts?per_page={limit}", self.config.channel),
                None,
            )
            .await?;
        Ok(parse_posts(&v))
    }
    pub async fn search(&self, terms: &str) -> Result<Vec<Post>> {
        let team_id = self
            .team
            .get_or_try_init(|| async {
                let v = self
                    .request(
                        Method::GET,
                        &format!("/channels/{}", self.config.channel),
                        None,
                    )
                    .await?;
                v["team_id"]
                    .as_str()
                    .map(String::from)
                    .ok_or_else(|| anyhow::anyhow!("channel missing team_id"))
            })
            .await?;
        let v = self
            .request(
                Method::POST,
                &format!("/teams/{team_id}/posts/search"),
                Some(json!({"terms":terms,"is_or_search":false})),
            )
            .await?;
        Ok(parse_posts(&v)
            .into_iter()
            .filter(|p| p.channel_id == self.config.channel)
            .collect())
    }
    pub async fn usernames(&self, posts: &[Post]) -> HashMap<String, String> {
        let ids = inbound::user_ids(posts);
        if ids.is_empty() {
            return HashMap::new();
        }
        let Ok(v) = self
            .request(Method::POST, "/users/ids", Some(json!(ids)))
            .await
        else {
            return HashMap::new();
        };
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|u| Some((u["id"].as_str()?.into(), u["username"].as_str()?.into())))
            .collect()
    }
    pub async fn typing(&self) {
        if let Some(bot) = self.bot.get() {
            let _ = self
                .request(
                    Method::POST,
                    &format!("/users/{bot}/typing"),
                    Some(json!({"channel_id":self.config.channel})),
                )
                .await;
        }
    }
    pub async fn run(&self, tx: mpsc::Sender<Posted>, stop: CancellationToken) {
        let work = async {
            let mut backoff = Backoff::default();
            let mut delivered = Delivered::default();
            let mut seq = 1_u64;
            loop {
                if self.bot_id().await.is_ok()
                    && let Ok((socket, _)) = self.connect_websocket().await
                {
                    backoff.reset();
                    tracing::info!("Mattermost websocket connected");
                    self.session(socket, &mut seq, &mut delivered, &tx).await;
                    // `session` consumed and dropped the sole socket owner. There is
                    // only one path to the delay below, even on simultaneous
                    // close/timeout.
                }
                tracing::warn!("Mattermost disconnected; retrying");
                tokio::time::sleep(backoff.next_delay()).await;
            }
        };
        tokio::select! { _ = stop.cancelled() => {}, _ = work => {} }
    }
    async fn connect_websocket(
        &self,
    ) -> Result<(
        WebSocketStream<MaybeTlsStream<TcpStream>>,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    )> {
        let url = websocket_url(&self.config.url);
        if let Some(address) = self.proxy {
            tokio::time::timeout(Duration::from_secs(30), async {
                let stream = crate::tailscale::transport::connect_proxy(address, &url).await?;
                Ok(tokio_tungstenite::client_async_tls(url, stream).await?)
            })
            .await
            .map_err(|_| anyhow::anyhow!("Mattermost WSS timed out"))?
        } else {
            Ok(connect_async(url).await?)
        }
    }
    /// Drives one connected socket until it is lost, then returns.
    async fn session(
        &self,
        mut socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
        seq: &mut u64,
        delivered: &mut Delivered,
        tx: &mpsc::Sender<Posted>,
    ) {
        let auth = json!({"seq":*seq,"action":"authentication_challenge","data":{"token":self.config.token}});
        *seq += 1;
        if socket
            .send(Message::Text(auth.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
        let backfill = self.backfill();
        tokio::pin!(backfill);
        let mut filling = true;
        let mut held = Vec::new();
        let keepalive = !self.config.ping_interval.is_zero();
        let period = if keepalive {
            self.config.ping_interval
        } else {
            Duration::from_secs(86400)
        };
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut awaiting = false;
        loop {
            tokio::select! {
                result = &mut backfill, if filling => {
                    filling = false;
                    self.deliver_backfill(result, delivered, tx).await;
                    for ev in std::mem::take(&mut held) { self.deliver(ev, delivered, tx).await; }
                }
                frame = socket.next() => {
                    awaiting = false;
                    match frame {
                        Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                        Some(Ok(frame)) => {
                            if let Some(ev) = parse_event(frame.to_text().unwrap_or(""), &self.config.channel) {
                                if filling { held.push(ev); } else { self.deliver(ev, delivered, tx).await; }
                            }
                        }
                    }
                }
                _ = ticks.tick(), if keepalive => {
                    if awaiting { break; }
                    awaiting = true;
                    let ping = json!({"seq":*seq,"action":"ping"});
                    *seq += 1;
                    if socket.send(Message::Text(ping.to_string().into())).await.is_err() { break; }
                }
            }
        }
        drop(socket);
        // Complete the snapshot before held live posts even if the socket
        // was lost; otherwise a newer live position could skip history.
        if filling {
            self.deliver_backfill(backfill.await, delivered, tx).await;
        }
        for ev in held {
            self.deliver(ev, delivered, tx).await;
        }
    }
    async fn deliver_backfill(
        &self,
        result: Result<Vec<Posted>>,
        delivered: &mut Delivered,
        tx: &mpsc::Sender<Posted>,
    ) {
        match result {
            Ok(events) => {
                for ev in events {
                    self.deliver(ev, delivered, tx).await;
                }
            }
            Err(_) => tracing::warn!("Mattermost backfill failed"),
        }
    }
    async fn backfill(&self) -> Result<Vec<Posted>> {
        let last = state::load(&self.config.state_file());
        let mut posts = self.posts(50.0).await?;
        let Some(last) = last else {
            if let Some(newest) = posts.first() {
                self.persist(newest);
            }
            return Ok(Vec::new());
        };
        posts.retain(|p| {
            p.create_at > last.create_at
                && p.id != last.post_id
                && self.bot.get() != Some(&p.user_id)
        });
        posts.sort_by_key(|p| p.create_at);
        let names = self.usernames(&posts).await;
        Ok(posts
            .into_iter()
            .map(|post| Posted {
                sender_name: names.get(&post.user_id).cloned().unwrap_or_default(),
                post,
            })
            .collect())
    }
    fn persist(&self, post: &Post) {
        if state::save(&self.config.state_file(), post).is_err() {
            tracing::warn!("Failed to persist last-seen position");
        }
    }
    async fn deliver(&self, ev: Posted, ids: &mut Delivered, tx: &mpsc::Sender<Posted>) {
        if self.bot.get() == Some(&ev.post.user_id) || !ids.insert(&ev.post.id) {
            return;
        }
        self.persist(&ev.post);
        let _ = tx.send(ev).await;
    }
}
/// `{base with a leading http(s) scheme swapped for ws(s)}/api/v4/websocket`.
fn websocket_url(base: &str) -> String {
    match base.get(..4) {
        Some(scheme) if scheme.eq_ignore_ascii_case("http") => {
            format!("ws{}/api/v4/websocket", &base[4..])
        }
        _ => format!("{base}/api/v4/websocket"),
    }
}
fn parse_posts(v: &Value) -> Vec<Post> {
    v["order"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|id| serde_json::from_value(v["posts"][id.as_str()?].clone()).ok())
        .collect()
}
pub fn parse_event(text: &str, channel: &str) -> Option<Posted> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v["event"] != "posted" || v["broadcast"]["channel_id"] != channel {
        return None;
    }
    let post: Post = serde_json::from_str(v["data"]["post"].as_str()?).ok()?;
    if post.channel_id != channel {
        return None;
    }
    Some(Posted {
        post,
        sender_name: v["data"]["sender_name"].as_str().unwrap_or("").into(),
    })
}
#[derive(Debug)]
pub struct Backoff {
    delay: Duration,
}
impl Default for Backoff {
    fn default() -> Self {
        Self {
            delay: Duration::from_secs(1),
        }
    }
}
impl Backoff {
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.delay;
        self.delay = (delay * 2).min(Duration::from_secs(30));
        delay
    }
}
