use crate::APP_REPOSITORY_URL;
use pulldown_cmark::{html as cmark_html, Event, Options as CmarkOptions, Parser as CmarkParser, Tag, TagEnd};

pub const AXIOM_FOOTER_LABEL: &str = "Sent via Axiom";

fn is_safe_outbound_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

/// Converts compose/draft Markdown into Outlook-, OWA-, Graph-, and Gmail-ready HTML:
/// - Preserves every single newline (`\n` or `\r\n`) outside code blocks as `<br />` so sign-offs
///   like `"Best regards,\nAyşe"` never collapse onto one line in Outlook Drafts.
/// - Escapes raw HTML tags and strips unsafe URL schemes (`javascript:`, `data:`, `vbscript:`)
///   so the exact same HTML string can be rendered safely in Axiom's live WASM UI preview.
pub fn markdown_to_email_html(markdown: &str) -> String {
    if markdown.trim().is_empty() {
        return String::new();
    }

    let mut opts = CmarkOptions::empty();
    opts.insert(CmarkOptions::ENABLE_TABLES);
    opts.insert(CmarkOptions::ENABLE_STRIKETHROUGH);
    opts.insert(CmarkOptions::ENABLE_TASKLISTS);

    let parser = CmarkParser::new_ext(markdown, opts);
    let mut suppress_link_depth = 0usize;
    let mut suppress_image_depth = 0usize;
    let mut filtered_events: Vec<Event<'_>> = Vec::new();

    for event in parser {
        match event {
            Event::SoftBreak => filtered_events.push(Event::HardBreak),
            Event::Html(raw) | Event::InlineHtml(raw) => filtered_events.push(Event::Text(raw)),
            Event::Start(Tag::Link { ref dest_url, .. }) => {
                if is_safe_outbound_url(dest_url) {
                    filtered_events.push(event);
                } else {
                    suppress_link_depth += 1;
                }
            }
            Event::End(TagEnd::Link) => {
                if suppress_link_depth > 0 {
                    suppress_link_depth -= 1;
                } else {
                    filtered_events.push(event);
                }
            }
            Event::Start(Tag::Image { ref dest_url, .. }) => {
                if is_safe_outbound_url(dest_url) {
                    filtered_events.push(event);
                } else {
                    suppress_image_depth += 1;
                }
            }
            Event::End(TagEnd::Image) => {
                if suppress_image_depth > 0 {
                    suppress_image_depth -= 1;
                } else {
                    filtered_events.push(event);
                }
            }
            other => filtered_events.push(other),
        }
    }

    let mut html_buf = String::new();
    cmark_html::push_html(&mut html_buf, filtered_events.into_iter());
    html_buf.replace(
        "<a href=\"",
        "<a target=\"_blank\" rel=\"noopener noreferrer\" href=\"",
    )
}

fn has_existing_axiom_footer_plain(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("sent via axiom") && text.contains(APP_REPOSITORY_URL)
}

fn has_existing_axiom_footer_html(html: &str) -> bool {
    if html.contains("data-axiom-footer=\"1\"") {
        return true;
    }
    let lower = html.to_ascii_lowercase();
    lower.contains("sent via") && html.contains(APP_REPOSITORY_URL)
}

pub fn apply_axiom_footer_plain(text: &str, enabled: bool) -> String {
    if !enabled || text.trim().is_empty() || has_existing_axiom_footer_plain(text) {
        return text.to_string();
    }
    format!(
        "{}\n\n{AXIOM_FOOTER_LABEL} ({APP_REPOSITORY_URL})",
        text.trim_end()
    )
}

pub fn apply_axiom_footer_html(html: &str, enabled: bool) -> String {
    if !enabled || html.trim().is_empty() || has_existing_axiom_footer_html(html) {
        return html.to_string();
    }
    format!(
        "{}\n<p data-axiom-footer=\"1\" style=\"margin:12px 0 0 0;font-size:11px;line-height:1.4;color:#6b7280;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Calibri,sans-serif;\">Sent via <a href=\"{APP_REPOSITORY_URL}\" target=\"_blank\" rel=\"noopener noreferrer\" style=\"color:#6b7280;text-decoration:underline;\">Axiom</a></p>",
        html.trim_end()
    )
}

