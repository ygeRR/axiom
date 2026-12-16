use crate::api::copy_text_to_clipboard;
use crate::components::mermaid_svg::MermaidSvg;
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::ChatToolCallDto;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn PhaseIndicator(#[prop(into)] phase: Signal<Option<String>>) -> impl IntoView {
    let i18n = use_i18n();
    let label = move || match phase.get().as_deref().unwrap_or("generating") {
        "thinking" => i18n.t("chat.phaseThinking"),
        "searching" => i18n.t("chat.phaseSearching"),
        "tool" => i18n.t("chat.phaseTool"),
        _ => i18n.t("chat.phaseGenerating"),
    };
    view! {
        <div class="chat-phase-indicator">
            <span class="chat-phase-dot"></span>
            <span>{label}</span>
        </div>
    }
}

#[component]
pub fn ThinkAccordion(
    content: String,
    #[prop(default = false)] initially_open: bool,
) -> impl IntoView {
    let i18n = use_i18n();
    let open = RwSignal::new(initially_open);
    let trimmed = content.trim().to_string();
    if trimmed.is_empty() {
        return view! { <span></span> }.into_any();
    }
    view! {
        <div class="chat-think-accordion">
            <button
                type="button"
                class="chat-think-toggle"
                on:click=move |_| open.update(|v| *v = !*v)
            >
                <Icon kind=IconKind::Brain size=14 />
                <span>{tr!(i18n, "chat.thoughtProcess")}</span>
                {move || if open.get() {
                    view! { <Icon kind=IconKind::ChevronUp size=14 /> }.into_any()
                } else {
                    view! { <Icon kind=IconKind::ChevronDown size=14 /> }.into_any()
                }}
            </button>
            <Show when=move || open.get()>
                <div class="chat-think-body">
                    <pre class="chat-think-pre">{trimmed.clone()}</pre>
                </div>
            </Show>
        </div>
    }
    .into_any()
}

#[component]
pub fn ToolCallBubble(tc: ChatToolCallDto) -> impl IntoView {
    let expanded = RwSignal::new(false);
    let is_running = tc.status.as_deref() == Some("running");
    let has_result = tc
        .result_preview
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let name = tc.name.clone();
    let res_text = tc.result_preview.clone().unwrap_or_default();
    let args_text = tc
        .arguments
        .as_ref()
        .map(|v| serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()))
        .unwrap_or_default();

    view! {
        <div class="chat-tool-bubble">
            <button
                type="button"
                class="chat-tool-header"
                on:click=move |_| expanded.update(|v| *v = !*v)
            >
                <Icon kind=IconKind::Wrench size=13 />
                <span class="chat-tool-name">{name}</span>
                {if is_running {
                    view! { <span class="badge badge-warning text-xs">{"…"}</span> }.into_any()
                } else {
                    view! { <Icon kind=IconKind::CheckCircle size=13 style="color: var(--success);" /> }.into_any()
                }}
                {if has_result || !args_text.is_empty() {
                    view! {
                        <span style="margin-left: auto;">
                            {move || if expanded.get() {
                                view! { <Icon kind=IconKind::ChevronUp size=13 /> }.into_any()
                            } else {
                                view! { <Icon kind=IconKind::ChevronDown size=13 /> }.into_any()
                            }}
                        </span>
                    }.into_any()
                } else {
                    view! { <span></span> }.into_any()
                }}
            </button>
            <Show when=move || expanded.get()>
                <div class="chat-tool-body">
                    {if !args_text.is_empty() {
                        view! { <pre class="chat-tool-pre">{args_text.clone()}</pre> }.into_any()
                    } else {
                        view! { <span></span> }.into_any()
                    }}
                    {if !res_text.is_empty() {
                        view! { <pre class="chat-tool-pre">{res_text.clone()}</pre> }.into_any()
                    } else {
                        view! { <span></span> }.into_any()
                    }}
                </div>
            </Show>
        </div>
    }
}

