use crate::state::AppState;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use axum::Router;
use axiom_shared::{LanguageMeta, LanguagesResponse, NormalizedLanguagePack};
use rust_embed::RustEmbed;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(RustEmbed)]
#[folder = "../../langs/"]
struct EmbeddedLangs;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/packs", get(list_languages_handler))
        .route("/languages", get(list_languages_handler))
        .route("/packs/{code}", get(get_pack_handler))
}

pub fn is_valid_lang_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 24
        && code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn flatten_json_strings(prefix: &str, val: &Value, out: &mut BTreeMap<String, String>) {
    match val {
        Value::String(s) => {
            if !prefix.is_empty() {
                out.insert(prefix.to_string(), s.clone());
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if prefix.is_empty() && k == "_meta" {
                    continue;
                }
                let next = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten_json_strings(&next, v, out);
            }
        }
        _ => {}
    }
}

pub fn parse_pack_bytes(
    fallback_code: &str,
    bytes: &[u8],
    source: &str,
) -> Option<NormalizedLanguagePack> {
    let raw: Value = serde_json::from_slice(bytes).ok()?;
    let obj = raw.as_object()?;

    let meta_val = obj.get("_meta");
    let code = meta_val
        .and_then(|m| m.get("code"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| is_valid_lang_code(s))
        .unwrap_or(fallback_code)
        .to_string();
    if !is_valid_lang_code(&code) {
        return None;
    }

    let name = meta_val
        .and_then(|m| m.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&code)
        .to_string();

    let native_name = meta_val
        .and_then(|m| m.get("nativeName"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&name)
        .to_string();

    let direction = match meta_val
        .and_then(|m| m.get("direction"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("rtl") => "rtl".to_string(),
        _ => "ltr".to_string(),
    };

    let version = meta_val
        .and_then(|m| m.get("version"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("1.0.0")
        .to_string();

    let authors = meta_val
        .and_then(|m| m.get("authors"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let mut strings = BTreeMap::new();
    if let Some(str_node) = obj.get("strings") {
        flatten_json_strings("", str_node, &mut strings);
    } else {
        flatten_json_strings("", &raw, &mut strings);
    }

    let key_count = strings.len();
    Some(NormalizedLanguagePack {
        meta: LanguageMeta {
            code,
            name,
            native_name,
            direction,
            version,
            authors,
            source: source.to_string(),
            key_count,
        },
        strings,
    })
}

fn collect_languages(langs_dir: &Path) -> Vec<LanguageMeta> {
    let mut by_code: BTreeMap<String, LanguageMeta> = BTreeMap::new();

    for fname in EmbeddedLangs::iter() {
        let fname_str = fname.as_ref();
        if !fname_str.ends_with(".json") || fname_str.contains('/') || fname_str.contains('\\') {
            continue;
        }
        let stem = fname_str.trim_end_matches(".json");
        if !is_valid_lang_code(stem) {
            continue;
        }
        if let Some(asset) = EmbeddedLangs::get(fname_str) {
            if let Some(pack) = parse_pack_bytes(stem, asset.data.as_ref(), "builtin") {
                by_code.insert(pack.meta.code.clone(), pack.meta);
            }
        }
    }

    if let Ok(entries) = std::fs::read_dir(langs_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_valid_lang_code(stem) {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path) {
                let is_builtin = EmbeddedLangs::get(&format!("{stem}.json")).is_some();
                let source = if is_builtin { "builtin" } else { "custom" };
                if let Some(pack) = parse_pack_bytes(stem, &bytes, source) {
                    by_code.insert(pack.meta.code.clone(), pack.meta);
                }
            }
        }
    }

    let mut list: Vec<LanguageMeta> = by_code.into_values().collect();
    list.sort_by(|a, b| {
        let rank = |c: &str| match c {
            "en" => 0u8,
            "tr" => 1u8,
            _ => 2u8,
        };
        rank(&a.code)
            .cmp(&rank(&b.code))
            .then_with(|| a.code.cmp(&b.code))
    });
    list
}

async fn list_languages_handler(State(state): State<AppState>) -> Response {
    let languages = collect_languages(&state.langs_dir);
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-cache, no-store, must-revalidate")],
        Json(LanguagesResponse {
            languages,
            langs_dir: state.langs_dir.to_string_lossy().into_owned(),
        }),
    )
        .into_response()
}

async fn get_pack_handler(
    AxumPath(code): AxumPath<String>,
    State(state): State<AppState>,
) -> Response {
    let trimmed = code.trim().trim_end_matches(".json");
    if !is_valid_lang_code(trimmed) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid language code" })),
        )
            .into_response();
    }

    let disk_path = state.langs_dir.join(format!("{trimmed}.json"));
    let is_builtin = EmbeddedLangs::get(&format!("{trimmed}.json")).is_some();
    if disk_path.is_file() {
        if let Ok(bytes) = std::fs::read(&disk_path) {
            let source = if is_builtin { "builtin" } else { "custom" };
            if let Some(mut pack) = parse_pack_bytes(trimmed, &bytes, source) {
                if is_builtin {
                    if let Some(asset) = EmbeddedLangs::get(&format!("{trimmed}.json")) {
                        if let Some(embedded_pack) =
                            parse_pack_bytes(trimmed, asset.data.as_ref(), "builtin")
                        {
                            for (k, v) in embedded_pack.strings {
                                pack.strings.entry(k).or_insert(v);
                            }
                            pack.meta.key_count = pack.strings.len();
                        }
                    }
                }
                return (
                    StatusCode::OK,
                    [(header::CACHE_CONTROL, "no-cache, no-store, must-revalidate")],
                    Json(pack),
                )
                    .into_response();
            }
        }
    }

    if let Some(asset) = EmbeddedLangs::get(&format!("{trimmed}.json")) {
        if let Some(pack) = parse_pack_bytes(trimmed, asset.data.as_ref(), "builtin") {
            return (
                StatusCode::OK,
                [(header::CACHE_CONTROL, "no-cache, no-store, must-revalidate")],
                Json(pack),
            )
                .into_response();
        }
    }

    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": format!("Language pack '{trimmed}' not found") })),
    )
        .into_response()
}
