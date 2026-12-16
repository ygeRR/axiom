use regex::Regex;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct SanitizedHtmlOutput {
    pub body_html_sanitized: String,
    pub body_text_clean: String,
    pub has_remote_images: bool,
}

fn strip_css_comments(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("*/") {
            rest = &after[end + 2..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn sanitize_inline_style(raw: &str) -> Option<String> {
    if raw.contains('\\') {
        return None;
    }
    let uncommented = strip_css_comments(raw);
    let lower = uncommented.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && !c.is_control())
        .collect();
    for needle in [
        "expression(",
        "javascript:",
        "vbscript:",
        "@import",
        "behavior:",
        "-moz-binding",
        "url(",
        "image-set(",
        "-webkit-image-set(",
        "cross-fade(",
        "src(",
        "http://",
        "https://",
        "//",
    ] {
        if lower.contains(needle) || compact.contains(needle) {
            return None;
        }
    }
    let trimmed = uncommented.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn build_ammonia_builder() -> ammonia::Builder<'static> {
    let mut builder = ammonia::Builder::default();

    let extra_tags: HashSet<&'static str> = [
        "table", "thead", "tbody", "tfoot", "tr", "th", "td", "caption", "col", "colgroup",
        "center", "font", "u", "s", "hr", "br", "span", "div", "img", "p", "a", "h1", "h2", "h3",
        "h4", "h5", "h6", "ul", "ol", "li", "blockquote", "pre", "code", "strong", "em", "b", "i",
        "sub", "sup", "small", "big", "dl", "dt", "dd",
    ]
    .into_iter()
    .collect();
    builder.add_tags(extra_tags);

    builder.add_generic_attributes([
        "style",
        "class",
        "id",
        "dir",
        "lang",
        "align",
        "valign",
        "bgcolor",
        "color",
        "width",
        "height",
        "border",
        "cellpadding",
        "cellspacing",
        "colspan",
        "rowspan",
    ]);
    builder.add_tag_attributes("img", ["src", "alt", "title", "width", "height"]);
    builder.add_tag_attributes("a", ["href", "title", "target", "name"]);
    builder.add_tag_attributes("font", ["color", "face", "size"]);

    let schemes: HashSet<&'static str> = ["http", "https", "mailto", "cid", "data"]
        .into_iter()
        .collect();
    builder.url_schemes(schemes);
    builder.link_rel(Some("noopener noreferrer"));

    builder.attribute_filter(|element, attribute, value| {
        if attribute.eq_ignore_ascii_case("style") {
            return sanitize_inline_style(value).map(Cow::Owned);
        }
        if element.eq_ignore_ascii_case("a") && attribute.eq_ignore_ascii_case("target") {
            return Some(Cow::Borrowed("_blank"));
        }
        if element.eq_ignore_ascii_case("img") && attribute.eq_ignore_ascii_case("src") {
            let trimmed = value.trim();
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("data:") {
                let allowed = lower.starts_with("data:image/png;base64,")
                    || lower.starts_with("data:image/jpeg;base64,")
                    || lower.starts_with("data:image/jpg;base64,")
                    || lower.starts_with("data:image/gif;base64,")
                    || lower.starts_with("data:image/webp;base64,");
                if !allowed {
                    return None;
                }
            }
        }
        if element.eq_ignore_ascii_case("a") && attribute.eq_ignore_ascii_case("href") {
            let lower = value.trim().to_ascii_lowercase();
            if lower.starts_with("data:") {
                return None;
            }
        }
        Some(Cow::Borrowed(value))
    });

    builder
}

fn unescape_html_attr(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn escape_html_attr(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn parse_tag_attributes(inner: &str) -> (String, Vec<(String, String)>, bool) {
    let trimmed = inner.trim();
    let self_closing = trimmed.ends_with('/');
    let body = trimmed.trim_end_matches('/').trim();

    let mut chars = body.char_indices().peekable();
    let mut tag_end = body.len();
    while let Some(&(idx, ch)) = chars.peek() {
        if ch.is_whitespace() {
            tag_end = idx;
            break;
        }
        chars.next();
    }
    let tag_name = body[..tag_end].to_string();
    let mut rest = body[tag_end..].trim_start();
    let mut attrs = Vec::new();

    while !rest.is_empty() {
        let eq_pos = rest.find('=');
        let ws_pos = rest.find(char::is_whitespace);

        match (eq_pos, ws_pos) {
            (Some(eq), Some(ws)) if ws < eq => {
                let name = rest[..ws].trim();
                if !name.is_empty() {
                    attrs.push((name.to_string(), String::new()));
                }
                rest = rest[ws..].trim_start();
            }
            (Some(eq), _) => {
                let name = rest[..eq].trim();
                let after_eq = rest[eq + 1..].trim_start();
                let (val, next_rest) = if let Some(stripped) = after_eq.strip_prefix('"') {
                    if let Some(end_q) = stripped.find('"') {
                        (&stripped[..end_q], stripped[end_q + 1..].trim_start())
                    } else {
                        (stripped, "")
                    }
                } else if let Some(stripped) = after_eq.strip_prefix('\'') {
                    if let Some(end_q) = stripped.find('\'') {
                        (&stripped[..end_q], stripped[end_q + 1..].trim_start())
                    } else {
                        (stripped, "")
                    }
                } else if let Some(ws) = after_eq.find(char::is_whitespace) {
                    (&after_eq[..ws], after_eq[ws..].trim_start())
                } else {
                    (after_eq, "")
                };
                if !name.is_empty() {
                    attrs.push((name.to_string(), unescape_html_attr(val)));
                }
                rest = next_rest;
            }
            (None, Some(ws)) => {
                let name = rest[..ws].trim();
                if !name.is_empty() {
                    attrs.push((name.to_string(), String::new()));
                }
                rest = rest[ws..].trim_start();
            }
            (None, None) => {
                let name = rest.trim();
                if !name.is_empty() {
                    attrs.push((name.to_string(), String::new()));
                }
                break;
            }
        }
    }

    (tag_name, attrs, self_closing)
}

fn serialize_tag(tag_name: &str, attrs: &[(String, String)], self_closing: bool) -> String {
    let mut out = String::with_capacity(tag_name.len() + attrs.len() * 16 + 4);
    out.push('<');
    out.push_str(tag_name);
    for (k, v) in attrs {
        out.push(' ');
        out.push_str(k);
        out.push_str("=\"");
        out.push_str(&escape_html_attr(v));
        out.push('"');
    }
    if self_closing {
        out.push_str(" />");
    } else {
        out.push('>');
    }
    out
}

/// Scans HTML tags safely without regex backtracking and transforms tags when `on_tag` returns `true`.
fn transform_html_tags<F>(html: &str, mut on_tag: F) -> String
where
    F: FnMut(&str, &mut Vec<(String, String)>, &mut bool) -> bool,
{
    let mut out = String::with_capacity(html.len() + 64);
    let mut cursor = 0usize;

    while let Some(rel_lt) = html[cursor..].find('<') {
        let lt_idx = cursor + rel_lt;
        out.push_str(&html[cursor..lt_idx]);

        // Find matching '>' outside quotes
        let mut idx = lt_idx + 1;
        let bytes = html.as_bytes();
        let mut quote: Option<u8> = None;
        let mut gt_idx = None;
        while idx < bytes.len() {
            let b = bytes[idx];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                gt_idx = Some(idx);
                break;
            }
            idx += 1;
        }

        let Some(end_gt) = gt_idx else {
            out.push_str(&html[lt_idx..]);
            return out;
        };

        let inner = &html[lt_idx + 1..end_gt];
        let trimmed = inner.trim_start();
        if trimmed.starts_with('/') || trimmed.starts_with('!') || trimmed.starts_with('?') {
            out.push_str(&html[lt_idx..=end_gt]);
        } else {
            let (tag_name, mut attrs, mut self_closing) = parse_tag_attributes(inner);
            if on_tag(&tag_name, &mut attrs, &mut self_closing) {
                out.push_str(&serialize_tag(&tag_name, &attrs, self_closing));
            } else {
                out.push_str(&html[lt_idx..=end_gt]);
            }
        }
        cursor = end_gt + 1;
    }

    out.push_str(&html[cursor..]);
    out
}

pub fn sanitize_email_html(
    raw_html: &str,
    cid_url_map: &HashMap<String, String>,
) -> SanitizedHtmlOutput {
    let builder = build_ammonia_builder();
    let cleaned = builder.clean(raw_html).to_string();

    let lower_cid_map: HashMap<String, String> = cid_url_map
        .iter()
        .map(|(k, v)| {
            let clean_k = k.trim().trim_start_matches('<').trim_end_matches('>').to_ascii_lowercase();
            (clean_k, v.clone())
        })
        .collect();

    let mut has_remote_images = false;
    let processed = transform_html_tags(&cleaned, |tag_name, attrs, _self_closing| {
        if tag_name.eq_ignore_ascii_case("a") {
            let mut has_target = false;
            let mut has_rel = false;
            for (k, v) in attrs.iter_mut() {
                if k.eq_ignore_ascii_case("target") {
                    *v = "_blank".to_string();
                    has_target = true;
                } else if k.eq_ignore_ascii_case("rel") {
                    *v = "noopener noreferrer".to_string();
                    has_rel = true;
                }
            }
            if !has_target {
                attrs.push(("target".to_string(), "_blank".to_string()));
            }
            if !has_rel {
                attrs.push(("rel".to_string(), "noopener noreferrer".to_string()));
            }
            return true;
        }

        if tag_name.eq_ignore_ascii_case("img") {
            let mut cid_to_attach: Option<String> = None;
            let mut modified = false;
            for (k, v) in attrs.iter_mut() {
                if k.eq_ignore_ascii_case("src") {
                    let trimmed = v.trim();
                    let lower = trimmed.to_ascii_lowercase();
                    if lower.starts_with("cid:") {
                        let raw_cid = trimmed[4..]
                            .trim()
                            .trim_start_matches('<')
                            .trim_end_matches('>')
                            .to_string();
                        if let Some(url) = cid_url_map
                            .get(&raw_cid)
                            .or_else(|| lower_cid_map.get(&raw_cid.to_ascii_lowercase()))
                        {
                            *v = url.clone();
                            cid_to_attach = Some(raw_cid);
                            modified = true;
                        }
                    } else if lower.starts_with("http://")
                        || lower.starts_with("https://")
                        || lower.starts_with("//")
                    {
                        has_remote_images = true;
                        *k = "data-blocked-src".to_string();
                        modified = true;
                    }
                }
            }
            if let Some(cid) = cid_to_attach {
                if !attrs.iter().any(|(k, _)| k.eq_ignore_ascii_case("data-axiom-cid")) {
                    attrs.push(("data-axiom-cid".to_string(), cid));
                    modified = true;
                }
            }
            return modified;
        }

        false
    });

    let body_text_clean = html_to_clean_text(&processed);

    SanitizedHtmlOutput {
        body_html_sanitized: processed,
        body_text_clean,
        has_remote_images,
    }
}

pub fn html_to_clean_text(html: &str) -> String {
    if html.trim().is_empty() {
        return String::new();
    }
    match html2text::from_read(html.as_bytes(), 100) {
        Ok(txt) => txt.trim().to_string(),
        Err(_) => mail_parser::html_to_text(html).trim().to_string(),
    }
}

pub fn markdown_to_html(markdown: &str) -> String {
    axiom_shared::markdown_to_email_html(markdown)
}

pub fn markdown_to_document_html(markdown: &str) -> String {
    use pulldown_cmark::{html, Options, Parser};
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_TASKLISTS);
    let parser = Parser::new_ext(markdown, opts);
    let mut out = String::with_capacity(markdown.len() + 64);
    html::push_html(&mut out, parser);
    out
}

fn light_bg_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(background(?:-color)?\s*:\s*)(#fff(?:fff)?|#fafafa|#f8f9fa|#f5f5f5|#f0f0f0|white|rgb\(\s*255\s*,\s*255\s*,\s*255\s*\))")
            .unwrap()
    })
}

