use crate::api::copy_text_to_clipboard;
use crate::i18n::use_i18n;
use crate::icons::{Icon, IconKind};
use axiom_shared::mermaid::{
    parse_and_layout, EdgeStyle, FlowchartLayout, MermaidLayout, NodeShape, SequenceLayout,
};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};
use wasm_bindgen_futures::spawn_local;

static MERMAID_UID: AtomicU64 = AtomicU64::new(1);

#[component]
pub fn MermaidSvg(code: String) -> impl IntoView {
    let i18n = use_i18n();
    let show_source = RwSignal::new(false);
    let copied = RwSignal::new(false);
    let uid = MERMAID_UID.fetch_add(1, Ordering::Relaxed);
    let arrow_id = format!("axiom-arrow-{uid}");
    let arrow_open_id = format!("axiom-arrow-open-{uid}");

    let parsed = parse_and_layout(&code);
    let code_copy = code.clone();
    let code_src = code.clone();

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

    view! {
        <div class="mermaid-container">
            <div class="mermaid-toolbar">
                <span class="mermaid-label">
                    <Icon kind=IconKind::GitBranch size=14 />
                    {tr!(i18n, "mermaid.diagramLabel")}
                </span>
                <div class="flex items-center gap-1">
                    {if parsed.is_ok() {
                        view! {
                            <button
                                type="button"
                                class="btn btn-ghost btn-xs"
                                on:click=move |_| show_source.update(|v| *v = !*v)
                            >
                                <Icon kind=IconKind::Code size=13 />
                                {move || if show_source.get() { i18n.t("mermaid.showDiagram") } else { i18n.t("mermaid.showSource") }}
                            </button>
                        }.into_any()
                    } else {
                        view! { <span></span> }.into_any()
                    }}
                    <button
                        type="button"
                        class="btn btn-ghost btn-xs"
                        on:click=on_copy
                        title=move || i18n.t("mermaid.copySource")
                    >
                        {move || if copied.get() {
                            view! { <><Icon kind=IconKind::Check size=13 /> {tr!(i18n, "common.copied")}</> }.into_any()
                        } else {
                            view! { <><Icon kind=IconKind::Copy size=13 /> {tr!(i18n, "mermaid.copySource")}</> }.into_any()
                        }}
                    </button>
                </div>
            </div>

            {match parsed {
                Ok(layout) => {
                    let src_fallback = code_src.clone();
                    view! {
                        <div>
                            <Show
                                when=move || !show_source.get()
                                fallback=move || view! {
                                    <pre class="mermaid-source-pre"><code>{src_fallback.clone()}</code></pre>
                                }
                            >
                                <div class="mermaid-svg-scroll">
                                    {render_mermaid_layout_view(&layout, &arrow_id, &arrow_open_id)}
                                </div>
                            </Show>
                        </div>
                    }.into_any()
                }
                Err(_) => view! {
                    <div class="mermaid-fallback">
                        <div class="mermaid-fallback-notice">
                            <Icon kind=IconKind::AlertTriangle size=13 />
                            <span>{tr!(i18n, "mermaid.parseFallback")}</span>
                        </div>
                        <pre class="mermaid-source-pre"><code>{code_src}</code></pre>
                    </div>
                }.into_any(),
            }}
        </div>
    }
}

fn render_mermaid_layout_view(
    layout: &MermaidLayout,
    arrow_id: &str,
    arrow_open_id: &str,
) -> AnyView {
    match layout {
        MermaidLayout::Flowchart(flow) => render_flowchart_view(flow, arrow_id, arrow_open_id),
        MermaidLayout::Sequence(seq) => render_sequence_view(seq, arrow_id, arrow_open_id),
    }
}

