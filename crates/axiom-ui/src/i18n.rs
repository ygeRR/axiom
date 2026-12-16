use crate::api::api_get;
use axiom_shared::{LanguageMeta, LanguagesResponse};
use leptos::prelude::*;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use wasm_bindgen_futures::spawn_local;

const BUILTIN_EN_JSON: &str = include_str!("../../../langs/en.json");
const BUILTIN_TR_JSON: &str = include_str!("../../../langs/tr.json");
pub const LANG_STORAGE_KEY: &str = "axiom_lang";

fn flatten_value(prefix: &str, val: &Value, out: &mut HashMap<String, String>) {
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
                flatten_value(&next, v, out);
            }
        }
        _ => {}
    }
}

fn parse_pack_json(raw_json: &str, fallback_code: &str) -> (LanguageMeta, HashMap<String, String>) {
    let val: Value = serde_json::from_str(raw_json).unwrap_or(Value::Null);
    parse_pack_value(&val, fallback_code)
}

fn parse_pack_value(val: &Value, fallback_code: &str) -> (LanguageMeta, HashMap<String, String>) {
    let meta = val.get("_meta");
    let code = meta
        .and_then(|m| m.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or(fallback_code)
        .to_string();
    let name = meta
        .and_then(|m| m.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or(&code)
        .to_string();
    let native_name = meta
        .and_then(|m| m.get("nativeName"))
        .and_then(|v| v.as_str())
        .unwrap_or(&name)
        .to_string();
    let direction = match meta
        .and_then(|m| m.get("direction"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("rtl") => "rtl".to_string(),
        _ => "ltr".to_string(),
    };
    let version = meta
        .and_then(|m| m.get("version"))
        .and_then(|v| v.as_str())
        .unwrap_or("1.0.0")
        .to_string();
    let authors = meta
        .and_then(|m| m.get("authors"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let source = meta
        .and_then(|m| m.get("source"))
        .and_then(|v| v.as_str())
        .unwrap_or("builtin")
        .to_string();

    let mut strings = HashMap::new();
    if let Some(str_obj) = val.get("strings") {
        flatten_value("", str_obj, &mut strings);
    } else {
        flatten_value("", val, &mut strings);
    }
    let key_count = strings.len();

    (
        LanguageMeta {
            code,
            name,
            native_name,
            direction,
            version,
            authors,
            source,
            key_count,
        },
        strings,
    )
}

fn apply_html_lang_dir(code: &str, dir: &str) {
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        if let Some(el) = doc.document_element() {
            let _ = el.set_attribute("lang", code);
            let _ = el.set_attribute("dir", dir);
        }
    }
}

#[derive(Clone, Copy)]
pub struct I18nContext {
    pub lang: RwSignal<String>,
    pub direction: RwSignal<String>,
    pub languages: RwSignal<Vec<LanguageMeta>>,
    pub langs_dir_hint: RwSignal<String>,
    pub pack: RwSignal<Arc<HashMap<String, String>>>,
    pub fallback_en: StoredValue<Arc<HashMap<String, String>>>,
    pub builtin_tr: StoredValue<Arc<HashMap<String, String>>>,
}

impl I18nContext {
    pub fn t(&self, key: &str) -> String {
        if let Some(val) = self.pack.get().get(key) {
            return val.clone();
        }
        if let Some(val) = self.fallback_en.get_value().get(key) {
            return val.clone();
        }
        key.to_string()
    }

    pub fn tf(&self, key: &str, args: &[(&str, &str)]) -> String {
        let mut out = self.t(key);
        for (name, val) in args {
            let token = format!("{{{name}}}");
            out = out.replace(&token, val);
        }
        out
    }

    pub fn set_language(&self, new_code: &str) {
        let code = new_code.trim().to_string();
        if code.is_empty() {
            return;
        }
        if let Some(win) = web_sys::window() {
            if let Ok(Some(ls)) = win.local_storage() {
                let _ = ls.set_item(LANG_STORAGE_KEY, &code);
            }
        }

        if code == "en" {
            self.pack.set(self.fallback_en.get_value());
            self.direction.set("ltr".to_string());
            apply_html_lang_dir("en", "ltr");
        } else if code == "tr" {
            self.pack.set(self.builtin_tr.get_value());
            self.direction.set("ltr".to_string());
            apply_html_lang_dir("tr", "ltr");
        }
        self.lang.set(code.clone());

        let ctx = *self;
        spawn_local(async move {
            if let Ok(val) = api_get::<Value>(&format!("/i18n/packs/{code}")).await {
                if ctx.lang.try_get_untracked().as_deref() != Some(code.as_str()) {
                    return;
                }
                let (meta, map) = parse_pack_value(&val, &code);
                if !map.is_empty() {
                    apply_html_lang_dir(&meta.code, &meta.direction);
                    if ctx.direction.try_get_untracked().is_some() {
                        ctx.direction.set(meta.direction);
                    }
                    if ctx.pack.try_get_untracked().is_some() {
                        ctx.pack.set(Arc::new(map));
                    }
                }
            }
        });
    }

    pub fn refresh_languages(&self) {
        let ctx = *self;
        let cur = self.lang.get_untracked();
        spawn_local(async move {
            if let Ok(res) = api_get::<LanguagesResponse>("/i18n/packs").await {
                if !res.languages.is_empty() && ctx.languages.try_get_untracked().is_some() {
                    ctx.languages.set(res.languages);
                }
                if !res.langs_dir.is_empty() && ctx.langs_dir_hint.try_get_untracked().is_some() {
                    ctx.langs_dir_hint.set(res.langs_dir);
                }
            }
            if let Ok(val) = api_get::<Value>(&format!("/i18n/packs/{cur}")).await {
                if ctx.lang.try_get_untracked().as_deref() == Some(cur.as_str()) {
                    let (meta, map) = parse_pack_value(&val, &cur);
                    if !map.is_empty() {
                        apply_html_lang_dir(&meta.code, &meta.direction);
                        if ctx.direction.try_get_untracked().is_some() {
                            ctx.direction.set(meta.direction);
                        }
                        if ctx.pack.try_get_untracked().is_some() {
                            ctx.pack.set(Arc::new(map));
                        }
                    }
                }
            }
        });
    }

    pub fn display_role(&self, raw: &str) -> String {
        match raw.trim().to_ascii_lowercase().as_str() {
            "admin" => self.t("role.admin"),
            "member" => self.t("role.member"),
            "viewer" => self.t("role.viewer"),
            _ => raw.to_string(),
        }
    }
}

pub fn provide_i18n_context() -> I18nContext {
    let (en_meta, en_map) = parse_pack_json(BUILTIN_EN_JSON, "en");
    let (tr_meta, tr_map) = parse_pack_json(BUILTIN_TR_JSON, "tr");

    let en_arc = Arc::new(en_map);
    let tr_arc = Arc::new(tr_map);

    let mut initial_lang = "en".to_string();
    if let Some(win) = web_sys::window() {
        if let Ok(Some(ls)) = win.local_storage() {
            if let Ok(Some(saved)) = ls.get_item(LANG_STORAGE_KEY) {
                let s = saved.trim();
                if !s.is_empty() {
                    initial_lang = s.to_string();
                }
            }
        }
    }

    let initial_pack = if initial_lang == "tr" {
        tr_arc.clone()
    } else {
        en_arc.clone()
    };
    apply_html_lang_dir(&initial_lang, "ltr");

    let ctx = I18nContext {
        lang: RwSignal::new(initial_lang),
        direction: RwSignal::new("ltr".to_string()),
        languages: RwSignal::new(vec![en_meta, tr_meta]),
        langs_dir_hint: RwSignal::new("langs".to_string()),
        pack: RwSignal::new(initial_pack),
        fallback_en: StoredValue::new(en_arc),
        builtin_tr: StoredValue::new(tr_arc),
    };
    provide_context(ctx);
    ctx.refresh_languages();
    ctx
}

pub fn use_i18n() -> I18nContext {
    expect_context::<I18nContext>()
}

#[macro_export]
macro_rules! tr {
    ($i18n:expr, $key:expr) => {{
        let __i18n = $i18n;
        move || __i18n.t($key)
    }};
}

#[macro_export]
macro_rules! trf {
    ($i18n:expr, $key:expr, $($k:expr => $v:expr),+ $(,)?) => {{
        let __i18n = $i18n;
        move || {
            __i18n.tf(
                $key,
                &[$(($k, &format!("{}", $v))),+],
            )
        }
    }};
}
