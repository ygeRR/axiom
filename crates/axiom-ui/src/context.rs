use crate::api::{
    api_get, api_post_empty, clear_tokens, current_timezone_offset_minutes,
    store_timezone_offset_minutes, store_tokens,
};
use crate::i18n::I18nContext;
use axiom_shared::{
    app_version_tag, AuthResponse, CancelComposeResponse, ComposeQueuedResponse, MeResponse,
    OutboundStatus, PendingOutboundDto, PublicUser, SetupStatusResponse, StreamTicketResponse,
    ThemeId, UserRole, UserSettingsDto, VersionResponse, WsEnvelope,
};
use chrono::{DateTime, FixedOffset, Utc};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{CloseEvent, MessageEvent, WebSocket};

pub const THEME_STORAGE_KEY: &str = "axiom_theme";

pub fn read_ui_pref(key: &str) -> Option<String> {
    web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|ls| ls.get_item(key).ok().flatten())
}

pub fn write_ui_pref(key: &str, value: &str) {
    if let Some(ls) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = ls.set_item(key, value);
    }
}

/// Attaches a temporary window `Escape` listener while `is_open` is true and tears it down
/// immediately on close, yielding to any open `CustomSelect` popover (SYN-041).
pub fn bind_escape_close(is_open: Signal<bool>, on_close: Callback<()>) {
    Effect::new(move |_| {
        if !is_open.get() {
            return;
        }
        let Some(win) = web_sys::window() else {
            return;
        };
        let cb = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(
            move |ev: web_sys::KeyboardEvent| {
                if ev.key() == "Escape" {
                    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                        if doc
                            .query_selector(".custom-select-popover")
                            .ok()
                            .flatten()
                            .is_some()
                        {
                            return;
                        }
                    }
                    ev.prevent_default();
                    ev.stop_propagation();
                    on_close.run(());
                }
            },
        );
        let _ = win.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref());
        let js_fn = cb.into_js_value();
        on_cleanup(move || {
            if let Some(w) = web_sys::window() {
                let _ = w.remove_event_listener_with_callback("keydown", js_fn.unchecked_ref());
            }
        });
    });
}

fn normalize_theme(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "solarized" {
        return "solarized-light".to_string();
    }
    if ThemeId::ALL.iter().any(|t| t.as_str() == lower) {
        lower
    } else {
        "dark".to_string()
    }
}

#[derive(Clone, Copy)]
pub struct AppPreferencesContext {
    pub app_version: RwSignal<String>,
    pub update_available_tag: RwSignal<Option<String>>,
    pub theme: RwSignal<String>,
    pub enable_chat_bubble: RwSignal<bool>,
    pub enable_sent_via_axiom: RwSignal<bool>,
    pub disable_onboarding: RwSignal<bool>,
    pub show_onboarding_modal: RwSignal<bool>,
    pub timezone_offset_minutes: RwSignal<i32>,
}

impl AppPreferencesContext {
    pub fn local_offset(&self) -> FixedOffset {
        let mins = self.timezone_offset_minutes.get_untracked().clamp(-720, 840);
        FixedOffset::east_opt(mins * 60).unwrap_or_else(|| FixedOffset::east_opt(3 * 3600).unwrap())
    }

    pub fn local_today_ymd(&self) -> String {
        Utc::now()
            .with_timezone(&self.local_offset())
            .format("%Y-%m-%d")
            .to_string()
    }

    pub fn format_local_hm(&self, iso_ts: &str) -> String {
        let off = {
            let mins = self.timezone_offset_minutes.get().clamp(-720, 840);
            FixedOffset::east_opt(mins * 60)
                .unwrap_or_else(|| FixedOffset::east_opt(3 * 3600).unwrap())
        };
        DateTime::parse_from_rfc3339(iso_ts.trim())
            .map(|dt| dt.with_timezone(&off).format("%H:%M").to_string())
            .unwrap_or_else(|_| iso_ts.chars().take(16).collect())
    }

