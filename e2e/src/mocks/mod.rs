pub mod cdp;
pub mod imap_smtp;
pub mod llm;
pub mod oauth_mail;
pub mod telegram_webhook;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::Router;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Manages an ephemeral `127.0.0.1:0` Axum server with graceful shutdown on `shutdown()` or `Drop`.
pub struct MockServer {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl MockServer {
    /// Binds `127.0.0.1:0`, spawns `axum::serve(listener, router).with_graceful_shutdown(...)`.
    pub async fn serve_axum(router: Router) -> anyhow::Result<Self> {
        crate::init_crypto();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let task = tokio::spawn(async move {
            let server = axum::serve(listener, router).with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            });
            let _ = server.await;
        });

        Ok(Self {
            addr,
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Returns `http://127.0.0.1:<port>` (no trailing slash).
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    /// Returns `ws://127.0.0.1:<port>` (no trailing slash).
    pub fn ws_base_url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.addr.port())
    }

    /// Triggers graceful oneshot shutdown and awaits server task exit.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Captured incoming HTTP request recorded by [`CanaryHttpServer`].
#[derive(Debug, Clone)]
pub struct CanaryRequest {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Default)]
struct CanaryState {
    requests: Vec<CanaryRequest>,
}

/// Ephemeral `127.0.0.1:0` HTTP sink used to verify SSRF protections never reach loopback targets.
pub struct CanaryHttpServer {
    server: MockServer,
    state: Arc<Mutex<CanaryState>>,
}

impl CanaryHttpServer {
    pub async fn start() -> anyhow::Result<Self> {
        let state = Arc::new(Mutex::new(CanaryState::default()));
        let router = Router::new()
            .fallback(canary_handler)
            .with_state(Arc::clone(&state));
        let server = MockServer::serve_axum(router).await?;
        Ok(Self { server, state })
    }

    pub fn addr(&self) -> SocketAddr {
        self.server.addr()
    }

    pub fn port(&self) -> u16 {
        self.server.port()
    }

    pub fn base_url(&self) -> String {
        self.server.base_url()
    }

    pub fn url(&self, path: &str) -> String {
        if path.starts_with('/') {
            format!("{}{}", self.base_url(), path)
        } else {
            format!("{}/{}", self.base_url(), path)
        }
    }

    pub fn request_count(&self) -> usize {
        self.state.lock().expect("canary state").requests.len()
    }

    pub fn requests(&self) -> Vec<CanaryRequest> {
        self.state.lock().expect("canary state").requests.clone()
    }

    pub fn clear(&self) {
        self.state.lock().expect("canary state").requests.clear();
    }

    pub async fn shutdown(self) {
        self.server.shutdown().await;
    }
}

async fn canary_handler(
    State(state): State<Arc<Mutex<CanaryState>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let mut header_map = BTreeMap::new();
    for (k, v) in headers.iter() {
        if let Ok(val) = v.to_str() {
            header_map.insert(k.as_str().to_ascii_lowercase(), val.to_string());
        }
    }
    let req = CanaryRequest {
        method: method.to_string(),
        path: uri.path().to_string(),
        query: uri.query().map(|q| q.to_string()),
        headers: header_map,
        body: body.to_vec(),
    };
    state.lock().expect("canary state").requests.push(req);
    (StatusCode::OK, "ok")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    #[tokio::test]
    async fn mock_server_serves_and_shuts_down_cleanly() {
        let router = Router::new().route("/ping", get(|| async { "pong" }));
        let srv = MockServer::serve_axum(router).await.expect("start");
        let base = srv.base_url();
        assert!(base.starts_with("http://127.0.0.1:"));
        assert_eq!(srv.ws_base_url(), format!("ws://127.0.0.1:{}", srv.port()));

        let client = reqwest::Client::new();
        let resp = client.get(format!("{base}/ping")).send().await.expect("get");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await.expect("text"), "pong");

        srv.shutdown().await;

        let err = client.get(format!("{base}/ping")).send().await;
        assert!(err.is_err(), "server should refuse connections after shutdown");
    }

    #[tokio::test]
    async fn mock_server_drop_stops_listener() {
        let router = Router::new().route("/health", get(|| async { "ok" }));
        let srv = MockServer::serve_axum(router).await.expect("start");
        let url = format!("{}/health", srv.base_url());
        let client = reqwest::Client::new();
        assert_eq!(
            client.get(&url).send().await.expect("get").status(),
            StatusCode::OK
        );
        drop(srv);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(client.get(&url).send().await.is_err());
    }

    #[tokio::test]
    async fn canary_server_records_requests() {
        let canary = CanaryHttpServer::start().await.expect("canary");
        assert_eq!(canary.request_count(), 0);
        let client = reqwest::Client::new();
        let resp = client
            .post(canary.url("/pwn?x=1"))
            .body("secret")
            .send()
            .await
            .expect("post");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(canary.request_count(), 1);
        let reqs = canary.requests();
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].path, "/pwn");
        assert_eq!(reqs[0].query.as_deref(), Some("x=1"));
        assert_eq!(reqs[0].body, b"secret");
        canary.clear();
        assert_eq!(canary.request_count(), 0);
        canary.shutdown().await;
    }
}
