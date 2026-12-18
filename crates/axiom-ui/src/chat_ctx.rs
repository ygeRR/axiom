use crate::api::{
    api_delete, api_download_blob_auto, api_get, api_post_empty, api_post_json, api_put_json,
    fetch_stream_ticket,
};
use axiom_shared::{
    ChatMessageDto, ChatSessionDetailDto, ChatSessionDto, ChatSseEvent, ChatToolCallDto,
    CreateChatSessionRequest, EditChatMessageRequest, PinChatMessageResponse,
    RegenerateChatResponse, SendChatMessageRequest, SendChatMessageResponse, TruncateChatRequest,
    TruncateChatResponse, UpdateChatSessionRequest,
};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{EventSource, MessageEvent};

struct ActiveEventSource {
    es: EventSource,
    _onmessage: Closure<dyn FnMut(MessageEvent)>,
    _onerror: Closure<dyn FnMut(web_sys::ErrorEvent)>,
}

impl Drop for ActiveEventSource {
    fn drop(&mut self) {
        self.es.close();
    }
}

#[derive(Clone, Copy)]
pub struct ChatContext {
    pub sessions: RwSignal<Vec<ChatSessionDto>>,
    pub sessions_loaded: RwSignal<bool>,
    pub active_session_id: RwSignal<Option<String>>,
    pub messages: RwSignal<Vec<ChatMessageDto>>,
    pub sending: RwSignal<bool>,
    pub phase: RwSignal<Option<String>>,
    pub streaming_msg_id: RwSignal<Option<String>>,
    pub error_msg: RwSignal<Option<String>>,
    pub document_toast: RwSignal<Option<String>>,
    pub new_session_account_scope: RwSignal<Option<String>>,
    pub new_session_project_scope: RwSignal<Option<String>>,
    active_streams: StoredValue<Rc<RefCell<HashMap<String, ActiveEventSource>>>, LocalStorage>,
}

impl ChatContext {
    pub fn load_sessions(&self) {
        let sessions_sig = self.sessions;
        let loaded_sig = self.sessions_loaded;
        let err_sig = self.error_msg;
        spawn_local(async move {
            match api_get::<Vec<ChatSessionDto>>("/chat").await {
                Ok(list) => {
                    if sessions_sig.try_get_untracked().is_some() {
                        sessions_sig.set(list);
                    }
                }
                Err(e) => {
                    if err_sig.try_get_untracked().is_some() {
                        err_sig.set(Some(e));
                    }
                }
            }
            if loaded_sig.try_get_untracked().is_some() {
                loaded_sig.set(true);
            }
        });
    }

    pub fn select_session(&self, session_id: String) {
        self.active_session_id.set(Some(session_id.clone()));
        self.error_msg.set(None);
        let ctx = *self;
        spawn_local(async move {
            match api_get::<ChatSessionDetailDto>(&format!("/chat/{session_id}")).await {
                Ok(detail) => {
                    if ctx.active_session_id.try_get_untracked().flatten().as_deref()
                        == Some(session_id.as_str())
                    {
                        ctx.sessions.update(|list| {
                            if let Some(s) = list.iter_mut().find(|x| x.id == detail.session.id) {
                                *s = detail.session.clone();
                            }
                        });
                        let generating_mid = detail
                            .messages
                            .iter()
                            .rev()
                            .find(|m| m.status == "generating")
                            .map(|m| m.id.clone());
                        ctx.messages.set(detail.messages);
                        if let Some(mid) = generating_mid {
                            ctx.sending.set(true);
                            ctx.streaming_msg_id.set(Some(mid.clone()));
                            ctx.connect_to_stream(session_id, mid);
                        } else {
                            ctx.sending.set(false);
                            ctx.streaming_msg_id.set(None);
                            ctx.phase.set(None);
                        }
                    }
                }
                Err(e) => {
                    if ctx.error_msg.try_get_untracked().is_some() {
                        ctx.error_msg.set(Some(e));
                    }
                }
            }
        });
    }

    pub fn create_new_session(&self, title: Option<String>, account_scope_id: Option<String>) {
        let explicit_acct = account_scope_id.is_some();
        let acct_scope = account_scope_id.or_else(|| self.new_session_account_scope.get_untracked());
        let proj_scope = if explicit_acct {
            None
        } else {
            self.new_session_project_scope.get_untracked()
        };
        self.create_new_session_scoped(title, acct_scope, proj_scope);
    }

