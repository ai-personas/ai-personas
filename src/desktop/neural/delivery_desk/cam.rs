//! Local receiving inspection of one exact issue. Never a supplier submission.
mod plot;
use super::*;
use crate::desktop::artifacts::PreviewCancellation;
use plot::{Archive, Bounds, Info, Plot};
use std::{fmt::Write as _, path::Path};

const TOP_COPPER_HUE: Color32 = Color32::from_rgb(245, 148, 96);
const BOTTOM_COPPER_HUE: Color32 = Color32::from_rgb(84, 198, 224);
const OUTLINE_HUE: Color32 = Color32::from_rgb(202, 218, 234);

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayerRole {
    Drill,
    Outline,
    Legend,
    Paste,
    Copper,
    Soldermask,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayerSide {
    Top,
    Bottom,
    Inner,
    Both,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LayerKind {
    role: LayerRole,
    side: LayerSide,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayerPreset {
    All,
    TopSide,
    BottomSide,
    DrillOutline,
}

fn is_layer_keyword(token: &str) -> bool {
    matches!(
        token,
        "cu" | "copper"
            | "mask"
            | "soldermask"
            | "silk"
            | "silks"
            | "silkscreen"
            | "legend"
            | "paste"
            | "solderpaste"
            | "fab"
            | "crtyd"
            | "courtyard"
            | "adhes"
            | "adhesive"
    )
}

fn is_inner_token(token: &str) -> bool {
    token == "inner"
        || token == "inr"
        || token
            .strip_prefix("in")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        || token
            .strip_prefix("inner")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn classify_layer(path: &str, function: &str) -> LayerKind {
    if plot::format(path) == Some("Excellon") {
        return LayerKind {
            role: LayerRole::Drill,
            side: LayerSide::Both,
        };
    }

    let mut role = None;
    let mut side = None;

    if !function.is_empty() {
        let mut parts = function.split(',').map(str::trim);
        if let Some(first) = parts.next() {
            role = match first.to_ascii_lowercase().as_str() {
                "copper" => Some(LayerRole::Copper),
                "soldermask" => Some(LayerRole::Soldermask),
                "legend" | "silkscreen" => Some(LayerRole::Legend),
                "paste" => Some(LayerRole::Paste),
                "profile" | "outline" => Some(LayerRole::Outline),
                "plated" | "nonplated" | "drill" | "drillmap" | "mixedplating" => {
                    Some(LayerRole::Drill)
                }
                _ => None,
            };
        }
        for token in function.split(',').map(|s| s.trim().to_ascii_lowercase()) {
            match token.as_str() {
                "top" => side = Some(LayerSide::Top),
                "bot" | "bottom" => side = Some(LayerSide::Bottom),
                "inr" | "inner" => side = Some(LayerSide::Inner),
                _ => {}
            }
        }
    }

    if matches!(role, Some(LayerRole::Drill | LayerRole::Outline)) {
        return LayerKind {
            role: role.unwrap_or(LayerRole::Other),
            side: LayerSide::Both,
        };
    }

    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let (stem, ext) = name
        .rsplit_once('.')
        .map_or((name.as_str(), ""), |(s, e)| (s, e));

    let (ext_role, ext_side) = match ext {
        "drl" | "xln" | "exc" => (Some(LayerRole::Drill), Some(LayerSide::Both)),
        "gtl" => (Some(LayerRole::Copper), Some(LayerSide::Top)),
        "gbl" => (Some(LayerRole::Copper), Some(LayerSide::Bottom)),
        "gts" => (Some(LayerRole::Soldermask), Some(LayerSide::Top)),
        "gbs" => (Some(LayerRole::Soldermask), Some(LayerSide::Bottom)),
        "gto" => (Some(LayerRole::Legend), Some(LayerSide::Top)),
        "gbo" => (Some(LayerRole::Legend), Some(LayerSide::Bottom)),
        "gtp" => (Some(LayerRole::Paste), Some(LayerSide::Top)),
        "gbp" => (Some(LayerRole::Paste), Some(LayerSide::Bottom)),
        "gko" | "gml" | "gm1" => (Some(LayerRole::Outline), Some(LayerSide::Both)),
        _ if widgets::is_numbered_gerber_ext(ext) => {
            (Some(LayerRole::Copper), Some(LayerSide::Inner))
        }
        _ => (None, None),
    };
    role = role.or(ext_role);
    side = side.or(ext_side);

    let tokens: Vec<&str> = stem
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();

    if role.is_none() {
        let has_tok = |list: &[&str]| tokens.iter().any(|t| list.contains(t));
        role = if has_tok(&["drl", "drill", "pth", "npth", "ncdrill", "excellon"])
            || stem.contains("drill")
            || stem.contains("npth")
            || (stem.contains("pth") && !stem.contains("depth"))
        {
            Some(LayerRole::Drill)
        } else if has_tok(&[
            "edge",
            "cuts",
            "edgecuts",
            "outline",
            "profile",
            "keepout",
            "border",
            "milling",
            "cutout",
            "mech",
            "mechanical",
            "gm1",
            "gko",
            "gml",
        ]) || stem.contains("edgecuts")
            || stem.contains("outline")
            || stem.contains("profile")
            || stem.contains("keepout")
        {
            Some(LayerRole::Outline)
        } else if has_tok(&[
            "paste",
            "solderpaste",
            "tcream",
            "bcream",
            "gtp",
            "gbp",
            "crc",
            "crs",
        ]) || stem.contains("paste")
            || stem.contains("cream")
        {
            Some(LayerRole::Paste)
        } else if has_tok(&[
            "mask",
            "soldermask",
            "tstop",
            "bstop",
            "tsm",
            "bsm",
            "gts",
            "gbs",
            "stc",
            "sts",
        ]) || stem.contains("mask")
            || stem.contains("tstop")
            || stem.contains("bstop")
        {
            Some(LayerRole::Soldermask)
        } else if has_tok(&[
            "silk",
            "silks",
            "silkscreen",
            "legend",
            "overlay",
            "tplace",
            "bplace",
            "gto",
            "gbo",
            "plc",
            "pls",
        ]) || stem.contains("silk")
            || stem.contains("legend")
            || stem.contains("overlay")
        {
            Some(LayerRole::Legend)
        } else if has_tok(&[
            "cu",
            "copper",
            "gtl",
            "gbl",
            "cmp",
            "sol",
            "toplayer",
            "bottomlayer",
            "botlayer",
            "signal",
            "gnd",
            "pwr",
            "plane",
        ]) || stem.contains("copper")
        {
            Some(LayerRole::Copper)
        } else {
            None
        };
    }

    if matches!(role, Some(LayerRole::Drill | LayerRole::Outline)) {
        return LayerKind {
            role: role.unwrap_or(LayerRole::Other),
            side: LayerSide::Both,
        };
    }

    if side.is_none() {
        for pair in tokens.windows(2) {
            if is_layer_keyword(pair[1]) {
                match pair[0] {
                    "f" | "front" => {
                        side = Some(LayerSide::Top);
                        break;
                    }
                    "b" | "back" => {
                        side = Some(LayerSide::Bottom);
                        break;
                    }
                    t if is_inner_token(t) => {
                        side = Some(LayerSide::Inner);
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    if side.is_none() {
        let has_tok = |list: &[&str]| tokens.iter().any(|t| list.contains(t));
        side = if has_tok(&[
            "top",
            "front",
            "toplayer",
            "topcopper",
            "topmask",
            "topsilk",
            "topsilkscreen",
            "toppaste",
            "topoverlay",
            "tstop",
            "tcream",
            "tplace",
            "tsm",
            "gtl",
            "gts",
            "gto",
            "gtp",
        ]) {
            Some(LayerSide::Top)
        } else if has_tok(&[
            "bot",
            "bottom",
            "back",
            "bottomlayer",
            "botlayer",
            "bottomcopper",
            "botcopper",
            "bottommask",
            "botmask",
            "bottomsilk",
            "botsilk",
            "bottomsilkscreen",
            "bottompaste",
            "botpaste",
            "bottomoverlay",
            "bstop",
            "bcream",
            "bplace",
            "bsm",
            "gbl",
            "gbs",
            "gbo",
            "gbp",
        ]) {
            Some(LayerSide::Bottom)
        } else if tokens.iter().any(|t| is_inner_token(t)) {
            Some(LayerSide::Inner)
        } else if stem.contains("bottom") || stem.contains("bstop") || stem.contains("bcream") {
            Some(LayerSide::Bottom)
        } else if stem.contains("front") || stem.contains("tstop") || stem.contains("tcream") {
            Some(LayerSide::Top)
        } else if stem.contains("back") {
            Some(LayerSide::Bottom)
        } else if stem.contains("top") && !stem.contains("stop") {
            Some(LayerSide::Top)
        } else {
            None
        };
    }

    LayerKind {
        role: role.unwrap_or(LayerRole::Other),
        side: side.unwrap_or(LayerSide::Both),
    }
}

fn layer_style(kind: LayerKind, index: usize) -> (u8, Color32) {
    const INNER_PALETTE: [[u8; 3]; 4] = [
        [224, 188, 92],
        [118, 206, 166],
        [136, 172, 238],
        [232, 138, 174],
    ];
    const OTHER_PALETTE: [[u8; 3]; 6] = [
        [242, 164, 99],
        [76, 209, 201],
        [178, 148, 239],
        [238, 201, 98],
        [122, 190, 117],
        [112, 170, 235],
    ];
    let (order, [r, g, b]) = match (kind.role, kind.side) {
        (LayerRole::Drill, _) => (6, [250, 251, 249]),
        (LayerRole::Outline, _) => (5, [202, 218, 234]),
        (LayerRole::Legend, LayerSide::Top) => (4, [246, 214, 106]),
        (LayerRole::Legend, LayerSide::Bottom) => (4, [208, 224, 138]),
        (LayerRole::Legend, _) => (4, [242, 205, 105]),
        (LayerRole::Paste, LayerSide::Top) => (3, [238, 122, 144]),
        (LayerRole::Paste, LayerSide::Bottom) => (3, [126, 176, 238]),
        (LayerRole::Paste, _) => (3, [218, 152, 184]),
        (LayerRole::Copper, LayerSide::Top) => (2, [245, 148, 96]),
        (LayerRole::Copper, LayerSide::Bottom) => (2, [84, 198, 224]),
        (LayerRole::Copper, LayerSide::Inner) => (1, INNER_PALETTE[index % INNER_PALETTE.len()]),
        (LayerRole::Copper, LayerSide::Both) => (2, [245, 148, 96]),
        (LayerRole::Soldermask, LayerSide::Top) => (0, [126, 204, 122]),
        (LayerRole::Soldermask, LayerSide::Bottom) => (0, [178, 146, 228]),
        (LayerRole::Soldermask, _) => (0, [139, 204, 119]),
        (LayerRole::Other, _) => (1, OTHER_PALETTE[index % OTHER_PALETTE.len()]),
    };
    (order, Color32::from_rgb(r, g, b))
}

fn layer_short_role(kind: LayerKind) -> &'static str {
    match (kind.role, kind.side) {
        (LayerRole::Drill, _) => "Drill",
        (LayerRole::Outline, _) => "Outline",
        (LayerRole::Copper, LayerSide::Top) => "Top Copper",
        (LayerRole::Copper, LayerSide::Bottom) => "Bottom Copper",
        (LayerRole::Copper, LayerSide::Inner) => "Inner Copper",
        (LayerRole::Copper, LayerSide::Both) => "Copper",
        (LayerRole::Soldermask, LayerSide::Top) => "Top Mask",
        (LayerRole::Soldermask, LayerSide::Bottom) => "Bottom Mask",
        (LayerRole::Soldermask, _) => "Soldermask",
        (LayerRole::Legend, LayerSide::Top) => "Top Silk",
        (LayerRole::Legend, LayerSide::Bottom) => "Bottom Silk",
        (LayerRole::Legend, _) => "Silkscreen",
        (LayerRole::Paste, LayerSide::Top) => "Top Paste",
        (LayerRole::Paste, LayerSide::Bottom) => "Bottom Paste",
        (LayerRole::Paste, _) => "Paste",
        (LayerRole::Other, LayerSide::Top) => "Top Layer",
        (LayerRole::Other, LayerSide::Bottom) => "Bottom Layer",
        (LayerRole::Other, LayerSide::Inner) => "Inner Layer",
        (LayerRole::Other, LayerSide::Both) => "CAM Layer",
    }
}

fn preset_matches(kind: LayerKind, preset: LayerPreset) -> bool {
    match preset {
        LayerPreset::All => true,
        LayerPreset::TopSide => {
            kind.side == LayerSide::Top || kind.role == LayerRole::Outline
        }
        LayerPreset::BottomSide => {
            kind.side == LayerSide::Bottom || kind.role == LayerRole::Outline
        }
        LayerPreset::DrillOutline => {
            matches!(kind.role, LayerRole::Drill | LayerRole::Outline)
        }
    }
}

fn folder_of(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(dir, _)| dir)
}

fn smart_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn extent([[l, b], [r, t]]: Bounds) -> String {
    format!("X {l:.6} to {r:.6}; Y {b:.6} to {t:.6} mm")
}

fn layer_description(info: &Info, kind: LayerKind) -> String {
    let role = if info.function.is_empty() {
        layer_short_role(kind)
    } else {
        info.function.as_str()
    };
    if info.polarity == "Negative" {
        format!("{role} · negative film")
    } else {
        role.into()
    }
}

fn round_drills(info: &Info) -> String {
    info.round_hits
        .iter()
        .map(|(diam, n)| format!("{n} × Ø{diam} mm"))
        .collect::<Vec<_>>()
        .join("; ")
}

struct OverlayLayer {
    info: Info,
    hash: String,
    texture: egui::TextureHandle,
    kind: LayerKind,
    color: Color32,
    visible: bool,
}

struct Overlay {
    renderer: String,
    bounds: Bounds,
    layers: Vec<OverlayLayer>,
    zoom: f32,
    pan: egui::Vec2,
}

impl Overlay {
    fn new(ctx: &egui::Context, p: Plot) -> Self {
        let mut layers: Vec<_> = p
            .layers
            .into_iter()
            .enumerate()
            .map(|(i, (info, hash, image))| {
                let kind = classify_layer(&info.path, &info.function);
                let (order, color) = layer_style(kind, i);
                let texture =
                    ctx.load_texture(format!("cam-{hash}"), image, egui::TextureOptions::LINEAR);
                (
                    order,
                    OverlayLayer {
                        info,
                        hash,
                        texture,
                        kind,
                        color,
                        visible: true,
                    },
                )
            })
            .collect();
        layers.sort_by_key(|(order, _)| *order); // paint order, not a physical stackup
        Self {
            renderer: p.renderer,
            bounds: p.bounds,
            layers: layers.into_iter().map(|(_, l)| l).collect(),
            zoom: 1.0_f32,
            pan: egui::Vec2::ZERO,
        }
    }

    fn visible_count(&self) -> usize {
        self.layers.iter().filter(|l| l.visible).count()
    }

    /// Union bounds of any parsed board-outline (`Edge.Cuts` / profile / `.gko` / `.gm1`) layers.
    fn outline_bounds(&self) -> Option<Bounds> {
        let mut out: Option<Bounds> = None;
        for l in &self.layers {
            if l.kind.role != LayerRole::Outline {
                continue;
            }
            let Some([[lx0, ly0], [lx1, ly1]]) = l.info.bounds else {
                continue;
            };
            let (lw, lh) = (lx1 - lx0, ly1 - ly0);
            if !(lw.is_finite() && lh.is_finite() && lw > 0.0_f64 && lh > 0.0_f64) {
                continue;
            }
            out = Some(match out {
                None => [[lx0, ly0], [lx1, ly1]],
                Some([[ax0, ay0], [ax1, ay1]]) => [
                    [ax0.min(lx0), ay0.min(ly0)],
                    [ax1.max(lx1), ay1.max(ly1)],
                ],
            });
        }
        out
    }

    fn details(&self, archive: &Archive) -> String {
        let src = &archive.source;
        let bounds_summary = if let Some(ob) = self.outline_bounds() {
            format!(
                "Board outline bounds (including stroke widths): {}\nPlotted extent (all selected layers, including stroke widths): {}",
                extent(ob),
                extent(self.bounds),
            )
        } else {
            format!(
                "Plotted extent (including stroke widths; no board-outline layer): {}",
                extent(self.bounds),
            )
        };
        let mut out = format!(
            "CAM overlay · {}\nIssued by {}: {}\n{}\n{} · {}\nZIP SHA-256: {}\n{bounds_summary}\nSelected layers in paint order; bottom files are not mirrored.\n",
            self.renderer,
            src.at_issue.issuer,
            src.title,
            src.edition,
            src.path,
            src.file,
            src.sha256,
        );
        for l in &self.layers {
            let _ = writeln!(
                out,
                "{}  {}  {}",
                if l.visible { "shown" } else { "hidden" },
                l.hash,
                l.info.path
            );
            let _ = writeln!(
                out,
                "  {} · {} · {}",
                layer_description(&l.info, l.kind),
                counted(l.info.objects as u64, "object", "objects"),
                l.info.bounds.map_or_else(|| "empty".into(), extent)
            );
            if !l.info.round_hits.is_empty() {
                let _ = writeln!(out, "  Round drill hits: {}", round_drills(&l.info));
            }
            for note in &l.info.warnings {
                let _ = writeln!(out, "  Parser: {note}");
            }
        }
        let selected: BTreeSet<_> = self.layers.iter().map(|l| &l.info.path).collect();
        for path in &archive.paths {
            if !selected.contains(path) {
                let _ = writeln!(out, "not plotted  {path}");
            }
        }
        out + "Only recognized, selected Gerber/Excellon files are plotted for local artwork inspection."
    }

    fn fit(&mut self) {
        self.zoom = 1.0_f32;
        self.pan = egui::Vec2::ZERO;
    }

    fn zoom_by_at(&mut self, by: f32, anchor: egui::Vec2) {
        let next = (self.zoom * by).clamp(1.0_f32, 24.0_f32);
        let ratio = next / self.zoom.max(1e-4_f32);
        self.pan = anchor * (1.0_f32 - ratio) + self.pan * ratio;
        self.zoom = next;
        if self.zoom <= 1.001_f32 {
            self.zoom = 1.0_f32;
            self.pan = egui::Vec2::ZERO;
        }
    }

    fn zoom_by(&mut self, by: f32) {
        self.zoom_by_at(by, egui::Vec2::ZERO);
    }

    fn canvas(&mut self, ui: &mut Ui, h: f32) {
        let p = theme::palette(ui);
        let [[x0, y0], [x1, y1]] = self.bounds;
        let (w, ht) = (x1 - x0, y1 - y0);
        let (rect, resp) = ui.allocate_exact_size(
            egui::vec2(ui.available_width().max(1.0_f32), h),
            egui::Sense::click_and_drag(),
        );
        if resp.dragged() {
            self.pan += resp.drag_delta();
        }
        if resp.hovered() {
            let zoom_delta = ui.input(|i| i.zoom_delta());
            if zoom_delta.is_finite() && (zoom_delta - 1.0_f32).abs() > 1e-3_f32 {
                let anchor = resp
                    .hover_pos()
                    .map_or(egui::Vec2::ZERO, |pos| pos - rect.center());
                self.zoom_by_at(zoom_delta, anchor);
            }
        }
        if resp.double_clicked() {
            self.fit();
        }
        let size = rect.shrink(12.0_f32).size();
        let scale = (f64::from(size.x) / w)
            .min(f64::from(size.y) / ht)
            .max(0.0_f64)
            * f64::from(self.zoom);
        let dest = egui::Rect::from_center_size(
            rect.center() + self.pan,
            egui::vec2((w * scale) as f32, (ht * scale) as f32),
        );
        let paint = ui.painter_at(rect);
        let radius = egui::CornerRadius::same(6);
        paint.rect_filled(rect, radius, Color32::from_rgb(16, 25, 31));
        let uv = egui::Rect::from_min_max(
            egui::pos2(0.0_f32, 0.0_f32),
            egui::pos2(1.0_f32, 1.0_f32),
        );
        for l in self.layers.iter().filter(|l| l.visible) {
            let alpha = match l.kind.role {
                LayerRole::Drill | LayerRole::Outline => 0.95_f32,
                LayerRole::Soldermask => 0.78_f32,
                _ => 0.88_f32,
            };
            paint.image(l.texture.id(), dest, uv, l.color.gamma_multiply(alpha));
        }
        let visible = self.visible_count();
        let total = self.layers.len();
        if visible == 0 {
            paint.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "No layers active",
                FontId::proportional(15.0_f32),
                Color32::from_rgb(190, 200, 208),
            );
        }

        // Precision CAD HUD overlays on the dark optical canvas:
        // 1) Top-right honest extent datum badge (Outline when Edge.Cuts present, else Plotted extent)
        // 2) Bottom-left live metric Scale Bar (mm) computed from exact px/mm
        // 3) Bottom-right Active Layer Color Swatch Key Strip
        let outline_dims = self
            .outline_bounds()
            .map(|[[ox0, oy0], [ox1, oy1]]| (ox1 - ox0, oy1 - oy0));
        let hud_opaque = Color32::from_rgb(12, 19, 24);
        let hud_bg = Color32::from_rgba_unmultiplied(12, 19, 24, 218);
        let hud_border = Color32::from_rgba_unmultiplied(116, 174, 192, 114);
        let hud_ice = p.ink_on(Color32::from_rgb(226, 241, 236), hud_opaque);
        let hud_muted = p.ink_on(Color32::from_rgb(168, 196, 206), hud_opaque);
        let hud_inset = 10.0_f32;

        let hud_extent = if let Some((ow, oh)) = outline_dims {
            Some(format!("Outline {ow:.2} × {oh:.2} mm"))
        } else if w.is_finite() && ht.is_finite() && w > 0.0_f64 && ht > 0.0_f64 {
            Some(format!("Extent {w:.2} × {ht:.2} mm"))
        } else {
            None
        };
        if let Some(dim_text) = hud_extent {
            if rect.width() > 240.0_f32 {
                let count_text = format!(" · {visible}/{total}");
                let dim_galley = paint.layout_no_wrap(dim_text, FontId::monospace(10.5_f32), hud_ice);
                let cnt_galley = paint.layout_no_wrap(count_text, FontId::monospace(10.0_f32), hud_muted);
                let icon_w = 12.0_f32;
                let pad_x = 8.0_f32;
                let pad_y = 4.0_f32;
                let content_w = icon_w + 5.0_f32 + dim_galley.size().x + cnt_galley.size().x;
                let content_h = dim_galley.size().y.max(cnt_galley.size().y).max(12.0_f32);
                let badge_size = egui::vec2(content_w + pad_x * 2.0_f32, content_h + pad_y * 2.0_f32);
                if badge_size.x + hud_inset * 2.0_f32 < rect.width() {
                    let badge_min = egui::pos2(
                        rect.right() - hud_inset - badge_size.x,
                        rect.top() + hud_inset,
                    );
                    let badge_rect = egui::Rect::from_min_size(badge_min, badge_size);
                    paint.rect(
                        badge_rect,
                        egui::CornerRadius::same(5),
                        hud_bg,
                        Stroke::new(0.85_f32, hud_border),
                        egui::StrokeKind::Inside,
                    );
                    // Caliper datum L-bracket icon
                    let ic = egui::Rect::from_center_size(
                        egui::pos2(badge_rect.left() + pad_x + icon_w * 0.5_f32, badge_rect.center().y),
                        egui::vec2(9.0_f32, 9.0_f32),
                    );
                    let datum_col = Color32::from_rgb(138, 214, 192);
                    paint.line_segment([ic.left_top(), ic.left_bottom()], Stroke::new(1.3_f32, datum_col));
                    paint.line_segment([ic.left_bottom(), ic.right_bottom()], Stroke::new(1.3_f32, datum_col));
                    paint.circle_filled(ic.right_top() + egui::vec2(-1.5_f32, 1.5_f32), 1.4_f32, TOP_COPPER_HUE);
                    let tx = badge_rect.left() + pad_x + icon_w + 5.0_f32;
                    let dim_w = dim_galley.size().x;
                    paint.galley(
                        egui::pos2(tx, badge_rect.center().y - dim_galley.size().y * 0.5_f32),
                        dim_galley,
                        hud_ice,
                    );
                    paint.galley(
                        egui::pos2(tx + dim_w, badge_rect.center().y - cnt_galley.size().y * 0.5_f32),
                        cnt_galley,
                        hud_muted,
                    );
                }
            }
        }

        let mut scale_bar_right = rect.left() + hud_inset;
        if let Some((step_mm, bar_px)) = nice_scale_bar_mm(scale) {
            let label = format_scale_mm(step_mm);
            let zero_g = paint.layout_no_wrap("0".to_owned(), FontId::monospace(9.5_f32), hud_muted);
            let lbl_g = paint.layout_no_wrap(label, FontId::monospace(10.0_f32), hud_ice);
            let pad_x = 9.0_f32;
            let pad_y = 5.0_f32;
            let inner_w = bar_px.max(zero_g.size().x + lbl_g.size().x + 12.0_f32);
            let box_w = inner_w + pad_x * 2.0_f32;
            let box_h = lbl_g.size().y + 11.0_f32 + pad_y * 2.0_f32;
            if box_w + hud_inset * 2.0_f32 < rect.width() && box_h + hud_inset * 2.0_f32 < rect.height() {
                let sb_rect = egui::Rect::from_min_size(
                    egui::pos2(rect.left() + hud_inset, rect.bottom() - hud_inset - box_h),
                    egui::vec2(box_w, box_h),
                );
                paint.rect(
                    sb_rect,
                    egui::CornerRadius::same(5),
                    hud_bg,
                    Stroke::new(0.85_f32, hud_border),
                    egui::StrokeKind::Inside,
                );
                let x0_bar = sb_rect.left() + pad_x;
                let x1_bar = x0_bar + bar_px;
                let x_mid = (x0_bar + x1_bar) * 0.5_f32;
                let lbl_y = sb_rect.top() + pad_y;
                paint.galley(egui::pos2(x0_bar, lbl_y), zero_g, hud_muted);
                paint.galley(
                    egui::pos2((x1_bar - lbl_g.size().x).max(x0_bar + 12.0_f32), lbl_y),
                    lbl_g,
                    hud_ice,
                );
                let bar_top = sb_rect.bottom() - pad_y - 4.5_f32;
                let bar_bot = sb_rect.bottom() - pad_y - 1.5_f32;
                let left_half = egui::Rect::from_min_max(
                    egui::pos2(x0_bar, bar_top),
                    egui::pos2(x_mid, bar_bot),
                );
                let right_half = egui::Rect::from_min_max(
                    egui::pos2(x_mid, bar_top),
                    egui::pos2(x1_bar, bar_bot),
                );
                paint.rect_filled(left_half, egui::CornerRadius::ZERO, Color32::from_rgb(142, 212, 190));
                paint.rect_filled(right_half, egui::CornerRadius::ZERO, Color32::from_rgb(54, 84, 94));
                paint.rect_stroke(
                    egui::Rect::from_min_max(egui::pos2(x0_bar, bar_top), egui::pos2(x1_bar, bar_bot)),
                    egui::CornerRadius::ZERO,
                    Stroke::new(0.8_f32, hud_ice),
                    egui::StrokeKind::Outside,
                );
                let tick_stroke = Stroke::new(1.1_f32, hud_ice);
                paint.line_segment(
                    [egui::pos2(x0_bar, bar_top - 3.0_f32), egui::pos2(x0_bar, bar_bot + 1.5_f32)],
                    tick_stroke,
                );
                paint.line_segment(
                    [egui::pos2(x_mid, bar_top - 1.5_f32), egui::pos2(x_mid, bar_bot + 0.5_f32)],
                    Stroke::new(0.9_f32, hud_muted),
                );
                paint.line_segment(
                    [egui::pos2(x1_bar, bar_top - 3.0_f32), egui::pos2(x1_bar, bar_bot + 1.5_f32)],
                    tick_stroke,
                );
                scale_bar_right = sb_rect.right();
            }
        }

        // Bottom-right Active Layer Swatch Key Strip (shows real visible layers without crowding scale bar)
        let avail_key_w = rect.right() - hud_inset - scale_bar_right - 14.0_f32;
        if visible > 0 && avail_key_w >= 110.0_f32 {
            let visible_layers: Vec<&OverlayLayer> =
                self.layers.iter().rev().filter(|l| l.visible).collect();
            let sw = 10.0_f32;
            let sw_gap = 4.0_f32;
            let item_gap = 8.0_f32;
            let pad_x = 8.0_f32;
            let pad_y = 5.0_f32;
            let mut entries: Vec<(&OverlayLayer, std::sync::Arc<egui::Galley>, f32)> =
                Vec::with_capacity(visible_layers.len());
            let mut used_w = pad_x * 2.0_f32;
            let mut hidden_extra = 0usize;
            for (idx, layer) in visible_layers.iter().enumerate() {
                let code = layer_swatch_code(layer.kind);
                let g = paint.layout_no_wrap(code.to_owned(), FontId::monospace(9.5_f32), hud_ice);
                let entry_w = sw + sw_gap + g.size().x;
                let extra_gap = if entries.is_empty() { 0.0_f32 } else { item_gap };
                let remaining = visible_layers.len().saturating_sub(idx + 1);
                let overflow_reserve = if remaining > 0 { 26.0_f32 } else { 0.0_f32 };
                if used_w + extra_gap + entry_w + overflow_reserve > avail_key_w {
                    hidden_extra = visible_layers.len() - idx;
                    break;
                }
                used_w += extra_gap + entry_w;
                entries.push((layer, g, entry_w));
            }
            let overflow_galley = (hidden_extra > 0).then(|| {
                paint.layout_no_wrap(
                    format!("+{hidden_extra}"),
                    FontId::monospace(9.5_f32),
                    hud_muted,
                )
            });
            if let Some(ref og) = overflow_galley {
                used_w += if entries.is_empty() { 0.0_f32 } else { item_gap } + og.size().x;
            }
            if !entries.is_empty() {
                let key_h = 12.0_f32 + pad_y * 2.0_f32;
                let key_rect = egui::Rect::from_min_size(
                    egui::pos2(rect.right() - hud_inset - used_w, rect.bottom() - hud_inset - key_h),
                    egui::vec2(used_w, key_h),
                );
                paint.rect(
                    key_rect,
                    egui::CornerRadius::same(5),
                    hud_bg,
                    Stroke::new(0.85_f32, hud_border),
                    egui::StrokeKind::Inside,
                );
                let mut x = key_rect.left() + pad_x;
                let cy = key_rect.center().y;
                for (layer, g, entry_w) in entries {
                    let sw_rect = egui::Rect::from_center_size(
                        egui::pos2(x + sw * 0.5_f32, cy),
                        egui::vec2(sw, sw),
                    );
                    paint_layer_swatch_glyph(
                        &paint,
                        sw_rect,
                        layer.color,
                        layer.kind,
                        layer.info.polarity == "Negative",
                        true,
                        true,
                    );
                    paint.galley(
                        egui::pos2(x + sw + sw_gap, cy - g.size().y * 0.5_f32),
                        g,
                        hud_ice,
                    );
                    x += entry_w + item_gap;
                }
                if let Some(og) = overflow_galley {
                    paint.galley(egui::pos2(x, cy - og.size().y * 0.5_f32), og, hud_muted);
                }
            }
        }
        let hover = resp
            .hover_pos()
            .filter(|pos| scale.is_finite() && scale > 0.0_f64 && rect.contains(*pos) && dest.contains(*pos));
        if resp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if hover.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }
        let cursor = hover.map(|pos| {
            let x = x0 + f64::from(pos.x - dest.left()) / scale;
            let y = y1 - f64::from(pos.y - dest.top()) / scale;
            format!("X {x:.2}  Y {y:.2} mm")
        });
        if let (Some(pos), Some(coord)) = (hover, cursor.as_deref()) {
            let under = Stroke::new(
                1.8_f32,
                Color32::from_rgba_unmultiplied(8, 13, 17, 170),
            );
            let guide = Stroke::new(
                0.85_f32,
                Color32::from_rgba_unmultiplied(156, 226, 202, 138),
            );
            paint.line_segment(
                [egui::pos2(rect.left(), pos.y), egui::pos2(rect.right(), pos.y)],
                under,
            );
            paint.line_segment(
                [egui::pos2(pos.x, rect.top()), egui::pos2(pos.x, rect.bottom())],
                under,
            );
            paint.line_segment(
                [egui::pos2(rect.left(), pos.y), egui::pos2(rect.right(), pos.y)],
                guide,
            );
            paint.line_segment(
                [egui::pos2(pos.x, rect.top()), egui::pos2(pos.x, rect.bottom())],
                guide,
            );
            let pill_opaque = Color32::from_rgb(15, 22, 20);
            let pill_text = p.ink_on(Color32::from_rgb(232, 245, 239), pill_opaque);
            let galley = egui::WidgetText::from(
                RichText::new(coord)
                    .monospace()
                    .size(11.5_f32)
                    .color(pill_text),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Monospace,
            );
            let pad = egui::vec2(8.0_f32, 4.0_f32);
            let pill_size = galley.size() + pad * 2.0_f32;
            let inset = 8.0_f32;
            let offset_x = 14.0_f32;
            let offset_up = 22.0_f32;
            let offset_down = 18.0_f32;
            let mut pill_min = egui::pos2(pos.x + offset_x, pos.y - offset_up - pill_size.y);
            if pill_min.x + pill_size.x > rect.right() - inset {
                pill_min.x = pos.x - offset_x - pill_size.x;
            }
            if pill_min.y < rect.top() + inset {
                pill_min.y = pos.y + offset_down;
            }
            let min_x = rect.left() + inset;
            let max_x = (rect.right() - inset - pill_size.x).max(min_x);
            let min_y = rect.top() + inset;
            let max_y = (rect.bottom() - inset - pill_size.y).max(min_y);
            pill_min.x = pill_min.x.clamp(min_x, max_x);
            pill_min.y = pill_min.y.clamp(min_y, max_y);
            let pill_rect = egui::Rect::from_min_size(pill_min, pill_size);
            paint.rect(
                pill_rect,
                egui::CornerRadius::same(5),
                Color32::from_rgba_unmultiplied(15, 22, 20, 232),
                Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(92, 178, 152, 165),
                ),
                egui::StrokeKind::Inside,
            );
            paint.galley(pill_min + pad, galley, pill_text);
        }
        paint.rect_stroke(
            rect,
            radius,
            Stroke::new(
                1.0_f32,
                if ui.visuals().dark_mode {
                    Color32::from_rgb(54, 72, 78)
                } else {
                    Color32::from_rgb(44, 58, 66)
                },
            ),
            egui::StrokeKind::Inside,
        );
        ui.add_space(4.0_f32);
        ui.horizontal_wrapped(|ui| {
            let fit_tip = if outline_dims.is_some() {
                "Fit board outline and plotted layers to viewport"
            } else {
                "Fit plotted extent to viewport"
            };
            if ui
                .small_button("Fit")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(fit_tip)
                .clicked()
            {
                self.fit();
            }
            if ui
                .small_button("−")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Zoom out")
                .clicked()
            {
                self.zoom_by(1.0_f32 / 1.5_f32);
            }
            if ui
                .small_button("+")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Zoom in")
                .clicked()
            {
                self.zoom_by(1.5_f32);
            }
            cam_pill(ui, &format!("{:.1}×", self.zoom), theme::BLUE, true);
            let (coord_text, coord_col) = match cursor {
                Some(coord) => (coord, p.text),
                None => (
                    "Drag to pan · Ctrl+scroll to zoom · double-click to fit".into(),
                    p.muted_subtle(),
                ),
            };
            ui.label(
                RichText::new(coord_text)
                    .monospace()
                    .size(12.0_f32)
                    .color(coord_col),
            );
        });
        let caption = if let Some((ow, oh)) = outline_dims {
            if (ow - w).abs() > 0.05_f64 || (oh - ht).abs() > 0.05_f64 {
                format!(
                    "Plotted extent {w:.3} × {ht:.3} mm (incl. stroke widths) · {} · File coordinates (X right, Y up); local artwork only.",
                    self.renderer
                )
            } else {
                format!(
                    "{} · Dimensions include stroke widths · File coordinates (X right, Y up); local artwork only.",
                    self.renderer
                )
            }
        } else {
            format!(
                "{} · No board-outline layer plotted · Dimensions include stroke widths; file coordinates (X right, Y up).",
                self.renderer
            )
        };
        ui.add(
            egui::Label::new(
                RichText::new(caption)
                    .size(11.5_f32)
                    .color(p.muted_subtle()),
            )
            .wrap(),
        );
    }

    fn controls(&mut self, ui: &mut Ui, list_max_height: f32) {
        let p = theme::palette(ui);
        let total = self.layers.len();
        let visible = self.visible_count();
        let kinds: Vec<LayerKind> = self.layers.iter().map(|l| l.kind).collect();
        let states: Vec<bool> = self.layers.iter().map(|l| l.visible).collect();
        let single_folder = self
            .layers
            .windows(2)
            .all(|w| folder_of(&w[0].info.path) == folder_of(&w[1].info.path));

        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(0.75_f32, p.hairline))
            .corner_radius(7)
            .inner_margin(8)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(design::semibold("Layers", 13.5_f32).color(p.text));
                    active_layers_badge(ui, visible, total);
                });
                ui.add_space(3.0_f32);
                if let Some(action) = preset_chips_bar(ui, &kinds, &states, "None") {
                    match action {
                        Some(preset) => {
                            for l in &mut self.layers {
                                l.visible = preset_matches(l.kind, preset);
                            }
                        }
                        None => {
                            for l in &mut self.layers {
                                l.visible = false;
                            }
                        }
                    }
                }
                ui.add_space(4.0_f32);
                design::divider_h(ui);
                ui.add_space(4.0_f32);
                egui::ScrollArea::vertical()
                    .id_salt("cam-legend")
                    .max_height(list_max_height.max(160.0_f32))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 3.0_f32;
                        for l in self.layers.iter_mut().rev() {
                            let desc = layer_description(&l.info, l.kind);
                            let short_name = smart_basename(&l.info.path);
                            let parent_dir = (!single_folder)
                                .then(|| folder_of(&l.info.path))
                                .flatten();
                            let hover = format!(
                                "{}\n{desc} · {}\n{}\nSHA-256: {}",
                                l.info.path,
                                counted(l.info.objects as u64, "object", "objects"),
                                l.info.bounds.map_or_else(|| "No geometry".into(), extent),
                                l.hash
                            );
                            let detail = if l.info.round_hits.is_empty() {
                                format!(
                                    "{desc} · {}",
                                    counted(l.info.objects as u64, "obj", "objs")
                                )
                            } else {
                                format!("Round hits: {}", round_drills(&l.info))
                            };
                            let detail_line = if let Some(dir) = parent_dir {
                                format!("{detail} · {dir}/")
                            } else {
                                detail
                            };
                            cam_drawer_layer_toggle(
                                ui,
                                &mut l.visible,
                                short_name,
                                &desc,
                                &detail_line,
                                l.color,
                                l.kind,
                                l.info.polarity == "Negative",
                                &hover,
                            );
                        }
                        ui.add_space(6.0_f32);
                    });
            });
    }

    fn show(&mut self, ui: &mut Ui, height: f32) {
        if ui.available_width() >= 735.0_f32 {
            let width = ui.available_width();
            let gap = 10.0_f32;
            let panel_w = (width * 0.30_f32).clamp(278.0_f32, 344.0_f32);
            let canvas_w = (width - gap - panel_w).max(320.0_f32);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.vertical(|ui| {
                    ui.set_width(canvas_w);
                    self.canvas(ui, height);
                });
                ui.vertical(|ui| {
                    ui.set_width(panel_w);
                    self.controls(ui, height - 26.0_f32);
                });
            });
        } else {
            self.canvas(ui, height);
            ui.add_space(6.0_f32);
            egui::CollapsingHeader::new(format!(
                "Layers · {}/{} active",
                self.visible_count(),
                self.layers.len()
            ))
            .default_open(true)
            .show(ui, |ui| self.controls(ui, 260.0_f32));
        }
        let notes = self
            .layers
            .iter()
            .map(|l| l.info.warnings.len())
            .sum::<usize>();
        if notes > 0 {
            let p = theme::palette(ui);
            ui.add_space(4.0_f32);
            egui::CollapsingHeader::new(format!("Parser notes · {notes}")).show(ui, |ui| {
                for l in &self.layers {
                    for note in &l.info.warnings {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("{}: {note}", l.info.path))
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted),
                            )
                            .wrap(),
                        );
                    }
                }
            });
        }
    }
}