fn dark_fg_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(^|[;\s])(color\s*:\s*)(#000(?:000)?|#111(?:111)?|#222(?:222)?|#333(?:333)?|black|rgb\(\s*0\s*,\s*0\s*,\s*0\s*\))")
            .unwrap()
    })
}

pub fn adapt_html_smart_dark_mode(sanitized_html: &str) -> String {
    let pass1 = transform_html_tags(sanitized_html, |_tag_name, attrs, _self_closing| {
        let mut modified = false;
        for (k, v) in attrs.iter_mut() {
            if k.eq_ignore_ascii_case("style") {
                let s1 = light_bg_regex().replace_all(v, "${1}#16162a");
                let s2 = dark_fg_regex().replace_all(&s1, "${1}${2}#e8e8f0");
                if s2.as_ref() != v.as_str() {
                    *v = s2.into_owned();
                    modified = true;
                }
            } else if k.eq_ignore_ascii_case("bgcolor") {
                let lower = v.trim().to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "#fff" | "#ffffff" | "#fafafa" | "#f8f9fa" | "#f5f5f5" | "#f0f0f0" | "white"
                ) {
                    *v = "#16162a".to_string();
                    modified = true;
                }
            } else if k.eq_ignore_ascii_case("color") {
                let lower = v.trim().to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "#000" | "#000000" | "#111" | "#111111" | "#222" | "#222222" | "#333" | "#333333" | "black"
                ) {
                    *v = "#e8e8f0".to_string();
                    modified = true;
                }
            }
        }
        modified
    });

    let dark_style = "<style>html,body{background-color:#16162a;color:#e8e8f0;font-family:system-ui,-apple-system,sans-serif;line-height:1.55;margin:0;padding:12px;}a{color:#7aa2f7;}img{max-width:100%;height:auto;}table,td,th{border-color:#2e344e;}blockquote{border-left:3px solid #3b4261;padding-left:10px;color:#a9b1d6;}</style>";
    format!("{dark_style}{pass1}")
}