fn render_flowchart_view(flow: &FlowchartLayout, arrow_id: &str, arrow_open_id: &str) -> AnyView {
    let vb = format!("0 0 {:.0} {:.0}", flow.width, flow.height);
    let max_w_style = format!(
        "max-width: {:.0}px; height: auto; display: block; margin: 0 auto;",
        flow.width
    );
    let arrow_url = format!("url(#{arrow_id})");
    let arrow_id_s = arrow_id.to_string();
    let arrow_open_id_s = arrow_open_id.to_string();

    let sg_views: Vec<AnyView> = flow
        .subgraphs
        .iter()
        .map(|sg| {
            let x = format!("{:.1}", sg.x);
            let y = format!("{:.1}", sg.y);
            let w = format!("{:.1}", sg.width);
            let h = format!("{:.1}", sg.height);
            let tx = format!("{:.1}", sg.x + 12.0);
            let ty = format!("{:.1}", sg.y + 19.0);
            let title = sg.title.clone();
            view! {
                <g class="mermaid-subgraph">
                    <rect
                        x=x y=y width=w height=h rx="10" ry="10"
                        fill="var(--bg-secondary)"
                        stroke="var(--border-color)"
                        stroke-width="1.5"
                        stroke-dasharray="6,3"
                    />
                    <text x=tx y=ty font-size="12" font-weight="600" fill="var(--text-secondary)">
                        {title}
                    </text>
                </g>
            }
            .into_any()
        })
        .collect();

    let edge_views: Vec<AnyView> = flow
        .edges
        .iter()
        .map(|e| {
            let d = e.path_d.clone();
            let sw = match e.style {
                EdgeStyle::ThickArrow => "2.8",
                EdgeStyle::DottedArrow => "1.6",
                EdgeStyle::SolidArrow | EdgeStyle::SolidLine => "1.7",
            };
            let dash = if matches!(e.style, EdgeStyle::DottedArrow) {
                "5,4"
            } else {
                ""
            };
            let marker = if e.has_arrow {
                arrow_url.clone()
            } else {
                String::new()
            };
            let label_view = if let Some(ref lbl) = e.label {
                let rx = format!("{:.1}", e.label_x - e.label_w / 2.0);
                let ry = format!("{:.1}", e.label_y - e.label_h / 2.0);
                let rw = format!("{:.1}", e.label_w);
                let rh = format!("{:.1}", e.label_h);
                let lx = format!("{:.1}", e.label_x);
                let ly = format!("{:.1}", e.label_y);
                let txt = lbl.clone();
                view! {
                    <g class="mermaid-edge-label">
                        <rect
                            x=rx y=ry width=rw height=rh rx="5" ry="5"
                            fill="var(--bg-primary)" stroke="var(--border-color)" stroke-width="1"
                        />
                        <text
                            x=lx y=ly text-anchor="middle" dominant-baseline="central"
                            font-size="11.5" fill="var(--text-secondary)"
                        >
                            {txt}
                        </text>
                    </g>
                }
                .into_any()
            } else {
                view! { <g></g> }.into_any()
            };
            view! {
                <g>
                    <path
                        d=d fill="none" stroke="var(--accent-primary)"
                        stroke-width=sw stroke-dasharray=dash marker-end=marker
                    />
                    {label_view}
                </g>
            }
            .into_any()
        })
        .collect();

    let node_views: Vec<AnyView> = flow
        .nodes
        .iter()
        .map(|n| {
            let cx = n.x + n.width / 2.0;
            let cy = n.y + n.height / 2.0;
            let shape_view = match n.shape {
                NodeShape::Rect => view! {
                    <rect
                        x=format!("{:.1}", n.x) y=format!("{:.1}", n.y)
                        width=format!("{:.1}", n.width) height=format!("{:.1}", n.height)
                        rx="6" ry="6" fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6"
                    />
                }
                .into_any(),
                NodeShape::Rounded => view! {
                    <rect
                        x=format!("{:.1}", n.x) y=format!("{:.1}", n.y)
                        width=format!("{:.1}", n.width) height=format!("{:.1}", n.height)
                        rx="16" ry="16" fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6"
                    />
                }
                .into_any(),
                NodeShape::Circle => view! {
                    <ellipse
                        cx=format!("{cx:.1}") cy=format!("{cy:.1}")
                        rx=format!("{:.1}", n.width / 2.0) ry=format!("{:.1}", n.height / 2.0)
                        fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6"
                    />
                }
                .into_any(),
                NodeShape::Diamond => {
                    let pts = format!(
                        "{cx:.1},{:.1} {:.1},{cy:.1} {cx:.1},{:.1} {:.1},{cy:.1}",
                        n.y,
                        n.x + n.width,
                        n.y + n.height,
                        n.x
                    );
                    view! {
                        <polygon
                            points=pts fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6"
                        />
                    }
                    .into_any()
                }
                NodeShape::Cylinder => {
                    let ry = 8.0f64;
                    let rx = n.width / 2.0;
                    let top_y = n.y + ry;
                    let bot_y = n.y + n.height - ry;
                    let right_x = n.x + n.width;
                    let body_d = format!(
                        "M {:.1} {top_y:.1} L {:.1} {bot_y:.1} A {rx:.1} {ry:.1} 0 0 0 {right_x:.1} {bot_y:.1} L {right_x:.1} {top_y:.1}",
                        n.x, n.x
                    );
                    view! {
                        <g>
                            <path d=body_d fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6" />
                            <ellipse
                                cx=format!("{cx:.1}") cy=format!("{top_y:.1}")
                                rx=format!("{rx:.1}") ry=format!("{ry:.1}")
                                fill="var(--bg-tertiary)" stroke="var(--border-color)" stroke-width="1.6"
                            />
                        </g>
                    }
                    .into_any()
                }
            };

            let line_count = n.label_lines.len() as f64;
            let line_h = 17.0;
            let start_y = cy - ((line_count - 1.0) * line_h) / 2.0;
            let tspans: Vec<AnyView> = n
                .label_lines
                .iter()
                .enumerate()
                .map(|(idx, line)| {
                    let ly = format!("{:.1}", start_y + (idx as f64) * line_h);
                    let lx = format!("{cx:.1}");
                    let t = line.clone();
                    view! { <tspan x=lx y=ly>{t}</tspan> }.into_any()
                })
                .collect();

            view! {
                <g class="mermaid-node">
                    {shape_view}
                    <text
                        text-anchor="middle" dominant-baseline="central"
                        font-size="13" font-weight="500" fill="var(--text-primary)"
                    >
                        {tspans}
                    </text>
                </g>
            }
            .into_any()
        })
        .collect();

    view! {
        <svg
            xmlns="http://www.w3.org/2000/svg"
            viewBox=vb
            width="100%"
            style=max_w_style
            role="img"
            aria-label="Mermaid Flowchart"
        >
            <defs>
                <marker
                    id=arrow_id_s viewBox="0 0 10 10" refX="9" refY="5"
                    markerWidth="7" markerHeight="7" orient="auto-start-reverse"
                >
                    <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--accent-primary)" />
                </marker>
                <marker
                    id=arrow_open_id_s viewBox="0 0 10 10" refX="9" refY="5"
                    markerWidth="7" markerHeight="7" orient="auto-start-reverse"
                >
                    <path d="M 1 1 L 9 5 L 1 9" fill="none" stroke="var(--accent-primary)" stroke-width="1.6" />
                </marker>
            </defs>
            {sg_views}
            {edge_views}
            {node_views}
        </svg>
    }
    .into_any()
}

