use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::MockServer;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MockGraphAttachment {
    pub id: String,
    pub name: String,
    pub content_type: String,
    pub is_inline: bool,
    pub content_id: Option<String>,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MockGraphMessage {
    pub id: String,
    pub folder_id: String,
    pub subject: String,
    pub from_name: Option<String>,
    pub from_address: String,
    pub to: Vec<(Option<String>, String)>,
    pub cc: Vec<(Option<String>, String)>,
    pub received_at: String,
    pub body_html: Option<String>,
    pub body_text: String,
    pub conversation_id: Option<String>,
    pub internet_headers: Vec<(String, String)>,
    pub is_read: bool,
    pub attachments: Vec<MockGraphAttachment>,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum MockGraphDeltaItem {
    Message(MockGraphMessage),
    Removed { id: String, reason: String },
}

#[derive(Debug, Clone)]
pub struct MockGmailMessage {
    pub id: String,
    pub thread_id: String,
    pub label_ids: Vec<String>,
    pub internal_date_ms: i64,
    pub from: String,
    pub to: String,
    pub cc: Option<String>,
    pub subject: String,
    pub internet_message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub list_unsubscribe: Option<String>,
    pub list_unsubscribe_post: Option<String>,
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub attachments: Vec<MockGraphAttachment>,
}

#[derive(Debug, Clone)]
pub struct CapturedUnsubscribeHit {
    pub id: String,
    pub method: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct RecordedGraphOp {
    pub method: String,
    pub path: String,
    pub body: Value,
    pub bearer_token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RecordedGmailSend {
    pub raw_base64url: String,
    pub decoded_rfc5322: String,
    pub is_draft: bool,
}

#[derive(Debug, Clone)]
pub struct RecordedGmailModify {
    pub message_id: String,
    pub add_label_ids: Vec<String>,
    pub remove_label_ids: Vec<String>,
}

#[derive(Debug, Clone)]
struct DeltaScript {
    pages: Vec<Vec<MockGraphDeltaItem>>,
    delta_token: String,
}

#[derive(Debug, Clone)]
struct GmailHistoryEntry {
    history_id: String,
    message_id: String,
}

struct MockOAuthMailState {
    base_url: String,
    ms_pending_polls: usize,
    rejected_tokens: BTreeSet<String>,
    reject_next_401: usize,
    ms_refresh_count: usize,
    ms_token_seq: usize,
    ms_delta_scripts: BTreeMap<String, DeltaScript>,
    ms_delta_followups: BTreeMap<(String, String), (Vec<MockGraphDeltaItem>, String)>,
    ms_messages: Vec<MockGraphMessage>,
    ms_ops: Vec<RecordedGraphOp>,

    gmail_profile_email: String,
    gmail_history_id: String,
    gmail_messages: Vec<MockGmailMessage>,
    gmail_page_size: usize,
    gmail_history_added: Vec<GmailHistoryEntry>,
    gmail_expired_histories: BTreeSet<String>,
    gmail_history_404_once: bool,
    gmail_refresh_count: usize,
    gmail_token_seq: usize,
    gmail_sent: Vec<RecordedGmailSend>,
    gmail_drafts: Vec<RecordedGmailSend>,
    gmail_modifies: Vec<RecordedGmailModify>,

    unsubscribe_hits: Vec<CapturedUnsubscribeHit>,
}

impl Default for MockOAuthMailState {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            ms_pending_polls: 0,
            rejected_tokens: BTreeSet::new(),
            reject_next_401: 0,
            ms_refresh_count: 0,
            ms_token_seq: 0,
            ms_delta_scripts: BTreeMap::new(),
            ms_delta_followups: BTreeMap::new(),
            ms_messages: Vec::new(),
            ms_ops: Vec::new(),
            gmail_profile_email: "mock.user@gmail.com".to_string(),
            gmail_history_id: "1000".to_string(),
            gmail_messages: Vec::new(),
            gmail_page_size: 100,
            gmail_history_added: Vec::new(),
            gmail_expired_histories: BTreeSet::new(),
            gmail_history_404_once: false,
            gmail_refresh_count: 0,
            gmail_token_seq: 0,
            gmail_sent: Vec::new(),
            gmail_drafts: Vec::new(),
            gmail_modifies: Vec::new(),
            unsubscribe_hits: Vec::new(),
        }
    }
}

pub struct MockOAuthMailServer {
    server: MockServer,
    state: Arc<Mutex<MockOAuthMailState>>,
}

impl MockOAuthMailServer {
    pub async fn start() -> anyhow::Result<Self> {
        let state = Arc::new(Mutex::new(MockOAuthMailState::default()));
        let router = Router::new()
            // MS OAuth2
            .route("/{tenant}/oauth2/v2.0/devicecode", post(ms_devicecode))
            .route("/{tenant}/oauth2/v2.0/token", post(ms_token))
            // MS Graph v1.0
            .route("/v1.0/me", get(ms_me))
            .route("/v1.0/me/mailFolders", get(ms_mail_folders))
            .route(
                "/v1.0/me/mailFolders/{folder}/messages/delta",
                get(ms_messages_delta),
            )
            .route("/v1.0/me/messages", get(ms_list_messages).post(ms_create_message))
            .route(
                "/v1.0/me/messages/{id}",
                get(ms_get_message)
                    .patch(ms_patch_message)
                    .delete(ms_delete_message),
            )
            .route(
                "/v1.0/me/messages/{id}/attachments",
                get(ms_list_attachments),
            )
            .route(
                "/v1.0/me/messages/{id}/attachments/{att_id}",
                get(ms_get_attachment),
            )
            .route(
                "/v1.0/me/messages/{id}/attachments/{att_id}/$value",
                get(ms_get_attachment_value),
            )
            .route("/v1.0/me/sendMail", post(ms_send_mail))
            .route("/v1.0/me/messages/{id}/reply", post(ms_reply))
            .route("/v1.0/me/messages/{id}/replyAll", post(ms_reply_all))
            .route("/v1.0/me/messages/{id}/forward", post(ms_forward))
            .route("/v1.0/me/messages/{id}/createReply", post(ms_create_reply))
            .route(
                "/v1.0/me/messages/{id}/createReplyAll",
                post(ms_create_reply_all),
            )
            .route(
                "/v1.0/me/messages/{id}/createForward",
                post(ms_create_forward),
            )
            .route("/v1.0/me/messages/{id}/move", post(ms_move_message))
            // Aliases without /v1.0 prefix
            .route("/me", get(ms_me))
            .route("/me/mailFolders", get(ms_mail_folders))
            .route(
                "/me/mailFolders/{folder}/messages/delta",
                get(ms_messages_delta),
            )
            .route("/me/messages", get(ms_list_messages).post(ms_create_message))
            .route(
                "/me/messages/{id}",
                get(ms_get_message)
                    .patch(ms_patch_message)
                    .delete(ms_delete_message),
            )
            .route("/me/messages/{id}/attachments", get(ms_list_attachments))
            .route(
                "/me/messages/{id}/attachments/{att_id}",
                get(ms_get_attachment),
            )
            .route(
                "/me/messages/{id}/attachments/{att_id}/$value",
                get(ms_get_attachment_value),
            )
            .route("/me/sendMail", post(ms_send_mail))
            .route("/me/messages/{id}/reply", post(ms_reply))
            .route("/me/messages/{id}/replyAll", post(ms_reply_all))
            .route("/me/messages/{id}/forward", post(ms_forward))
            .route("/me/messages/{id}/move", post(ms_move_message))
            // Gmail OAuth2 & REST
            .route("/oauth2/v4/token", post(gmail_token))
            .route("/token", post(gmail_token))
            .route("/gmail/v1/users/me/profile", get(gmail_profile))
            .route("/gmail/v1/users/me/labels", get(gmail_labels))
            .route("/gmail/v1/users/me/messages", get(gmail_list_messages))
            .route("/gmail/v1/users/me/messages/{id}", get(gmail_get_message))
            .route(
                "/gmail/v1/users/me/messages/{id}/attachments/{att_id}",
                get(gmail_get_attachment),
            )
            .route("/gmail/v1/users/me/history", get(gmail_history))
            .route("/gmail/v1/users/me/messages/send", post(gmail_send))
            .route("/gmail/v1/users/me/drafts", post(gmail_create_draft))
            .route(
                "/gmail/v1/users/me/messages/{id}/modify",
                post(gmail_modify_message),
            )
            // List-Unsubscribe target
            .route(
                "/unsubscribe/{id}",
                get(handle_unsubscribe).post(handle_unsubscribe),
            )
            .with_state(Arc::clone(&state));

        let server = MockServer::serve_axum(router).await?;
        state.lock().expect("oauth state").base_url = server.base_url();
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

    pub fn ms_oauth_base_url(&self) -> String {
        self.server.base_url()
    }

    pub fn ms_graph_base_url(&self) -> String {
        format!("{}/v1.0", self.server.base_url())
    }

    pub fn gmail_oauth_base_url(&self) -> String {
        self.server.base_url()
    }

    pub fn gmail_api_base_url(&self) -> String {
        self.server.base_url()
    }

    pub fn unsubscribe_url(&self, id: &str) -> String {
        format!("{}/unsubscribe/{id}", self.server.base_url())
    }

    pub async fn shutdown(self) {
        self.server.shutdown().await;
    }

    // ── MS OAuth2 & Graph Controls ──
    pub fn set_ms_pending_polls(&self, count: usize) {
        self.state.lock().expect("oauth state").ms_pending_polls = count;
    }

    pub fn add_rejected_token(&self, token: impl Into<String>) {
        self.state
            .lock()
            .expect("oauth state")
            .rejected_tokens
            .insert(token.into());
    }

    pub fn clear_rejected_tokens(&self) {
        self.state
            .lock()
            .expect("oauth state")
            .rejected_tokens
            .clear();
    }

    pub fn reject_next_api_calls_401(&self, count: usize) {
        self.state.lock().expect("oauth state").reject_next_401 = count;
    }

    pub fn ms_refresh_count(&self) -> usize {
        self.state.lock().expect("oauth state").ms_refresh_count
    }

    pub fn set_ms_delta_pages(
        &self,
        folder: &str,
        pages: Vec<Vec<MockGraphDeltaItem>>,
        delta_token: impl Into<String>,
    ) {
        let mut st = self.state.lock().expect("oauth state");
        for page in &pages {
            for item in page {
                if let MockGraphDeltaItem::Message(m) = item {
                    if !st.ms_messages.iter().any(|existing| existing.id == m.id) {
                        st.ms_messages.push(m.clone());
                    }
                }
            }
        }
        st.ms_delta_scripts.insert(
            folder.to_ascii_lowercase(),
            DeltaScript {
                pages,
                delta_token: delta_token.into(),
            },
        );
    }

    pub fn set_ms_delta_followup(
        &self,
        folder: &str,
        prev_delta_token: impl Into<String>,
        items: Vec<MockGraphDeltaItem>,
        next_delta_token: impl Into<String>,
    ) {
        let mut st = self.state.lock().expect("oauth state");
        st.ms_delta_followups.insert(
            (folder.to_ascii_lowercase(), prev_delta_token.into()),
            (items, next_delta_token.into()),
        );
    }

    pub fn add_ms_message(&self, msg: MockGraphMessage) {
        self.state.lock().expect("oauth state").ms_messages.push(msg);
    }

    pub fn ms_ops(&self) -> Vec<RecordedGraphOp> {
        self.state.lock().expect("oauth state").ms_ops.clone()
    }

    // ── Gmail OAuth2 & REST Controls ──
    pub fn set_gmail_profile_email(&self, email: impl Into<String>) {
        self.state.lock().expect("oauth state").gmail_profile_email = email.into();
    }

    pub fn set_gmail_history_id(&self, history_id: impl Into<String>) {
        self.state.lock().expect("oauth state").gmail_history_id = history_id.into();
    }

    pub fn add_gmail_message(&self, msg: MockGmailMessage) {
        self.state
            .lock()
            .expect("oauth state")
            .gmail_messages
            .push(msg);
    }

    pub fn set_gmail_page_size(&self, page_size: usize) {
        self.state.lock().expect("oauth state").gmail_page_size = page_size.max(1);
    }

    pub fn push_gmail_history_added(
        &self,
        history_id: impl Into<String>,
        message_id: impl Into<String>,
    ) {
        self.state
            .lock()
            .expect("oauth state")
            .gmail_history_added
            .push(GmailHistoryEntry {
                history_id: history_id.into(),
                message_id: message_id.into(),
            });
    }

    pub fn mark_gmail_history_expired(&self, history_id: impl Into<String>) {
        self.state
            .lock()
            .expect("oauth state")
            .gmail_expired_histories
            .insert(history_id.into());
    }

    pub fn set_gmail_history_404_once(&self, enabled: bool) {
        self.state
            .lock()
            .expect("oauth state")
            .gmail_history_404_once = enabled;
    }

    pub fn gmail_refresh_count(&self) -> usize {
        self.state.lock().expect("oauth state").gmail_refresh_count
    }

    pub fn gmail_sent(&self) -> Vec<RecordedGmailSend> {
        self.state.lock().expect("oauth state").gmail_sent.clone()
    }

    pub fn gmail_drafts(&self) -> Vec<RecordedGmailSend> {
        self.state.lock().expect("oauth state").gmail_drafts.clone()
    }

    pub fn gmail_modifies(&self) -> Vec<RecordedGmailModify> {
        self.state
            .lock()
            .expect("oauth state")
            .gmail_modifies
            .clone()
    }

    // ── List-Unsubscribe Target ──
    pub fn unsubscribe_hits(&self) -> Vec<CapturedUnsubscribeHit> {
        self.state
            .lock()
            .expect("oauth state")
            .unsubscribe_hits
            .clone()
    }

    pub fn clear_recorded(&self) {
        let mut st = self.state.lock().expect("oauth state");
        st.ms_ops.clear();
        st.gmail_sent.clear();
        st.gmail_drafts.clear();
        st.gmail_modifies.clear();
        st.unsubscribe_hits.clear();
    }
}

fn extract_bearer(headers: &HeaderMap) -> Option<String> {
    let val = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    val.strip_prefix("Bearer ")
        .or_else(|| val.strip_prefix("bearer "))
        .map(|s| s.trim().to_string())
}

fn check_api_auth(state: &Arc<Mutex<MockOAuthMailState>>, headers: &HeaderMap) -> Option<Response> {
    let token = extract_bearer(headers);
    let mut st = state.lock().expect("oauth state");
    if st.reject_next_401 > 0 {
        st.reject_next_401 -= 1;
        return Some(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": {
                        "code": "InvalidAuthenticationToken",
                        "message": "Simulated 401 token rejection"
                    }
                })),
            )
                .into_response(),
        );
    }
    if let Some(ref tok) = token {
        if st.rejected_tokens.contains(tok) {
            return Some(
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "error": {
                            "code": "InvalidAuthenticationToken",
                            "message": "Token has been revoked/rejected"
                        }
                    })),
                )
                    .into_response(),
            );
        }
    }
    None
}