pub fn render_chat_markdown(markdown: &str) -> Vec<AnyView> {
    let lines: Vec<&str> = markdown.replace("\r\n", "\n").lines().map(|_| "").collect();
    let _ = lines;
    let normalized = markdown.replace("\r\n", "\n");
    let raw_lines: Vec<&str> = normalized.lines().collect();
    let mut views: Vec<AnyView> = Vec::new();
    let mut i = 0usize;

    while i < raw_lines.len() {
        let trimmed = raw_lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code blocks (```mermaid or ```lang)
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            let lang = fence_rest.trim().to_string();
            let mut buf_lines = Vec::new();
            let mut closed = false;
            i += 1;
            while i < raw_lines.len() {
                if raw_lines[i].trim().starts_with("```") {
                    closed = true;
                    i += 1;
                    break;
                }
                buf_lines.push(raw_lines[i].to_string());
                i += 1;
            }
            let code_body = buf_lines.join("\n");
            if lang.eq_ignore_ascii_case("mermaid") {
                if closed {
                    views.push(view! { <MermaidSvg code=code_body /> }.into_any());
                } else {
                    views.push(view! { <OpenMermaidCard code=code_body /> }.into_any());
                }
            } else {
                views.push(view! { <CodeFenceBlock lang=lang code=code_body /> }.into_any());
            }
            continue;
        }

        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            views.push(view! { <hr class="chat-md-hr" /> }.into_any());
            i += 1;
            continue;
        }

        // Headings
        if trimmed.starts_with('#') {
            let hashes = trimmed.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&hashes) && trimmed.chars().nth(hashes) == Some(' ') {
                let text = trimmed[hashes + 1..].trim();
                let inlines = render_inline_markdown(text);
                let h_view = match hashes {
                    1 => view! { <h1 class="chat-md-h1">{inlines}</h1> }.into_any(),
                    2 => view! { <h2 class="chat-md-h2">{inlines}</h2> }.into_any(),
                    3 => view! { <h3 class="chat-md-h3">{inlines}</h3> }.into_any(),
                    _ => view! { <h4 class="chat-md-h4">{inlines}</h4> }.into_any(),
                };
                views.push(h_view);
                i += 1;
                continue;
            }
        }

        // GFM Table
        if is_pipe_row(trimmed) && i + 1 < raw_lines.len() && is_pipe_sep(raw_lines[i + 1]) {
            let headers = split_pipe(trimmed);
            i += 2;
            let mut rows = Vec::new();
            while i < raw_lines.len() && is_pipe_row(raw_lines[i]) {
                rows.push(split_pipe(raw_lines[i]));
                i += 1;
            }
            let ths: Vec<AnyView> = headers
                .iter()
                .map(|h| view! { <th>{render_inline_markdown(h)}</th> }.into_any())
                .collect();
            let trs: Vec<AnyView> = rows
                .iter()
                .map(|r| {
                    let tds: Vec<AnyView> = (0..headers.len())
                        .map(|ci| {
                            let cell = r.get(ci).map(String::as_str).unwrap_or("");
                            view! { <td>{render_inline_markdown(cell)}</td> }.into_any()
                        })
                        .collect();
                    view! { <tr>{tds}</tr> }.into_any()
                })
                .collect();
            views.push(
                view! {
                    <div class="chat-md-table-wrap">
                        <table class="chat-md-table">
                            <thead><tr>{ths}</tr></thead>
                            <tbody>{trs}</tbody>
                        </table>
                    </div>
                }
                .into_any(),
            );
            continue;
        }

        // Blockquote
        if trimmed.starts_with('>') {
            let mut q_lines = Vec::new();
            while i < raw_lines.len() {
                if let Some(rest) = raw_lines[i].trim().strip_prefix('>') {
                    q_lines.push(rest.trim_start().to_string());
                    i += 1;
                } else {
                    break;
                }
            }
            let q_text = q_lines.join(" ");
            views.push(
                view! {
                    <blockquote class="chat-md-quote">{render_inline_markdown(&q_text)}</blockquote>
                }
                .into_any(),
            );
            continue;
        }

        // Unordered list
        if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("• ") {
            let mut items = Vec::new();
            while i < raw_lines.len() {
                let t = raw_lines[i].trim();
                if let Some(rest) = t
                    .strip_prefix("- ")
                    .or_else(|| t.strip_prefix("* "))
                    .or_else(|| t.strip_prefix("• "))
                {
                    items.push(view! { <li>{render_inline_markdown(rest)}</li> }.into_any());
                    i += 1;
                } else {
                    break;
                }
            }
            views.push(view! { <ul class="chat-md-list">{items}</ul> }.into_any());
            continue;
        }

        // Ordered list
        if split_ordered(trimmed).is_some() {
            let mut items = Vec::new();
            while i < raw_lines.len() {
                let t = raw_lines[i].trim();
                if let Some(rest) = split_ordered(t) {
                    items.push(view! { <li>{render_inline_markdown(rest)}</li> }.into_any());
                    i += 1;
                } else {
                    break;
                }
            }
            views.push(view! { <ol class="chat-md-list">{items}</ol> }.into_any());
            continue;
        }

        // Paragraph
        let mut p_lines = vec![trimmed.to_string()];
        i += 1;
        while i < raw_lines.len() {
            let nxt = raw_lines[i].trim();
            if nxt.is_empty()
                || nxt.starts_with("```")
                || nxt.starts_with('#')
                || nxt.starts_with('>')
                || nxt == "---"
                || nxt == "***"
                || nxt.starts_with("- ")
                || nxt.starts_with("* ")
                || nxt.starts_with("• ")
                || is_pipe_row(nxt)
                || split_ordered(nxt).is_some()
            {
                break;
            }
            p_lines.push(nxt.to_string());
            i += 1;
        }
        let p_text = p_lines.join(" ");
        views.push(view! { <p class="chat-md-p">{render_inline_markdown(&p_text)}</p> }.into_any());
    }

    views
}