enum Reply {
    Directory(Box<Archive>),
    Layers(Box<Plot>),
}
type Answer = Result<Reply, String>;

pub(super) struct Window {
    root: PathBuf,
    edition: String,
    file: String,
    name: String,
    archive: Option<Arc<Archive>>,
    chosen: Vec<bool>,
    pending: Option<mpsc::Receiver<Answer>>,
    cancel: Arc<PreviewCancellation>,
    overlay: Option<Overlay>,
    error: Option<String>,
}

impl Drop for Window {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Window {
    pub(super) fn new(ctx: &egui::Context, root: &Path, p: &Package, f: &File) -> Self {
        let mut w = Self {
            root: root.into(),
            edition: p.reference.clone(),
            file: f.reference.clone(),
            name: f.path.clone(),
            archive: None,
            chosen: Vec::new(),
            pending: None,
            cancel: Default::default(),
            overlay: None,
            error: None,
        };
        w.open_archive(ctx);
        w
    }

    fn run(
        &mut self,
        ctx: &egui::Context,
        work: impl FnOnce(&PreviewCancellation) -> ai_personas::neural::Result<Reply> + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        self.cancel.cancel();
        self.cancel = Arc::default();
        let cancel = self.cancel.clone();
        self.pending = Some(rx);
        self.error = None;
        self.overlay = None;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(work(&cancel).map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }

    fn open_archive(&mut self, ctx: &egui::Context) {
        let (root, edition, file) = (self.root.clone(), self.edition.clone(), self.file.clone());
        self.run(ctx, move |cancel| {
            Archive::open(&root, &edition, &file, cancel)
                .map(|archive| Reply::Directory(Box::new(archive)))
        });
    }

    fn plot(&mut self, ctx: &egui::Context) {
        let Some(a) = self.archive.clone() else {
            return;
        };
        let paths = a
            .paths
            .iter()
            .zip(&self.chosen)
            .filter(|(_, on)| **on)
            .map(|(p, _)| p.clone())
            .collect::<Vec<_>>();
        self.run(ctx, move |cancel| {
            a.plot(&paths, cancel).map(|plot| Reply::Layers(Box::new(plot)))
        });
    }

    fn receive(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.pending else { return };
        let answer = match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("The local CAM reader disconnected.".into())
            }
            Ok(a) => a,
        };
        self.pending = None;
        match answer {
            Ok(Reply::Directory(a)) => {
                // Several folders may be different board revisions. Ask rather
                // than silently mixing them; allow cross-folder selection.
                let one = !a.paths.is_empty()
                    && a.paths
                        .windows(2)
                        .all(|w| folder_of(&w[0]) == folder_of(&w[1]));
                self.chosen = vec![one; a.paths.len()];
                self.archive = Some(Arc::new(*a));
                if one {
                    self.plot(ctx);
                }
            }
            Ok(Reply::Layers(p)) => self.overlay = Some(Overlay::new(ctx, *p)),
            Err(e) => self.error = Some(e),
        }
    }

