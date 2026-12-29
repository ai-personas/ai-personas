use super::detect::GraphBuilder;
use super::model::{DiagramFlavor, DiagramModel, EdgeStyle, LayoutDir, NodeShape};
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// Graphviz DOT Parser
// ---------------------------------------------------------------------------

const MAX_DOT_DEPTH: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
enum DotTok {
    Ident(String),
    Str(String),
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Semi,
    Comma,
    Eq,
    Arrow,
    DashDash,
}

fn tokenize_dot(src: &str) -> Vec<DotTok> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        let b = bytes[i];
        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment // or #
        if (b == b'/' && i + 1 < len && bytes[i + 1] == b'/') || b == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment /* ... */
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Quoted string "..."
        if b == b'"' {
            i += 1;
            let mut buf = String::new();
            while i < len {
                let Some(ch) = src[i..].chars().next() else {
                    break;
                };
                i += ch.len_utf8();
                if ch == '"' {
                    break;
                }
                if ch == '\\' && i < len {
                    let Some(esc) = src[i..].chars().next() else {
                        break;
                    };
                    i += esc.len_utf8();
                    match esc {
                        'n' | 'l' | 'r' => buf.push('\n'),
                        't' => buf.push(' '),
                        '"' => buf.push('"'),
                        '\\' => buf.push('\\'),
                        other => buf.push(other),
                    }
                } else {
                    buf.push(ch);
                }
            }
            out.push(DotTok::Str(buf));
            continue;
        }
        // HTML-like label <...>
        if b == b'<' {
            i += 1;
            let mut depth = 1i32;
            let start = i;
            while i < len && depth > 0 {
                if bytes[i] == b'<' {
                    depth += 1;
                } else if bytes[i] == b'>' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                i += 1;
            }
            let raw = &src[start..i];
            if i < len && bytes[i] == b'>' {
                i += 1;
            }
            out.push(DotTok::Str(strip_simple_html_tags(raw)));
            continue;
        }
        // Operators & punctuation
        match b {
            b'{' => {
                out.push(DotTok::LBrace);
                i += 1;
                continue;
            }
            b'}' => {
                out.push(DotTok::RBrace);
                i += 1;
                continue;
            }
            b'[' => {
                out.push(DotTok::LBracket);
                i += 1;
                continue;
            }
            b']' => {
                out.push(DotTok::RBracket);
                i += 1;
                continue;
            }
            b';' => {
                out.push(DotTok::Semi);
                i += 1;
                continue;
            }
            b',' => {
                out.push(DotTok::Comma);
                i += 1;
                continue;
            }
            b'=' => {
                out.push(DotTok::Eq);
                i += 1;
                continue;
            }
            b'-' if i + 1 < len && bytes[i + 1] == b'>' => {
                out.push(DotTok::Arrow);
                i += 2;
                continue;
            }
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
                out.push(DotTok::DashDash);
                i += 2;
                continue;
            }
            _ => {}
        }
        // Bare identifier / number / port-qualified token (a:port)
        let start = i;
        while i < len {
            let c = bytes[i];
            if c.is_ascii_whitespace()
                || matches!(c, b'{' | b'}' | b'[' | b']' | b';' | b',' | b'=' | b'"')
            {
                break;
            }
            if c == b'-' && i + 1 < len && matches!(bytes[i + 1], b'>' | b'-') {
                break;
            }
            if c == b'/' && i + 1 < len && matches!(bytes[i + 1], b'/' | b'*') {
                break;
            }
            i += 1;
        }
        if i > start {
            out.push(DotTok::Ident(src[start..i].to_owned()));
        } else {
            i += 1;
        }
    }
    out
}