    pub fn create_new_session_scoped(
        &self,
        title: Option<String>,
        account_scope_id: Option<String>,
        project_scope_id: Option<String>,
    ) {
        let ctx = *self;
        spawn_local(async move {
            let req = CreateChatSessionRequest {
                title,
                account_scope_id,
                project_scope_id,
                branch_from_session_id: None,
                branch_up_to_message_id: None,
            };
            match api_post_json::<ChatSessionDto, _>("/chat", &req).await {
                Ok(sess) => {
                    let sid = sess.id.clone();
                    ctx.sessions.update(|list| list.insert(0, sess));
                    ctx.active_session_id.set(Some(sid));
                    ctx.messages.set(Vec::new());
                    ctx.error_msg.set(None);
                }
                Err(e) => ctx.error_msg.set(Some(e)),
            }
        });
    }

    pub fn send_message(&self, question: String) {
        let q = question.trim().to_string();
        if q.is_empty() || self.sending.get_untracked() {
            return;
        }
        self.sending.set(true);
        self.error_msg.set(None);
        self.phase.set(Some("searching".to_string()));

        let ctx = *self;
        spawn_local(async move {
            let sid = match ctx.active_session_id.get_untracked() {
                Some(id) => id,
                None => {
                    let req = CreateChatSessionRequest {
                        title: None,
                        account_scope_id: ctx.new_session_account_scope.get_untracked(),
                        project_scope_id: ctx.new_session_project_scope.get_untracked(),
                        branch_from_session_id: None,
                        branch_up_to_message_id: None,
                    };
                    match api_post_json::<ChatSessionDto, _>("/chat", &req).await {
                        Ok(sess) => {
                            let id = sess.id.clone();
                            ctx.sessions.update(|list| list.insert(0, sess));
                            ctx.active_session_id.set(Some(id.clone()));
                            id
                        }
                        Err(e) => {
                            ctx.error_msg.set(Some(e));
                            ctx.sending.set(false);
                            ctx.phase.set(None);
                            return;
                        }
                    }
                }
            };

            let req = SendChatMessageRequest { question: q.clone() };
            match api_post_json::<SendChatMessageResponse, _>(&format!("/chat/{sid}/message"), &req)
                .await
            {
                Ok(resp) => {
                    let now_s = chrono::Utc::now().to_rfc3339();
                    ctx.messages.update(|list| {
                        list.push(ChatMessageDto {
                            id: resp.user_msg_id.clone(),
                            session_id: sid.clone(),
                            role: "user".to_string(),
                            content: q,
                            thinking_content: None,
                            tool_calls: Vec::new(),
                            citations: Vec::new(),
                            status: "completed".to_string(),
                            is_pinned: false,
                            created_at: now_s.clone(),
                        });
                        list.push(ChatMessageDto {
                            id: resp.assistant_msg_id.clone(),
                            session_id: sid.clone(),
                            role: "assistant".to_string(),
                            content: String::new(),
                            thinking_content: None,
                            tool_calls: Vec::new(),
                            citations: Vec::new(),
                            status: "generating".to_string(),
                            is_pinned: false,
                            created_at: now_s,
                        });
                    });
                    ctx.streaming_msg_id.set(Some(resp.assistant_msg_id.clone()));
                    ctx.connect_to_stream(sid, resp.assistant_msg_id);
                }
                Err(e) => {
                    ctx.error_msg.set(Some(e));
                    ctx.sending.set(false);
                    ctx.phase.set(None);
                }
            }
        });
    }

    pub fn stop_generation(&self, message_id: String) {
        let Some(sid) = self.active_session_id.get_untracked() else {
            return;
        };
        let ctx = *self;
        spawn_local(async move {
            let _ = api_post_empty::<Value>(&format!("/chat/{sid}/message/{message_id}/stop")).await;
            ctx.close_stream(&message_id);
            ctx.messages.update(|list| {
                if let Some(m) = list.iter_mut().find(|x| x.id == message_id) {
                    if m.status == "generating" {
                        m.status = "cancelled".to_string();
                    }
                }
            });
            ctx.sending.set(false);
            ctx.phase.set(None);
            ctx.streaming_msg_id.set(None);
            if let Ok(detail) = api_get::<ChatSessionDetailDto>(&format!("/chat/{sid}")).await {
                if ctx.active_session_id.try_get_untracked().flatten().as_deref() == Some(sid.as_str()) {
                    ctx.messages.set(detail.messages);
                }
            }
        });
    }