    fn picker(&mut self, ui: &mut Ui) {
        let Some(a) = self.archive.clone() else {
            if ui
                .button("Retry reading this issue")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                self.open_archive(ui.ctx());
            }
            return;
        };
        let p = theme::palette(ui);
        if a.paths.is_empty() {
            ui.add(
                egui::Label::new(
                    RichText::new("No regular files with recognized Gerber or Excellon extensions in this ZIP. Its original files remain available in the delivery.")
                        .size(theme::SMALL_TEXT)
                        .color(p.muted),
                )
                .wrap(),
            );
            return;
        }
        let kinds: Vec<LayerKind> = a.paths.iter().map(|path| classify_layer(path, "")).collect();
        let selected_n = self.chosen.iter().filter(|on| **on).count();
        ui.add(
            egui::Label::new(
                RichText::new("Select files for one board. Artwork and drills keep their original coordinates. Job files and nested archives are not plotted.")
                    .size(theme::SMALL_TEXT)
                    .color(p.muted),
            )
            .wrap(),
        );
        ui.add_space(5.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.label(design::semibold("Layers", 13.5_f32).color(p.text));
            active_layers_badge(ui, selected_n, a.paths.len());
        });
        ui.add_space(4.0_f32);
        if let Some(action) = preset_chips_bar(ui, &kinds, &self.chosen, "Clear") {
            match action {
                Some(preset) => {
                    for (on, kind) in self.chosen.iter_mut().zip(&kinds) {
                        *on = preset_matches(*kind, preset);
                    }
                }
                None => self.chosen.fill(false),
            }
        }
        ui.add_space(5.0_f32);
        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(0.75_f32, p.hairline))
            .corner_radius(6)
            .inner_margin(7)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::vertical()
                    .id_salt(("cam-layer-picker", &self.edition, &self.file))
                    .max_height(300.0_f32)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (i, ((path, on), kind)) in
                            a.paths.iter().zip(&mut self.chosen).zip(&kinds).enumerate()
                        {
                            let (_, swatch_color) = layer_style(*kind, i);
                            let role_label = layer_short_role(*kind);
                            cam_picker_layer_toggle(ui, on, path, role_label, swatch_color, *kind);
                            ui.add_space(3.0_f32);
                        }
                    });
            });
        ui.add_space(6.0_f32);
        let n = self.chosen.iter().filter(|on| **on).count();
        if ui
            .add_enabled_ui(n > 0, |ui| {
                theme::primary_btn(ui, &format!("Plot selected files · {n}"))
            })
            .inner
            .clicked()
        {
            self.plot(ui.ctx());
        }
    }

    fn header(
        &self,
        ui: &mut Ui,
        issuer: &str,
        owner_color: Color32,
        owner_sigil: Option<design::PersonaSigilSpec>,
        title: &str,
        open: &mut bool,
    ) -> HeaderActions {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let issuer_ink = p.ink(owner_color);
        let mut actions = HeaderActions::default();
        let wide_header = ui.available_width() >= 850.0_f32;

        let header_resp = egui::Frame::NONE
            .inner_margin(egui::Margin {
                left: 2,
                right: 2,
                top: 6,
                bottom: 7,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if wide_header {
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            if cam_close_button(ui) {
                                *open = false;
                            }
                            if self.overlay.is_some() {
                                if let Some(a) = &self.archive {
                                    let n = self.chosen.iter().filter(|on| **on).count();
                                    let total = a.paths.len();
                                    cam_pill(
                                        ui,
                                        &format!(
                                            "{}/{} plotted",
                                            number(n as u64),
                                            number(total as u64)
                                        ),
                                        if n == total { theme::GREEN } else { TEAL },
                                        true,
                                    );
                                }
                                actions.feedback = ui
                                    .small_button(format!("Feedback to {issuer}…"))
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(
                                        "Open an unsent message about this exact edition",
                                    )
                                    .clicked();
                                actions.copy_details = ui
                                    .small_button("Copy details")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Copy layer hashes, bounds, and view metadata")
                                    .clicked();
                                actions.choose = ui
                                    .small_button("Choose files…")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(
                                        "Select the layers for one board within this ZIP",
                                    )
                                    .clicked();
                            }
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    cam_pill(ui, "CAM OVERLAY", TOP_COPPER_HUE, true);
                                    cam_pill(ui, "Local inspection", TEAL, false);
                                    ui.add(
                                        egui::Label::new(
                                            design::mono_bold(self.name.as_str(), 12.5_f32)
                                                .color(p.text),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(format!("{}\n{}", self.name, self.file));
                                },
                            );
                        });
                    });
                } else {
                    // Below 850px: pin close button on Row 1 and wrap actions cleanly on Row 2.
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            if cam_close_button(ui) {
                                *open = false;
                            }
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    cam_pill(ui, "CAM OVERLAY", TOP_COPPER_HUE, true);
                                    ui.add(
                                        egui::Label::new(
                                            design::mono_bold(self.name.as_str(), 12.5_f32)
                                                .color(p.text),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(format!("{}\n{}", self.name, self.file));
                                },
                            );
                        });
                    });
                    if self.overlay.is_some() {
                        ui.add_space(4.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                            actions.choose = ui
                                .small_button("Choose files…")
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(
                                    "Select the layers for one board within this ZIP",
                                )
                                .clicked();
                            actions.copy_details = ui
                                .small_button("Copy details")
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Copy layer hashes, bounds, and view metadata")
                                .clicked();
                            actions.feedback = ui
                                .small_button(format!("Feedback to {issuer}…"))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(
                                    "Open an unsent message about this exact edition",
                                )
                                .clicked();
                            if let Some(a) = &self.archive {
                                let n = self.chosen.iter().filter(|on| **on).count();
                                let total = a.paths.len();
                                cam_pill(
                                    ui,
                                    &format!(
                                        "{}/{} plotted",
                                        number(n as u64),
                                        number(total as u64)
                                    ),
                                    if n == total { theme::GREEN } else { TEAL },
                                    true,
                                );
                            }
                        });
                    }
                }
                ui.add_space(3.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    if let Some(spec) = owner_sigil {
                        let (av, _) = ui.allocate_exact_size(
                            egui::vec2(18.0_f32, 18.0_f32),
                            egui::Sense::hover(),
                        );
                        design::persona_sigil(ui, av, issuer, owner_color, &spec);
                    }
                    ui.label(
                        RichText::new("Issued by")
                            .size(12.0_f32)
                            .color(p.muted_subtle()),
                    );
                    ui.label(design::semibold(issuer, 12.5_f32).color(issuer_ink));
                    ui.label(RichText::new("·").size(12.0_f32).color(p.muted_subtle()));
                    ui.add(
                        egui::Label::new(
                            RichText::new(document::excerpt(title, 120))
                                .size(12.5_f32)
                                .color(p.text),
                        )
                        .truncate(),
                    )
                    .on_hover_text(format!("{title}\n{}", self.edition));
                });
            })
            .response;

        // Subtle CAD copper-to-teal accent hairline along the top edge and calm hairline beneath.
        let hr = header_resp.rect;
        if hr.width() > 36.0_f32 {
            let mid_x = hr.left() + hr.width() * 0.42_f32;
            let y = hr.top() + 1.0_f32;
            let copper = p
                .ink(TOP_COPPER_HUE)
                .gamma_multiply(if dark { 0.80_f32 } else { 0.68_f32 });
            let teal = p
                .ink(TEAL)
                .gamma_multiply(if dark { 0.68_f32 } else { 0.58_f32 });
            ui.painter().line_segment(
                [egui::pos2(hr.left() + 2.0_f32, y), egui::pos2(mid_x, y)],
                Stroke::new(1.75_f32, copper),
            );
            ui.painter().line_segment(
                [egui::pos2(mid_x, y), egui::pos2(hr.right() - 2.0_f32, y)],
                Stroke::new(1.75_f32, teal),
            );
        }
        design::divider_h(ui);
        actions
    }

    fn content(&mut self, ui: &mut Ui, actions: HeaderActions, height: f32) -> bool {
        if self.pending.is_some() {
            let p = theme::palette(ui);
            ui.horizontal_wrapped(|ui| {
                design::inline_calm_spinner(ui, 14.0, p.accent);
                ui.label(if self.archive.is_some() {
                    "Plotting selected artwork and drills…"
                } else {
                    "Verifying issued ZIP…"
                });
                if ui.button("Cancel").clicked() {
                    self.cancel.cancel();
                    self.pending = None;
                }
            });
            return false;
        }
        if let Some(error) = &self.error {
            ui.add(
                egui::Label::new(RichText::new(error).color(ui.visuals().error_fg_color)).wrap(),
            );
        }
        let (Some(a), Some(overlay)) = (&self.archive, &mut self.overlay) else {
            self.picker(ui);
            return false;
        };
        if actions.copy_details {
            ui.ctx().copy_text(overlay.details(a));
        }
        if actions.choose {
            self.overlay = None;
        } else {
            overlay.show(ui, height);
        }
        actions.feedback
    }
}

