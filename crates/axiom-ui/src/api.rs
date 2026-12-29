use axiom_shared::{AuthResponse, RefreshRequest, StreamTicketResponse};
use chrono::{FixedOffset, NaiveDateTime, TimeZone, Utc};
use gloo_net::http::{Method, RequestBuilder};
use js_sys::{Reflect, Uint8Array};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AbortSignal, Headers, ReadableStreamDefaultReader, Request as WebRequest, RequestCredentials,
    RequestInit, Response as WebResponse, TextDecodeOptions, TextDecoder,
};

pub const API_BASE: &str = "/api";
pub const TOKEN_STORAGE_KEY: &str = "axiom_token";
pub const REFRESH_STORAGE_KEY: &str = "axiom_refresh_token";
pub const TZ_OFFSET_STORAGE_KEY: &str = "axiom_tz_offset_minutes";

pub fn store_timezone_offset_minutes(offset_minutes: i32) {
    let clamped = offset_minutes.clamp(-720, 840);
    if let Some(ls) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = ls.set_item(TZ_OFFSET_STORAGE_KEY, &clamped.to_string());
    }
}

pub fn current_timezone_offset_minutes() -> i32 {
    if let Some(raw) = read_storage(TZ_OFFSET_STORAGE_KEY) {
        if let Ok(parsed) = raw.parse::<i32>() {
            return parsed.clamp(-720, 840);
        }
    }
    let browser_mins = -(js_sys::Date::new_0().get_timezone_offset().round() as i32);
    if (-720..=840).contains(&browser_mins) {
        browser_mins
    } else {
        180
    }
}

fn format_tz_label(offset_minutes: i32) -> String {
    match offset_minutes {
        180 => "TRT".to_string(),
        0 => "UTC".to_string(),
        mins => {
            let sign = if mins >= 0 { '+' } else { '-' };
            let abs = mins.unsigned_abs();
            let hh = abs / 60;
            let mm = abs % 60;
            if mm == 0 {
                format!("UTC{sign}{hh:02}")
            } else {
                format!("UTC{sign}{hh:02}:{mm:02}")
            }
        }
    }
}

pub fn store_tokens(access: &str, refresh: &str) {
    if let Some(win) = web_sys::window() {
        if let Ok(Some(ls)) = win.local_storage() {
            let _ = ls.set_item(TOKEN_STORAGE_KEY, access);
            let _ = ls.set_item(REFRESH_STORAGE_KEY, refresh);
        }
    }
}

pub fn clear_tokens() {
    if let Some(win) = web_sys::window() {
        if let Ok(Some(ls)) = win.local_storage() {
            let _ = ls.remove_item(TOKEN_STORAGE_KEY);
            let _ = ls.remove_item(REFRESH_STORAGE_KEY);
        }
    }
}

fn read_storage(key: &str) -> Option<String> {
    web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|ls| ls.get_item(key).ok().flatten())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn extract_error_message(text: &str, status: u16) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        if let Some(err) = val.get("error").and_then(|v| v.as_str()) {
            return err.to_string();
        }
        if let Some(msg) = val.get("message").and_then(|v| v.as_str()) {
            return msg.to_string();
        }
    }
    if text.trim().is_empty() {
        format!("HTTP {status}")
    } else {
        text.chars().take(240).collect()
    }
}

fn attach_optional_bearer(builder: RequestBuilder) -> RequestBuilder {
    if let Some(tok) = read_storage(TOKEN_STORAGE_KEY) {
        return builder.header("Authorization", &format!("Bearer {tok}"));
    }
    builder
}

fn should_skip_refresh(path: &str) -> bool {
    path.starts_with("/auth/login")
        || path.starts_with("/auth/setup")
        || path.starts_with("/auth/refresh")
        || path.starts_with("/i18n/")
        || path == "/health"
        || path == "/version"
}

struct RefreshFlightState {
    in_flight: bool,
    generation: u64,
    last_result: bool,
    waiters: Vec<Waker>,
}

thread_local! {
    static REFRESH_FLIGHT: RefCell<RefreshFlightState> = const {
        RefCell::new(RefreshFlightState {
            in_flight: false,
            generation: 0,
            last_result: false,
            waiters: Vec::new(),
        })
    };
}

struct RefreshWaiter {
    target_gen: u64,
}