pub type CidRefreshFn<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn render_html_for_view(
    sanitized_html: &str,
    allow_remote_images: bool,
    dark_mode: bool,
    cid_refresh: Option<CidRefreshFn<'_>>,
) -> String {
    let refreshed = if allow_remote_images || cid_refresh.is_some() {
        transform_html_tags(sanitized_html, |tag_name, attrs, _self_closing| {
            if !tag_name.eq_ignore_ascii_case("img") {
                return false;
            }
            let cid_val = attrs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("data-axiom-cid"))
                .map(|(_, v)| v.clone());

            let mut modified = false;
            for (k, v) in attrs.iter_mut() {
                if allow_remote_images && k.eq_ignore_ascii_case("data-blocked-src") {
                    *k = "src".to_string();
                    modified = true;
                } else if k.eq_ignore_ascii_case("src") {
                    if let (Some(cid), Some(refresher)) = (cid_val.as_deref(), cid_refresh) {
                        if let Some(new_url) = refresher(cid) {
                            *v = new_url;
                            modified = true;
                        }
                    }
                }
            }
            modified
        })
    } else {
        sanitized_html.to_string()
    };

    if dark_mode {
        adapt_html_smart_dark_mode(&refreshed)
    } else {
        refreshed
    }
}

fn escape_html_text(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Scrubs internal Axiom viewer attributes/URLs (`data-axiom-cid`, `/api/attachments/download?...`)
/// so internal HMAC attachment links never leak into outbound drafts or replies, while restoring
/// `data-blocked-src` external image URLs back to `src` for standard mail clients.
pub fn prepare_html_for_outbound_quote(sanitized_html: &str) -> String {
    transform_html_tags(sanitized_html, |tag_name, attrs, _self_closing| {
        if !tag_name.eq_ignore_ascii_case("img") {
            return false;
        }
        let has_local_cid = attrs.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("data-axiom-cid")
                || (k.eq_ignore_ascii_case("src")
                    && v.trim().starts_with("/api/attachments/download"))
        });

        let before_len = attrs.len();
        attrs.retain(|(k, v)| {
            if k.eq_ignore_ascii_case("data-axiom-cid") {
                return false;
            }
            if has_local_cid && k.eq_ignore_ascii_case("src") {
                return false;
            }
            if k.eq_ignore_ascii_case("src") && v.trim().starts_with("/api/attachments/download") {
                return false;
            }
            true
        });
        let mut modified = attrs.len() != before_len;

        for (k, v) in attrs.iter_mut() {
            if k.eq_ignore_ascii_case("data-blocked-src") {
                let lower = v.trim().to_ascii_lowercase();
                if lower.starts_with("https://") || lower.starts_with("http://") {
                    *k = "src".to_string();
                    modified = true;
                }
            }
        }
        modified
    })
}