#[derive(Default)]
struct HeaderActions {
    choose: bool,
    feedback: bool,
    copy_details: bool,
}

fn cam_close_button(ui: &mut Ui) -> bool {
    theme::icon_button(ui, Icon::Close, "Close CAM layer overlay (Esc)").clicked()
}

fn active_layers_badge(ui: &mut Ui, visible: usize, total: usize) {
    let p = theme::palette(ui);
    let color = if total > 0 && visible == total {
        theme::GREEN
    } else if visible > 0 {
        TEAL
    } else {
        p.muted
    };
    cam_pill(
        ui,
        &format!(
            "{}/{} active",
            number(visible as u64),
            counted(total as u64, "layer", "layers"),
        ),
        color,
        false,
    );
}

fn preset_chips_bar(
    ui: &mut Ui,
    kinds: &[LayerKind],
    states: &[bool],
    clear_label: &str,
) -> Option<Option<LayerPreset>> {
    let total = kinds.len();
    let visible = states.iter().filter(|on| **on).count();
    let has_top = kinds.iter().any(|k| k.side == LayerSide::Top);
    let has_bottom = kinds.iter().any(|k| k.side == LayerSide::Bottom);
    let has_mech = kinds
        .iter()
        .any(|k| matches!(k.role, LayerRole::Drill | LayerRole::Outline));
    let exact_match = |preset: LayerPreset| -> bool {
        kinds
            .iter()
            .zip(states)
            .all(|(k, on)| *on == preset_matches(*k, preset))
    };

    let all_active = total > 0 && visible == total;
    let top_active = has_top && visible < total && exact_match(LayerPreset::TopSide);
    let bot_active = has_bottom && visible < total && exact_match(LayerPreset::BottomSide);
    let mech_active = has_mech && visible < total && exact_match(LayerPreset::DrillOutline);

    let mut chosen = None;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(3.5_f32, 3.0_f32);
        ui.spacing_mut().button_padding = egui::vec2(6.0_f32, 2.0_f32);
        ui.horizontal_wrapped(|ui| {
            if preset_chip(
                ui,
                "All",
                TEAL,
                all_active,
                total > 0,
                "Show every layer in this board",
                "No layers available",
            ) {
                chosen = Some(Some(LayerPreset::All));
            }
            if preset_chip(
                ui,
                "Top",
                TOP_COPPER_HUE,
                top_active,
                has_top,
                "Show top copper, soldermask, silkscreen, paste, and board outline",
                "No top-side layers detected in this board",
            ) {
                chosen = Some(Some(LayerPreset::TopSide));
            }
            if preset_chip(
                ui,
                "Bottom",
                BOTTOM_COPPER_HUE,
                bot_active,
                has_bottom,
                "Show bottom copper, soldermask, silkscreen, paste, and board outline",
                "No bottom-side layers detected in this board",
            ) {
                chosen = Some(Some(LayerPreset::BottomSide));
            }
            let outline_accent = if ui.visuals().dark_mode {
                OUTLINE_HUE
            } else {
                theme::BLUE
            };
            if preset_chip(
                ui,
                "Drill+Edge",
                outline_accent,
                mech_active,
                has_mech,
                "Show drill files and board outline / profile only",
                "No drill or board outline layers detected in this board",
            ) {
                chosen = Some(Some(LayerPreset::DrillOutline));
            }
            let p = theme::palette(ui);
            if preset_chip(
                ui,
                clear_label,
                p.muted,
                total > 0 && visible == 0,
                visible > 0,
                "Hide all layers",
                "All layers are already hidden",
            ) {
                chosen = Some(None);
            }
        });
    });
    chosen
}

