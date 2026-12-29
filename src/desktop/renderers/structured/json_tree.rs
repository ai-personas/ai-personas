//! Virtualized searchable JSON tree renderer with type badges and JSON Pointer copy.

use super::common::{
    chip_pill, clickable_path_pill, compact_action_button, copy_with_toast, counted,
    hairline_bar_28, highlighted_job, lazy_hover_text, paint_badge_in_row, single_line_excerpt,
    MAX_STRUCTURED_BYTES, MAX_TREE_NODES,
};
use crate::desktop::renderers::{
    chrome_kit, shell, FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile,
    RenderedView, RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{design, theme};
use eframe::egui::{self, Color32, FontId, Pos2, Rect, Stroke, Ui};
use std::collections::HashMap;
use std::sync::Arc;

const JSON_ROW_CACHE_CAP: usize = 256;

pub struct JsonTreeRenderer {
    descriptor: RendererDescriptor,
}

impl JsonTreeRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.json_tree",
                "Tree",
                RendererGroup::Structured,
                88,
                Some(24 * 1024 * 1024),
                true,
                "Virtualized searchable JSON tree with type badges and JSON Pointer copy",
            ),
        }
    }
}

impl Default for JsonTreeRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for JsonTreeRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        if !probe.is_text {
            return None;
        }
        let ext = probe.ext.as_str();
        let fmt = probe.format_id.as_str();
        if ext == "ipynb" || fmt == "ipynb" || fmt == "jupyter_notebook" {
            return Some(70);
        }
        if matches!(ext, "jsonl" | "ndjson") || matches!(fmt, "jsonl" | "ndjson") {
            return None;
        }
        if matches!(ext, "json" | "gbrjob" | "kicad_pro" | "geojson")
            || matches!(fmt, "json" | "gbrjob" | "kicad_pro" | "geojson")
            || probe.declared_mime == "application/json"
            || probe.declared_mime == "application/geo+json"
            || probe.declared_mime.ends_with("+json")
        {
            return Some(88);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (text, truncated) = input.read_text_capped(MAX_STRUCTURED_BYTES)?;
        if truncated {
            return Err("JSON file exceeds the structured tree parse limit.".into());
        }
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("Invalid JSON: {e}"))?;
        let (nodes, max_depth, capped) = flatten_json_tree(&value);
        let root_summary = match &value {
            serde_json::Value::Object(m) => format!("Object · {}", counted(m.len(), "key", "keys")),
            serde_json::Value::Array(a) => format!("Array · {}", counted(a.len(), "item", "items")),
            serde_json::Value::String(_) => "String".into(),
            serde_json::Value::Number(_) => "Number".into(),
            serde_json::Value::Bool(_) => "Boolean".into(),
            serde_json::Value::Null => "Null".into(),
        };
        let mut cached_chips = vec![
            MetadataChip::plain(root_summary),
            MetadataChip::plain(counted(nodes.len(), "node", "nodes")),
            MetadataChip::plain(format!("depth {max_depth}")),
        ];
        if capped {
            cached_chips.push(MetadataChip::tinted(
                "Tree capped at 250k nodes",
                chrome_kit::AMBER_TONE,
            ));
        }
        let mut view = JsonTreeView {
            root: value,
            nodes,
            visible: Vec::new(),
            matched: Vec::new(),
            match_indices: Vec::new(),
            match_count: 0,
            search: String::new(),
            needle_lower: String::new(),
            search_rev: 0,
            dirty: true,
            selected: None,
            hosted_chrome: false,
            capped,
            cached_chips,
            type_pill_cache: JsonTypePillCache::default(),
            row_galley_cache: JsonRowGalleyCache::default(),
        };
        view.rebuild_visible();
        Ok(Box::new(view))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonKind {
    Object,
    Array,
    String,
    Number,
    Bool,
    Null,
}

