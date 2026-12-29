//! Read actual needle records, not the DST header's advertised size or a companion picture.
use super::{design, native_preview::Cancellation, theme};
use eframe::egui::{self, Color32, FontId, Pos2, Rect, RichText, Stroke, Ui, Vec2};
use resvg::tiny_skia as sk;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

// Bound preview work, not the size of a file a recipient can take unchanged.
pub(super) const MAX_BYTES: usize = 512 + 3 * 250_000;
type Point = [i32; 2]; // tenths of a millimetre, +Y up when viewed from the front

#[derive(Clone, Copy, Debug, PartialEq)]
struct Bounds {
    lo: Point,
    hi: Point,
}
impl Bounds {
    fn at(p: Point) -> Self {
        Self { lo: p, hi: p }
    }
    fn include(&mut self, p: Point) {
        for (axis, v) in p.into_iter().enumerate() {
            self.lo[axis] = self.lo[axis].min(v);
            self.hi[axis] = self.hi[axis].max(v);
        }
    }
    fn span(&self, i: usize) -> i32 {
        self.hi[i] - self.lo[i]
    }
    fn ranges(&self) -> String {
        format!(
            "X {:.1}…{:.1} mm, Y {:.1}…{:.1} mm",
            mm(self.lo[0]),
            mm(self.hi[0]),
            mm(self.lo[1]),
            mm(self.hi[1])
        )
    }
}
fn mm(v: i32) -> f64 {
    f64::from(v) / 10.
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Pierce,
    Jump,
    Change,
}
struct Record {
    kind: Kind,
    at: Point,
    block: usize,
}
struct BlockInfo {
    id: usize,
    stitches: usize,
}
struct Pattern {
    moves: Vec<Record>,
    blocks: Vec<BlockInfo>,
    travel: Bounds,
    needle: Option<Bounds>,
    stitches: usize,
    jumps: usize,
    changes: usize,
    sewn_blocks: usize,
}

fn thread_rgb(block: usize, dark_mat: bool) -> (u8, u8, u8) {
    const DARK_COLORS: [(u8, u8, u8); 8] = [
        (251, 195, 144),
        (103, 210, 195),
        (186, 165, 226),
        (135, 188, 237),
        (242, 212, 118),
        (238, 146, 164),
        (146, 218, 152),
        (240, 152, 122),
    ];
    const LIGHT_COLORS: [(u8, u8, u8); 8] = [
        (186, 84, 42),
        (22, 126, 116),
        (110, 72, 166),
        (40, 102, 178),
        (164, 114, 18),
        (174, 54, 80),
        (42, 132, 74),
        (172, 70, 52),
    ];
    if dark_mat {
        DARK_COLORS[block % DARK_COLORS.len()]
    } else {
        LIGHT_COLORS[block % LIGHT_COLORS.len()]
    }
}

fn decode(bytes: &[u8], cancel: &Cancellation) -> Result<Pattern, String> {
    if bytes.len() > MAX_BYTES {
        return Err("This design exceeds the stitch preview limit.".into());
    }
    if bytes.len() < 515 || !bytes.starts_with(b"LA:") {
        return Err("No 512-byte Tajima DST header and movement stream found.".into());
    }
    let mut p = Pattern {
        moves: Vec::new(),
        blocks: Vec::new(),
        travel: Bounds::at([0, 0]),
        needle: None,
        stitches: 0,
        jumps: 0,
        changes: 0,
        sewn_blocks: 0,
    };
    let mut at = [0, 0];
    let mut block = 0usize;
    let mut block_stitches = 0usize;
    let mut new_block = true;
    // Each signed ternary digit is stored as two bits; X and Y use different bit orders.
    let digit =
        |byte: u8, plus, minus| i32::from((byte >> plus) & 1u8) - i32::from((byte >> minus) & 1u8);
    for (i, word) in bytes[512..].chunks_exact(3).enumerate() {
        if i % 2048 == 0 && cancel.is_cancelled() {
            return Err("Preview cancelled.".into());
        }
        let (a, b, c) = (word[0], word[1], word[2]);
        if word == [0, 0, 0xf3] {
            if !bytes[515 + 3 * i..]
                .iter()
                .all(|b| matches!(b, 0 | 0x1a | b' '))
            {
                return Err("Additional non-padding data follows the DST end record.".into());
            }
            if block_stitches > 0 {
                p.blocks.push(BlockInfo {
                    id: block,
                    stitches: block_stitches,
                });
            }
            return Ok(p);
        }
        let kind = match c & 0xc3 {
            0x03 => Kind::Pierce,
            0x83 => Kind::Jump,
            0xc3 if c & 0xf3 != 0xf3 => Kind::Change,
            0x43 => {
                return Err(
                    "This DST uses sequin mode, which the stitch preview cannot display.".into(),
                )
            }
            _ => return Err(format!("Unrecognized DST record at byte {}.", 512 + 3 * i)),
        };
        at[0] += digit(a, 0, 1)
            + 3 * digit(b, 0, 1)
            + 9 * digit(a, 2, 3)
            + 27 * digit(b, 2, 3)
            + 81 * digit(c, 2, 3);
        at[1] += digit(a, 7, 6)
            + 3 * digit(b, 7, 6)
            + 9 * digit(a, 5, 4)
            + 27 * digit(b, 5, 4)
            + 81 * digit(c, 5, 4);
        p.travel.include(at);
        let record_block = block;
        match kind {
            Kind::Pierce => {
                p.needle.get_or_insert(Bounds::at(at)).include(at);
                p.stitches += 1;
                block_stitches += 1;
                if new_block {
                    p.sewn_blocks += 1;
                    new_block = false;
                }
            }
            Kind::Jump => p.jumps += 1,
            Kind::Change => {
                if block_stitches > 0 {
                    p.blocks.push(BlockInfo {
                        id: block,
                        stitches: block_stitches,
                    });
                    block_stitches = 0;
                }
                p.changes += 1;
                block += 1;
                new_block = true;
            }
        }
        p.moves.push(Record {
            kind,
            at,
            block: record_block,
        });
    }
    Err("The DST stream has no complete end record.".into())
}