#[component]
fn OpenMermaidCard(code: String) -> impl IntoView {
    let i18n = use_i18n();
    view! {
        <div class="mermaid-container">
            <div class="mermaid-toolbar">
                <span class="mermaid-label">
                    <Icon kind=IconKind::GitBranch size=14 />
                    {tr!(i18n, "mermaid.rendering")}
                </span>
            </div>
            <pre class="mermaid-source-pre"><code>{code}</code></pre>
        </div>
    }
}

#[component]
fn CodeFenceBlock(lang: String, code: String) -> impl IntoView {
    let i18n = use_i18n();
    let copied = RwSignal::new(false);
    let code_copy = code.clone();
    let on_copy = move |_| {
        copy_text_to_clipboard(&code_copy);
        copied.set(true);
        spawn_local(async move {
            TimeoutFuture::new(1600).await;
            if copied.try_get_untracked().is_some() {
                copied.set(false);
            }
        });
    };
    let lang_label = if lang.is_empty() {
        "code".to_string()
    } else {
        lang
    };
    view! {
        <div class="chat-code-block">
            <div class="chat-code-header">
                <span class="text-xs text-muted">{lang_label}</span>
                <button type="button" class="btn btn-ghost btn-xs" on:click=on_copy>
                    {move || if copied.get() {
                        view! { <><Icon kind=IconKind::Check size=12 /> {tr!(i18n, "common.copied")}</> }.into_any()
                    } else {
                        view! { <Icon kind=IconKind::Copy size=12 /> }.into_any()
                    }}
                </button>
            </div>
            <pre class="chat-code-pre"><code>{code}</code></pre>
        </div>
    }
}