fn preset_chip(
    ui: &mut Ui,
    label: &str,
    accent: Color32,
    active: bool,
    enabled: bool,
    hover_text: &str,
    disabled_text: &str,
) -> bool {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let fill = if active {
        widgets::dual_wash(p, dark, accent)
    } else {
        p.header
    };
    let ink = p.ink_on(accent, fill);
    let stroke = if active {
        Stroke::new(1.0_f32, widgets::dual_border(p, dark, accent))
    } else {
        Stroke::new(0.75_f32, p.border)
    };
    let text_color = if !enabled {
        p.muted
    } else if active {
        ink
    } else {
        p.text
    };
    let text = if active {
        design::semibold(label, 11.5_f32).color(text_color)
    } else {
        design::medium(label, 11.5_f32).color(text_color)
    };
    let button = egui::Button::new(text)
        .fill(fill)
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(11))
        .small();
    let mut resp = ui
        .add_enabled(enabled, button)
        .on_hover_text(hover_text)
        .on_disabled_hover_text(disabled_text);
    if enabled {
        resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn nice_scale_bar_mm(px_per_mm: f64) -> Option<(f64, f32)> {
    if !px_per_mm.is_finite() || px_per_mm <= 0.0_f64 {
        return None;
    }
    const STEPS: [f64; 14] = [
        0.05_f64, 0.1_f64, 0.2_f64, 0.5_f64, 1.0_f64, 2.0_f64, 5.0_f64, 10.0_f64, 20.0_f64,
        25.0_f64, 50.0_f64, 100.0_f64, 200.0_f64, 500.0_f64,
    ];
    let mut best: Option<(f64, f32)> = None;
    for &mm in &STEPS {
        let px = (mm * px_per_mm) as f32;
        if (56.0_f32..=138.0_f32).contains(&px) {
            best = Some((mm, px));
        }
    }
    if best.is_some() {
        return best;
    }
    STEPS
        .iter()
        .map(|&mm| (mm, (mm * px_per_mm) as f32))
        .filter(|&(_, px)| (28.0_f32..=180.0_f32).contains(&px))
        .min_by(|a, b| (a.1 - 88.0_f32).abs().total_cmp(&(b.1 - 88.0_f32).abs()))
}

fn format_scale_mm(mm: f64) -> String {
    if mm >= 1.0_f64 && (mm - mm.round()).abs() < 1e-6_f64 {
        format!("{:.0} mm", mm)
    } else if mm >= 0.1_f64 {
        format!("{mm:.1} mm")
    } else {
        format!("{mm:.2} mm")
    }
}

fn layer_swatch_code(kind: LayerKind) -> &'static str {
    match (kind.role, kind.side) {
        (LayerRole::Copper, LayerSide::Top) => "F.Cu",
        (LayerRole::Copper, LayerSide::Bottom) => "B.Cu",
        (LayerRole::Copper, LayerSide::Inner) => "In.Cu",
        (LayerRole::Copper, LayerSide::Both) => "Cu",
        (LayerRole::Soldermask, LayerSide::Top) => "F.Msk",
        (LayerRole::Soldermask, LayerSide::Bottom) => "B.Msk",
        (LayerRole::Soldermask, _) => "Mask",
        (LayerRole::Legend, LayerSide::Top) => "F.Slk",
        (LayerRole::Legend, LayerSide::Bottom) => "B.Slk",
        (LayerRole::Legend, _) => "Silk",
        (LayerRole::Paste, LayerSide::Top) => "F.Pst",
        (LayerRole::Paste, LayerSide::Bottom) => "B.Pst",
        (LayerRole::Paste, _) => "Paste",
        (LayerRole::Outline, _) => "Edge",
        (LayerRole::Drill, _) => "Drill",
        (LayerRole::Other, _) => "Aux",
    }
}

