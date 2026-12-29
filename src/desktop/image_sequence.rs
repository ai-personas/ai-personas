use super::{design, native_preview::Cancellation, theme, Body};
use crate::desktop::renderers::canvas_kit::{glass_hud_btn, glass_hud_divider, paint_checkerboard};
use eframe::egui::{self, Color32, CornerRadius, CursorIcon, Margin, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2};
use image::{AnimationDecoder, ImageDecoder};
use std::{
    io::Cursor,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

static NEXT_SEQUENCE_ID: AtomicU64 = AtomicU64::new(1);

const MAX_ANIM_DIM: u32 = 16_384;
const MAX_ANIM_ALLOC_BYTES: u64 = 256 * 1024 * 1024;
const GPU_TEXTURE_WINDOW_RADIUS: usize = 4;
const PIXEL_ART_MAX_DIM: usize = 512;
const PIXEL_ART_ZOOM_THRESHOLD: f32 = 2.0;
const SPEED_OPTIONS: &[(f32, &str)] = &[
    (0.25, "0.25×"),
    (0.5, "0.5×"),
    (1.0, "1×"),
    (2.0, "2×"),
];

fn animation_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_ANIM_DIM);
    limits.max_image_height = Some(MAX_ANIM_DIM);
    limits.max_alloc = Some(MAX_ANIM_ALLOC_BYTES);
    limits
}

