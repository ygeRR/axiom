use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::broadcast;

use super::MockServer;

#[derive(Debug, Clone)]
pub struct RecordedCdpEval {
    pub page_id: String,
    pub expression: String,
}

#[derive(Debug, Clone)]
pub struct RecordedCdpCall {
    pub page_id: String,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone)]
struct NetworkStub {
    request_id: String,
    url: String,
    status: u16,
    body_json: String,
}

struct MockCdpState {
    base_url: String,
    ws_base_url: String,
    network_bodies: BTreeMap<String, NetworkStub>,
    on_enable_responses: Vec<NetworkStub>,
    eval_rules: Vec<(String, Value)>,
    recorded_evals: Vec<RecordedCdpEval>,
    recorded_calls: Vec<RecordedCdpCall>,
    event_tx: broadcast::Sender<String>,
}

impl MockCdpState {
    fn new() -> Self {
        let (event_tx, _) = broadcast::channel(128);
        Self {
            base_url: String::new(),
            ws_base_url: String::new(),
            network_bodies: BTreeMap::new(),
            on_enable_responses: Vec::new(),
            eval_rules: Vec::new(),
            recorded_evals: Vec::new(),
            recorded_calls: Vec::new(),
            event_tx,
        }
    }
}

pub struct MockCdpServer {
    server: MockServer,
    state: Arc<Mutex<MockCdpState>>,
}

impl MockCdpServer {
    pub async fn start() -> anyhow::Result<Self> {
        let state = Arc::new(Mutex::new(MockCdpState::new()));
        let router = Router::new()
            .route("/json/version", get(cdp_json_version))
            .route("/json/list", get(cdp_json_list))
            .route("/json", get(cdp_json_list))
            .route("/devtools/page/{id}", get(cdp_ws_page))
            .route("/devtools/browser/{id}", get(cdp_ws_browser))
            .with_state(Arc::clone(&state));
        let server = MockServer::serve_axum(router).await?;
        {
            let mut st = state.lock().expect("cdp state");
            st.base_url = server.base_url();
            st.ws_base_url = server.ws_base_url();
        }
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

    pub fn page_ws_url(&self, page_id: &str) -> String {
        format!("{}/devtools/page/{page_id}", self.server.ws_base_url())
    }

    pub async fn shutdown(self) {
        self.server.shutdown().await;
    }

    /// Registers a response body returned by `Network.getResponseBody` and emits
    /// `Network.responseReceived` + `Network.loadingFinished` over active CDP WebSockets.
    pub fn push_network_response(
        &self,
        request_id: impl Into<String>,
        url: impl Into<String>,
        status: u16,
        body_json: impl Into<String>,
    ) {
        let stub = NetworkStub {
            request_id: request_id.into(),
            url: url.into(),
            status,
            body_json: body_json.into(),
        };
        let tx = {
            let mut st = self.state.lock().expect("cdp state");
            st.network_bodies.insert(stub.request_id.clone(), stub.clone());
            st.event_tx.clone()
        };
        for ev in build_network_events(&stub) {
            let _ = tx.send(ev);
        }
    }

    /// Pre-queues a `Network.responseReceived` payload emitted automatically when client sends `Network.enable`.
    pub fn queue_on_enable_response(
        &self,
        request_id: impl Into<String>,
        url: impl Into<String>,
        status: u16,
        body_json: impl Into<String>,
    ) {
        let stub = NetworkStub {
            request_id: request_id.into(),
            url: url.into(),
            status,
            body_json: body_json.into(),
        };
        let mut st = self.state.lock().expect("cdp state");
        st.network_bodies.insert(stub.request_id.clone(), stub.clone());
        st.on_enable_responses.push(stub);
    }

    /// Scripts the return value (`result.value`) for `Runtime.evaluate` calls matching
    /// `expr_substring` (or default if empty).
    pub fn set_eval_result(&self, expr_substring: impl Into<String>, value: Value) {
        let key = expr_substring.into();
        let mut st = self.state.lock().expect("cdp state");
        if let Some(existing) = st.eval_rules.iter_mut().find(|(k, _)| *k == key) {
            existing.1 = value;
        } else {
            st.eval_rules.push((key, value));
        }
    }

    pub fn recorded_evaluations(&self) -> Vec<RecordedCdpEval> {
        self.state.lock().expect("cdp state").recorded_evals.clone()
    }

    pub fn recorded_calls(&self) -> Vec<RecordedCdpCall> {
        self.state.lock().expect("cdp state").recorded_calls.clone()
    }

    pub fn clear_recorded(&self) {
        let mut st = self.state.lock().expect("cdp state");
        st.recorded_evals.clear();
        st.recorded_calls.clear();
    }
}

fn build_network_events(stub: &NetworkStub) -> [String; 2] {
    let resp_ev = json!({
        "method": "Network.responseReceived",
        "params": {
            "requestId": stub.request_id,
            "loaderId": "loader-1",
            "timestamp": 1.0,
            "type": "XHR",
            "response": {
                "url": stub.url,
                "status": stub.status,
                "statusText": "OK",
                "headers": { "Content-Type": "application/json" },
                "mimeType": "application/json"
            }
        }
    })
    .to_string();

    let fin_ev = json!({
        "method": "Network.loadingFinished",
        "params": {
            "requestId": stub.request_id,
            "timestamp": 1.01,
            "encodedDataLength": stub.body_json.len()
        }
    })
    .to_string();

    [resp_ev, fin_ev]
}

async fn cdp_json_version(State(state): State<Arc<Mutex<MockCdpState>>>) -> Json<Value> {
    let ws_base = state.lock().expect("cdp state").ws_base_url.clone();
    Json(json!({
        "Browser": "Chrome/130.0.0.0",
        "Protocol-Version": "1.3",
        "User-Agent": "Mozilla/5.0 AxiomMockChrome",
        "V8-Version": "13.0.0.0",
        "WebKit-Version": "537.36",
        "webSocketDebuggerUrl": format!("{ws_base}/devtools/browser/mock-browser")
    }))
}

async fn cdp_json_list(State(state): State<Arc<Mutex<MockCdpState>>>) -> Json<Value> {
    let ws_base = state.lock().expect("cdp state").ws_base_url.clone();
    Json(json!([{
        "description": "",
        "devtoolsFrontendUrl": "",
        "id": "owa-1",
        "title": "Outlook - Mail",
        "type": "page",
        "url": "https://outlook.office.com/mail/",
        "webSocketDebuggerUrl": format!("{ws_base}/devtools/page/owa-1")
    }]))
}

async fn cdp_ws_page(
    State(state): State<Arc<Mutex<MockCdpState>>>,
    Path(id): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |socket| handle_cdp_ws(socket, id, state))
}

