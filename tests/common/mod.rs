#![allow(dead_code)]
use axum::{
    Json, Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
};
use mattermost_mcp::{
    client::{Client, Post, Posted},
    config::Config,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Semaphore, broadcast, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

pub fn tempdir() -> tempfile::TempDir {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("test-state");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::tempdir_in(root).unwrap()
}
pub fn post(id: &str, at: i64) -> Post {
    Post {
        id: id.into(),
        channel_id: "channel-placeholder".into(),
        user_id: "user-placeholder".into(),
        message: format!("message {id}"),
        create_at: at,
        root_id: String::new(),
        kind: String::new(),
    }
}
pub fn frame(p: &Post) -> String {
    json!({"event":"posted","broadcast":{"channel_id":p.channel_id},"data":{"post":serde_json::to_string(p).unwrap(),"sender_name":"alice"}}).to_string()
}
#[derive(Clone, Debug)]
pub struct Request {
    pub method: Method,
    pub path: String,
    pub body: Value,
    pub auth: String,
}
pub struct FakeState {
    pub posts: Mutex<Vec<Post>>,
    pub requests: Mutex<Vec<Request>>,
    pub frames: Mutex<Vec<Value>>,
    pub connections: AtomicUsize,
    pub attempts: Mutex<Vec<tokio::time::Instant>>,
    pub active: AtomicUsize,
    pub max_active: AtomicUsize,
    pub pings: AtomicUsize,
    pub answer: AtomicBool,
    pub arbitrary_answer: AtomicBool,
    pub fail: Mutex<Option<String>>,
    pub gate: Semaphore,
    pub hold: AtomicBool,
    pub backfills: AtomicUsize,
    pub tx: broadcast::Sender<Message>,
}
pub struct Fake {
    pub state: Arc<FakeState>,
    pub url: String,
    task: JoinHandle<()>,
}
impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fake {
    pub async fn new() -> Self {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(FakeState {
            posts: Mutex::default(),
            requests: Mutex::default(),
            frames: Mutex::default(),
            connections: AtomicUsize::new(0),
            attempts: Mutex::default(),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            pings: AtomicUsize::new(0),
            answer: AtomicBool::new(true),
            arbitrary_answer: AtomicBool::new(false),
            fail: Mutex::default(),
            gate: Semaphore::new(0),
            hold: AtomicBool::new(false),
            backfills: AtomicUsize::new(0),
            tx: broadcast::channel(1024).0,
        });
        let router = Router::new()
            .route("/api/v4/websocket", get(upgrade))
            .fallback(rest)
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self { state, url, task }
    }
    pub fn config(&self, dir: &std::path::Path, ping: u64) -> Config {
        Config {
            url: self.url.clone(),
            token: "token-placeholder".into(),
            channel: "channel-placeholder".into(),
            state_dir: dir.into(),
            dedup_dir: dir.join("dedup"),
            ping_interval: Duration::from_millis(ping),
            system_events: String::new(),
            inbound_prefix: String::new(),
        }
    }
    pub fn send(&self, post: &Post) {
        let _ = self.state.tx.send(Message::Text(frame(post).into()));
    }
    pub fn close(&self) {
        let _ = self.state.tx.send(Message::Close(None));
    }
    pub fn requests(&self, path: &str) -> Vec<Request> {
        self.state
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path.starts_with(path))
            .cloned()
            .collect()
    }
    pub async fn start(&self, config: Config) -> Running {
        let client = Client::new(config).unwrap();
        let (tx, rx) = mpsc::channel(1024);
        let stop = CancellationToken::new();
        let worker_stop = stop.clone();
        let task = tokio::spawn(async move {
            client.run(tx, worker_stop).await;
        });
        wait(|| self.state.connections.load(Ordering::SeqCst) > 0).await;
        Running { rx, stop, task }
    }
}
pub struct Running {
    pub rx: mpsc::Receiver<Posted>,
    stop: CancellationToken,
    task: JoinHandle<()>,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.stop.cancel();
        self.task.abort();
    }
}
impl Running {
    pub async fn receive(&mut self) -> Posted {
        tokio::time::timeout(Duration::from_secs(3), self.rx.recv())
            .await
            .unwrap()
            .unwrap()
    }
    pub async fn quiet(&mut self) {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), self.rx.recv())
                .await
                .is_err()
        );
    }
}
pub async fn wait(mut f: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition timed out");
}
async fn upgrade(State(s): State<Arc<FakeState>>, ws: WebSocketUpgrade) -> Response {
    s.attempts.lock().unwrap().push(tokio::time::Instant::now());
    if s.fail.lock().unwrap().as_deref() == Some("websocket") {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    ws.on_upgrade(move |socket| websocket(s, socket))
}
async fn websocket(s: Arc<FakeState>, mut ws: WebSocket) {
    let mut rx = s.tx.subscribe();
    s.connections.fetch_add(1, Ordering::SeqCst);
    let active = s.active.fetch_add(1, Ordering::SeqCst) + 1;
    s.max_active.fetch_max(active, Ordering::SeqCst);
    loop {
        tokio::select! {
            frame=rx.recv()=> {let Ok(frame)=frame else {break;}; if ws.send(frame).await.is_err(){break;}}
            frame=ws.recv()=> {
                let Some(Ok(Message::Text(text)))=frame else {break;};
                let v:Value=serde_json::from_str(&text).unwrap();
                s.frames.lock().unwrap().push(v.clone());
                if v["action"]=="ping" {
                    s.pings.fetch_add(1,Ordering::SeqCst);
                    if s.answer.load(Ordering::SeqCst) {
                        let answer=if s.arbitrary_answer.load(Ordering::SeqCst) {"not json".into()} else {json!({"status":"OK","seq_reply":v["seq"]}).to_string()};
                        if ws.send(Message::Text(answer.into())).await.is_err(){break;}
                    }
                }
            }
        }
    }
    s.active.fetch_sub(1, Ordering::SeqCst);
}
async fn rest(
    State(s): State<Arc<FakeState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    s.requests.lock().unwrap().push(Request {
        method: method.clone(),
        path: uri.to_string(),
        body: value,
        auth: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .into(),
    });
    let path = uri.path();
    if s.fail
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|p| path.contains(p))
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if path.ends_with("/users/me") {
        return Json(json!({"id":"bot-placeholder"})).into_response();
    }
    if path.ends_with("/posts") && method == Method::GET || path.ends_with("/posts/search") {
        let mut posts = s.posts.lock().unwrap().clone();
        posts.sort_by_key(|p| std::cmp::Reverse(p.create_at));
        if method == Method::GET {
            s.backfills.fetch_add(1, Ordering::SeqCst);
            if s.hold.load(Ordering::SeqCst) {
                s.gate.acquire().await.unwrap().forget();
            }
        }
        return Json(json!({"order":posts.iter().map(|p|&p.id).collect::<Vec<_>>(),"posts":posts.iter().map(|p|(p.id.clone(),json!(p))).collect::<serde_json::Map<_,_>>()})).into_response();
    }
    if path.ends_with("/users/ids") {
        return Json(json!([{"id":"user-placeholder","username":"alice"}])).into_response();
    }
    if path == "/api/v4/channels/channel-placeholder" {
        return Json(json!({"team_id":"team-placeholder"})).into_response();
    }
    Json(json!({})).into_response()
}