impl Future for RefreshWaiter {
    type Output = bool;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        REFRESH_FLIGHT.with(|cell| {
            let mut st = cell.borrow_mut();
            if !st.in_flight || st.generation != self.target_gen {
                Poll::Ready(st.last_result)
            } else {
                st.waiters.push(cx.waker().clone());
                Poll::Pending
            }
        })
    }
}

struct RefreshFlightGuard {
    generation: u64,
    completed: bool,
}

impl RefreshFlightGuard {
    fn finish(mut self, ok: bool) -> bool {
        self.completed = true;
        let waiters = REFRESH_FLIGHT.with(|cell| {
            let mut st = cell.borrow_mut();
            if st.generation == self.generation {
                st.last_result = ok;
                st.in_flight = false;
                std::mem::take(&mut st.waiters)
            } else {
                Vec::new()
            }
        });
        for w in waiters {
            w.wake();
        }
        ok
    }
}

impl Drop for RefreshFlightGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let waiters = REFRESH_FLIGHT.with(|cell| {
            let mut st = cell.borrow_mut();
            if st.generation == self.generation && st.in_flight {
                st.last_result = false;
                st.in_flight = false;
                std::mem::take(&mut st.waiters)
            } else {
                Vec::new()
            }
        });
        for w in waiters {
            w.wake();
        }
    }
}

async fn perform_refresh_request() -> bool {
    let url = format!("{API_BASE}/auth/refresh");
    let body = RefreshRequest {
        refresh_token: read_storage(REFRESH_STORAGE_KEY),
    };
    let payload = match serde_json::to_string(&body) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let req = match RequestBuilder::new(&url)
        .method(Method::POST)
        .credentials(RequestCredentials::Include)
        .header("Content-Type", "application/json")
        .body(payload)
    {
        Ok(r) => r,
        Err(_) => return false,
    };

    let Ok(resp) = req.send().await else {
        return false;
    };
    if !(200..300).contains(&resp.status()) {
        clear_tokens();
        return false;
    }
    let Ok(text) = resp.text().await else {
        return false;
    };
    match serde_json::from_str::<AuthResponse>(&text) {
        Ok(auth) => {
            store_tokens(&auth.access_token, &auth.refresh_token);
            true
        }
        Err(_) => false,
    }
}

/// Single-flight `/auth/refresh` guard: concurrent 401 responses share one refresh POST
/// so rotating refresh tokens are never invalidated by racing callers (SYN-038).
async fn try_refresh_session() -> bool {
    let existing_gen = REFRESH_FLIGHT.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.in_flight {
            Some(st.generation)
        } else {
            st.in_flight = true;
            st.generation = st.generation.wrapping_add(1);
            None
        }
    });

    if let Some(target_gen) = existing_gen {
        return RefreshWaiter { target_gen }.await;
    }

    let my_gen = REFRESH_FLIGHT.with(|cell| cell.borrow().generation);
    let guard = RefreshFlightGuard {
        generation: my_gen,
        completed: false,
    };
    let ok = perform_refresh_request().await;
    guard.finish(ok)
}

async fn send_gloo_text_with_refresh(
    method: Method,
    path: &str,
    json_payload: Option<&str>,
) -> Result<String, String> {
    let url = format!("{API_BASE}{path}");
    for attempt in 0..2 {
        let mut builder = attach_optional_bearer(
            RequestBuilder::new(&url)
                .method(method.clone())
                .credentials(RequestCredentials::Include),
        );
        let req = if let Some(payload) = json_payload {
            builder = builder.header("Content-Type", "application/json");
            builder.body(payload).map_err(|e| e.to_string())?
        } else {
            builder.build().map_err(|e| e.to_string())?
        };

        let resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if status == 401
            && attempt == 0
            && !should_skip_refresh(path)
            && try_refresh_session().await
        {
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(extract_error_message(&text, status));
        }
        return Ok(text);
    }
    Err("Unauthorized".to_string())
}

pub async fn api_get<T: DeserializeOwned>(path: &str) -> Result<T, String> {
    let text = send_gloo_text_with_refresh(Method::GET, path, None).await?;
    serde_json::from_str::<T>(&text).map_err(|e| format!("JSON parse error: {e}"))
}

pub async fn api_request_json<T: DeserializeOwned, B: Serialize>(
    method: Method,
    path: &str,
    body: &B,
) -> Result<T, String> {
    let payload = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let text = send_gloo_text_with_refresh(method, path, Some(&payload)).await?;
    if text.trim().is_empty() {
        serde_json::from_str::<T>("null").map_err(|e| e.to_string())
    } else {
        serde_json::from_str::<T>(&text).map_err(|e| format!("JSON parse error: {e}"))
    }
}