/// Prepends formatted reply HTML cleanly at the top of an Exchange / Microsoft Graph `createReply`
/// HTML document (inserting right after `<body...>` when a `<body>` wrapper exists) without
/// overwriting or duplicating the server-generated quoted thread below it.
pub fn prepend_html_into_email_body(reply_html: &str, existing_html: &str) -> String {
    let reply_block = format!("<div dir=\"auto\">{reply_html}</div><br/>");
    let lower = existing_html.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel_idx) = lower[search_from..].find("<body") {
        let start = search_from + rel_idx;
        let after_name = start + 5;
        let boundary_ok = existing_html
            .as_bytes()
            .get(after_name)
            .map(|b| *b == b'>' || b.is_ascii_whitespace())
            .unwrap_or(false);
        if boundary_ok {
            let bytes = existing_html.as_bytes();
            let mut idx = after_name;
            let mut quote: Option<u8> = None;
            while idx < bytes.len() {
                let b = bytes[idx];
                if let Some(q) = quote {
                    if b == q {
                        quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    let insert_at = idx + 1;
                    return format!(
                        "{}{}{}",
                        &existing_html[..insert_at],
                        reply_block,
                        &existing_html[insert_at..]
                    );
                }
                idx += 1;
            }
        }
        search_from = after_name;
    }
    format!("{reply_block}\n{existing_html}")
}