fn check_frame0_dimensions(w: u32, h: u32) -> Result<(), String> {
    if w == 0 || h == 0 {
        return Err("Animation declares empty dimensions.".into());
    }
    let rgba_bytes = u64::from(w)
        .saturating_mul(u64::from(h))
        .saturating_mul(4);
    if w > MAX_ANIM_DIM || h > MAX_ANIM_DIM || rgba_bytes > MAX_ANIM_ALLOC_BYTES {
        return Err(format!(
            "Animation dimensions {w} × {h} px exceed the safe 16384px / 256 MiB decode ceiling."
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnimBackdrop {
    Dark,
    Checker,
    Paper,
}

impl AnimBackdrop {
    fn next(self) -> Self {
        match self {
            Self::Dark => Self::Checker,
            Self::Checker => Self::Paper,
            Self::Paper => Self::Dark,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Checker => "Checker",
            Self::Paper => "Paper",
        }
    }
}

pub(super) struct Sequence {
    id: u64,
    frames: Vec<(Arc<egui::ColorImage>, Duration)>,
    info: String,
}

pub(super) struct Player {
    index: usize,
    playing: bool,
    looping: bool,
    speed: f32,
    next: Option<Instant>,
    cached_for: u64,
    cache: Vec<Option<(egui::TextureHandle, bool)>>,
    backdrop: Option<AnimBackdrop>,
    prev_hud_rect: Option<Rect>,
}

impl Default for Player {
    fn default() -> Self {
        Self {
            index: 0,
            playing: true,
            looping: true,
            speed: 1.0,
            next: None,
            cached_for: 0,
            cache: Vec::new(),
            backdrop: None,
            prev_hud_rect: None,
        }
    }
}

impl Player {
    /// Keep GPU `TextureHandle`s only for a sliding window around `self.index`
    /// (`±4` frames, at most 9 live GPU textures) so long animations never pin
    /// dozens of megabytes of GPU VRAM.
    fn evict_distant_textures(&mut self, total: usize) {
        if total <= GPU_TEXTURE_WINDOW_RADIUS * 2 + 1 {
            return;
        }
        let active = self.index;
        let looping = self.looping;
        for (i, slot) in self.cache.iter_mut().enumerate() {
            if slot.is_some() {
                let diff = i.abs_diff(active);
                let dist = if looping { diff.min(total - diff) } else { diff };
                if dist > GPU_TEXTURE_WINDOW_RADIUS {
                    *slot = None;
                }
            }
        }
    }
}

type DecodedFrames = (Vec<(egui::ColorImage, Duration)>, String, bool);

fn decode_frames(
    bytes: &[u8],
    ext: &str,
    cancel: &Cancellation,
) -> Result<Option<DecodedFrames>, String> {
    let read = Cursor::new(bytes);
    let limits = animation_limits();
    let frames = match ext {
        "gif" => {
            let mut decoder =
                image::codecs::gif::GifDecoder::new(read).map_err(|e| e.to_string())?;
            let (w, h) = decoder.dimensions();
            check_frame0_dimensions(w, h)?;
            decoder.set_limits(limits).map_err(|e| e.to_string())?;
            decoder.into_frames()
        }
        "webp" => {
            let mut decoder =
                image::codecs::webp::WebPDecoder::new(read).map_err(|e| e.to_string())?;
            if !decoder.has_animation() {
                return Ok(None);
            }
            let (w, h) = decoder.dimensions();
            check_frame0_dimensions(w, h)?;
            decoder.set_limits(limits).map_err(|e| e.to_string())?;
            decoder.into_frames()
        }
        "png" | "apng" => {
            let decoder = image::codecs::png::PngDecoder::with_limits(read, limits)
                .map_err(|e| e.to_string())?;
            if !decoder.is_apng().map_err(|e| e.to_string())? {
                return Ok(None);
            }
            let (w, h) = decoder.dimensions();
            check_frame0_dimensions(w, h)?;
            decoder.apng().map_err(|e| e.to_string())?.into_frames()
        }
        _ => return Ok(None),
    };
    let mut images = Vec::new();
    let mut memory = 0usize;
    let mut limited = false;
    for frame in frames {
        if cancel.is_cancelled() {
            return Err("Preview cancelled.".into());
        }
        let frame = frame.map_err(|e| e.to_string())?;
        let (ms, denom) = frame.delay().numer_denom_ms();
        let rgba = frame.into_buffer();
        check_frame0_dimensions(rgba.width(), rgba.height())?;
        memory = memory.saturating_add(rgba.len());
        if !images.is_empty() && (memory > 96 * 1024 * 1024 || images.len() >= 1200) {
            limited = true;
            break;
        }
        let image = egui::ColorImage::from_rgba_unmultiplied(
            [rgba.width() as usize, rgba.height() as usize],
            rgba.as_raw(),
        );
        images.push((
            image,
            Duration::from_secs_f64(
                (f64::from(ms) / f64::from(denom.max(1)) / 1000.).clamp(0.016, 3600.),
            ),
        ));
    }
    let Some((first, _)) = images.first() else {
        return Err("This image contains no frames.".into());
    };
    let dimensions = format!("{} × {} px", first.size[0], first.size[1]);
    Ok(Some((images, dimensions, limited)))
}

pub(super) fn animated(
    bytes: &[u8],
    ext: &str,
    cancel: &Cancellation,
) -> Result<Option<Body>, String> {
    let Some((mut images, dimensions, limited)) = decode_frames(bytes, ext, cancel)? else {
        return Ok(None);
    };
    if limited || images.len() == 1 {
        let text = if limited {
            format!("{dimensions} · First frame (animation exceeds the frame cache)")
        } else {
            dimensions
        };
        return Ok(Some(Body::Image(images.swap_remove(0).0, text)));
    }
    let arc_frames = images
        .into_iter()
        .map(|(img, dur)| (Arc::new(img), dur))
        .collect();
    Ok(Some(Body::Animation(Sequence {
        id: NEXT_SEQUENCE_ID.fetch_add(1, Ordering::Relaxed),
        frames: arc_frames,
        info: dimensions,
    })))
}

impl Sequence {
    pub fn ui(
        &self,
        ui: &mut Ui,
        player: &mut Player,
        texture: &mut Option<egui::TextureHandle>,
        zoom: &mut f32,
        pan: &mut egui::Vec2,
        white: &mut bool,
    ) {
        let total = self.frames.len();
        if total == 0 {
            ui.weak("This animation contains no frames.");
            return;
        }

        // Synchronize lazy per-frame GPU texture cache with this sequence instance.
        if player.cached_for != self.id || player.cache.len() != total {
            player.cached_for = self.id;
            player.cache = vec![None; total];
            player.index = player.index.min(total - 1);
            player.next = None;
        } else if player.index >= total {
            player.index = total - 1;
        }

        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);

        // Keyboard shortcuts: Space (Play/Pause), Left/Right (step frame).
        if !ui.ctx().wants_keyboard_input() && !egui::Popup::is_any_open(ui.ctx()) {
            let toggle_play =
                ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space));
            let step_prev =
                ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft));
            let step_next =
                ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight));
            if toggle_play {
                if !player.playing && !player.looping && player.index + 1 >= total {
                    player.index = 0;
                }
                player.playing = !player.playing;
                player.next = None;
            } else if step_prev {
                player.index = if player.index == 0 {
                    if player.looping {
                        total - 1
                    } else {
                        0
                    }
                } else {
                    player.index - 1
                };
                player.playing = false;
                player.next = None;
            } else if step_next {
                player.index = if player.index + 1 >= total {
                    if player.looping {
                        0
                    } else {
                        total - 1
                    }
                } else {
                    player.index + 1
                };
                player.playing = false;
                player.next = None;
            }
        }

        // Advance playback timer using active speed multiplier and loop policy.
        let now = Instant::now();
        if player.playing {
            if player.next.is_some_and(|t| now >= t) {
                if player.index + 1 < total {
                    player.index += 1;
                } else if player.looping {
                    player.index = 0;
                } else {
                    player.playing = false;
                }
                player.next = None;
            }
            if player.playing {
                let speed = if player.speed.is_finite() && player.speed > 0.0_f32 {
                    f64::from(player.speed)
                } else {
                    1.0
                };
                let effective = Duration::from_secs_f64(
                    (self.frames[player.index].1.as_secs_f64() / speed).clamp(0.008, 3600.0),
                );
                let deadline = *player.next.get_or_insert(now + effective);
                ui.ctx()
                    .request_repaint_after(deadline.saturating_duration_since(now));
            }
        }

        // Full-bleed edge-to-edge canvas (0px top toolbar chrome).
        let (rect, mut response) = ui.allocate_exact_size(
            ui.available_size().max(Vec2::new(64.0_f32, 64.0_f32)),
            Sense::click_and_drag(),
        );

        let (pointer_pos, press_origin) =
            ui.input(|i| (i.pointer.hover_pos(), i.pointer.press_origin()));
        let interact_pos = response.interact_pointer_pos();
        let popup_open = egui::Popup::is_any_open(ui.ctx());
        let in_hud = |pos: Pos2| player.prev_hud_rect.is_some_and(|hr| hr.contains(pos));
        let pointer_over_hud = popup_open || pointer_pos.is_some_and(in_hud);
        let press_in_hud =
            popup_open || press_origin.is_some_and(in_hud) || interact_pos.is_some_and(in_hud);

        let frame_dims = self.frames[player.index].0.size;
        let frame_w = frame_dims[0].max(1);
        let frame_h = frame_dims[1].max(1);
        let tex_size = Vec2::new(frame_w as f32, frame_h as f32);
        let show_hud = rect.width() >= 160.0_f32 && rect.height() >= 64.0_f32;
        let pad = (rect.width().min(rect.height()) * 0.04_f32).clamp(12.0_f32, 24.0_f32);
        let bottom_hud_pad = if show_hud { 42.0_f32 } else { 0.0_f32 };
        let bottom_pad = (pad + bottom_hud_pad).min((rect.height() - pad - 16.0_f32).max(pad));
        let stage = Rect::from_min_max(
            Pos2::new(rect.left() + pad, rect.top() + pad),
            Pos2::new(
                (rect.right() - pad).max(rect.left() + pad + 1.0_f32),
                (rect.bottom() - bottom_pad).max(rect.top() + pad + 1.0_f32),
            ),
        );
        let fit_scale = (stage.width() / tex_size.x)
            .min(stage.height() / tex_size.y)
            .max(0.01_f32);

        if !press_in_hud {
            if response.dragged() {
                *pan += ui.input(|i| i.pointer.delta());
                response = response.on_hover_cursor(CursorIcon::Grabbing);
            } else if response.hovered() && !pointer_over_hud {
                response = response.on_hover_cursor(CursorIcon::Grab);
            }
        }
        if response.hovered() && !pointer_over_hud {
            let (zoom_delta, scroll_y) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta.y));
            let factor = if (zoom_delta - 1.0_f32).abs() > 1e-4_f32 {
                zoom_delta
            } else if scroll_y.abs() > 0.01_f32 {
                (scroll_y * 0.003_f32).exp()
            } else {
                1.0_f32
            };
            if (factor - 1.0_f32).abs() > 1e-4_f32 {
                let prev_zoom = *zoom;
                let next_zoom = (prev_zoom * factor).clamp(0.15_f32, 16.0_f32);
                if let Some(cursor) = response.hover_pos() {
                    let anchor = cursor - stage.center();
                    let ratio = next_zoom / prev_zoom.max(1e-4_f32);
                    *pan = anchor * (1.0_f32 - ratio) + *pan * ratio;
                }
                *zoom = next_zoom;
            }
        }
        if response.double_clicked() && !press_in_hud && !pointer_over_hud {
            if (*zoom - 1.0_f32).abs() < 0.03_f32 && pan.length_sq() < 9.0_f32 {
                *zoom = (1.0_f32 / fit_scale).clamp(0.15_f32, 16.0_f32);
            } else {
                *zoom = 1.0_f32;
            }
            *pan = Vec2::ZERO;
        }
        if !pan.x.is_finite() || !pan.y.is_finite() {
            *pan = Vec2::ZERO;
        }
        let factor = fit_scale * (*zoom).clamp(0.15_f32, 16.0_f32);
        let half_img = tex_size * factor * 0.5_f32;
        let half_rect = rect.size() * 0.5_f32;
        let max_x = (half_rect.x + half_img.x - half_img.x.min(48.0_f32)).max(0.0_f32);
        let max_y = (half_rect.y + half_img.y - half_img.y.min(48.0_f32)).max(0.0_f32);
        pan.x = pan.x.clamp(-max_x, max_x);
        pan.y = pan.y.clamp(-max_y, max_y);

        // Evict GPU textures outside the sliding ±4 frame window before uploading.
        // Switch automatically to `NEAREST` when zooming >= 2.0× on small rasters (<= 512px)
        // so pixel-art animations remain razor-sharp.
        player.evict_distant_textures(total);
        let want_nearest =
            frame_w.max(frame_h) <= PIXEL_ART_MAX_DIM && factor >= PIXEL_ART_ZOOM_THRESHOLD;
        let tex_opts = if want_nearest {
            egui::TextureOptions::NEAREST
        } else {
            egui::TextureOptions::LINEAR
        };
        let slot = &mut player.cache[player.index];
        let handle = match slot {
            Some((existing, is_nearest)) => {
                if *is_nearest != want_nearest {
                    existing.set(Arc::clone(&self.frames[player.index].0), tex_opts);
                    *is_nearest = want_nearest;
                }
                existing.clone()
            }
            None => {
                let h = ui.ctx().load_texture(
                    format!("animated-preview-{}-{}", self.id, player.index),
                    Arc::clone(&self.frames[player.index].0),
                    tex_opts,
                );
                *slot = Some((h.clone(), want_nearest));
                h
            }
        };
        *texture = Some(handle.clone());

        let active_backdrop = player.backdrop.unwrap_or(if *white {
            AnimBackdrop::Paper
        } else {
            AnimBackdrop::Dark
        });
        let light_stage = match active_backdrop {
            AnimBackdrop::Paper => true,
            AnimBackdrop::Dark => false,
            AnimBackdrop::Checker => !dark,
        };
        let surface = match active_backdrop {
            AnimBackdrop::Paper => Color32::from_rgb(237, 234, 226),
            AnimBackdrop::Dark => {
                if dark {
                    Color32::from_rgb(24, 26, 29)
                } else {
                    p.plinth
                }
            }
            AnimBackdrop::Checker => p.plinth,
        };

        let painter = ui.painter().with_clip_rect(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, surface);

        let target = Rect::from_center_size(stage.center() + *pan, tex_size * factor);
        let visible_target = target.intersect(rect);
        if visible_target.width() > 0.0_f32 && visible_target.height() > 0.0_f32 {
            match active_backdrop {
                AnimBackdrop::Checker => {
                    paint_checkerboard(ui.ctx(), &painter, visible_target, target.min);
                }
                AnimBackdrop::Paper => {
                    painter.rect_filled(visible_target, CornerRadius::ZERO, Color32::WHITE);
                }
                AnimBackdrop::Dark => {}
            }
        }
        painter.image(
            handle.id(),
            target,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0_f32, 1.0_f32)),
            Color32::WHITE,
        );
        painter.rect_stroke(
            target,
            CornerRadius::ZERO,
            Stroke::new(
                0.75_f32,
                if light_stage {
                    Color32::from_rgba_unmultiplied(120, 116, 108, 120)
                } else {
                    Color32::from_rgba_unmultiplied(245, 240, 232, 42)
                },
            ),
            StrokeKind::Outside,
        );

        // Floating bottom-center translucent glass transport pill:
        // `« ▶ » 12fps · 4/24 · Fit` (+ inline scrubber when wide + loop & mat toggle)
        if show_hud {
            let safe = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx());
            let inset = 10.0_f32;
            let capsule_h = 28.0_f32;
            let right_reserve = if safe.bottom_right_width > 0.0_f32 {
                safe.bottom_right_width + 8.0_f32
            } else {
                0.0_f32
            };
            let show_scrubber = rect.width() >= 420.0_f32;
            let est_w = if show_scrubber { 336.0_f32 } else { 236.0_f32 };
            let left_bound = rect.left() + inset;
            let full_right = rect.right() - inset;
            let max_avail_w = (full_right - left_bound).max(100.0_f32);
            let prev_w = player.prev_hud_rect.map(|r| r.width());
            let desired_w = prev_w.unwrap_or(est_w).min(max_avail_w);
            let bottom_row_right = rect.right() - inset - right_reserve;
            let ideal_left = rect.center().x - desired_w * 0.5_f32;
            let fits_same_row = left_bound + desired_w <= bottom_row_right + 1.0_f32;
            let (hud_left, hud_bottom, hud_right) = if fits_same_row {
                let right_limit = bottom_row_right.max(left_bound + 60.0_f32);
                let l = ideal_left
                    .max(left_bound)
                    .min((right_limit - desired_w).max(left_bound));
                (l, rect.bottom() - inset, right_limit.max(l + 60.0_f32))
            } else {
                // Narrow pane: float cleanly onto row 2 above ViewerShell's bottom-right Info pill
                let l = ideal_left.clamp(left_bound, (full_right - desired_w).max(left_bound));
                let lifted = if safe.bottom_right_height > 0.0_f32 {
                    rect.bottom() - inset - safe.bottom_right_height - 6.0_f32
                } else {
                    rect.bottom() - inset
                };
                (
                    l,
                    lifted.max(rect.top() + inset + capsule_h),
                    full_right.max(l + 60.0_f32),
                )
            };
            let hud_max = Rect::from_min_max(
                Pos2::new(hud_left, hud_bottom - capsule_h),
                Pos2::new(hud_right, hud_bottom),
            );

            let stage_p = theme::Palette::new(!light_stage);
            let (hud_bg, hud_border, hud_text, hud_muted, hud_hover_bg) = if light_stage {
                (
                    Color32::from_rgba_unmultiplied(248, 246, 240, 232),
                    Color32::from_rgba_unmultiplied(166, 162, 152, 195),
                    Color32::from_rgb(34, 35, 32),
                    Color32::from_rgb(92, 93, 86),
                    Color32::from_rgba_unmultiplied(34, 32, 28, 18),
                )
            } else {
                (
                    Color32::from_rgba_unmultiplied(22, 24, 28, 218),
                    Color32::from_rgba_unmultiplied(92, 96, 106, 180),
                    Color32::from_rgb(236, 234, 228),
                    Color32::from_rgb(168, 170, 176),
                    Color32::from_rgba_unmultiplied(255, 252, 246, 24),
                )
            };
            let hud_accent = stage_p.ink_on(p.accent, hud_bg);
            let hud_active_bg = Color32::from_rgba_unmultiplied(
                hud_accent.r(),
                hud_accent.g(),
                hud_accent.b(),
                if light_stage { 28 } else { 36 },
            );

            let speed = if player.speed.is_finite() && player.speed > 0.0_f32 {
                f64::from(player.speed)
            } else {
                1.0
            };
            let frame_secs = (self.frames[player.index].1.as_secs_f64() / speed).max(0.008);
            let effective_fps = (1.0 / frame_secs).round().clamp(1.0, 120.0) as u32;
            let frame_ms = (frame_secs * 1000.0).round().max(1.0) as u64;
            let is_fit = (*zoom - 1.0_f32).abs() < 0.02_f32 && pan.length_sq() < 4.0_f32;
            let mut hud_changed = false;

            let hud_resp = ui.scope_builder(
                UiBuilder::new()
                    .id_salt(("anim-transport-hud", self.id))
                    .max_rect(hud_max)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    ui.set_clip_rect(rect.intersect(ui.clip_rect()));
                    {
                        let w = &mut ui.visuals_mut().widgets;
                        w.hovered.weak_bg_fill = hud_hover_bg;
                        w.hovered.bg_fill = hud_hover_bg;
                        w.hovered.bg_stroke = Stroke::NONE;
                        w.active.weak_bg_fill = hud_active_bg;
                        w.active.bg_fill = hud_active_bg;
                        w.active.bg_stroke = Stroke::NONE;
                    }
                    egui::Frame::new()
                        .fill(hud_bg)
                        .stroke(Stroke::new(1.0_f32, hud_border))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.set_height(22.0_f32);
                            ui.spacing_mut().item_spacing = Vec2::new(2.0_f32, 0.0_f32);
                            ui.spacing_mut().button_padding = Vec2::new(4.5_f32, 1.0_f32);
                            ui.spacing_mut().interact_size = Vec2::new(18.0_f32, 20.0_f32);

                            // Previous frame (`«`)
                            if glass_hud_btn(ui, "«", hud_text, false, hud_active_bg, false)
                                .on_hover_text("Previous frame (←)")
                                .clicked()
                            {
                                player.index = if player.index == 0 {
                                    if player.looping { total - 1 } else { 0 }
                                } else {
                                    player.index - 1
                                };
                                player.playing = false;
                                player.next = None;
                                hud_changed = true;
                            }

                            // Play / Pause (`⏸` / `▶`)
                            let play_glyph = if player.playing { "⏸" } else { "▶" };
                            if glass_hud_btn(
                                ui,
                                play_glyph,
                                if player.playing { hud_accent } else { hud_text },
                                player.playing,
                                hud_active_bg,
                                false,
                            )
                            .on_hover_text(if player.playing {
                                "Pause animation (Space)"
                            } else {
                                "Play animation (Space)"
                            })
                            .clicked()
                            {
                                if !player.playing && !player.looping && player.index + 1 >= total {
                                    player.index = 0;
                                }
                                player.playing = !player.playing;
                                player.next = None;
                                hud_changed = true;
                            }

                            // Next frame (`»`)
                            if glass_hud_btn(ui, "»", hud_text, false, hud_active_bg, false)
                                .on_hover_text("Next frame (→)")
                                .clicked()
                            {
                                player.index = if player.index + 1 >= total {
                                    if player.looping { 0 } else { total - 1 }
                                } else {
                                    player.index + 1
                                };
                                player.playing = false;
                                player.next = None;
                                hud_changed = true;
                            }

                            glass_hud_divider(ui, hud_border);

                            // Effective FPS readout (click cycles speed 0.25× → 0.5× → 1× → 2×)
                            let speed_label = SPEED_OPTIONS
                                .iter()
                                .find(|&&(v, _)| (v - player.speed).abs() < 0.01_f32)
                                .map_or("1×", |&(_, l)| l);
                            let fps_label = format!("{effective_fps}fps");
                            if glass_hud_btn(
                                ui,
                                &fps_label,
                                if (player.speed - 1.0_f32).abs() > 0.01_f32 {
                                    hud_accent
                                } else {
                                    hud_muted
                                },
                                (player.speed - 1.0_f32).abs() > 0.01_f32,
                                hud_active_bg,
                                true,
                            )
                            .on_hover_text(format!(
                                "Speed {speed_label} ({frame_ms} ms/frame) · Click to cycle 0.25× / 0.5× / 1× / 2×"
                            ))
                            .clicked()
                            {
                                let cur_idx = SPEED_OPTIONS
                                    .iter()
                                    .position(|&(v, _)| (v - player.speed).abs() < 0.01_f32)
                                    .unwrap_or(2);
                                player.speed =
                                    SPEED_OPTIONS[(cur_idx + 1) % SPEED_OPTIONS.len()].0;
                                player.next = None;
                                hud_changed = true;
                            }

                            ui.label(
                                RichText::new("·")
                                    .size(11.0_f32)
                                    .color(hud_muted),
                            );

                            // Frame counter `4/24` + optional compact inline scrubber
                            let counter_lbl = format!("{}/{}", player.index + 1, total);
                            ui.label(
                                design::mono_bold(counter_lbl, 11.0_f32).color(hud_text),
                            )
                            .on_hover_text(format!("{} · Frame {} of {total}", self.info, player.index + 1));

                            if show_scrubber {
                                ui.add_space(2.0_f32);
                                let mut frame_num = player.index + 1;
                                ui.spacing_mut().slider_width = 72.0_f32;
                                let slider = ui.add(
                                    egui::Slider::new(&mut frame_num, 1..=total)
                                        .show_value(false)
                                        .clamping(egui::SliderClamping::Always),
                                );
                                if slider.changed() {
                                    player.index = frame_num.saturating_sub(1).min(total - 1);
                                    player.playing = false;
                                    player.next = None;
                                    hud_changed = true;
                                }
                            }

                            glass_hud_divider(ui, hud_border);

                            // Loop toggle (`↻`)
                            if glass_hud_btn(
                                ui,
                                "↻",
                                if player.looping { hud_accent } else { hud_muted },
                                player.looping,
                                hud_active_bg,
                                false,
                            )
                            .on_hover_text(if player.looping {
                                "Looping enabled — click to play once"
                            } else {
                                "Play once — click to loop continuously"
                            })
                            .clicked()
                            {
                                player.looping = !player.looping;
                                hud_changed = true;
                            }

                            // Fit button
                            if glass_hud_btn(
                                ui,
                                "Fit",
                                if is_fit { hud_accent } else { hud_text },
                                is_fit,
                                hud_active_bg,
                                false,
                            )
                            .on_hover_text("Reset zoom to fit canvas (double-click)")
                            .clicked()
                            {
                                *zoom = 1.0_f32;
                                *pan = Vec2::ZERO;
                                hud_changed = true;
                            }

                            // 3-way Dark / Checker / Paper backdrop toggle
                            let is_checker = active_backdrop == AnimBackdrop::Checker;
                            if glass_hud_btn(
                                ui,
                                active_backdrop.label(),
                                if is_checker { hud_accent } else { hud_muted },
                                is_checker,
                                hud_active_bg,
                                false,
                            )
                            .on_hover_text(format!(
                                "Backdrop: {} — click to cycle Dark / Checker / Paper",
                                active_backdrop.label()
                            ))
                            .clicked()
                            {
                                let next = active_backdrop.next();
                                player.backdrop = Some(next);
                                *white = next == AnimBackdrop::Paper;
                                hud_changed = true;
                            }
                        })
                        .response
                        .rect
                },
            );

            let actual_rect = hud_resp.inner;
            let width_shifted = prev_w.is_none_or(|w| (w - actual_rect.width()).abs() > 0.5_f32);
            player.prev_hud_rect = Some(actual_rect);
            if hud_changed || width_shifted {
                ui.ctx().request_repaint();
            }
        } else {
            player.prev_hud_rect = None;
        }
    }
}