fn paint_layer_swatch_glyph(
    painter: &egui::Painter,
    rect: egui::Rect,
    color: Color32,
    kind: LayerKind,
    negative: bool,
    active: bool,
    dark: bool,
) {
    let radius = egui::CornerRadius::same(3);
    let well_bg = if dark {
        Color32::from_rgb(16, 25, 31)
    } else {
        Color32::from_rgb(36, 44, 50)
    };
    let rim = if dark {
        Color32::from_white_alpha(if active { 76 } else { 38 })
    } else {
        Color32::from_black_alpha(if active { 88 } else { 52 })
    };
    if !active {
        if dark {
            painter.rect_filled(rect, radius, color.gamma_multiply(0.16_f32));
            painter.rect_stroke(
                rect,
                radius,
                Stroke::new(1.0_f32, color.gamma_multiply(0.55_f32)),
                egui::StrokeKind::Inside,
            );
        } else {
            let p = theme::Palette::new(false);
            painter.rect_filled(rect, radius, p.plinth);
            painter.rect_filled(rect, radius, color.gamma_multiply(0.16_f32));
            painter.rect_stroke(
                rect,
                radius,
                Stroke::new(1.0_f32, p.border.lerp_to_gamma(p.muted, 0.55_f32)),
                egui::StrokeKind::Inside,
            );
        }
        return;
    }
    match kind.role {
        LayerRole::Drill => {
            painter.rect_filled(rect, radius, well_bg);
            let r = (rect.width().min(rect.height()) * 0.34_f32).max(2.2_f32);
            painter.circle_stroke(rect.center(), r, Stroke::new(1.6_f32, color));
            painter.circle_filled(rect.center(), (r * 0.38_f32).max(1.0_f32), well_bg);
            painter.rect_stroke(rect, radius, Stroke::new(0.85_f32, rim), egui::StrokeKind::Inside);
        }
        LayerRole::Outline => {
            painter.rect_filled(rect, radius, well_bg);
            painter.rect_stroke(
                rect.shrink(1.5_f32),
                egui::CornerRadius::same(2),
                Stroke::new(1.5_f32, color),
                egui::StrokeKind::Inside,
            );
            painter.rect_stroke(rect, radius, Stroke::new(0.75_f32, rim), egui::StrokeKind::Inside);
        }
        LayerRole::Soldermask => {
            painter.rect_filled(rect, radius, well_bg);
            painter.rect_filled(
                rect.shrink(0.5_f32),
                radius,
                color.gamma_multiply(if negative { 0.36_f32 } else { 0.62_f32 }),
            );
            if negative {
                let hatch = Stroke::new(1.0_f32, color.gamma_multiply(0.90_f32));
                let inner = rect.shrink(2.0_f32);
                painter.line_segment([inner.left_bottom(), inner.right_top()], hatch);
                painter.line_segment(
                    [
                        egui::pos2(inner.left(), inner.center().y),
                        egui::pos2(inner.center().x, inner.top()),
                    ],
                    hatch,
                );
                painter.line_segment(
                    [
                        egui::pos2(inner.center().x, inner.bottom()),
                        egui::pos2(inner.right(), inner.center().y),
                    ],
                    hatch,
                );
            }
            painter.rect_stroke(
                rect,
                radius,
                Stroke::new(1.0_f32, color.gamma_multiply(0.88_f32)),
                egui::StrokeKind::Inside,
            );
        }
        LayerRole::Paste => {
            painter.rect_filled(rect, radius, well_bg);
            let inner = rect.shrink(2.2_f32);
            let pad = ((inner.width() - 1.5_f32) * 0.5_f32).max(1.8_f32);
            for dx in [0.0_f32, pad + 1.5_f32] {
                for dy in [0.0_f32, pad + 1.5_f32] {
                    let p_rect = egui::Rect::from_min_size(
                        egui::pos2(inner.left() + dx, inner.top() + dy),
                        egui::vec2(pad, pad),
                    );
                    painter.rect_filled(p_rect, egui::CornerRadius::same(1), color);
                }
            }
            painter.rect_stroke(rect, radius, Stroke::new(0.85_f32, rim), egui::StrokeKind::Inside);
        }
        LayerRole::Legend => {
            painter.rect_filled(rect, radius, well_bg);
            let inner = rect.shrink(2.4_f32);
            let st = Stroke::new(1.3_f32, color);
            painter.line_segment([inner.left_top(), inner.right_top()], st);
            painter.line_segment([inner.left_top(), inner.left_bottom()], st);
            painter.line_segment(
                [
                    egui::pos2(inner.left() + 2.0_f32, inner.bottom()),
                    inner.right_bottom(),
                ],
                Stroke::new(1.1_f32, color.gamma_multiply(0.80_f32)),
            );
            painter.rect_stroke(rect, radius, Stroke::new(0.85_f32, rim), egui::StrokeKind::Inside);
        }
        LayerRole::Copper | LayerRole::Other => {
            painter.rect_filled(rect, radius, color);
            if rect.width() >= 10.0_f32 {
                painter.line_segment(
                    [
                        egui::pos2(rect.left() + 2.0_f32, rect.top() + 1.5_f32),
                        egui::pos2(rect.right() - 2.0_f32, rect.top() + 1.5_f32),
                    ],
                    Stroke::new(1.0_f32, Color32::from_white_alpha(90)),
                );
            }
            painter.rect_stroke(rect, radius, Stroke::new(1.0_f32, rim), egui::StrokeKind::Inside);
        }
    }
}

