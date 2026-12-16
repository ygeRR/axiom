use axum::body::Body;
use axum::http::{Request, StatusCode};
use axiom_server::routes::build_app_router;
use axiom_server::state::AppState;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use tower::ServiceExt;

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                collect_rs_files(&p, out);
            } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(p);
            }
        }
    }
}

fn extract_placeholders(s: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if let Some(rel_end) = s[i + 1..].find('}') {
                let inner = &s[i + 1..i + 1 + rel_end];
                if !inner.is_empty()
                    && inner
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    out.insert(inner.to_string());
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

fn extract_i18n_keys_from_rust_source(src: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for pat in [".t(\"", ".tf(\""] {
        let mut rest = src;
        while let Some(idx) = rest.find(pat) {
            let after = &rest[idx + pat.len()..];
            if let Some(end_q) = after.find('"') {
                let key = &after[..end_q];
                if !key.is_empty() {
                    keys.insert(key.to_string());
                }
                rest = &after[end_q + 1..];
            } else {
                break;
            }
        }
    }

    for macro_pat in ["tr!(", "trf!("] {
        let mut rest = src;
        while let Some(idx) = rest.find(macro_pat) {
            let after = &rest[idx + macro_pat.len()..];
            if let Some(comma) = after.find(',') {
                let after_comma = after[comma + 1..].trim_start();
                if let Some(stripped) = after_comma.strip_prefix('"') {
                    if let Some(end_q) = stripped.find('"') {
                        let key = &stripped[..end_q];
                        if !key.is_empty() {
                            keys.insert(key.to_string());
                        }
                        rest = &stripped[end_q + 1..];
                        continue;
                    }
                }
            }
            rest = after;
        }
    }

    keys
}

#[test]
fn language_packs_have_complete_key_parity_placeholders_and_cover_all_ui_keys() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let en_path = root.join("langs/en.json");
    let tr_path = root.join("langs/tr.json");

    let en_val: Value =
        serde_json::from_str(&std::fs::read_to_string(&en_path).expect("read langs/en.json"))
            .expect("parse langs/en.json");
    let tr_val: Value =
        serde_json::from_str(&std::fs::read_to_string(&tr_path).expect("read langs/tr.json"))
            .expect("parse langs/tr.json");

    assert_eq!(en_val["_meta"]["code"], "en");
    assert_eq!(tr_val["_meta"]["code"], "tr");
    assert_eq!(tr_val["_meta"]["nativeName"], "Türkçe");

    let en_map: BTreeMap<String, String> = en_val["strings"]
        .as_object()
        .expect("en strings object")
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().expect("en string val").to_string()))
        .collect();
    let tr_map: BTreeMap<String, String> = tr_val["strings"]
        .as_object()
        .expect("tr strings object")
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().expect("tr string val").to_string()))
        .collect();

    let en_keys: BTreeSet<_> = en_map.keys().cloned().collect();
    let tr_keys: BTreeSet<_> = tr_map.keys().cloned().collect();
    assert_eq!(
        en_keys, tr_keys,
        "en.json and tr.json must have 100% identical translation keys"
    );

    // Ensure zero Teams keys and zero {{ double-brace i18next leftovers
    for (key, en_str) in &en_map {
        assert!(!key.starts_with("teams.") && key != "nav.teams", "Teams key must be excluded: {key}");
        let tr_str = tr_map.get(key).unwrap();
        assert!(!en_str.is_empty(), "Empty English translation for {key}");
        assert!(!tr_str.is_empty(), "Empty Turkish translation for {key}");
        assert!(!en_str.contains("{{"), "Legacy double-brace in EN for {key}: {en_str}");
        assert!(!tr_str.contains("{{"), "Legacy double-brace in TR for {key}: {tr_str}");
        assert_eq!(
            extract_placeholders(en_str),
            extract_placeholders(tr_str),
            "Placeholder mismatch between en.json and tr.json for key '{key}'"
        );
    }

    let ui_src_dir = root.join("crates/axiom-ui/src");
    let mut rs_files = Vec::new();
    collect_rs_files(&ui_src_dir, &mut rs_files);
    assert!(!rs_files.is_empty(), "Should discover axiom-ui .rs files");

    let mut referenced_keys = BTreeSet::new();
    for f in rs_files {
        let content = std::fs::read_to_string(&f).expect("read ui .rs file");
        referenced_keys.extend(extract_i18n_keys_from_rust_source(&content));
    }
    assert!(!referenced_keys.is_empty());

    let missing_in_packs: Vec<_> = referenced_keys.difference(&en_keys).cloned().collect();
    assert!(
        missing_in_packs.is_empty(),
        "UI references missing from langs/en.json & langs/tr.json: {missing_in_packs:?}"
    );
}

#[tokio::test]
async fn i18n_api_serves_builtin_packs_discovers_contributor_packs_and_blocks_traversal() {
    let temp_data = tempfile::tempdir().expect("temp data dir");
    let temp_langs = tempfile::tempdir().expect("temp langs dir");

    let custom_de = json!({
        "_meta": {
            "code": "de",
            "name": "German",
            "nativeName": "Deutsch",
            "direction": "ltr",
            "version": "1.0.0",
            "authors": ["Community Contributor"]
        },
        "strings": {
            "login.signInButton": "Anmelden",
            "nav.dashboard": "Übersicht"
        }
    });
    std::fs::write(
        temp_langs.path().join("de.json"),
        serde_json::to_string_pretty(&custom_de).unwrap(),
    )
    .expect("write custom de.json");

    let state = AppState::initialize(temp_data.path(), None)
        .expect("init AppState")
        .with_langs_dir(temp_langs.path().to_path_buf());
    let app = build_app_router(state);

    for endpoint in ["/api/i18n/packs", "/api/i18n/languages"] {
        let list_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(endpoint)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_bytes = axum::body::to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let list_json: Value = serde_json::from_slice(&list_bytes).unwrap();
        let langs = list_json["languages"].as_array().expect("languages array");
        let codes: Vec<&str> = langs
            .iter()
            .filter_map(|l| l.get("code").and_then(|v| v.as_str()))
            .collect();
        assert!(codes.contains(&"en"));
        assert!(codes.contains(&"tr"));
        assert!(codes.contains(&"de"));
    }

    let tr_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/i18n/packs/tr")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tr_resp.status(), StatusCode::OK);
    let tr_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(tr_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(tr_json["_meta"]["nativeName"], "Türkçe");
    assert_eq!(tr_json["strings"]["login.signInButton"], "Giriş Yap");

    let de_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/i18n/packs/de")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(de_resp.status(), StatusCode::OK);
    let de_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(de_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(de_json["strings"]["login.signInButton"], "Anmelden");

    let bad_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/i18n/packs/bad$code")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

    let missing_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/i18n/packs/zz_nonexistent")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
}