// ---------------------------------------------------------------------------
// First-class `RendererRegistry` wrapper for animated images (`builtin.animation`)
// ---------------------------------------------------------------------------

pub(crate) fn animation_renderer() -> Arc<dyn crate::desktop::renderers::FileRenderer> {
    renderer_adapter::animation_renderer()
}

mod renderer_adapter {
    use super::{decode_frames, Cancellation, Player, Sequence, NEXT_SEQUENCE_ID};
    use crate::desktop::{
        renderers::{
            chrome_kit, shell, FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile,
            RenderedView, RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities,
            ViewCommand,
        },
        theme,
    };
    use eframe::egui::{self, Ui, Vec2};
    use std::{
        borrow::Cow,
        sync::{atomic::Ordering, Arc},
        time::Duration,
    };

    const MAX_ANIMATION_BYTES: u64 = 64 * 1024 * 1024;

    pub(super) fn animation_renderer() -> Arc<dyn FileRenderer> {
        Arc::new(AnimationRenderer::new())
    }

    fn detect_anim_kind(bytes: &[u8], probe: &FileProbe) -> Option<(&'static str, &'static str)> {
        if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            return Some(("gif", "GIF"));
        }
        if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
            return Some(("webp", "WebP"));
        }
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Some(("png", "APNG"));
        }
        for raw in [probe.format_id.as_str(), probe.ext.as_str()] {
            match raw.to_ascii_lowercase().as_str() {
                "gif" => return Some(("gif", "GIF")),
                "webp" => return Some(("webp", "WebP")),
                "apng" | "png" => return Some(("png", "APNG")),
                _ => {}
            }
        }
        None
    }

    struct AnimationRenderer {
        descriptor: RendererDescriptor,
    }

    impl AnimationRenderer {
        fn new() -> Self {
            Self {
                descriptor: RendererDescriptor::builtin(
                    "builtin.animation",
                    "Animation",
                    RendererGroup::Visual,
                    94,
                    Some(MAX_ANIMATION_BYTES),
                    true,
                    "Animated GIF, APNG, and WebP player with frame stepping, speed control, loop toggle, and zoom/pan",
                ),
            }
        }
    }

    impl FileRenderer for AnimationRenderer {
        fn descriptor(&self) -> &RendererDescriptor {
            &self.descriptor
        }

        fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
            let fmt = probe.format_id.to_ascii_lowercase();
            let ext = probe.ext.to_ascii_lowercase();
            let mime = probe
                .declared_mime
                .split(';')
                .next()
                .map(str::trim)
                .unwrap_or("")
                .to_ascii_lowercase();
            // Score above `builtin.image` (92) for GIF/APNG and probed animated PNG/WebP
            // sequences; skip static single-frame PNG/WebP files so they don't advertise
            // a redundant Animation view tab.
            let is_animated_format = fmt == "gif"
                || ext == "gif"
                || mime == "image/gif"
                || fmt == "apng"
                || ext == "apng"
                || mime == "image/apng"
                || (probe.is_animated
                    && (fmt == "webp"
                        || ext == "webp"
                        || mime == "image/webp"
                        || fmt == "png"
                        || ext == "png"
                        || mime == "image/png"));
            is_animated_format.then_some(94)
        }

        fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
            let data: Cow<'_, [u8]> = if let Some(buf) = &input.bytes {
                if (buf.len() as u64) > MAX_ANIMATION_BYTES {
                    return Err("Animated image exceeds the 64 MiB preview limit.".into());
                }
                Cow::Borrowed(&**buf)
            } else {
                let (bytes, truncated) = input.read_bytes_capped(MAX_ANIMATION_BYTES)?;
                if truncated {
                    return Err("Animated image exceeds the 64 MiB preview limit.".into());
                }
                Cow::Owned(bytes)
            };
            let slice = data.as_ref();
            let (ext, format_tag) = detect_anim_kind(slice, &input.probe)
                .ok_or_else(|| "Unsupported animation format.".to_owned())?;
            let cancel = Cancellation::default();
            let Some((images, dimensions, limited)) = decode_frames(slice, ext, &cancel)? else {
                return Err("Image does not contain an animation sequence.".into());
            };
            if images.len() <= 1 {
                return Err("Image contains only a single frame.".into());
            }
            let total_duration: Duration = images.iter().map(|(_, dur)| *dur).sum();
            let arc_frames = images
                .into_iter()
                .map(|(img, dur)| (Arc::new(img), dur))
                .collect();
            let sequence = Sequence {
                id: NEXT_SEQUENCE_ID.fetch_add(1, Ordering::Relaxed),
                frames: arc_frames,
                info: dimensions,
            };
            Ok(Box::new(AnimationRenderedView {
                sequence,
                player: Player::default(),
                texture: None,
                zoom: 1.0_f32,
                pan: Vec2::ZERO,
                white: None,
                format_tag,
                truncated_frames: limited,
                total_duration,
                display_name: input.display_name.clone(),
            }))
        }
    }

    struct AnimationRenderedView {
        sequence: Sequence,
        player: Player,
        texture: Option<egui::TextureHandle>,
        zoom: f32,
        pan: Vec2,
        white: Option<bool>,
        format_tag: &'static str,
        truncated_frames: bool,
        total_duration: Duration,
        display_name: String,
    }

    impl RenderedView for AnimationRenderedView {
        fn renderer_id(&self) -> &str {
            "builtin.animation"
        }

        fn label(&self) -> &str {
            "Animation"
        }

        fn capabilities(&self) -> ViewCapabilities {
            ViewCapabilities {
                searchable: false,
                copyable: true,
                zoomable: true,
                wrappable: false,
            }
        }

        fn has_own_hud(&self) -> bool {
            true
        }

        fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
            match cmd {
                ViewCommand::ResetZoom => {
                    self.zoom = 1.0_f32;
                    self.pan = Vec2::ZERO;
                }
                ViewCommand::Copy => {
                    ctx.copy_text(format!(
                        "{} · {} · {} · {} frames · {:.2}s loop",
                        self.display_name,
                        self.format_tag,
                        self.sequence.info,
                        self.sequence.frames.len(),
                        self.total_duration.as_secs_f64(),
                    ));
                }
                ViewCommand::Find(_) | ViewCommand::ToggleWrap => {}
            }
        }

        fn metadata_chips(&self) -> Vec<MetadataChip> {
            let mut chips = vec![
                MetadataChip::tinted(self.format_tag, theme::ACCENT),
                MetadataChip::plain(self.sequence.info.clone()),
                MetadataChip::plain(format!("{} frames", self.sequence.frames.len())),
                MetadataChip::plain(format!("{:.2}s loop", self.total_duration.as_secs_f64())),
            ];
            if self.truncated_frames {
                chips.push(MetadataChip::tinted("Frame cap", chrome_kit::AMBER_TONE));
            }
            chips
        }

        fn truncation_notice(&self) -> Option<String> {
            if self.truncated_frames {
                Some(format!(
                    "Animation truncated at {} frames (96 MiB / 1,200-frame decode cap) — trailing frames are omitted.",
                    self.sequence.frames.len(),
                ))
            } else {
                None
            }
        }

        fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
            if self.truncated_frames && !shell::shell_truncation_banner_active(ui.ctx()) {
                if let Some(msg) = self.truncation_notice() {
                    chrome_kit::amber_notice_banner(ui, &msg);
                }
            }
            let default_white = !ui.visuals().dark_mode;
            let mut white = self.white.unwrap_or(default_white);
            self.sequence.ui(
                ui,
                &mut self.player,
                &mut self.texture,
                &mut self.zoom,
                &mut self.pan,
                &mut white,
            );
            if white != self.white.unwrap_or(default_white) {
                self.white = Some(white);
            }
        }
    }
}