pub fn render_outbound_preview_html(markdown: &str, include_footer: bool) -> String {
    let base = markdown_to_email_html(markdown);
    apply_axiom_footer_html(&base, include_footer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UserSettingsDto;

    #[test]
    fn single_newlines_and_crlf_render_as_html_br_while_preserving_paragraphs_and_code_blocks() {
        let signoff = "Thank you for the budget confirmation.\n\nBest regards,\nAyşe Yılmaz";
        let html = markdown_to_email_html(signoff);
        assert!(
            html.contains("<p>Thank you for the budget confirmation.</p>"),
            "double newline must form separate paragraph: {html}"
        );
        assert!(
            html.contains("<p>Best regards,<br />\nAyşe Yılmaz</p>")
                || html.contains("<p>Best regards,<br/>\nAyşe Yılmaz</p>"),
            "single newline sign-off must emit <br /> hard break for Outlook parity: {html}"
        );

        let crlf = "Line one\r\nLine two\r\n\r\n```rust\nlet a = 1;\nlet b = 2;\n```";
        let crlf_html = markdown_to_email_html(crlf);
        assert!(
            crlf_html.contains("Line one<br />") || crlf_html.contains("Line one<br/>"),
            "CRLF single break must emit <br />: {crlf_html}"
        );
        assert!(
            crlf_html.contains("let a = 1;\nlet b = 2;"),
            "fenced code block newlines must NOT turn into <br />: {crlf_html}"
        );
    }

    #[test]
    fn raw_html_and_unsafe_link_schemes_are_escaped_for_xss_safe_preview() {
        let input = "Hello <script>alert(1)</script> and <img src=x onerror=alert(2)>\n[Bad](javascript:alert(3)) vs [Axiom](https://github.com/ygeRR/axiom)";
        let html = markdown_to_email_html(input);
        assert!(!html.contains("<script"), "raw <script> must be escaped: {html}");
        assert!(!html.contains("<img"), "raw <img> tag must be escaped: {html}");
        assert!(
            html.contains("&lt;img src=x onerror=alert(2)&gt;"),
            "raw HTML attributes must be escaped as literal text: {html}"
        );
        assert!(
            html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
            "literal angle brackets must be HTML-escaped: {html}"
        );
        assert!(
            !html.contains("javascript:"),
            "javascript: scheme links must be neutralized: {html}"
        );
        assert!(
            html.contains("href=\"https://github.com/ygeRR/axiom\""),
            "safe https links must remain clickable: {html}"
        );
        assert!(
            html.contains("target=\"_blank\"") && html.contains("rel=\"noopener noreferrer\""),
            "links must open safely in new tab: {html}"
        );
    }

    #[test]
    fn sent_via_axiom_footer_is_idempotent_clickable_and_respects_toggle() {
        assert!(
            UserSettingsDto::default().enable_sent_via_axiom,
            "enable_sent_via_axiom must default to true"
        );

        let plain = "Best regards,\nAyşe";
        let plain_with = apply_axiom_footer_plain(plain, true);
        assert!(plain_with.contains("Best regards,\nAyşe"));
        assert!(plain_with.contains(&format!("Sent via Axiom ({APP_REPOSITORY_URL})")));
        assert_eq!(
            apply_axiom_footer_plain(&plain_with, true),
            plain_with,
            "re-applying plain footer must be idempotent"
        );
        assert_eq!(
            apply_axiom_footer_plain(plain, false),
            plain,
            "disabled toggle must not append plain footer"
        );

        let base_html = markdown_to_email_html(plain);
        let html_with = apply_axiom_footer_html(&base_html, true);
        assert!(html_with.contains("Sent via <a "));
        assert!(html_with.contains(&format!("href=\"{APP_REPOSITORY_URL}\"")));
        assert!(html_with.contains(">Axiom</a>"));
        assert_eq!(
            apply_axiom_footer_html(&html_with, true),
            html_with,
            "re-applying HTML footer must be idempotent"
        );
        assert_eq!(
            apply_axiom_footer_html(&base_html, false),
            base_html,
            "disabled toggle must not append HTML footer"
        );

        let preview = render_outbound_preview_html(plain, true);
        assert_eq!(
            preview, html_with,
            "UI preview HTML must match server outbound HTML byte-for-byte"
        );
    }
}
