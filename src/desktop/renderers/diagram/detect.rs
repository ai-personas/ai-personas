use super::layout::{
    compute_fit_scale, compute_graph_layout, compute_pie_layout, compute_sequence_layout,
    compute_timeline_layout,
};
use super::model::{
    ClusterGroup, DiagramFlavor, DiagramModel, EdgeStyle, GraphEdge, GraphLayout, GraphModel,
    GraphNode, LayoutDir, NodeShape, PieLayout, SeqLayout, TimelineLayout,
};
use super::parse_dot::parse_dot;
use super::parse_mermaid::parse_mermaid;
use eframe::egui::{self, Pos2, Rect};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Auto-detection & Entry Parsing
// ---------------------------------------------------------------------------

fn parse_diagram(source: &str, ext: &str) -> Result<(DiagramFlavor, DiagramModel), String> {
    let ext_lower = ext.to_ascii_lowercase();
    let sniff = sniff_diagram_flavor(source);

    let prefer_dot = match ext_lower.as_str() {
        "dot" | "gv" => true,
        "mmd" | "mermaid" => false,
        _ => matches!(sniff, Some(DiagramFlavor::DotDigraph | DiagramFlavor::DotGraph)),
    };

    if prefer_dot {
        if let Ok(parsed) = parse_dot(source) {
            return Ok(parsed);
        }
        if let Ok(parsed) = parse_mermaid(source) {
            return Ok(parsed);
        }
    } else {
        if let Ok(parsed) = parse_mermaid(source) {
            return Ok(parsed);
        }
        if let Ok(parsed) = parse_dot(source) {
            return Ok(parsed);
        }
    }
    Err("Could not parse Graphviz DOT or Mermaid diagram syntax.".into())
}

fn sniff_diagram_flavor(source: &str) -> Option<DiagramFlavor> {
    let (after_fm, _) = strip_frontmatter_only(source);
    let cleaned = strip_mermaid_directives(after_fm);
    for line in cleaned.lines() {
        let t = line.trim();
        if t.is_empty()
            || t.starts_with("%%")
            || t.starts_with("//")
            || t.starts_with('#')
            || t.starts_with("/*")
        {
            continue;
        }
        let lower = t.to_ascii_lowercase();
        if lower.starts_with("sequencediagram") {
            return Some(DiagramFlavor::MermaidSequence);
        }
        if lower.starts_with("flowchart") || lower.starts_with("graph ") {
            if lower.contains('{') {
                return Some(DiagramFlavor::DotGraph);
            }
            return Some(DiagramFlavor::MermaidFlowchart);
        }
        if lower.starts_with("statediagram") {
            return Some(DiagramFlavor::MermaidState);
        }
        if lower.starts_with("classdiagram") {
            return Some(DiagramFlavor::MermaidClass);
        }
        if lower.starts_with("erdiagram") {
            return Some(DiagramFlavor::MermaidEr);
        }
        if lower == "pie" || lower.starts_with("pie ") {
            return Some(DiagramFlavor::MermaidPie);
        }
        if lower == "gantt" || lower.starts_with("gantt ") {
            return Some(DiagramFlavor::MermaidGantt);
        }
        if lower == "timeline" || lower.starts_with("timeline ") {
            return Some(DiagramFlavor::MermaidTimeline);
        }
        if lower == "mindmap" || lower.starts_with("mindmap ") {
            return Some(DiagramFlavor::MermaidMindmap);
        }
        if lower == "gitgraph"
            || lower.starts_with("gitgraph ")
            || lower.starts_with("gitgraph:")
        {
            return Some(DiagramFlavor::MermaidGitGraph);
        }
        if lower.starts_with("strict digraph") || lower.starts_with("digraph") {
            return Some(DiagramFlavor::DotDigraph);
        }
        if lower.starts_with("strict graph") || lower.starts_with("graph") {
            return Some(DiagramFlavor::DotGraph);
        }
        break;
    }
    None
}

// ---------------------------------------------------------------------------
// Graph Builder Helper
// ---------------------------------------------------------------------------

pub(super) const MAX_DIAGRAM_NODES: usize = 4_096;
pub(super) const MAX_DIAGRAM_EDGES: usize = 16_384;
pub(super) const MAX_DIAGRAM_CLUSTERS: usize = 512;

pub(super) struct GraphBuilder {
    pub(super) title: Option<String>,
    pub(super) default_dir: LayoutDir,
    pub(super) nodes: Vec<GraphNode>,
    index: HashMap<String, usize>,
    edges: Vec<GraphEdge>,
    pub(super) clusters: Vec<ClusterGroup>,
}