fn parse_form_urlencoded(body: &[u8]) -> BTreeMap<String, String> {
    let text = String::from_utf8_lossy(body);
    let mut map = BTreeMap::new();
    for pair in text.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}

fn percent_decode(s: &str) -> String {
    let s = s.replace('+', " ");
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

async fn ms_devicecode(Path(_tenant): Path<String>) -> Json<Value> {
    Json(json!({
        "device_code": "mock-device-code-001",
        "user_code": "AXIOM-9988",
        "verification_uri": "https://microsoft.com/devicelogin",
        "expires_in": 900,
        "interval": 1,
        "message": "To sign in, open https://microsoft.com/devicelogin and enter AXIOM-9988."
    }))
}

async fn ms_token(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(_tenant): Path<String>,
    body: Bytes,
) -> Response {
    let form = parse_form_urlencoded(&body);
    let grant_type = form.get("grant_type").cloned().unwrap_or_default();

    let mut st = state.lock().expect("oauth state");
    if grant_type.contains("device_code") && st.ms_pending_polls > 0 {
        st.ms_pending_polls -= 1;
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "authorization_pending",
                "error_description": "User has not yet completed authentication"
            })),
        )
            .into_response();
    }

    if grant_type == "refresh_token" {
        st.ms_refresh_count += 1;
    }
    st.ms_token_seq += 1;
    let seq = st.ms_token_seq;
    Json(json!({
        "token_type": "Bearer",
        "scope": "Mail.Read Mail.ReadWrite Mail.Send offline_access User.Read",
        "expires_in": 3600,
        "access_token": format!("ms-access-{seq}"),
        "refresh_token": format!("ms-refresh-{seq}")
    }))
    .into_response()
}

