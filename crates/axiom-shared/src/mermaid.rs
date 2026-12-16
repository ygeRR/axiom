use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MermaidError {
    pub message: String,
}

impl std::fmt::Display for MermaidError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MermaidError {}

impl MermaidError {
    fn new(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowDirection {
    TopDown,
    BottomTop,
    LeftRight,
    RightLeft,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeShape {
    Rect,
    Rounded,
    Circle,
    Diamond,
    Cylinder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeStyle {
    SolidArrow,
    SolidLine,
    DottedArrow,
    ThickArrow,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlowNodeLayout {
    pub id: String,
    pub label_lines: Vec<String>,
    pub shape: NodeShape,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlowEdgeLayout {
    pub from: String,
    pub to: String,
    pub label: Option<String>,
    pub style: EdgeStyle,
    pub path_d: String,
    pub label_x: f64,
    pub label_y: f64,
    pub label_w: f64,
    pub label_h: f64,
    pub has_arrow: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubgraphLayout {
    pub id: String,
    pub title: String,
    pub depth: usize,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlowchartLayout {
    pub direction: FlowDirection,
    pub width: f64,
    pub height: f64,
    pub subgraphs: Vec<SubgraphLayout>,
    pub nodes: Vec<FlowNodeLayout>,
    pub edges: Vec<FlowEdgeLayout>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeqParticipantLayout {
    pub id: String,
    pub label_lines: Vec<String>,
    pub is_actor: bool,
    pub center_x: f64,
    pub box_width: f64,
    pub top_y: f64,
    pub bottom_y: f64,
    pub box_height: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeqMessageLayout {
    pub from_x: f64,
    pub to_x: f64,
    pub y: f64,
    pub label_lines: Vec<String>,
    pub dashed: bool,
    pub filled_arrow: bool,
    pub is_self: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeqNoteLayout {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeqBlockDivider {
    pub y: f64,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeqBlockLayout {
    pub kind: String,
    pub label: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub dividers: Vec<SeqBlockDivider>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SequenceLayout {
    pub width: f64,
    pub height: f64,
    pub lifeline_top_y: f64,
    pub lifeline_bottom_y: f64,
    pub participants: Vec<SeqParticipantLayout>,
    pub blocks: Vec<SeqBlockLayout>,
    pub messages: Vec<SeqMessageLayout>,
    pub notes: Vec<SeqNoteLayout>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MermaidLayout {
    Flowchart(FlowchartLayout),
    Sequence(SequenceLayout),
}

impl MermaidLayout {
    pub fn dimensions(&self) -> (f64, f64) {
        match self {
            Self::Flowchart(f) => (f.width, f.height),
            Self::Sequence(s) => (s.width, s.height),
        }
    }

    pub fn to_svg_string(&self) -> String {
        render_layout_to_svg_string(self)
    }
}

pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

pub fn parse_and_layout(source: &str) -> Result<MermaidLayout, MermaidError> {
    let lines = preprocess_lines(source);
    let Some((first_idx, header)) = lines.iter().enumerate().find(|(_, l)| !l.is_empty()) else {
        return Err(MermaidError::new("Empty Mermaid diagram"));
    };

    let lower = header.to_ascii_lowercase();
    if lower == "sequencediagram" || lower.starts_with("sequencediagram ") {
        let seq = parse_and_layout_sequence(&lines[first_idx + 1..])?;
        Ok(MermaidLayout::Sequence(seq))
    } else if lower.starts_with("flowchart") || lower.starts_with("graph") {
        let dir = parse_flow_direction(header);
        let flow = parse_and_layout_flowchart(dir, &lines[first_idx + 1..])?;
        Ok(MermaidLayout::Flowchart(flow))
    } else {
        Err(MermaidError::new(format!(
            "Unsupported Mermaid diagram header: '{header}'"
        )))
    }
}

pub fn to_svg_string(source: &str) -> Result<String, MermaidError> {
    let layout = parse_and_layout(source)?;
    Ok(layout.to_svg_string())
}

fn preprocess_lines(source: &str) -> Vec<String> {
    let normalized = source.replace("\r\n", "\n").replace('\r', "\n");
    let mut raw_lines: Vec<&str> = normalized.lines().collect();

    // Strip optional YAML frontmatter --- ... ---
    if let Some(first_non_empty) = raw_lines.iter().position(|l| !l.trim().is_empty()) {
        if raw_lines[first_non_empty].trim() == "---" {
            if let Some(rel_end) = raw_lines[first_non_empty + 1..]
                .iter()
                .position(|l| l.trim() == "---")
            {
                let end_idx = first_non_empty + 1 + rel_end;
                raw_lines = raw_lines[end_idx + 1..].to_vec();
            }
        }
    }

    let mut out = Vec::new();
    let mut in_init_directive = false;
    for raw in raw_lines {
        let mut s = raw.trim().to_string();
        if in_init_directive {
            if let Some(end) = s.find("}%%") {
                s = s[end + 3..].trim().to_string();
                in_init_directive = false;
            } else {
                continue;
            }
        }
        if let Some(start) = s.find("%%{") {
            if let Some(rel_end) = s[start + 3..].find("}%%") {
                let before = s[..start].trim();
                let after = s[start + 3 + rel_end + 3..].trim();
                s = format!("{before} {after}").trim().to_string();
            } else {
                s = s[..start].trim().to_string();
                in_init_directive = true;
            }
        }
        if let Some(comment_idx) = find_line_comment(&s) {
            s = s[..comment_idx].trim().to_string();
        }
        // Split semicolon-separated statements when not inside quotes
        for part in split_statements_outside_quotes(&s) {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

fn find_line_comment(s: &str) -> Option<usize> {
    let mut in_dq = false;
    let mut in_sq = false;
    for (i, ch) in s.char_indices() {
        if ch == '"' && !in_sq {
            in_dq = !in_dq;
        } else if ch == '\'' && !in_dq {
            in_sq = !in_sq;
        } else if !in_dq && !in_sq && s[i..].starts_with("%%") {
            return Some(i);
        }
    }
    None
}

fn split_statements_outside_quotes(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_dq = false;
    let mut depth_paren = 0i32;
    let mut depth_brack = 0i32;
    let mut depth_brace = 0i32;
    for ch in s.chars() {
        match ch {
            '"' => {
                in_dq = !in_dq;
                current.push(ch);
            }
            '(' if !in_dq => {
                depth_paren += 1;
                current.push(ch);
            }
            ')' if !in_dq => {
                depth_paren = (depth_paren - 1).max(0);
                current.push(ch);
            }
            '[' if !in_dq => {
                depth_brack += 1;
                current.push(ch);
            }
            ']' if !in_dq => {
                depth_brack = (depth_brack - 1).max(0);
                current.push(ch);
            }
            '{' if !in_dq => {
                depth_brace += 1;
                current.push(ch);
            }
            '}' if !in_dq => {
                depth_brace = (depth_brace - 1).max(0);
                current.push(ch);
            }
            ';' if !in_dq && depth_paren == 0 && depth_brack == 0 && depth_brace == 0 => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

fn parse_flow_direction(header: &str) -> FlowDirection {
    let tokens: Vec<&str> = header.split_whitespace().collect();
    if tokens.len() >= 2 {
        match tokens[1].to_ascii_uppercase().as_str() {
            "LR" => FlowDirection::LeftRight,
            "RL" => FlowDirection::RightLeft,
            "BT" => FlowDirection::BottomTop,
            "TD" | "TB" => FlowDirection::TopDown,
            _ => FlowDirection::TopDown,
        }
    } else {
        FlowDirection::TopDown
    }
}

fn split_label_lines(raw: &str) -> Vec<String> {
    let mut s = raw.trim().to_string();
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s = s[1..s.len() - 1].to_string();
    }
    let normalized = s
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<BR/>", "\n")
        .replace("<br>", "\n")
        .replace("<BR>", "\n")
        .replace("\\n", "\n");
    let lines: Vec<String> = normalized
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

fn estimate_text_width(text: &str, font_size: f64) -> f64 {
    let mut units = 0.0f64;
    for ch in text.chars() {
        let factor = if ch.is_whitespace() || "ilIıİ.,:;|!'`".contains(ch) {
            0.34
        } else if "mwMW@%&ÖÜĞŞÇ".contains(ch) || ch.is_uppercase() {
            0.72
        } else if ch.is_ascii_digit() {
            0.56
        } else {
            0.58
        };
        units += factor;
    }
    units * font_size
}

fn push_wrapped_word(word: &str, max_chars: usize, out: &mut Vec<String>, current: &mut String) {
    if word.chars().count() <= max_chars {
        current.push_str(word);
    } else {
        // Hard-split very long token at char boundaries
        let mut chunk = String::new();
        for ch in word.chars() {
            if chunk.chars().count() >= max_chars {
                out.push(std::mem::take(&mut chunk));
            }
            chunk.push(ch);
        }
        *current = chunk;
    }
}

fn wrap_label_lines(lines: &[String], max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    for line in lines {
        if line.chars().count() <= max_chars {
            out.push(line.clone());
            continue;
        }
        let mut current = String::new();
        for word in line.split_whitespace() {
            let w_len = word.chars().count();
            let c_len = current.chars().count();
            if current.is_empty() {
                push_wrapped_word(word, max_chars, &mut out, &mut current);
            } else if c_len + 1 + w_len <= max_chars {
                current.push(' ');
                current.push_str(word);
            } else {
                out.push(std::mem::take(&mut current));
                push_wrapped_word(word, max_chars, &mut out, &mut current);
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

// ── Flowchart Parser & Layered Layout ─────────────────────────────────────────

#[derive(Debug, Clone)]
struct ParsedFlowNode {
    id: String,
    label: String,
    explicit_label: bool,
    shape: NodeShape,
    order: usize,
}

#[derive(Debug, Clone)]
struct ParsedFlowEdge {
    from: String,
    to: String,
    label: Option<String>,
    style: EdgeStyle,
}

#[derive(Debug, Clone)]
struct ParsedSubgraph {
    id: String,
    title: String,
    depth: usize,
    node_ids: Vec<String>,
}

fn is_ignored_flow_directive(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.starts_with("style ")
        || lower.starts_with("classdef ")
        || lower.starts_with("class ")
        || lower.starts_with("click ")
        || lower.starts_with("linkstyle ")
        || lower.starts_with("direction ")
        || lower.starts_with("accTitle:")
        || lower.starts_with("accDescr:")
}

fn parse_node_expr(raw: &str) -> Result<(String, Option<(NodeShape, String)>), MermaidError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(MermaidError::new("Empty node identifier"));
    }

    // Find first shape delimiter outside quotes
    let mut delim_idx = None;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if !in_quotes && matches!(ch, '[' | '(' | '{') {
            delim_idx = Some(idx);
            break;
        }
    }

    let Some(idx) = delim_idx else {
        let id = s.trim_matches('"').to_string();
        if id.is_empty() {
            return Err(MermaidError::new("Empty bare node identifier"));
        }
        return Ok((id, None));
    };

    let id = s[..idx].trim().trim_matches('"').to_string();
    if id.is_empty() {
        return Err(MermaidError::new(format!("Missing node ID before shape in '{s}'")));
    }
    let rest = s[idx..].trim();

    if let Some(inner) = rest.strip_prefix("[(").and_then(|x| x.strip_suffix(")]")) {
        return Ok((id, Some((NodeShape::Cylinder, inner.trim().to_string()))));
    }
    if let Some(inner) = rest.strip_prefix("((").and_then(|x| x.strip_suffix("))")) {
        return Ok((id, Some((NodeShape::Circle, inner.trim().to_string()))));
    }
    if let Some(inner) = rest.strip_prefix("([").and_then(|x| x.strip_suffix("])")) {
        return Ok((id, Some((NodeShape::Rounded, inner.trim().to_string()))));
    }
    if let Some(inner) = rest.strip_prefix("[[").and_then(|x| x.strip_suffix("]]")) {
        return Ok((id, Some((NodeShape::Rect, inner.trim().to_string()))));
    }
    if let Some(inner) = rest.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        return Ok((id, Some((NodeShape::Rect, inner.trim().to_string()))));
    }
    if let Some(inner) = rest.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        return Ok((id, Some((NodeShape::Rounded, inner.trim().to_string()))));
    }
    if let Some(inner) = rest.strip_prefix('{').and_then(|x| x.strip_suffix('}')) {
        return Ok((id, Some((NodeShape::Diamond, inner.trim().to_string()))));
    }

    Err(MermaidError::new(format!("Unclosed or unsupported node shape in '{s}'")))
}

fn find_next_edge_op(s: &str) -> Option<(usize, usize, EdgeStyle, Option<String>)> {
    let mut in_dq = false;
    let mut paren = 0i32;
    let mut brack = 0i32;
    let mut brace = 0i32;

    for (i, ch) in s.char_indices() {
        if ch == '"' {
            in_dq = !in_dq;
            continue;
        }
        if !in_dq {
            match ch {
                '(' => {
                    paren += 1;
                    continue;
                }
                ')' => {
                    paren = (paren - 1).max(0);
                    continue;
                }
                '[' => {
                    brack += 1;
                    continue;
                }
                ']' => {
                    brack = (brack - 1).max(0);
                    continue;
                }
                '{' => {
                    brace += 1;
                    continue;
                }
                '}' => {
                    brace = (brace - 1).max(0);
                    continue;
                }
                _ => {}
            }
        }

        if !in_dq && paren == 0 && brack == 0 && brace == 0 {
            let rem = &s[i..];

            // Inline label forms: -- label --> , -- label --- , -. label .-> , == label ==>
            if let Some(after_dash) = rem.strip_prefix("-- ") {
                if let Some(end_arrow) = after_dash.find("-->") {
                    let lbl = after_dash[..end_arrow].trim();
                    if !lbl.is_empty() && !lbl.contains("--") {
                        return Some((
                            i,
                            i + 3 + end_arrow + 3,
                            EdgeStyle::SolidArrow,
                            Some(lbl.to_string()),
                        ));
                    }
                }
                if let Some(end_line) = after_dash.find("---") {
                    let lbl = after_dash[..end_line].trim();
                    if !lbl.is_empty() && !lbl.contains("--") {
                        return Some((
                            i,
                            i + 3 + end_line + 3,
                            EdgeStyle::SolidLine,
                            Some(lbl.to_string()),
                        ));
                    }
                }
            }
            if rem.starts_with("-. ") || rem.starts_with("-.") {
                if let Some(after) = rem.strip_prefix("-.->") {
                    if let Some((lbl, extra)) = parse_pipe_label(after) {
                        return Some((i, i + 4 + extra, EdgeStyle::DottedArrow, Some(lbl)));
                    }
                    return Some((i, i + 4, EdgeStyle::DottedArrow, None));
                }
                if let Some(end_dot) = rem[2..].find(".->") {
                    let lbl = rem[2..2 + end_dot].trim();
                    if !lbl.is_empty() {
                        return Some((
                            i,
                            i + 2 + end_dot + 3,
                            EdgeStyle::DottedArrow,
                            Some(lbl.to_string()),
                        ));
                    }
                }
            }
            if let Some(after) = rem.strip_prefix("==>") {
                if let Some((lbl, extra)) = parse_pipe_label(after) {
                    return Some((i, i + 3 + extra, EdgeStyle::ThickArrow, Some(lbl)));
                }
                return Some((i, i + 3, EdgeStyle::ThickArrow, None));
            }
            if let Some(after_eq) = rem.strip_prefix("== ") {
                if let Some(end_thick) = after_eq.find("==>") {
                    let lbl = after_eq[..end_thick].trim();
                    if !lbl.is_empty() {
                        return Some((
                            i,
                            i + 3 + end_thick + 3,
                            EdgeStyle::ThickArrow,
                            Some(lbl.to_string()),
                        ));
                    }
                }
            }
            if let Some(after) = rem.strip_prefix("-->") {
                if let Some((lbl, extra)) = parse_pipe_label(after) {
                    return Some((i, i + 3 + extra, EdgeStyle::SolidArrow, Some(lbl)));
                }
                return Some((i, i + 3, EdgeStyle::SolidArrow, None));
            }
            if let Some(after) = rem.strip_prefix("---") {
                if let Some((lbl, extra)) = parse_pipe_label(after) {
                    return Some((i, i + 3 + extra, EdgeStyle::SolidLine, Some(lbl)));
                }
                return Some((i, i + 3, EdgeStyle::SolidLine, None));
            }
        }
    }
    None
}

fn parse_pipe_label(after: &str) -> Option<(String, usize)> {
    let trimmed = after.trim_start();
    let ws = after.len() - trimmed.len();
    if let Some(rest) = trimmed.strip_prefix('|') {
        if let Some(end_pipe) = rest.find('|') {
            let lbl = rest[..end_pipe].trim().to_string();
            return Some((lbl, ws + 1 + end_pipe + 1));
        }
    }
    None
}

fn split_ampersand_outside_shapes(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_dq = false;
    let mut depth = 0i32;
    for ch in s.chars() {
        match ch {
            '"' => {
                in_dq = !in_dq;
                cur.push(ch);
            }
            '(' | '[' | '{' if !in_dq => {
                depth += 1;
                cur.push(ch);
            }
            ')' | ']' | '}' if !in_dq => {
                depth = (depth - 1).max(0);
                cur.push(ch);
            }
            '&' if !in_dq && depth == 0 => {
                if !cur.trim().is_empty() {
                    parts.push(cur.trim().to_string());
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur.trim().to_string());
    }
    parts
}

fn parse_subgraph_header(rest: &str, idx: usize) -> (String, String) {
    let r = rest.trim();
    if let Some(b_start) = r.find('[') {
        if r.ends_with(']') && b_start > 0 {
            let id = r[..b_start].trim().to_string();
            let title = r[b_start + 1..r.len() - 1]
                .trim()
                .trim_matches('"')
                .to_string();
            return (id, title);
        }
    }
    let clean = r.trim_matches('"').to_string();
    let id = format!("sg_{idx}");
    let title = if clean.is_empty() { id.clone() } else { clean };
    (id, title)
}

fn register_flow_node(
    nodes: &mut HashMap<String, ParsedFlowNode>,
    subgraph_stack: &mut [ParsedSubgraph],
    raw: &str,
) -> Result<String, MermaidError> {
    let (id, spec) = parse_node_expr(raw)?;
    let next_order = nodes.len();
    match nodes.get_mut(&id) {
        Some(existing) => {
            if let Some((shape, label)) = spec {
                existing.shape = shape;
                existing.label = label;
                existing.explicit_label = true;
            }
        }
        None => {
            let (shape, label, explicit_label) = match spec {
                Some((s, l)) => (s, l, true),
                None => (NodeShape::Rect, id.clone(), false),
            };
            nodes.insert(
                id.clone(),
                ParsedFlowNode {
                    id: id.clone(),
                    label,
                    explicit_label,
                    shape,
                    order: next_order,
                },
            );
        }
    }
    for sg in subgraph_stack.iter_mut() {
        if !sg.node_ids.contains(&id) {
            sg.node_ids.push(id.clone());
        }
    }
    Ok(id)
}

fn parse_and_layout_flowchart(
    direction: FlowDirection,
    lines: &[String],
) -> Result<FlowchartLayout, MermaidError> {
    let mut nodes: HashMap<String, ParsedFlowNode> = HashMap::new();
    let mut edges: Vec<ParsedFlowEdge> = Vec::new();
    let mut subgraph_stack: Vec<ParsedSubgraph> = Vec::new();
    let mut finished_subgraphs: Vec<ParsedSubgraph> = Vec::new();
    let mut sg_counter = 0usize;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_ignored_flow_directive(trimmed) {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower == "end" {
            if let Some(sg) = subgraph_stack.pop() {
                finished_subgraphs.push(sg);
            }
            continue;
        }
        if lower == "subgraph" || lower.starts_with("subgraph ") {
            let rest = trimmed[8..].trim();
            sg_counter += 1;
            let (id, title) = parse_subgraph_header(rest, sg_counter);
            let depth = subgraph_stack.len();
            subgraph_stack.push(ParsedSubgraph {
                id,
                title,
                depth,
                node_ids: Vec::new(),
            });
            continue;
        }

        // Parse chain of node-groups connected by edges: G1 --> G2 -.-> G3
        let mut segments: Vec<String> = Vec::new();
        let mut ops: Vec<(EdgeStyle, Option<String>)> = Vec::new();
        let mut cursor = 0usize;
        while let Some((op_start, op_end, style, label)) = find_next_edge_op(&trimmed[cursor..]) {
            let seg = trimmed[cursor..cursor + op_start].trim().to_string();
            segments.push(seg);
            ops.push((style, label));
            cursor += op_end;
        }
        let tail = trimmed[cursor..].trim().to_string();
        if ops.is_empty() {
            // Standalone node declaration(s)
            for item in split_ampersand_outside_shapes(&tail) {
                let _ = register_flow_node(&mut nodes, &mut subgraph_stack, &item)?;
            }
        } else {
            segments.push(tail);
            let mut group_ids: Vec<Vec<String>> = Vec::with_capacity(segments.len());
            for seg in segments {
                if seg.is_empty() {
                    return Err(MermaidError::new(format!("Missing node in edge '{trimmed}'")));
                }
                let mut ids = Vec::new();
                for item in split_ampersand_outside_shapes(&seg) {
                    ids.push(register_flow_node(&mut nodes, &mut subgraph_stack, &item)?);
                }
                group_ids.push(ids);
            }
            for (idx, (style, label)) in ops.into_iter().enumerate() {
                for src in &group_ids[idx] {
                    for dst in &group_ids[idx + 1] {
                        edges.push(ParsedFlowEdge {
                            from: src.clone(),
                            to: dst.clone(),
                            label: label.clone(),
                            style,
                        });
                    }
                }
            }
        }
    }

    while let Some(sg) = subgraph_stack.pop() {
        finished_subgraphs.push(sg);
    }

    if nodes.is_empty() {
        return Err(MermaidError::new("Flowchart contains no nodes"));
    }

    // Sort nodes deterministically by insertion order
    let mut node_list: Vec<ParsedFlowNode> = nodes.into_values().collect();
    node_list.sort_by_key(|n| n.order);
    let node_index: HashMap<String, usize> = node_list
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.clone(), i))
        .collect();
    let n_count = node_list.len();

    // Build adjacency + break cycles via DFS back-edge detection
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n_count];
    for e in &edges {
        if let (Some(&u), Some(&v)) = (node_index.get(&e.from), node_index.get(&e.to)) {
            if u != v {
                adj[u].push(v);
            }
        }
    }

    let mut state = vec![0u8; n_count]; // 0 unvisited, 1 visiting, 2 done
    let mut dag_adj: Vec<Vec<usize>> = vec![Vec::new(); n_count];
    let mut in_deg = vec![0usize; n_count];

    fn dfs_dag(
        u: usize,
        adj: &[Vec<usize>],
        state: &mut [u8],
        dag_adj: &mut [Vec<usize>],
        in_deg: &mut [usize],
    ) {
        state[u] = 1;
        for &v in &adj[u] {
            if state[v] == 0 {
                dag_adj[u].push(v);
                in_deg[v] += 1;
                dfs_dag(v, adj, state, dag_adj, in_deg);
            } else if state[v] == 2 {
                dag_adj[u].push(v);
                in_deg[v] += 1;
            }
        }
        state[u] = 2;
    }

    for i in 0..n_count {
        if state[i] == 0 {
            dfs_dag(i, &adj, &mut state, &mut dag_adj, &mut in_deg);
        }
    }

    // Longest-path layer assignment on DAG
    let mut layer = vec![0usize; n_count];
    let mut queue = VecDeque::new();
    for (i, &deg) in in_deg.iter().enumerate() {
        if deg == 0 {
            queue.push_back(i);
        }
    }
    while let Some(u) = queue.pop_front() {
        for &v in &dag_adj[u] {
            if layer[u] + 1 > layer[v] {
                layer[v] = layer[u] + 1;
            }
            in_deg[v] = in_deg[v].saturating_sub(1);
            if in_deg[v] == 0 {
                queue.push_back(v);
            }
        }
    }

    let max_layer = layer.iter().copied().max().unwrap_or(0);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); max_layer + 1];
    for (i, &l) in layer.iter().enumerate() {
        layers[l].push(i);
    }

    // Barycenter ordering pass (one downward + one upward pass)
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_count];
    for (u, vs) in dag_adj.iter().enumerate() {
        for &v in vs {
            preds[v].push(u);
        }
    }
    for l in 1..layers.len() {
        let mut prev_pos: HashMap<usize, usize> = HashMap::new();
        for (pos, &u) in layers[l - 1].iter().enumerate() {
            prev_pos.insert(u, pos);
        }
        layers[l].sort_by(|&a, &b| {
            let ba = barycenter(&preds[a], &prev_pos, node_list[a].order);
            let bb = barycenter(&preds[b], &prev_pos, node_list[b].order);
            ba.partial_cmp(&bb).unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    // Measure node boxes
    let mut box_w = vec![0.0f64; n_count];
    let mut box_h = vec![0.0f64; n_count];
    let mut wrapped_lines: Vec<Vec<String>> = vec![Vec::new(); n_count];
    for (i, n) in node_list.iter().enumerate() {
        let raw_lines = if n.explicit_label {
            split_label_lines(&n.label)
        } else {
            vec![n.id.clone()]
        };
        let lines = wrap_label_lines(&raw_lines, 28);
        let max_w = lines
            .iter()
            .map(|l| estimate_text_width(l, 13.0))
            .fold(0.0f64, f64::max);
        let mut w = (max_w + 38.0).clamp(104.0, 270.0);
        let mut h = (lines.len() as f64) * 18.0 + 24.0;
        match n.shape {
            NodeShape::Diamond => {
                w = (w * 1.25).max(120.0);
                h = (h * 1.35).max(66.0);
            }
            NodeShape::Circle => {
                let d = w.max(h).clamp(64.0, 180.0);
                w = d;
                h = d;
            }
            NodeShape::Cylinder => {
                h += 14.0;
            }
            _ => {}
        }
        box_w[i] = w;
        box_h[i] = h;
        wrapped_lines[i] = lines;
    }

    let horizontal = matches!(direction, FlowDirection::LeftRight | FlowDirection::RightLeft);
    let reverse = matches!(direction, FlowDirection::BottomTop | FlowDirection::RightLeft);

    let layer_gap = 68.0f64;
    let node_gap = 38.0f64;
    let margin = if finished_subgraphs.is_empty() { 28.0 } else { 44.0 };

    // Compute primary axis extent per layer
    let mut layer_primary_size = vec![0.0f64; layers.len()];
    let mut layer_secondary_total = vec![0.0f64; layers.len()];
    for (l_idx, nodes_in_layer) in layers.iter().enumerate() {
        for (pos, &ni) in nodes_in_layer.iter().enumerate() {
            let (p, s) = if horizontal {
                (box_w[ni], box_h[ni])
            } else {
                (box_h[ni], box_w[ni])
            };
            if p > layer_primary_size[l_idx] {
                layer_primary_size[l_idx] = p;
            }
            layer_secondary_total[l_idx] += s;
            if pos + 1 < nodes_in_layer.len() {
                layer_secondary_total[l_idx] += node_gap;
            }
        }
    }

    let max_secondary = layer_secondary_total.iter().copied().fold(0.0f64, f64::max);
    let mut layer_primary_start = vec![0.0f64; layers.len()];
    let mut cur_p = margin;
    let ordered_layers: Vec<usize> = if reverse {
        (0..layers.len()).rev().collect()
    } else {
        (0..layers.len()).collect()
    };
    for &l_idx in &ordered_layers {
        layer_primary_start[l_idx] = cur_p;
        cur_p += layer_primary_size[l_idx] + layer_gap;
    }
    let total_primary = (cur_p - layer_gap + margin).max(200.0);
    let total_secondary = (max_secondary + margin * 2.0).max(160.0);

    let mut pos_x = vec![0.0f64; n_count];
    let mut pos_y = vec![0.0f64; n_count];
    for (l_idx, nodes_in_layer) in layers.iter().enumerate() {
        let mut cur_s = margin + (max_secondary - layer_secondary_total[l_idx]) / 2.0;
        for &ni in nodes_in_layer {
            if horizontal {
                pos_x[ni] = layer_primary_start[l_idx] + (layer_primary_size[l_idx] - box_w[ni]) / 2.0;
                pos_y[ni] = cur_s;
                cur_s += box_h[ni] + node_gap;
            } else {
                pos_x[ni] = cur_s;
                pos_y[ni] = layer_primary_start[l_idx] + (layer_primary_size[l_idx] - box_h[ni]) / 2.0;
                cur_s += box_w[ni] + node_gap;
            }
        }
    }

    // Subgraph bounding boxes (outermost first)
    finished_subgraphs.sort_by_key(|s| s.depth);
    let mut subgraphs = Vec::new();
    let mut min_x = 0.0f64;
    let mut min_y = 0.0f64;
    let mut max_x = if horizontal { total_primary } else { total_secondary };
    let mut max_y = if horizontal { total_secondary } else { total_primary };

    for sg in finished_subgraphs {
        let mut sx1 = f64::INFINITY;
        let mut sy1 = f64::INFINITY;
        let mut sx2 = f64::NEG_INFINITY;
        let mut sy2 = f64::NEG_INFINITY;
        for nid in &sg.node_ids {
            if let Some(&ni) = node_index.get(nid) {
                sx1 = sx1.min(pos_x[ni]);
                sy1 = sy1.min(pos_y[ni]);
                sx2 = sx2.max(pos_x[ni] + box_w[ni]);
                sy2 = sy2.max(pos_y[ni] + box_h[ni]);
            }
        }
        if sx1.is_finite() {
            let pad = 18.0 + (sg.depth as f64) * 6.0;
            let top_pad = 30.0 + (sg.depth as f64) * 6.0;
            let x = sx1 - pad;
            let y = sy1 - top_pad;
            let w = (sx2 - sx1) + pad * 2.0;
            let h = (sy2 - sy1) + top_pad + pad;
            min_x = min_x.min(x - 16.0);
            min_y = min_y.min(y - 16.0);
            max_x = max_x.max(x + w + 16.0);
            max_y = max_y.max(y + h + 16.0);
            subgraphs.push(SubgraphLayout {
                id: sg.id,
                title: sg.title,
                depth: sg.depth,
                x,
                y,
                width: w,
                height: h,
            });
        }
    }

    let shift_x = if min_x < 0.0 { -min_x } else { 0.0 };
    let shift_y = if min_y < 0.0 { -min_y } else { 0.0 };
    if shift_x > 0.0 || shift_y > 0.0 {
        for i in 0..n_count {
            pos_x[i] += shift_x;
            pos_y[i] += shift_y;
        }
        for sg in &mut subgraphs {
            sg.x += shift_x;
            sg.y += shift_y;
        }
        max_x += shift_x;
        max_y += shift_y;
    }

    // Route edges with smooth cubic Bezier curves
    let mut pair_counts: HashMap<(usize, usize), usize> = HashMap::new();
    let mut edge_layouts = Vec::with_capacity(edges.len());
    for e in edges {
        let (Some(&u), Some(&v)) = (node_index.get(&e.from), node_index.get(&e.to)) else {
            continue;
        };
        let seen = pair_counts.entry((u, v)).or_insert(0);
        let parallel_idx = *seen;
        *seen += 1;

        let (ux, uy, uw, uh) = (pos_x[u], pos_y[u], box_w[u], box_h[u]);
        let (vx, vy, vw, vh) = (pos_x[v], pos_y[v], box_w[v], box_h[v]);
        let u_cx = ux + uw / 2.0;
        let u_cy = uy + uh / 2.0;
        let v_cx = vx + vw / 2.0;
        let v_cy = vy + vh / 2.0;

        let (path_d, label_x, label_y) = if u == v {
            // Self-loop on right side
            let sx = ux + uw;
            let sy = u_cy - 10.0;
            let ex = ux + uw;
            let ey = u_cy + 10.0;
            let cx1 = sx + 48.0;
            let cy1 = sy - 26.0;
            let cx2 = ex + 48.0;
            let cy2 = ey + 26.0;
            max_x = max_x.max(sx + 64.0);
            (
                format!("M {sx:.1} {sy:.1} C {cx1:.1} {cy1:.1}, {cx2:.1} {cy2:.1}, {ex:.1} {ey:.1}"),
                sx + 38.0,
                u_cy,
            )
        } else {
            let offset = if parallel_idx == 0 {
                0.0
            } else {
                let sign = if parallel_idx % 2 == 1 { 1.0 } else { -1.0 };
                sign * (parallel_idx.div_ceil(2) as f64) * 24.0
            };

            let (sx, sy, ex, ey, cx1, cy1, cx2, cy2) = if horizontal {
                if v_cx >= u_cx {
                    let sx = ux + uw;
                    let sy = u_cy;
                    let ex = vx;
                    let ey = v_cy;
                    let dx = (ex - sx).abs().max(40.0) * 0.45;
                    (sx, sy, ex, ey, sx + dx, sy + offset, ex - dx, ey + offset)
                } else {
                    let sx = ux;
                    let sy = u_cy;
                    let ex = vx + vw;
                    let ey = v_cy;
                    let dx = (sx - ex).abs().max(40.0) * 0.45;
                    (sx, sy, ex, ey, sx - dx, sy + offset, ex + dx, ey + offset)
                }
            } else if v_cy >= u_cy {
                let sx = u_cx;
                let sy = uy + uh;
                let ex = v_cx;
                let ey = vy;
                let dy = (ey - sy).abs().max(40.0) * 0.45;
                (sx, sy, ex, ey, sx + offset, sy + dy, ex + offset, ey - dy)
            } else {
                let sx = u_cx;
                let sy = uy;
                let ex = v_cx;
                let ey = vy + vh;
                let dy = (sy - ey).abs().max(40.0) * 0.45;
                (sx, sy, ex, ey, sx + offset, sy - dy, ex + offset, ey + dy)
            };

            // Cubic Bezier midpoint at t=0.5: (P0 + 3*P1 + 3*P2 + P3) / 8
            let mx = (sx + 3.0 * cx1 + 3.0 * cx2 + ex) / 8.0;
            let my = (sy + 3.0 * cy1 + 3.0 * cy2 + ey) / 8.0;
            (
                format!("M {sx:.1} {sy:.1} C {cx1:.1} {cy1:.1}, {cx2:.1} {cy2:.1}, {ex:.1} {ey:.1}"),
                mx,
                my,
            )
        };

        let (label_w, label_h) = if let Some(ref lbl) = e.label {
            let tw = estimate_text_width(lbl, 11.5);
            (tw + 14.0, 20.0)
        } else {
            (0.0, 0.0)
        };

        edge_layouts.push(FlowEdgeLayout {
            from: e.from,
            to: e.to,
            label: e.label,
            style: e.style,
            path_d,
            label_x,
            label_y,
            label_w,
            label_h,
            has_arrow: !matches!(e.style, EdgeStyle::SolidLine),
        });
    }

    let node_layouts = node_list
        .into_iter()
        .enumerate()
        .map(|(i, n)| FlowNodeLayout {
            id: n.id,
            label_lines: wrapped_lines[i].clone(),
            shape: n.shape,
            x: pos_x[i],
            y: pos_y[i],
            width: box_w[i],
            height: box_h[i],
        })
        .collect();

    Ok(FlowchartLayout {
        direction,
        width: max_x.ceil(),
        height: max_y.ceil(),
        subgraphs,
        nodes: node_layouts,
        edges: edge_layouts,
    })
}

fn barycenter(parents: &[usize], prev_pos: &HashMap<usize, usize>, fallback: usize) -> f64 {
    let mut sum = 0.0;
    let mut cnt = 0usize;
    for p in parents {
        if let Some(&pos) = prev_pos.get(p) {
            sum += pos as f64;
            cnt += 1;
        }
    }
    if cnt == 0 {
        fallback as f64
    } else {
        sum / (cnt as f64)
    }
}

// ── Sequence Diagram Parser & Layout ──────────────────────────────────────────

#[derive(Debug, Clone)]
struct ParsedSeqParticipant {
    id: String,
    label: String,
    is_actor: bool,
}

#[derive(Debug, Clone)]
enum SeqItem {
    Message {
        from: String,
        to: String,
        text: String,
        dashed: bool,
        filled_arrow: bool,
    },
    Note {
        targets: Vec<String>,
        mode: SeqNoteMode,
        text: String,
    },
    BlockStart {
        kind: String,
        label: String,
    },
    BlockElse {
        label: String,
    },
    BlockEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeqNoteMode {
    Over,
    LeftOf,
    RightOf,
}

fn register_seq_participant(
    list: &mut Vec<ParsedSeqParticipant>,
    index: &mut HashMap<String, usize>,
    id: &str,
    label: Option<&str>,
    is_actor: bool,
) {
    let clean_id = id.trim().to_string();
    if clean_id.is_empty() {
        return;
    }
    if let Some(&idx) = index.get(&clean_id) {
        if let Some(lbl) = label {
            list[idx].label = lbl.trim().to_string();
        }
        if is_actor {
            list[idx].is_actor = true;
        }
    } else {
        let idx = list.len();
        index.insert(clean_id.clone(), idx);
        list.push(ParsedSeqParticipant {
            label: label.map(|s| s.trim().to_string()).unwrap_or_else(|| clean_id.clone()),
            id: clean_id,
            is_actor,
        });
    }
}

fn parse_seq_arrow(line: &str) -> Option<(String, String, String, bool, bool)> {
    // Ordered longest-first so `-->>` matches before `-->` / `->>`
    let ops = [
        ("-->>+", true, true),
        ("-->>-", true, true),
        ("-->>", true, true),
        ("->>+", false, true),
        ("->>-", false, true),
        ("->>", false, true),
        ("-->+", true, false),
        ("-->-", true, false),
        ("-->", true, false),
        ("->+", false, false),
        ("->-", false, false),
        ("->", false, false),
    ];

    for (op, dashed, filled) in ops {
        if let Some(op_idx) = line.find(op) {
            let from = line[..op_idx].trim();
            let after_op = &line[op_idx + op.len()..];
            if let Some(colon_idx) = after_op.find(':') {
                let to = after_op[..colon_idx].trim();
                let text = after_op[colon_idx + 1..].trim();
                if !from.is_empty() && !to.is_empty() {
                    return Some((
                        from.to_string(),
                        to.to_string(),
                        text.to_string(),
                        dashed,
                        filled,
                    ));
                }
            }
        }
    }
    None
}

fn parse_and_layout_sequence(lines: &[String]) -> Result<SequenceLayout, MermaidError> {
    let mut participants: Vec<ParsedSeqParticipant> = Vec::new();
    let mut p_index: HashMap<String, usize> = HashMap::new();
    let mut items: Vec<SeqItem> = Vec::new();
    // true = emits SeqItem::BlockStart/BlockEnd; false = wrapper block (box/rect)
    let mut block_stack: Vec<bool> = Vec::new();

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("activate ")
            || lower.starts_with("deactivate ")
            || lower.starts_with("autonumber")
            || lower.starts_with("title ")
            || lower.starts_with("destroy ")
        {
            continue;
        }
        if lower == "box" || lower.starts_with("box ") || lower.starts_with("rect ") {
            block_stack.push(false);
            continue;
        }
        if let Some(after_create) = lower.strip_prefix("create ") {
            let rest_trimmed = trimmed[7..].trim();
            let after_low = after_create.trim();
            if after_low.starts_with("participant ") || after_low.starts_with("actor ") {
                let is_actor = after_low.starts_with("actor ");
                let spec = if is_actor {
                    rest_trimmed[6..].trim()
                } else {
                    rest_trimmed[12..].trim()
                };
                if let Some(as_idx) = spec.to_ascii_lowercase().find(" as ") {
                    let id = spec[..as_idx].trim();
                    let label = spec[as_idx + 4..].trim().trim_matches('"');
                    register_seq_participant(&mut participants, &mut p_index, id, Some(label), is_actor);
                } else {
                    register_seq_participant(&mut participants, &mut p_index, spec, None, is_actor);
                }
            }
            continue;
        }
        if lower.starts_with("participant ") || lower.starts_with("actor ") {
            let is_actor = lower.starts_with("actor ");
            let rest = if is_actor {
                trimmed[6..].trim()
            } else {
                trimmed[12..].trim()
            };
            if let Some(as_idx) = rest.to_ascii_lowercase().find(" as ") {
                let id = rest[..as_idx].trim();
                let label = rest[as_idx + 4..].trim().trim_matches('"');
                register_seq_participant(&mut participants, &mut p_index, id, Some(label), is_actor);
            } else {
                register_seq_participant(&mut participants, &mut p_index, rest, None, is_actor);
            }
            continue;
        }
        if lower == "end" {
            if block_stack.pop().unwrap_or(true) {
                items.push(SeqItem::BlockEnd);
            }
            continue;
        }
        if lower.starts_with("else") {
            let lbl = trimmed[4..].trim().to_string();
            items.push(SeqItem::BlockElse { label: lbl });
            continue;
        }
        if let Some((kind, rest)) = ["loop ", "alt ", "opt ", "par ", "critical "]
            .iter()
            .find_map(|kw| {
                if lower.starts_with(kw) {
                    Some((kw.trim().to_string(), trimmed[kw.len()..].trim().to_string()))
                } else {
                    None
                }
            })
        {
            block_stack.push(true);
            items.push(SeqItem::BlockStart { kind, label: rest });
            continue;
        }
        if lower.starts_with("note ") {
            if let Some(colon) = trimmed.find(':') {
                let header = trimmed[5..colon].trim();
                let text = trimmed[colon + 1..].trim().to_string();
                let h_lower = header.to_ascii_lowercase();
                let (mode, target_str) = if h_lower.starts_with("over ") {
                    (SeqNoteMode::Over, header[5..].trim())
                } else if h_lower.starts_with("left of ") {
                    (SeqNoteMode::LeftOf, header[8..].trim())
                } else if h_lower.starts_with("right of ") {
                    (SeqNoteMode::RightOf, header[9..].trim())
                } else {
                    (SeqNoteMode::Over, header)
                };
                let targets: Vec<String> = target_str
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                for t in &targets {
                    register_seq_participant(&mut participants, &mut p_index, t, None, false);
                }
                if !targets.is_empty() {
                    items.push(SeqItem::Note {
                        targets,
                        mode,
                        text,
                    });
                }
                continue;
            }
        }
        if let Some((from, to, text, dashed, filled_arrow)) = parse_seq_arrow(trimmed) {
            register_seq_participant(&mut participants, &mut p_index, &from, None, false);
            register_seq_participant(&mut participants, &mut p_index, &to, None, false);
            items.push(SeqItem::Message {
                from,
                to,
                text,
                dashed,
                filled_arrow,
            });
        }
    }

    if participants.is_empty() {
        return Err(MermaidError::new("Sequence diagram has no participants"));
    }

    // Measure participant boxes
    let mut p_lines = Vec::with_capacity(participants.len());
    let mut p_widths = Vec::with_capacity(participants.len());
    for p in &participants {
        let lines = wrap_label_lines(&split_label_lines(&p.label), 24);
        let max_tw = lines
            .iter()
            .map(|l| estimate_text_width(l, 13.0))
            .fold(0.0f64, f64::max);
        let bw = (max_tw + 38.0).clamp(112.0, 220.0);
        p_widths.push(bw);
        p_lines.push(lines);
    }

    // Also ensure adjacent participants have enough room for message labels between them
    let mut col_centers = vec![0.0f64; participants.len()];
    let margin_x = 40.0f64;
    let base_gap = 56.0f64;
    let mut cur_x = margin_x;
    for i in 0..participants.len() {
        let bw = p_widths[i];
        col_centers[i] = cur_x + bw / 2.0;
        let next_bw = p_widths.get(i + 1).copied().unwrap_or(0.0);
        let mut needed_center_dist = bw / 2.0 + next_bw / 2.0 + base_gap;
        for item in &items {
            if let SeqItem::Message { from, to, text, .. } = item {
                if let (Some(&fi), Some(&ti)) = (p_index.get(from), p_index.get(to)) {
                    if (fi == i && ti == i + 1) || (ti == i && fi == i + 1) {
                        let lbl_w = estimate_text_width(text, 12.0) + 44.0;
                        needed_center_dist = needed_center_dist.max(lbl_w);
                    }
                }
            }
        }
        if i + 1 < participants.len() {
            cur_x = col_centers[i] + needed_center_dist - next_bw / 2.0;
        } else {
            cur_x += bw;
        }
    }

    let box_height = 44.0f64;
    let top_y = 24.0f64;
    let lifeline_top_y = top_y + box_height;
    let mut cur_y = lifeline_top_y + 34.0;

    let mut messages = Vec::new();
    let mut notes = Vec::new();
    let mut open_blocks: Vec<SeqBlockLayout> = Vec::new();
    let mut blocks: Vec<SeqBlockLayout> = Vec::new();
    let mut max_right = cur_x + margin_x;

    for item in items {
        match item {
            SeqItem::BlockStart { kind, label } => {
                let min_x = col_centers.first().copied().unwrap_or(margin_x) - 64.0;
                let max_x = col_centers.last().copied().unwrap_or(cur_x) + 64.0;
                open_blocks.push(SeqBlockLayout {
                    kind,
                    label,
                    x: min_x.max(16.0),
                    y: cur_y - 16.0,
                    width: (max_x - min_x.max(16.0)).max(180.0),
                    height: 0.0,
                    dividers: Vec::new(),
                });
                cur_y += 28.0;
            }
            SeqItem::BlockElse { label } => {
                if let Some(top) = open_blocks.last_mut() {
                    top.dividers.push(SeqBlockDivider { y: cur_y, label });
                }
                cur_y += 28.0;
            }
            SeqItem::BlockEnd => {
                if let Some(mut blk) = open_blocks.pop() {
                    blk.height = (cur_y - blk.y + 8.0).max(40.0);
                    blocks.push(blk);
                    cur_y += 18.0;
                }
            }
            SeqItem::Message {
                from,
                to,
                text,
                dashed,
                filled_arrow,
            } => {
                let fi = p_index[&from];
                let ti = p_index[&to];
                let fx = col_centers[fi];
                let tx = col_centers[ti];
                let is_self = fi == ti;
                let lines = wrap_label_lines(&split_label_lines(&text), 36);
                let extra_h = ((lines.len().saturating_sub(1)) as f64) * 15.0;
                if is_self {
                    let lbl_w = lines
                        .iter()
                        .map(|l| estimate_text_width(l, 12.0))
                        .fold(0.0f64, f64::max);
                    max_right = max_right.max(fx + 56.0 + lbl_w + 24.0);
                }
                messages.push(SeqMessageLayout {
                    from_x: fx,
                    to_x: tx,
                    y: cur_y + extra_h,
                    label_lines: lines,
                    dashed,
                    filled_arrow,
                    is_self,
                });
                cur_y += if is_self { 58.0 } else { 44.0 } + extra_h;
            }
            SeqItem::Note {
                targets,
                mode,
                text,
            } => {
                let lines = wrap_label_lines(&split_label_lines(&text), 26);
                let max_tw = lines
                    .iter()
                    .map(|l| estimate_text_width(l, 11.5))
                    .fold(0.0f64, f64::max);
                let nw = (max_tw + 26.0).max(110.0);
                let nh = (lines.len() as f64) * 16.0 + 16.0;
                let nx = match mode {
                    SeqNoteMode::Over => {
                        let first_x = col_centers[p_index[&targets[0]]];
                        let last_x = col_centers[p_index[targets.last().unwrap()]];
                        (first_x + last_x) / 2.0 - nw / 2.0
                    }
                    SeqNoteMode::LeftOf => col_centers[p_index[&targets[0]]] - nw - 16.0,
                    SeqNoteMode::RightOf => col_centers[p_index[&targets[0]]] + 16.0,
                }
                .max(16.0);
                max_right = max_right.max(nx + nw + 24.0);
                notes.push(SeqNoteLayout {
                    x: nx,
                    y: cur_y,
                    width: nw,
                    height: nh,
                    lines,
                });
                cur_y += nh + 20.0;
            }
        }
    }

    while let Some(mut blk) = open_blocks.pop() {
        blk.height = (cur_y - blk.y + 8.0).max(40.0);
        blocks.push(blk);
    }

    let lifeline_bottom_y = cur_y + 12.0;
    let total_height = lifeline_bottom_y + box_height + 24.0;
    let total_width = max_right.max(320.0);

    let participant_layouts = participants
        .into_iter()
        .enumerate()
        .map(|(i, p)| SeqParticipantLayout {
            id: p.id,
            label_lines: p_lines[i].clone(),
            is_actor: p.is_actor,
            center_x: col_centers[i],
            box_width: p_widths[i],
            top_y,
            bottom_y: lifeline_bottom_y,
            box_height,
        })
        .collect();

    // Put outer blocks first
    blocks.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal));

    Ok(SequenceLayout {
        width: total_width.ceil(),
        height: total_height.ceil(),
        lifeline_top_y,
        lifeline_bottom_y,
        participants: participant_layouts,
        blocks,
        messages,
        notes,
    })
}

// ── XML-Escaped SVG String Generator ──────────────────────────────────────────

fn render_layout_to_svg_string(layout: &MermaidLayout) -> String {
    let (w, h) = layout.dimensions();
    let mut svg = String::with_capacity(4096);
    let _ = writeln!(
        svg,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w:.0} {h:.0}" width="100%" style="max-width: {w:.0}px; height: auto; display: block; margin: 0 auto;" role="img" aria-label="Mermaid Diagram">"#
    );
    svg.push_str(
        r#"<defs>
<marker id="axiom-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
  <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--accent-primary)" />
</marker>
<marker id="axiom-arrow-open" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
  <path d="M 1 1 L 9 5 L 1 9" fill="none" stroke="var(--accent-primary)" stroke-width="1.6" />
</marker>
</defs>"#,
    );
    svg.push('\n');

    match layout {
        MermaidLayout::Flowchart(flow) => render_flowchart_svg(&mut svg, flow),
        MermaidLayout::Sequence(seq) => render_sequence_svg(&mut svg, seq),
    }

    svg.push_str("</svg>");
    svg
}

fn render_flowchart_svg(svg: &mut String, flow: &FlowchartLayout) {
    // Subgraphs
    for sg in &flow.subgraphs {
        let _ = writeln!(
            svg,
            r#"<g class="mermaid-subgraph"><rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="10" ry="10" fill="var(--bg-secondary)" stroke="var(--border-color)" stroke-width="1.5" stroke-dasharray="6,3" /><text x="{:.1}" y="{:.1}" font-size="12" font-weight="600" fill="var(--text-secondary)">{}</text></g>"#,
            sg.x,
            sg.y,
            sg.width,
            sg.height,
            sg.x + 12.0,
            sg.y + 19.0,
            xml_escape(&sg.title)
        );
    }

    // Edges
    for e in &flow.edges {
        let (stroke_w, dash) = match e.style {
            EdgeStyle::ThickArrow => ("2.8", ""),
            EdgeStyle::DottedArrow => ("1.6", r#" stroke-dasharray="5,4""#),
            EdgeStyle::SolidArrow | EdgeStyle::SolidLine => ("1.7", ""),
        };
        let marker = if e.has_arrow {
            r#" marker-end="url(#axiom-arrow)""#
        } else {
            ""
        };
        let _ = writeln!(
            svg,
            r#"<path d="{}" fill="none" stroke="var(--accent-primary)" stroke-width="{stroke_w}"{dash}{marker} />"#,
            xml_escape(&e.path_d)
        );
        if let Some(ref lbl) = e.label {
            let rx = e.label_x - e.label_w / 2.0;
            let ry = e.label_y - e.label_h / 2.0;
            let _ = writeln!(
                svg,
                r#"<g class="mermaid-edge-label"><rect x="{rx:.1}" y="{ry:.1}" width="{:.1}" height="{:.1}" rx="5" ry="5" fill="var(--bg-primary)" stroke="var(--border-color)" stroke-width="1" /><text x="{:.1}" y="{:.1}" text-anchor="middle" dominant-baseline="central" font-size="11.5" fill="var(--text-secondary)">{}</text></g>"#,
                e.label_w,
                e.label_h,
                e.label_x,
                e.label_y,
                xml_escape(lbl)
            );
        }
    }

    // Nodes
    for n in &flow.nodes {
        let cx = n.x + n.width / 2.0;
        let cy = n.y + n.height / 2.0;
        let shape_svg = match n.shape {
            NodeShape::Rect => format!(
                r#"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="6" ry="6" fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6" />"#,
                n.x, n.y, n.width, n.height
            ),
            NodeShape::Rounded => format!(
                r#"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="16" ry="16" fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6" />"#,
                n.x, n.y, n.width, n.height
            ),
            NodeShape::Circle => format!(
                r#"<ellipse cx="{cx:.1}" cy="{cy:.1}" rx="{:.1}" ry="{:.1}" fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6" />"#,
                n.width / 2.0,
                n.height / 2.0
            ),
            NodeShape::Diamond => {
                let pts = format!(
                    "{cx:.1},{:.1} {:.1},{cy:.1} {cx:.1},{:.1} {:.1},{cy:.1}",
                    n.y,
                    n.x + n.width,
                    n.y + n.height,
                    n.x
                );
                format!(
                    r#"<polygon points="{pts}" fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6" />"#
                )
            }
            NodeShape::Cylinder => {
                let ry = 8.0f64;
                let rx = n.width / 2.0;
                let top_y = n.y + ry;
                let bot_y = n.y + n.height - ry;
                let right_x = n.x + n.width;
                format!(
                    r#"<path d="M {:.1} {top_y:.1} L {:.1} {bot_y:.1} A {rx:.1} {ry:.1} 0 0 0 {right_x:.1} {bot_y:.1} L {right_x:.1} {top_y:.1}" fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6" /><ellipse cx="{cx:.1}" cy="{top_y:.1}" rx="{rx:.1}" ry="{ry:.1}" fill="var(--bg-tertiary)" stroke="var(--border-color)" stroke-width="1.6" />"#,
                    n.x, n.x
                )
            }
        };

        let line_count = n.label_lines.len() as f64;
        let line_h = 17.0;
        let start_y = cy - ((line_count - 1.0) * line_h) / 2.0;
        let mut tspans = String::new();
        for (idx, line) in n.label_lines.iter().enumerate() {
            let ly = start_y + (idx as f64) * line_h;
            let _ = write!(
                tspans,
                r#"<tspan x="{cx:.1}" y="{ly:.1}">{}</tspan>"#,
                xml_escape(line)
            );
        }
        let _ = writeln!(
            svg,
            r#"<g class="mermaid-node">{shape_svg}<text text-anchor="middle" dominant-baseline="central" font-size="13" font-weight="500" fill="var(--text-primary)">{tspans}</text></g>"#
        );
    }
}

fn render_sequence_svg(svg: &mut String, seq: &SequenceLayout) {
    // Control blocks (loop/alt/opt)
    for b in &seq.blocks {
        let _ = writeln!(
            svg,
            r#"<g class="mermaid-seq-block"><rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="6" ry="6" fill="var(--bg-secondary)" fill-opacity="0.45" stroke="var(--border-color)" stroke-width="1.4" stroke-dasharray="5,3" /><rect x="{:.1}" y="{:.1}" width="58" height="20" rx="4" ry="4" fill="var(--bg-tertiary)" stroke="var(--border-color)" stroke-width="1" /><text x="{:.1}" y="{:.1}" font-size="11" font-weight="700" fill="var(--accent-primary)">{}</text><text x="{:.1}" y="{:.1}" font-size="11.5" fill="var(--text-secondary)">{}</text>"#,
            b.x,
            b.y,
            b.width,
            b.height,
            b.x,
            b.y,
            b.x + 8.0,
            b.y + 14.0,
            xml_escape(&b.kind.to_ascii_uppercase()),
            b.x + 66.0,
            b.y + 14.0,
            xml_escape(&b.label)
        );
        for d in &b.dividers {
            let _ = writeln!(
                svg,
                r#"<line x1="{:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}" stroke="var(--border-color)" stroke-width="1.2" stroke-dasharray="4,4" /><text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)">[{}]</text>"#,
                b.x,
                d.y,
                b.x + b.width,
                d.y,
                b.x + 10.0,
                d.y + 15.0,
                xml_escape(&d.label)
            );
        }
        svg.push_str("</g>\n");
    }

    // Lifelines & Participant header/footer boxes
    for p in &seq.participants {
        let _ = writeln!(
            svg,
            r#"<line x1="{:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}" stroke="var(--border-color)" stroke-width="1.4" stroke-dasharray="5,5" />"#,
            p.center_x, seq.lifeline_top_y, p.center_x, seq.lifeline_bottom_y
        );
        for y in [p.top_y, p.bottom_y] {
            let bx = p.center_x - p.box_width / 2.0;
            let cy = y + p.box_height / 2.0;
            let mut tspans = String::new();
            let line_h = 15.5;
            let sy = cy - ((p.label_lines.len() as f64 - 1.0) * line_h) / 2.0;
            for (idx, line) in p.label_lines.iter().enumerate() {
                let ly = sy + (idx as f64) * line_h;
                let _ = write!(
                    tspans,
                    r#"<tspan x="{:.1}" y="{ly:.1}">{}</tspan>"#,
                    p.center_x,
                    xml_escape(line)
                );
            }
            let rx = if p.is_actor { "18" } else { "6" };
            let _ = writeln!(
                svg,
                r#"<g class="mermaid-participant"><rect x="{bx:.1}" y="{y:.1}" width="{:.1}" height="{:.1}" rx="{rx}" ry="{rx}" fill="var(--bg-card)" stroke="var(--border-color)" stroke-width="1.6" /><text text-anchor="middle" dominant-baseline="central" font-size="13" font-weight="600" fill="var(--text-primary)">{tspans}</text></g>"#,
                p.box_width, p.box_height
            );
        }
    }

    // Messages
    for m in &seq.messages {
        let dash = if m.dashed {
            r#" stroke-dasharray="6,4""#
        } else {
            ""
        };
        let marker = if m.filled_arrow {
            "url(#axiom-arrow)"
        } else {
            "url(#axiom-arrow-open)"
        };
        if m.is_self {
            let x = m.from_x;
            let y = m.y;
            let _ = writeln!(
                svg,
                r#"<path d="M {x:.1} {y:.1} L {:.1} {y:.1} L {:.1} {:.1} L {x:.1} {:.1}" fill="none" stroke="var(--accent-primary)" stroke-width="1.7"{dash} marker-end="{marker}" />"#,
                x + 44.0,
                x + 44.0,
                y + 26.0,
                y + 26.0
            );
            for (idx, line) in m.label_lines.iter().enumerate() {
                let ly = y + 12.0 + (idx as f64) * 15.0;
                let _ = writeln!(
                    svg,
                    r#"<text x="{:.1}" y="{ly:.1}" font-size="12" fill="var(--text-primary)">{}</text>"#,
                    x + 52.0,
                    xml_escape(line)
                );
            }
        } else {
            let mid_x = (m.from_x + m.to_x) / 2.0;
            let _ = writeln!(
                svg,
                r#"<line x1="{:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}" stroke="var(--accent-primary)" stroke-width="1.7"{dash} marker-end="{marker}" />"#,
                m.from_x, m.y, m.to_x, m.y
            );
            for (idx, line) in m.label_lines.iter().enumerate() {
                let ly = m.y - 8.0 - ((m.label_lines.len() - 1 - idx) as f64) * 15.0;
                let _ = writeln!(
                    svg,
                    r#"<text x="{mid_x:.1}" y="{ly:.1}" text-anchor="middle" font-size="12" fill="var(--text-primary)">{}</text>"#,
                    xml_escape(line)
                );
            }
        }
    }

    // Notes
    for note in &seq.notes {
        let mut tspans = String::new();
        for (idx, line) in note.lines.iter().enumerate() {
            let ly = note.y + 18.0 + (idx as f64) * 16.0;
            let _ = write!(
                tspans,
                r#"<tspan x="{:.1}" y="{ly:.1}">{}</tspan>"#,
                note.x + note.width / 2.0,
                xml_escape(line)
            );
        }
        let _ = writeln!(
            svg,
            r#"<g class="mermaid-note"><rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="4" ry="4" fill="var(--bg-tertiary)" stroke="var(--border-color)" stroke-width="1.3" /><text text-anchor="middle" font-size="11.5" fill="var(--text-secondary)">{tspans}</text></g>"#,
            note.x, note.y, note.width, note.height
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flowchart_all_directions_shapes_edges_and_subgraphs() {
        let src = r#"
%% comment line
flowchart LR
    subgraph sg1["E-posta İşleme"]
        A[Gelen Kutusu] --> B(Temizleme)
        B -.->|kontrol| C{Önemli mi?}
        C ==>|Evet| D((Uyarı))
        C -- Hayır --- E[(Arşiv Veritabanı)]
    end
    X & Y --> A
    style A fill:#fff
    classDef cool fill:#000
"#;
        let layout = parse_and_layout(src).expect("parse flowchart");
        let (w, h) = layout.dimensions();
        assert!(w > 200.0 && h > 150.0);
        match &layout {
            MermaidLayout::Flowchart(f) => {
                assert_eq!(f.direction, FlowDirection::LeftRight);
                assert_eq!(f.subgraphs.len(), 1);
                assert_eq!(f.nodes.len(), 7);
                assert_eq!(f.edges.len(), 6);
                assert!(f.nodes.iter().any(|n| n.shape == NodeShape::Cylinder));
                assert!(f.nodes.iter().any(|n| n.shape == NodeShape::Diamond));
                assert!(f.nodes.iter().any(|n| n.shape == NodeShape::Circle));
                assert!(f.nodes.iter().any(|n| n.shape == NodeShape::Rounded));
            }
            _ => panic!("expected flowchart"),
        }

        let svg = layout.to_svg_string();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("var(--bg-card)"));
        assert!(svg.contains("var(--accent-primary)"));
        assert!(svg.contains("E-posta İşleme"));
        assert!(svg.contains("Arşiv Veritabanı"));
    }

    #[test]
    fn sequence_diagram_actors_notes_blocks_and_self_messages() {
        let src = r#"
sequenceDiagram
    actor U as Kullanıcı (Şükrü)
    participant S as Sunucu
    U->>+S: İstek gönder
    Note over U,S: Türkçe karakter testi ğüşiöçĞÜŞİÖÇ
    alt Yetkili
        S-->>-U: Başarılı yanıt
    else Yetkisiz
        S->U: Hata kodu
    end
    S->>S: Öz denetim
"#;
        let layout = parse_and_layout(src).expect("parse sequence");
        let (w, h) = layout.dimensions();
        assert!(w >= 320.0 && h >= 200.0);
        match &layout {
            MermaidLayout::Sequence(s) => {
                assert_eq!(s.participants.len(), 2);
                assert!(s.participants[0].is_actor);
                assert_eq!(s.blocks.len(), 1);
                assert_eq!(s.blocks[0].dividers.len(), 1);
                assert_eq!(s.messages.len(), 4);
                assert!(s.messages[3].is_self);
                assert_eq!(s.notes.len(), 1);
            }
            _ => panic!("expected sequence"),
        }
        let svg = layout.to_svg_string();
        assert!(svg.contains("Kullanıcı (Şükrü)"));
        assert!(svg.contains("ğüşiöçĞÜŞİÖÇ"));
        assert!(svg.contains("ALT"));
    }

    #[test]
    fn mermaid_escapes_xml_xss_in_labels_and_titles() {
        let src = r#"
flowchart TD
    subgraph s1["<script>alert(1)</script>"]
        A["<img src=x onerror=alert(1)>"] -->|&<>'"| B(Safe)
    end
"#;
        let svg = to_svg_string(src).expect("svg");
        assert!(!svg.contains("<script>"));
        assert!(!svg.contains("<img "));
        assert!(svg.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(svg.contains("&lt;img src=x onerror=alert(1)&gt;"));
        assert!(svg.contains("&amp;&lt;&gt;&#39;&quot;"));
    }

    #[test]
    fn invalid_diagram_returns_clean_error() {
        assert!(parse_and_layout("gantt\n  title Foo").is_err());
        assert!(parse_and_layout("   ").is_err());
    }

    #[test]
    fn flowchart_multibyte_utf8_nodes_and_brackets_no_panic() {
        let bare = "flowchart TD\n    ₺100 --> €200";
        let svg_bare = to_svg_string(bare).expect("bare currency nodes should render");
        assert!(svg_bare.contains("₺100"));
        assert!(svg_bare.contains("€200"));
        match parse_and_layout(bare).expect("parse bare") {
            MermaidLayout::Flowchart(f) => {
                assert_eq!(f.nodes.len(), 2);
                assert_eq!(f.edges.len(), 1);
            }
            _ => panic!("expected flowchart"),
        }

        let bracketed = "flowchart TD\n    A[₺] --> B[€]";
        match parse_and_layout(bracketed).expect("parse bracketed") {
            MermaidLayout::Flowchart(f) => {
                assert_eq!(f.nodes.len(), 2);
                assert_eq!(f.edges.len(), 1);
                assert_eq!(f.nodes[0].id, "A");
                assert_eq!(f.nodes[0].label_lines, vec!["₺".to_string()]);
                assert_eq!(f.nodes[1].id, "B");
                assert_eq!(f.nodes[1].label_lines, vec!["€".to_string()]);
            }
            _ => panic!("expected flowchart"),
        }

        let emoji_src = "flowchart TD\n    🚀Start --> 🎉End\n    C[✓ — Tamam] --> D[📄]";
        match parse_and_layout(emoji_src).expect("parse 4-byte emoji") {
            MermaidLayout::Flowchart(f) => {
                assert_eq!(f.nodes.len(), 4);
                assert_eq!(f.edges.len(), 2);
            }
            _ => panic!("expected flowchart"),
        }
    }

    #[test]
    fn wrap_label_lines_breaks_oversized_token_after_prefix() {
        let lines = vec![format!("Prefix: {}", "a".repeat(60))];
        let wrapped = wrap_label_lines(&lines, 28);
        assert!(wrapped.len() >= 4, "expected wrapped lines, got {wrapped:?}");
        for line in &wrapped {
            assert!(
                line.chars().count() <= 28,
                "line exceeded max_chars 28: '{}' ({})",
                line,
                line.chars().count()
            );
        }
    }

    #[test]
    fn quoted_node_id_with_brackets_and_seq_box_do_not_corrupt_parse() {
        let flow = r#"
flowchart TD
    "node[1]"[Quoted Source] --> B[Target]
"#;
        let res = parse_and_layout(flow);
        assert!(
            res.is_ok(),
            "Brackets inside quoted node identifier must not split shape delimiter: {res:?}"
        );

        let seq = r#"
sequenceDiagram
    box Internal
        participant A
        participant B
    end
    alt OK
        A->>B: ping
    end
"#;
        let seq_svg = to_svg_string(seq);
        assert!(
            seq_svg.is_ok(),
            "sequenceDiagram box..end before alt..end must render cleanly: {seq_svg:?}"
        );
    }
}
