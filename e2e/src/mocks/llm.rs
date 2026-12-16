use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use unicode_normalization::UnicodeNormalization;

use super::MockServer;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MockToolCall {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Debug, Clone, Default)]
pub struct ScriptedChatTurn {
    /// Supports `<think>...</think>`, XML `<tool_call>`/`<archive_email>`..., or JSON.
    pub content: Option<String>,
    /// OpenAI `delta.tool_calls` / `message.tool_calls`.
    pub tool_calls: Vec<MockToolCall>,
    /// Defaults to `"tool_calls"` if `!tool_calls.is_empty()` else `"stop"`.
    pub finish_reason: Option<String>,
    /// Delay before first byte/response (preemption & timeout tests).
    pub delay_ms: u64,
    /// Per-SSE-chunk delay (mid-stream `/stop` tests).
    pub chunk_delay_ms: u64,
    /// Inject HTTP status + JSON/text error body.
    pub http_error: Option<(u16, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EmbeddingFault {
    None,
    InjectNaN,
    InjectInf,
    InjectZeroNorm,
    InjectEmpty,
    WrongDim(usize),
    HttpError(u16, String),
}

#[derive(Debug, Clone)]
pub struct RecordedChatRequest {
    pub raw: Value,
    pub model: Option<String>,
    pub stream: bool,
    pub has_image_url: bool,
    pub recorded_at_ms: i64,
}

struct MockLlmState {
    chat_turns: VecDeque<ScriptedChatTurn>,
    default_chat_response: String,
    default_analysis_json: Option<String>,
    vision_response: Option<String>,
    global_chat_delay_ms: u64,
    global_chat_error: Option<(u16, String)>,

    embedding_dim: usize,
    embedding_fault: EmbeddingFault,
    embedding_delay_ms: u64,
    fixed_embedding: Option<Vec<f32>>,

    models: Vec<String>,
    pull_delay_ms: u64,
    pull_http_error: Option<(u16, String)>,
    pull_stream_error: Option<String>,

    recorded_chat_requests: Vec<RecordedChatRequest>,
    recorded_vision_requests: Vec<RecordedChatRequest>,
    recorded_embedding_requests: Vec<Value>,
    recorded_pull_requests: Vec<Value>,
    chat_call_count: usize,
    embedding_call_count: usize,
}

impl Default for MockLlmState {
    fn default() -> Self {
        Self {
            chat_turns: VecDeque::new(),
            default_chat_response: "Mock assistant response".to_string(),
            default_analysis_json: Some(
                json!({
                    "classification": "informational",
                    "priority": "medium",
                    "sentiment": "neutral",
                    "summary": "Mock email analysis",
                    "actionItems": []
                })
                .to_string(),
            ),
            vision_response: None,
            global_chat_delay_ms: 0,
            global_chat_error: None,
            embedding_dim: 1024,
            embedding_fault: EmbeddingFault::None,
            embedding_delay_ms: 0,
            fixed_embedding: None,
            models: vec![
                "qwen3:8b".to_string(),
                "bge-m3".to_string(),
                "qwen2.5vl:7b".to_string(),
            ],
            pull_delay_ms: 15,
            pull_http_error: None,
            pull_stream_error: None,
            recorded_chat_requests: Vec::new(),
            recorded_vision_requests: Vec::new(),
            recorded_embedding_requests: Vec::new(),
            recorded_pull_requests: Vec::new(),
            chat_call_count: 0,
            embedding_call_count: 0,
        }
    }
}

pub struct MockLlmServer {
    server: MockServer,
    state: Arc<Mutex<MockLlmState>>,
}

impl MockLlmServer {
    pub async fn start() -> anyhow::Result<Self> {
        let state = Arc::new(Mutex::new(MockLlmState::default()));
        let router = Router::new()
            .route("/v1/models", get(handle_models))
            .route("/models", get(handle_models))
            .route("/v1/chat/completions", post(handle_chat_completions))
            .route("/chat/completions", post(handle_chat_completions))
            .route("/v1/embeddings", post(handle_embeddings))
            .route("/embeddings", post(handle_embeddings))
            .route("/api/tags", get(handle_ollama_tags))
            .route("/api/pull", post(handle_ollama_pull))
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

    /// `http://127.0.0.1:<port>`
    pub fn base_url(&self) -> String {
        self.server.base_url()
    }

    /// `http://127.0.0.1:<port>/v1`
    pub fn openai_v1_url(&self) -> String {
        format!("{}/v1", self.server.base_url())
    }

    pub async fn shutdown(self) {
        self.server.shutdown().await;
    }

    // ── Chat / Vision Scripting & Faults ──
    pub fn push_chat_turn(&self, turn: ScriptedChatTurn) {
        self.state
            .lock()
            .expect("llm state")
            .chat_turns
            .push_back(turn);
    }

    pub fn push_chat_turns<I: IntoIterator<Item = ScriptedChatTurn>>(&self, turns: I) {
        let mut st = self.state.lock().expect("llm state");
        for t in turns {
            st.chat_turns.push_back(t);
        }
    }

    pub fn clear_chat_turns(&self) {
        self.state.lock().expect("llm state").chat_turns.clear();
    }

    pub fn set_default_chat_response(&self, content: impl Into<String>) {
        self.state.lock().expect("llm state").default_chat_response = content.into();
    }

    pub fn set_default_analysis_json(&self, json_str: impl Into<String>) {
        self.state.lock().expect("llm state").default_analysis_json = Some(json_str.into());
    }

    pub fn set_vision_response(&self, content: impl Into<String>) {
        self.state.lock().expect("llm state").vision_response = Some(content.into());
    }

    pub fn set_global_chat_delay(&self, delay_ms: u64) {
        self.state.lock().expect("llm state").global_chat_delay_ms = delay_ms;
    }

    pub fn set_chat_delay_ms(&self, delay_ms: u64) {
        self.set_global_chat_delay(delay_ms);
    }

    pub fn set_global_chat_error(&self, error: Option<(u16, String)>) {
        self.state.lock().expect("llm state").global_chat_error = error;
    }

    // ── Embeddings Config & Faults ──
    pub fn set_embedding_dim(&self, dim: usize) {
        self.state.lock().expect("llm state").embedding_dim = dim;
    }

    pub fn embedding_dim(&self) -> usize {
        self.state.lock().expect("llm state").embedding_dim
    }

    pub fn set_embedding_fault(&self, fault: EmbeddingFault) {
        self.state.lock().expect("llm state").embedding_fault = fault;
    }

    pub fn set_embedding_delay_ms(&self, delay_ms: u64) {
        self.state.lock().expect("llm state").embedding_delay_ms = delay_ms;
    }

    pub fn set_fixed_embedding(&self, vec: Option<Vec<f32>>) {
        self.state.lock().expect("llm state").fixed_embedding = vec;
    }

    // ── Models & Ollama Pull Config ──
    pub fn set_models(&self, models: Vec<String>) {
        self.state.lock().expect("llm state").models = models;
    }

    pub fn set_pull_delay_ms(&self, delay_ms: u64) {
        self.state.lock().expect("llm state").pull_delay_ms = delay_ms;
    }

    pub fn set_pull_http_error(&self, error: Option<(u16, String)>) {
        self.state.lock().expect("llm state").pull_http_error = error;
    }

    pub fn set_pull_stream_error(&self, error_msg: Option<String>) {
        self.state.lock().expect("llm state").pull_stream_error = error_msg;
    }

    // ── Inspection Buffers ──
    pub fn recorded_chat_requests(&self) -> Vec<RecordedChatRequest> {
        self.state
            .lock()
            .expect("llm state")
            .recorded_chat_requests
            .clone()
    }

    pub fn recorded_vision_requests(&self) -> Vec<RecordedChatRequest> {
        self.state
            .lock()
            .expect("llm state")
            .recorded_vision_requests
            .clone()
    }

    pub fn recorded_embedding_requests(&self) -> Vec<Value> {
        self.state
            .lock()
            .expect("llm state")
            .recorded_embedding_requests
            .clone()
    }

    pub fn recorded_pull_requests(&self) -> Vec<Value> {
        self.state
            .lock()
            .expect("llm state")
            .recorded_pull_requests
            .clone()
    }

    pub fn chat_call_count(&self) -> usize {
        self.state.lock().expect("llm state").chat_call_count
    }

    pub fn embedding_call_count(&self) -> usize {
        self.state.lock().expect("llm state").embedding_call_count
    }

    pub fn clear_recorded(&self) {
        let mut st = self.state.lock().expect("llm state");
        st.recorded_chat_requests.clear();
        st.recorded_vision_requests.clear();
        st.recorded_embedding_requests.clear();
        st.recorded_pull_requests.clear();
        st.chat_call_count = 0;
        st.embedding_call_count = 0;
    }
}

fn detect_image_url(req: &Value) -> bool {
    let Some(msgs) = req.get("messages").and_then(|m| m.as_array()) else {
        return false;
    };
    for msg in msgs {
        if let Some(parts) = msg.get("content").and_then(|c| c.as_array()) {
            for part in parts {
                if part.get("type").and_then(|t| t.as_str()) == Some("image_url")
                    || part.get("image_url").is_some()
                {
                    return true;
                }
            }
        }
    }
    false
}

fn looks_like_analysis_prompt(req: &Value) -> bool {
    if req
        .get("response_format")
        .and_then(|rf| rf.get("type"))
        .and_then(|t| t.as_str())
        == Some("json_object")
    {
        return true;
    }
    let Some(msgs) = req.get("messages").and_then(|m| m.as_array()) else {
        return false;
    };
    let mut joined = String::new();
    for msg in msgs {
        if let Some(s) = msg.get("content").and_then(|c| c.as_str()) {
            joined.push_str(s);
            joined.push(' ');
        }
    }
    let lower = joined.to_ascii_lowercase();
    lower.contains("classification") && lower.contains("priority") && lower.contains("json")
}

async fn handle_models(State(state): State<Arc<Mutex<MockLlmState>>>) -> Json<Value> {
    let models = state.lock().expect("llm state").models.clone();
    let data: Vec<Value> = models
        .into_iter()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "created": 1700000000i64,
                "owned_by": "axiom-mock"
            })
        })
        .collect();
    Json(json!({
        "object": "list",
        "data": data
    }))
}