fn render_inline_markdown(input: &str) -> Vec<AnyView> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut i = 0;

    let flush = |buf: &mut String, out: &mut Vec<AnyView>| {
        if !buf.is_empty() {
            let s = std::mem::take(buf);
            out.push(view! { <span>{s}</span> }.into_any());
        }
    };

    while i < n {
        if chars[i] == '`' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '`') {
                flush(&mut buf, &mut out);
                let code_s: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                out.push(view! { <code class="chat-inline-code">{code_s}</code> }.into_any());
                i += 1 + rel_end + 1;
                continue;
            }
        }
        if i + 1 < n
            && ((chars[i] == '*' && chars[i + 1] == '*') || (chars[i] == '_' && chars[i + 1] == '_'))
        {
            let m = chars[i];
            if let Some(end_idx) = find_double(&chars, i + 2, m) {
                flush(&mut buf, &mut out);
                let inner: String = chars[i + 2..end_idx].iter().collect();
                out.push(view! { <strong>{inner}</strong> }.into_any());
                i = end_idx + 2;
                continue;
            }
        }
        if chars[i] == '*' && (i + 1 >= n || chars[i + 1] != '*') {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '*') {
                if rel_end > 0 {
                    flush(&mut buf, &mut out);
                    let inner: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                    out.push(view! { <em>{inner}</em> }.into_any());
                    i += 1 + rel_end + 1;
                    continue;
                }
            }
        }
        if chars[i] == '[' {
            if let Some(close_b) = chars[i + 1..].iter().position(|&c| c == ']') {
                let after_b = i + 1 + close_b + 1;
                if after_b < n && chars[after_b] == '(' {
                    if let Some(close_p) = chars[after_b + 1..].iter().position(|&c| c == ')') {
                        let label: String = chars[i + 1..i + 1 + close_b].iter().collect();
                        let url: String = chars[after_b + 1..after_b + 1 + close_p].iter().collect();
                        let url_trim = url.trim().to_string();
                        let url_low = url_trim.to_ascii_lowercase();
                        flush(&mut buf, &mut out);
                        if url_low.starts_with("https://")
                            || url_low.starts_with("http://")
                            || url_low.starts_with("mailto:")
                        {
                            out.push(
                                view! {
                                    <a href=url_trim target="_blank" rel="noopener noreferrer" class="chat-md-link">
                                        {label}
                                    </a>
                                }
                                .into_any(),
                            );
                        } else {
                            out.push(view! { <span>{label}</span> }.into_any());
                        }
                        i = after_b + 1 + close_p + 1;
                        continue;
                    }
                }
            }
        }
        buf.push(chars[i]);
        i += 1;
    }
    flush(&mut buf, &mut out);
    out
}

fn find_double(chars: &[char], start: usize, marker: char) -> Option<usize> {
    let mut i = start;
    while i + 1 < chars.len() {
        if chars[i] == marker && chars[i + 1] == marker {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_pipe_row(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.ends_with('|') && t.len() >= 3
}

fn is_pipe_sep(line: &str) -> bool {
    let t = line.trim();
    if !is_pipe_row(t) {
        return false;
    }
    split_pipe(t)
        .iter()
        .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':')) && c.contains('-'))
}

fn split_pipe(line: &str) -> Vec<String> {
    let t = line.trim();
    let inner = t.strip_prefix('|').unwrap_or(t);
    let inner = if inner.ends_with('|') && !inner.ends_with("\\|") {
        &inner[..inner.len() - 1]
    } else {
        inner
    };
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            cur.push('|');
            chars.next();
        } else if ch == '|' {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

fn split_ordered(trimmed: &str) -> Option<&str> {
    let dot = trimmed.find(". ")?;
    let num = &trimmed[..dot];
    if !num.is_empty() && num.len() <= 4 && num.chars().all(|c| c.is_ascii_digit()) {
        Some(trimmed[dot + 2..].trim())
    } else {
        None
    }
}

pub fn split_inline_think_blocks(content: &str) -> (Vec<String>, String) {
    let mut thinks = Vec::new();
    let mut visible = String::new();
    let mut rest = content;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(start) = lower.find("<think>") else {
            visible.push_str(rest);
            break;
        };
        visible.push_str(&rest[..start]);
        let after_open = &rest[start + 7..];
        let after_low = after_open.to_ascii_lowercase();
        if let Some(end) = after_low.find("</think>") {
            let t = after_open[..end].trim();
            if !t.is_empty() {
                thinks.push(t.to_string());
            }
            rest = &after_open[end + 8..];
        } else {
            let t = after_open.trim();
            if !t.is_empty() {
                thinks.push(t.to_string());
            }
            break;
        }
    }
    (thinks, visible.trim().to_string())
}