fn render_sequence_view(seq: &SequenceLayout, arrow_id: &str, arrow_open_id: &str) -> AnyView {
    let vb = format!("0 0 {:.0} {:.0}", seq.width, seq.height);
    let max_w_style = format!(
        "max-width: {:.0}px; height: auto; display: block; margin: 0 auto;",
        seq.width
    );
    let arrow_url = format!("url(#{arrow_id})");
    let arrow_open_url = format!("url(#{arrow_open_id})");
    let arrow_id_s = arrow_id.to_string();
    let arrow_open_id_s = arrow_open_id.to_string();

    let block_views: Vec<AnyView> = seq
        .blocks
        .iter()
        .map(|b| {
            let x = format!("{:.1}", b.x);
            let y = format!("{:.1}", b.y);
            let w = format!("{:.1}", b.width);
            let h = format!("{:.1}", b.height);
            let kx = format!("{:.1}", b.x + 8.0);
            let ky = format!("{:.1}", b.y + 14.0);
            let lx = format!("{:.1}", b.x + 66.0);
            let kind = b.kind.to_ascii_uppercase();
            let lbl = b.label.clone();
            let divs: Vec<AnyView> = b
                .dividers
                .iter()
                .map(|d| {
                    let x1 = format!("{:.1}", b.x);
                    let x2 = format!("{:.1}", b.x + b.width);
                    let dy = format!("{:.1}", d.y);
                    let tx = format!("{:.1}", b.x + 10.0);
                    let ty = format!("{:.1}", d.y + 15.0);
                    let d_lbl = format!("[{}]", d.label);
                    view! {
                        <g>
                            <line x1=x1 y1=dy.clone() x2=x2 y2=dy stroke="var(--border-color)" stroke-width="1.2" stroke-dasharray="4,4" />
                            <text x=tx y=ty font-size="11" fill="var(--text-secondary)">{d_lbl}</text>
                        </g>
                    }
                    .into_any()
                })
                .collect();
            view! {
                <g class="mermaid-seq-block">
                    <rect
                        x=x.clone() y=y.clone() width=w height=h rx="6" ry="6"
                        fill="var(--bg-secondary)" fill-opacity="0.45"
                        stroke="var(--border-color)" stroke-width="1.4" stroke-dasharray="5,3"
                    />
                    <rect
                        x=x y=y width="58" height="20" rx="4" ry="4"
                        fill="var(--bg-tertiary)" stroke="var(--border-color)" stroke-width="1"
                    />
                    <text x=kx y=ky.clone() font-size="11" font-weight="700" fill="var(--accent-primary)">{kind}</text>
                    <text x=lx y=ky font-size="11.5" fill="var(--text-secondary)">{lbl}</text>
                    {divs}
                </g>
            }
            .into_any()
        })
        .collect();

    let participant_views: Vec<AnyView> = seq
        .participants
        .iter()
        .map(|p| {
            let cx = format!("{:.1}", p.center_x);
            let bx = format!("{:.1}", p.center_x - p.box_width / 2.0);
            let bw = format!("{:.1}", p.box_width);
            let bh = format!("{:.1}", p.box_height);
            let rx = if p.is_actor { "18" } else { "6" };
            let lt = format!("{:.1}", seq.lifeline_top_y);
            let lb = format!("{:.1}", seq.lifeline_bottom_y);

            let make_box = |y: f64| {
                let cy = y + p.box_height / 2.0;
                let line_h = 15.5;
                let sy = cy - ((p.label_lines.len() as f64 - 1.0) * line_h) / 2.0;
                let tspans: Vec<AnyView> = p
                    .label_lines
                    .iter()
                    .enumerate()
                    .map(|(idx, line)| {
                        let ly = format!("{:.1}", sy + (idx as f64) * line_h);
                        let t = line.clone();
                        view! { <tspan x=cx.clone() y=ly>{t}</tspan> }.into_any()
                    })
                    .collect();
                view! {
                    <g class="mermaid-participant">
                        <rect
                            x=bx.clone() y=format!("{y:.1}") width=bw.clone() height=bh.clone()
                            rx=rx ry=rx fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6"
                        />
                        <text
                            text-anchor="middle" dominant-baseline="central"
                            font-size="13" font-weight="600" fill="var(--text-primary)"
                        >
                            {tspans}
                        </text>
                    </g>
                }
                .into_any()
            };

            let top_box = make_box(p.top_y);
            let bot_box = make_box(p.bottom_y);
            view! {
                <g>
                    <line
                        x1=cx.clone() y1=lt x2=cx.clone() y2=lb
                        stroke="var(--border-color)" stroke-width="1.4" stroke-dasharray="5,5"
                    />
                    {top_box}
                    {bot_box}
                </g>
            }
            .into_any()
        })
        .collect();

    let message_views: Vec<AnyView> = seq
        .messages
        .iter()
        .map(|m| {
            let dash = if m.dashed { "6,4" } else { "" };
            let marker = if m.filled_arrow {
                arrow_url.clone()
            } else {
                arrow_open_url.clone()
            };
            if m.is_self {
                let x = m.from_x;
                let y = m.y;
                let d = format!(
                    "M {x:.1} {y:.1} L {:.1} {y:.1} L {:.1} {:.1} L {x:.1} {:.1}",
                    x + 44.0,
                    x + 44.0,
                    y + 26.0,
                    y + 26.0
                );
                let labels: Vec<AnyView> = m
                    .label_lines
                    .iter()
                    .enumerate()
                    .map(|(idx, line)| {
                        let lx = format!("{:.1}", x + 52.0);
                        let ly = format!("{:.1}", y + 12.0 + (idx as f64) * 15.0);
                        let t = line.clone();
                        view! { <text x=lx y=ly font-size="12" fill="var(--text-primary)">{t}</text> }.into_any()
                    })
                    .collect();
                view! {
                    <g>
                        <path
                            d=d fill="none" stroke="var(--accent-primary)"
                            stroke-width="1.7" stroke-dasharray=dash marker-end=marker
                        />
                        {labels}
                    </g>
                }
                .into_any()
            } else {
                let mid_x = format!("{:.1}", (m.from_x + m.to_x) / 2.0);
                let y_str = format!("{:.1}", m.y);
                let labels: Vec<AnyView> = m
                    .label_lines
                    .iter()
                    .enumerate()
                    .map(|(idx, line)| {
                        let ly = format!("{:.1}", m.y - 8.0 - ((m.label_lines.len() - 1 - idx) as f64) * 15.0);
                        let t = line.clone();
                        view! {
                            <text x=mid_x.clone() y=ly text-anchor="middle" font-size="12" fill="var(--text-primary)">{t}</text>
                        }
                        .into_any()
                    })
                    .collect();
                view! {
                    <g>
                        <line
                            x1=format!("{:.1}", m.from_x) y1=y_str.clone()
                            x2=format!("{:.1}", m.to_x) y2=y_str
                            stroke="var(--accent-primary)" stroke-width="1.7"
                            stroke-dasharray=dash marker-end=marker
                        />
                        {labels}
                    </g>
                }
                .into_any()
            }
        })
        .collect();

    let note_views: Vec<AnyView> = seq
        .notes
        .iter()
        .map(|note| {
            let cx = format!("{:.1}", note.x + note.width / 2.0);
            let tspans: Vec<AnyView> = note
                .lines
                .iter()
                .enumerate()
                .map(|(idx, line)| {
                    let ly = format!("{:.1}", note.y + 18.0 + (idx as f64) * 16.0);
                    let t = line.clone();
                    view! { <tspan x=cx.clone() y=ly>{t}</tspan> }.into_any()
                })
                .collect();
            view! {
                <g class="mermaid-note">
                    <rect
                        x=format!("{:.1}", note.x) y=format!("{:.1}", note.y)
                        width=format!("{:.1}", note.width) height=format!("{:.1}", note.height)
                        rx="4" ry="4" fill="var(--bg-tertiary)" stroke="var(--border-color)" stroke-width="1.3"
                    />
                    <text text-anchor="middle" font-size="11.5" fill="var(--text-secondary)">
                        {tspans}
                    </text>
                </g>
            }
            .into_any()
        })
        .collect();

    view! {
        <svg
            xmlns="http://www.w3.org/2000/svg"
            viewBox=vb
            width="100%"
            style=max_w_style
            role="img"
            aria-label="Mermaid Sequence Diagram"
        >
            <defs>
                <marker
                    id=arrow_id_s viewBox="0 0 10 10" refX="9" refY="5"
                    markerWidth="7" markerHeight="7" orient="auto-start-reverse"
                >
                    <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--accent-primary)" />
                </marker>
                <marker
                    id=arrow_open_id_s viewBox="0 0 10 10" refX="9" refY="5"
                    markerWidth="7" markerHeight="7" orient="auto-start-reverse"
                >
                    <path d="M 1 1 L 9 5 L 1 9" fill="none" stroke="var(--accent-primary)" stroke-width="1.6" />
                </marker>
            </defs>
            {block_views}
            {participant_views}
            {message_views}
            {note_views}
        </svg>
    }
    .into_any()
}