async fn ms_me(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    headers: HeaderMap,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    Json(json!({
        "id": "ms-user-1",
        "displayName": "Axiom Mock User",
        "mail": "user@axiom-mock.onmicrosoft.com",
        "userPrincipalName": "user@axiom-mock.onmicrosoft.com"
    }))
    .into_response()
}

async fn ms_mail_folders(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let st = state.lock().expect("oauth state");
    let mut folders = vec![
        ("inbox", "Inbox"),
        ("sentitems", "Sent Items"),
        ("drafts", "Drafts"),
        ("archive", "Archive"),
    ];
    if let Some(filter) = query.get("$filter").or_else(|| query.get("filter")) {
        let lower = filter.to_ascii_lowercase();
        if let Some(idx) = lower.find('\'') {
            if let Some(end_idx) = lower[idx + 1..].find('\'') {
                let target = &lower[idx + 1..idx + 1 + end_idx];
                folders.retain(|(id, name)| {
                    name.to_ascii_lowercase() == target || id.to_ascii_lowercase() == target
                });
            }
        }
    }
    let val: Vec<Value> = folders
        .into_iter()
        .map(|(id, name)| {
            let total = st
                .ms_messages
                .iter()
                .filter(|m| m.folder_id.eq_ignore_ascii_case(id) || m.folder_id.eq_ignore_ascii_case(name))
                .count();
            let unread = st
                .ms_messages
                .iter()
                .filter(|m| {
                    (m.folder_id.eq_ignore_ascii_case(id) || m.folder_id.eq_ignore_ascii_case(name))
                        && !m.is_read
                })
                .count();
            json!({
                "id": id,
                "displayName": name,
                "totalItemCount": total,
                "unreadItemCount": unread
            })
        })
        .collect();
    Json(json!({ "value": val })).into_response()
}

fn graph_message_to_json(m: &MockGraphMessage) -> Value {
    let to_recips: Vec<Value> = m
        .to
        .iter()
        .map(|(name, addr)| {
            json!({
                "emailAddress": {
                    "name": name.clone().unwrap_or_else(|| addr.clone()),
                    "address": addr
                }
            })
        })
        .collect();
    let cc_recips: Vec<Value> = m
        .cc
        .iter()
        .map(|(name, addr)| {
            json!({
                "emailAddress": {
                    "name": name.clone().unwrap_or_else(|| addr.clone()),
                    "address": addr
                }
            })
        })
        .collect();
    let headers: Vec<Value> = m
        .internet_headers
        .iter()
        .map(|(k, v)| json!({ "name": k, "value": v }))
        .collect();
    let (content_type, content) = match &m.body_html {
        Some(html) => ("html", html.as_str()),
        None => ("text", m.body_text.as_str()),
    };

    json!({
        "id": m.id,
        "parentFolderId": m.folder_id,
        "subject": m.subject,
        "from": {
            "emailAddress": {
                "name": m.from_name.clone().unwrap_or_else(|| m.from_address.clone()),
                "address": m.from_address
            }
        },
        "toRecipients": to_recips,
        "ccRecipients": cc_recips,
        "receivedDateTime": m.received_at,
        "bodyPreview": m.body_text,
        "body": {
            "contentType": content_type,
            "content": content
        },
        "conversationId": m.conversation_id.clone().unwrap_or_else(|| format!("conv-{}", m.id)),
        "internetMessageHeaders": headers,
        "isRead": m.is_read,
        "hasAttachments": !m.attachments.is_empty()
    })
}