    pub fn set_theme(&self, new_theme: &str) {
        let t = normalize_theme(new_theme);
        if let Some(win) = web_sys::window() {
            if let Ok(Some(ls)) = win.local_storage() {
                let _ = ls.set_item(THEME_STORAGE_KEY, &t);
            }
            if let Some(doc) = win.document() {
                if let Some(el) = doc.document_element() {
                    let _ = el.set_attribute("data-theme", &t);
                }
            }
        }
        self.theme.set(t);
    }

    pub fn sync_from_server(&self, dto: &UserSettingsDto, i18n: &I18nContext) {
        self.set_theme(&dto.theme);
        if !dto.language.trim().is_empty() && dto.language != i18n.lang.get_untracked() {
            i18n.set_language(&dto.language);
        }
        self.enable_chat_bubble.set(dto.enable_chat_bubble);
        self.enable_sent_via_axiom.set(dto.enable_sent_via_axiom);
        self.disable_onboarding.set(dto.disable_onboarding);
        store_timezone_offset_minutes(dto.timezone_offset_minutes);
        self.timezone_offset_minutes
            .set(dto.timezone_offset_minutes);
    }
}

pub fn provide_app_preferences() -> AppPreferencesContext {
    let mut initial_theme = "dark".to_string();
    if let Some(win) = web_sys::window() {
        if let Ok(Some(ls)) = win.local_storage() {
            if let Ok(Some(saved)) = ls.get_item(THEME_STORAGE_KEY) {
                initial_theme = normalize_theme(&saved);
            }
        }
        if let Some(doc) = win.document() {
            if let Some(el) = doc.document_element() {
                let _ = el.set_attribute("data-theme", &initial_theme);
            }
        }
    }

    let app_version = RwSignal::new(app_version_tag());
    let update_available_tag = RwSignal::new(None);
    let theme = RwSignal::new(initial_theme);
    let enable_chat_bubble = RwSignal::new(false);
    let enable_sent_via_axiom = RwSignal::new(true);
    let disable_onboarding = RwSignal::new(false);
    let show_onboarding_modal = RwSignal::new(false);
    let timezone_offset_minutes = RwSignal::new(current_timezone_offset_minutes());

    let ctx = AppPreferencesContext {
        app_version,
        update_available_tag,
        theme,
        enable_chat_bubble,
        enable_sent_via_axiom,
        disable_onboarding,
        show_onboarding_modal,
        timezone_offset_minutes,
    };
    provide_context(ctx);

    Effect::new(move |_| {
        store_timezone_offset_minutes(timezone_offset_minutes.get());
    });

    Effect::new(move |_| {
        let v = app_version.get();
        if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
            doc.set_title(&format!("Axiom {v}"));
        }
    });

    spawn_local(async move {
        if let Ok(vr) = api_get::<VersionResponse>("/version").await {
            if !vr.version.is_empty() && app_version.try_get_untracked().is_some() {
                app_version.set(vr.version);
            }
        }
    });

    ctx
}

pub fn use_preferences() -> AppPreferencesContext {
    expect_context::<AppPreferencesContext>()
}

#[derive(Clone, Copy)]
pub struct AuthContext {
    pub user: RwSignal<Option<PublicUser>>,
    pub needs_setup: RwSignal<bool>,
    pub loading: RwSignal<bool>,
}

impl AuthContext {
    pub fn is_admin(&self) -> bool {
        self.user
            .get()
            .map(|u| u.role == UserRole::Admin)
            .unwrap_or(false)
    }

    pub fn can_write(&self) -> bool {
        self.user
            .get()
            .map(|u| u.role.can_write())
            .unwrap_or(false)
    }

    pub fn set_logged_in(&self, resp: AuthResponse) {
        store_tokens(&resp.access_token, &resp.refresh_token);
        self.user.set(Some(resp.user));
    }

    pub fn complete_setup(&self, resp: AuthResponse) {
        self.needs_setup.set(false);
        self.set_logged_in(resp);
    }

    pub fn logout(&self) {
        let user_sig = self.user;
        spawn_local(async move {
            let _: Result<Value, _> = api_post_empty("/auth/logout").await;
            clear_tokens();
            if user_sig.try_get_untracked().is_some() {
                user_sig.set(None);
            }
        });
    }
}

