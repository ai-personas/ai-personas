use super::detect::{
    strip_frontmatter_only, strip_mermaid_comment, strip_mermaid_directives, GraphBuilder,
};
use super::model::{
    DiagramFlavor, DiagramModel, EdgeStyle, GraphModel, LayoutDir, NodeShape, SeqBand, SeqMessage,
    SeqNote, SeqNotePlacement, SeqParticipant, SequenceModel,
};
use super::parse_mermaid_extra::{
    parse_mermaid_gantt, parse_mermaid_gitgraph, parse_mermaid_mindmap, parse_mermaid_pie,
    parse_mermaid_timeline,
};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Mermaid Parser (Flowchart, Sequence, State, Class, ER)
// ---------------------------------------------------------------------------

pub(super) fn parse_mermaid(source: &str) -> Result<(DiagramFlavor, DiagramModel), String> {
    let (body_raw, fm_title) = strip_frontmatter_only(source);
    let body = strip_mermaid_directives(body_raw);
    let mut lines = body.lines().peekable();

    let mut header_line = None;
    for raw in lines.by_ref() {
        let cleaned = strip_mermaid_comment(raw).trim();
        if cleaned.is_empty() {
            continue;
        }
        header_line = Some(cleaned);
        break;
    }
    let Some(header) = header_line else {
        return Err("Empty Mermaid diagram.".into());
    };
    let lower = header.to_ascii_lowercase();
    let remaining: Vec<&str> = lines.collect();

    if lower.starts_with("sequencediagram") {
        let model = parse_mermaid_sequence(&remaining, fm_title)?;
        return Ok((DiagramFlavor::MermaidSequence, DiagramModel::Sequence(model)));
    }
    if lower.starts_with("flowchart") || lower.starts_with("graph") {
        let dir = parse_mermaid_direction(header).unwrap_or(LayoutDir::TB);
        let model = parse_mermaid_flowchart(&remaining, dir, fm_title)?;
        return Ok((DiagramFlavor::MermaidFlowchart, DiagramModel::Graph(model)));
    }
    if lower.starts_with("statediagram") {
        let model = parse_mermaid_state(&remaining, fm_title)?;
        return Ok((DiagramFlavor::MermaidState, DiagramModel::Graph(model)));
    }
    if lower.starts_with("classdiagram") {
        let model = parse_mermaid_class(&remaining, fm_title)?;
        return Ok((DiagramFlavor::MermaidClass, DiagramModel::Graph(model)));
    }
    if lower.starts_with("erdiagram") {
        let model = parse_mermaid_er(&remaining, fm_title)?;
        return Ok((DiagramFlavor::MermaidEr, DiagramModel::Graph(model)));
    }
    if lower == "pie" || lower.starts_with("pie ") {
        let model = parse_mermaid_pie(header, &remaining, fm_title)?;
        return Ok((DiagramFlavor::MermaidPie, DiagramModel::Pie(model)));
    }
    if lower == "gantt" || lower.starts_with("gantt ") {
        let model = parse_mermaid_gantt(&remaining, fm_title)?;
        return Ok((DiagramFlavor::MermaidGantt, DiagramModel::Timeline(model)));
    }
    if lower == "timeline" || lower.starts_with("timeline ") {
        let model = parse_mermaid_timeline(&remaining, fm_title)?;
        return Ok((DiagramFlavor::MermaidTimeline, DiagramModel::Timeline(model)));
    }
    if lower == "mindmap" || lower.starts_with("mindmap ") {
        let model = parse_mermaid_mindmap(&remaining, fm_title)?;
        return Ok((DiagramFlavor::MermaidMindmap, DiagramModel::Graph(model)));
    }
    if lower == "gitgraph" || lower.starts_with("gitgraph ") || lower.starts_with("gitgraph:") {
        let model = parse_mermaid_gitgraph(header, &remaining, fm_title)?;
        return Ok((DiagramFlavor::MermaidGitGraph, DiagramModel::Graph(model)));
    }

    Err("Unrecognized Mermaid diagram header.".into())
}

pub(super) fn parse_mermaid_direction(line: &str) -> Option<LayoutDir> {
    let mut parts = line.split_whitespace();
    let _kw = parts.next()?;
    let dir = parts
        .next()?
        .trim_end_matches([';', ':'])
        .to_ascii_uppercase();
    match dir.as_str() {
        "LR" => Some(LayoutDir::LR),
        "RL" => Some(LayoutDir::RL),
        "BT" => Some(LayoutDir::BT),
        "TB" | "TD" => Some(LayoutDir::TB),
        _ => None,
    }
}