    pub fn regenerate_message(&self, message_id: String) {
        if self.sending.get_untracked() {
            return;
        }
        let Some(sid) = self.active_session_id.get_untracked() else {
            return;
        };
        self.sending.set(true);
        self.phase.set(Some("searching".to_string()));
        let ctx = *self;
        spawn_local(async move {
            match api_post_empty::<RegenerateChatResponse>(&format!(
                "/chat/{sid}/message/{message_id}/regenerate"
            ))
            .await
            {
                Ok(resp) => {
                    ctx.select_session_and_attach(sid, resp.assistant_msg_id);
                }
                Err(e) => {
                    ctx.error_msg.set(Some(e));
                    ctx.sending.set(false);
                    ctx.phase.set(None);
                }
            }
        });
    }

    pub fn edit_message(&self, message_id: String, new_content: String) {
        if self.sending.get_untracked() {
            return;
        }
        let trimmed = new_content.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let Some(sid) = self.active_session_id.get_untracked() else {
            return;
        };
        self.sending.set(true);
        self.phase.set(Some("searching".to_string()));
        let ctx = *self;
        spawn_local(async move {
            let req = EditChatMessageRequest { content: trimmed };
            match api_post_json::<RegenerateChatResponse, _>(
                &format!("/chat/{sid}/message/{message_id}/edit"),
                &req,
            )
            .await
            {
                Ok(resp) => {
                    ctx.select_session_and_attach(sid, resp.assistant_msg_id);
                }
                Err(e) => {
                    ctx.error_msg.set(Some(e));
                    ctx.sending.set(false);
                    ctx.phase.set(None);
                }
            }
        });
    }

    fn select_session_and_attach(&self, sid: String, assistant_msg_id: String) {
        let ctx = *self;
        spawn_local(async move {
            if let Ok(detail) = api_get::<ChatSessionDetailDto>(&format!("/chat/{sid}")).await {
                if ctx.active_session_id.try_get_untracked().flatten().as_deref()
                    != Some(sid.as_str())
                {
                    return;
                }
                ctx.messages.set(detail.messages);
            }
            if ctx.active_session_id.try_get_untracked().flatten().as_deref()
                == Some(sid.as_str())
            {
                ctx.streaming_msg_id.set(Some(assistant_msg_id.clone()));
                ctx.connect_to_stream(sid, assistant_msg_id);
            }
        });
    }

    pub fn toggle_pin_message(&self, message_id: String) {
        let Some(sid) = self.active_session_id.get_untracked() else {
            return;
        };
        let ctx = *self;
        spawn_local(async move {
            if let Ok(resp) = api_post_empty::<PinChatMessageResponse>(&format!(
                "/chat/{sid}/message/{message_id}/pin"
            ))
            .await
            {
                ctx.messages.update(|list| {
                    if let Some(m) = list.iter_mut().find(|x| x.id == message_id) {
                        m.is_pinned = resp.is_pinned;
                    }
                });
            }
        });
    }

    pub fn truncate_from(&self, from_index: usize) {
        let Some(sid) = self.active_session_id.get_untracked() else {
            return;
        };
        let ctx = *self;
        spawn_local(async move {
            let req = TruncateChatRequest { from_index };
            if api_post_json::<TruncateChatResponse, _>(&format!("/chat/{sid}/truncate"), &req)
                .await
                .is_ok()
            {
                ctx.messages.update(|list| {
                    if from_index < list.len() {
                        list.truncate(from_index);
                    }
                });
                ctx.load_sessions();
            }
        });
    }

    pub fn delete_message(&self, message_id: String) {
        let ctx = *self;
        spawn_local(async move {
            if api_delete::<Value>(&format!("/chat/message/{message_id}"))
                .await
                .is_ok()
            {
                ctx.messages.update(|list| list.retain(|m| m.id != message_id));
                ctx.load_sessions();
            }
        });
    }