pub fn provide_auth_context() -> AuthContext {
    let user = RwSignal::new(None);
    let needs_setup = RwSignal::new(false);
    let loading = RwSignal::new(true);
    let ctx = AuthContext {
        user,
        needs_setup,
        loading,
    };
    provide_context(ctx);

    spawn_local(async move {
        if let Ok(status) = api_get::<SetupStatusResponse>("/auth/setup-status").await {
            if needs_setup.try_get_untracked().is_some() {
                needs_setup.set(status.needs_setup);
            }
            if !status.needs_setup {
                match api_get::<MeResponse>("/auth/me").await {
                    Ok(me) => {
                        if user.try_get_untracked().is_some() {
                            user.set(me.user);
                        }
                    }
                    Err(_) => {
                        clear_tokens();
                        if user.try_get_untracked().is_some() {
                            user.set(None);
                        }
                    }
                }
            }
        }
        if loading.try_get_untracked().is_some() {
            loading.set(false);
        }
    });

    ctx
}

pub fn use_auth() -> AuthContext {
    expect_context::<AuthContext>()
}

#[derive(Clone, Copy)]
pub struct WsContext {
    pub connected: RwSignal<bool>,
    pub last_event: RwSignal<Option<WsEnvelope>>,
}

struct ActiveSocket {
    ws: WebSocket,
    _onopen: Closure<dyn FnMut()>,
    _onmessage: Closure<dyn FnMut(MessageEvent)>,
    _onerror: Closure<dyn FnMut(web_sys::ErrorEvent)>,
    _onclose: Closure<dyn FnMut(CloseEvent)>,
}

impl Drop for ActiveSocket {
    fn drop(&mut self) {
        let _ = self.ws.close();
    }
}

struct CloseSignalState {
    closed: bool,
    waker: Option<Waker>,
}

#[derive(Clone)]
struct LocalCloseSignal(Rc<RefCell<CloseSignalState>>);