pub async fn api_post_json<T: DeserializeOwned, B: Serialize>(
    path: &str,
    body: &B,
) -> Result<T, String> {
    api_request_json(Method::POST, path, body).await
}

pub async fn api_put_json<T: DeserializeOwned, B: Serialize>(
    path: &str,
    body: &B,
) -> Result<T, String> {
    api_request_json(Method::PUT, path, body).await
}

pub async fn api_patch_json<T: DeserializeOwned, B: Serialize>(
    path: &str,
    body: &B,
) -> Result<T, String> {
    api_request_json(Method::PATCH, path, body).await
}

pub async fn api_delete_json<T: DeserializeOwned, B: Serialize>(
    path: &str,
    body: &B,
) -> Result<T, String> {
    api_request_json(Method::DELETE, path, body).await
}

async fn fetch_web_with_refresh(
    win: &web_sys::Window,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&wasm_bindgen::JsValue>,
    abort_signal: Option<&AbortSignal>,
    error_prefix: &str,
) -> Result<Option<WebResponse>, String> {
    let rel_path = path.strip_prefix("/api").unwrap_or(path);
    let url = format!("{API_BASE}{rel_path}");

    for attempt in 0..2 {
        let headers = Headers::new().map_err(|e| format!("{e:?}"))?;
        for (k, v) in extra_headers {
            headers.set(k, v).map_err(|e| format!("{e:?}"))?;
        }
        if let Some(tok) = read_storage(TOKEN_STORAGE_KEY) {
            headers
                .set("Authorization", &format!("Bearer {tok}"))
                .map_err(|e| format!("{e:?}"))?;
        }

        let init = RequestInit::new();
        init.set_method(method);
        init.set_credentials(RequestCredentials::Include);
        init.set_headers(&headers);
        if let Some(b) = body {
            init.set_body(b);
        }
        if let Some(sig) = abort_signal {
            init.set_signal(Some(sig));
        }

        let req =
            WebRequest::new_with_str_and_init(&url, &init).map_err(|e| format!("{e:?}"))?;
        let resp_js = match JsFuture::from(win.fetch_with_request(&req)).await {
            Ok(v) => v,
            Err(e) => {
                if abort_signal.is_some() && is_abort_js_error(&e) {
                    return Ok(None);
                }
                return Err(format!("{error_prefix}: {e:?}"));
            }
        };
        let resp: WebResponse = resp_js.dyn_into().map_err(|e| format!("{e:?}"))?;
        if resp.status() == 401
            && attempt == 0
            && !should_skip_refresh(rel_path)
            && try_refresh_session().await
        {
            continue;
        }
        return Ok(Some(resp));
    }

    Err("Unauthorized".to_string())
}

async fn check_web_response_ok(resp: &WebResponse) -> Result<(), String> {
    if resp.ok() {
        return Ok(());
    }
    let status = resp.status();
    let text_js = JsFuture::from(resp.text().map_err(|e| format!("{e:?}"))?)
        .await
        .unwrap_or_else(|_| "".into());
    let txt = text_js.as_string().unwrap_or_default();
    Err(extract_error_message(&txt, status))
}

async fn trigger_blob_download(
    win: &web_sys::Window,
    resp: WebResponse,
    filename: &str,
) -> Result<(), String> {
    let blob_js = JsFuture::from(resp.blob().map_err(|e| format!("{e:?}"))?)
        .await
        .map_err(|e| format!("Blob conversion failed: {e:?}"))?;
    let blob: web_sys::Blob = blob_js.dyn_into().map_err(|e| format!("{e:?}"))?;
    let obj_url =
        web_sys::Url::create_object_url_with_blob(&blob).map_err(|e| format!("{e:?}"))?;

    if let Some(doc) = win.document() {
        if let Ok(el) = doc.create_element("a") {
            if let Ok(anchor) = el.dyn_into::<web_sys::HtmlAnchorElement>() {
                anchor.set_href(&obj_url);
                anchor.set_download(filename);
                if let Some(body) = doc.body() {
                    let _ = body.append_child(&anchor);
                    anchor.click();
                    let _ = body.remove_child(&anchor);
                } else {
                    anchor.click();
                }
            }
        }
    }
    let _ = web_sys::Url::revoke_object_url(&obj_url);
    Ok(())
}