    pub fn branch_from_message(&self, message_id: String, branched_notice: String) {
        let Some(sid) = self.active_session_id.get_untracked() else {
            return;
        };
        let sess_info = self
            .sessions
            .get_untracked()
            .into_iter()
            .find(|s| s.id == sid);
        let title = sess_info
            .as_ref()
            .map(|s| format!("{} (Branch)", s.title))
            .unwrap_or_else(|| "Branched Conversation".to_string());
        let scope = sess_info.as_ref().and_then(|s| s.account_scope_id.clone());
        let proj_scope = sess_info.and_then(|s| s.project_scope_id);

        let ctx = *self;
        spawn_local(async move {
            let req = CreateChatSessionRequest {
                title: Some(title),
                account_scope_id: scope,
                project_scope_id: proj_scope,
                branch_from_session_id: Some(sid),
                branch_up_to_message_id: Some(message_id),
            };
            match api_post_json::<ChatSessionDto, _>("/chat", &req).await {
                Ok(new_sess) => {
                    let new_id = new_sess.id.clone();
                    ctx.sessions.update(|list| list.insert(0, new_sess));
                    ctx.document_toast.set(Some(branched_notice));
                    ctx.select_session(new_id);
                }
                Err(e) => ctx.error_msg.set(Some(e)),
            }
        });
    }

    pub fn rename_session(&self, session_id: String, new_title: String) {
        let trimmed = new_title.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let ctx = *self;
        spawn_local(async move {
            let req = UpdateChatSessionRequest {
                title: Some(trimmed),
                is_pinned: None,
                account_scope_id: None,
                clear_account_scope: None,
                project_scope_id: None,
                clear_project_scope: None,
            };
            if let Ok(updated) =
                api_put_json::<ChatSessionDto, _>(&format!("/chat/{session_id}"), &req).await
            {
                ctx.sessions.update(|list| {
                    if let Some(s) = list.iter_mut().find(|x| x.id == session_id) {
                        s.title = updated.title;
                        s.updated_at = updated.updated_at;
                    }
                });
            }
        });
    }

    pub fn toggle_pin_session(&self, session_id: String, next_pinned: bool) {
        let ctx = *self;
        spawn_local(async move {
            let req = UpdateChatSessionRequest {
                title: None,
                is_pinned: Some(next_pinned),
                account_scope_id: None,
                clear_account_scope: None,
                project_scope_id: None,
                clear_project_scope: None,
            };
            if api_put_json::<ChatSessionDto, _>(&format!("/chat/{session_id}"), &req)
                .await
                .is_ok()
            {
                ctx.load_sessions();
            }
        });
    }

    pub fn update_session_scope(&self, session_id: String, scope_id: Option<String>) {
        let cur_proj = self
            .sessions
            .get_untracked()
            .into_iter()
            .find(|s| s.id == session_id)
            .and_then(|s| s.project_scope_id);
        self.update_session_scopes(session_id, scope_id, cur_proj);
    }

    pub fn update_session_scopes(
        &self,
        session_id: String,
        account_scope_id: Option<String>,
        project_scope_id: Option<String>,
    ) {
        let ctx = *self;
        spawn_local(async move {
            let clean_acct = account_scope_id.filter(|s| !s.trim().is_empty());
            let clean_proj = project_scope_id.filter(|s| !s.trim().is_empty());
            let clear_acct = clean_acct.is_none();
            let clear_proj = clean_proj.is_none();
            let req = UpdateChatSessionRequest {
                title: None,
                is_pinned: None,
                account_scope_id: Some(clean_acct),
                clear_account_scope: if clear_acct { Some(true) } else { None },
                project_scope_id: Some(clean_proj),
                clear_project_scope: if clear_proj { Some(true) } else { None },
            };
            if let Ok(updated) =
                api_put_json::<ChatSessionDto, _>(&format!("/chat/{session_id}"), &req).await
            {
                ctx.sessions.update(|list| {
                    if let Some(s) = list.iter_mut().find(|x| x.id == session_id) {
                        s.account_scope_id = updated.account_scope_id;
                        s.project_scope_id = updated.project_scope_id;
                    }
                });
            }
        });
    }

    pub fn delete_session(&self, session_id: String) {
        let ctx = *self;
        spawn_local(async move {
            if api_delete::<Value>(&format!("/chat/{session_id}"))
                .await
                .is_ok()
            {
                ctx.sessions.update(|list| list.retain(|s| s.id != session_id));
                if ctx.active_session_id.get_untracked().as_deref() == Some(session_id.as_str()) {
                    let next = ctx.sessions.get_untracked().first().map(|s| s.id.clone());
                    if let Some(nid) = next {
                        ctx.select_session(nid);
                    } else {
                        ctx.active_session_id.set(None);
                        ctx.messages.set(Vec::new());
                    }
                }
            }
        });
    }