async fn ms_messages_delta(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(folder): Path<String>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let st = state.lock().expect("oauth state");
    let base = st.base_url.clone();
    let folder_key = folder.to_ascii_lowercase();

    if let Some(script) = st.ms_delta_scripts.get(&folder_key) {
        let page_idx = query
            .get("$skiptoken")
            .or_else(|| query.get("skiptoken"))
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);

        if let Some(dtok) = query.get("$deltatoken").or_else(|| query.get("deltatoken")) {
            if let Some((items, next_tok)) = st.ms_delta_followups.get(&(folder_key.clone(), dtok.clone())) {
                let value: Vec<Value> = items
                    .iter()
                    .map(|item| match item {
                        MockGraphDeltaItem::Message(m) => graph_message_to_json(m),
                        MockGraphDeltaItem::Removed { id, reason } => json!({
                            "id": id,
                            "@removed": { "reason": reason }
                        }),
                    })
                    .collect();
                return Json(json!({
                    "value": value,
                    "@odata.deltaLink": format!("{base}/v1.0/me/mailFolders/{folder}/messages/delta?$deltatoken={next_tok}")
                }))
                .into_response();
            }
            return Json(json!({
                "value": [],
                "@odata.deltaLink": format!("{base}/v1.0/me/mailFolders/{folder}/messages/delta?$deltatoken={}", script.delta_token)
            }))
            .into_response();
        }

        let items = script.pages.get(page_idx).cloned().unwrap_or_default();
        let value: Vec<Value> = items
            .iter()
            .map(|item| match item {
                MockGraphDeltaItem::Message(m) => graph_message_to_json(m),
                MockGraphDeltaItem::Removed { id, reason } => json!({
                    "id": id,
                    "@removed": { "reason": reason }
                }),
            })
            .collect();

        if page_idx + 1 < script.pages.len() {
            let next = page_idx + 1;
            return Json(json!({
                "value": value,
                "@odata.nextLink": format!("{base}/v1.0/me/mailFolders/{folder}/messages/delta?$skiptoken={next}")
            }))
            .into_response();
        } else {
            return Json(json!({
                "value": value,
                "@odata.deltaLink": format!("{base}/v1.0/me/mailFolders/{folder}/messages/delta?$deltatoken={}", script.delta_token)
            }))
            .into_response();
        }
    }

    // Fallback when no delta script was explicitly registered
    if query.contains_key("$deltatoken") || query.contains_key("deltatoken") {
        return Json(json!({
            "value": [],
            "@odata.deltaLink": format!("{base}/v1.0/me/mailFolders/{folder}/messages/delta?$deltatoken=delta-default")
        }))
        .into_response();
    }

    let msgs: Vec<Value> = st
        .ms_messages
        .iter()
        .filter(|m| {
            m.folder_id.eq_ignore_ascii_case(&folder)
                || (folder_key == "sentitems" && m.folder_id.eq_ignore_ascii_case("sent"))
        })
        .map(graph_message_to_json)
        .collect();
    Json(json!({
        "value": msgs,
        "@odata.deltaLink": format!("{base}/v1.0/me/mailFolders/{folder}/messages/delta?$deltatoken=delta-default")
    }))
    .into_response()
}

async fn ms_list_messages(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    headers: HeaderMap,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let st = state.lock().expect("oauth state");
    let value: Vec<Value> = st.ms_messages.iter().map(graph_message_to_json).collect();
    Json(json!({ "value": value })).into_response()
}

async fn ms_get_message(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let st = state.lock().expect("oauth state");
    match st.ms_messages.iter().find(|m| m.id == id) {
        Some(m) => Json(graph_message_to_json(m)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "code": "ErrorItemNotFound", "message": "Not found" } })),
        )
            .into_response(),
    }
}

async fn ms_list_attachments(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let st = state.lock().expect("oauth state");
    let Some(msg) = st.ms_messages.iter().find(|m| m.id == id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response();
    };
    let atts: Vec<Value> = msg
        .attachments
        .iter()
        .map(|a| {
            json!({
                "@odata.type": "#microsoft.graph.fileAttachment",
                "id": a.id,
                "name": a.name,
                "contentType": a.content_type,
                "size": a.bytes.len(),
                "isInline": a.is_inline,
                "contentId": a.content_id,
                "contentBytes": STANDARD.encode(&a.bytes)
            })
        })
        .collect();
    Json(json!({ "value": atts })).into_response()
}

async fn ms_get_attachment(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path((id, att_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let st = state.lock().expect("oauth state");
    let att = st
        .ms_messages
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.attachments.iter().find(|a| a.id == att_id));
    match att {
        Some(a) => Json(json!({
            "@odata.type": "#microsoft.graph.fileAttachment",
            "id": a.id,
            "name": a.name,
            "contentType": a.content_type,
            "size": a.bytes.len(),
            "isInline": a.is_inline,
            "contentId": a.content_id,
            "contentBytes": STANDARD.encode(&a.bytes)
        }))
        .into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "attachment not found" }))).into_response(),
    }
}

async fn ms_get_attachment_value(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path((id, att_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let st = state.lock().expect("oauth state");
    let att = st
        .ms_messages
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.attachments.iter().find(|a| a.id == att_id));
    match att {
        Some(a) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, a.content_type.as_str())
            .body(axum::body::Body::from(a.bytes.clone()))
            .expect("build att value"),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

fn record_ms_op(
    state: &Arc<Mutex<MockOAuthMailState>>,
    method: Method,
    path: String,
    headers: &HeaderMap,
    body: Value,
) {
    let bearer_token = extract_bearer(headers);
    state.lock().expect("oauth state").ms_ops.push(RecordedGraphOp {
        method: method.to_string(),
        path,
        body,
        bearer_token,
    });
}

async fn ms_create_message(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    record_ms_op(&state, Method::POST, "/v1.0/me/messages".to_string(), &headers, body.clone());
    let id = format!("ms-draft-{}", state.lock().expect("oauth state").ms_ops.len());
    (
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "isDraft": true,
            "subject": body.get("subject").cloned().unwrap_or(json!(""))
        })),
    )
        .into_response()
}