fn paint_layer_checkbox(
    painter: &egui::Painter,
    rect: egui::Rect,
    checked: bool,
    accent: Color32,
    surface: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let radius = egui::CornerRadius::same(3);
    if checked {
        let fill = surface.lerp_to_gamma(accent, if dark { 0.24_f32 } else { 0.16_f32 });
        let ink = p.ink_on(accent, fill);
        painter.rect(
            rect,
            radius,
            fill,
            Stroke::new(1.1_f32, ink),
            egui::StrokeKind::Inside,
        );
        let c = rect.center();
        let s = rect.width() * 0.28_f32;
        let check = vec![
            egui::pos2(c.x - s * 0.95_f32, c.y + s * 0.05_f32),
            egui::pos2(c.x - s * 0.20_f32, c.y + s * 0.85_f32),
            egui::pos2(c.x + s * 1.05_f32, c.y - s * 0.72_f32),
        ];
        painter.add(egui::Shape::line(check, Stroke::new(1.5_f32, ink)));
    } else {
        painter.rect(
            rect,
            radius,
            p.field,
            Stroke::new(1.0_f32, p.border),
            egui::StrokeKind::Inside,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn cam_drawer_layer_toggle(
    ui: &mut Ui,
    visible: &mut bool,
    short_name: &str,
    desc: &str,
    detail_line: &str,
    color: Color32,
    kind: LayerKind,
    negative: bool,
    hover: &str,
) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let avail_w = ui.available_width().max(120.0_f32);
    let pad_x = 6.0_f32;
    let pad_y = 3.0_f32;
    let box_d = 14.0_f32;
    let sw_d = 14.0_f32;
    let gap = 5.0_f32;
    let name_max_w = (avail_w - pad_x * 2.0_f32 - box_d - gap - sw_d - gap).max(40.0_f32);
    let detail_indent = box_d + gap;
    let detail_max_w = (avail_w - pad_x * 2.0_f32 - detail_indent).max(40.0_f32);

    let name_rich = if *visible {
        design::mono_bold(short_name, 11.5_f32)
    } else {
        RichText::new(short_name).monospace().size(11.5_f32)
    };
    let name_galley = egui::WidgetText::from(name_rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        name_max_w,
        egui::TextStyle::Monospace,
    );
    let detail_galley = egui::WidgetText::from(RichText::new(detail_line).size(10.5_f32))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            detail_max_w,
            egui::TextStyle::Small,
        );
    let line1_h = box_d.max(name_galley.size().y);
    let line2_h = detail_galley.size().y;
    let card_h = pad_y * 2.0_f32 + line1_h + 1.5_f32 + line2_h;

    let (rect, resp) = ui.allocate_exact_size(egui::vec2(avail_w, card_h), egui::Sense::click());
    if resp.clicked() {
        *visible = !*visible;
    }
    let name_color = if *visible { p.text } else { p.muted_subtle() };
    let accessible_name = format!("{short_name} — {desc}");
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Checkbox,
            ui.is_enabled(),
            *visible,
            &accessible_name,
        )
    });

    let base_fill = if *visible { p.panel } else { p.field };
    let fill = if resp.hovered() {
        base_fill.lerp_to_gamma(p.hover, 0.45_f32)
    } else {
        base_fill
    };
    let hue_ink = p.ink_on(color, fill);
    let stroke = if resp.has_focus() {
        Stroke::new(1.5_f32, p.accent)
    } else if *visible {
        Stroke::new(0.75_f32, hue_ink.gamma_multiply(0.36_f32))
    } else {
        Stroke::NONE
    };
    let painter = ui.painter();
    painter.rect(rect, 5, fill, stroke, egui::StrokeKind::Inside);

    let line1_cy = rect.top() + pad_y + line1_h * 0.5_f32;
    let check_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + pad_x + box_d * 0.5_f32, line1_cy),
        egui::vec2(box_d, box_d),
    );
    paint_layer_checkbox(painter, check_rect, *visible, color, fill, p, dark);

    let sw_rect = egui::Rect::from_center_size(
        egui::pos2(
            check_rect.right() + gap + sw_d * 0.5_f32,
            line1_cy,
        ),
        egui::vec2(sw_d, sw_d),
    );
    paint_layer_swatch_glyph(painter, sw_rect, color, kind, negative, *visible, dark);

    painter.galley(
        egui::pos2(
            sw_rect.right() + gap,
            line1_cy - name_galley.size().y * 0.5_f32,
        ),
        name_galley,
        name_color,
    );
    painter.galley(
        egui::pos2(
            rect.left() + pad_x + detail_indent,
            rect.top() + pad_y + line1_h + 1.5_f32,
        ),
        detail_galley,
        p.muted_subtle(),
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(hover);
}