async fn cdp_ws_browser(
    State(state): State<Arc<Mutex<MockCdpState>>>,
    Path(id): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |socket| handle_cdp_ws(socket, format!("browser:{id}"), state))
}

async fn handle_cdp_ws(socket: WebSocket, page_id: String, state: Arc<Mutex<MockCdpState>>) {
    let (mut sender, mut receiver) = socket.split();
    let mut rx = state.lock().expect("cdp state").event_tx.subscribe();
    let (direct_tx, mut direct_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    let write_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(msg) = direct_rx.recv() => {
                    if sender.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
                ev = rx.recv() => {
                    match ev {
                        Ok(txt) => {
                            if sender.send(Message::Text(txt.into())).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        let Ok(text) = msg.to_text() else {
            continue;
        };
        let Ok(req) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        let id = req.get("id").cloned().unwrap_or(json!(0));
        let method = req
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .to_string();
        let params = req.get("params").cloned().unwrap_or(json!({}));

        let (reply_json, extra_events) = {
            let mut st = state.lock().expect("cdp state");
            st.recorded_calls.push(RecordedCdpCall {
                page_id: page_id.clone(),
                method: method.clone(),
                params: params.clone(),
            });

            match method.as_str() {
                "Target.getTargets" => (
                    json!({
                        "id": id,
                        "result": {
                            "targetInfos": [{
                                "targetId": "owa-1",
                                "type": "page",
                                "title": "Outlook - Mail",
                                "url": "https://outlook.office.com/mail/",
                                "attached": false
                            }]
                        }
                    }),
                    Vec::new(),
                ),
                "Target.attachToTarget" => (
                    json!({
                        "id": id,
                        "result": { "sessionId": "session-owa-1" }
                    }),
                    Vec::new(),
                ),
                "Network.enable" => {
                    let mut evs = Vec::new();
                    for stub in &st.on_enable_responses {
                        evs.extend(build_network_events(stub));
                    }
                    (json!({ "id": id, "result": {} }), evs)
                }
                "Page.navigate" => (
                    json!({
                        "id": id,
                        "result": { "frameId": "frame-1" }
                    }),
                    Vec::new(),
                ),
                "Runtime.evaluate" => {
                    let expr = params
                        .get("expression")
                        .and_then(|e| e.as_str())
                        .unwrap_or_default()
                        .to_string();
                    st.recorded_evals.push(RecordedCdpEval {
                        page_id: page_id.clone(),
                        expression: expr.clone(),
                    });
                    let matched = st
                        .eval_rules
                        .iter()
                        .filter(|(sub, _)| !sub.is_empty() && expr.contains(sub.as_str()))
                        .max_by_key(|(sub, _)| sub.len())
                        .map(|(_, val)| val.clone())
                        .or_else(|| {
                            st.eval_rules
                                .iter()
                                .find(|(sub, _)| sub.is_empty())
                                .map(|(_, val)| val.clone())
                        })
                        .unwrap_or(Value::Null);
                    let val_type = match &matched {
                        Value::String(_) => "string",
                        Value::Number(_) => "number",
                        Value::Bool(_) => "boolean",
                        Value::Null => "undefined",
                        _ => "object",
                    };
                    (
                        json!({
                            "id": id,
                            "result": {
                                "result": {
                                    "type": val_type,
                                    "value": matched
                                }
                            }
                        }),
                        Vec::new(),
                    )
                }
                "Network.getResponseBody" => {
                    let req_id = params
                        .get("requestId")
                        .and_then(|r| r.as_str())
                        .unwrap_or_default();
                    if let Some(stub) = st.network_bodies.get(req_id) {
                        (
                            json!({
                                "id": id,
                                "result": {
                                    "body": stub.body_json,
                                    "base64Encoded": false
                                }
                            }),
                            Vec::new(),
                        )
                    } else {
                        (
                            json!({
                                "id": id,
                                "error": {
                                    "code": -32000,
                                    "message": "No resource with given identifier found"
                                }
                            }),
                            Vec::new(),
                        )
                    }
                }
                _ => (json!({ "id": id, "result": {} }), Vec::new()),
            }
        };

        if direct_tx.send(reply_json.to_string()).is_err() {
            break;
        }
        for ev in extra_events {
            let _ = direct_tx.send(ev);
        }
    }

    write_task.abort();
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    #[tokio::test]
    async fn cdp_http_discovery_ws_network_and_runtime_evaluate() {
        let srv = MockCdpServer::start().await.expect("start cdp");
        srv.set_eval_result("document.title", json!("Outlook Web"));
        srv.queue_on_enable_response(
            "req-1",
            "https://outlook.office.com/owa/service.svc?action=FindItem",
            200,
            r#"{"Items":[{"Subject":"OWA Invoice"}]}"#,
        );

        let client = reqwest::Client::new();
        let ver: Value = client
            .get(format!("{}/json/version", srv.base_url()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(ver["webSocketDebuggerUrl"]
            .as_str()
            .unwrap()
            .starts_with("ws://127.0.0.1:"));

        let list: Value = client
            .get(format!("{}/json/list", srv.base_url()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list[0]["id"], "owa-1");

        let (mut ws, _) = tokio_tungstenite::connect_async(srv.page_ws_url("owa-1"))
            .await
            .expect("ws connect");

        // Network.enable triggers reply + queued Network.responseReceived + loadingFinished
        ws.send(WsMsg::Text(
            json!({"id": 1, "method": "Network.enable", "params": {}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();

        let mut got_resp_received = false;
        for _ in 0..3 {
            let frame = ws.next().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if v.get("method").and_then(|m| m.as_str()) == Some("Network.responseReceived") {
                got_resp_received = true;
            }
        }
        assert!(got_resp_received);

        // Network.getResponseBody
        ws.send(WsMsg::Text(
            json!({"id": 2, "method": "Network.getResponseBody", "params": {"requestId": "req-1"}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let body_msg = ws.next().await.unwrap().unwrap();
        let body_val: Value = serde_json::from_str(body_msg.to_text().unwrap()).unwrap();
        assert!(body_val["result"]["body"]
            .as_str()
            .unwrap()
            .contains("OWA Invoice"));

        // Runtime.evaluate capture
        ws.send(WsMsg::Text(
            json!({"id": 3, "method": "Runtime.evaluate", "params": {"expression": "document.title"}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let eval_msg = ws.next().await.unwrap().unwrap();
        let eval_val: Value = serde_json::from_str(eval_msg.to_text().unwrap()).unwrap();
        assert_eq!(eval_val["result"]["result"]["value"], "Outlook Web");
        assert_eq!(srv.recorded_evaluations().len(), 1);

        // Live push_network_response over active WS
        srv.push_network_response("req-2", "https://outlook.office.com/send", 200, r#"{"ok":true}"#);
        let pushed = ws.next().await.unwrap().unwrap();
        let pushed_val: Value = serde_json::from_str(pushed.to_text().unwrap()).unwrap();
        assert_eq!(pushed_val["method"], "Network.responseReceived");
        assert_eq!(pushed_val["params"]["requestId"], "req-2");

        let _ = ws.close(None).await;
        srv.shutdown().await;
    }
}