/// Builds standard RFC 5322 / Gmail / Outlook-compatible plain-text and HTML reply bodies
/// containing the user's reply at the top and the quoted previous email underneath.
pub fn format_quoted_reply(
    reply_plain: &str,
    reply_only_html: &str,
    received_at: &str,
    from_name: &str,
    from_addr: &str,
    orig_plain: &str,
    orig_html_sanitized: Option<&str>,
) -> (String, String) {
    let date_disp = crate::services::email::parse_email_timestamp_utc(received_at)
        .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| received_at.trim().to_string());

    let clean_name = from_name.trim();
    let clean_addr = from_addr.trim();
    let (sender_plain, sender_html) =
        if !clean_name.is_empty() && !clean_name.eq_ignore_ascii_case(clean_addr) {
            (
                format!("{clean_name} <{clean_addr}>"),
                format!(
                    "{} &lt;{}&gt;",
                    escape_html_text(clean_name),
                    escape_html_text(clean_addr)
                ),
            )
        } else {
            (clean_addr.to_string(), escape_html_text(clean_addr))
        };

    let attr_plain = if date_disp.is_empty() {
        format!("On previous message, {sender_plain} wrote:")
    } else {
        format!("On {date_disp}, {sender_plain} wrote:")
    };
    let attr_html = if date_disp.is_empty() {
        format!("On previous message, {sender_html} wrote:")
    } else {
        format!("On {}, {sender_html} wrote:", escape_html_text(&date_disp))
    };

    let plain_source = if !orig_plain.trim().is_empty() {
        orig_plain.to_string()
    } else {
        orig_html_sanitized
            .map(html_to_clean_text)
            .unwrap_or_default()
    };

    let quoted_lines = if plain_source.trim().is_empty() {
        ">".to_string()
    } else {
        plain_source
            .lines()
            .map(|line| {
                let l = line.trim_end_matches('\r');
                if l.is_empty() {
                    ">".to_string()
                } else {
                    format!("> {l}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let full_plain = format!("{}\n\n{}\n{}", reply_plain.trim_end(), attr_plain, quoted_lines);

    let quoted_inner_html = match orig_html_sanitized
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        Some(sanitized) => prepare_html_for_outbound_quote(sanitized),
        None => format!(
            "<div style=\"white-space:pre-wrap\">{}</div>",
            escape_html_text(&plain_source)
        ),
    };

    let full_html = format!(
        "<div dir=\"auto\">{reply_only_html}</div><br/><div class=\"gmail_quote\"><div dir=\"ltr\" class=\"gmail_attr\">{attr_html}<br/></div><blockquote class=\"gmail_quote\" style=\"margin:0 0 0 0.8ex;border-left:1px solid #ccc;padding-left:1ex\">{quoted_inner_html}</blockquote></div>"
    );

    (full_plain, full_html)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_xss_blocks_remote_images_and_rewrites_literal_cids() {
        let mut cids = HashMap::new();
        cids.insert(
            "img+(1)[2].png@mail".to_string(),
            "/api/attachments/download?sha256=abc&exp=999&sig=sig1&inline=1".to_string(),
        );
        let raw = r#"
            <div style="background-color: #ffffff; color: #000000;">
                <script>alert('xss')</script>
                <img src="cid:img+(1)[2].png@mail" onerror="alert(1)" />
                <img src="https://tracker.example.com/pixel.png" width="1" height="1" />
                <a href="https://example.com" onclick="evil()">Visit</a>
                <a href="javascript:alert(2)">Bad</a>
            </div>
        "#;

        let out = sanitize_email_html(raw, &cids);
        assert!(!out.body_html_sanitized.contains("<script"));
        assert!(!out.body_html_sanitized.contains("onerror"));
        assert!(!out.body_html_sanitized.contains("onclick"));
        assert!(!out.body_html_sanitized.contains("javascript:"));
        assert!(out.has_remote_images);
        assert!(out.body_html_sanitized.contains("data-blocked-src=\"https://tracker.example.com/pixel.png\""));
        assert!(out.body_html_sanitized.contains("/api/attachments/download?sha256=abc"));
        assert!(out.body_html_sanitized.contains("noopener noreferrer"));
        assert!(out.body_html_sanitized.contains("target=\"_blank\""));

        let adapted = render_html_for_view(&out.body_html_sanitized, true, true, None);
        assert!(!adapted.contains("#ffffff"));
        assert!(adapted.contains("#16162a"));
        assert!(adapted.contains("src=\"https://tracker.example.com/pixel.png\""));
        assert!(!adapted.contains("data-blocked-src="));
    }

    #[test]
    fn outbound_quote_scrubs_internal_cid_urls_restores_remote_src_and_prepends_body() {
        let mut cids = HashMap::new();
        cids.insert(
            "logo1".to_string(),
            "/api/attachments/download?sha256=secret&exp=999&sig=hmac&inline=1".to_string(),
        );
        let raw = r#"<div><p>Hello Türkçe İçerik</p><img src="cid:logo1" alt="Logo"><img src="https://cdn.example.com/banner.png"></div>"#;
        let sanitized = sanitize_email_html(raw, &cids);

        let (plain_q, html_q) = format_quoted_reply(
            "Teşekkürler, onaylandı.",
            "<p>Teşekkürler, onaylandı.</p>",
            "2026-12-07T14:30:00Z",
            "Çağrı Şahin",
            "cagri@example.com",
            "Hello Türkçe İçerik",
            Some(&sanitized.body_html_sanitized),
        );

        assert!(plain_q.contains("Teşekkürler, onaylandı."));
        assert!(plain_q.contains("On 2026-12-07 14:30 UTC, Çağrı Şahin <cagri@example.com> wrote:"));
        assert!(plain_q.contains("> Hello Türkçe İçerik"));

        assert!(html_q.contains("<blockquote"));
        assert!(html_q.contains("Hello Türkçe İçerik"));
        assert!(html_q.contains("src=\"https://cdn.example.com/banner.png\""));
        assert!(!html_q.contains("data-blocked-src"));
        assert!(!html_q.contains("/api/attachments/download"));
        assert!(!html_q.contains("data-axiom-cid"));

        let graph_doc = "<html><body class=\"owa\"><hr id=\"stopSpelling\"><div>Original</div></body></html>";
        let prepended = prepend_html_into_email_body("<p>My Reply</p>", graph_doc);
        let body_idx = prepended.find("<body class=\"owa\">").unwrap();
        let reply_idx = prepended.find("<p>My Reply</p>").unwrap();
        let hr_idx = prepended.find("<hr id=\"stopSpelling\">").unwrap();
        assert!(body_idx < reply_idx && reply_idx < hr_idx, "prepended={prepended}");
    }
}