fn split_statements_semicolon(line: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut sq = 0i32;
    let mut paren = 0i32;
    let mut brace = 0i32;

    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '[' if !in_quotes => sq += 1,
            ']' if !in_quotes => sq = (sq - 1).max(0),
            '(' if !in_quotes => paren += 1,
            ')' if !in_quotes => paren = (paren - 1).max(0),
            '{' if !in_quotes => brace += 1,
            '}' if !in_quotes => brace = (brace - 1).max(0),
            ';' if !in_quotes && sq == 0 && paren == 0 && brace == 0 => {
                let slice = line[start..idx].trim();
                if !slice.is_empty() {
                    parts.push(slice);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = line[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

pub(super) fn clean_mermaid_label(raw: &str) -> String {
    let t = raw.trim();
    let unquoted = t
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(t);
    unquoted
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<br>", "\n")
        .replace("\\n", "\n")
        .trim()
        .to_owned()
}

fn parse_mermaid_node_spec(raw: &str) -> Option<(String, Option<String>, Option<NodeShape>)> {
    // Strip optional `:::className` suffix.
    let s = raw.trim().split(":::").next().unwrap_or("").trim();
    if s.is_empty() {
        return None;
    }

    let mut id_end = s.len();
    for (idx, ch) in s.char_indices() {
        if matches!(ch, '[' | '(' | '{') {
            id_end = idx;
            break;
        }
    }
    let id = s[..id_end].trim();
    if id.is_empty() {
        return None;
    }
    let rest = s[id_end..].trim();
    if rest.is_empty() {
        return Some((id.to_owned(), None, None));
    }

    let (inner, shape) = if let Some(x) = rest.strip_prefix("([").and_then(|r| r.strip_suffix("])")) {
        (x, NodeShape::Stadium)
    } else if let Some(x) = rest.strip_prefix("(((").and_then(|r| r.strip_suffix(")))")) {
        (x, NodeShape::Circle)
    } else if let Some(x) = rest.strip_prefix("((").and_then(|r| r.strip_suffix("))")) {
        (x, NodeShape::Circle)
    } else if let Some(x) = rest.strip_prefix("{{").and_then(|r| r.strip_suffix("}}")) {
        (x, NodeShape::Diamond)
    } else if let Some(x) = rest.strip_prefix("[(").and_then(|r| r.strip_suffix(")]")) {
        (x, NodeShape::Stadium)
    } else if let Some(x) = rest.strip_prefix("[[").and_then(|r| r.strip_suffix("]]")) {
        (x, NodeShape::Box)
    } else if let Some(x) = rest.strip_prefix("[/").and_then(|r| r.strip_suffix("/]")) {
        (x, NodeShape::Box)
    } else if let Some(x) = rest.strip_prefix("[\\").and_then(|r| r.strip_suffix("\\]")) {
        (x, NodeShape::Box)
    } else if let Some(x) = rest.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        (x, NodeShape::Box)
    } else if let Some(x) = rest.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        (x, NodeShape::Rounded)
    } else if let Some(x) = rest.strip_prefix('{').and_then(|r| r.strip_suffix('}')) {
        (x, NodeShape::Diamond)
    } else {
        return Some((id.to_owned(), None, None));
    };

    Some((id.to_owned(), Some(clean_mermaid_label(inner)), Some(shape)))
}

#[derive(Clone, Debug)]
struct MermaidArrow {
    label: Option<String>,
    style: EdgeStyle,
    directed: bool,
    bidirectional: bool,
}

fn match_mermaid_arrow_at(s: &str) -> Option<(usize, MermaidArrow)> {
    // Inline labeled arrows first: `-- text -->`, `-. text .->`, `== text ==>`, `-- text ---`
    if let Some(rest) = s.strip_prefix("-. ") {
        if let Some(end_pos) = rest.find(" .->") {
            let lbl = clean_mermaid_label(&rest[..end_pos]);
            return Some((
                3 + end_pos + 4,
                MermaidArrow {
                    label: Some(lbl),
                    style: EdgeStyle::Dashed,
                    directed: true,
                    bidirectional: false,
                },
            ));
        }
    }
    if let Some(rest) = s.strip_prefix("== ") {
        if let Some(end_pos) = rest.find(" ==>") {
            let lbl = clean_mermaid_label(&rest[..end_pos]);
            return Some((
                3 + end_pos + 4,
                MermaidArrow {
                    label: Some(lbl),
                    style: EdgeStyle::Thick,
                    directed: true,
                    bidirectional: false,
                },
            ));
        }
    }
    if let Some(rest) = s.strip_prefix("-- ") {
        if let Some(end_pos) = rest.find(" -->") {
            let lbl = clean_mermaid_label(&rest[..end_pos]);
            return Some((
                3 + end_pos + 4,
                MermaidArrow {
                    label: Some(lbl),
                    style: EdgeStyle::Solid,
                    directed: true,
                    bidirectional: false,
                },
            ));
        }
        if let Some(end_pos) = rest.find(" ---") {
            let lbl = clean_mermaid_label(&rest[..end_pos]);
            return Some((
                3 + end_pos + 4,
                MermaidArrow {
                    label: Some(lbl),
                    style: EdgeStyle::Solid,
                    directed: false,
                    bidirectional: false,
                },
            ));
        }
    }

    // Standard connectors (longest first).
    let connectors: &[(&str, EdgeStyle, bool, bool)] = &[
        ("<-->", EdgeStyle::Solid, true, true),
        ("<-.->", EdgeStyle::Dashed, true, true),
        ("<==>", EdgeStyle::Thick, true, true),
        ("-.->", EdgeStyle::Dashed, true, false),
        ("-..->", EdgeStyle::Dashed, true, false),
        ("===>", EdgeStyle::Thick, true, false),
        ("==>", EdgeStyle::Thick, true, false),
        ("===", EdgeStyle::Thick, false, false),
        ("--->", EdgeStyle::Solid, true, false),
        ("-->", EdgeStyle::Solid, true, false),
        ("--o", EdgeStyle::Solid, true, false),
        ("--x", EdgeStyle::Solid, true, false),
        ("o--o", EdgeStyle::Solid, false, true),
        ("x--x", EdgeStyle::Solid, false, true),
        ("-.-", EdgeStyle::Dashed, false, false),
        ("---", EdgeStyle::Solid, false, false),
    ];

    for &(pat, style, directed, bidirectional) in connectors {
        if let Some(after) = s.strip_prefix(pat) {
            let mut consumed = pat.len();
            let mut label = None;
            let trimmed_after = after.trim_start();
            let ws_skip = after.len() - trimmed_after.len();
            if let Some(pipe_rest) = trimmed_after.strip_prefix('|') {
                if let Some(close_pipe) = pipe_rest.find('|') {
                    label = Some(clean_mermaid_label(&pipe_rest[..close_pipe]));
                    consumed += ws_skip + 1 + close_pipe + 1;
                }
            }
            return Some((
                consumed,
                MermaidArrow {
                    label,
                    style,
                    directed,
                    bidirectional,
                },
            ));
        }
    }
    None
}

fn split_mermaid_edge_chain(stmt: &str) -> (Vec<&str>, Vec<MermaidArrow>) {
    let mut segments = Vec::new();
    let mut arrows = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    let bytes = stmt.as_bytes();
    let mut in_quotes = false;
    let mut sq = 0i32;
    let mut paren = 0i32;
    let mut brace = 0i32;

    while i < bytes.len() {
        let Some(ch) = stmt[i..].chars().next() else {
            break;
        };
        if ch == '"' {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes {
            match ch {
                '[' => {
                    sq += 1;
                    i += 1;
                    continue;
                }
                ']' => {
                    sq = (sq - 1).max(0);
                    i += 1;
                    continue;
                }
                '(' => {
                    paren += 1;
                    i += 1;
                    continue;
                }
                ')' => {
                    paren = (paren - 1).max(0);
                    i += 1;
                    continue;
                }
                '{' => {
                    brace += 1;
                    i += 1;
                    continue;
                }
                '}' => {
                    brace = (brace - 1).max(0);
                    i += 1;
                    continue;
                }
                _ => {}
            }
            if sq == 0 && paren == 0 && brace == 0 {
                if let Some((len, arrow)) = match_mermaid_arrow_at(&stmt[i..]) {
                    let left = stmt[seg_start..i].trim();
                    if !left.is_empty() {
                        segments.push(left);
                        arrows.push(arrow);
                        i += len;
                        seg_start = i;
                        continue;
                    }
                }
            }
        }
        i += ch.len_utf8();
    }
    let tail = stmt[seg_start..].trim();
    if !tail.is_empty() {
        segments.push(tail);
    }
    (segments, arrows)
}

fn parse_mermaid_node_group(
    segment: &str,
    builder: &mut GraphBuilder,
    cluster: Option<usize>,
) -> Vec<usize> {
    let mut ids = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut depth = 0i32;
    for (idx, ch) in segment.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '[' | '(' | '{' if !in_quotes => depth += 1,
            ']' | ')' | '}' if !in_quotes => depth = (depth - 1).max(0),
            '&' if !in_quotes && depth == 0 => {
                if let Some((id, lbl, sh)) = parse_mermaid_node_spec(&segment[start..idx]) {
                    if let Some(node_idx) = builder.ensure_node(&id, lbl, sh, cluster) {
                        ids.push(node_idx);
                    }
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if let Some((id, lbl, sh)) = parse_mermaid_node_spec(&segment[start..]) {
        if let Some(node_idx) = builder.ensure_node(&id, lbl, sh, cluster) {
            ids.push(node_idx);
        }
    }
    ids
}

fn parse_mermaid_flowchart(
    lines: &[&str],
    default_dir: LayoutDir,
    title: Option<String>,
) -> Result<GraphModel, String> {
    let mut builder = GraphBuilder::new();
    builder.default_dir = default_dir;
    builder.title = title;
    let mut cluster_stack: Vec<Option<usize>> = Vec::new();

    for raw in lines {
        let cleaned = strip_mermaid_comment(raw).trim();
        if cleaned.is_empty() {
            continue;
        }
        for stmt in split_statements_semicolon(cleaned) {
            let lower = stmt.to_ascii_lowercase();
            if lower.starts_with("acctitle") {
                if let Some((_, val)) = stmt.split_once(':') {
                    let t = clean_mermaid_label(val);
                    if !t.is_empty() && builder.title.is_none() {
                        builder.title = Some(t);
                    }
                }
                continue;
            }
            if lower.starts_with("classdef ")
                || lower.starts_with("class ")
                || lower.starts_with("style ")
                || lower.starts_with("linkstyle ")
                || lower.starts_with("click ")
                || lower.starts_with("accdescr")
            {
                continue;
            }
            if lower.starts_with("direction ") {
                if let Some(d) = parse_mermaid_direction(stmt) {
                    if cluster_stack.is_empty() {
                        builder.default_dir = d;
                    }
                }
                continue;
            }
            if lower == "end" {
                cluster_stack.pop();
                continue;
            }
            if lower == "subgraph"
                || lower.starts_with("subgraph ")
                || lower.starts_with("subgraph\t")
            {
                let rest = stmt.get(8..).unwrap_or("").trim();
                let clabel = if let Some(b_start) = rest.find('[') {
                    let label_part = rest[b_start + 1..].trim().trim_end_matches(']');
                    let cleaned = clean_mermaid_label(label_part);
                    if cleaned.is_empty() {
                        format!("Group {}", builder.clusters.len() + 1)
                    } else {
                        cleaned
                    }
                } else {
                    let cleaned = clean_mermaid_label(rest);
                    if cleaned.is_empty() {
                        format!("Group {}", builder.clusters.len() + 1)
                    } else {
                        cleaned
                    }
                };
                let cid = builder.add_cluster(clabel);
                cluster_stack.push(cid);
                continue;
            }

            let active_cluster = cluster_stack.last().copied().flatten();
            let (segments, arrows) = split_mermaid_edge_chain(stmt);
            if arrows.is_empty() {
                if let Some(seg) = segments.first() {
                    let _ = parse_mermaid_node_group(seg, &mut builder, active_cluster);
                }
            } else {
                let mut groups: Vec<Vec<usize>> = Vec::with_capacity(segments.len());
                for seg in &segments {
                    groups.push(parse_mermaid_node_group(seg, &mut builder, active_cluster));
                }
                for (idx, arrow) in arrows.iter().enumerate() {
                    if builder.edges_at_limit() {
                        break;
                    }
                    if let (Some(src_g), Some(dst_g)) = (groups.get(idx), groups.get(idx + 1)) {
                        for &u in src_g {
                            if builder.edges_at_limit() {
                                break;
                            }
                            for &v in dst_g {
                                if !builder.add_edge(
                                    u,
                                    v,
                                    arrow.label.clone(),
                                    arrow.style,
                                    arrow.directed,
                                    arrow.bidirectional,
                                ) {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    builder.finish()
}

fn parse_mermaid_sequence(lines: &[&str], title: Option<String>) -> Result<SequenceModel, String> {
    let mut participants: Vec<SeqParticipant> = Vec::new();
    let mut p_index: HashMap<String, usize> = HashMap::new();
    let mut messages: Vec<SeqMessage> = Vec::new();
    let mut bands: Vec<SeqBand> = Vec::new();
    let mut notes: Vec<SeqNote> = Vec::new();
    let mut open_bands: Vec<(String, String, usize)> = Vec::new();
    let mut autonumber = false;
    let mut seq_title = title;

    let ensure_participant = |id: &str,
                              label: Option<&str>,
                              is_actor: bool,
                              participants: &mut Vec<SeqParticipant>,
                              p_index: &mut HashMap<String, usize>|
     -> usize {
        let key = id.trim();
        if let Some(&idx) = p_index.get(key) {
            if let Some(lbl) = label {
                if !lbl.trim().is_empty() {
                    participants[idx].label = clean_mermaid_label(lbl);
                }
            }
            if is_actor {
                participants[idx].is_actor = true;
            }
            return idx;
        }
        let idx = participants.len();
        participants.push(SeqParticipant {
            id: key.to_owned(),
            label: label
                .map(clean_mermaid_label)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| key.to_owned()),
            is_actor,
        });
        p_index.insert(key.to_owned(), idx);
        idx
    };

    for raw in lines {
        let line = strip_mermaid_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower == "autonumber" {
            autonumber = true;
            continue;
        }
        if lower.starts_with("title:") || lower.starts_with("title ") {
            let rest = line[5..].trim_start_matches(':').trim();
            if !rest.is_empty() {
                seq_title = Some(clean_mermaid_label(rest));
            }
            continue;
        }
        if lower.starts_with("activate ")
            || lower.starts_with("deactivate ")
            || lower.starts_with("box ")
            || lower.starts_with("create ")
            || lower.starts_with("destroy ")
        {
            continue;
        }
        if lower.starts_with("participant ") || lower.starts_with("actor ") {
            let is_actor = lower.starts_with("actor ");
            let rest = if is_actor {
                &line[6..]
            } else {
                &line[12..]
            }
            .trim();
            let rest_lower = rest.to_ascii_lowercase();
            if let Some(as_pos) = rest_lower.find(" as ") {
                let id = rest[..as_pos].trim();
                let lbl = rest[as_pos + 4..].trim();
                ensure_participant(id, Some(lbl), is_actor, &mut participants, &mut p_index);
            } else if !rest.is_empty() {
                ensure_participant(rest, None, is_actor, &mut participants, &mut p_index);
            }
            continue;
        }
        // Control blocks
        let mut matched_band = false;
        for kw in ["loop", "alt", "opt", "par", "critical", "rect"] {
            if lower == kw || lower.starts_with(&format!("{kw} ")) {
                let lbl = line[kw.len()..].trim().to_owned();
                open_bands.push((kw.to_ascii_uppercase(), lbl, messages.len()));
                matched_band = true;
                break;
            }
        }
        if matched_band {
            continue;
        }
        if lower == "else" || lower.starts_with("else ") || lower == "and" || lower.starts_with("and ") {
            if let Some((kind, label, start_row)) = open_bands.pop() {
                let end_row = messages.len().saturating_sub(1);
                if messages.len() > start_row {
                    bands.push(SeqBand {
                        kind,
                        label,
                        start_row,
                        end_row,
                    });
                }
                let next_kw = if lower.starts_with("else") { "ELSE" } else { "AND" };
                let rest = line.split_once(' ').map(|(_, r)| r.trim()).unwrap_or("");
                open_bands.push((next_kw.to_owned(), rest.to_owned(), messages.len()));
            }
            continue;
        }
        if lower == "end" {
            if let Some((kind, label, start_row)) = open_bands.pop() {
                if messages.len() > start_row {
                    bands.push(SeqBand {
                        kind,
                        label,
                        start_row,
                        end_row: messages.len() - 1,
                    });
                }
            }
            continue;
        }
        // Notes: `Note over A,B: text`, `Note right of A: text`, `Note left of A: text`
        if lower.starts_with("note ") {
            if let Some((head, body)) = line.split_once(':') {
                let h = head[5..].trim();
                let h_low = h.to_ascii_lowercase();
                let (placement, target_spec) = if h_low.starts_with("over ") {
                    (SeqNotePlacement::Over, h[5..].trim())
                } else if h_low.starts_with("right of ") {
                    (SeqNotePlacement::RightOf, h[9..].trim())
                } else if h_low.starts_with("left of ") {
                    (SeqNotePlacement::LeftOf, h[8..].trim())
                } else {
                    (SeqNotePlacement::Over, h)
                };
                let mut targets = target_spec.split(',').map(str::trim).filter(|s| !s.is_empty());
                if let Some(first) = targets.next() {
                    let from = ensure_participant(first, None, false, &mut participants, &mut p_index);
                    let to = targets
                        .next()
                        .map(|t| ensure_participant(t, None, false, &mut participants, &mut p_index))
                        .unwrap_or(from);
                    notes.push(SeqNote {
                        row: messages.len(),
                        from,
                        to,
                        placement,
                        text: clean_mermaid_label(body),
                    });
                }
            }
            continue;
        }

        // Message arrows: longest first (including bidirectional `<<->>` and `<<-->>`)
        let arrow_specs: &[(&str, bool, bool, bool, bool)] = &[
            ("<<-->>", true, false, false, true),
            ("<<->>", false, false, false, true),
            ("-->>", true, false, false, false),
            ("->>", false, false, false, false),
            ("-->", true, false, false, false),
            ("->", false, false, false, false),
            ("--x", true, false, true, false),
            ("-x", false, false, true, false),
            ("--)", true, true, false, false),
            ("-)", false, true, false, false),
        ];
        for &(pat, dashed, async_arrow, cross_end, bidirectional) in arrow_specs {
            if let Some(pos) = line.find(pat) {
                let left = line[..pos].trim();
                let right_all = line[pos + pat.len()..].trim();
                let (right_raw, msg_text) = match right_all.split_once(':') {
                    Some((r, m)) => (r.trim(), clean_mermaid_label(m)),
                    None => (right_all, String::new()),
                };
                // Strip leading `+` or `-` activation shorthand on target participant.
                let right = right_raw
                    .strip_prefix('+')
                    .or_else(|| right_raw.strip_prefix('-'))
                    .unwrap_or(right_raw)
                    .trim();
                if !left.is_empty() && !right.is_empty() {
                    let from =
                        ensure_participant(left, None, false, &mut participants, &mut p_index);
                    let to =
                        ensure_participant(right, None, false, &mut participants, &mut p_index);
                    messages.push(SeqMessage {
                        from,
                        to,
                        label: msg_text,
                        dashed,
                        async_arrow,
                        cross_end,
                        bidirectional,
                    });
                }
                break;
            }
        }
    }

    if participants.is_empty() {
        return Err("Sequence diagram contains no participants.".into());
    }

    Ok(SequenceModel {
        title: seq_title,
        autonumber,
        participants,
        messages,
        bands,
        notes,
    })
}

fn parse_mermaid_state(lines: &[&str], title: Option<String>) -> Result<GraphModel, String> {
    let mut builder = GraphBuilder::new();
    builder.title = title;
    let mut cluster_stack: Vec<Option<usize>> = Vec::new();

    for raw in lines {
        let line = strip_mermaid_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("direction ") {
            if let Some(d) = parse_mermaid_direction(line) {
                builder.default_dir = d;
            }
            continue;
        }
        if line == "}" {
            cluster_stack.pop();
            continue;
        }
        if lower.starts_with("state ") && line.ends_with('{') {
            let inner = line[6..line.len() - 1].trim();
            let inner_low = inner.to_ascii_lowercase();
            let name = if let Some(as_pos) = inner_low.find(" as ") {
                clean_mermaid_label(inner[..as_pos].trim())
            } else {
                clean_mermaid_label(inner)
            };
            let cid = builder.add_cluster(if name.is_empty() {
                format!("State {}", builder.clusters.len() + 1)
            } else {
                name
            });
            cluster_stack.push(cid);
            continue;
        }
        if lower.starts_with("state ") && lower.contains(" as ") {
            let rest = &line[6..];
            let rest_low = rest.to_ascii_lowercase();
            if let Some(pos) = rest_low.find(" as ") {
                let lbl = clean_mermaid_label(rest[..pos].trim());
                let id = rest[pos + 4..].trim();
                let _ = builder.ensure_node(
                    id,
                    Some(lbl),
                    Some(NodeShape::Rounded),
                    cluster_stack.last().copied().flatten(),
                );
            }
            continue;
        }
        if let Some(arrow_pos) = line.find("-->") {
            let left = line[..arrow_pos].trim();
            let right_all = line[arrow_pos + 3..].trim();
            let (right, lbl) = match right_all.split_once(':') {
                Some((r, m)) => (r.trim(), Some(clean_mermaid_label(m))),
                None => (right_all, None),
            };
            let active = cluster_stack.last().copied().flatten();
            let start_id = match active {
                Some(cid) => format!("__start_c{cid}__"),
                None => "__start__".to_owned(),
            };
            let end_id = match active {
                Some(cid) => format!("__end_c{cid}__"),
                None => "__end__".to_owned(),
            };
            let u = if left == "[*]" {
                builder.ensure_node(&start_id, Some("Start".into()), Some(NodeShape::Circle), active)
            } else {
                builder.ensure_node(left, None, Some(NodeShape::Rounded), active)
            };
            let v = if right == "[*]" {
                builder.ensure_node(&end_id, Some("End".into()), Some(NodeShape::Circle), active)
            } else {
                builder.ensure_node(right, None, Some(NodeShape::Rounded), active)
            };
            if let (Some(u), Some(v)) = (u, v) {
                builder.add_edge(u, v, lbl, EdgeStyle::Solid, true, false);
            }
            continue;
        }
        if let Some((id, desc)) = line.split_once(':') {
            let id = id.trim();
            let desc = desc.trim();
            if !id.is_empty() && !id.contains(' ') {
                if let Some(idx) = builder.ensure_node(
                    id,
                    Some(format!("{id}\n{desc}")),
                    Some(NodeShape::Rounded),
                    cluster_stack.last().copied().flatten(),
                ) {
                    builder.nodes[idx].detail = Some(desc.to_owned());
                }
            }
        }
    }
    builder.finish()
}

fn parse_mermaid_class(lines: &[&str], title: Option<String>) -> Result<GraphModel, String> {
    let mut builder = GraphBuilder::new();
    builder.title = title;
    let mut current_class: Option<usize> = None;
    let mut class_members: HashMap<usize, Vec<String>> = HashMap::new();

    for raw in lines {
        let line = strip_mermaid_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(idx) = current_class {
            if line == "}" {
                current_class = None;
                continue;
            }
            class_members.entry(idx).or_default().push(line.to_owned());
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("title:") || lower.starts_with("title ") {
            let t = clean_mermaid_label(line[5..].trim_start_matches(':'));
            if !t.is_empty() {
                builder.title = Some(t);
            }
            continue;
        }
        if lower.starts_with("direction ") {
            if let Some(d) = parse_mermaid_direction(line) {
                builder.default_dir = d;
            }
            continue;
        }
        if lower.starts_with("note ") || lower.starts_with("link ") || lower.starts_with("style ") || lower.starts_with("classdef ") {
            continue;
        }
        if lower.starts_with("class ") {
            let rest = &line[6..];
            let name = rest.trim_end_matches('{').trim();
            let name = name.split_whitespace().next().unwrap_or(name);
            if !name.is_empty() {
                if let Some(idx) =
                    builder.ensure_node(name, Some(name.to_owned()), Some(NodeShape::Box), None)
                {
                    if line.ends_with('{') {
                        current_class = Some(idx);
                    }
                }
            }
            continue;
        }
        // Class relationship arrows
        let rels: &[(&str, EdgeStyle, bool, bool)] = &[
            ("<|--", EdgeStyle::Solid, true, true),
            ("--|>", EdgeStyle::Solid, true, false),
            ("<|..", EdgeStyle::Dashed, true, true),
            ("..|>", EdgeStyle::Dashed, true, false),
            ("*--", EdgeStyle::Thick, false, false),
            ("--*", EdgeStyle::Thick, false, false),
            ("o--", EdgeStyle::Solid, false, false),
            ("--o", EdgeStyle::Solid, false, false),
            ("-->", EdgeStyle::Solid, true, false),
            ("<--", EdgeStyle::Solid, true, true),
            ("..>", EdgeStyle::Dashed, true, false),
            ("<..", EdgeStyle::Dashed, true, true),
            ("--", EdgeStyle::Solid, false, false),
            ("..", EdgeStyle::Dashed, false, false),
        ];
        let mut matched_rel = false;
        for &(pat, style, directed, reverse) in rels {
            if let Some(pos) = line.find(pat) {
                let (before_label, lbl) = match line.split_once(':') {
                    Some((a, b)) => (a, Some(clean_mermaid_label(b))),
                    None => (line, None),
                };
                if pos + pat.len() > before_label.len() {
                    continue;
                }
                let lhs = before_label[..pos].trim();
                let rhs = before_label[pos + pat.len()..].trim();
                let left_id = lhs.split_whitespace().next().unwrap_or("").trim_matches('"');
                let right_id = rhs.split_whitespace().last().unwrap_or("").trim_matches('"');
                if !left_id.is_empty() && !right_id.is_empty() {
                    if let (Some(a), Some(b)) = (
                        builder.ensure_node(left_id, None, Some(NodeShape::Box), None),
                        builder.ensure_node(right_id, None, Some(NodeShape::Box), None),
                    ) {
                        if reverse {
                            builder.add_edge(b, a, lbl, style, directed, false);
                        } else {
                            builder.add_edge(a, b, lbl, style, directed, false);
                        }
                    }
                    matched_rel = true;
                }
                break;
            }
        }
        if matched_rel {
            continue;
        }
        // Single-line member syntax: `ClassName : +String member`
        if let Some((cls_raw, member_raw)) = line.split_once(':') {
            let cls = cls_raw.trim().trim_matches('"');
            let member = member_raw.trim();
            if !cls.is_empty() && !cls.contains(' ') && !member.is_empty() {
                if let Some(idx) = builder.ensure_node(cls, None, Some(NodeShape::Box), None) {
                    class_members.entry(idx).or_default().push(member.to_owned());
                }
            }
        }
    }

    for (idx, members) in class_members {
        if !members.is_empty() && idx < builder.nodes.len() {
            let preview: Vec<&str> = members.iter().take(3).map(String::as_str).collect();
            let extra = members.len().saturating_sub(3);
            let mut lbl = builder.nodes[idx].id.clone();
            for m in preview {
                lbl.push('\n');
                lbl.push_str(m);
            }
            if extra > 0 {
                lbl.push_str(&format!("\n+{extra} more"));
            }
            builder.nodes[idx].label = lbl;
            builder.nodes[idx].detail = Some(members.join("\n"));
        }
    }
    builder.finish()
}

/// Parse Mermaid ER relationship lines both with and without spaces around connectors
/// (e.g., `CUSTOMER ||--o{ ORDER` and `CUSTOMER||--o{ORDER`).
fn parse_er_relation(rel_part: &str) -> Option<(String, String, String, EdgeStyle)> {
    // Locate `--` or `..` outside quotes.
    let bytes = rel_part.as_bytes();
    let mut in_quotes = false;
    let mut mid_pos = None;
    let mut is_dashed = false;
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'"' {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes {
            if bytes[i] == b'-' && bytes[i + 1] == b'-' {
                mid_pos = Some(i);
                is_dashed = false;
                break;
            }
            if bytes[i] == b'.' && bytes[i + 1] == b'.' {
                mid_pos = Some(i);
                is_dashed = true;
                break;
            }
        }
        i += 1;
    }
    let mid = mid_pos?;
    let before = &rel_part[..mid];
    let after = &rel_part[mid + 2..];

    // Match left cardinality immediately preceding `--` / `..`.
    let before_trim = before.trim_end();
    let left_card_pats: &[&str] = &["}|", "}o", "||", "|o", "o|", "o{", "|{", "}", "|"];
    let mut left_card = "";
    let mut left_entity_raw = before_trim;
    for &pat in left_card_pats {
        if let Some(prefix) = before_trim.strip_suffix(pat) {
            // Avoid stealing a trailing 'o' from an identifier unless preceded by whitespace/quote/non-alnum.
            if pat.starts_with('o') {
                let prev_alnum = prefix
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
                if prev_alnum {
                    continue;
                }
            }
            left_card = pat;
            left_entity_raw = prefix.trim();
            break;
        }
    }

    // Match right cardinality immediately following `--` / `..`.
    let after_trim = after.trim_start();
    let right_card_pats: &[&str] = &["o{", "|{", "||", "o|", "|o", "}|", "}o", "{", "|"];
    let mut right_card = "";
    let mut right_entity_raw = after_trim;
    for &pat in right_card_pats {
        if let Some(suffix) = after_trim.strip_prefix(pat) {
            if pat.ends_with('o') {
                let next_alnum = suffix
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
                if next_alnum {
                    continue;
                }
            }
            right_card = pat;
            right_entity_raw = suffix.trim();
            break;
        }
    }

    let left_id = left_entity_raw.trim_matches('"').trim();
    let right_id = right_entity_raw.trim_matches('"').trim();
    if left_id.is_empty() || right_id.is_empty() {
        return None;
    }
    let connector = format!("{left_card}{}{right_card}", if is_dashed { ".." } else { "--" });
    let style = if is_dashed {
        EdgeStyle::Dashed
    } else {
        EdgeStyle::Solid
    };
    Some((left_id.to_owned(), connector, right_id.to_owned(), style))
}

fn parse_mermaid_er(lines: &[&str], title: Option<String>) -> Result<GraphModel, String> {
    let mut builder = GraphBuilder::new();
    builder.title = title;
    let mut in_entity: Option<(usize, Vec<String>)> = None;

    for raw in lines {
        let line = strip_mermaid_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some((idx, ref mut fields)) = in_entity {
            if line == "}" {
                if !fields.is_empty() {
                    builder.nodes[idx].detail = Some(fields.join("\n"));
                }
                in_entity = None;
                continue;
            }
            fields.push(line.to_owned());
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("direction ") {
            if let Some(d) = parse_mermaid_direction(line) {
                builder.default_dir = d;
            }
            continue;
        }
        if line.ends_with('{') {
            let name = line.trim_end_matches('{').trim().trim_matches('"');
            if !name.is_empty() && !name.contains(' ') {
                if let Some(idx) =
                    builder.ensure_node(name, Some(name.to_owned()), Some(NodeShape::Box), None)
                {
                    in_entity = Some((idx, Vec::new()));
                }
            }
            continue;
        }
        // ER relationship: `ENTITY_A ||--o{ ENTITY_B : "places"` or `CUSTOMER||--o{ORDER : places`
        let (rel_part, lbl) = match line.split_once(':') {
            Some((r, l)) => (r.trim(), Some(clean_mermaid_label(l))),
            None => (line, None),
        };
        if let Some((left_id, conn, right_id, style)) = parse_er_relation(rel_part) {
            if let (Some(a), Some(b)) = (
                builder.ensure_node(&left_id, None, Some(NodeShape::Box), None),
                builder.ensure_node(&right_id, None, Some(NodeShape::Box), None),
            ) {
                let full_label = match lbl {
                    Some(l) if !l.is_empty() => Some(l),
                    _ => Some(conn),
                };
                builder.add_edge(a, b, full_label, style, false, false);
            }
        }
    }
    builder.finish()
}

#[cfg(test)]
mod tests {
    use super::super::detect::MAX_DIAGRAM_EDGES;
    use super::*;

    #[test]
    fn parse_mermaid_flowchart_caps_cartesian_edge_bomb() {
        let lhs = (0..300)
            .map(|i| format!("A{i}"))
            .collect::<Vec<_>>()
            .join(" & ");
        let rhs = (0..300)
            .map(|i| format!("B{i}"))
            .collect::<Vec<_>>()
            .join(" & ");
        let src = format!("flowchart LR\n{lhs} --> {rhs}\n");
        let (_, model) = parse_mermaid(&src).expect("mermaid edge bomb should parse within cap");
        let DiagramModel::Graph(g) = model else {
            panic!("expected graph model");
        };
        assert_eq!(g.edges.len(), MAX_DIAGRAM_EDGES);
        assert_eq!(g.nodes.len(), 600);
    }
}
