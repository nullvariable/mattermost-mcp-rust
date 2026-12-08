use super::{auth, transport::LocalApi};
use crate::server::Server;
use anyhow::Result;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use std::{collections::HashMap, sync::Arc};
use tokio::{net::TcpListener, sync::Mutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

struct Backend {
    api: LocalApi,
    rules: Vec<String>,
    owners: Mutex<HashMap<String, String>>,
    // Serialize only session creation, making the cap atomic across initializers.
    creation: Mutex<()>,
    sdk: StreamableHttpService<Server, LocalSessionManager>,
}
impl Backend {
    async fn handle(&self, mut req: Request) -> Response {
        let source = if req.headers().get_all("x-forwarded-for").iter().count() == 1 {
            req.headers()
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse().ok())
        } else {
            None
        };
        let identity = async {
            let ip = source.ok_or_else(|| anyhow::anyhow!("Invalid source"))?;
            let i = self.api.whois(ip).await?;
            anyhow::ensure!(auth::allowed(&i, &self.rules), "Not allowed");
            Ok::<_, anyhow::Error>(i)
        }
        .await;
        let Ok(identity) = identity else {
            tracing::warn!("[tsnet] inbound denied: unknown or disallowed tailnet identity");
            return StatusCode::FORBIDDEN.into_response();
        };
        if req.uri().path() != "/mcp" {
            return StatusCode::NOT_FOUND.into_response();
        }
        if req.headers().contains_key("origin") {
            return StatusCode::FORBIDDEN.into_response();
        }
        let session = match req.headers().get("mcp-session-id") {
            Some(v) => match v.to_str() {
                Ok(s) => Some(s.to_owned()),
                Err(_) => return StatusCode::NOT_FOUND.into_response(),
            },
            None => None,
        };
        if let Some(ref id) = session {
            if self.owners.lock().await.get(id) != Some(&identity.id) {
                return StatusCode::NOT_FOUND.into_response();
            }
        } else if req.method() != Method::POST {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let method = req.method().clone();
        // Bound chunked bodies too, before SDK dispatch or a creation reservation.
        if method == Method::POST {
            let (parts, body) = req.into_parts();
            let bytes = match tokio::time::timeout(
                std::time::Duration::from_secs(30),
                to_bytes(body, 1024 * 1024),
            )
            .await
            {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(_)) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
                Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
            };
            // This endpoint uses stateful MCP, as the locked reference does.
            if session.is_none() {
                let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                if v["method"] != "initialize" {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                if !["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"]
                    .contains(&v["params"]["protocolVersion"].as_str().unwrap_or(""))
                {
                    return StatusCode::BAD_REQUEST.into_response();
                }
            }
            req = Request::from_parts(parts, Body::from(bytes));
        }
        let _creation = if session.is_none() {
            Some(self.creation.lock().await)
        } else {
            None
        };
        if session.is_none() && self.owners.lock().await.len() >= 128 {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let response = self.sdk.handle(req).await;
        if let Some(id) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            self.owners.lock().await.insert(id.into(), identity.id);
        }
        if method == Method::DELETE
            && response.status().is_success()
            && let Some(id) = session
        {
            self.owners.lock().await.remove(&id);
        }
        response.map(Body::new)
    }
}
pub struct Listener {
    pub port: u16,
    stop: CancellationToken,
    task: JoinHandle<()>,
}
impl Listener {
    pub async fn start(api: LocalApi, rules: Vec<String>, server: Server) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let stop = CancellationToken::new();
        let mut config = StreamableHttpServerConfig::default()
            .with_cancellation_token(stop.clone())
            .with_max_request_body_bytes(1024 * 1024);
        // Serve retains the external Host. Authentication and Origin checks above
        // are mandatory; SDK's loopback-only Host default would reject Serve.
        config.allowed_hosts.clear();
        let backend = Arc::new(Backend {
            api,
            rules,
            owners: Mutex::default(),
            creation: Mutex::new(()),
            sdk: StreamableHttpService::new(
                move || Ok(server.clone()),
                Arc::new(LocalSessionManager::default()),
                config,
            ),
        });
        let app = Router::new().fallback(any(move |req: Request| {
            let backend = backend.clone();
            async move { backend.handle(req).await }
        }));
        let cancel = stop.clone();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(cancel.cancelled_owned())
                .await;
        });
        Ok(Self { port, stop, task })
    }
    pub async fn close(&mut self) {
        self.stop.cancel();
        if tokio::time::timeout(std::time::Duration::from_secs(2), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = (&mut self.task).await;
        }
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.cancel();
        self.task.abort();
    }
}