impl GraphBuilder {
    pub(super) fn new() -> Self {
        Self {
            title: None,
            default_dir: LayoutDir::TB,
            nodes: Vec::new(),
            index: HashMap::new(),
            edges: Vec::new(),
            clusters: Vec::new(),
        }
    }

    pub(super) fn edges_at_limit(&self) -> bool {
        self.edges.len() >= MAX_DIAGRAM_EDGES
    }

    pub(super) fn ensure_node(
        &mut self,
        id: &str,
        label: Option<String>,
        shape: Option<NodeShape>,
        cluster: Option<usize>,
    ) -> Option<usize> {
        let key = id.trim();
        let valid_cluster = cluster.filter(|&cid| cid < self.clusters.len());
        if let Some(&idx) = self.index.get(key) {
            let node = &mut self.nodes[idx];
            if let Some(lbl) = label {
                if !lbl.is_empty() {
                    node.label = lbl;
                }
            }
            if let Some(sh) = shape {
                node.shape = sh;
            }
            if node.cluster.is_none() {
                if let Some(cid) = valid_cluster {
                    node.cluster = Some(cid);
                    if !self.clusters[cid].members.contains(&idx) {
                        self.clusters[cid].members.push(idx);
                    }
                }
            }
            return Some(idx);
        }
        if self.nodes.len() >= MAX_DIAGRAM_NODES {
            return None;
        }
        let idx = self.nodes.len();
        let final_label = label
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| key.to_owned());
        self.nodes.push(GraphNode {
            id: key.to_owned(),
            label: final_label,
            shape: shape.unwrap_or(NodeShape::Rounded),
            cluster: valid_cluster,
            detail: None,
        });
        self.index.insert(key.to_owned(), idx);
        if let Some(cid) = valid_cluster {
            if !self.clusters[cid].members.contains(&idx) {
                self.clusters[cid].members.push(idx);
            }
        }
        Some(idx)
    }

    pub(super) fn add_cluster(&mut self, label: String) -> Option<usize> {
        if self.clusters.len() >= MAX_DIAGRAM_CLUSTERS {
            return None;
        }
        let idx = self.clusters.len();
        self.clusters.push(ClusterGroup {
            label,
            members: Vec::new(),
        });
        Some(idx)
    }

    pub(super) fn add_edge(
        &mut self,
        from: usize,
        to: usize,
        label: Option<String>,
        style: EdgeStyle,
        directed: bool,
        bidirectional: bool,
    ) -> bool {
        if self.edges.len() >= MAX_DIAGRAM_EDGES
            || from >= self.nodes.len()
            || to >= self.nodes.len()
        {
            return false;
        }
        self.edges.push(GraphEdge {
            from,
            to,
            label: label.filter(|s| !s.trim().is_empty()),
            style,
            directed,
            bidirectional,
        });
        true
    }

    pub(super) fn finish(mut self) -> Result<GraphModel, String> {
        if self.nodes.is_empty() {
            return Err("Diagram contains no nodes.".into());
        }
        // Drop empty clusters.
        let mut remap: HashMap<usize, usize> = HashMap::new();
        let mut kept = Vec::new();
        for (old_idx, c) in self.clusters.into_iter().enumerate() {
            if !c.members.is_empty() {
                let new_idx = kept.len();
                remap.insert(old_idx, new_idx);
                kept.push(c);
            }
        }
        for node in &mut self.nodes {
            node.cluster = node.cluster.and_then(|old| remap.get(&old).copied());
        }
        Ok(GraphModel {
            title: self.title,
            default_dir: self.default_dir,
            nodes: self.nodes,
            edges: self.edges,
            clusters: kept,
        })
    }
}

// ---------------------------------------------------------------------------
// Frontmatter, Directive & Comment Stripping
// ---------------------------------------------------------------------------

pub(super) fn strip_frontmatter_only(source: &str) -> (&str, Option<String>) {
    let trimmed = source
        .trim_start_matches('\u{feff}')
        .trim_start_matches([' ', '\t', '\r', '\n']);
    let after_open = if let Some(rest) = trimmed.strip_prefix("---") {
        let line_end = rest.find('\n').unwrap_or(rest.len());
        if rest[..line_end].trim().is_empty() && line_end < rest.len() {
            Some(&rest[line_end + 1..])
        } else {
            None
        }
    } else {
        None
    };
    if let Some(rest) = after_open {
        let mut offset = 0usize;
        for line in rest.split_inclusive('\n') {
            if line.trim() == "---" {
                let header = &rest[..offset];
                let mut title = None;
                for hline in header.lines() {
                    let tline = hline.trim();
                    if tline
                        .as_bytes()
                        .get(..6)
                        .is_some_and(|b| b.eq_ignore_ascii_case(b"title:"))
                    {
                        let t = tline[6..]
                            .trim()
                            .trim_matches('"')
                            .trim_matches('\'')
                            .to_owned();
                        if !t.is_empty() {
                            title = Some(t);
                        }
                    }
                }
                let after = &rest[offset + line.len()..];
                return (after, title);
            }
            offset += line.len();
        }
    }
    (trimmed, None)
}