async fn ms_send_mail(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    record_ms_op(&state, Method::POST, "/v1.0/me/sendMail".to_string(), &headers, body);
    StatusCode::ACCEPTED.into_response()
}

async fn ms_reply(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    record_ms_op(
        &state,
        Method::POST,
        format!("/v1.0/me/messages/{id}/reply"),
        &headers,
        body,
    );
    StatusCode::ACCEPTED.into_response()
}

async fn ms_reply_all(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    record_ms_op(
        &state,
        Method::POST,
        format!("/v1.0/me/messages/{id}/replyAll"),
        &headers,
        body,
    );
    StatusCode::ACCEPTED.into_response()
}

async fn ms_forward(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    record_ms_op(
        &state,
        Method::POST,
        format!("/v1.0/me/messages/{id}/forward"),
        &headers,
        body,
    );
    StatusCode::ACCEPTED.into_response()
}

async fn ms_create_reply(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let val = serde_json::from_slice(&body).unwrap_or(json!({}));
    record_ms_op(
        &state,
        Method::POST,
        format!("/v1.0/me/messages/{id}/createReply"),
        &headers,
        val,
    );
    (StatusCode::CREATED, Json(json!({ "id": format!("draft-reply-{id}") }))).into_response()
}

async fn ms_create_reply_all(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let val = serde_json::from_slice(&body).unwrap_or(json!({}));
    record_ms_op(
        &state,
        Method::POST,
        format!("/v1.0/me/messages/{id}/createReplyAll"),
        &headers,
        val,
    );
    (StatusCode::CREATED, Json(json!({ "id": format!("draft-replyall-{id}") }))).into_response()
}

async fn ms_create_forward(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let val = serde_json::from_slice(&body).unwrap_or(json!({}));
    record_ms_op(
        &state,
        Method::POST,
        format!("/v1.0/me/messages/{id}/createForward"),
        &headers,
        val,
    );
    (StatusCode::CREATED, Json(json!({ "id": format!("draft-forward-{id}") }))).into_response()
}

async fn ms_move_message(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    record_ms_op(
        &state,
        Method::POST,
        format!("/v1.0/me/messages/{id}/move"),
        &headers,
        body.clone(),
    );
    let dest = body
        .get("destinationId")
        .and_then(|v| v.as_str())
        .unwrap_or("archive")
        .to_string();
    let mut st = state.lock().expect("oauth state");
    if let Some(m) = st.ms_messages.iter_mut().find(|m| m.id == id) {
        m.folder_id = dest;
        return Json(graph_message_to_json(m)).into_response();
    }
    Json(json!({ "id": id, "parentFolderId": dest })).into_response()
}

async fn ms_patch_message(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    record_ms_op(
        &state,
        Method::PATCH,
        format!("/v1.0/me/messages/{id}"),
        &headers,
        body.clone(),
    );
    let mut st = state.lock().expect("oauth state");
    if let Some(m) = st.ms_messages.iter_mut().find(|m| m.id == id) {
        if let Some(is_read) = body.get("isRead").and_then(|v| v.as_bool()) {
            m.is_read = is_read;
        }
        return Json(graph_message_to_json(m)).into_response();
    }
    Json(json!({ "id": id })).into_response()
}

async fn ms_delete_message(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    record_ms_op(
        &state,
        Method::DELETE,
        format!("/v1.0/me/messages/{id}"),
        &headers,
        json!({}),
    );
    state
        .lock()
        .expect("oauth state")
        .ms_messages
        .retain(|m| m.id != id);
    StatusCode::NO_CONTENT.into_response()
}

// ── Gmail Handlers ──

async fn gmail_token(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    body: Bytes,
) -> Json<Value> {
    let form = parse_form_urlencoded(&body);
    let grant_type = form.get("grant_type").cloned().unwrap_or_default();
    let mut st = state.lock().expect("oauth state");
    if grant_type == "refresh_token" {
        st.gmail_refresh_count += 1;
    }
    st.gmail_token_seq += 1;
    let seq = st.gmail_token_seq;
    Json(json!({
        "access_token": format!("gmail-access-{seq}"),
        "refresh_token": format!("gmail-refresh-{seq}"),
        "expires_in": 3600,
        "scope": "https://www.googleapis.com/auth/gmail.modify",
        "token_type": "Bearer"
    }))
}

async fn gmail_profile(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    headers: HeaderMap,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let st = state.lock().expect("oauth state");
    Json(json!({
        "emailAddress": st.gmail_profile_email,
        "messagesTotal": st.gmail_messages.len(),
        "threadsTotal": st.gmail_messages.len(),
        "historyId": st.gmail_history_id
    }))
    .into_response()
}

async fn gmail_labels(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    headers: HeaderMap,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    Json(json!({
        "labels": [
            {"id": "INBOX", "name": "INBOX", "type": "system"},
            {"id": "SENT", "name": "SENT", "type": "system"},
            {"id": "DRAFT", "name": "DRAFT", "type": "system"},
            {"id": "TRASH", "name": "TRASH", "type": "system"},
            {"id": "UNREAD", "name": "UNREAD", "type": "system"},
            {"id": "STARRED", "name": "STARRED", "type": "system"}
        ]
    }))
    .into_response()
}

async fn gmail_list_messages(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let st = state.lock().expect("oauth state");
    let offset = query
        .get("pageToken")
        .and_then(|t| t.parse::<usize>().ok())
        .unwrap_or(0);
    let max_res = query
        .get("maxResults")
        .and_then(|m| m.parse::<usize>().ok())
        .unwrap_or(usize::MAX)
        .min(st.gmail_page_size);

    let filtered: Vec<&MockGmailMessage> = st
        .gmail_messages
        .iter()
        .filter(|m| {
            if let Some(lbl) = query.get("labelIds") {
                if !m.label_ids.iter().any(|l| l.eq_ignore_ascii_case(lbl)) {
                    return false;
                }
            }
            true
        })
        .collect();

    let total = filtered.len();
    let end = (offset + max_res).min(total);
    let slice = if offset < total {
        &filtered[offset..end]
    } else {
        &[]
    };
    let msgs: Vec<Value> = slice
        .iter()
        .map(|m| json!({ "id": m.id, "threadId": m.thread_id }))
        .collect();

    let mut resp = json!({
        "messages": msgs,
        "resultSizeEstimate": total
    });
    if end < total {
        resp["nextPageToken"] = json!(end.to_string());
    }
    Json(resp).into_response()
}

