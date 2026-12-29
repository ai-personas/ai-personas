//! Virtualized searchable XML/SVG DOM tree renderer with tag/attribute pills and XPath copy.

use super::common::{
    chip_pill, clickable_path_pill, compact_action_button, compact_seg_button,
    contains_ignore_case, copy_with_toast, counted, hairline_bar_28, highlighted_job,
    lazy_hover_text, lower_basename, single_line_excerpt, MAX_STRUCTURED_BYTES, MAX_TREE_NODES,
};
use crate::desktop::renderers::{
    chrome_kit, shell, FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile,
    RenderedView, RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{design, theme};
use eframe::egui::{self, Color32, FontId, Pos2, Rect, Stroke, Ui};
use std::collections::HashMap;
use std::sync::Arc;

const XML_ROW_CACHE_CAP: usize = 256;
const XML_TAG_PILL_CACHE_CAP: usize = 128;

pub struct XmlTreeRenderer {
    descriptor: RendererDescriptor,
}

impl XmlTreeRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.xml_tree",
                "XML Tree",
                RendererGroup::Structured,
                86,
                Some(24 * 1024 * 1024),
                true,
                "Virtualized searchable XML/SVG DOM tree with tag pills, attribute pills, and XPath copy",
            ),
        }
    }
}

impl Default for XmlTreeRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for XmlTreeRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        if !probe.is_text {
            return None;
        }
        let ext = probe.ext.as_str();
        let fmt = probe.format_id.as_str();
        let compound = probe.compound_ext.as_str();
        let lower_name = lower_basename(probe);
        if ext == "svg" || fmt == "svg" || probe.declared_mime == "image/svg+xml" {
            return Some(62);
        }
        if matches!(
            ext,
            "xml" | "plist" | "xsd" | "xhtml" | "xsl" | "xslt" | "wsdl" | "kml" | "gpx" | "rss"
                | "atom" | "urdf" | "sdf" | "xacro"
        ) || matches!(
            fmt,
            "xml" | "net.xml" | "kicad_netlist" | "plist" | "xsd" | "xhtml"
        ) || compound == "net.xml"
            || lower_name.ends_with(".net.xml")
            || matches!(
                probe.declared_mime.as_str(),
                "text/xml" | "application/xml" | "application/xhtml+xml"
            )
            || (probe.declared_mime.ends_with("+xml")
                && !probe.declared_mime.contains("openxmlformats"))
        {
            return Some(86);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (text, truncated) = input.read_text_capped(MAX_STRUCTURED_BYTES)?;
        if truncated {
            return Err("XML document exceeds the structured tree parse limit.".into());
        }
        let doc = roxmltree::Document::parse_with_options(
            &text,
            roxmltree::ParsingOptions {
                allow_dtd: false,
                nodes_limit: 500_000,
            },
        )
        .map_err(|e| format!("Invalid XML: {e}"))?;
        let (nodes, element_count, attr_count, max_depth, capped) = flatten_xml_doc(&doc);
        let root_tag = doc.root_element().tag_name().name().to_owned();
        let mut cached_chips = vec![
            MetadataChip::plain(format!("<{root_tag}>")),
            MetadataChip::plain(counted(element_count, "element", "elements")),
            MetadataChip::plain(counted(attr_count, "attr", "attrs")),
            MetadataChip::plain(format!("depth {max_depth}")),
        ];
        if capped {
            cached_chips.push(MetadataChip::tinted(
                "Tree capped at 250k nodes",
                chrome_kit::AMBER_TONE,
            ));
        }
        let mut view = XmlTreeView {
            nodes,
            visible: Vec::new(),
            matched: Vec::new(),
            match_indices: Vec::new(),
            match_count: 0,
            search: String::new(),
            needle_lower: String::new(),
            search_rev: 0,
            show_comments: false,
            dirty: true,
            selected: None,
            hosted_chrome: false,
            capped,
            cached_chips,
            static_pills: XmlStaticPillCache::default(),
            row_galley_cache: XmlRowGalleyCache::default(),
        };
        view.rebuild_visible();
        Ok(Box::new(view))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum XmlKind {
    Element,
    Text,
    Comment,
    Pi,
}

const MAX_XML_EXTRA_COPY_BYTES: usize = 16 * 1024;

struct XmlNode {
    parent: Option<usize>,
    depth: u16,
    kind: XmlKind,
    tag: String,
    attrs: Vec<(String, String)>,
    inline_text: Option<String>,
    extra_copy_text: Option<String>,
    /// 0 = unique element name among siblings; >= 1 = 1-based XPath predicate ordinal.
    sibling_ord: u32,
    element_children: usize,
    child_count: usize,
    subtree_end: usize,
    expanded: bool,
}

impl XmlNode {
    fn copy_value(&self) -> String {
        if let Some(ref t) = self.inline_text {
            return t.clone();
        }
        if let Some(ref extra) = self.extra_copy_text {
            return extra.clone();
        }
        match self.kind {
            XmlKind::Element => format!("<{}>", self.tag),
            XmlKind::Text | XmlKind::Comment | XmlKind::Pi => String::new(),
        }
    }

    fn text_preview_src(&self) -> &str {
        self.inline_text
            .as_deref()
            .or(self.extra_copy_text.as_deref())
            .unwrap_or("")
    }

    fn xpath_segment(&self) -> String {
        match self.kind {
            XmlKind::Element => {
                if self.sibling_ord > 0 {
                    format!("{}[{}]", self.tag, self.sibling_ord)
                } else {
                    self.tag.clone()
                }
            }
            XmlKind::Text => format!("text()[{}]", self.sibling_ord.max(1)),
            XmlKind::Comment => format!("comment()[{}]", self.sibling_ord.max(1)),
            XmlKind::Pi => "processing-instruction()".to_owned(),
        }
    }
}

fn node_xpath(nodes: &[XmlNode], idx: usize) -> String {
    let mut segs: Vec<String> = Vec::new();
    let mut cur = Some(idx);
    while let Some(i) = cur {
        let Some(node) = nodes.get(i) else {
            break;
        };
        segs.push(node.xpath_segment());
        cur = node.parent;
    }
    segs.reverse();
    let mut out = String::new();
    for seg in segs {
        out.push('/');
        out.push_str(&seg);
    }
    out
}

fn node_matches_needle(nodes: &[XmlNode], idx: usize, needle_lower: &str) -> bool {
    let node = &nodes[idx];
    if contains_ignore_case(&node.tag, needle_lower) {
        return true;
    }
    if let Some(ref txt) = node.inline_text {
        if contains_ignore_case(txt, needle_lower) {
            return true;
        }
    }
    let check_kv = needle_lower.contains('=');
    for (ak, av) in &node.attrs {
        if contains_ignore_case(ak, needle_lower) || contains_ignore_case(av, needle_lower) {
            return true;
        }
        if check_kv {
            let pair = format!("{ak}={av}");
            if contains_ignore_case(&pair, needle_lower) {
                return true;
            }
        }
    }
    if needle_lower.contains('/') || needle_lower.contains('[') {
        let xp = node_xpath(nodes, idx);
        if contains_ignore_case(&xp, needle_lower) {
            return true;
        }
    }
    false
}

fn flatten_xml_doc(doc: &roxmltree::Document<'_>) -> (Vec<XmlNode>, usize, usize, u16, bool) {
    enum Work<'a, 'input> {
        Enter {
            parent: Option<usize>,
            depth: u16,
            sibling_ord: u32,
            node: roxmltree::Node<'a, 'input>,
        },
        Exit(usize),
    }

    let mut nodes: Vec<XmlNode> = Vec::with_capacity(256);
    let mut stack: Vec<Work<'_, '_>> = Vec::new();
    let root = doc.root_element();
    stack.push(Work::Enter {
        parent: None,
        depth: 0,
        sibling_ord: 0,
        node: root,
    });

    let mut element_count = 0_usize;
    let mut attr_count = 0_usize;
    let mut max_depth = 0_u16;
    let mut capped = false;

    while let Some(item) = stack.pop() {
        match item {
            Work::Exit(idx) => {
                nodes[idx].subtree_end = nodes.len();
            }
            Work::Enter {
                parent,
                depth,
                sibling_ord,
                node,
            } => {
                if nodes.len() >= MAX_TREE_NODES {
                    capped = true;
                    continue;
                }
                max_depth = max_depth.max(depth);
                let idx = nodes.len();
                if node.is_element() {
                    element_count += 1;
                    let tag = node.tag_name().name().to_owned();
                    let attrs: Vec<(String, String)> = node
                        .attributes()
                        .map(|a| (a.name().to_owned(), a.value().to_owned()))
                        .collect();
                    attr_count += attrs.len();

                    // Inspect meaningful children (elements, non-whitespace text, comments, PIs).
                    let mut elem_children = 0_usize;
                    let mut text_parts: Vec<&str> = Vec::new();
                    let mut visible_children: Vec<roxmltree::Node<'_, '_>> = Vec::new();
                    for ch in node.children() {
                        if ch.is_element() {
                            elem_children += 1;
                            visible_children.push(ch);
                        } else if ch.is_text() {
                            if let Some(t) = ch.text() {
                                let trimmed = t.trim();
                                if !trimmed.is_empty() {
                                    text_parts.push(trimmed);
                                    visible_children.push(ch);
                                }
                            }
                        } else if ch.is_comment() || ch.is_pi() {
                            visible_children.push(ch);
                        }
                    }

                    // Fold single text child cleanly inline on leaf elements.
                    let fold_inline_text =
                        elem_children == 0 && visible_children.len() == 1 && text_parts.len() == 1;
                    let inline_text = if fold_inline_text {
                        Some(text_parts[0].to_owned())
                    } else {
                        None
                    };
                    let extra_copy_text = if inline_text.is_none() && !text_parts.is_empty() {
                        let mut buf = String::new();
                        for (ti, part) in text_parts.iter().enumerate() {
                            if buf.len() >= MAX_XML_EXTRA_COPY_BYTES {
                                break;
                            }
                            if ti > 0 {
                                buf.push(' ');
                            }
                            let rem = MAX_XML_EXTRA_COPY_BYTES.saturating_sub(buf.len());
                            if part.len() <= rem {
                                buf.push_str(part);
                            } else {
                                let mut cut = rem;
                                while cut > 0 && !part.is_char_boundary(cut) {
                                    cut -= 1;
                                }
                                buf.push_str(&part[..cut]);
                                break;
                            }
                        }
                        Some(buf)
                    } else {
                        None
                    };

                    let actual_children = if fold_inline_text {
                        Vec::new()
                    } else {
                        visible_children
                    };
                    let child_count = actual_children.len();

                    nodes.push(XmlNode {
                        parent,
                        depth,
                        kind: XmlKind::Element,
                        tag,
                        attrs,
                        inline_text,
                        extra_copy_text,
                        sibling_ord,
                        element_children: elem_children,
                        child_count,
                        subtree_end: idx + 1,
                        expanded: depth < 2 && child_count > 0,
                    });
                    stack.push(Work::Exit(idx));

                    if !actual_children.is_empty() {
                        // Compute per-tag sibling totals for standard 1-based XPath indices.
                        let mut tag_totals: HashMap<&str, usize> = HashMap::new();
                        for ch in &actual_children {
                            if ch.is_element() {
                                *tag_totals.entry(ch.tag_name().name()).or_insert(0) += 1;
                            }
                        }
                        let mut tag_seen: HashMap<&str, u32> = HashMap::new();
                        let mut child_ords: Vec<(roxmltree::Node<'_, '_>, u32)> =
                            Vec::with_capacity(actual_children.len());
                        let mut text_ord = 0_u32;
                        let mut comment_ord = 0_u32;
                        for ch in actual_children {
                            let ord = if ch.is_element() {
                                let name = ch.tag_name().name();
                                let seen = tag_seen.entry(name).or_insert(0);
                                *seen = seen.saturating_add(1);
                                if tag_totals.get(name).copied().unwrap_or(0) > 1 {
                                    *seen
                                } else {
                                    0
                                }
                            } else if ch.is_text() {
                                text_ord = text_ord.saturating_add(1);
                                text_ord
                            } else if ch.is_comment() {
                                comment_ord = comment_ord.saturating_add(1);
                                comment_ord
                            } else {
                                0
                            };
                            child_ords.push((ch, ord));
                        }
                        let next_depth = depth.saturating_add(1);
                        for (ch, ch_ord) in child_ords.into_iter().rev() {
                            stack.push(Work::Enter {
                                parent: Some(idx),
                                depth: next_depth,
                                sibling_ord: ch_ord,
                                node: ch,
                            });
                        }
                    }
                } else if node.is_text() {
                    let body = node.text().unwrap_or("").trim().to_owned();
                    nodes.push(XmlNode {
                        parent,
                        depth,
                        kind: XmlKind::Text,
                        tag: "#text".to_owned(),
                        attrs: Vec::new(),
                        inline_text: Some(body),
                        extra_copy_text: None,
                        sibling_ord,
                        element_children: 0,
                        child_count: 0,
                        subtree_end: idx + 1,
                        expanded: false,
                    });
                } else if node.is_comment() {
                    let body = node.text().unwrap_or("").trim().to_owned();
                    nodes.push(XmlNode {
                        parent,
                        depth,
                        kind: XmlKind::Comment,
                        tag: "comment".to_owned(),
                        attrs: Vec::new(),
                        inline_text: Some(body),
                        extra_copy_text: None,
                        sibling_ord,
                        element_children: 0,
                        child_count: 0,
                        subtree_end: idx + 1,
                        expanded: false,
                    });
                } else if node.is_pi() {
                    let (target, val) = node
                        .pi()
                        .map(|pi| (pi.target.to_owned(), pi.value.unwrap_or("").to_owned()))
                        .unwrap_or_else(|| ("pi".to_owned(), String::new()));
                    nodes.push(XmlNode {
                        parent,
                        depth,
                        kind: XmlKind::Pi,
                        tag: format!("?{target}?"),
                        attrs: Vec::new(),
                        inline_text: (!val.is_empty()).then_some(val),
                        extra_copy_text: None,
                        sibling_ord,
                        element_children: 0,
                        child_count: 0,
                        subtree_end: idx + 1,
                        expanded: false,
                    });
                }
            }
        }
    }

    (nodes, element_count, attr_count, max_depth, capped)
}

#[derive(Default)]
struct XmlStaticPillCache {
    key: Option<(bool, u64)>,
    text_pill: Option<Arc<egui::Galley>>,
    comment_pill: Option<Arc<egui::Galley>>,
    tag_pills: HashMap<String, Arc<egui::Galley>>,
}

impl XmlStaticPillCache {
    fn sync(&mut self, dark: bool, galley_epoch: u64) {
        let key = (dark, galley_epoch);
        if self.key != Some(key) {
            self.text_pill = None;
            self.comment_pill = None;
            self.tag_pills.clear();
            self.key = Some(key);
        }
    }

    fn text_pill(
        &mut self,
        painter: &egui::Painter,
        fg: Color32,
        dark: bool,
        galley_epoch: u64,
    ) -> Arc<egui::Galley> {
        self.sync(dark, galley_epoch);
        if let Some(g) = &self.text_pill {
            return Arc::clone(g);
        }
        let font = FontId::new(10.5_f32, theme::font_mono_bold());
        let g = painter.layout_no_wrap("text".to_owned(), font, fg);
        self.text_pill = Some(Arc::clone(&g));
        g
    }

    fn comment_pill(
        &mut self,
        painter: &egui::Painter,
        fg: Color32,
        dark: bool,
        galley_epoch: u64,
    ) -> Arc<egui::Galley> {
        self.sync(dark, galley_epoch);
        if let Some(g) = &self.comment_pill {
            return Arc::clone(g);
        }
        let font = FontId::new(10.5_f32, theme::font_mono_bold());
        let g = painter.layout_no_wrap("<!-- -->".to_owned(), font, fg);
        self.comment_pill = Some(Arc::clone(&g));
        g
    }

    fn tag_pill(
        &mut self,
        painter: &egui::Painter,
        tag: &str,
        fg: Color32,
        dark: bool,
        galley_epoch: u64,
    ) -> Arc<egui::Galley> {
        self.sync(dark, galley_epoch);
        if let Some(g) = self.tag_pills.get(tag) {
            return Arc::clone(g);
        }
        let font = FontId::new(10.5_f32, theme::font_mono_bold());
        let g = painter.layout_no_wrap(format!("<{tag}>"), font, fg);
        if self.tag_pills.len() < XML_TAG_PILL_CACHE_CAP {
            self.tag_pills.insert(tag.to_owned(), Arc::clone(&g));
        }
        g
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct XmlRowGalleyKey {
    node_idx: usize,
    avail_bucket: u16,
    dark: bool,
    search_rev: u64,
}

enum XmlRowGalleys {
    Element {
        tag_galley: Arc<egui::Galley>,
        attr_galleys: Vec<Arc<egui::Galley>>,
        extra_attr_galley: Option<Arc<egui::Galley>>,
        tail_text: Option<Arc<egui::Galley>>,
        tail_count_badge: Option<Arc<egui::Galley>>,
    },
    Text {
        body: Arc<egui::Galley>,
    },
    Comment {
        body: Arc<egui::Galley>,
    },
    Pi {
        tag_galley: Arc<egui::Galley>,
        body: Arc<egui::Galley>,
    },
}

#[derive(Default)]
struct XmlRowGalleyCache {
    epoch: u64,
    tick: u64,
    entries: HashMap<XmlRowGalleyKey, (u64, Arc<XmlRowGalleys>)>,
}

impl XmlRowGalleyCache {
    fn sync_epoch(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.entries.clear();
            self.tick = 0;
            self.epoch = epoch;
        }
    }

    fn get_or_insert_with(
        &mut self,
        key: XmlRowGalleyKey,
        build: impl FnOnce() -> XmlRowGalleys,
    ) -> Arc<XmlRowGalleys> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some((last, entry)) = self.entries.get_mut(&key) {
            *last = tick;
            return Arc::clone(entry);
        }
        if self.entries.len() >= XML_ROW_CACHE_CAP {
            let mut ticks: Vec<u64> = self.entries.values().map(|(t, _)| *t).collect();
            let evict_n = XML_ROW_CACHE_CAP / 4;
            let (_, nth, _) = ticks.select_nth_unstable(evict_n);
            let cutoff = *nth;
            self.entries.retain(|_, (t, _)| *t > cutoff);
            if self.entries.len() >= XML_ROW_CACHE_CAP {
                self.entries.clear();
            }
        }
        let built = Arc::new(build());
        self.entries.insert(key, (tick, Arc::clone(&built)));
        built
    }
}

fn layout_badge_galley(
    painter: &egui::Painter,
    text: String,
    fg: Color32,
    max_w: f32,
) -> Arc<egui::Galley> {
    let font = FontId::new(10.5_f32, theme::font_mono_bold());
    let mut job = egui::text::LayoutJob::simple_singleline(text, font, fg);
    job.wrap.max_width = (max_w - 10.0_f32).max(8.0_f32);
    job.wrap.max_rows = 1;
    painter.layout_job(job)
}

#[allow(clippy::too_many_arguments)]
fn paint_cached_badge_in_row(
    painter: &egui::Painter,
    left: f32,
    center_y: f32,
    galley: Arc<egui::Galley>,
    fill: Color32,
    stroke: Color32,
    fg: Color32,
    max_w: f32,
) -> f32 {
    if max_w < 18.0_f32 {
        return 0.0_f32;
    }
    let w = (galley.size().x + 9.0_f32).min(max_w);
    let h = (galley.size().y + 3.0_f32).clamp(15.0_f32, 18.0_f32);
    let rect = Rect::from_min_size(Pos2::new(left, center_y - h * 0.5_f32), egui::vec2(w, h));
    painter.rect_filled(rect, 3, fill);
    painter.rect_stroke(
        rect,
        3,
        Stroke::new(0.75_f32, stroke),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        Pos2::new(
            rect.left() + 4.5_f32,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        fg,
    );
    w
}

struct XmlTreeView {
    nodes: Vec<XmlNode>,
    visible: Vec<usize>,
    matched: Vec<bool>,
    match_indices: Vec<usize>,
    match_count: usize,
    search: String,
    needle_lower: String,
    search_rev: u64,
    show_comments: bool,
    dirty: bool,
    selected: Option<usize>,
    hosted_chrome: bool,
    capped: bool,
    cached_chips: Vec<MetadataChip>,
    static_pills: XmlStaticPillCache,
    row_galley_cache: XmlRowGalleyCache,
}

impl XmlTreeView {
    fn set_depth(&mut self, max_open_depth: u16) {
        for node in &mut self.nodes {
            if node.child_count > 0 {
                node.expanded = node.depth < max_open_depth;
            }
        }
        self.dirty = true;
    }

    fn expand_all(&mut self) {
        for node in &mut self.nodes {
            if node.child_count > 0 {
                node.expanded = true;
            }
        }
        self.dirty = true;
    }

    fn collapse_all(&mut self) {
        for node in &mut self.nodes {
            if node.child_count > 0 {
                node.expanded = node.depth == 0;
            }
        }
        self.dirty = true;
    }

    fn rebuild_visible(&mut self) {
        self.visible.clear();
        self.matched.clear();
        self.match_indices.clear();
        self.match_count = 0;
        let new_needle = self.search.trim().to_lowercase();
        if new_needle != self.needle_lower {
            self.needle_lower = new_needle;
            self.search_rev = self.search_rev.wrapping_add(1);
        }
        if self.needle_lower.is_empty() {
            let mut i = 0_usize;
            while i < self.nodes.len() {
                let node = &self.nodes[i];
                let skip_comment = !self.show_comments && node.kind == XmlKind::Comment;
                if !skip_comment {
                    self.visible.push(i);
                }
                if node.child_count > 0 && !node.expanded {
                    i = node.subtree_end.max(i + 1);
                } else {
                    i += 1;
                }
            }
        } else {
            self.matched.resize(self.nodes.len(), false);
            let mut show = vec![false; self.nodes.len()];
            for (i, node) in self.nodes.iter().enumerate() {
                if !self.show_comments && node.kind == XmlKind::Comment {
                    continue;
                }
                if node_matches_needle(&self.nodes, i, &self.needle_lower) {
                    self.matched[i] = true;
                    self.match_indices.push(i);
                    show[i] = true;
                    let mut cur = node.parent;
                    while let Some(p_idx) = cur {
                        if show[p_idx] {
                            break;
                        }
                        show[p_idx] = true;
                        cur = self.nodes[p_idx].parent;
                    }
                }
            }
            self.match_count = self.match_indices.len();
            for (i, &vis) in show.iter().enumerate() {
                if vis {
                    self.visible.push(i);
                }
            }
        }
        self.dirty = false;
    }

    fn step_match(&mut self, forward: bool) {
        if self.dirty {
            self.rebuild_visible();
        }
        if self.match_indices.is_empty() {
            return;
        }
        let len = self.match_indices.len();
        let next_pos = match self
            .selected
            .and_then(|sel| self.match_indices.binary_search(&sel).ok())
        {
            Some(pos) if forward => (pos + 1) % len,
            Some(0) => len.saturating_sub(1),
            Some(pos) => pos.saturating_sub(1),
            None => 0,
        };
        self.selected = Some(self.match_indices[next_pos]);
    }
}

impl RenderedView for XmlTreeView {
    fn renderer_id(&self) -> &str {
        "builtin.xml_tree"
    }

    fn label(&self) -> &str {
        "XML Tree"
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: true,
            copyable: true,
            zoomable: false,
            wrappable: false,
        }
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::Find(q) => {
                if self.search != q {
                    self.search = q;
                    self.rebuild_visible();
                    if !self.match_indices.is_empty() {
                        let cur_matched = self
                            .selected
                            .and_then(|i| self.matched.get(i).copied())
                            .unwrap_or(false);
                        if !cur_matched {
                            self.selected = self.match_indices.first().copied();
                        }
                    }
                }
            }
            ViewCommand::Copy => {
                let idx = self
                    .selected
                    .filter(|&i| i < self.nodes.len())
                    .or_else(|| (!self.nodes.is_empty()).then_some(0));
                if let Some(i) = idx {
                    ctx.copy_text(node_xpath(&self.nodes, i));
                }
            }
            ViewCommand::ResetZoom | ViewCommand::ToggleWrap => {}
        }
    }

    fn find_next(&mut self) {
        self.step_match(true);
    }

    fn find_prev(&mut self) {
        self.step_match(false);
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        if self.search.trim().is_empty() {
            return None;
        }
        if self.match_indices.is_empty() {
            return Some((0, 0));
        }
        let cur = self
            .selected
            .and_then(|sel| self.match_indices.binary_search(&sel).ok().map(|p| p + 1))
            .unwrap_or(1);
        Some((cur, self.match_indices.len()))
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let mut chips = self.cached_chips.clone();
        if let Some(idx) = self.selected.filter(|&i| i < self.nodes.len()) {
            chips.push(MetadataChip::tinted(
                node_xpath(&self.nodes, idx),
                theme::BLUE,
            ));
        }
        chips
    }

    fn truncation_notice(&self) -> Option<String> {
        if self.capped {
            Some(
                "XML tree capped at 250,000 nodes — remaining elements and search matches are omitted."
                    .to_owned(),
            )
        } else {
            None
        }
    }

    fn ui(&mut self, ui: &mut Ui, actions: &mut Vec<ShellAction>) {
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);
        let safe = shell::hud_safe_zones(ui.ctx());

        if self.capped && !shell::shell_truncation_banner_active(ui.ctx()) {
            if let Some(msg) = self.truncation_notice() {
                chrome_kit::amber_notice_banner(ui, &msg);
            }
        }

        if self.dirty {
            self.rebuild_visible();
        }

        // ONE frameless 28px hairline top bar: tree actions + Comments left, live XPath right
        let filtering = !self.needle_lower.is_empty();
        let show_match_pill = filtering && !self.hosted_chrome;
        let bar_w = ui.available_width().max(1.0_f32);
        let left_reserve = if show_match_pill {
            365.0_f32
        } else {
            285.0_f32
        };
        let right_max_w = (bar_w - left_reserve).max(48.0_f32);
        let focus_idx = self.selected.unwrap_or(0);
        let focus_xpath: Option<String> = (focus_idx < self.nodes.len())
            .then(|| node_xpath(&self.nodes, focus_idx));
        let mut copy_req: Option<(String, String)> = None;
        let mut action_cmd: Option<u8> = None;

        hairline_bar_28(
            ui,
            |ui| {
                if compact_action_button(ui, "+All", p)
                    .on_hover_text("Expand all XML elements")
                    .clicked()
                {
                    action_cmd = Some(10);
                }
                if compact_action_button(ui, "−All", p)
                    .on_hover_text("Collapse back to root element")
                    .clicked()
                {
                    action_cmd = Some(11);
                }
                design::divider_v(ui, 14.0_f32);
                for (d, lbl, tip) in [
                    (1_u8, "D1", "Expand elements up to depth 1"),
                    (2_u8, "D2", "Expand elements up to depth 2"),
                    (3_u8, "D3", "Expand elements up to depth 3"),
                ] {
                    if compact_action_button(ui, lbl, p)
                        .on_hover_text(tip)
                        .clicked()
                    {
                        action_cmd = Some(d);
                    }
                }
                design::divider_v(ui, 14.0_f32);
                if compact_seg_button(ui, "Comments", self.show_comments, p)
                    .on_hover_text("Show or hide XML comment nodes")
                    .clicked()
                {
                    action_cmd = Some(12);
                }
                if show_match_pill {
                    let stat = counted(self.match_count, "match", "matches");
                    let stat_fg = if self.match_count > 0 {
                        p.ink(p.accent)
                    } else {
                        p.muted
                    };
                    chip_pill(ui, &stat, p.plinth, p.hairline, stat_fg);
                }
            },
            |ui| {
                if safe.top_right_inset <= 0.0_f32 {
                    if let Some(ref xpath) = focus_xpath {
                        if clickable_path_pill(
                            ui,
                            xpath,
                            p.ink(theme::BLUE),
                            p,
                            right_max_w,
                            "Click to copy XPath",
                        )
                        .clicked()
                        {
                            copy_req = Some((xpath.clone(), format!("Copied XPath {xpath}")));
                        }
                    }
                }
            },
        );

        match action_cmd {
            Some(10) => self.expand_all(),
            Some(11) => self.collapse_all(),
            Some(12) => {
                self.show_comments = !self.show_comments;
                self.dirty = true;
            }
            Some(d @ 1..=3) => self.set_depth(u16::from(d)),
            _ => {}
        }

        if self.dirty {
            self.rebuild_visible();
        }

        let galley_epoch = theme::galley_epoch(ui.ctx());
        self.row_galley_cache.sync_epoch(galley_epoch);

        let needle = self.needle_lower.as_str();
        let search_rev = self.search_rev;
        let visible = &self.visible;
        let nodes = &self.nodes;
        let matched = &self.matched;
        let mut selected = self.selected;
        let mut clear_filter = false;
        let static_pills = &mut self.static_pills;
        let row_cache = &mut self.row_galley_cache;
        let row_h = 26.0_f32;
        let tree_h = if self.hosted_chrome {
            ui.available_height().max(100.0_f32)
        } else {
            (ui.available_height() - 10.0_f32).max(100.0_f32)
        };
        let mut toggle_idx: Option<usize> = None;

        let zebra_fill = if dark {
            p.panel.lerp_to_gamma(p.field, 0.45_f32)
        } else {
            p.panel.lerp_to_gamma(p.header, 0.30_f32)
        };
        let hover_fill = p.hover.gamma_multiply(if dark { 0.55_f32 } else { 0.48_f32 });
        let sel_fill = p.panel.lerp_to_gamma(p.selection, 0.54_f32);
        let hit_fill = p.accent.gamma_multiply(if dark { 0.10_f32 } else { 0.08_f32 });

        let tag_fill = theme::BLUE.gamma_multiply(if dark { 0.18_f32 } else { 0.11_f32 });
        let tag_stroke = theme::BLUE.gamma_multiply(0.42_f32);
        let tag_fg = p.ink_on(theme::BLUE, tag_fill);
        let attr_fill = p.amber.gamma_multiply(if dark { 0.14_f32 } else { 0.10_f32 });
        let attr_stroke = p.amber.gamma_multiply(0.36_f32);
        let attr_fg = p.ink_on(p.amber, attr_fill);
        let green_ink = p.ink(theme::GREEN);
        let text_pill_fill = theme::GREEN.gamma_multiply(0.14_f32);
        let text_pill_stroke = theme::GREEN.gamma_multiply(0.35_f32);
        let pi_fg = p.ink(p.accent);

        let tree_frame = if self.hosted_chrome {
            egui::Frame::new().fill(p.panel)
        } else {
            egui::Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(0, 4))
        };
        let tree_card = tree_frame.show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                if visible.is_empty() {
                    ui.add_space(16.0_f32);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            design::semibold("No matching XML nodes", theme::BODY_TEXT)
                                .color(p.text),
                        );
                        if filtering && ui.small_button("Clear filter").clicked() {
                            clear_filter = true;
                        }
                    });
                    ui.add_space(16.0_f32);
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("xml-tree-vscroll")
                        .max_height(tree_h)
                        .auto_shrink([false, false])
                        .show_rows(ui, row_h, visible.len(), |ui, range| {
                            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                            let full_w = ui.available_width().max(220.0_f32);
                            for vis_pos in range {
                                let node_idx = visible[vis_pos];
                                let node = &nodes[node_idx];
                                let is_sel = selected == Some(node_idx);
                                let is_hit = filtering
                                    && matched.get(node_idx).copied().unwrap_or(false);

                                let (rect, resp) = ui.allocate_exact_size(
                                    egui::vec2(full_w, row_h),
                                    egui::Sense::click(),
                                );
                                let hovered = resp.hovered();
                                if is_sel {
                                    ui.painter().rect_filled(rect, 0, sel_fill);
                                    ui.painter().rect_filled(
                                        Rect::from_min_size(
                                            rect.left_top(),
                                            egui::vec2(2.5_f32, row_h),
                                        ),
                                        0,
                                        theme::BLUE,
                                    );
                                } else if hovered {
                                    ui.painter().rect_filled(rect, 0, hover_fill);
                                } else if is_hit {
                                    ui.painter().rect_filled(rect, 0, hit_fill);
                                } else if vis_pos % 2 == 1 {
                                    ui.painter().rect_filled(rect, 0, zebra_fill);
                                }

                                let indent_step = 16.0_f32;
                                let base_x = rect.left() + 8.0_f32;
                                let guide_stroke =
                                    Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.75_f32));
                                for d in 0..node.depth.min(24) {
                                    let gx = base_x + (d as f32) * indent_step + 6.0_f32;
                                    ui.painter().line_segment(
                                        [Pos2::new(gx, rect.top()), Pos2::new(gx, rect.bottom())],
                                        guide_stroke,
                                    );
                                }

                                let mut x = base_x + (node.depth.min(24) as f32) * indent_step;
                                let cy = rect.center().y;
                                let right_reserve = if hovered || is_sel { 104.0_f32 } else { 10.0_f32 };

                                if node.child_count > 0 {
                                    let chev_rect = Rect::from_min_size(
                                        Pos2::new(x, rect.top()),
                                        egui::vec2(16.0_f32, row_h),
                                    );
                                    let chev_resp = ui
                                        .interact(
                                            chev_rect,
                                            ui.id().with(("xml-chev", node_idx)),
                                            egui::Sense::click(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                                    let arrow = if filtering || node.expanded {
                                        "▾"
                                    } else {
                                        "▸"
                                    };
                                    ui.painter().text(
                                        chev_rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        arrow,
                                        FontId::monospace(12.0_f32),
                                        if chev_resp.hovered() { p.accent } else { p.muted },
                                    );
                                    if chev_resp.clicked() && !filtering {
                                        toggle_idx = Some(node_idx);
                                    }
                                }
                                x += 17.0_f32;

                                let row_avail = (rect.right() - x - right_reserve).max(20.0_f32);
                                let avail_bucket = (row_avail / 4.0_f32)
                                    .floor()
                                    .clamp(1.0_f32, u16::MAX as f32)
                                    as u16;
                                let bucket_w = ((avail_bucket as f32) * 4.0_f32)
                                    .min(row_avail)
                                    .max(20.0_f32);
                                let row_galleys = row_cache.get_or_insert_with(
                                    XmlRowGalleyKey {
                                        node_idx,
                                        avail_bucket,
                                        dark,
                                        search_rev,
                                    },
                                    || match node.kind {
                                        XmlKind::Element => {
                                            let mut sim_x = 0.0_f32;
                                            let tag_max_w = bucket_w.min(200.0_f32);
                                            let nat_tag = static_pills.tag_pill(
                                                ui.painter(),
                                                &node.tag,
                                                tag_fg,
                                                dark,
                                                galley_epoch,
                                            );
                                            let tag_galley =
                                                if nat_tag.size().x + 9.0_f32 <= tag_max_w {
                                                    nat_tag
                                                } else {
                                                    layout_badge_galley(
                                                        ui.painter(),
                                                        format!("<{}>", node.tag),
                                                        tag_fg,
                                                        tag_max_w,
                                                    )
                                                };
                                            sim_x += (tag_galley.size().x + 9.0_f32).min(tag_max_w)
                                                + 6.0_f32;

                                            let max_attrs_inline = 4_usize;
                                            let mut attr_galleys = Vec::new();
                                            let mut rendered_attrs = 0_usize;
                                            for (ak, av) in
                                                node.attrs.iter().take(max_attrs_inline)
                                            {
                                                let avail = bucket_w - sim_x;
                                                if avail < 44.0_f32 {
                                                    break;
                                                }
                                                let max_aw = avail.min(210.0_f32);
                                                let pill_text = format!(
                                                    "@{ak}=\"{}\"",
                                                    single_line_excerpt(av, 26)
                                                );
                                                let g = layout_badge_galley(
                                                    ui.painter(),
                                                    pill_text,
                                                    attr_fg,
                                                    max_aw,
                                                );
                                                sim_x +=
                                                    (g.size().x + 9.0_f32).min(max_aw) + 5.0_f32;
                                                attr_galleys.push(g);
                                                rendered_attrs += 1;
                                            }
                                            let extra_attr_galley =
                                                if node.attrs.len() > rendered_attrs {
                                                    let avail = bucket_w - sim_x;
                                                    if avail >= 32.0_f32 {
                                                        let extra = format!(
                                                            "+{} attr",
                                                            node.attrs.len() - rendered_attrs
                                                        );
                                                        let g = layout_badge_galley(
                                                            ui.painter(),
                                                            extra,
                                                            p.muted,
                                                            avail,
                                                        );
                                                        sim_x += (g.size().x + 9.0_f32).min(avail)
                                                            + 5.0_f32;
                                                        Some(g)
                                                    } else {
                                                        None
                                                    }
                                                } else {
                                                    None
                                                };

                                            let avail = bucket_w - sim_x;
                                            let (tail_text, tail_count_badge) = if avail > 20.0_f32
                                            {
                                                if let Some(ref txt) = node.inline_text {
                                                    let excerpt = single_line_excerpt(txt, 100);
                                                    let job = highlighted_job(
                                                        &excerpt,
                                                        needle,
                                                        FontId::proportional(theme::SMALL_TEXT),
                                                        green_ink,
                                                        p.selection,
                                                        avail,
                                                    );
                                                    (Some(ui.painter().layout_job(job)), None)
                                                } else if node.element_children > 0 {
                                                    let count_str = counted(
                                                        node.element_children,
                                                        "el",
                                                        "els",
                                                    );
                                                    (
                                                        None,
                                                        Some(layout_badge_galley(
                                                            ui.painter(),
                                                            count_str,
                                                            p.muted,
                                                            avail,
                                                        )),
                                                    )
                                                } else {
                                                    (None, None)
                                                }
                                            } else {
                                                (None, None)
                                            };

                                            XmlRowGalleys::Element {
                                                tag_galley,
                                                attr_galleys,
                                                extra_attr_galley,
                                                tail_text,
                                                tail_count_badge,
                                            }
                                        }
                                        XmlKind::Text => {
                                            let pill = static_pills.text_pill(
                                                ui.painter(),
                                                green_ink,
                                                dark,
                                                galley_epoch,
                                            );
                                            let pill_w =
                                                (pill.size().x + 9.0_f32).min(60.0_f32) + 6.0_f32;
                                            let avail = (bucket_w - pill_w).max(8.0_f32);
                                            let excerpt =
                                                single_line_excerpt(node.text_preview_src(), 120);
                                            let job = highlighted_job(
                                                &excerpt,
                                                needle,
                                                FontId::proportional(theme::SMALL_TEXT),
                                                p.text,
                                                p.selection,
                                                avail,
                                            );
                                            XmlRowGalleys::Text {
                                                body: ui.painter().layout_job(job),
                                            }
                                        }
                                        XmlKind::Comment => {
                                            let pill = static_pills.comment_pill(
                                                ui.painter(),
                                                p.muted,
                                                dark,
                                                galley_epoch,
                                            );
                                            let pill_w =
                                                (pill.size().x + 9.0_f32).min(70.0_f32) + 6.0_f32;
                                            let avail = (bucket_w - pill_w).max(8.0_f32);
                                            let excerpt =
                                                single_line_excerpt(node.text_preview_src(), 120);
                                            let job = highlighted_job(
                                                &excerpt,
                                                needle,
                                                FontId::monospace(11.5_f32),
                                                p.muted,
                                                p.selection,
                                                avail,
                                            );
                                            XmlRowGalleys::Comment {
                                                body: ui.painter().layout_job(job),
                                            }
                                        }
                                        XmlKind::Pi => {
                                            let tag_galley = layout_badge_galley(
                                                ui.painter(),
                                                format!("<{}>", node.tag),
                                                pi_fg,
                                                120.0_f32,
                                            );
                                            let pill_w = (tag_galley.size().x + 9.0_f32)
                                                .min(120.0_f32)
                                                + 6.0_f32;
                                            let avail = (bucket_w - pill_w).max(8.0_f32);
                                            let excerpt =
                                                single_line_excerpt(node.text_preview_src(), 100);
                                            let job = highlighted_job(
                                                &excerpt,
                                                needle,
                                                FontId::monospace(11.5_f32),
                                                p.muted,
                                                p.selection,
                                                avail,
                                            );
                                            XmlRowGalleys::Pi {
                                                tag_galley,
                                                body: ui.painter().layout_job(job),
                                            }
                                        }
                                    },
                                );

                                match row_galleys.as_ref() {
                                    XmlRowGalleys::Element {
                                        tag_galley,
                                        attr_galleys,
                                        extra_attr_galley,
                                        tail_text,
                                        tail_count_badge,
                                    } => {
                                        let w = paint_cached_badge_in_row(
                                            ui.painter(),
                                            x,
                                            cy,
                                            Arc::clone(tag_galley),
                                            tag_fill,
                                            tag_stroke,
                                            tag_fg,
                                            (rect.right() - x - right_reserve).min(200.0_f32),
                                        );
                                        x += w + 6.0_f32;
                                        for attr_g in attr_galleys {
                                            let avail = rect.right() - x - right_reserve;
                                            if avail < 18.0_f32 {
                                                break;
                                            }
                                            let aw = paint_cached_badge_in_row(
                                                ui.painter(),
                                                x,
                                                cy,
                                                Arc::clone(attr_g),
                                                attr_fill,
                                                attr_stroke,
                                                attr_fg,
                                                avail.min(210.0_f32),
                                            );
                                            x += aw + 5.0_f32;
                                        }
                                        if let Some(extra_g) = extra_attr_galley {
                                            let avail = rect.right() - x - right_reserve;
                                            if avail >= 18.0_f32 {
                                                let ew = paint_cached_badge_in_row(
                                                    ui.painter(),
                                                    x,
                                                    cy,
                                                    Arc::clone(extra_g),
                                                    p.plinth,
                                                    p.hairline,
                                                    p.muted,
                                                    avail,
                                                );
                                                x += ew + 5.0_f32;
                                            }
                                        }
                                        let avail = rect.right() - x - right_reserve;
                                        if avail > 20.0_f32 {
                                            if let Some(g) = tail_text {
                                                ui.painter().galley(
                                                    Pos2::new(x, cy - g.size().y * 0.5_f32),
                                                    Arc::clone(g),
                                                    green_ink,
                                                );
                                            } else if let Some(g) = tail_count_badge {
                                                paint_cached_badge_in_row(
                                                    ui.painter(),
                                                    x,
                                                    cy,
                                                    Arc::clone(g),
                                                    p.plinth,
                                                    p.hairline,
                                                    p.muted,
                                                    avail,
                                                );
                                            }
                                        }
                                    }
                                    XmlRowGalleys::Text { body } => {
                                        let pill = static_pills.text_pill(
                                            ui.painter(),
                                            green_ink,
                                            dark,
                                            galley_epoch,
                                        );
                                        let w = paint_cached_badge_in_row(
                                            ui.painter(),
                                            x,
                                            cy,
                                            pill,
                                            text_pill_fill,
                                            text_pill_stroke,
                                            green_ink,
                                            60.0_f32,
                                        );
                                        x += w + 6.0_f32;
                                        ui.painter().galley(
                                            Pos2::new(x, cy - body.size().y * 0.5_f32),
                                            Arc::clone(body),
                                            p.text,
                                        );
                                    }
                                    XmlRowGalleys::Comment { body } => {
                                        let pill = static_pills.comment_pill(
                                            ui.painter(),
                                            p.muted,
                                            dark,
                                            galley_epoch,
                                        );
                                        let w = paint_cached_badge_in_row(
                                            ui.painter(),
                                            x,
                                            cy,
                                            pill,
                                            p.plinth,
                                            p.hairline,
                                            p.muted,
                                            70.0_f32,
                                        );
                                        x += w + 6.0_f32;
                                        ui.painter().galley(
                                            Pos2::new(x, cy - body.size().y * 0.5_f32),
                                            Arc::clone(body),
                                            p.muted,
                                        );
                                    }
                                    XmlRowGalleys::Pi { tag_galley, body } => {
                                        let w = paint_cached_badge_in_row(
                                            ui.painter(),
                                            x,
                                            cy,
                                            Arc::clone(tag_galley),
                                            p.plinth,
                                            p.hairline,
                                            pi_fg,
                                            120.0_f32,
                                        );
                                        x += w + 6.0_f32;
                                        ui.painter().galley(
                                            Pos2::new(x, cy - body.size().y * 0.5_f32),
                                            Arc::clone(body),
                                            p.muted,
                                        );
                                    }
                                }

                                // Quick inline XPath & Value copy buttons on hovered / selected row
                                if hovered || is_sel {
                                    let btn_h = 18.0_f32;
                                    let xp_rect = Rect::from_min_size(
                                        Pos2::new(rect.right() - 52.0_f32, cy - btn_h * 0.5_f32),
                                        egui::vec2(46.0_f32, btn_h),
                                    );
                                    let val_rect = Rect::from_min_size(
                                        Pos2::new(xp_rect.left() - 42.0_f32, cy - btn_h * 0.5_f32),
                                        egui::vec2(38.0_f32, btn_h),
                                    );
                                    let val_resp = ui
                                        .interact(
                                            val_rect,
                                            ui.id().with(("xml-copy-val", node_idx)),
                                            egui::Sense::click(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Copy element text/value");
                                    let xp_resp = lazy_hover_text(
                                        ui.interact(
                                            xp_rect,
                                            ui.id().with(("xml-copy-xp", node_idx)),
                                            egui::Sense::click(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand),
                                        || format!("Copy XPath: {}", node_xpath(nodes, node_idx)),
                                    );
                                    for (r, lbl, active) in [
                                        (val_rect, "Val", val_resp.hovered()),
                                        (xp_rect, "XPath", xp_resp.hovered()),
                                    ] {
                                        ui.painter().rect_filled(
                                            r,
                                            3,
                                            if active { p.hover } else { p.plinth },
                                        );
                                        ui.painter().rect_stroke(
                                            r,
                                            3,
                                            Stroke::new(
                                                0.75_f32,
                                                if active { p.accent } else { p.hairline },
                                            ),
                                            egui::StrokeKind::Inside,
                                        );
                                        ui.painter().text(
                                            r.center(),
                                            egui::Align2::CENTER_CENTER,
                                            lbl,
                                            FontId::monospace(10.0_f32),
                                            if active { p.ink(p.accent) } else { p.muted },
                                        );
                                    }
                                    if val_resp.clicked() {
                                        copy_req = Some((
                                            node.copy_value(),
                                            format!("Copied value for <{}>", node.tag),
                                        ));
                                    } else if xp_resp.clicked() {
                                        let xp = node_xpath(nodes, node_idx);
                                        copy_req = Some((xp.clone(), format!("Copied XPath {xp}")));
                                    }
                                }

                                let resp = lazy_hover_text(
                                    resp.on_hover_cursor(egui::CursorIcon::PointingHand),
                                    || {
                                        let mut tip = node_xpath(nodes, node_idx);
                                        if !node.attrs.is_empty() {
                                            tip.push('\n');
                                            for (ak, av) in node.attrs.iter().take(12) {
                                                tip.push_str(&format!(
                                                    "@{ak}=\"{}\"\n",
                                                    single_line_excerpt(av, 120)
                                                ));
                                            }
                                            if node.attrs.len() > 12 {
                                                tip.push_str(&format!(
                                                    "… +{} more attributes\n",
                                                    node.attrs.len().saturating_sub(12)
                                                ));
                                            }
                                        }
                                        if let Some(ref txt) = node.inline_text {
                                            tip.push_str(&format!(
                                                "\n{}",
                                                single_line_excerpt(txt, 320)
                                            ));
                                        }
                                        tip
                                    },
                                );
                                if resp.double_clicked() {
                                    if node.child_count > 0 && !filtering {
                                        toggle_idx = Some(node_idx);
                                    } else {
                                        let xp = node_xpath(nodes, node_idx);
                                        copy_req = Some((xp.clone(), format!("Copied XPath {xp}")));
                                    }
                                } else if resp.clicked() {
                                    selected = Some(node_idx);
                                }
                                resp.context_menu(|ui| {
                                    if ui.button("Copy XPath").clicked() {
                                        let xp = node_xpath(nodes, node_idx);
                                        copy_req = Some((xp.clone(), format!("Copied XPath {xp}")));
                                        ui.close();
                                    }
                                    if ui.button("Copy value").clicked() {
                                        copy_req = Some((
                                            node.copy_value(),
                                            format!("Copied value for <{}>", node.tag),
                                        ));
                                        ui.close();
                                    }
                                    for (ak, av) in node.attrs.iter().take(8) {
                                        if ui.button(format!("Copy @{ak}")).clicked() {
                                            copy_req = Some((
                                                av.clone(),
                                                format!("Copied @{ak} value"),
                                            ));
                                            ui.close();
                                        }
                                    }
                                });
                            }
                        });
                }
            });
        self.selected = selected;
        if clear_filter {
            self.search.clear();
            self.dirty = true;
        }
        if !self.hosted_chrome {
            design::specimen_card_chrome(
                ui.painter(),
                tree_card.response.rect,
                6.0_f32,
                None,
                p,
                dark,
            );
        }

        if let Some(idx) = toggle_idx {
            if let Some(node) = self.nodes.get_mut(idx) {
                node.expanded = !node.expanded;
                self.dirty = true;
            }
        }
        if let Some((text, toast)) = copy_req {
            copy_with_toast(ui.ctx(), actions, text, toast);
        }
    }
}