fn cam_picker_layer_toggle(
    ui: &mut Ui,
    selected: &mut bool,
    path: &str,
    role_label: &str,
    swatch_color: Color32,
    kind: LayerKind,
) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let avail_w = ui.available_width().max(160.0_f32);
    let pad_x = 7.0_f32;
    let pad_y = 4.0_f32;
    let box_d = 14.0_f32;
    let sw_d = 14.0_f32;
    let gap = 6.0_f32;

    let role_galley = egui::WidgetText::from(RichText::new(role_label).monospace().size(10.5_f32))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Monospace,
        );
    let pill_pad = egui::vec2(5.0_f32, 1.0_f32);
    let pill_w = role_galley.size().x + pill_pad.x * 2.0_f32;
    let pill_h = role_galley.size().y + pill_pad.y * 2.0_f32;

    let path_max_w =
        (avail_w - pad_x * 2.0_f32 - box_d - gap - sw_d - gap - pill_w - gap).max(40.0_f32);
    let path_rich = if *selected {
        design::mono_bold(path, 12.0_f32)
    } else {
        RichText::new(path).monospace().size(12.0_f32)
    };
    let path_galley = egui::WidgetText::from(path_rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        path_max_w,
        egui::TextStyle::Monospace,
    );

    let row_h = pad_y * 2.0_f32 + box_d.max(pill_h).max(path_galley.size().y);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(avail_w, row_h), egui::Sense::click());
    if resp.clicked() {
        *selected = !*selected;
    }
    let path_color = if *selected { p.text } else { p.muted_subtle() };
    let accessible_name = format!("{path} ({role_label})");
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Checkbox,
            ui.is_enabled(),
            *selected,
            &accessible_name,
        )
    });

    let base_bg = if *selected { p.selection } else { p.panel };
    let row_bg = if resp.hovered() {
        base_bg.lerp_to_gamma(p.hover, 0.35_f32)
    } else {
        base_bg
    };
    let hue_ink = p.ink_on(swatch_color, row_bg);
    let stroke = if resp.has_focus() {
        Stroke::new(1.5_f32, p.accent)
    } else if *selected {
        Stroke::new(0.75_f32, hue_ink.gamma_multiply(0.42_f32))
    } else {
        Stroke::NONE
    };
    let painter = ui.painter();
    painter.rect(rect, 5, row_bg, stroke, egui::StrokeKind::Inside);

    let cy = rect.center().y;
    let check_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + pad_x + box_d * 0.5_f32, cy),
        egui::vec2(box_d, box_d),
    );
    paint_layer_checkbox(painter, check_rect, *selected, swatch_color, row_bg, p, dark);

    let sw_rect = egui::Rect::from_center_size(
        egui::pos2(check_rect.right() + gap + sw_d * 0.5_f32, cy),
        egui::vec2(sw_d, sw_d),
    );
    paint_layer_swatch_glyph(painter, sw_rect, swatch_color, kind, false, *selected, dark);

    let pill_rect = egui::Rect::from_center_size(
        egui::pos2(sw_rect.right() + gap + pill_w * 0.5_f32, cy),
        egui::vec2(pill_w, pill_h),
    );
    let pill_fill = row_bg.lerp_to_gamma(swatch_color, if dark { 0.14_f32 } else { 0.10_f32 });
    let pill_ink = p.ink_on(swatch_color, pill_fill);
    painter.rect(
        pill_rect,
        4,
        pill_fill,
        Stroke::new(0.75_f32, pill_ink.gamma_multiply(0.36_f32)),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        egui::pos2(
            pill_rect.left() + pill_pad.x,
            cy - role_galley.size().y * 0.5_f32,
        ),
        role_galley,
        pill_ink,
    );

    painter.galley(
        egui::pos2(
            pill_rect.right() + gap,
            cy - path_galley.size().y * 0.5_f32,
        ),
        path_galley,
        path_color,
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(path);
}

fn cam_pill(ui: &mut Ui, text: &str, color: Color32, mono: bool) -> egui::Response {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let fill = widgets::dual_wash(p, dark, color);
    let ink = p.ink_on(color, fill);
    let rt = if mono {
        design::mono_bold(text, 10.5_f32).color(ink)
    } else {
        design::medium(text, 11.5_f32).color(ink)
    };
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, widgets::dual_border(p, dark, color)))
        .inner_margin(if mono {
            egui::Margin::symmetric(5, 1)
        } else {
            egui::Margin::symmetric(6, 2)
        })
        .corner_radius(if mono { 4 } else { 6 })
        .show(ui, |ui| {
            ui.label(rt);
        })
        .response
}

impl App {
    pub(super) fn cam_overlay_window(&mut self, ctx: &egui::Context, p: &Package) {
        let Some(mut w) = self.delivery_desk.cam.take() else {
            return;
        };
        if self.root != w.root
            || w.edition != p.reference
            || self.delivery_desk.selected_file() != Some(&w.file)
        {
            return;
        }
        w.receive(ctx);
        let mut open = true;
        let mut feedback = false;
        let rect = ctx.content_rect().shrink(12.0_f32);
        let bounds = (rect.size() - egui::vec2(24.0_f32, 24.0_f32))
            .max(egui::vec2(1.0_f32, 1.0_f32));
        let owner = s(&p.body, "owner");
        let work = s(&p.body, "work");
        let owner_color = self.color(owner);
        let owner_sigil = (!owner.is_empty() && !owner.starts_with("operator:"))
            .then(|| self.persona_sigil_spec(owner, (!work.is_empty()).then_some(work)));
        let title = s(&p.body, "title");
        let pal = theme::Palette::new(ctx.style().visuals.dark_mode);
        let default_size = egui::vec2(1180.0_f32, 760.0_f32).min(bounds);
        let modal_frame = egui::Frame::new()
            .fill(pal.panel)
            .stroke(Stroke::new(1.0_f32, pal.border))
            .corner_radius(egui::CornerRadius::same(9))
            .inner_margin(egui::Margin::same(10))
            .shadow(pal.elevated_shadow());
        let win_id = egui::Id::new(("issued-cam", &w.edition, &w.file));
        let scrim_id = win_id.with("scrim");
        let scrim_layer = egui::LayerId::new(egui::Order::Foreground, scrim_id);
        let win_layer = egui::LayerId::new(egui::Order::Foreground, win_id);
        let popup_open_before = egui::Popup::is_any_open(ctx);
        let scrim_resp = design::backdrop_scrim(ctx, scrim_id, egui::Order::Foreground);
        ctx.set_sublayer(scrim_layer, win_layer);
        let win_resp = egui::Window::new("CAM layer overlay")
            .id(win_id)
            .order(egui::Order::Foreground)
            .title_bar(false)
            .collapsible(false)
            .frame(modal_frame)
            .default_pos(rect.center() - default_size * 0.5_f32)
            .min_size(egui::vec2(260.0_f32, 220.0_f32).min(bounds))
            .max_size(bounds)
            .default_size(default_size)
            .constrain_to(rect)
            .resizable(true)
            .show(ctx, |ui| {
                ui.set_max_width(ui.available_width());
                // Pin header OUTSIDE the vertical ScrollArea so close button and controls never scroll away.
                let actions = w.header(
                    ui,
                    self.label(owner),
                    owner_color,
                    owner_sigil,
                    title,
                    &mut open,
                );
                ui.add_space(6.0_f32);
                let live_h = ui.available_height();
                let canvas_h = (live_h - 68.0_f32).clamp(220.0_f32, (live_h - 48.0_f32).max(220.0_f32));
                let scroll_id = egui::Id::new(("cam-body-scroll", &w.edition, &w.file));
                egui::ScrollArea::vertical()
                    .id_salt(scroll_id)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_max_width(ui.available_width());
                        feedback = w.content(ui, actions, canvas_h);
                    });
            });
        let top_fg_allows = win_resp.as_ref().is_some_and(|r| {
            let layer_id = r.response.layer_id;
            ctx.memory(|m| {
                let areas = m.areas();
                areas
                    .top_layer_id(egui::Order::Foreground)
                    .is_none_or(|top| {
                        top == layer_id
                            || top == scrim_layer
                            || !areas.visible_layer_ids().contains(&top)
                            || matches!(
                                top.id,
                                id if id == egui::Id::new("stage-tool-sheet")
                                    || id == egui::Id::new("stage-tool-sheet-canvas")
                                    || id == egui::Id::new("stage-tool-sheet-persona")
                                    || id == egui::Id::new("stage-tool-sheet-usage")
                            )
                    })
            })
        });
        let win_rect = win_resp.as_ref().map(|r| r.response.rect);
        let scrim_dismiss = scrim_resp.clicked()
            && win_rect.is_none_or(|rect| {
                ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                    .is_none_or(|pos| !rect.contains(pos))
            });
        if !popup_open_before
            && !egui::Popup::is_any_open(ctx)
            && self.dialog.is_none()
            && !self.workspace_find.open
            && ctx.memory(|m| m.top_modal_layer().is_none())
            && (scrim_dismiss
                || (!ctx.wants_keyboard_input()
                    && top_fg_allows
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))))
        {
            open = false;
        }
        if feedback {
            self.open_delivery_feedback(&p.reference, s(&p.body, "work"), owner, title);
        } else if open {
            self.delivery_desk.cam = Some(w);
        }
    }
}