async fn handle_chat_completions(
    State(state): State<Arc<Mutex<MockLlmState>>>,
    Json(payload): Json<Value>,
) -> Response {
    let model = payload
        .get("model")
        .and_then(|m| m.as_str())
        .map(|s| s.to_string());
    let stream_flag = payload
        .get("stream")
        .and_then(|s| s.as_bool())
        .unwrap_or(false);
    let has_image_url = detect_image_url(&payload);
    let is_analysis = looks_like_analysis_prompt(&payload);
    let now_ms = chrono::Utc::now().timestamp_millis();

    let rec = RecordedChatRequest {
        raw: payload,
        model: model.clone(),
        stream: stream_flag,
        has_image_url,
        recorded_at_ms: now_ms,
    };

    let (turn, delay_ms, global_err, call_seq) = {
        let mut st = state.lock().expect("llm state");
        st.chat_call_count += 1;
        let seq = st.chat_call_count;
        st.recorded_chat_requests.push(rec.clone());
        if has_image_url {
            st.recorded_vision_requests.push(rec);
        }

        let turn = if let Some(t) = st.chat_turns.pop_front() {
            t
        } else if has_image_url {
            let content = st
                .vision_response
                .clone()
                .unwrap_or_else(|| st.default_chat_response.clone());
            ScriptedChatTurn {
                content: Some(content),
                ..Default::default()
            }
        } else if is_analysis {
            let content = st
                .default_analysis_json
                .clone()
                .unwrap_or_else(|| st.default_chat_response.clone());
            ScriptedChatTurn {
                content: Some(content),
                ..Default::default()
            }
        } else {
            ScriptedChatTurn {
                content: Some(st.default_chat_response.clone()),
                ..Default::default()
            }
        };

        let delay = if turn.delay_ms > 0 {
            turn.delay_ms
        } else {
            st.global_chat_delay_ms
        };
        let global_err = st.global_chat_error.clone();
        (turn, delay, global_err, seq)
    };

    if delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }

    if let Some((code, body)) = turn.http_error.or(global_err) {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (status, body).into_response();
    }

    let finish_reason = turn.finish_reason.clone().unwrap_or_else(|| {
        if turn.tool_calls.is_empty() {
            "stop".to_string()
        } else {
            "tool_calls".to_string()
        }
    });
    let model_name = model.unwrap_or_else(|| "qwen3:8b".to_string());
    let completion_id = format!("chatcmpl-mock-{call_seq}");
    let created = chrono::Utc::now().timestamp();

    if !stream_flag {
        let mut msg_obj = serde_json::Map::new();
        msg_obj.insert("role".to_string(), json!("assistant"));
        msg_obj.insert(
            "content".to_string(),
            match turn.content {
                Some(c) => json!(c),
                None => Value::Null,
            },
        );
        if !turn.tool_calls.is_empty() {
            let tc_json: Vec<Value> = turn
                .tool_calls
                .iter()
                .map(|tc| {
                    json!({
                        "id": tc.id,
                        "type": "function",
                        "function": {
                            "name": tc.name,
                            "arguments": tc.arguments_json
                        }
                    })
                })
                .collect();
            msg_obj.insert("tool_calls".to_string(), Value::Array(tc_json));
        }

        let resp_json = json!({
            "id": completion_id,
            "object": "chat.completion",
            "created": created,
            "model": model_name,
            "choices": [{
                "index": 0,
                "message": Value::Object(msg_obj),
                "finish_reason": finish_reason
            }],
            "usage": {
                "prompt_tokens": 16,
                "completion_tokens": 12,
                "total_tokens": 28
            }
        });
        return Json(resp_json).into_response();
    }

    // Streaming SSE response
    let mut events_data: Vec<String> = Vec::new();
    // Role chunk
    events_data.push(
        json!({
            "id": completion_id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model_name,
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant" },
                "finish_reason": Value::Null
            }]
        })
        .to_string(),
    );

    if let Some(ref content) = turn.content {
        for piece in split_utf8_chunks(content, 16) {
            events_data.push(
                json!({
                    "id": completion_id,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model_name,
                    "choices": [{
                        "index": 0,
                        "delta": { "content": piece },
                        "finish_reason": Value::Null
                    }]
                })
                .to_string(),
            );
        }
    }

    if !turn.tool_calls.is_empty() {
        let tc_deltas: Vec<Value> = turn
            .tool_calls
            .iter()
            .enumerate()
            .map(|(idx, tc)| {
                json!({
                    "index": idx,
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": tc.arguments_json
                    }
                })
            })
            .collect();
        events_data.push(
            json!({
                "id": completion_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model_name,
                "choices": [{
                    "index": 0,
                    "delta": { "tool_calls": tc_deltas },
                    "finish_reason": Value::Null
                }]
            })
            .to_string(),
        );
    }

    events_data.push(
        json!({
            "id": completion_id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model_name,
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": finish_reason
            }]
        })
        .to_string(),
    );
    events_data.push("[DONE]".to_string());

    let chunk_delay = turn.chunk_delay_ms;
    let sse_stream = stream::unfold((events_data.into_iter(), chunk_delay), |(mut iter, delay)| async move {
        let next = iter.next()?;
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let ev = Event::default().data(next);
        Some((Ok::<Event, Infallible>(ev), (iter, delay)))
    });

    Sse::new(sse_stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn split_utf8_chunks(s: &str, max_chars: usize) -> Vec<String> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in s.chars() {
        current.push(ch);
        count += 1;
        if count >= max_chars {
            out.push(std::mem::take(&mut current));
            count = 0;
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Deterministic Unicode-NFC Turkish-preserving embedding generator.
fn compute_deterministic_embedding(input: &str, dim: usize) -> Vec<f32> {
    let dim = dim.max(1);
    let mut vec = vec![0.0f32; dim];
    let nfc: String = input.nfc().collect();
    let chars: Vec<char> = nfc.chars().collect();

    if chars.is_empty() {
        vec[0] = 1.0;
        return vec;
    }

    // 1) Whole lowercased NFC words (high weight for lexical semantic similarity)
    for word in nfc.split_whitespace() {
        let lower = word.to_lowercase();
        let h = fnv1a_64(lower.as_bytes());
        let idx = (h as usize) % dim;
        vec[idx] += 3.0;
    }

    // 2) 3-char sliding windows preserving Turkish diacritics
    if chars.len() >= 3 {
        let mut buf = [0u8; 16];
        for win in chars.windows(3) {
            let mut key = Vec::with_capacity(12);
            for &ch in win {
                let encoded = ch.encode_utf8(&mut buf);
                key.extend_from_slice(encoded.as_bytes());
            }
            let h = fnv1a_64(&key);
            let idx = (h as usize) % dim;
            vec[idx] += 1.0;
        }
    }

    // 3) Individual UTF-8 chars
    let mut char_buf = [0u8; 4];
    for &ch in &chars {
        let encoded = ch.encode_utf8(&mut char_buf);
        let h = fnv1a_64(encoded.as_bytes());
        let idx = (h as usize) % dim;
        vec[idx] += 0.5;
    }

    let norm: f32 = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 && norm.is_finite() {
        for v in &mut vec {
            *v /= norm;
        }
    } else {
        vec[0] = 1.0;
    }
    vec
}

async fn handle_embeddings(
    State(state): State<Arc<Mutex<MockLlmState>>>,
    Json(payload): Json<Value>,
) -> Response {
    let (dim, fault, delay_ms, fixed) = {
        let mut st = state.lock().expect("llm state");
        st.embedding_call_count += 1;
        st.recorded_embedding_requests.push(payload.clone());
        (
            st.embedding_dim,
            st.embedding_fault.clone(),
            st.embedding_delay_ms,
            st.fixed_embedding.clone(),
        )
    };

    if delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }

    if let EmbeddingFault::HttpError(code, msg) = fault {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY);
        return (status, msg).into_response();
    }

    let inputs: Vec<String> = match payload.get("input") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|v| v.as_str().unwrap_or_default().to_string())
            .collect(),
        _ => vec![String::new()],
    };

    let model_name = payload
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("bge-m3")
        .to_string();

    let mut data = Vec::with_capacity(inputs.len());
    for (idx, text) in inputs.iter().enumerate() {
        let emb_val: Value = match &fault {
            EmbeddingFault::None => {
                let v = if let Some(ref f) = fixed {
                    f.clone()
                } else {
                    compute_deterministic_embedding(text, dim)
                };
                json!(v)
            }
            EmbeddingFault::InjectZeroNorm => {
                json!(vec![0.0f32; dim.max(1)])
            }
            EmbeddingFault::InjectEmpty => {
                json!([])
            }
            EmbeddingFault::WrongDim(wrong_d) => {
                let v = compute_deterministic_embedding(text, *wrong_d);
                json!(v)
            }
            EmbeddingFault::InjectNaN => {
                let mut arr = vec![json!(0.0); dim.max(2)];
                arr[0] = Value::Null;
                arr[1] = json!(1.0);
                Value::Array(arr)
            }
            EmbeddingFault::InjectInf => {
                // 1e40 is valid JSON f64 and overflows f32 to f32::INFINITY
                let mut arr = vec![json!(0.0); dim.max(2)];
                arr[0] = json!(1e40_f64);
                arr[1] = json!(1.0);
                Value::Array(arr)
            }
            EmbeddingFault::HttpError(_, _) => unreachable!(),
        };

        data.push(json!({
            "object": "embedding",
            "index": idx,
            "embedding": emb_val
        }));
    }

    Json(json!({
        "object": "list",
        "data": data,
        "model": model_name,
        "usage": {
            "prompt_tokens": 8,
            "total_tokens": 8
        }
    }))
    .into_response()
}