    fn close_stream(&self, message_id: &str) {
        self.active_streams.with_value(|map| {
            map.borrow_mut().remove(message_id);
        });
    }

    pub fn connect_to_stream(&self, session_id: String, message_id: String) {
        let already_open = self
            .active_streams
            .with_value(|map| map.borrow().contains_key(&message_id));
        if already_open {
            return;
        }

        let ctx = *self;
        let streams_ref = self.active_streams.get_value();
        spawn_local(async move {
            let Ok(ticket) = fetch_stream_ticket().await else {
                ctx.sending.set(false);
                ctx.phase.set(None);
                ctx.streaming_msg_id.set(None);
                return;
            };

            let url = format!(
                "/api/chat/stream/{message_id}?ticket={}",
                js_sys::encode_uri_component(&ticket)
            );
            let Ok(es) = EventSource::new(&url) else {
                ctx.sending.set(false);
                ctx.phase.set(None);
                ctx.streaming_msg_id.set(None);
                return;
            };

            let mid_msg = message_id.clone();
            let sid_msg = session_id.clone();
            let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
                let Some(raw) = ev.data().as_string() else {
                    return;
                };
                let Ok(parsed) = serde_json::from_str::<ChatSseEvent>(&raw) else {
                    return;
                };
                match parsed {
                    ChatSseEvent::Buffer {
                        text,
                        thinking_text,
                    } => {
                        ctx.messages.update(|list| {
                            if let Some(m) = list.iter_mut().find(|x| x.id == mid_msg) {
                                if !text.is_empty() && m.content.is_empty() {
                                    m.content = text;
                                }
                                if !thinking_text.is_empty()
                                    && m.thinking_content.as_deref().unwrap_or("").is_empty()
                                {
                                    m.thinking_content = Some(thinking_text);
                                }
                            }
                        });
                    }
                    ChatSseEvent::Chunk { text } => {
                        ctx.phase.set(Some("generating".to_string()));
                        ctx.messages.update(|list| {
                            if let Some(m) = list.iter_mut().find(|x| x.id == mid_msg) {
                                m.content.push_str(&text);
                            }
                        });
                    }
                    ChatSseEvent::Think { text } => {
                        ctx.phase.set(Some("thinking".to_string()));
                        ctx.messages.update(|list| {
                            if let Some(m) = list.iter_mut().find(|x| x.id == mid_msg) {
                                let cur = m.thinking_content.get_or_insert_with(String::new);
                                cur.push_str(&text);
                            }
                        });
                    }
                    ChatSseEvent::Phase { phase } => {
                        ctx.phase.set(Some(phase));
                    }
                    ChatSseEvent::ToolCallStart {
                        id,
                        name,
                        arguments,
                    } => {
                        ctx.phase.set(Some("tool".to_string()));
                        let parsed_args = arguments
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok());
                        ctx.messages.update(|list| {
                            if let Some(m) = list.iter_mut().find(|x| x.id == mid_msg) {
                                if !m.tool_calls.iter().any(|t| t.id == id) {
                                    m.tool_calls.push(ChatToolCallDto {
                                        id,
                                        name,
                                        arguments: parsed_args,
                                        result_preview: None,
                                        status: Some("running".to_string()),
                                    });
                                }
                            }
                        });
                    }
                    ChatSseEvent::ToolCallResult { id, result, .. } => {
                        ctx.messages.update(|list| {
                            if let Some(m) = list.iter_mut().find(|x| x.id == mid_msg) {
                                if let Some(tc) = m.tool_calls.iter_mut().find(|t| t.id == id) {
                                    tc.result_preview = Some(result);
                                    tc.status = Some("completed".to_string());
                                }
                            }
                        });
                    }
                    ChatSseEvent::Citations { citations } => {
                        ctx.messages.update(|list| {
                            if let Some(m) = list.iter_mut().find(|x| x.id == mid_msg) {
                                m.citations = citations;
                            }
                        });
                    }
                    ChatSseEvent::TitleUpdate { title } => {
                        ctx.sessions.update(|list| {
                            if let Some(s) = list.iter_mut().find(|x| x.id == sid_msg) {
                                s.title = title;
                            }
                        });
                    }
                    ChatSseEvent::DocumentReady {
                        title,
                        format,
                        download_url,
                        ..
                    } => {
                        ctx.document_toast.set(Some(title.clone()));
                        if let Some(dl_url) = download_url {
                            let fallback = format!("{title}.{format}");
                            spawn_local(async move {
                                let _ = api_download_blob_auto(&dl_url, &fallback).await;
                            });
                        }
                    }
                    ChatSseEvent::Done {
                        text,
                        thinking_content,
                        citations,
                    } => {
                        ctx.messages.update(|list| {
                            if let Some(m) = list.iter_mut().find(|x| x.id == mid_msg) {
                                m.status = "completed".to_string();
                                if !text.is_empty() || m.content.is_empty() {
                                    m.content = text;
                                }
                                if thinking_content.is_some() {
                                    m.thinking_content = thinking_content;
                                }
                                if !citations.is_empty() {
                                    m.citations = citations;
                                }
                            }
                        });
                        ctx.sending.set(false);
                        ctx.phase.set(None);
                        ctx.streaming_msg_id.set(None);
                        ctx.close_stream(&mid_msg);
                        ctx.load_sessions();
                    }
                    ChatSseEvent::Error { error } => {
                        ctx.messages.update(|list| {
                            if let Some(m) = list.iter_mut().find(|x| x.id == mid_msg) {
                                m.status = "error".to_string();
                                if m.content.is_empty() {
                                    m.content = format!("[Error: {error}]");
                                }
                            }
                        });
                        ctx.error_msg.set(Some(error));
                        ctx.sending.set(false);
                        ctx.phase.set(None);
                        ctx.streaming_msg_id.set(None);
                        ctx.close_stream(&mid_msg);
                    }
                }
            });

