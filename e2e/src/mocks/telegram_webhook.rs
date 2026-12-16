use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use super::MockServer;

#[derive(Debug, Clone)]
pub struct RecordedTelegramMessage {
    pub token: String,
    pub chat_id: String,
    pub text: String,
    pub parse_mode: Option<String>,
    pub reply_markup: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct RecordedTelegramDocument {
    pub token: String,
    pub chat_id: String,
    pub caption: Option<String>,
    pub filename: String,
    pub content_type: Option<String>,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct RecordedCallbackAnswer {
    pub token: String,
    pub callback_query_id: String,
    pub text: Option<String>,
    pub show_alert: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct RecordedEditedMessage {
    pub token: String,
    pub chat_id: String,
    pub message_id: i64,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct CapturedWebhookRequest {
    pub kind: String,
    pub id: String,
    pub method: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

struct MockTelegramWebhookState {
    next_update_id: i64,
    next_message_id: i64,
    updates: VecDeque<(i64, Value)>,
    telegram_error: Option<(u16, String)>,
    webhook_error: Option<(u16, String)>,
    sent_messages: Vec<RecordedTelegramMessage>,
    sent_documents: Vec<RecordedTelegramDocument>,
    callback_answers: Vec<RecordedCallbackAnswer>,
    edited_messages: Vec<RecordedEditedMessage>,
    chat_actions: Vec<(String, String)>,
    captured_webhooks: Vec<CapturedWebhookRequest>,
}

impl Default for MockTelegramWebhookState {
    fn default() -> Self {
        Self {
            next_update_id: 1,
            next_message_id: 100,
            updates: VecDeque::new(),
            telegram_error: None,
            webhook_error: None,
            sent_messages: Vec::new(),
            sent_documents: Vec::new(),
            callback_answers: Vec::new(),
            edited_messages: Vec::new(),
            chat_actions: Vec::new(),
            captured_webhooks: Vec::new(),
        }
    }
}

pub struct MockTelegramWebhookServer {
    server: MockServer,
    state: Arc<Mutex<MockTelegramWebhookState>>,
}

impl MockTelegramWebhookServer {
    pub async fn start() -> anyhow::Result<Self> {
        let state = Arc::new(Mutex::new(MockTelegramWebhookState::default()));
        let router = Router::new()
            .route("/webhooks/{kind}/{id}", any(handle_webhook))
            .route("/{bot_segment}/getMe", get(tg_get_me).post(tg_get_me))
            .route(
                "/{bot_segment}/getUpdates",
                get(tg_get_updates_get).post(tg_get_updates_post),
            )
            .route("/{bot_segment}/sendMessage", post(tg_send_message))
            .route(
                "/{bot_segment}/sendDocument",
                post(tg_send_document).layer(DefaultBodyLimit::max(25 * 1024 * 1024)),
            )
            .route("/{bot_segment}/sendChatAction", post(tg_send_chat_action))
            .route(
                "/{bot_segment}/answerCallbackQuery",
                post(tg_answer_callback_query),
            )
            .route("/{bot_segment}/editMessageText", post(tg_edit_message_text))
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

    pub fn webhook_url(&self, kind: &str, id: &str) -> String {
        format!("{}/webhooks/{kind}/{id}", self.server.base_url())
    }

    pub async fn shutdown(self) {
        self.server.shutdown().await;
    }

    // ── Telegram Update Queue ──
    pub fn push_text_message(
        &self,
        chat_id: i64,
        from_id: i64,
        username: &str,
        text: &str,
    ) -> i64 {
        let mut st = self.state.lock().expect("tg state");
        let uid = st.next_update_id;
        st.next_update_id += 1;
        let msg_id = st.next_message_id;
        st.next_message_id += 1;
        let update = json!({
            "update_id": uid,
            "message": {
                "message_id": msg_id,
                "from": {
                    "id": from_id,
                    "is_bot": false,
                    "first_name": username,
                    "username": username
                },
                "chat": {
                    "id": chat_id,
                    "type": "private",
                    "username": username
                },
                "date": 1733400000i64,
                "text": text
            }
        });
        st.updates.push_back((uid, update));
        uid
    }

    pub fn push_callback_query(
        &self,
        chat_id: i64,
        from_id: i64,
        message_id: i64,
        data: &str,
    ) -> i64 {
        let mut st = self.state.lock().expect("tg state");
        let uid = st.next_update_id;
        st.next_update_id += 1;
        let cb_id = format!("cbq-{uid}");
        let update = json!({
            "update_id": uid,
            "callback_query": {
                "id": cb_id,
                "from": {
                    "id": from_id,
                    "is_bot": false,
                    "first_name": "Tester"
                },
                "message": {
                    "message_id": message_id,
                    "chat": {
                        "id": chat_id,
                        "type": "private"
                    },
                    "date": 1733400000i64,
                    "text": "Action prompt"
                },
                "chat_instance": "1",
                "data": data
            }
        });
        st.updates.push_back((uid, update));
        uid
    }

    pub fn push_raw_update(&self, mut update: Value) -> i64 {
        let mut st = self.state.lock().expect("tg state");
        let uid = update
            .get("update_id")
            .and_then(|v| v.as_i64())
            .unwrap_or_else(|| {
                let id = st.next_update_id;
                st.next_update_id += 1;
                id
            });
        if uid >= st.next_update_id {
            st.next_update_id = uid + 1;
        }
        update["update_id"] = json!(uid);
        st.updates.push_back((uid, update));
        uid
    }

    // ── Fault Injection ──
    pub fn set_telegram_error(&self, error: Option<(u16, String)>) {
        self.state.lock().expect("tg state").telegram_error = error;
    }

    pub fn set_webhook_error(&self, error: Option<(u16, String)>) {
        self.state.lock().expect("tg state").webhook_error = error;
    }

    // ── Inspection ──
    pub fn sent_messages(&self) -> Vec<RecordedTelegramMessage> {
        self.state.lock().expect("tg state").sent_messages.clone()
    }

    pub fn sent_documents(&self) -> Vec<RecordedTelegramDocument> {
        self.state.lock().expect("tg state").sent_documents.clone()
    }

    pub fn callback_answers(&self) -> Vec<RecordedCallbackAnswer> {
        self.state
            .lock()
            .expect("tg state")
            .callback_answers
            .clone()
    }

    pub fn edited_messages(&self) -> Vec<RecordedEditedMessage> {
        self.state
            .lock()
            .expect("tg state")
            .edited_messages
            .clone()
    }

    pub fn chat_actions(&self) -> Vec<(String, String)> {
        self.state.lock().expect("tg state").chat_actions.clone()
    }

    pub fn captured_webhooks(&self) -> Vec<CapturedWebhookRequest> {
        self.state
            .lock()
            .expect("tg state")
            .captured_webhooks
            .clone()
    }

    pub fn clear_recorded(&self) {
        let mut st = self.state.lock().expect("tg state");
        st.sent_messages.clear();
        st.sent_documents.clear();
        st.callback_answers.clear();
        st.edited_messages.clear();
        st.chat_actions.clear();
        st.captured_webhooks.clear();
    }
}

fn extract_bot_token(bot_segment: &str) -> Result<String, Response> {
    match bot_segment.strip_prefix("bot") {
        Some(tok) if !tok.is_empty() => Ok(tok.to_string()),
        _ => Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error_code": 404, "description": "Not Found" })),
        )
            .into_response()),
    }
}

fn check_telegram_error(state: &Arc<Mutex<MockTelegramWebhookState>>) -> Option<Response> {
    let err = state.lock().expect("tg state").telegram_error.clone();
    err.map(|(code, desc)| {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (
            status,
            Json(json!({
                "ok": false,
                "error_code": code,
                "description": desc
            })),
        )
            .into_response()
    })
}

fn parse_body_as_json(body: &[u8]) -> Value {
    if let Ok(v) = serde_json::from_slice::<Value>(body) {
        return v;
    }
    let text = String::from_utf8_lossy(body);
    let mut map = serde_json::Map::new();
    for pair in text.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let dk = k.replace('+', " ");
            let dv = percent_decode_tg(v);
            if let Ok(n) = dv.parse::<i64>() {
                map.insert(dk, json!(n));
            } else if dv == "true" {
                map.insert(dk, json!(true));
            } else if dv == "false" {
                map.insert(dk, json!(false));
            } else {
                map.insert(dk, json!(dv));
            }
        }
    }
    Value::Object(map)
}

fn percent_decode_tg(s: &str) -> String {
    let s = s.replace('+', " ");
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn value_as_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

async fn tg_get_me(
    State(state): State<Arc<Mutex<MockTelegramWebhookState>>>,
    Path(bot_segment): Path<String>,
) -> Response {
    if let Err(r) = extract_bot_token(&bot_segment) {
        return r;
    }
    if let Some(err) = check_telegram_error(&state) {
        return err;
    }
    Json(json!({
        "ok": true,
        "result": {
            "id": 999000111i64,
            "is_bot": true,
            "first_name": "AxiomMockBot",
            "username": "axiom_mock_bot"
        }
    }))
    .into_response()
}

async fn tg_get_updates_common(
    state: Arc<Mutex<MockTelegramWebhookState>>,
    offset: Option<i64>,
    limit: usize,
    timeout_secs: u64,
) -> Response {
    if let Some(err) = check_telegram_error(&state) {
        return err;
    }

    let collect = |st: &mut MockTelegramWebhookState| -> Vec<Value> {
        if let Some(off) = offset {
            while let Some((uid, _)) = st.updates.front() {
                if *uid < off {
                    st.updates.pop_front();
                } else {
                    break;
                }
            }
        }
        st.updates
            .iter()
            .filter(|(uid, _)| offset.map(|o| *uid >= o).unwrap_or(true))
            .take(limit)
            .map(|(_, u)| u.clone())
            .collect()
    };

    let mut result = {
        let mut st = state.lock().expect("tg state");
        collect(&mut st)
    };

    if result.is_empty() && timeout_secs > 0 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut st = state.lock().expect("tg state");
        result = collect(&mut st);
    }

    Json(json!({
        "ok": true,
        "result": result
    }))
    .into_response()
}

async fn tg_get_updates_get(
    State(state): State<Arc<Mutex<MockTelegramWebhookState>>>,
    Path(bot_segment): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Err(r) = extract_bot_token(&bot_segment) {
        return r;
    }
    let offset = query.get("offset").and_then(|v| v.parse::<i64>().ok());
    let limit = query
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(100);
    let timeout = query
        .get("timeout")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    tg_get_updates_common(state, offset, limit, timeout).await
}

async fn tg_get_updates_post(
    State(state): State<Arc<Mutex<MockTelegramWebhookState>>>,
    Path(bot_segment): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(r) = extract_bot_token(&bot_segment) {
        return r;
    }
    let v = parse_body_as_json(&body);
    let offset = v.get("offset").and_then(|x| x.as_i64());
    let limit = v.get("limit").and_then(|x| x.as_u64()).unwrap_or(100) as usize;
    let timeout = v.get("timeout").and_then(|x| x.as_u64()).unwrap_or(0);
    tg_get_updates_common(state, offset, limit, timeout).await
}

async fn tg_send_message(
    State(state): State<Arc<Mutex<MockTelegramWebhookState>>>,
    Path(bot_segment): Path<String>,
    body: Bytes,
) -> Response {
    let token = match extract_bot_token(&bot_segment) {
        Ok(t) => t,
        Err(r) => return r,
    };
    if let Some(err) = check_telegram_error(&state) {
        return err;
    }
    let v = parse_body_as_json(&body);
    let chat_id = value_as_string(v.get("chat_id"));
    let text = v
        .get("text")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let parse_mode = v
        .get("parse_mode")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    let reply_markup = v.get("reply_markup").cloned();

    let msg_id = {
        let mut st = state.lock().expect("tg state");
        let id = st.next_message_id;
        st.next_message_id += 1;
        st.sent_messages.push(RecordedTelegramMessage {
            token,
            chat_id: chat_id.clone(),
            text: text.clone(),
            parse_mode,
            reply_markup,
        });
        id
    };

    Json(json!({
        "ok": true,
        "result": {
            "message_id": msg_id,
            "chat": { "id": chat_id },
            "text": text
        }
    }))
    .into_response()
}

async fn tg_send_document(
    State(state): State<Arc<Mutex<MockTelegramWebhookState>>>,
    Path(bot_segment): Path<String>,
    mut multipart: Multipart,
) -> Response {
    let token = match extract_bot_token(&bot_segment) {
        Ok(t) => t,
        Err(r) => return r,
    };
    if let Some(err) = check_telegram_error(&state) {
        return err;
    }

    let mut chat_id = String::new();
    let mut caption: Option<String> = None;
    let mut filename = "document.bin".to_string();
    let mut content_type: Option<String> = None;
    let mut file_bytes: Vec<u8> = Vec::new();

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(err) => return err.into_response(),
        };
        let name = field.name().unwrap_or_default().to_string();
        if name == "document" {
            if let Some(fname) = field.file_name() {
                filename = fname.to_string();
            }
            content_type = field.content_type().map(|s| s.to_string());
            match field.bytes().await {
                Ok(bytes) => file_bytes = bytes.to_vec(),
                Err(err) => return err.into_response(),
            }
        } else if name == "chat_id" {
            match field.text().await {
                Ok(txt) => chat_id = txt,
                Err(err) => return err.into_response(),
            }
        } else if name == "caption" {
            match field.text().await {
                Ok(txt) => caption = Some(txt),
                Err(err) => return err.into_response(),
            }
        }
    }