struct RasterSpec<'a> {
    w: u32,
    h: u32,
    origin: Pos2,
    scale: f32,
    include_travel: bool,
    dark_mat: bool,
    stitch_limit: usize,
    hidden_blocks: &'a BTreeSet<usize>,
    cancel: Option<&'a Cancellation>,
}

fn rasterize_moves(
    moves: &[Record],
    spec: RasterSpec<'_>,
) -> Result<(egui::ColorImage, Option<Point>), String> {
    let RasterSpec {
        w,
        h,
        origin,
        scale,
        include_travel,
        dark_mat,
        stitch_limit,
        hidden_blocks,
        cancel,
    } = spec;
    let pos = |[x, y]: Point| origin + egui::vec2(x as f32 * scale, -y as f32 * scale);
    let mut sewn = sk::Pixmap::new(w, h).ok_or("Cannot allocate DST preview.")?;
    let mut jumps = if include_travel {
        Some(sewn.clone())
    } else {
        None
    };
    let mut paint = sk::Paint::default();
    let sew_stroke = sk::Stroke {
        width: 2.5,
        line_cap: sk::LineCap::Round,
        line_join: sk::LineJoin::Round,
        ..Default::default()
    };
    let jump_stroke = sk::Stroke {
        width: 1.7,
        dash: sk::StrokeDash::new(vec![6., 4.], 0.),
        ..Default::default()
    };
    let (jr, jg, jb, ja) = if dark_mat {
        (135, 186, 221, 195)
    } else {
        (72, 118, 156, 170)
    };

    let mut prev = origin;
    let mut previous_pierced = false;
    let mut stitches_drawn = 0usize;
    let mut last_needle: Option<Point> = None;
    let mut path = sk::PathBuilder::new();
    let mut active_color: Option<(u8, u8, u8)> = None;

    let flush_path = |pixmap: &mut sk::Pixmap,
                      builder: &mut sk::PathBuilder,
                      col: Option<(u8, u8, u8)>,
                      paint: &mut sk::Paint<'_>| {
        if let (Some((r, g, b)), Some(seg)) =
            (col, std::mem::replace(builder, sk::PathBuilder::new()).finish())
        {
            paint.set_color_rgba8(r, g, b, 255);
            pixmap.stroke_path(&seg, paint, &sew_stroke, sk::Transform::identity(), None);
        }
    };

    for (i, r) in moves.iter().enumerate() {
        if i % 2048 == 0 && cancel.is_some_and(Cancellation::is_cancelled) {
            return Err("Preview cancelled.".into());
        }
        let to = pos(r.at);
        let visible = !hidden_blocks.contains(&r.block);
        if r.kind == Kind::Pierce {
            if stitches_drawn >= stitch_limit {
                break;
            }
            stitches_drawn += 1;
            last_needle = Some(r.at);
            if visible {
                let rgb = thread_rgb(r.block, dark_mat);
                if active_color != Some(rgb) {
                    flush_path(&mut sewn, &mut path, active_color, &mut paint);
                    active_color = Some(rgb);
                    previous_pierced = false;
                }
                if !previous_pierced {
                    path.move_to(to.x, to.y);
                    paint.set_color_rgba8(rgb.0, rgb.1, rgb.2, 255);
                    if let Some(dot) = sk::Rect::from_xywh(to.x - 1., to.y - 1., 2., 2.) {
                        sewn.fill_rect(dot, &paint, sk::Transform::identity(), None);
                    }
                } else {
                    path.line_to(to.x, to.y);
                }
                previous_pierced = true;
                let next_continues = moves
                    .get(i + 1)
                    .is_some_and(|next| next.kind == Kind::Pierce && next.block == r.block);
                if i % 2048 == 2047 || !next_continues || stitches_drawn >= stitch_limit {
                    flush_path(&mut sewn, &mut path, active_color, &mut paint);
                    path.move_to(to.x, to.y);
                }
            } else {
                flush_path(&mut sewn, &mut path, active_color, &mut paint);
                previous_pierced = false;
            }
        } else {
            flush_path(&mut sewn, &mut path, active_color, &mut paint);
            previous_pierced = false;
            if let Some(jump_map) = jumps.as_mut() {
                if visible && prev != to {
                    let mut line = sk::PathBuilder::new();
                    line.move_to(prev.x, prev.y);
                    line.line_to(to.x, to.y);
                    paint.set_color_rgba8(jr, jg, jb, ja);
                    if let Some(line) = line.finish() {
                        jump_map.stroke_path(
                            &line,
                            &paint,
                            &jump_stroke,
                            sk::Transform::identity(),
                            None,
                        );
                    }
                }
            }
        }
        prev = to;
    }
    flush_path(&mut sewn, &mut path, active_color, &mut paint);

    let final_map = if let Some(mut jump_map) = jumps {
        jump_map.draw_pixmap(
            0,
            0,
            sewn.as_ref(),
            &Default::default(),
            sk::Transform::identity(),
            None,
        );
        jump_map
    } else {
        sewn
    };
    Ok((
        egui::ColorImage::from_rgba_premultiplied([w as usize, h as usize], final_map.data()),
        last_needle,
    ))
}