fn strip_simple_html_tags(raw: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    let mut tag_buf = String::new();
    for ch in raw.chars() {
        if ch == '<' {
            in_tag = true;
            tag_buf.clear();
        } else if ch == '>' && in_tag {
            in_tag = false;
            let low = tag_buf.trim().to_ascii_lowercase();
            if low.starts_with("br") || low == "/tr" || low == "/p" {
                out.push('\n');
            }
        } else if in_tag {
            tag_buf.push(ch);
        } else {
            out.push(ch);
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .trim()
        .to_owned()
}

pub(super) fn parse_dot(src: &str) -> Result<(DiagramFlavor, DiagramModel), String> {
    let tokens = tokenize_dot(src);
    if tokens.is_empty() {
        return Err("Empty DOT input.".into());
    }
    let mut pos = 0usize;
    if matches!(tokens.get(pos), Some(DotTok::Ident(s)) if s.eq_ignore_ascii_case("strict")) {
        pos += 1;
    }
    let directed = match tokens.get(pos) {
        Some(DotTok::Ident(s)) if s.eq_ignore_ascii_case("digraph") => {
            pos += 1;
            true
        }
        Some(DotTok::Ident(s)) if s.eq_ignore_ascii_case("graph") => {
            pos += 1;
            false
        }
        _ => return Err("Expected DOT `digraph` or `graph` header.".into()),
    };
    let mut builder = GraphBuilder::new();
    match tokens.get(pos) {
        Some(DotTok::Ident(name)) | Some(DotTok::Str(name)) => {
            if !name.is_empty() {
                builder.title = Some(name.clone());
            }
            pos += 1;
        }
        _ => {}
    }
    if tokens.get(pos) != Some(&DotTok::LBrace) {
        return Err("Expected `{` after DOT graph header.".into());
    }
    pos += 1;
    parse_dot_block(&tokens, &mut pos, &mut builder, directed, None, 0);

    let model = builder.finish()?;
    let flavor = if directed {
        DiagramFlavor::DotDigraph
    } else {
        DiagramFlavor::DotGraph
    };
    Ok((flavor, DiagramModel::Graph(model)))
}

fn parse_dot_attrs(tokens: &[DotTok], pos: &mut usize) -> BTreeMap<String, String> {
    let mut attrs = BTreeMap::new();
    while tokens.get(*pos) == Some(&DotTok::LBracket) {
        *pos += 1;
        while *pos < tokens.len() && tokens[*pos] != DotTok::RBracket {
            if matches!(tokens[*pos], DotTok::Comma | DotTok::Semi) {
                *pos += 1;
                continue;
            }
            let key = match &tokens[*pos] {
                DotTok::Ident(s) | DotTok::Str(s) => s.to_ascii_lowercase(),
                _ => {
                    *pos += 1;
                    continue;
                }
            };
            *pos += 1;
            if tokens.get(*pos) == Some(&DotTok::Eq) {
                *pos += 1;
                if let Some(DotTok::Ident(v) | DotTok::Str(v)) = tokens.get(*pos) {
                    attrs.insert(key, v.clone());
                    *pos += 1;
                }
            }
        }
        if tokens.get(*pos) == Some(&DotTok::RBracket) {
            *pos += 1;
        }
    }
    attrs
}

fn dot_shape_from_attrs(attrs: &BTreeMap<String, String>) -> Option<NodeShape> {
    if let Some(shape) = attrs.get("shape") {
        let s = shape.to_ascii_lowercase();
        return Some(match s.as_str() {
            "box" | "rect" | "rectangle" | "square" | "record" | "mrecord" | "folder"
            | "component" | "note" | "tab" | "box3d" => NodeShape::Box,
            "diamond" | "mdiamond" | "hexagon" | "pentagon" | "octagon" | "septagon" => {
                NodeShape::Diamond
            }
            "circle" | "doublecircle" | "mcircle" | "point" | "ellipse" | "oval" => {
                NodeShape::Circle
            }
            "stadium" | "pill" | "cylinder" | "cds" | "terminator" => NodeShape::Stadium,
            _ => NodeShape::Rounded,
        });
    }
    if let Some(style) = attrs.get("style") {
        if style.to_ascii_lowercase().contains("rounded") {
            return Some(NodeShape::Rounded);
        }
    }
    None
}

fn dot_edge_style_from_attrs(attrs: &BTreeMap<String, String>) -> EdgeStyle {
    if let Some(style) = attrs.get("style") {
        let low = style.to_ascii_lowercase();
        if low.contains("dashed") || low.contains("dotted") {
            return EdgeStyle::Dashed;
        }
        if low.contains("bold") {
            return EdgeStyle::Thick;
        }
    }
    EdgeStyle::Solid
}

fn clean_dot_node_id(raw: &str, was_quoted: bool) -> String {
    if was_quoted {
        raw.trim().to_owned()
    } else {
        raw.split(':').next().unwrap_or(raw).trim().to_owned()
    }
}

/// Consume optional Graphviz DOT port & compass suffixes following a node ID:
/// `"a":n`, `"a":port1:ne`, `"a":"port1":s`, `"a" : n`, or `a:"port"`.
fn skip_dot_port_suffix(tokens: &[DotTok], pos: &mut usize, prev_ended_with_colon: bool) {
    if prev_ended_with_colon
        && matches!(tokens.get(*pos), Some(DotTok::Str(_) | DotTok::Ident(_)))
    {
        *pos += 1;
    }
    while let Some(DotTok::Ident(s)) = tokens.get(*pos) {
        if !s.starts_with(':') {
            break;
        }
        let trailing_colon = s.ends_with(':');
        *pos += 1;
        if trailing_colon && matches!(tokens.get(*pos), Some(DotTok::Str(_) | DotTok::Ident(_))) {
            *pos += 1;
        }
    }
}

fn skip_dot_balanced_braces(tokens: &[DotTok], pos: &mut usize) {
    let mut nest = 1usize;
    while *pos < tokens.len() && nest > 0 {
        match tokens[*pos] {
            DotTok::LBrace => nest += 1,
            DotTok::RBrace => nest -= 1,
            _ => {}
        }
        *pos += 1;
    }
}

/// Peek ahead from an `LBrace` to determine whether it is a flat edge endpoint
/// group (`{ a b } -> c`) without backtracking or mutating the builder.
/// Stops immediately on any nested `{` so every token is visited at most once.
fn lbrace_starts_edge_group(tokens: &[DotTok], start: usize) -> bool {
    let mut i = start + 1;
    while i < tokens.len() {
        match tokens[i] {
            DotTok::LBrace => return false,
            DotTok::RBrace => {
                return matches!(tokens.get(i + 1), Some(DotTok::Arrow | DotTok::DashDash));
            }
            _ => i += 1,
        }
    }
    false
}

fn parse_dot_endpoint_group(
    tokens: &[DotTok],
    pos: &mut usize,
    builder: &mut GraphBuilder,
    cluster: Option<usize>,
) -> Vec<usize> {
    let mut ids = Vec::new();
    if tokens.get(*pos) == Some(&DotTok::LBrace) {
        *pos += 1;
        while *pos < tokens.len() && tokens[*pos] != DotTok::RBrace {
            match &tokens[*pos] {
                DotTok::Ident(s) => {
                    let ended_colon = s.ends_with(':');
                    let id = clean_dot_node_id(s, false);
                    *pos += 1;
                    if tokens.get(*pos) == Some(&DotTok::Eq) {
                        *pos = (*pos + 2).min(tokens.len());
                        continue;
                    }
                    skip_dot_port_suffix(tokens, pos, ended_colon);
                    if !id.is_empty() {
                        if let Some(idx) = builder.ensure_node(&id, None, None, cluster) {
                            ids.push(idx);
                        }
                    }
                }
                DotTok::Str(s) => {
                    let id = clean_dot_node_id(s, true);
                    *pos += 1;
                    skip_dot_port_suffix(tokens, pos, false);
                    if !id.is_empty() {
                        if let Some(idx) = builder.ensure_node(&id, None, None, cluster) {
                            ids.push(idx);
                        }
                    }
                }
                _ => {
                    *pos += 1;
                }
            }
        }
        if tokens.get(*pos) == Some(&DotTok::RBrace) {
            *pos += 1;
        }
    } else if let Some(tok) = tokens.get(*pos) {
        match tok {
            DotTok::Ident(s) => {
                let ended_colon = s.ends_with(':');
                let id = clean_dot_node_id(s, false);
                *pos += 1;
                skip_dot_port_suffix(tokens, pos, ended_colon);
                if !id.is_empty() {
                    if let Some(idx) = builder.ensure_node(&id, None, None, cluster) {
                        ids.push(idx);
                    }
                }
            }
            DotTok::Str(s) => {
                let id = clean_dot_node_id(s, true);
                *pos += 1;
                skip_dot_port_suffix(tokens, pos, false);
                if !id.is_empty() {
                    if let Some(idx) = builder.ensure_node(&id, None, None, cluster) {
                        ids.push(idx);
                    }
                }
            }
            _ => {}
        }
    }
    ids
}

fn parse_dot_block(
    tokens: &[DotTok],
    pos: &mut usize,
    builder: &mut GraphBuilder,
    directed: bool,
    cluster: Option<usize>,
    depth: usize,
) {
    while *pos < tokens.len() {
        match &tokens[*pos] {
            DotTok::RBrace => {
                *pos += 1;
                return;
            }
            DotTok::Semi | DotTok::Comma => {
                *pos += 1;
                continue;
            }
            DotTok::Ident(kw) if kw.eq_ignore_ascii_case("subgraph") => {
                *pos += 1;
                let mut sub_name = String::new();
                if let Some(DotTok::Ident(n) | DotTok::Str(n)) = tokens.get(*pos) {
                    sub_name = n.clone();
                    *pos += 1;
                }
                if tokens.get(*pos) == Some(&DotTok::LBrace) {
                    *pos += 1;
                    if depth >= MAX_DOT_DEPTH {
                        skip_dot_balanced_braces(tokens, pos);
                        continue;
                    }
                    let is_cluster = sub_name.to_ascii_lowercase().starts_with("cluster")
                        || !sub_name.is_empty();
                    let next_cluster = if is_cluster {
                        let nice = sub_name
                            .strip_prefix("cluster_")
                            .or_else(|| sub_name.strip_prefix("cluster"))
                            .unwrap_or(&sub_name)
                            .replace('_', " ")
                            .trim()
                            .to_owned();
                        let label = if nice.is_empty() {
                            format!("Group {}", builder.clusters.len() + 1)
                        } else {
                            nice
                        };
                        builder.add_cluster(label).or(cluster)
                    } else {
                        cluster
                    };
                    parse_dot_block(tokens, pos, builder, directed, next_cluster, depth + 1);
                }
                continue;
            }
            DotTok::Ident(kw)
                if kw.eq_ignore_ascii_case("graph")
                    || kw.eq_ignore_ascii_case("node")
                    || kw.eq_ignore_ascii_case("edge") =>
            {
                let is_graph = kw.eq_ignore_ascii_case("graph");
                if tokens.get(*pos + 1) == Some(&DotTok::LBracket) {
                    *pos += 1;
                    let attrs = parse_dot_attrs(tokens, pos);
                    if is_graph {
                        apply_dot_graph_attrs(&attrs, builder, cluster);
                    }
                    continue;
                }
            }
            DotTok::LBrace => {
                // Anonymous block `{ rank=same; a; b; }` or edge source group `{ a b } -> c`
                if lbrace_starts_edge_group(tokens, *pos) {
                    let group_nodes = parse_dot_endpoint_group(tokens, pos, builder, cluster);
                    if matches!(tokens.get(*pos), Some(DotTok::Arrow | DotTok::DashDash)) {
                        parse_dot_edge_chain(tokens, pos, builder, directed, cluster, group_nodes);
                    }
                } else {
                    *pos += 1;
                    if depth >= MAX_DOT_DEPTH {
                        skip_dot_balanced_braces(tokens, pos);
                    } else {
                        parse_dot_block(tokens, pos, builder, directed, cluster, depth + 1);
                    }
                }
                continue;
            }
            _ => {}
        }

        // Bare attribute assignment `key = value`
        if let Some(DotTok::Ident(k) | DotTok::Str(k)) = tokens.get(*pos) {
            if tokens.get(*pos + 1) == Some(&DotTok::Eq) {
                let key = k.to_ascii_lowercase();
                *pos += 2;
                if let Some(DotTok::Ident(v) | DotTok::Str(v)) = tokens.get(*pos) {
                    let mut single = BTreeMap::new();
                    single.insert(key, v.clone());
                    apply_dot_graph_attrs(&single, builder, cluster);
                    *pos += 1;
                }
                continue;
            }
        }

        // Node statement or edge statement
        let (first_id, ended_colon) = match tokens.get(*pos) {
            Some(DotTok::Ident(s)) => (clean_dot_node_id(s, false), s.ends_with(':')),
            Some(DotTok::Str(s)) => (clean_dot_node_id(s, true), false),
            _ => {
                *pos += 1;
                continue;
            }
        };
        *pos += 1;
        skip_dot_port_suffix(tokens, pos, ended_colon);
        if first_id.is_empty() {
            continue;
        }

        if matches!(tokens.get(*pos), Some(DotTok::Arrow | DotTok::DashDash)) {
            let first_group = builder
                .ensure_node(&first_id, None, None, cluster)
                .into_iter()
                .collect();
            parse_dot_edge_chain(tokens, pos, builder, directed, cluster, first_group);
        } else {
            let attrs = parse_dot_attrs(tokens, pos);
            let label = attrs.get("label").cloned();
            let shape = dot_shape_from_attrs(&attrs);
            let _ = builder.ensure_node(&first_id, label, shape, cluster);
        }
    }
}

fn apply_dot_graph_attrs(
    attrs: &BTreeMap<String, String>,
    builder: &mut GraphBuilder,
    cluster: Option<usize>,
) {
    if let Some(rd) = attrs.get("rankdir") {
        let up = rd.to_ascii_uppercase();
        match up.as_str() {
            "LR" => builder.default_dir = LayoutDir::LR,
            "RL" => builder.default_dir = LayoutDir::RL,
            "BT" => builder.default_dir = LayoutDir::BT,
            "TB" | "TD" => builder.default_dir = LayoutDir::TB,
            _ => {}
        }
    }
    if let Some(lbl) = attrs.get("label") {
        let trimmed = lbl.trim();
        if !trimmed.is_empty() {
            if let Some(cid) = cluster {
                if let Some(c) = builder.clusters.get_mut(cid) {
                    c.label = trimmed.to_owned();
                }
            } else {
                builder.title = Some(trimmed.to_owned());
            }
        }
    }
}

fn parse_dot_edge_chain(
    tokens: &[DotTok],
    pos: &mut usize,
    builder: &mut GraphBuilder,
    graph_directed: bool,
    cluster: Option<usize>,
    first_group: Vec<usize>,
) {
    let mut chain: Vec<(Vec<usize>, bool)> = Vec::new();
    let mut current = first_group;
    while matches!(tokens.get(*pos), Some(DotTok::Arrow | DotTok::DashDash)) {
        let op_directed = tokens[*pos] == DotTok::Arrow || graph_directed;
        *pos += 1;
        let next_group = parse_dot_endpoint_group(tokens, pos, builder, cluster);
        if next_group.is_empty() {
            break;
        }
        chain.push((current, op_directed));
        current = next_group;
    }
    let attrs = parse_dot_attrs(tokens, pos);
    let edge_label = attrs.get("label").cloned();
    let style = dot_edge_style_from_attrs(&attrs);
    let dir_attr = attrs.get("dir").map(|s| s.to_ascii_lowercase());
    let bidirectional = dir_attr.as_deref() == Some("both");
    let force_undirected = dir_attr.as_deref() == Some("none");

    for i in 0..chain.len() {
        if builder.edges_at_limit() {
            break;
        }
        let (ref src_group, op_dir) = chain[i];
        let dst_group = if i + 1 < chain.len() {
            &chain[i + 1].0
        } else {
            &current
        };
        let is_dir = if force_undirected { false } else { op_dir };
        for &u in src_group {
            if builder.edges_at_limit() {
                break;
            }
            for &v in dst_group {
                if !builder.add_edge(u, v, edge_label.clone(), style, is_dir, bidirectional) {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::detect::{MAX_DIAGRAM_EDGES, MAX_DIAGRAM_NODES};
    use super::*;

    #[test]
    fn parse_dot_caps_deep_nesting_without_stack_overflow() {
        let depth = 2_000;
        let mut src = String::from("digraph Deep { a -> b; ");
        for _ in 0..depth {
            src.push('{');
        }
        src.push_str(" c -> d; ");
        for _ in 0..depth {
            src.push('}');
        }
        src.push('}');
        let res = parse_dot(&src);
        assert!(res.is_ok(), "deeply nested DOT should parse cleanly");
        if let Ok((_, DiagramModel::Graph(g))) = res {
            assert!(g.nodes.len() >= 2);
            assert!(g.nodes.len() <= MAX_DIAGRAM_NODES);
        }
    }

    #[test]
    fn parse_dot_caps_cartesian_edge_bomb() {
        let mut src = String::from("digraph Bomb { { ");
        for i in 0..300 {
            src.push_str(&format!("a{i} "));
        }
        src.push_str("} -> { ");
        for i in 0..300 {
            src.push_str(&format!("b{i} "));
        }
        src.push_str("} }");
        let (_, model) = parse_dot(&src).expect("edge bomb should parse within cap");
        let DiagramModel::Graph(g) = model else {
            panic!("expected graph model");
        };
        assert_eq!(g.edges.len(), MAX_DIAGRAM_EDGES);
        assert_eq!(g.nodes.len(), 600);
    }

    #[test]
    fn parse_dot_preserves_valid_edge_groups_and_anonymous_blocks() {
        let src = "digraph G { { rank=same; a; b; } { a b } -> c; }";
        let (_, model) = parse_dot(src).expect("valid DOT should parse");
        let DiagramModel::Graph(g) = model else {
            panic!("expected graph model");
        };
        assert_eq!(g.nodes.len(), 3);
        assert_eq!(g.edges.len(), 2);
    }
}