    let msg_id = {
        let mut st = state.lock().expect("tg state");
        let id = st.next_message_id;
        st.next_message_id += 1;
        st.sent_documents.push(RecordedTelegramDocument {
            token,
            chat_id: chat_id.clone(),
            caption,
            filename: filename.clone(),
            content_type,
            bytes: file_bytes,
        });
        id
    };

    Json(json!({
        "ok": true,
        "result": {
            "message_id": msg_id,
            "chat": { "id": chat_id },
            "document": { "file_name": filename }
        }
    }))
    .into_response()
}

async fn tg_send_chat_action(
    State(state): State<Arc<Mutex<MockTelegramWebhookState>>>,
    Path(bot_segment): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(r) = extract_bot_token(&bot_segment) {
        return r;
    }
    if let Some(err) = check_telegram_error(&state) {
        return err;
    }
    let v = parse_body_as_json(&body);
    let chat_id = value_as_string(v.get("chat_id"));
    let action = v
        .get("action")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    state
        .lock()
        .expect("tg state")
        .chat_actions
        .push((chat_id, action));
    Json(json!({ "ok": true, "result": true })).into_response()
}

async fn tg_answer_callback_query(
    State(state): State<Arc<Mutex<MockTelegramWebhookState>>>,
    Path(bot_segment): Path<String>,
    body: Bytes,
) -> Response {
    let token = match extract_bot_token(&bot_segment) {
        Ok(t) => t,
        Err(r) => return r,
    };
    if let Some(err) = check_telegram_error(&state) {
        return err;
    }
    let v = parse_body_as_json(&body);
    let callback_query_id = v
        .get("callback_query_id")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let text = v
        .get("text")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    let show_alert = v.get("show_alert").and_then(|x| x.as_bool());
    state
        .lock()
        .expect("tg state")
        .callback_answers
        .push(RecordedCallbackAnswer {
            token,
            callback_query_id,
            text,
            show_alert,
        });
    Json(json!({ "ok": true, "result": true })).into_response()
}