async fn handle_ollama_tags(State(state): State<Arc<Mutex<MockLlmState>>>) -> Json<Value> {
    let models = state.lock().expect("llm state").models.clone();
    let list: Vec<Value> = models
        .into_iter()
        .map(|name| {
            json!({
                "name": name,
                "model": name,
                "modified_at": "2026-12-05T12:00:00Z",
                "size": 4_000_000_000u64,
                "digest": "sha256:mockdigest"
            })
        })
        .collect();
    Json(json!({ "models": list }))
}

async fn handle_ollama_pull(
    State(state): State<Arc<Mutex<MockLlmState>>>,
    Json(payload): Json<Value>,
) -> Response {
    let (delay_ms, http_err, stream_err) = {
        let mut st = state.lock().expect("llm state");
        st.recorded_pull_requests.push(payload);
        (
            st.pull_delay_ms,
            st.pull_http_error.clone(),
            st.pull_stream_error.clone(),
        )
    };

    if let Some((code, msg)) = http_err {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (status, msg).into_response();
    }

    let mut lines = vec![
        format!("{}\n", json!({"status": "pulling manifest"})),
        format!(
            "{}\n",
            json!({"status": "downloading", "digest": "sha256:mock", "total": 1000, "completed": 500})
        ),
    ];

    if let Some(err) = stream_err {
        lines.push(format!("{}\n", json!({"error": err})));
    } else {
        lines.push(format!(
            "{}\n",
            json!({"status": "downloading", "digest": "sha256:mock", "total": 1000, "completed": 1000})
        ));
        lines.push(format!("{}\n", json!({"status": "success"})));
    }

    let ndjson_stream = stream::unfold((lines.into_iter(), delay_ms), |(mut iter, delay)| async move {
        let next = iter.next()?;
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        Some((Ok::<Bytes, Infallible>(Bytes::from(next)), (iter, delay)))
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .body(Body::from_stream(ndjson_stream))
        .expect("build pull response")
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    fn cosine(a: &[f32], b: &[f32]) -> f32 {
        let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
        let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
        dot / (na * nb)
    }

    #[tokio::test]
    async fn llm_chat_non_streaming_and_streaming_with_think_tools_xml_and_vision() {
        let srv = MockLlmServer::start().await.expect("start llm");
        srv.push_chat_turns([
            ScriptedChatTurn {
                content: Some("<think>checking inbox</think>".to_string()),
                tool_calls: vec![MockToolCall {
                    id: "call_1".to_string(),
                    name: "search_emails".to_string(),
                    arguments_json: r#"{"query":"FAT-2026"}"#.to_string(),
                }],
                ..Default::default()
            },
            ScriptedChatTurn {
                content: Some(
                    "<think>archiving</think><archive_email>{\"email_id\":\"e1\"}</archive_email>"
                        .to_string(),
                ),
                ..Default::default()
            },
        ]);
        srv.set_vision_response("İstanbul Şubesi OCR");

        let client = reqwest::Client::new();
        // Turn 1: non-streaming OpenAI tool_calls
        let r1: Value = client
            .post(format!("{}/chat/completions", srv.openai_v1_url()))
            .json(&json!({
                "model": "qwen3:8b",
                "stream": false,
                "messages": [{"role": "user", "content": "Find FAT-2026"}]
            }))
            .send()
            .await
            .expect("send")
            .json()
            .await
            .expect("json");
        assert_eq!(r1["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            r1["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "search_emails"
        );

        // Turn 2: streaming SSE with <think> and XML tool fallback
        let resp2 = client
            .post(format!("{}/v1/chat/completions", srv.base_url()))
            .json(&json!({
                "model": "qwen3:8b",
                "stream": true,
                "messages": [{"role": "user", "content": "Archive e1"}]
            }))
            .send()
            .await
            .expect("stream send");
        assert_eq!(resp2.status(), StatusCode::OK);
        let body2 = resp2.text().await.expect("sse text");
        assert!(body2.contains("data: [DONE]"));
        let mut reassembled = String::new();
        for frame in crate::harness::parse_sse_frames(&body2) {
            if frame.data.trim() == "[DONE]" {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(&frame.data) {
                if let Some(piece) = v["choices"][0]["delta"]["content"].as_str() {
                    reassembled.push_str(piece);
                }
            }
        }
        assert!(reassembled.contains("<think>archiving</think>"));
        assert!(reassembled.contains("<archive_email>"));

        // Vision detection
        let r_vis: Value = client
            .post(format!("{}/chat/completions", srv.base_url()))
            .json(&json!({
                "model": "qwen2.5vl:7b",
                "stream": false,
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "OCR this"},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
                    ]
                }]
            }))
            .send()
            .await
            .expect("vision")
            .json()
            .await
            .expect("vision json");
        assert_eq!(r_vis["choices"][0]["message"]["content"], "İstanbul Şubesi OCR");
        assert_eq!(srv.recorded_vision_requests().len(), 1);
        assert_eq!(srv.chat_call_count(), 3);

        srv.shutdown().await;
    }

    #[tokio::test]
    async fn llm_latency_and_error_injection() {
        let srv = MockLlmServer::start().await.expect("start");
        srv.set_global_chat_delay(30);
        srv.set_global_chat_error(Some((500, r#"{"error":"boom"}"#.to_string())));

        let client = reqwest::Client::new();
        let start = std::time::Instant::now();
        let resp = client
            .post(format!("{}/chat/completions", srv.openai_v1_url()))
            .json(&json!({"model": "qwen3:8b", "messages": []}))
            .send()
            .await
            .expect("send");
        assert!(start.elapsed() >= Duration::from_millis(25));
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        srv.shutdown().await;
    }

    #[tokio::test]
    async fn llm_embeddings_turkish_nfc_dim_and_faults() {
        let srv = MockLlmServer::start().await.expect("start");
        let client = reqwest::Client::new();

        // Default 1024 dim + Turkish NFC preservation (NFD vs NFC produce identical vectors)
        let r1: Value = client
            .post(format!("{}/embeddings", srv.openai_v1_url()))
            .json(&json!({
                "model": "bge-m3",
                "input": ["İstanbul ğüşıöçİ", "I\u{0307}stanbul g\u{0306}u\u{0308}s\u{0327}ıo\u{0308}c\u{0327}I\u{0307}"]
            }))
            .send()
            .await
            .expect("emb")
            .json()
            .await
            .expect("json");
        let v0: Vec<f32> = serde_json::from_value(r1["data"][0]["embedding"].clone()).unwrap();
        let v1: Vec<f32> = serde_json::from_value(r1["data"][1]["embedding"].clone()).unwrap();
        assert_eq!(v0.len(), 1024);
        assert!(cosine(&v0, &v1) > 0.99);

        // Dim switch to 1536
        srv.set_embedding_dim(1536);
        let r2: Value = client
            .post(format!("{}/embeddings", srv.openai_v1_url()))
            .json(&json!({"model": "text-embedding-3-small", "input": "test"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r2["data"][0]["embedding"].as_array().unwrap().len(), 1536);

        // ZeroNorm
        srv.set_embedding_fault(EmbeddingFault::InjectZeroNorm);
        let rz: Value = client
            .post(format!("{}/embeddings", srv.openai_v1_url()))
            .json(&json!({"input": "zero"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let vz: Vec<f32> = serde_json::from_value(rz["data"][0]["embedding"].clone()).unwrap();
        assert!(vz.iter().all(|&x| x == 0.0));

        // InjectNaN
        srv.set_embedding_fault(EmbeddingFault::InjectNaN);
        let rnan: Value = client
            .post(format!("{}/embeddings", srv.openai_v1_url()))
            .json(&json!({"input": "nan"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(rnan["data"][0]["embedding"][0].is_null());

        // InjectEmpty
        srv.set_embedding_fault(EmbeddingFault::InjectEmpty);
        let rempty: Value = client
            .post(format!("{}/embeddings", srv.openai_v1_url()))
            .json(&json!({"input": "empty"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(rempty["data"][0]["embedding"].as_array().unwrap().is_empty());

        // HttpError(502)
        srv.set_embedding_fault(EmbeddingFault::HttpError(502, "bad gateway".to_string()));
        let r502 = client
            .post(format!("{}/embeddings", srv.openai_v1_url()))
            .json(&json!({"input": "err"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r502.status(), StatusCode::BAD_GATEWAY);

        srv.shutdown().await;
    }

    #[tokio::test]
    async fn llm_models_tags_and_ollama_pull_ndjson() {
        let srv = MockLlmServer::start().await.expect("start");
        srv.set_models(vec!["qwen3:8b".to_string()]);
        srv.set_pull_delay_ms(5);

        let client = reqwest::Client::new();
        let models: Value = client
            .get(format!("{}/models", srv.openai_v1_url()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(models["data"][0]["id"], "qwen3:8b");

        let tags: Value = client
            .get(format!("{}/api/tags", srv.base_url()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(tags["models"][0]["name"], "qwen3:8b");

        let pull_resp = client
            .post(format!("{}/api/pull", srv.base_url()))
            .json(&json!({"name": "qwen3:8b"}))
            .send()
            .await
            .unwrap();
        let mut bytes = Vec::new();
        let mut s = pull_resp.bytes_stream();
        while let Some(chunk) = s.next().await {
            bytes.extend_from_slice(&chunk.unwrap());
        }
        let ndjson = String::from_utf8(bytes).unwrap();
        assert!(ndjson.contains("pulling manifest"));
        assert!(ndjson.contains("\"status\":\"success\""));

        srv.set_pull_stream_error(Some("model not found".to_string()));
        let err_ndjson = client
            .post(format!("{}/api/pull", srv.base_url()))
            .json(&json!({"name": "bad:model"}))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(err_ndjson.contains("model not found"));

        srv.shutdown().await;
    }
}