fn gmail_message_to_raw_rfc5322(m: &MockGmailMessage) -> String {
    let mut raw = String::new();
    raw.push_str(&format!("From: {}\r\n", m.from));
    raw.push_str(&format!("To: {}\r\n", m.to));
    if let Some(ref cc) = m.cc {
        raw.push_str(&format!("Cc: {cc}\r\n"));
    }
    raw.push_str(&format!("Subject: {}\r\n", m.subject));
    if let Some(ref mid) = m.internet_message_id {
        raw.push_str(&format!("Message-ID: {mid}\r\n"));
    }
    if let Some(ref irt) = m.in_reply_to {
        raw.push_str(&format!("In-Reply-To: {irt}\r\n"));
    }
    if let Some(ref refs) = m.references {
        raw.push_str(&format!("References: {refs}\r\n"));
    }
    if let Some(ref unsub) = m.list_unsubscribe {
        raw.push_str(&format!("List-Unsubscribe: {unsub}\r\n"));
    }
    if let Some(ref unsub_post) = m.list_unsubscribe_post {
        raw.push_str(&format!("List-Unsubscribe-Post: {unsub_post}\r\n"));
    }
    raw.push_str("MIME-Version: 1.0\r\n");
    if let Some(ref html) = m.body_html {
        raw.push_str("Content-Type: text/html; charset=UTF-8\r\n\r\n");
        raw.push_str(html);
    } else {
        raw.push_str("Content-Type: text/plain; charset=UTF-8\r\n\r\n");
        raw.push_str(m.body_text.as_deref().unwrap_or(""));
    }
    raw
}

async fn gmail_get_message(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let st = state.lock().expect("oauth state");
    let Some(m) = st.gmail_messages.iter().find(|msg| msg.id == id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "code": 404, "message": "Message not found" } })),
        )
            .into_response();
    };

    let format = query.get("format").map(|s| s.as_str()).unwrap_or("full");
    if format == "raw" {
        let raw = gmail_message_to_raw_rfc5322(m);
        return Json(json!({
            "id": m.id,
            "threadId": m.thread_id,
            "labelIds": m.label_ids,
            "internalDate": m.internal_date_ms.to_string(),
            "raw": URL_SAFE_NO_PAD.encode(raw.as_bytes())
        }))
        .into_response();
    }

    let mut hdrs = vec![
        json!({"name": "From", "value": m.from}),
        json!({"name": "To", "value": m.to}),
        json!({"name": "Subject", "value": m.subject}),
    ];
    if let Some(ref cc) = m.cc {
        hdrs.push(json!({"name": "Cc", "value": cc}));
    }
    if let Some(ref mid) = m.internet_message_id {
        hdrs.push(json!({"name": "Message-ID", "value": mid}));
    }
    if let Some(ref irt) = m.in_reply_to {
        hdrs.push(json!({"name": "In-Reply-To", "value": irt}));
    }
    if let Some(ref refs) = m.references {
        hdrs.push(json!({"name": "References", "value": refs}));
    }
    if let Some(ref u) = m.list_unsubscribe {
        hdrs.push(json!({"name": "List-Unsubscribe", "value": u}));
    }
    if let Some(ref up) = m.list_unsubscribe_post {
        hdrs.push(json!({"name": "List-Unsubscribe-Post", "value": up}));
    }

    let mut parts = Vec::new();
    if let Some(ref txt) = m.body_text {
        parts.push(json!({
            "mimeType": "text/plain",
            "body": { "size": txt.len(), "data": URL_SAFE_NO_PAD.encode(txt.as_bytes()) }
        }));
    }
    if let Some(ref html) = m.body_html {
        parts.push(json!({
            "mimeType": "text/html",
            "body": { "size": html.len(), "data": URL_SAFE_NO_PAD.encode(html.as_bytes()) }
        }));
    }
    for att in &m.attachments {
        let mut att_hdrs = Vec::new();
        if let Some(ref cid) = att.content_id {
            att_hdrs.push(json!({"name": "Content-ID", "value": format!("<{cid}>")}));
        }
        parts.push(json!({
            "filename": att.name,
            "mimeType": att.content_type,
            "headers": att_hdrs,
            "body": {
                "attachmentId": att.id,
                "size": att.bytes.len()
            }
        }));
    }

    Json(json!({
        "id": m.id,
        "threadId": m.thread_id,
        "labelIds": m.label_ids,
        "internalDate": m.internal_date_ms.to_string(),
        "snippet": m.body_text.as_deref().unwrap_or(""),
        "payload": {
            "mimeType": "multipart/mixed",
            "headers": hdrs,
            "parts": parts
        }
    }))
    .into_response()
}

async fn gmail_get_attachment(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path((id, att_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let st = state.lock().expect("oauth state");
    let att = st
        .gmail_messages
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.attachments.iter().find(|a| a.id == att_id));
    match att {
        Some(a) => Json(json!({
            "size": a.bytes.len(),
            "data": URL_SAFE_NO_PAD.encode(&a.bytes)
        }))
        .into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response(),
    }
}

async fn gmail_history(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let mut st = state.lock().expect("oauth state");
    let start_id = query
        .get("startHistoryId")
        .cloned()
        .unwrap_or_default();

    if st.gmail_history_404_once {
        st.gmail_history_404_once = false;
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": { "code": 404, "message": "Requested entity was not found (expired historyId)" }
            })),
        )
            .into_response();
    }
    if st.gmail_expired_histories.contains(&start_id) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": { "code": 404, "message": "Expired startHistoryId" }
            })),
        )
            .into_response();
    }

    let start_num = start_id.parse::<u64>().unwrap_or(0);
    let offset = query
        .get("pageToken")
        .and_then(|t| t.parse::<usize>().ok())
        .unwrap_or(0);
    let page_size = query
        .get("maxResults")
        .and_then(|m| m.parse::<usize>().ok())
        .unwrap_or(usize::MAX)
        .min(st.gmail_page_size);

    let matching: Vec<&GmailHistoryEntry> = st
        .gmail_history_added
        .iter()
        .filter(|h| {
            h.history_id
                .parse::<u64>()
                .map(|n| n > start_num)
                .unwrap_or(true)
        })
        .collect();

    let total = matching.len();
    let end = (offset + page_size).min(total);
    let slice = if offset < total {
        &matching[offset..end]
    } else {
        &[]
    };

    let history_items: Vec<Value> = slice
        .iter()
        .map(|entry| {
            let msg_meta = st
                .gmail_messages
                .iter()
                .find(|m| m.id == entry.message_id)
                .map(|m| (m.thread_id.clone(), m.label_ids.clone()))
                .unwrap_or_else(|| (format!("thread-{}", entry.message_id), vec!["INBOX".to_string()]));
            json!({
                "id": entry.history_id,
                "messagesAdded": [{
                    "message": {
                        "id": entry.message_id,
                        "threadId": msg_meta.0,
                        "labelIds": msg_meta.1
                    }
                }]
            })
        })
        .collect();

    let mut resp = json!({
        "history": history_items,
        "historyId": st.gmail_history_id
    });
    if end < total {
        resp["nextPageToken"] = json!(end.to_string());
    }
    Json(resp).into_response()
}