/// Strip single-line and multi-line Mermaid directive blocks (`%%{init: ... }%%`),
/// preserving line count for clean downstream line-based parsing.
pub(super) fn strip_mermaid_directives(source: &str) -> String {
    if !source.contains("%%{") {
        return source.to_owned();
    }
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut in_quotes = false;
    while i < len {
        let Some(ch) = source[i..].chars().next() else {
            break;
        };
        if ch == '"' {
            in_quotes = !in_quotes;
            out.push(ch);
            i += 1;
            continue;
        }
        if !in_quotes && bytes[i..].starts_with(b"%%{") {
            i += 3;
            while i < len {
                if bytes[i..].starts_with(b"}%%") {
                    i += 3;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                let Some(c) = source[i..].chars().next() else {
                    break;
                };
                i += c.len_utf8();
            }
            continue;
        }
        if ch == '\n' {
            in_quotes = false;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub(super) fn strip_mermaid_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && bytes[i] == b'%' && i + 1 < bytes.len() && bytes[i + 1] == b'%' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

// ---------------------------------------------------------------------------
// Prepared Diagram Bundle
// ---------------------------------------------------------------------------

pub(super) struct PreparedDiagram {
    pub(super) flavor: DiagramFlavor,
    pub(super) model: DiagramModel,
    pub(super) dir: LayoutDir,
    pub(super) graph_layout: Option<GraphLayout>,
    pub(super) seq_layout: Option<SeqLayout>,
    pub(super) pie_layout: Option<PieLayout>,
    pub(super) timeline_layout: Option<TimelineLayout>,
}

impl PreparedDiagram {
    pub(super) fn from_source(source: &str, ext: &str) -> Result<Self, String> {
        let (flavor, model) = parse_diagram(source, ext)?;
        let (dir, graph_layout, seq_layout, pie_layout, timeline_layout) = match &model {
            DiagramModel::Graph(g) => {
                let mut d = g.default_dir;
                let mut lay = compute_graph_layout(g, d);
                // Pre-check ultra-wide LR graphs so even the first rendered frame
                // opens in a cleaner TB orientation when LR would crush below ~46%.
                if d == LayoutDir::LR {
                    let lr_bounds = lay.bounds;
                    let lr_aspect = lr_bounds.width() / lr_bounds.height().max(1.0_f32);
                    if lr_aspect > 2.4_f32 {
                        let ref_view =
                            Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0_f32, 580.0_f32));
                        let lr_est = compute_fit_scale(ref_view, lr_bounds);
                        if lr_est < 0.46_f32 {
                            let tb_lay = compute_graph_layout(g, LayoutDir::TB);
                            let tb_est = compute_fit_scale(ref_view, tb_lay.bounds);
                            if tb_est > lr_est * 1.18_f32 {
                                d = LayoutDir::TB;
                                lay = tb_lay;
                            }
                        }
                    }
                }
                (d, Some(lay), None, None, None)
            }
            DiagramModel::Sequence(s) => {
                (LayoutDir::TB, None, Some(compute_sequence_layout(s)), None, None)
            }
            DiagramModel::Pie(pie) => {
                (LayoutDir::TB, None, None, Some(compute_pie_layout(pie)), None)
            }
            DiagramModel::Timeline(tl) => (
                LayoutDir::TB,
                None,
                None,
                None,
                Some(compute_timeline_layout(tl)),
            ),
        };
        Ok(Self {
            flavor,
            model,
            dir,
            graph_layout,
            seq_layout,
            pie_layout,
            timeline_layout,
        })
    }

    pub(super) fn bounds(&self) -> Rect {
        if let Some(gl) = &self.graph_layout {
            gl.bounds
        } else if let Some(sl) = &self.seq_layout {
            sl.bounds
        } else if let Some(pl) = &self.pie_layout {
            pl.bounds
        } else if let Some(tl) = &self.timeline_layout {
            tl.bounds
        } else {
            Rect::from_center_size(Pos2::ZERO, egui::vec2(300.0_f32, 200.0_f32))
        }
    }
}