async fn tg_edit_message_text(
    State(state): State<Arc<Mutex<MockTelegramWebhookState>>>,
    Path(bot_segment): Path<String>,
    body: Bytes,
) -> Response {
    let token = match extract_bot_token(&bot_segment) {
        Ok(t) => t,
        Err(r) => return r,
    };
    if let Some(err) = check_telegram_error(&state) {
        return err;
    }
    let v = parse_body_as_json(&body);
    let chat_id = value_as_string(v.get("chat_id"));
    let message_id = v.get("message_id").and_then(|x| x.as_i64()).unwrap_or(0);
    let text = v
        .get("text")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    state
        .lock()
        .expect("tg state")
        .edited_messages
        .push(RecordedEditedMessage {
            token,
            chat_id: chat_id.clone(),
            message_id,
            text: text.clone(),
        });
    Json(json!({
        "ok": true,
        "result": {
            "message_id": message_id,
            "chat": { "id": chat_id },
            "text": text
        }
    }))
    .into_response()
}

async fn handle_webhook(
    State(state): State<Arc<Mutex<MockTelegramWebhookState>>>,
    Path((kind, id)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut hdr_map = BTreeMap::new();
    for (k, v) in headers.iter() {
        if let Ok(s) = v.to_str() {
            hdr_map.insert(k.as_str().to_ascii_lowercase(), s.to_string());
        }
    }
    let wh_err = {
        let mut st = state.lock().expect("tg state");
        st.captured_webhooks.push(CapturedWebhookRequest {
            kind,
            id,
            method: method.to_string(),
            headers: hdr_map,
            body: body.to_vec(),
        });
        st.webhook_error.clone()
    };

    if let Some((code, msg)) = wh_err {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY);
        return (status, msg).into_response();
    }
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn telegram_bot_api_and_webhooks_roundtrip() {
        let srv = MockTelegramWebhookServer::start().await.expect("start tg");
        let token = "123456:ABC-DEF";
        let base = srv.base_url();
        let client = reqwest::Client::new();

        // getMe
        let me: Value = client
            .get(format!("{base}/bot{token}/getMe"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(me["ok"], true);
        assert_eq!(me["result"]["is_bot"], true);

        // getUpdates with text message + callback query + offset advancement
        let u1 = srv.push_text_message(42, 42, "alice", "/digest");
        let u2 = srv.push_callback_query(42, 42, 10, "complete_action:act-1");

        let upd1: Value = client
            .post(format!("{base}/bot{token}/getUpdates"))
            .json(&json!({"offset": 0, "limit": 10}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(upd1["result"].as_array().unwrap().len(), 2);

        let upd2: Value = client
            .get(format!("{base}/bot{token}/getUpdates?offset={}", u2 + 1))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(upd2["result"].as_array().unwrap().is_empty());
        assert_eq!(u2, u1 + 1);

        // sendMessage
        client
            .post(format!("{base}/bot{token}/sendMessage"))
            .json(&json!({"chat_id": 42, "text": "Digest ready", "parse_mode": "HTML"}))
            .send()
            .await
            .unwrap();
        assert_eq!(srv.sent_messages().len(), 1);
        assert_eq!(srv.sent_messages()[0].text, "Digest ready");

        // sendDocument multipart
        let part = reqwest::multipart::Part::bytes(b"%PDF-1.5\nmock".to_vec())
            .file_name("digest.pdf")
            .mime_str("application/pdf")
            .unwrap();
        let form = reqwest::multipart::Form::new()
            .text("chat_id", "42")
            .text("caption", "Daily PDF")
            .part("document", part);
        client
            .post(format!("{base}/bot{token}/sendDocument"))
            .multipart(form)
            .send()
            .await
            .unwrap();
        let docs = srv.sent_documents();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].filename, "digest.pdf");
        assert!(docs[0].bytes.starts_with(b"%PDF-1.5"));

        // sendChatAction, answerCallbackQuery, editMessageText
        client
            .post(format!("{base}/bot{token}/sendChatAction"))
            .json(&json!({"chat_id": 42, "action": "typing"}))
            .send()
            .await
            .unwrap();
        client
            .post(format!("{base}/bot{token}/answerCallbackQuery"))
            .json(&json!({"callback_query_id": "cbq-2", "text": "Done", "show_alert": false}))
            .send()
            .await
            .unwrap();
        client
            .post(format!("{base}/bot{token}/editMessageText"))
            .json(&json!({"chat_id": 42, "message_id": 10, "text": "Completed"}))
            .send()
            .await
            .unwrap();
        assert_eq!(srv.chat_actions().len(), 1);
        assert_eq!(srv.callback_answers().len(), 1);
        assert_eq!(srv.edited_messages().len(), 1);

        // Webhooks
        client
            .post(srv.webhook_url("discord", "hook1"))
            .json(&json!({"content": "Urgent alert"}))
            .send()
            .await
            .unwrap();
        client
            .post(srv.webhook_url("generic", "hook2"))
            .json(&json!({"event": "sla_overdue"}))
            .send()
            .await
            .unwrap();
        let hooks = srv.captured_webhooks();
        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[0].kind, "discord");
        assert_eq!(hooks[0].id, "hook1");
        assert_eq!(hooks[1].kind, "generic");

        srv.shutdown().await;
    }

    #[tokio::test]
    async fn send_document_rejects_oversized_26mib_upload_with_413() {
        crate::init_crypto();
        let srv = MockTelegramWebhookServer::start().await.expect("start tg");
        let token = "123456:ABC-DEF";
        let base = srv.base_url();
        let client = reqwest::Client::new();

        let big_payload = vec![0x41u8; 26 * 1024 * 1024];
        let part = reqwest::multipart::Part::bytes(big_payload)
            .file_name("too_big.bin")
            .mime_str("application/octet-stream")
            .unwrap();
        let form = reqwest::multipart::Form::new()
            .text("chat_id", "42")
            .part("document", part);

        let resp = client
            .post(format!("{base}/bot{token}/sendDocument"))
            .multipart(form)
            .send()
            .await
            .expect("send oversized document");

        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            srv.sent_documents().is_empty(),
            "oversized upload must not record any document"
        );

        srv.shutdown().await;
    }
}