fn decode_gmail_raw(raw_b64: &str) -> String {
    let trimmed = raw_b64.trim();
    let bytes = URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| URL_SAFE.decode(trimmed))
        .or_else(|_| STANDARD.decode(trimmed))
        .unwrap_or_default();
    String::from_utf8_lossy(&bytes).to_string()
}

async fn gmail_send(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let raw_b64 = body
        .get("raw")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let decoded = decode_gmail_raw(&raw_b64);
    let mut st = state.lock().expect("oauth state");
    st.gmail_sent.push(RecordedGmailSend {
        raw_base64url: raw_b64,
        decoded_rfc5322: decoded,
        is_draft: false,
    });
    let idx = st.gmail_sent.len();
    Json(json!({
        "id": format!("gmail-sent-{idx}"),
        "threadId": format!("thread-sent-{idx}"),
        "labelIds": ["SENT"]
    }))
    .into_response()
}

async fn gmail_create_draft(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let raw_b64 = body
        .get("message")
        .and_then(|m| m.get("raw"))
        .or_else(|| body.get("raw"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let decoded = decode_gmail_raw(&raw_b64);
    let mut st = state.lock().expect("oauth state");
    st.gmail_drafts.push(RecordedGmailSend {
        raw_base64url: raw_b64,
        decoded_rfc5322: decoded,
        is_draft: true,
    });
    let idx = st.gmail_drafts.len();
    Json(json!({
        "id": format!("gmail-draft-{idx}"),
        "message": {
            "id": format!("gmail-draft-msg-{idx}"),
            "threadId": format!("thread-draft-{idx}"),
            "labelIds": ["DRAFT"]
        }
    }))
    .into_response()
}

async fn gmail_modify_message(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_auth(&state, &headers) {
        return err;
    }
    let add_label_ids: Vec<String> = body
        .get("addLabelIds")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let remove_label_ids: Vec<String> = body
        .get("removeLabelIds")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let mut st = state.lock().expect("oauth state");
    st.gmail_modifies.push(RecordedGmailModify {
        message_id: id.clone(),
        add_label_ids: add_label_ids.clone(),
        remove_label_ids: remove_label_ids.clone(),
    });

    let mut final_labels = Vec::new();
    if let Some(msg) = st.gmail_messages.iter_mut().find(|m| m.id == id) {
        msg.label_ids.retain(|l| !remove_label_ids.contains(l));
        for l in &add_label_ids {
            if !msg.label_ids.contains(l) {
                msg.label_ids.push(l.clone());
            }
        }
        final_labels = msg.label_ids.clone();
    }

    Json(json!({
        "id": id,
        "labelIds": final_labels
    }))
    .into_response()
}

async fn handle_unsubscribe(
    State(state): State<Arc<Mutex<MockOAuthMailState>>>,
    Path(id): Path<String>,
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
    state
        .lock()
        .expect("oauth state")
        .unsubscribe_hits
        .push(CapturedUnsubscribeHit {
            id,
            method: method.to_string(),
            headers: hdr_map,
            body: body.to_vec(),
        });
    (StatusCode::OK, "Unsubscribed").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_graph_msg(id: &str, folder: &str) -> MockGraphMessage {
        MockGraphMessage {
            id: id.to_string(),
            folder_id: folder.to_string(),
            subject: format!("Subject {id}"),
            from_name: Some("Alice".to_string()),
            from_address: "alice@example.com".to_string(),
            to: vec![(Some("Bob".to_string()), "bob@example.com".to_string())],
            cc: vec![],
            received_at: "2026-12-05T12:00:00Z".to_string(),
            body_html: Some("<p>Hello</p>".to_string()),
            body_text: "Hello".to_string(),
            conversation_id: Some(format!("conv-{id}")),
            internet_headers: vec![("Message-ID".to_string(), format!("<{id}@example.com>"))],
            is_read: false,
            attachments: vec![MockGraphAttachment {
                id: format!("att-{id}"),
                name: "file.txt".to_string(),
                content_type: "text/plain".to_string(),
                is_inline: false,
                content_id: None,
                bytes: b"graph-att-bytes".to_vec(),
            }],
        }
    }

    #[tokio::test]
    async fn ms_oauth_devicecode_refresh_delta_attachments_ops_and_401() {
        let srv = MockOAuthMailServer::start().await.expect("start oauth");
        srv.set_ms_pending_polls(2);

        let client = reqwest::Client::new();
        let dc: Value = client
            .post(format!("{}/common/oauth2/v2.0/devicecode", srv.ms_oauth_base_url()))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body("client_id=cid")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(dc["device_code"], "mock-device-code-001");

        for _ in 0..2 {
            let r = client
                .post(format!("{}/common/oauth2/v2.0/token", srv.ms_oauth_base_url()))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body("grant_type=urn:ietf:params:oauth:grant-type:device_code")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST);
            let j: Value = r.json().await.unwrap();
            assert_eq!(j["error"], "authorization_pending");
        }

        let tok: Value = client
            .post(format!("{}/common/oauth2/v2.0/token", srv.ms_oauth_base_url()))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body("grant_type=urn:ietf:params:oauth:grant-type:device_code")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let access1 = tok["access_token"].as_str().unwrap().to_string();
        let refresh1 = tok["refresh_token"].as_str().unwrap().to_string();

        // Refresh rotation
        let tok2: Value = client
            .post(format!("{}/common/oauth2/v2.0/token", srv.ms_oauth_base_url()))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(format!("grant_type=refresh_token&refresh_token={refresh1}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_ne!(tok2["refresh_token"].as_str().unwrap(), refresh1);
        assert_eq!(srv.ms_refresh_count(), 1);

        // Delta pagination + @removed
        srv.set_ms_delta_pages(
            "inbox",
            vec![
                vec![MockGraphDeltaItem::Message(sample_graph_msg("m1", "inbox"))],
                vec![MockGraphDeltaItem::Removed {
                    id: "m0".to_string(),
                    reason: "deleted".to_string(),
                }],
            ],
            "delta-tok-final",
        );

        let d1: Value = client
            .get(format!("{}/me/mailFolders/inbox/messages/delta", srv.ms_graph_base_url()))
            .bearer_auth(&access1)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(d1["value"][0]["id"], "m1");
        let next_link = d1["@odata.nextLink"].as_str().unwrap();
        let d2: Value = client.get(next_link).bearer_auth(&access1).send().await.unwrap().json().await.unwrap();
        assert_eq!(d2["value"][0]["@removed"]["reason"], "deleted");
        assert!(d2["@odata.deltaLink"].as_str().unwrap().contains("delta-tok-final"));

        // Attachments + $value
        let att_bytes = client
            .get(format!("{}/me/messages/m1/attachments/att-m1/$value", srv.ms_graph_base_url()))
            .bearer_auth(&access1)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(att_bytes.as_ref(), b"graph-att-bytes");

        // sendMail, replyAll, move, PATCH
        assert_eq!(
            client
                .post(format!("{}/me/sendMail", srv.ms_graph_base_url()))
                .bearer_auth(&access1)
                .json(&json!({"message": {"subject": "Hi"}}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        assert_eq!(
            client
                .post(format!("{}/me/messages/m1/replyAll", srv.ms_graph_base_url()))
                .bearer_auth(&access1)
                .json(&json!({"comment": "Thanks"}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        let moved: Value = client
            .post(format!("{}/me/messages/m1/move", srv.ms_graph_base_url()))
            .bearer_auth(&access1)
            .json(&json!({"destinationId": "archive"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(moved["parentFolderId"], "archive");

        let patched: Value = client
            .patch(format!("{}/me/messages/m1", srv.ms_graph_base_url()))
            .bearer_auth(&access1)
            .json(&json!({"isRead": true}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(patched["isRead"], true);
        assert_eq!(srv.ms_ops().len(), 4);

        // 401 token rejection
        srv.add_rejected_token(&access1);
        let r401 = client
            .get(format!("{}/me/mailFolders", srv.ms_graph_base_url()))
            .bearer_auth(&access1)
            .send()
            .await
            .unwrap();
        assert_eq!(r401.status(), StatusCode::UNAUTHORIZED);

        srv.shutdown().await;
    }

    #[tokio::test]
    async fn gmail_oauth_pagination_history_404_send_drafts_modify_and_unsubscribe() {
        let srv = MockOAuthMailServer::start().await.expect("start oauth");
        srv.set_gmail_profile_email("me@gmail.com");
        srv.set_gmail_page_size(1);
        for id in ["g1", "g2"] {
            srv.add_gmail_message(MockGmailMessage {
                id: id.to_string(),
                thread_id: "t1".to_string(),
                label_ids: vec!["INBOX".to_string(), "UNREAD".to_string()],
                internal_date_ms: 1700000000000,
                from: "sender@example.com".to_string(),
                to: "me@gmail.com".to_string(),
                cc: None,
                subject: format!("Gmail {id}"),
                internet_message_id: Some(format!("<{id}@gmail.com>")),
                in_reply_to: None,
                references: None,
                list_unsubscribe: Some(format!("<{}>", srv.unsubscribe_url(id))),
                list_unsubscribe_post: Some("List-Unsubscribe=One-Click".to_string()),
                body_text: Some(format!("Body {id}")),
                body_html: None,
                attachments: vec![],
            });
        }
        srv.push_gmail_history_added("1001", "g1");
        srv.push_gmail_history_added("1002", "g2");
        srv.mark_gmail_history_expired("500");

        let client = reqwest::Client::new();
        let tok: Value = client
            .post(format!("{}/oauth2/v4/token", srv.gmail_oauth_base_url()))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body("grant_type=refresh_token&refresh_token=rt1")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let access = tok["access_token"].as_str().unwrap();
        assert_eq!(srv.gmail_refresh_count(), 1);

        let prof: Value = client
            .get(format!("{}/gmail/v1/users/me/profile", srv.gmail_api_base_url()))
            .bearer_auth(access)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(prof["emailAddress"], "me@gmail.com");

        // Paginated messages.list
        let p1: Value = client
            .get(format!("{}/gmail/v1/users/me/messages", srv.gmail_api_base_url()))
            .bearer_auth(access)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(p1["messages"].as_array().unwrap().len(), 1);
        let npt = p1["nextPageToken"].as_str().unwrap();
        let p2: Value = client
            .get(format!("{}/gmail/v1/users/me/messages?pageToken={npt}", srv.gmail_api_base_url()))
            .bearer_auth(access)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(p2["messages"][0]["id"], "g2");

        // Expired historyId -> 404
        let h404 = client
            .get(format!("{}/gmail/v1/users/me/history?startHistoryId=500", srv.gmail_api_base_url()))
            .bearer_auth(access)
            .send()
            .await
            .unwrap();
        assert_eq!(h404.status(), StatusCode::NOT_FOUND);

        // Paginated history
        let h1: Value = client
            .get(format!("{}/gmail/v1/users/me/history?startHistoryId=1000", srv.gmail_api_base_url()))
            .bearer_auth(access)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(h1["history"].as_array().unwrap().len(), 1);
        assert!(h1["nextPageToken"].as_str().is_some());

        // Send, Drafts, Modify
        let raw = URL_SAFE_NO_PAD.encode(b"Subject: Out\r\n\r\nHello");
        client
            .post(format!("{}/gmail/v1/users/me/messages/send", srv.gmail_api_base_url()))
            .bearer_auth(access)
            .json(&json!({"raw": raw}))
            .send()
            .await
            .unwrap();
        client
            .post(format!("{}/gmail/v1/users/me/drafts", srv.gmail_api_base_url()))
            .bearer_auth(access)
            .json(&json!({"message": {"raw": raw}}))
            .send()
            .await
            .unwrap();
        client
            .post(format!("{}/gmail/v1/users/me/messages/g1/modify", srv.gmail_api_base_url()))
            .bearer_auth(access)
            .json(&json!({"removeLabelIds": ["UNREAD"], "addLabelIds": ["STARRED"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(srv.gmail_sent().len(), 1);
        assert_eq!(srv.gmail_drafts().len(), 1);
        assert_eq!(srv.gmail_modifies().len(), 1);

        // List-Unsubscribe GET + POST
        client.get(srv.unsubscribe_url("u1")).send().await.unwrap();
        client
            .post(srv.unsubscribe_url("u1"))
            .body("List-Unsubscribe=One-Click")
            .send()
            .await
            .unwrap();
        let hits = srv.unsubscribe_hits();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].method, "GET");
        assert_eq!(hits[1].method, "POST");
        assert_eq!(hits[1].body, b"List-Unsubscribe=One-Click");

        srv.shutdown().await;
    }
}
