use axiom_shared::{AuthResponse, RefreshRequest, StreamTicketResponse};
use chrono::{FixedOffset, NaiveDateTime, TimeZone, Utc};
use gloo_net::http::{Method, RequestBuilder};
use js_sys::{Reflect, Uint8Array};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AbortSignal, Headers, ReadableStreamDefaultReader, Request as WebRequest, RequestCredentials,
    RequestInit, Response as WebResponse, TextDecodeOptions, TextDecoder,
};

pub const API_BASE: &str = "/api";
pub const TOKEN_STORAGE_KEY: &str = "axiom_token";
pub const REFRESH_STORAGE_KEY: &str = "axiom_refresh_token";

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

async fn try_refresh_session() -> bool {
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

pub async fn api_get<T: DeserializeOwned>(path: &str) -> Result<T, String> {
    for attempt in 0..2 {
        let url = format!("{API_BASE}{path}");
        let req = attach_optional_bearer(
            RequestBuilder::new(&url)
                .method(Method::GET)
                .credentials(RequestCredentials::Include),
        )
        .build()
        .map_err(|e| e.to_string())?;

        let resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if status == 401 && attempt == 0 && !should_skip_refresh(path) && try_refresh_session().await
        {
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(extract_error_message(&text, status));
        }
        return serde_json::from_str::<T>(&text).map_err(|e| format!("JSON parse error: {e}"));
    }
    Err("Unauthorized".to_string())
}

pub async fn api_request_json<T: DeserializeOwned, B: Serialize>(
    method: Method,
    path: &str,
    body: &B,
) -> Result<T, String> {
    let payload = serde_json::to_string(body).map_err(|e| e.to_string())?;
    for attempt in 0..2 {
        let url = format!("{API_BASE}{path}");
        let req = attach_optional_bearer(
            RequestBuilder::new(&url)
                .method(method.clone())
                .credentials(RequestCredentials::Include)
                .header("Content-Type", "application/json"),
        )
        .body(payload.clone())
        .map_err(|e| e.to_string())?;

        let resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if status == 401 && attempt == 0 && !should_skip_refresh(path) && try_refresh_session().await
        {
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(extract_error_message(&text, status));
        }
        if text.trim().is_empty() {
            return serde_json::from_str::<T>("null").map_err(|e| e.to_string());
        } else {
            return serde_json::from_str::<T>(&text).map_err(|e| format!("JSON parse error: {e}"));
        }
    }
    Err("Unauthorized".to_string())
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

pub async fn api_download_blob(path: &str, suggested_filename: &str) -> Result<(), String> {
    let win = web_sys::window().ok_or_else(|| "Missing browser window".to_string())?;
    let url = format!("{API_BASE}{path}");

    let mut resp_opt: Option<WebResponse> = None;
    for attempt in 0..2 {
        let headers = Headers::new().map_err(|e| format!("{e:?}"))?;
        if let Some(tok) = read_storage(TOKEN_STORAGE_KEY) {
            headers
                .set("Authorization", &format!("Bearer {tok}"))
                .map_err(|e| format!("{e:?}"))?;
        }
        let init = RequestInit::new();
        init.set_method("GET");
        init.set_credentials(RequestCredentials::Include);
        init.set_headers(&headers);

        let req =
            WebRequest::new_with_str_and_init(&url, &init).map_err(|e| format!("{e:?}"))?;
        let resp_js = JsFuture::from(win.fetch_with_request(&req))
            .await
            .map_err(|e| format!("Download failed: {e:?}"))?;
        let resp: WebResponse = resp_js.dyn_into().map_err(|e| format!("{e:?}"))?;
        if resp.status() == 401 && attempt == 0 && try_refresh_session().await {
            continue;
        }
        resp_opt = Some(resp);
        break;
    }

    let resp = resp_opt.ok_or_else(|| "Unauthorized".to_string())?;
    let status = resp.status();
    if !resp.ok() {
        let text_js = JsFuture::from(resp.text().map_err(|e| format!("{e:?}"))?)
            .await
            .unwrap_or_else(|_| "".into());
        let txt = text_js.as_string().unwrap_or_default();
        return Err(extract_error_message(&txt, status));
    }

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
                anchor.set_download(suggested_filename);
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
    let rel_path = path.strip_prefix("/api").unwrap_or(path);
    let url = format!("{API_BASE}{rel_path}");

    let mut resp_opt: Option<WebResponse> = None;
    for attempt in 0..2 {
        let headers = Headers::new().map_err(|e| format!("{e:?}"))?;
        if let Some(tok) = read_storage(TOKEN_STORAGE_KEY) {
            headers
                .set("Authorization", &format!("Bearer {tok}"))
                .map_err(|e| format!("{e:?}"))?;
        }
        let init = RequestInit::new();
        init.set_method("GET");
        init.set_credentials(RequestCredentials::Include);
        init.set_headers(&headers);

        let req =
            WebRequest::new_with_str_and_init(&url, &init).map_err(|e| format!("{e:?}"))?;
        let resp_js = JsFuture::from(win.fetch_with_request(&req))
            .await
            .map_err(|e| format!("Download failed: {e:?}"))?;
        let resp: WebResponse = resp_js.dyn_into().map_err(|e| format!("{e:?}"))?;
        if resp.status() == 401 && attempt == 0 && try_refresh_session().await {
            continue;
        }
        resp_opt = Some(resp);
        break;
    }

    let resp = resp_opt.ok_or_else(|| "Unauthorized".to_string())?;
    let status = resp.status();
    if !resp.ok() {
        let text_js = JsFuture::from(resp.text().map_err(|e| format!("{e:?}"))?)
            .await
            .unwrap_or_else(|_| "".into());
        let txt = text_js.as_string().unwrap_or_default();
        return Err(extract_error_message(&txt, status));
    }

    let resolved_name = resp
        .headers()
        .get("content-disposition")
        .ok()
        .flatten()
        .and_then(|cd| parse_content_disposition_filename(&cd))
        .unwrap_or_else(|| fallback_filename.to_string());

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
                anchor.set_download(&resolved_name);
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
    Ok(resolved_name)
}

pub async fn api_post_download_blob_auto<B: Serialize>(
    path: &str,
    body: &B,
    fallback_filename: &str,
) -> Result<String, String> {
    let win = web_sys::window().ok_or_else(|| "Missing browser window".to_string())?;
    let rel_path = path.strip_prefix("/api").unwrap_or(path);
    let url = format!("{API_BASE}{rel_path}");
    let payload = serde_json::to_string(body).map_err(|e| e.to_string())?;

    let mut resp_opt: Option<WebResponse> = None;
    for attempt in 0..2 {
        let headers = Headers::new().map_err(|e| format!("{e:?}"))?;
        headers
            .set("Content-Type", "application/json")
            .map_err(|e| format!("{e:?}"))?;
        if let Some(tok) = read_storage(TOKEN_STORAGE_KEY) {
            headers
                .set("Authorization", &format!("Bearer {tok}"))
                .map_err(|e| format!("{e:?}"))?;
        }
        let init = RequestInit::new();
        init.set_method("POST");
        init.set_credentials(RequestCredentials::Include);
        init.set_headers(&headers);
        init.set_body(&wasm_bindgen::JsValue::from_str(&payload));

        let req =
            WebRequest::new_with_str_and_init(&url, &init).map_err(|e| format!("{e:?}"))?;
        let resp_js = JsFuture::from(win.fetch_with_request(&req))
            .await
            .map_err(|e| format!("Export failed: {e:?}"))?;
        let resp: WebResponse = resp_js.dyn_into().map_err(|e| format!("{e:?}"))?;
        if resp.status() == 401 && attempt == 0 && try_refresh_session().await {
            continue;
        }
        resp_opt = Some(resp);
        break;
    }

    let resp = resp_opt.ok_or_else(|| "Unauthorized".to_string())?;
    let status = resp.status();
    if !resp.ok() {
        let text_js = JsFuture::from(resp.text().map_err(|e| format!("{e:?}"))?)
            .await
            .unwrap_or_else(|_| "".into());
        let txt = text_js.as_string().unwrap_or_default();
        return Err(extract_error_message(&txt, status));
    }

    let resolved_name = resp
        .headers()
        .get("content-disposition")
        .ok()
        .flatten()
        .and_then(|cd| parse_content_disposition_filename(&cd))
        .unwrap_or_else(|| fallback_filename.to_string());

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
                anchor.set_download(&resolved_name);
                if let Some(body_el) = doc.body() {
                    let _ = body_el.append_child(&anchor);
                    anchor.click();
                    let _ = body_el.remove_child(&anchor);
                } else {
                    anchor.click();
                }
            }
        }
    }
    let _ = web_sys::Url::revoke_object_url(&obj_url);
    Ok(resolved_name)
}