impl LocalCloseSignal {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(CloseSignalState {
            closed: false,
            waker: None,
        })))
    }

    fn notify(&self) {
        let waker = {
            let mut st = self.0.borrow_mut();
            st.closed = true;
            st.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn wait(&self) -> LocalCloseWait {
        LocalCloseWait(self.0.clone())
    }
}

struct LocalCloseWait(Rc<RefCell<CloseSignalState>>);

impl Future for LocalCloseWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut st = self.0.borrow_mut();
        if st.closed {
            Poll::Ready(())
        } else {
            st.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

pub fn provide_ws_context() -> WsContext {
    let auth = use_auth();
    let connected = RwSignal::new(false);
    let last_event = RwSignal::new(Option::<WsEnvelope>::None);

    let ctx = WsContext {
        connected,
        last_event,
    };
    provide_context(ctx);

    let generation = Arc::new(AtomicU64::new(0));
    let active_ws: StoredValue<Rc<RefCell<Option<ActiveSocket>>>, LocalStorage> =
        StoredValue::new_local(Rc::new(RefCell::new(None)));
    let active_close_signal: StoredValue<Rc<RefCell<Option<LocalCloseSignal>>>, LocalStorage> =
        StoredValue::new_local(Rc::new(RefCell::new(None)));

    let gen_cleanup = generation.clone();
    on_cleanup(move || {
        gen_cleanup.fetch_add(1, Ordering::SeqCst);
        active_close_signal.with_value(|cell| {
            if let Some(sig) = cell.borrow_mut().take() {
                sig.notify();
            }
        });
        active_ws.with_value(|cell| {
            cell.borrow_mut().take();
        });
    });

    Effect::new(move |_| {
        let cur_user = auth.user.get();
        let next_gen = generation.fetch_add(1, Ordering::SeqCst) + 1;

        active_close_signal.with_value(|cell| {
            if let Some(sig) = cell.borrow_mut().take() {
                sig.notify();
            }
        });
        active_ws.with_value(|cell| {
            cell.borrow_mut().take();
        });
        connected.set(false);

        if cur_user.is_none() {
            last_event.set(None);
            return;
        }

        let gen_ref = generation.clone();
        let active_ref = active_ws.get_value();
        let close_ref = active_close_signal.get_value();
        spawn_local(async move {
            let backoff_ms = Rc::new(Cell::new(1000u32));
            loop {
                if gen_ref.load(Ordering::SeqCst) != next_gen {
                    break;
                }
                let Ok(ticket_resp) =
                    api_post_empty::<StreamTicketResponse>("/auth/stream-ticket").await
                else {
                    if gen_ref.load(Ordering::SeqCst) != next_gen {
                        break;
                    }
                    let wait = backoff_ms.get();
                    TimeoutFuture::new(wait).await;
                    backoff_ms.set((wait * 2).min(30_000));
                    continue;
                };

                if gen_ref.load(Ordering::SeqCst) != next_gen {
                    break;
                }

                let ws_url = if let Some(win) = web_sys::window() {
                    let loc = win.location();
                    let proto = if loc.protocol().unwrap_or_default() == "https:" {
                        "wss:"
                    } else {
                        "ws:"
                    };
                    let host = loc.host().unwrap_or_else(|_| "127.0.0.1:3000".to_string());
                    format!(
                        "{proto}//{host}/api/ws?ticket={}",
                        js_sys::encode_uri_component(&ticket_resp.ticket)
                    )
                } else {
                    break;
                };

                let Ok(ws) = WebSocket::new(&ws_url) else {
                    let wait = backoff_ms.get();
                    TimeoutFuture::new(wait).await;
                    backoff_ms.set((wait * 2).min(30_000));
                    continue;
                };

                let close_signal = LocalCloseSignal::new();
                let close_on_close = close_signal.clone();
                let backoff_on_open = backoff_ms.clone();

                let onopen = Closure::<dyn FnMut()>::new(move || {
                    backoff_on_open.set(1000);
                    if connected.try_get_untracked().is_some() {
                        connected.set(true);
                    }
                });

                let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
                    if let Some(txt) = ev.data().as_string() {
                        if let Ok(env) = serde_json::from_str::<WsEnvelope>(&txt) {
                            if last_event.try_get_untracked().is_some() {
                                last_event.set(Some(env));
                            }
                        }
                    }
                });

                let onerror = Closure::<dyn FnMut(web_sys::ErrorEvent)>::new(move |_| {
                    if connected.try_get_untracked().is_some() {
                        connected.set(false);
                    }
                });

                let onclose = Closure::<dyn FnMut(CloseEvent)>::new(move |_| {
                    if connected.try_get_untracked().is_some() {
                        connected.set(false);
                    }
                    close_on_close.notify();
                });

                ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
                ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
                ws.set_onerror(Some(onerror.as_ref().unchecked_ref()));
                ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));

                *close_ref.borrow_mut() = Some(close_signal.clone());
                *active_ref.borrow_mut() = Some(ActiveSocket {
                    ws,
                    _onopen: onopen,
                    _onmessage: onmessage,
                    _onerror: onerror,
                    _onclose: onclose,
                });

                // Event-driven wait until WebSocket closes or auth generation changes (SYN-038).
                close_signal.wait().await;
                close_ref.borrow_mut().take();

                if gen_ref.load(Ordering::SeqCst) != next_gen {
                    active_ref.borrow_mut().take();
                    break;
                }
                let wait = backoff_ms.get();
                TimeoutFuture::new(wait).await;
                backoff_ms.set((wait * 2).min(30_000));
            }
        });
    });

    ctx
}

pub fn use_ws() -> WsContext {
    expect_context::<WsContext>()
}

#[derive(Clone, Debug, PartialEq)]
pub struct PendingUndoItem {
    pub pending_id: String,
    pub subject: String,
    pub send_after_ms: f64,
    pub undo_delay_secs: u32,
    pub status: String, // "queued_undo" | "cancelled" | "sent" | "failed"
    pub error: Option<String>,
}

#[derive(Clone, Copy)]
pub struct UndoSendContext {
    pub items: RwSignal<Vec<PendingUndoItem>>,
}