fn nice_mm_step(target_mm: f64) -> f64 {
    if !target_mm.is_finite() || target_mm <= 0.0 {
        return 10.0;
    }
    let mag = 10.0_f64.powf(target_mm.log10().floor());
    let norm = target_mm / mag;
    let step = if norm <= 1.0 {
        1.0
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 5.0 {
        5.0
    } else {
        10.0
    };
    (step * mag).max(0.5)
}

fn hidden_set_hash(set: &BTreeSet<usize>) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for &v in set {
        h ^= v as u64;
        h = h.wrapping_mul(0x1000_0000_01b3_u64);
    }
    h
}

fn stat_pill(ui: &mut Ui, text: &str, color: Color32, p: theme::Palette) {
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(0.75_f32, p.hairline))
        .corner_radius(5)
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            let ink = p.ink_on(color, p.plinth);
            let rt = if color != p.muted {
                design::mono_bold(text, 11.5_f32).color(ink)
            } else {
                RichText::new(text).monospace().size(11.5_f32).color(ink)
            };
            ui.add(
                egui::Label::new(rt)
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            );
        });
}

fn paint_hud_pill(
    painter: &egui::Painter,
    anchor: Pos2,
    align: egui::Align2,
    text: &str,
    dark_mat: bool,
) {
    let fg = if dark_mat {
        Color32::from_rgb(220, 224, 228)
    } else {
        Color32::from_rgb(44, 46, 42)
    };
    let (bg, border) = if dark_mat {
        (
            Color32::from_rgba_unmultiplied(18, 21, 26, 224),
            Color32::from_rgba_unmultiplied(82, 88, 96, 185),
        )
    } else {
        (
            Color32::from_rgba_unmultiplied(250, 248, 242, 234),
            Color32::from_rgba_unmultiplied(156, 152, 142, 185),
        )
    };
    let galley = painter.layout_no_wrap(
        text.to_owned(),
        FontId::new(11.0_f32, theme::font_mono_bold()),
        fg,
    );
    let size = galley.size() + egui::vec2(12.0_f32, 6.0_f32);
    let min = Pos2::new(
        match align.x() {
            egui::Align::Min => anchor.x,
            egui::Align::Center => anchor.x - size.x * 0.5_f32,
            egui::Align::Max => anchor.x - size.x,
        },
        match align.y() {
            egui::Align::Min => anchor.y,
            egui::Align::Center => anchor.y - size.y * 0.5_f32,
            egui::Align::Max => anchor.y - size.y,
        },
    );
    let pill = Rect::from_min_size(min, size);
    painter.rect_filled(pill, 4.0_f32, bg);
    painter.rect_stroke(
        pill,
        4.0_f32,
        Stroke::new(0.75_f32, border),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        Pos2::new(
            pill.left() + 6.0_f32,
            pill.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        fg,
    );
}

const STITCH_ACTIVE_STATE_ID: &str = "personas-stitch-view-active-state";

#[derive(Clone)]
struct StitchUiState {
    plan_digest: u64,
    dark_mat: Option<bool>,
    zoom: f32,
    pan: Vec2,
    show_grid: bool,
    hidden_blocks: BTreeSet<usize>,
    scrub: usize,
    // Cached GPU textures for full design so toggling Show travel or mat never reallocates.
    sewn_dark: Option<egui::TextureHandle>,
    jumps_dark: Option<egui::TextureHandle>,
    sewn_light: Option<egui::TextureHandle>,
    jumps_light: Option<egui::TextureHandle>,
    // Cached GPU texture for filtered/scrubbed view.
    custom_key: Option<(bool, bool, usize, u64)>,
    custom_tex: Option<egui::TextureHandle>,
    custom_needle: Option<Point>,
}

impl StitchUiState {
    fn new(plan_digest: u64, total_stitches: usize) -> Self {
        Self {
            plan_digest,
            dark_mat: None,
            zoom: 1.0_f32,
            pan: Vec2::ZERO,
            show_grid: true,
            hidden_blocks: BTreeSet::new(),
            scrub: total_stitches,
            sewn_dark: None,
            jumps_dark: None,
            sewn_light: None,
            jumps_light: None,
            custom_key: None,
            custom_tex: None,
            custom_needle: None,
        }
    }
}

pub(super) struct Plan {
    plan_digest: u64,
    moves: Vec<Record>,
    blocks: Vec<BlockInfo>,
    total_stitches: usize,
    tex_w: u32,
    tex_h: u32,
    sewn_dark: egui::ColorImage,
    jumps_dark: egui::ColorImage,
    pixels_per_unit: f32,
    origin: Pos2,
    size: String,
    counts: String,
    report: String,
}

impl Plan {
    pub fn read(bytes: &[u8], name: &str, cancel: &Cancellation) -> Result<Self, String> {
        let p = decode(bytes, cancel)?;
        let hash = Sha256::digest(bytes);
        let plan_digest = u64::from_le_bytes([
            hash[0], hash[1], hash[2], hash[3], hash[4], hash[5], hash[6], hash[7],
        ]);
        let digest = format!("{hash:x}");
        let size = p.needle.map_or_else(
            || "No needle penetrations".into(),
            |n| format!("{:.1} × {:.1} mm sewn", mm(n.span(0)), mm(n.span(1))),
        );
        let counts = format!(
            "{} stitches · {} jumps · {} changes",
            p.stitches, p.jumps, p.changes
        );
        let needle = p.needle.map_or_else(
            || "none".into(),
            |n| {
                format!(
                    "{}; center ({:.2}, {:.2}) mm",
                    n.ranges(),
                    mm(n.lo[0] + n.hi[0]) / 2.,
                    mm(n.lo[1] + n.hi[1]) / 2.
                )
            },
        );
        let report = format!(
            "{name}\nSHA-256: {digest}\nTajima DST · front view (+X right, +Y up)\n{size}\nNeedle positions: {needle}\nAll movement including origin: {}\n{counts} · Thread blocks with stitches: {}\n",
            p.travel.ranges(),
            p.sewn_blocks
        );

        let dx = p.travel.span(0) as f32;
        let dy = p.travel.span(1) as f32;
        let scale = (960. / dx.max(1.)).min(600. / dy.max(1.)).min(15.);
        let (w, h) = (
            (dx * scale).ceil() as u32 + 32,
            (dy * scale).ceil() as u32 + 32,
        );
        let origin = egui::pos2(
            16. - p.travel.lo[0] as f32 * scale,
            16. + p.travel.hi[1] as f32 * scale,
        );
        let empty = BTreeSet::new();
        let (sewn_dark, _) = rasterize_moves(
            &p.moves,
            RasterSpec {
                w,
                h,
                origin,
                scale,
                include_travel: false,
                dark_mat: true,
                stitch_limit: p.stitches,
                hidden_blocks: &empty,
                cancel: Some(cancel),
            },
        )?;
        let (jumps_dark, _) = rasterize_moves(
            &p.moves,
            RasterSpec {
                w,
                h,
                origin,
                scale,
                include_travel: true,
                dark_mat: true,
                stitch_limit: p.stitches,
                hidden_blocks: &empty,
                cancel: Some(cancel),
            },
        )?;
        Ok(Self {
            plan_digest,
            moves: p.moves,
            blocks: p.blocks,
            total_stitches: p.stitches,
            tex_w: w,
            tex_h: h,
            sewn_dark,
            jumps_dark,
            pixels_per_unit: scale,
            origin,
            size,
            counts,
            report,
        })
    }

    pub fn ui(&self, ui: &mut Ui, travel: &mut bool, texture: &mut Option<egui::TextureHandle>) {
        // Store active DST state under a single constant Id keyed by `plan_digest`
        // so opening a different DST file drops all 5 previous GPU TextureHandles
        // instead of leaking unbounded per-state_id entries in egui temp data.
        let state_id = egui::Id::new(STITCH_ACTIVE_STATE_ID);
        let mut state = ui.data(|d| match d.get_temp::<StitchUiState>(state_id) {
            Some(s) if s.plan_digest == self.plan_digest => s,
            _ => {
                *texture = None;
                StitchUiState::new(self.plan_digest, self.total_stitches)
            }
        });
        self.ui_with_state(ui, travel, texture, &mut state);
        ui.data_mut(|d| d.insert_temp(state_id, state));
    }

    fn ui_with_state(
        &self,
        ui: &mut Ui,
        travel: &mut bool,
        texture: &mut Option<egui::TextureHandle>,
        state: &mut StitchUiState,
    ) {
        let app_dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);

        if state.scrub > self.total_stitches {
            state.scrub = self.total_stitches;
        }
        let dark_mat = state.dark_mat.unwrap_or(app_dark);
        let is_fit = (state.zoom - 1.0_f32).abs() < 0.02_f32 && state.pan.length_sq() < 4.0_f32;
        let sel_ink = p.ink_on(p.accent, p.selection);

        // Top studio toolbar
        let bar = egui::Frame::new()
            .fill(p.header)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.horizontal_wrapped(|ui| {
                    let fit_rt = if is_fit {
                        design::semibold("Fit", theme::SMALL_TEXT).color(sel_ink)
                    } else {
                        design::medium("Fit", theme::SMALL_TEXT).color(p.text)
                    };
                    if ui
                        .add(egui::Button::new(fit_rt).small().selected(is_fit))
                        .on_hover_text("Fit entire stitch design to viewport")
                        .clicked()
                    {
                        state.zoom = 1.0_f32;
                        state.pan = Vec2::ZERO;
                    }
                    if ui.small_button("−").on_hover_text("Zoom out").clicked() {
                        state.zoom = (state.zoom / 1.3_f32).clamp(0.25_f32, 24.0_f32);
                    }
                    if ui.small_button("+").on_hover_text("Zoom in").clicked() {
                        state.zoom = (state.zoom * 1.3_f32).clamp(0.25_f32, 24.0_f32);
                    }
                    stat_pill(
                        ui,
                        &format!("{}%", (state.zoom * 100.0_f32).round() as i32),
                        if is_fit { p.muted } else { p.accent },
                        p,
                    );
                    ui.separator();
                    let grid_rt = if state.show_grid {
                        design::semibold("Grid", theme::SMALL_TEXT).color(sel_ink)
                    } else {
                        design::medium("Grid", theme::SMALL_TEXT).color(p.text)
                    };
                    if ui
                        .add(egui::Button::new(grid_rt).small().selected(state.show_grid))
                        .on_hover_text("Toggle metric millimetre grid and origin crosshair")
                        .clicked()
                    {
                        state.show_grid = !state.show_grid;
                    }
                    let travel_rt = if *travel {
                        design::semibold("Travel", theme::SMALL_TEXT).color(sel_ink)
                    } else {
                        design::medium("Travel", theme::SMALL_TEXT).color(p.text)
                    };
                    if ui
                        .add(egui::Button::new(travel_rt).small().selected(*travel))
                        .on_hover_text("Show dashed jump and trim travel connectors")
                        .clicked()
                    {
                        *travel = !*travel;
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                design::medium(
                                    if dark_mat { "Dark mat" } else { "Linen mat" },
                                    theme::SMALL_TEXT,
                                )
                                .color(p.text),
                            )
                            .small(),
                        )
                        .on_hover_text("Switch fabric backdrop between dark charcoal and light linen")
                        .clicked()
                    {
                        state.dark_mat = Some(!dark_mat);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Copy measurements").clicked() {
                            ui.ctx().copy_text(self.report.clone());
                        }
                        stat_pill(ui, &self.counts, p.muted, p);
                        stat_pill(ui, &self.size, p.text, p);
                    });
                });
            });
        design::specimen_card_chrome(ui.painter(), bar.response.rect, 6.0_f32, None, p, app_dark);

        let dark_mat = state.dark_mat.unwrap_or(app_dark);

        // Thread-block filter chips
        if !self.blocks.is_empty() {
            ui.add_space(4.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.small(RichText::new("Threads:").color(p.muted));
                let all_visible = state.hidden_blocks.is_empty();
                if !all_visible && ui.small_button("Show all").clicked() {
                    state.hidden_blocks.clear();
                }
                for block in self.blocks.iter().take(24) {
                    let hidden = state.hidden_blocks.contains(&block.id);
                    let (r, g, b) = thread_rgb(block.id, app_dark);
                    let swatch = Color32::from_rgb(r, g, b);
                    let fill = if hidden {
                        p.field
                    } else {
                        p.panel.lerp_to_gamma(swatch, 0.14_f32)
                    };
                    let stroke = if hidden {
                        Stroke::new(0.75_f32, p.border)
                    } else {
                        Stroke::new(1.0_f32, swatch.gamma_multiply(0.7_f32))
                    };
                    let block_lbl = format!(
                        "{} T{} · {}",
                        if hidden { "○" } else { "●" },
                        block.id + 1,
                        block.stitches
                    );
                    let block_rt = if hidden {
                        RichText::new(block_lbl)
                            .monospace()
                            .size(11.0_f32)
                            .color(p.muted)
                    } else {
                        design::mono_bold(block_lbl, 11.0_f32).color(p.ink_on(swatch, fill))
                    };
                    let btn = egui::Button::new(block_rt)
                    .fill(fill)
                    .stroke(stroke)
                    .small();
                    if ui
                        .add(btn)
                        .on_hover_text(format!(
                            "Toggle thread block {} ({} stitches)",
                            block.id + 1,
                            block.stitches
                        ))
                        .clicked()
                    {
                        if hidden {
                            state.hidden_blocks.remove(&block.id);
                        } else {
                            state.hidden_blocks.insert(block.id);
                        }
                    }
                }
                if self.blocks.len() > 24 {
                    ui.small(
                        RichText::new(format!("+{} more blocks", self.blocks.len() - 24))
                            .color(p.muted),
                    );
                }
            });
        }

        // Stitch-sequence progress scrubber (0..N)
        if self.total_stitches > 0 {
            ui.add_space(3.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.small(RichText::new("Sequence:").color(p.muted));
                if ui.small_button("0").on_hover_text("Start of stitch sequence").clicked() {
                    state.scrub = 0;
                }
                let step = (self.total_stitches / 25).clamp(1, 500);
                if ui
                    .small_button(format!("−{step}"))
                    .on_hover_text("Step back")
                    .clicked()
                {
                    state.scrub = state.scrub.saturating_sub(step);
                }
                ui.add(
                    egui::Slider::new(&mut state.scrub, 0..=self.total_stitches)
                        .show_value(false),
                );
                if ui
                    .small_button(format!("+{step}"))
                    .on_hover_text("Step forward")
                    .clicked()
                {
                    state.scrub = (state.scrub + step).min(self.total_stitches);
                }
                if state.scrub < self.total_stitches
                    && ui.small_button("End").on_hover_text("Show complete design").clicked()
                {
                    state.scrub = self.total_stitches;
                }
                let pct = (state.scrub as f64 * 100.0 / self.total_stitches as f64).round() as u32;
                stat_pill(
                    ui,
                    &format!("{} / {} ({pct}%)", state.scrub, self.total_stitches),
                    if state.scrub < self.total_stitches {
                        p.accent
                    } else {
                        p.muted
                    },
                    p,
                );
            });
        }

        ui.add_space(5.0_f32);

        // Resolve cached GPU texture without reallocating on Show travel / mat toggles!
        let is_full_default =
            state.hidden_blocks.is_empty() && state.scrub == self.total_stitches;
        let mut needle_marker: Option<Point> = None;
        let active_tex: egui::TextureHandle = if is_full_default {
            state.custom_tex = None;
            state.custom_key = None;
            state.custom_needle = None;
            match (dark_mat, *travel) {
                (true, false) => state
                    .sewn_dark
                    .get_or_insert_with(|| {
                        ui.ctx().load_texture(
                            "dst-sewn-dark",
                            self.sewn_dark.clone(),
                            egui::TextureOptions::LINEAR,
                        )
                    })
                    .clone(),
                (true, true) => state
                    .jumps_dark
                    .get_or_insert_with(|| {
                        ui.ctx().load_texture(
                            "dst-jumps-dark",
                            self.jumps_dark.clone(),
                            egui::TextureOptions::LINEAR,
                        )
                    })
                    .clone(),
                (false, false) => state
                    .sewn_light
                    .get_or_insert_with(|| {
                        let empty = BTreeSet::new();
                        let img = rasterize_moves(
                            &self.moves,
                            RasterSpec {
                                w: self.tex_w,
                                h: self.tex_h,
                                origin: self.origin,
                                scale: self.pixels_per_unit,
                                include_travel: false,
                                dark_mat: false,
                                stitch_limit: self.total_stitches,
                                hidden_blocks: &empty,
                                cancel: None,
                            },
                        )
                        .map(|(img, _)| img)
                        .unwrap_or_else(|_| self.sewn_dark.clone());
                        ui.ctx()
                            .load_texture("dst-sewn-light", img, egui::TextureOptions::LINEAR)
                    })
                    .clone(),
                (false, true) => state
                    .jumps_light
                    .get_or_insert_with(|| {
                        let empty = BTreeSet::new();
                        let img = rasterize_moves(
                            &self.moves,
                            RasterSpec {
                                w: self.tex_w,
                                h: self.tex_h,
                                origin: self.origin,
                                scale: self.pixels_per_unit,
                                include_travel: true,
                                dark_mat: false,
                                stitch_limit: self.total_stitches,
                                hidden_blocks: &empty,
                                cancel: None,
                            },
                        )
                        .map(|(img, _)| img)
                        .unwrap_or_else(|_| self.jumps_dark.clone());
                        ui.ctx()
                            .load_texture("dst-jumps-light", img, egui::TextureOptions::LINEAR)
                    })
                    .clone(),
            }
        } else {
            let key = (
                dark_mat,
                *travel,
                state.scrub,
                hidden_set_hash(&state.hidden_blocks),
            );
            if state.custom_key != Some(key) || state.custom_tex.is_none() {
                if let Ok((img, needle)) = rasterize_moves(
                    &self.moves,
                    RasterSpec {
                        w: self.tex_w,
                        h: self.tex_h,
                        origin: self.origin,
                        scale: self.pixels_per_unit,
                        include_travel: *travel,
                        dark_mat,
                        stitch_limit: state.scrub,
                        hidden_blocks: &state.hidden_blocks,
                        cancel: None,
                    },
                ) {
                    state.custom_tex = Some(ui.ctx().load_texture(
                        "dst-custom",
                        img,
                        egui::TextureOptions::LINEAR,
                    ));
                    state.custom_needle = needle;
                    state.custom_key = Some(key);
                }
            }
            if state.scrub < self.total_stitches {
                needle_marker = state.custom_needle;
            }
            state
                .custom_tex
                .clone()
                .unwrap_or_else(|| {
                    ui.ctx().load_texture(
                        "dst-fallback",
                        self.sewn_dark.clone(),
                        egui::TextureOptions::LINEAR,
                    )
                })
        };
        *texture = Some(active_tex.clone());

        // Interactive stitch viewport canvas
        let safe = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx());
        let bottom_reserve = safe.bottom_right_height.max(0.0_f32);
        let avail_h = (ui.available_height() - 24.0_f32 - bottom_reserve).clamp(160.0_f32, 680.0_f32);
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width().max(80.0_f32), avail_h),
            egui::Sense::click_and_drag(),
        );
        let painter = ui.painter().with_clip_rect(rect);

        let mat_bg = if dark_mat {
            Color32::from_rgb(29, 34, 40)
        } else {
            Color32::from_rgb(242, 238, 229)
        };
        painter.rect_filled(rect, 8.0_f32, mat_bg);

        if response.dragged() {
            state.pan += ui.input(|i| i.pointer.delta());
        }
        if response.hovered() {
            let sy = ui.input(|i| i.smooth_scroll_delta.y);
            if sy.abs() > 0.01_f32 {
                let prev = state.zoom;
                let next = (prev * (sy * 0.003_f32).exp()).clamp(0.25_f32, 24.0_f32);
                if let Some(cursor) = response.hover_pos() {
                    let anchor = cursor - rect.center();
                    let ratio = next / prev.max(1e-4_f32);
                    state.pan = anchor * (1.0_f32 - ratio) + state.pan * ratio;
                }
                state.zoom = next;
            }
        }
        if response.double_clicked() {
            state.zoom = 1.0_f32;
            state.pan = Vec2::ZERO;
        }

        let inner = rect.shrink(10.0_f32);
        let tex_sz = active_tex.size_vec2();
        let fit_scale = (inner.width() / tex_sz.x.max(1.0_f32))
            .min(inner.height() / tex_sz.y.max(1.0_f32))
            .max(0.001_f32);
        let scale = fit_scale * state.zoom;
        let target = Rect::from_center_size(rect.center() + state.pan, tex_sz * scale);
        let origin_screen = target.min + self.origin.to_vec2() * scale;
        let px_per_mm = (scale * self.pixels_per_unit * 10.0_f32).max(1e-4_f32);

        // Metric mm grid + origin axes
        let mut grid_pitch: Option<String> = None;
        if state.show_grid {
            let step_mm = nice_mm_step(64.0 / f64::from(px_per_mm));
            grid_pitch = Some(if step_mm >= 1.0 {
                format!("Grid {step_mm:.0} mm")
            } else {
                format!("Grid {step_mm:.1} mm")
            });
            let grid_col = if dark_mat {
                Color32::from_rgba_unmultiplied(120, 134, 150, 38)
            } else {
                Color32::from_rgba_unmultiplied(120, 114, 102, 46)
            };
            let grid_stroke = Stroke::new(0.8_f32, grid_col);
            let step_px = step_mm as f32 * px_per_mm;
            if step_px >= 6.0_f32 {
                let first_gx = ((rect.left() - origin_screen.x) / step_px).floor() as i32;
                let last_gx = ((rect.right() - origin_screen.x) / step_px).ceil() as i32;
                for i in first_gx..=last_gx.min(first_gx + 128) {
                    let x = origin_screen.x + i as f32 * step_px;
                    painter.vline(x, rect.y_range(), grid_stroke);
                }
                let first_gy = ((rect.top() - origin_screen.y) / step_px).floor() as i32;
                let last_gy = ((rect.bottom() - origin_screen.y) / step_px).ceil() as i32;
                for i in first_gy..=last_gy.min(first_gy + 128) {
                    let y = origin_screen.y + i as f32 * step_px;
                    painter.hline(rect.x_range(), y, grid_stroke);
                }
            }
        }

        let axis_col = if dark_mat {
            Color32::from_rgba_unmultiplied(136, 152, 168, 95)
        } else {
            Color32::from_rgba_unmultiplied(128, 122, 110, 105)
        };
        let axis_stroke = Stroke::new(1.0_f32, axis_col);
        if origin_screen.y >= rect.top() && origin_screen.y <= rect.bottom() {
            painter.hline(rect.x_range(), origin_screen.y, axis_stroke);
        }
        if origin_screen.x >= rect.left() && origin_screen.x <= rect.right() {
            painter.vline(origin_screen.x, rect.y_range(), axis_stroke);
        }

        painter.image(
            active_tex.id(),
            target,
            Rect::from_min_max(Pos2::ZERO, egui::pos2(1., 1.)),
            Color32::WHITE,
        );

        let origin_ring_col = if dark_mat {
            Color32::from_rgb(186, 200, 212)
        } else {
            Color32::from_rgb(92, 90, 84)
        };
        if rect.contains(origin_screen) {
            painter.circle_stroke(origin_screen, 3.8_f32, Stroke::new(1.1_f32, origin_ring_col));
        }

        // Active needle position crosshair when scrubbing sequence
        if let Some([nx, ny]) = needle_marker {
            let npos = origin_screen
                + Vec2::new(
                    nx as f32 * self.pixels_per_unit * scale,
                    -ny as f32 * self.pixels_per_unit * scale,
                );
            let mark_col = p.ink_on(theme::ACCENT, mat_bg);
            painter.circle_stroke(npos, 6.0_f32, Stroke::new(1.8_f32, mark_col));
            painter.line_segment(
                [npos - Vec2::new(10.0_f32, 0.0_f32), npos + Vec2::new(10.0_f32, 0.0_f32)],
                Stroke::new(1.2_f32, mark_col),
            );
            painter.line_segment(
                [npos - Vec2::new(0.0_f32, 10.0_f32), npos + Vec2::new(0.0_f32, 10.0_f32)],
                Stroke::new(1.2_f32, mark_col),
            );
        }

        painter.rect_stroke(
            rect,
            8.0_f32,
            Stroke::new(1.0_f32, p.border),
            egui::StrokeKind::Inside,
        );

        // Top-right grid pitch HUD pill
        if let Some(pitch) = grid_pitch {
            paint_hud_pill(
                &painter,
                rect.right_top() + egui::vec2(-8.0_f32, 8.0_f32 + safe.top_right_inset),
                egui::Align2::RIGHT_TOP,
                &pitch,
                dark_mat,
            );
        }

        // Bottom-left floating (X, Y) mm HUD pill
        let hud = if let Some(cursor) = response.hover_pos() {
            let offset = (cursor - origin_screen) / px_per_mm;
            format!("X {:+.1} mm  ·  Y {:+.1} mm", offset.x, -offset.y)
        } else {
            "Scroll: zoom · Drag: pan · Double-click: fit".into()
        };
        paint_hud_pill(
            &painter,
            rect.left_bottom() + egui::vec2(8.0_f32, -8.0_f32),
            egui::Align2::LEFT_BOTTOM,
            &hud,
            dark_mat,
        );

        ui.small(
            RichText::new(
                "Front · +X right, +Y up · Colors identify thread blocks, not physical spool colors.",
            )
            .color(p.muted),
        );
        if bottom_reserve > 0.0_f32 {
            ui.add_space(bottom_reserve);
        }
    }
}