            let es_err = es.clone();
            let mid_err = message_id.clone();
            let sid_err = session_id.clone();
            let onerror = Closure::<dyn FnMut(web_sys::ErrorEvent)>::new(move |_| {
                es_err.close();
                ctx.close_stream(&mid_err);
                let still_gen = ctx
                    .messages
                    .try_get_untracked()
                    .map(|list| {
                        list.iter()
                            .find(|m| m.id == mid_err)
                            .map(|m| m.status == "generating")
                            .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if still_gen {
                    let sid_rec = sid_err.clone();
                    spawn_local(async move {
                        TimeoutFuture::new(350).await;
                        ctx.select_session(sid_rec);
                    });
                } else {
                    ctx.sending.set(false);
                    ctx.phase.set(None);
                    ctx.streaming_msg_id.set(None);
                }
            });

            es.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
            es.set_onerror(Some(onerror.as_ref().unchecked_ref()));

            streams_ref.borrow_mut().insert(
                message_id,
                ActiveEventSource {
                    es,
                    _onmessage: onmessage,
                    _onerror: onerror,
                },
            );
        });
    }
}

pub fn provide_chat_context() -> ChatContext {
    let auth = crate::context::use_auth();
    let ctx = ChatContext {
        sessions: RwSignal::new(Vec::new()),
        sessions_loaded: RwSignal::new(false),
        active_session_id: RwSignal::new(None),
        messages: RwSignal::new(Vec::new()),
        sending: RwSignal::new(false),
        phase: RwSignal::new(None),
        streaming_msg_id: RwSignal::new(None),
        error_msg: RwSignal::new(None),
        document_toast: RwSignal::new(None),
        new_session_account_scope: RwSignal::new(None),
        new_session_project_scope: RwSignal::new(None),
        active_streams: StoredValue::new_local(Rc::new(RefCell::new(HashMap::new()))),
    };
    provide_context(ctx);

    Effect::new(move |_| {
        if auth.user.get().is_some() {
            ctx.load_sessions();
        } else {
            ctx.active_streams.with_value(|m| m.borrow_mut().clear());
            ctx.sessions.set(Vec::new());
            ctx.sessions_loaded.set(false);
            ctx.active_session_id.set(None);
            ctx.messages.set(Vec::new());
            ctx.sending.set(false);
            ctx.phase.set(None);
            ctx.streaming_msg_id.set(None);
            ctx.new_session_account_scope.set(None);
            ctx.new_session_project_scope.set(None);
        }
    });

    ctx
}

pub fn use_chat() -> ChatContext {
    expect_context::<ChatContext>()
}