impl UndoSendContext {
    pub fn push_queued(&self, queued: &ComposeQueuedResponse, subject: &str) {
        if queued.undo_delay == 0 {
            return;
        }
        let now_ms = js_sys::Date::now();
        let send_after_ms = chrono::DateTime::parse_from_rfc3339(&queued.send_after_at)
            .map(|dt| dt.timestamp_millis() as f64)
            .unwrap_or_else(|_| now_ms + (queued.undo_delay as f64) * 1000.0);

        let item = PendingUndoItem {
            pending_id: queued.pending_id.clone(),
            subject: subject.to_string(),
            send_after_ms,
            undo_delay_secs: queued.undo_delay,
            status: "queued_undo".to_string(),
            error: None,
        };
        self.items.update(|list| {
            list.retain(|x| x.pending_id != item.pending_id);
            list.push(item);
        });
    }

    pub fn dismiss(&self, pending_id: &str) {
        self.items
            .update(|list| list.retain(|x| x.pending_id != pending_id));
    }

    pub fn cancel_send(&self, pending_id: String) {
        let items_sig = self.items;
        spawn_local(async move {
            match api_post_empty::<CancelComposeResponse>(&format!(
                "/compose/cancel/{pending_id}"
            ))
            .await
            {
                Ok(_) => {
                    if items_sig.try_get_untracked().is_some() {
                        items_sig.update(|list| {
                            if let Some(it) = list.iter_mut().find(|x| x.pending_id == pending_id) {
                                it.status = "cancelled".to_string();
                            }
                        });
                    }
                }
                Err(err) => {
                    if items_sig.try_get_untracked().is_some() {
                        items_sig.update(|list| {
                            if let Some(it) = list.iter_mut().find(|x| x.pending_id == pending_id) {
                                it.status = "failed".to_string();
                                it.error = Some(err);
                            }
                        });
                    }
                }
            }
        });
    }
}

pub fn provide_undo_send_context() -> UndoSendContext {
    let items = RwSignal::new(Vec::<PendingUndoItem>::new());
    let ctx = UndoSendContext { items };
    provide_context(ctx);

    let auth = use_auth();
    let ws = use_ws();

    Effect::new(move |_| {
        if auth.user.get().is_some() {
            spawn_local(async move {
                if let Ok(pending) = api_get::<Vec<PendingOutboundDto>>("/compose/pending").await {
                    let now_ms = js_sys::Date::now();
                    let hydrated: Vec<PendingUndoItem> = pending
                        .into_iter()
                        .filter(|p| p.status == OutboundStatus::QueuedUndo)
                        .map(|p| {
                            let target_ms = chrono::DateTime::parse_from_rfc3339(&p.send_after_at)
                                .map(|dt| dt.timestamp_millis() as f64)
                                .unwrap_or(now_ms + 5000.0);
                            let secs = (((target_ms - now_ms) / 1000.0).ceil().max(1.0)) as u32;
                            PendingUndoItem {
                                pending_id: p.pending_id,
                                subject: p.subject,
                                send_after_ms: target_ms,
                                undo_delay_secs: secs,
                                status: "queued_undo".to_string(),
                                error: None,
                            }
                        })
                        .collect();
                    if items.try_get_untracked().is_some() && !hydrated.is_empty() {
                        items.set(hydrated);
                    }
                }
            });
        } else {
            items.set(Vec::new());
        }
    });

    Effect::new(move |_| {
        if let Some(env) = ws.last_event.get() {
            if env.event == "outbound:updated" {
                let pid = env.payload["pendingId"].as_str().unwrap_or("").to_string();
                let status = env.payload["status"].as_str().unwrap_or("").to_string();
                let err = env.payload["error"].as_str().map(ToString::to_string);
                if !pid.is_empty() {
                    items.update(|list| {
                        if let Some(it) = list.iter_mut().find(|x| x.pending_id == pid) {
                            it.status = status.clone();
                            it.error = err;
                        }
                    });
                    if status == "sent" || status == "cancelled" {
                        let pid_rm = pid.clone();
                        spawn_local(async move {
                            TimeoutFuture::new(2500).await;
                            if items.try_get_untracked().is_some() {
                                items.update(|list| list.retain(|x| x.pending_id != pid_rm));
                            }
                        });
                    }
                }
            }
        }
    });

    ctx
}

pub use crate::chat_ctx::{provide_chat_context, use_chat};

pub fn use_undo_send() -> UndoSendContext {
    expect_context::<UndoSendContext>()
}