// ---------------------------------------------------------------------------
// First-class `RendererRegistry` wrapper for Tajima DST (`builtin.embroidery`)
// ---------------------------------------------------------------------------

pub(crate) fn embroidery_renderer() -> std::sync::Arc<dyn crate::desktop::renderers::FileRenderer> {
    renderer_adapter::embroidery_renderer()
}

mod renderer_adapter {
    use super::{Cancellation, Plan, StitchUiState, MAX_BYTES};
    use crate::desktop::{
        renderers::{
            FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
            RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
        },
        theme,
    };
    use eframe::egui::{self, Ui, Vec2};
    use std::sync::Arc;

    const MAX_EMBROIDERY_BYTES: u64 = 16 * 1024 * 1024;

    pub(super) fn embroidery_renderer() -> Arc<dyn FileRenderer> {
        Arc::new(EmbroideryRenderer::new())
    }

    struct EmbroideryRenderer {
        descriptor: RendererDescriptor,
    }

    impl EmbroideryRenderer {
        fn new() -> Self {
            Self {
                descriptor: RendererDescriptor::builtin(
                    "builtin.embroidery",
                    "Embroidery",
                    RendererGroup::Visual,
                    92,
                    Some(MAX_EMBROIDERY_BYTES),
                    true,
                    "Tajima DST embroidery stitch plan inspector with metric mm grid, thread filters, travel connectors, and stitch scrubber",
                ),
            }
        }
    }