impl JsonKind {
    fn index(self) -> usize {
        match self {
            Self::Object => 0,
            Self::Array => 1,
            Self::String => 2,
            Self::Number => 3,
            Self::Bool => 4,
            Self::Null => 5,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Object => "obj",
            Self::Array => "arr",
            Self::String => "str",
            Self::Number => "num",
            Self::Bool => "bool",
            Self::Null => "null",
        }
    }

    fn is_container(self) -> bool {
        matches!(self, Self::Object | Self::Array)
    }
}

#[derive(Default)]
struct JsonTypePillCache {
    key: Option<(bool, u64)>,
    galleys: [Option<Arc<egui::Galley>>; 6],
}

impl JsonTypePillCache {
    fn get_or_build(
        &mut self,
        painter: &egui::Painter,
        kind: JsonKind,
        fg: Color32,
        dark: bool,
        galley_epoch: u64,
    ) -> Arc<egui::Galley> {
        let key = (dark, galley_epoch);
        if self.key != Some(key) {
            self.galleys = Default::default();
            self.key = Some(key);
        }
        let slot = &mut self.galleys[kind.index()];
        if let Some(g) = slot {
            return Arc::clone(g);
        }
        let font = FontId::new(10.5_f32, theme::font_mono_bold());
        let g = painter.layout_no_wrap(kind.tag().to_owned(), font, fg);
        *slot = Some(Arc::clone(&g));
        g
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct JsonRowGalleyKey {
    node_idx: usize,
    avail_bucket: u16,
    dark: bool,
    search_rev: u64,
}

struct JsonRowGalleys {
    key_galley: Arc<egui::Galley>,
    val_galley: Option<Arc<egui::Galley>>,
}

#[derive(Default)]
struct JsonRowGalleyCache {
    epoch: u64,
    tick: u64,
    entries: HashMap<JsonRowGalleyKey, (u64, JsonRowGalleys)>,
}

impl JsonRowGalleyCache {
    fn sync_epoch(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.entries.clear();
            self.tick = 0;
            self.epoch = epoch;
        }
    }

    fn get_or_insert_with(
        &mut self,
        key: JsonRowGalleyKey,
        build: impl FnOnce() -> JsonRowGalleys,
    ) -> (Arc<egui::Galley>, Option<Arc<egui::Galley>>) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some((last, entry)) = self.entries.get_mut(&key) {
            *last = tick;
            return (
                Arc::clone(&entry.key_galley),
                entry.val_galley.as_ref().map(Arc::clone),
            );
        }
        if self.entries.len() >= JSON_ROW_CACHE_CAP {
            let mut ticks: Vec<u64> = self.entries.values().map(|(t, _)| *t).collect();
            let evict_n = JSON_ROW_CACHE_CAP / 4;
            let (_, nth, _) = ticks.select_nth_unstable(evict_n);
            let cutoff = *nth;
            self.entries.retain(|_, (t, _)| *t > cutoff);
            if self.entries.len() >= JSON_ROW_CACHE_CAP {
                self.entries.clear();
            }
        }
        let built = build();
        let res = (
            Arc::clone(&built.key_galley),
            built.val_galley.as_ref().map(Arc::clone),
        );
        self.entries.insert(key, (tick, built));
        res
    }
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

struct JsonNode {
    parent: Option<usize>,
    depth: u16,
    key: String,
    pointer: String,
    kind: JsonKind,
    preview: String,
    copy_value: Option<String>,
    child_count: usize,
    subtree_end: usize,
    expanded: bool,
    search_haystack: String,
}

fn escape_json_pointer_token(token: &str) -> String {
    if token.contains('~') || token.contains('/') {
        token.replace('~', "~0").replace('/', "~1")
    } else {
        token.to_owned()
    }
}

fn flatten_json_tree(root: &serde_json::Value) -> (Vec<JsonNode>, u16, bool) {
    enum Work<'a> {
        Enter {
            parent: Option<usize>,
            depth: u16,
            key: String,
            pointer: String,
            val: &'a serde_json::Value,
        },
        Exit(usize),
    }