pub async fn api_download_blob(path: &str, suggested_filename: &str) -> Result<(), String> {
    let win = web_sys::window().ok_or_else(|| "Missing browser window".to_string())?;
    let resp = fetch_web_with_refresh(&win, "GET", path, &[], None, None, "Download failed")
        .await?
        .ok_or_else(|| "Download aborted".to_string())?;
    check_web_response_ok(&resp).await?;
    trigger_blob_download(&win, resp, suggested_filename).await
}

pub async fn api_post_empty<T: DeserializeOwned>(path: &str) -> Result<T, String> {
    api_request_json(Method::POST, path, &serde_json::json!({})).await
}

pub async fn fetch_stream_ticket() -> Result<String, String> {
    let resp = api_post_empty::<StreamTicketResponse>("/auth/stream-ticket").await?;
    Ok(resp.ticket)
}

fn percent_decode_utf8(input: &str) -> String {
    let mut bytes = Vec::with_capacity(input.len());
    let raw = input.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(hex_str) = std::str::from_utf8(&raw[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex_str, 16) {
                    bytes.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&bytes).to_string()
}

pub fn parse_content_disposition_filename(header_val: &str) -> Option<String> {
    for part in header_val.split(';') {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("filename*=") {
            let val = trimmed[10..].trim().trim_matches('"');
            let encoded = val
                .strip_prefix("UTF-8''")
                .or_else(|| val.strip_prefix("utf-8''"))
                .unwrap_or(val);
            let decoded = percent_decode_utf8(encoded).trim().to_string();
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    for part in header_val.split(';') {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("filename=") {
            let val = trimmed[9..].trim().trim_matches('"').trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

pub async fn api_download_blob_auto(path: &str, fallback_filename: &str) -> Result<String, String> {
    let win = web_sys::window().ok_or_else(|| "Missing browser window".to_string())?;
    let resp = fetch_web_with_refresh(&win, "GET", path, &[], None, None, "Download failed")
        .await?
        .ok_or_else(|| "Download aborted".to_string())?;
    check_web_response_ok(&resp).await?;

    let resolved_name = resp
        .headers()
        .get("content-disposition")
        .ok()
        .flatten()
        .and_then(|cd| parse_content_disposition_filename(&cd))
        .unwrap_or_else(|| fallback_filename.to_string());

    trigger_blob_download(&win, resp, &resolved_name).await?;
    Ok(resolved_name)
}

pub async fn api_post_download_blob_auto<B: Serialize>(
    path: &str,
    body: &B,
    fallback_filename: &str,
) -> Result<String, String> {
    let win = web_sys::window().ok_or_else(|| "Missing browser window".to_string())?;
    let payload = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let js_body = wasm_bindgen::JsValue::from_str(&payload);
    let resp = fetch_web_with_refresh(
        &win,
        "POST",
        path,
        &[("Content-Type", "application/json")],
        Some(&js_body),
        None,
        "Export failed",
    )
    .await?
    .ok_or_else(|| "Export aborted".to_string())?;
    check_web_response_ok(&resp).await?;

    let resolved_name = resp
        .headers()
        .get("content-disposition")
        .ok()
        .flatten()
        .and_then(|cd| parse_content_disposition_filename(&cd))
        .unwrap_or_else(|| fallback_filename.to_string());

    trigger_blob_download(&win, resp, &resolved_name).await?;
    Ok(resolved_name)
}

pub async fn api_post_form_data<T: DeserializeOwned>(
    path: &str,
    form_data: &web_sys::FormData,
) -> Result<T, String> {
    let win = web_sys::window().ok_or_else(|| "Missing browser window".to_string())?;
    let resp = fetch_web_with_refresh(
        &win,
        "POST",
        path,
        &[],
        Some(form_data.as_ref()),
        None,
        "Upload failed",
    )
    .await?
    .ok_or_else(|| "Upload aborted".to_string())?;
    check_web_response_ok(&resp).await?;

    let text_js = JsFuture::from(resp.text().map_err(|e| format!("{e:?}"))?)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let text = text_js.as_string().unwrap_or_default();
    serde_json::from_str::<T>(&text).map_err(|e| format!("JSON parse error: {e}"))
}

pub fn copy_text_to_clipboard(text: &str) {
    if let Some(win) = web_sys::window() {
        let clipboard = win.navigator().clipboard();
        let _ = clipboard.write_text(text);
    }
}

fn is_abort_js_error(err: &wasm_bindgen::JsValue) -> bool {
    if let Some(name) = Reflect::get(err, &"name".into())
        .ok()
        .and_then(|v| v.as_string())
    {
        if name == "AbortError" {
            return true;
        }
    }
    err.as_string()
        .map(|s| s.contains("AbortError") || s.contains("aborted"))
        .unwrap_or(false)
}

#[allow(dead_code)]
pub async fn api_stream_sse_post<B: Serialize, F>(
    path: &str,
    body: &B,
    abort_signal: Option<&AbortSignal>,
    mut on_data: F,
) -> Result<(), String>
where
    F: FnMut(&str),
{
    let payload = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let win = web_sys::window().ok_or_else(|| "Missing browser window".to_string())?;
    let js_body = wasm_bindgen::JsValue::from_str(&payload);
    let Some(resp) = fetch_web_with_refresh(
        &win,
        "POST",
        path,
        &[
            ("Content-Type", "application/json"),
            ("Accept", "text/event-stream"),
        ],
        Some(&js_body),
        abort_signal,
        "Network error",
    )
    .await?
    else {
        return Ok(());
    };
    check_web_response_ok(&resp).await?;

    let Some(body_stream) = resp.body() else {
        return Ok(());
    };
    let reader: ReadableStreamDefaultReader = body_stream
        .get_reader()
        .dyn_into()
        .map_err(|e| format!("{e:?}"))?;

    let decoder = TextDecoder::new_with_label("utf-8").map_err(|e| format!("{e:?}"))?;
    let stream_opts = TextDecodeOptions::new();
    stream_opts.set_stream(true);

    let mut line_buf = String::new();
    loop {
        let read_js = match JsFuture::from(reader.read()).await {
            Ok(v) => v,
            Err(e) => {
                if is_abort_js_error(&e) {
                    return Ok(());
                }
                return Err(format!("Stream read error: {e:?}"));
            }
        };

        let done = Reflect::get(&read_js, &"done".into())
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if done {
            break;
        }

        if let Ok(val) = Reflect::get(&read_js, &"value".into()) {
            if !val.is_undefined() && !val.is_null() {
                let u8_arr = Uint8Array::new(&val);
                let mut bytes = vec![0u8; u8_arr.length() as usize];
                u8_arr.copy_to(&mut bytes);
                let chunk_str = decoder
                    .decode_with_u8_array_and_options(&bytes, &stream_opts)
                    .map_err(|e| format!("{e:?}"))?;
                line_buf.push_str(&chunk_str);

                while let Some(nl_idx) = line_buf.find('\n') {
                    let raw_line = line_buf[..nl_idx].trim_end_matches('\r').to_string();
                    line_buf.drain(..=nl_idx);
                    if let Some(payload_str) = raw_line.strip_prefix("data:") {
                        let trimmed = payload_str.trim_start();
                        if !trimmed.is_empty() {
                            on_data(trimmed);
                        }
                    }
                }
            }
        }
    }

    if let Some(payload_str) = line_buf.trim_end_matches('\r').strip_prefix("data:") {
        let trimmed = payload_str.trim_start();
        if !trimmed.is_empty() {
            on_data(trimmed);
        }
    }

    Ok(())
}

pub async fn api_delete<T: DeserializeOwned>(path: &str) -> Result<T, String> {
    let text = send_gloo_text_with_refresh(Method::DELETE, path, None).await?;
    if text.trim().is_empty() {
        serde_json::from_str::<T>("null").map_err(|e| e.to_string())
    } else {
        serde_json::from_str::<T>(&text).map_err(|e| format!("JSON parse error: {e}"))
    }
}

/// Formats an ISO-8601 / SQLite UTC timestamp in the user's configured local timezone
/// (`AppPreferencesContext::timezone_offset_minutes`, persisted in localStorage, SYN-038).
pub fn format_tr_datetime(iso: &str) -> String {
    let s = iso.trim();
    if s.is_empty() {
        return "—".to_string();
    }
    let offset_mins = current_timezone_offset_minutes();
    let offset = FixedOffset::east_opt(offset_mins * 60)
        .unwrap_or_else(|| FixedOffset::east_opt(3 * 3600).unwrap());
    let tz_label = format_tz_label(offset_mins);
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return format!(
            "{} {tz_label}",
            dt.with_timezone(&offset).format("%Y-%m-%d %H:%M:%S")
        );
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        let utc_dt = Utc.from_utc_datetime(&naive);
        return format!(
            "{} {tz_label}",
            utc_dt.with_timezone(&offset).format("%Y-%m-%d %H:%M:%S")
        );
    }
    s.to_string()
}