    impl FileRenderer for EmbroideryRenderer {
        fn descriptor(&self) -> &RendererDescriptor {
            &self.descriptor
        }

        fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
            let matched = probe.format_id.eq_ignore_ascii_case("dst")
                || probe.ext.eq_ignore_ascii_case("dst");
            matched.then_some(92)
        }

        fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
            let cancel = Cancellation::default();
            let plan = if let Some(buf) = &input.bytes {
                Plan::read(buf, &input.display_name, &cancel)?
            } else {
                let cap = (MAX_BYTES as u64).min(MAX_EMBROIDERY_BYTES);
                let (bytes, truncated) = input.read_bytes_capped(cap)?;
                if truncated {
                    return Err("This design exceeds the stitch preview limit.".into());
                }
                Plan::read(&bytes, &input.display_name, &cancel)?
            };
            let state = StitchUiState::new(plan.plan_digest, plan.total_stitches);
            Ok(Box::new(EmbroideryRenderedView {
                plan,
                travel: false,
                texture: None,
                state,
            }))
        }
    }

    struct EmbroideryRenderedView {
        plan: Plan,
        travel: bool,
        texture: Option<egui::TextureHandle>,
        state: StitchUiState,
    }

    impl RenderedView for EmbroideryRenderedView {
        fn renderer_id(&self) -> &str {
            "builtin.embroidery"
        }

        fn label(&self) -> &str {
            "Embroidery"
        }

        fn capabilities(&self) -> ViewCapabilities {
            ViewCapabilities {
                searchable: false,
                copyable: true,
                zoomable: true,
                wrappable: false,
            }
        }

        fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
            match cmd {
                ViewCommand::Copy => {
                    ctx.copy_text(self.plan.report.clone());
                }
                ViewCommand::ResetZoom => {
                    self.state.zoom = 1.0_f32;
                    self.state.pan = Vec2::ZERO;
                }
                ViewCommand::Find(_) | ViewCommand::ToggleWrap => {}
            }
        }

        fn metadata_chips(&self) -> Vec<MetadataChip> {
            let mut chips = vec![
                MetadataChip::tinted("DST", theme::ACCENT),
                MetadataChip::plain(self.plan.size.clone()),
                MetadataChip::plain(self.plan.counts.clone()),
            ];
            if !self.plan.blocks.is_empty() {
                chips.push(MetadataChip::plain(format!(
                    "{} {}",
                    self.plan.blocks.len(),
                    if self.plan.blocks.len() == 1 {
                        "thread block"
                    } else {
                        "thread blocks"
                    }
                )));
            }
            chips
        }

        fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
            self.plan
                .ui_with_state(ui, &mut self.travel, &mut self.texture, &mut self.state);
        }
    }
}