pub async fn api_post_form_data<T: DeserializeOwned>(
    path: &str,
    form_data: &web_sys::FormData,
) -> Result<T, String> {
    let win = web_sys::window().ok_or_else(|| "Missing browser window".to_string())?;
    let rel_path = path.strip_prefix("/api").unwrap_or(path);
    let url = format!("{API_BASE}{rel_path}");

    for attempt in 0..2 {
        let headers = Headers::new().map_err(|e| format!("{e:?}"))?;
        if let Some(tok) = read_storage(TOKEN_STORAGE_KEY) {
            headers
                .set("Authorization", &format!("Bearer {tok}"))
                .map_err(|e| format!("{e:?}"))?;
        }
        let init = RequestInit::new();
        init.set_method("POST");
        init.set_credentials(RequestCredentials::Include);
        init.set_headers(&headers);
        init.set_body(form_data.as_ref());

        let req =
            WebRequest::new_with_str_and_init(&url, &init).map_err(|e| format!("{e:?}"))?;
        let resp_js = JsFuture::from(win.fetch_with_request(&req))
            .await
            .map_err(|e| format!("Upload failed: {e:?}"))?;
        let resp: WebResponse = resp_js.dyn_into().map_err(|e| format!("{e:?}"))?;
        let status = resp.status();
        if status == 401 && attempt == 0 && try_refresh_session().await {
            continue;
        }
        let text_js = JsFuture::from(resp.text().map_err(|e| format!("{e:?}"))?)
            .await
            .map_err(|e| format!("{e:?}"))?;
        let text = text_js.as_string().unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(extract_error_message(&text, status));
        }
        return serde_json::from_str::<T>(&text).map_err(|e| format!("JSON parse error: {e}"));
    }
    Err("Unauthorized".to_string())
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
    let url = format!("{API_BASE}{path}");

    let mut resp_opt: Option<WebResponse> = None;
    for attempt in 0..2 {
        let headers = Headers::new().map_err(|e| format!("{e:?}"))?;
        headers
            .set("Content-Type", "application/json")
            .map_err(|e| format!("{e:?}"))?;
        headers
            .set("Accept", "text/event-stream")
            .map_err(|e| format!("{e:?}"))?;
        if let Some(tok) = read_storage(TOKEN_STORAGE_KEY) {
            headers
                .set("Authorization", &format!("Bearer {tok}"))
                .map_err(|e| format!("{e:?}"))?;
        }

        let init = RequestInit::new();
        init.set_method("POST");
        init.set_credentials(RequestCredentials::Include);
        init.set_headers(&headers);
        init.set_body(&wasm_bindgen::JsValue::from_str(&payload));
        if let Some(sig) = abort_signal {
            init.set_signal(Some(sig));
        }

        let req =
            WebRequest::new_with_str_and_init(&url, &init).map_err(|e| format!("{e:?}"))?;
        let resp_js = match JsFuture::from(win.fetch_with_request(&req)).await {
            Ok(v) => v,
            Err(e) => {
                if is_abort_js_error(&e) {
                    return Ok(());
                }
                return Err(format!("Network error: {e:?}"));
            }
        };

        let resp: WebResponse = resp_js.dyn_into().map_err(|e| format!("{e:?}"))?;
        let status = resp.status();
        if status == 401 && attempt == 0 && !should_skip_refresh(path) && try_refresh_session().await
        {
            continue;
        }
        resp_opt = Some(resp);
        break;
    }

    let resp = resp_opt.ok_or_else(|| "Unauthorized".to_string())?;
    let status = resp.status();
    if !resp.ok() {
        let text_js = JsFuture::from(resp.text().map_err(|e| format!("{e:?}"))?)
            .await
            .unwrap_or_else(|_| "".into());
        let txt = text_js.as_string().unwrap_or_default();
        return Err(extract_error_message(&txt, status));
    }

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
    for attempt in 0..2 {
        let url = format!("{API_BASE}{path}");
        let req = attach_optional_bearer(
            RequestBuilder::new(&url)
                .method(Method::DELETE)
                .credentials(RequestCredentials::Include),
        )
        .build()
        .map_err(|e| e.to_string())?;

        let resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if status == 401 && attempt == 0 && !should_skip_refresh(path) && try_refresh_session().await
        {
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(extract_error_message(&text, status));
        }
        if text.trim().is_empty() {
            return serde_json::from_str::<T>("null").map_err(|e| e.to_string());
        } else {
            return serde_json::from_str::<T>(&text).map_err(|e| format!("JSON parse error: {e}"));
        }
    }
    Err("Unauthorized".to_string())
}

pub fn format_tr_datetime(iso: &str) -> String {
    let s = iso.trim();
    if s.is_empty() {
        return "—".to_string();
    }
    let tr_offset = FixedOffset::east_opt(3 * 3600).unwrap();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return format!(
            "{} TRT",
            dt.with_timezone(&tr_offset).format("%Y-%m-%d %H:%M:%S")
        );
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        let utc_dt = Utc.from_utc_datetime(&naive);
        return format!(
            "{} TRT",
            utc_dt.with_timezone(&tr_offset).format("%Y-%m-%d %H:%M:%S")
        );
    }
    s.to_string()
}