    let mut nodes: Vec<JsonNode> = Vec::with_capacity(256);
    let mut stack: Vec<Work<'_>> = vec![Work::Enter {
        parent: None,
        depth: 0,
        key: "$".to_owned(),
        pointer: String::new(),
        val: root,
    }];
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
                key,
                pointer,
                val,
            } => {
                if nodes.len() >= MAX_TREE_NODES {
                    capped = true;
                    continue;
                }
                max_depth = max_depth.max(depth);
                let idx = nodes.len();
                let (kind, preview, copy_value, child_count) = match val {
                    serde_json::Value::Object(map) => (
                        JsonKind::Object,
                        format!("{{ {} }}", counted(map.len(), "key", "keys")),
                        None,
                        map.len(),
                    ),
                    serde_json::Value::Array(items) => (
                        JsonKind::Array,
                        format!("[ {} ]", counted(items.len(), "item", "items")),
                        None,
                        items.len(),
                    ),
                    serde_json::Value::String(s) => (
                        JsonKind::String,
                        format!("\"{}\"", single_line_excerpt(s, 140)),
                        Some(s.clone()),
                        0,
                    ),
                    serde_json::Value::Number(n) => {
                        let s = n.to_string();
                        (JsonKind::Number, s.clone(), Some(s), 0)
                    }
                    serde_json::Value::Bool(b) => {
                        let s = if *b { "true" } else { "false" }.to_owned();
                        (JsonKind::Bool, s.clone(), Some(s), 0)
                    }
                    serde_json::Value::Null => {
                        (JsonKind::Null, "null".to_owned(), Some("null".to_owned()), 0)
                    }
                };
                let haystack = if kind.is_container() {
                    format!("{}\n{}", key.to_lowercase(), pointer.to_lowercase())
                } else {
                    format!(
                        "{}\n{}\n{}",
                        key.to_lowercase(),
                        preview.to_lowercase(),
                        pointer.to_lowercase()
                    )
                };
                nodes.push(JsonNode {
                    parent,
                    depth,
                    key,
                    pointer: pointer.clone(),
                    kind,
                    preview,
                    copy_value,
                    child_count,
                    subtree_end: idx + 1,
                    expanded: depth < 2 && child_count > 0,
                    search_haystack: haystack,
                });
                stack.push(Work::Exit(idx));
                let next_depth = depth.saturating_add(1);
                match val {
                    serde_json::Value::Object(map) => {
                        for (k, child) in map.iter().rev() {
                            let seg = escape_json_pointer_token(k);
                            stack.push(Work::Enter {
                                parent: Some(idx),
                                depth: next_depth,
                                key: k.clone(),
                                pointer: format!("{pointer}/{seg}"),
                                val: child,
                            });
                        }
                    }
                    serde_json::Value::Array(items) => {
                        for (i, child) in items.iter().enumerate().rev() {
                            stack.push(Work::Enter {
                                parent: Some(idx),
                                depth: next_depth,
                                key: format!("[{i}]"),
                                pointer: format!("{pointer}/{i}"),
                                val: child,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    (nodes, max_depth, capped)
}

struct JsonTreeView {
    root: serde_json::Value,
    nodes: Vec<JsonNode>,
    visible: Vec<usize>,
    matched: Vec<bool>,
    match_indices: Vec<usize>,
    match_count: usize,
    search: String,
    needle_lower: String,
    search_rev: u64,
    dirty: bool,
    selected: Option<usize>,
    hosted_chrome: bool,
    capped: bool,
    cached_chips: Vec<MetadataChip>,
    type_pill_cache: JsonTypePillCache,
    row_galley_cache: JsonRowGalleyCache,
}

fn serialize_json_node_value(root: &serde_json::Value, node: &JsonNode) -> String {
    if let Some(ref scalar) = node.copy_value {
        return scalar.clone();
    }
    let Some(val) = root.pointer(&node.pointer) else {
        return node.preview.clone();
    };
    let is_small = match val {
        serde_json::Value::Object(m) => m.len() <= 32,
        serde_json::Value::Array(a) => a.len() <= 32,
        _ => true,
    };
    if is_small {
        serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string())
    } else {
        val.to_string()
    }
}

impl JsonTreeView {
    fn copy_value_for(&self, idx: usize) -> String {
        self.nodes
            .get(idx)
            .map(|node| serialize_json_node_value(&self.root, node))
            .unwrap_or_default()
    }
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
                self.visible.push(i);
                let node = &self.nodes[i];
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
                if node.search_haystack.contains(&self.needle_lower) {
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

impl RenderedView for JsonTreeView {
    fn renderer_id(&self) -> &str {
        "builtin.json_tree"
    }

    fn label(&self) -> &str {
        "Tree"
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
                if let Some(idx) = self.selected.filter(|&i| i < self.nodes.len()) {
                    ctx.copy_text(self.copy_value_for(idx));
                } else if !self.nodes.is_empty() {
                    ctx.copy_text(self.copy_value_for(0));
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
        if let Some(node) = self.selected.and_then(|i| self.nodes.get(i)) {
            let ptr = if node.pointer.is_empty() {
                "/"
            } else {
                node.pointer.as_str()
            };
            chips.push(MetadataChip::tinted(ptr, theme::ACCENT));
        }
        chips
    }

    fn truncation_notice(&self) -> Option<String> {
        if self.capped {
            Some(
                "JSON tree capped at 250,000 nodes — remaining nodes and search matches are omitted."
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

        // ONE frameless 28px hairline top bar: tree actions left + live click-to-copy pointer right
        let filtering = !self.needle_lower.is_empty();
        let show_match_pill = filtering && !self.hosted_chrome;
        let bar_w = ui.available_width().max(1.0_f32);
        let left_reserve = if show_match_pill {
            285.0_f32
        } else {
            200.0_f32
        };
        let right_max_w = (bar_w - left_reserve).max(48.0_f32);
        let focus_ptr: Option<&str> = self
            .nodes
            .get(self.selected.unwrap_or(0))
            .map(|n| if n.pointer.is_empty() { "/" } else { n.pointer.as_str() });
        let mut copy_req: Option<(String, String)> = None;
        let mut copy_val_idx: Option<usize> = None;
        let mut action_cmd: Option<u8> = None;

        hairline_bar_28(
            ui,
            |ui| {
                if compact_action_button(ui, "+All", p)
                    .on_hover_text("Expand all objects and arrays")
                    .clicked()
                {
                    action_cmd = Some(10);
                }
                if compact_action_button(ui, "−All", p)
                    .on_hover_text("Collapse back to top level")
                    .clicked()
                {
                    action_cmd = Some(11);
                }
                design::divider_v(ui, 14.0_f32);
                for (d, lbl, tip) in [
                    (1_u8, "D1", "Expand nodes up to depth 1"),
                    (2_u8, "D2", "Expand nodes up to depth 2"),
                    (3_u8, "D3", "Expand nodes up to depth 3"),
                ] {
                    if compact_action_button(ui, lbl, p)
                        .on_hover_text(tip)
                        .clicked()
                    {
                        action_cmd = Some(d);
                    }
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
                    if let Some(ptr) = focus_ptr {
                        if clickable_path_pill(
                            ui,
                            ptr,
                            p.ink(p.accent),
                            p,
                            right_max_w,
                            "Click to copy JSON Pointer",
                        )
                        .clicked()
                        {
                            copy_req =
                                Some((ptr.to_owned(), format!("Copied JSON Pointer {ptr}")));
                        }
                    }
                }
            },
        );

        match action_cmd {
            Some(10) => self.expand_all(),
            Some(11) => self.collapse_all(),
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
        let type_pills = &mut self.type_pill_cache;
        let row_cache = &mut self.row_galley_cache;
        let row_h = 25.0_f32;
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
                            design::semibold("No matching JSON nodes", theme::BODY_TEXT)
                                .color(p.text),
                        );
                        if filtering && ui.small_button("Clear filter").clicked() {
                            clear_filter = true;
                        }
                    });
                    ui.add_space(16.0_f32);
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("json-tree-vscroll")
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
                                        p.accent,
                                    );
                                } else if hovered {
                                    ui.painter().rect_filled(rect, 0, hover_fill);
                                } else if is_hit {
                                    ui.painter().rect_filled(rect, 0, hit_fill);
                                } else if vis_pos % 2 == 1 {
                                    ui.painter().rect_filled(rect, 0, zebra_fill);
                                }

                                // Subtle vertical indent guide rails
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

                                // Expand/collapse chevron for non-empty containers
                                if node.child_count > 0 {
                                    let chev_rect = Rect::from_min_size(
                                        Pos2::new(x, rect.top()),
                                        egui::vec2(16.0_f32, row_h),
                                    );
                                    let chev_resp = ui
                                        .interact(
                                            chev_rect,
                                            ui.id().with(("json-chev", node_idx)),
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

                                // Cached static type badge pill (`obj`, `arr`, `str`, `num`, `bool`, `null`)
                                let (badge_base, badge_alpha) = match node.kind {
                                    JsonKind::Object => (p.accent, if dark { 0.16 } else { 0.12 }),
                                    JsonKind::Array => (theme::BLUE, if dark { 0.18 } else { 0.11 }),
                                    JsonKind::String => (theme::GREEN, if dark { 0.15 } else { 0.11 }),
                                    JsonKind::Number => (p.amber, if dark { 0.16 } else { 0.12 }),
                                    JsonKind::Bool => (theme::BLUE, if dark { 0.15 } else { 0.10 }),
                                    JsonKind::Null => (p.muted, if dark { 0.14 } else { 0.10 }),
                                };
                                let badge_fill = badge_base.gamma_multiply(badge_alpha);
                                let badge_stroke = badge_base.gamma_multiply(0.38_f32);
                                let badge_fg = p.ink_on(badge_base, badge_fill);
                                let right_reserve = if hovered || is_sel { 92.0_f32 } else { 10.0_f32 };
                                let badge_max_w = (rect.right() - x - right_reserve).max(0.0_f32);
                                let badge_galley = type_pills.get_or_build(
                                    ui.painter(),
                                    node.kind,
                                    badge_fg,
                                    dark,
                                    galley_epoch,
                                );
                                let badge_w = if badge_max_w >= badge_galley.size().x + 9.0_f32 {
                                    paint_cached_badge_in_row(
                                        ui.painter(),
                                        x,
                                        cy,
                                        badge_galley,
                                        badge_fill,
                                        badge_stroke,
                                        badge_fg,
                                        badge_max_w,
                                    )
                                } else {
                                    paint_badge_in_row(
                                        ui.painter(),
                                        x,
                                        cy,
                                        node.kind.tag(),
                                        badge_fill,
                                        badge_stroke,
                                        badge_fg,
                                        badge_max_w,
                                    )
                                };
                                x += badge_w + 7.0_f32;

                                // Cached key + value/count galleys
                                let remaining_w = (rect.right() - x - right_reserve).max(20.0_f32);
                                let avail_bucket = (remaining_w / 4.0_f32)
                                    .floor()
                                    .clamp(1.0_f32, u16::MAX as f32)
                                    as u16;
                                let bucket_rem_w = ((avail_bucket as f32) * 4.0_f32)
                                    .min(remaining_w)
                                    .max(20.0_f32);
                                let key_fg = if node.kind.is_container() {
                                    p.text
                                } else {
                                    p.text.gamma_multiply(0.92_f32)
                                };
                                let val_color = match node.kind {
                                    JsonKind::String => p.ink(theme::GREEN),
                                    JsonKind::Number => p.ink(p.amber),
                                    JsonKind::Bool => p.ink(theme::BLUE),
                                    JsonKind::Null => p.muted,
                                    _ => p.text,
                                };
                                let (key_galley, val_galley) = row_cache.get_or_insert_with(
                                    JsonRowGalleyKey {
                                        node_idx,
                                        avail_bucket,
                                        dark,
                                        search_rev,
                                    },
                                    || {
                                        let key_job = highlighted_job(
                                            &node.key,
                                            needle,
                                            if node.kind.is_container() {
                                                FontId::new(12.0_f32, theme::font_mono_bold())
                                            } else {
                                                FontId::monospace(12.0_f32)
                                            },
                                            key_fg,
                                            p.selection,
                                            (bucket_rem_w * 0.45_f32)
                                                .max(48.0_f32)
                                                .min(bucket_rem_w),
                                        );
                                        let key_g = ui.painter().layout_job(key_job);
                                        let val_max_w =
                                            (bucket_rem_w - key_g.size().x - 6.0_f32).max(0.0_f32);
                                        let val_g = if val_max_w > 16.0_f32 {
                                            if node.kind.is_container() {
                                                let font =
                                                    FontId::new(10.5_f32, theme::font_mono_bold());
                                                let mut job =
                                                    egui::text::LayoutJob::simple_singleline(
                                                        node.preview.clone(),
                                                        font,
                                                        p.muted,
                                                    );
                                                job.wrap.max_width =
                                                    (val_max_w - 10.0_f32).max(8.0_f32);
                                                job.wrap.max_rows = 1;
                                                Some(ui.painter().layout_job(job))
                                            } else {
                                                let v_max = (val_max_w - 10.0_f32).max(8.0_f32);
                                                let val_job = highlighted_job(
                                                    &node.preview,
                                                    needle,
                                                    FontId::monospace(12.0_f32),
                                                    val_color,
                                                    p.selection,
                                                    v_max,
                                                );
                                                Some(ui.painter().layout_job(val_job))
                                            }
                                        } else {
                                            None
                                        };
                                        JsonRowGalleys {
                                            key_galley: key_g,
                                            val_galley: val_g,
                                        }
                                    },
                                );
                                let key_w = key_galley.size().x;
                                ui.painter().galley(
                                    Pos2::new(x, cy - key_galley.size().y * 0.5_f32),
                                    key_galley,
                                    key_fg,
                                );
                                x += key_w + 6.0_f32;

                                // Colon + Value preview (or exact item count badge)
                                let val_max_w = (rect.right() - x - right_reserve).max(0.0_f32);
                                if let Some(val_g) = val_galley.filter(|_| val_max_w > 16.0_f32) {
                                    if node.kind.is_container() {
                                        paint_cached_badge_in_row(
                                            ui.painter(),
                                            x,
                                            cy,
                                            val_g,
                                            p.plinth,
                                            p.hairline,
                                            p.muted,
                                            val_max_w,
                                        );
                                    } else {
                                        ui.painter().text(
                                            Pos2::new(x, cy),
                                            egui::Align2::LEFT_CENTER,
                                            ":",
                                            FontId::monospace(12.0_f32),
                                            p.muted,
                                        );
                                        x += 10.0_f32;
                                        ui.painter().galley(
                                            Pos2::new(x, cy - val_g.size().y * 0.5_f32),
                                            val_g,
                                            val_color,
                                        );
                                    }
                                }

                                // Quick inline Copy Value / Copy Pointer pills on hovered or selected row
                                let ptr_display = if node.pointer.is_empty() {
                                    "/"
                                } else {
                                    node.pointer.as_str()
                                };
                                if hovered || is_sel {
                                    let btn_h = 18.0_f32;
                                    let ptr_rect = Rect::from_min_size(
                                        Pos2::new(rect.right() - 42.0_f32, cy - btn_h * 0.5_f32),
                                        egui::vec2(36.0_f32, btn_h),
                                    );
                                    let val_rect = Rect::from_min_size(
                                        Pos2::new(ptr_rect.left() - 42.0_f32, cy - btn_h * 0.5_f32),
                                        egui::vec2(38.0_f32, btn_h),
                                    );
                                    let val_resp = ui
                                        .interact(
                                            val_rect,
                                            ui.id().with(("json-copy-val", node_idx)),
                                            egui::Sense::click(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Copy value");
                                    let ptr_resp = lazy_hover_text(
                                        ui.interact(
                                            ptr_rect,
                                            ui.id().with(("json-copy-ptr", node_idx)),
                                            egui::Sense::click(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand),
                                        || format!("Copy JSON Pointer: {ptr_display}"),
                                    );
                                    for (r, lbl, active) in [
                                        (val_rect, "Val", val_resp.hovered()),
                                        (ptr_rect, "Ptr", ptr_resp.hovered()),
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
                                        copy_val_idx = Some(node_idx);
                                    } else if ptr_resp.clicked() {
                                        copy_req = Some((
                                            ptr_display.to_owned(),
                                            format!("Copied JSON Pointer {ptr_display}"),
                                        ));
                                    }
                                }

                                let resp = lazy_hover_text(
                                    resp.on_hover_cursor(egui::CursorIcon::PointingHand),
                                    || {
                                        if node.kind.is_container() {
                                            format!(
                                                "{ptr_display}\n{} · {}\nClick to select · Double-click to toggle",
                                                node.kind.tag(),
                                                node.preview
                                            )
                                        } else {
                                            let val_preview = node
                                                .copy_value
                                                .as_deref()
                                                .unwrap_or(&node.preview);
                                            format!(
                                                "{ptr_display}\n{}\nClick to select · Double-click to copy value",
                                                single_line_excerpt(val_preview, 400)
                                            )
                                        }
                                    },
                                );
                                if resp.double_clicked() {
                                    if node.child_count > 0 && !filtering {
                                        toggle_idx = Some(node_idx);
                                    } else {
                                        copy_val_idx = Some(node_idx);
                                    }
                                } else if resp.clicked() {
                                    selected = Some(node_idx);
                                }
                                resp.context_menu(|ui| {
                                    if ui.button("Copy value").clicked() {
                                        copy_val_idx = Some(node_idx);
                                        ui.close();
                                    }
                                    if ui.button("Copy JSON Pointer").clicked() {
                                        copy_req = Some((
                                            ptr_display.to_owned(),
                                            format!("Copied JSON Pointer {ptr_display}"),
                                        ));
                                        ui.close();
                                    }
                                    if node.child_count > 0 && !filtering {
                                        let label = if node.expanded {
                                            "Collapse subtree"
                                        } else {
                                            "Expand subtree"
                                        };
                                        if ui.button(label).clicked() {
                                            toggle_idx = Some(node_idx);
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
        if let Some(idx) = copy_val_idx {
            if let Some(node) = self.nodes.get(idx) {
                let text = serialize_json_node_value(&self.root, node);
                let toast = format!("Copied value for {}", node.key);
                copy_with_toast(ui.ctx(), actions, text, toast);
            }
        } else if let Some((text, toast)) = copy_req {
            copy_with_toast(ui.ctx(), actions, text, toast);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flatten_json_tree_does_not_eagerly_serialize_containers() {
        let mut val = serde_json::json!({"leaf": "hello"});
        for _ in 0..80 {
            val = serde_json::json!({"nested": val});
        }
        let (nodes, max_depth, capped) = flatten_json_tree(&val);
        assert!(!capped);
        assert!(max_depth >= 80);
        for node in &nodes {
            if node.kind.is_container() {
                assert!(
                    node.copy_value.is_none(),
                    "container nodes must serialize lazily on Copy"
                );
            }
        }
        let copied = serialize_json_node_value(&val, &nodes[0]);
        assert!(copied.contains("\"leaf\""));
        assert!(copied.contains("\"hello\""));
    }
}
