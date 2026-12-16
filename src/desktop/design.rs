//! Studio surfaces and persona visual instruments shared by the launcher and workspace.
use super::theme::{self, Icon};
use eframe::egui::{self, Align, Color32, FontFamily, FontId, Pos2, Rect, RichText, Stroke, Ui};
use std::{
    cell::RefCell,
    sync::{Arc, OnceLock},
};

fn rich_with_font(text: String, size: f32, family: FontFamily) -> RichText {
    RichText::new(text).font(FontId::new(size, family))
}

pub fn display(text: impl Into<String>, size: f32) -> RichText {
    rich_with_font(text.into(), size, theme::font_display())
}

pub fn display_italic(text: impl Into<String>, size: f32) -> RichText {
    rich_with_font(text.into(), size, theme::font_display_italic())
}

pub fn medium(text: impl Into<String>, size: f32) -> RichText {
    rich_with_font(text.into(), size, theme::font_medium())
}

pub fn semibold(text: impl Into<String>, size: f32) -> RichText {
    rich_with_font(text.into(), size, theme::font_semibold())
}

pub fn italic(text: impl Into<String>, size: f32) -> RichText {
    rich_with_font(text.into(), size, theme::font_italic())
}

pub fn mono_bold(text: impl Into<String>, size: f32) -> RichText {
    rich_with_font(text.into(), size, theme::font_mono_bold())
}

fn is_editorial_latin(c: char) -> bool {
    c.is_ascii()
        || matches!(
            c,
            '“' | '”' | '‘' | '’' | '—' | '–' | '…' | '·' | '•' | '×' | '÷' | '°' | '−'
                | 'À'..='Ö'
                | 'Ø'..='ö'
                | 'ø'..='ÿ'
        )
}

pub fn is_display_safe(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.starts_with(['$', '~', '+', '-']) {
        return false;
    }

    let mut has_whitespace = false;
    let mut underscores = 0usize;
    let mut non_ws_chars = 0usize;
    let mut digit_chars = 0usize;
    let mut run_len = 0usize;
    let mut run_has_digit = false;
    let mut run_has_alpha = false;
    let bytes = text.as_bytes();

    for (i, ch) in text.char_indices() {
        if !is_editorial_latin(ch) {
            return false;
        }
        if ch.is_ascii_alphanumeric() {
            run_len += 1;
            if ch.is_ascii_digit() {
                run_has_digit = true;
            } else {
                run_has_alpha = true;
            }
            if run_len >= 8 && run_has_digit && run_has_alpha {
                return false;
            }
        } else {
            run_len = 0;
            run_has_digit = false;
            run_has_alpha = false;
        }

        if ch.is_ascii_whitespace() {
            has_whitespace = true;
            continue;
        }
        non_ws_chars += 1;
        if ch.is_ascii_digit() {
            digit_chars += 1;
        }

        match ch {
            '`' | '{' | '}' | '[' | ']' | '<' | '>' | '\\' | '|' | '~' | '^' | ';' | '%' | '/'
            | '@' | '=' | '(' => {
                return false;
            }
            '_' => {
                underscores += 1;
                if underscores >= 2 {
                    return false;
                }
            }
            '.' => {
                if bytes.get(i + 1).is_some_and(u8::is_ascii_alphanumeric) {
                    return false;
                }
            }
            '#' => {
                if text[i + 1..]
                    .bytes()
                    .take_while(u8::is_ascii_hexdigit)
                    .count()
                    >= 4
                {
                    return false;
                }
            }
            ':' => {
                if bytes.get(i + 1) == Some(&b':') {
                    return false;
                }
            }
            '-' => {
                if bytes.get(i + 1) == Some(&b'>') {
                    return false;
                }
                if i > 0
                    && i + 1 < bytes.len()
                    && bytes[i - 1].is_ascii_alphanumeric()
                    && bytes[i + 1].is_ascii_alphanumeric()
                {
                    return false;
                }
            }
            _ => {}
        }
    }

    if underscores > 0 && !has_whitespace {
        return false;
    }
    if non_ws_chars > 0 && digit_chars.saturating_mul(5) >= non_ws_chars.saturating_mul(2) {
        return false;
    }
    true
}

fn safe_display_inner(text: String, size: f32, color: Color32) -> RichText {
    if size >= 22.0_f32 && is_display_safe(&text) {
        rich_with_font(text, size, theme::font_display()).color(color)
    } else {
        let fallback_size = if size.is_finite() {
            (size * 0.88_f32).clamp(13.0_f32, size.max(13.0_f32))
        } else {
            13.0_f32
        };
        semibold(text, fallback_size).color(color)
    }
}

/// Editorial display serif (`Instrument Serif`) for clean Latin titles at `>= 22pt`,
/// gracefully falling back to Inter SemiBold at smaller sizes or for non-Latin,
/// slug/path/hash, or telemetry strings.
pub fn safe_display(text: impl Into<String>, size: f32, color: egui::Color32) -> egui::RichText {
    safe_display_inner(text.into(), size, color)
}

fn safe_display_italic_inner(text: String, size: f32, color: Color32) -> RichText {
    if size >= 18.0_f32 && is_display_safe(&text) {
        display_italic(text, size).color(color)
    } else {
        let fallback_size = if size.is_finite() {
            (size * 0.88_f32).clamp(13.0_f32, size.max(13.0_f32))
        } else {
            13.0_f32
        };
        italic(text, fallback_size).color(color)
    }
}

/// Editorial display italic (`Instrument Serif Italic`) for clean Latin text at `>= 18pt`,
/// gracefully falling back to `Inter Italic` at smaller sizes or for non-Latin/code strings.
pub fn safe_display_italic(
    text: impl Into<String>,
    size: f32,
    color: Color32,
) -> RichText {
    safe_display_italic_inner(text.into(), size, color)
}

pub fn caption(text: &str, color: Color32) -> RichText {
    RichText::new(text.to_uppercase())
        .font(FontId::new(11.0_f32, FontFamily::Monospace))
        .extra_letter_spacing(1.05_f32)
        .color(color)
}

pub fn page_frame(ctx: &egui::Context, margin: i8) -> egui::Frame {
    egui::Frame::new()
        .fill(theme::Palette::new(ctx.style().visuals.dark_mode).canvas)
        .inner_margin(egui::Margin::same(margin))
}

pub fn action_at_right(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ui.with_layout(egui::Layout::right_to_left(Align::Center), add);
}

pub fn file_stamp(ui: &Ui, rect: Rect, extension: &str) {
    let p = theme::palette(ui);
    let trimmed = extension.trim();
    let mut pres = crate::desktop::renderers::probe_path(trimmed, None);
    // Preserve backwards compatibility for callers passing a bare extension (e.g. `"rs"`, `"sqlite"`).
    if pres.tag == "FILE"
        && !trimmed.is_empty()
        && !trimmed.contains('.')
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
    {
        let dotted = format!("_.{trimmed}");
        let probed_ext = crate::desktop::renderers::probe_path(&dotted, None);
        if probed_ext.tag != "FILE" {
            pres = probed_ext;
        }
    }

    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let base_lower = base.to_ascii_lowercase();
    let (mark, hue): (String, Color32) = if pres.tag != "FILE" {
        let tag = match pres.tag {
            "SQLITE" => "DB",
            other => other,
        };
        (tag.to_owned(), pres.color)
    } else if matches!(
        base_lower.as_str(),
        "makefile" | "gnumakefile" | "justfile" | "rakefile" | "cmakelists"
    ) {
        (
            "MAKE".to_owned(),
            crate::desktop::renderers::probe_path("Makefile", None).color,
        )
    } else if matches!(
        base_lower.as_str(),
        "bashrc"
            | "zshrc"
            | "profile"
            | ".bashrc"
            | ".zshrc"
            | ".profile"
            | ".bash_profile"
            | ".zprofile"
            | "configure"
            | "gradlew"
            | "mvnw"
            | "entrypoint"
    ) {
        (
            "SH".to_owned(),
            crate::desktop::renderers::probe_path("_.sh", None).color,
        )
    } else if matches!(
        base_lower.as_str(),
        "changelog"
            | "todo"
            | "notes"
            | "authors"
            | "contributors"
            | "install"
            | "news"
            | "readme"
            | "license"
            | "licence"
            | "copying"
            | "notice"
    ) {
        (
            "TXT".to_owned(),
            crate::desktop::renderers::probe_path("_.txt", None).color,
        )
    } else if let Some((_, raw_ext)) = base.rsplit_once('.') {
        let cleaned: String = raw_ext
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(5)
            .flat_map(char::to_uppercase)
            .collect();
        if cleaned.is_empty() {
            ("BIN".to_owned(), pres.color)
        } else {
            (cleaned, pres.color)
        }
    } else {
        ("BIN".to_owned(), pres.color)
    };

    let fill = p
        .panel
        .lerp_to_gamma(hue, if ui.visuals().dark_mode { 0.30 } else { 0.17 });
    let color = p.ink_on(hue, fill);
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    painter.rect_filled(rect, 6, fill);
    let size = if mark.len() >= 5 {
        (rect.width() / (mark.len() as f32 * 0.68 + 0.6)).clamp(7.0, 9.5)
    } else {
        (rect.width() / (mark.len() as f32 * 0.7 + 1.0)).clamp(8.5, 13.0)
    };
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        mark,
        FontId::monospace(size),
        color,
    );
}

/// Canonical 12-axis behavioral inclination order matching `FeatureContract::standard()`.
pub const CANONICAL_AXES: [&str; 12] = [
    "exploration",
    "verification",
    "clarification",
    "collaboration",
    "challenge",
    "revision",
    "integration",
    "persistence",
    "initiative",
    "warmth",
    "assertiveness",
    "detail",
];

/// Generative optical-astrolabe specification for a persona sigil.
/// When `inclinations` is `None`, the sigil renders a deterministic
/// faceted geometric seed crystal (no monogram letters).
#[derive(Clone, Copy, Debug)]
pub struct PersonaSigilSpec {
    pub inclinations: Option<[f32; 12]>,
    pub baseline: Option<[f32; 12]>,
    pub epoch: u64,
    pub vad: Option<[f32; 3]>,
    pub contextual: bool,
    pub active: bool,
    pub seed: u32,
}

impl PersonaSigilSpec {
    pub fn seeded(label: &str) -> Self {
        Self {
            inclinations: None,
            baseline: None,
            epoch: 0,
            vad: None,
            contextual: false,
            active: false,
            seed: sigil_seed(label),
        }
    }
}

/// Deterministic FNV-1a + Murmur3 avalanche seed so neighboring names disperse cleanly.
fn sigil_seed(label: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for byte in label.as_bytes() {
        h ^= u32::from(*byte);
        h = h.wrapping_mul(0x0100_0193);
    }
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SigilLod {
    Micro,
    Compact,
    Standard,
    Portrait,
}

impl SigilLod {
    fn from_size(size: f32) -> Self {
        if size < 22.0_f32 {
            Self::Micro
        } else if size < 34.0_f32 {
            Self::Compact
        } else if size < 46.0_f32 {
            Self::Standard
        } else {
            Self::Portrait
        }
    }
}

fn next_prng(state: &mut u32) -> f32 {
    let mut x = *state;
    if x == 0 {
        x = 0x9e37_79b9;
    }
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    ((x >> 8) as f32) / 16_777_216.0_f32
}

fn paint_arc(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    start_angle: f32,
    end_angle: f32,
    segments: usize,
    stroke: Stroke,
) {
    let steps = segments.max(2);
    let mut pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let t = (i as f32) / (steps as f32);
        let a = start_angle + (end_angle - start_angle) * t;
        pts.push(center + egui::vec2(a.cos() * radius, a.sin() * radius));
    }
    painter.add(egui::Shape::line(pts, stroke));
}

fn paint_dotted_ring(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    dashes: usize,
    fill_ratio: f32,
    stroke: Stroke,
) {
    let count = dashes.max(6);
    let step = std::f32::consts::TAU / (count as f32);
    let span = step * fill_ratio.clamp(0.15_f32, 0.75_f32);
    for i in 0..count {
        let a0 = (i as f32) * step - std::f32::consts::FRAC_PI_2;
        let a1 = a0 + span;
        let p0 = center + egui::vec2(a0.cos() * radius, a0.sin() * radius);
        let p1 = center + egui::vec2(a1.cos() * radius, a1.sin() * radius);
        painter.line_segment([p0, p1], stroke);
    }
}

fn paint_orbital_pearl(
    painter: &egui::Painter,
    pos: Pos2,
    radius: f32,
    fill: Color32,
    plinth: Color32,
    dark: bool,
    glint: bool,
) {
    painter.circle_filled(pos, radius + 0.85_f32, plinth.gamma_multiply(0.82_f32));
    painter.circle_filled(pos, radius, fill);
    if glint {
        let spec_pos = pos + egui::vec2(radius * 0.28_f32, -radius * 0.28_f32);
        painter.circle_filled(
            spec_pos,
            (radius * 0.38_f32).max(0.65_f32),
            if dark {
                Color32::from_rgb(255, 253, 247)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 225)
            },
        );
    }
}

fn crystal_facet_color(
    shadow: Color32,
    mid: Color32,
    highlight: Color32,
    shade: f32,
    alpha: f32,
) -> Color32 {
    let t = shade.clamp(0.0_f32, 1.0_f32);
    let base = if t < 0.5_f32 {
        shadow.lerp_to_gamma(mid, t * 2.0_f32)
    } else {
        mid.lerp_to_gamma(highlight, (t - 0.5_f32) * 2.0_f32)
    };
    base.gamma_multiply(alpha)
}

fn vernier_trig_24() -> &'static [(f32, f32); 24] {
    static LUT: OnceLock<[(f32, f32); 24]> = OnceLock::new();
    LUT.get_or_init(|| {
        let step = std::f32::consts::TAU / 24.0_f32;
        std::array::from_fn(|k| {
            let a = (k as f32) * step - std::f32::consts::FRAC_PI_2;
            (a.cos(), a.sin())
        })
    })
}

fn vernier_trig_36() -> &'static [(f32, f32); 36] {
    static LUT: OnceLock<[(f32, f32); 36]> = OnceLock::new();
    LUT.get_or_init(|| {
        let step = std::f32::consts::TAU / 36.0_f32;
        std::array::from_fn(|k| {
            let a = (k as f32) * step - std::f32::consts::FRAC_PI_2;
            (a.cos(), a.sin())
        })
    })
}

fn crystal_star_points(
    center: Pos2,
    crystal_r: f32,
    vals: &[f32; 12],
    valley_factor: f32,
) -> [Pos2; 24] {
    let mut apex_r = [0.0_f32; 12];
    for (k, slot) in apex_r.iter_mut().enumerate() {
        let v = if vals[k].is_finite() {
            vals[k].clamp(-1.0_f32, 1.0_f32)
        } else {
            0.0_f32
        };
        let norm = (v + 1.0_f32) * 0.5_f32;
        *slot = crystal_r * (0.24_f32 + 0.76_f32 * norm.powf(1.12_f32));
    }
    let mut pts = [center; 24];
    let trig = vernier_trig_24();
    for k in 0..12 {
        let (ca, sa) = trig[k * 2];
        let r_a = apex_r[k];
        pts[k * 2] = center + egui::vec2(ca * r_a, sa * r_a);

        let (cv, sv) = trig[k * 2 + 1];
        let avg = 0.5_f32 * (apex_r[k] + apex_r[(k + 1) % 12]);
        let r_v = (avg * valley_factor).max(crystal_r * 0.18_f32);
        pts[k * 2 + 1] = center + egui::vec2(cv * r_v, sv * r_v);
    }
    pts
}

fn vad_aura_color(valence: f32, base_color: Color32, p: theme::Palette, dark: bool) -> Color32 {
    let warm = if dark {
        Color32::from_rgb(246, 198, 108)
    } else {
        p.ink(Color32::from_rgb(176, 114, 24))
    };
    let cool = if dark {
        Color32::from_rgb(112, 168, 236)
    } else {
        p.ink(Color32::from_rgb(56, 98, 174))
    };
    let neutral = if dark {
        base_color.lerp_to_gamma(Color32::from_rgb(236, 230, 218), 0.36_f32)
    } else {
        p.ink(base_color).lerp_to_gamma(Color32::from_rgb(138, 146, 142), 0.34_f32)
    };
    let t = (valence.abs() * 1.15_f32).clamp(0.0_f32, 1.0_f32);
    let pole = if valence >= 0.0_f32 { warm } else { cool };
    neutral.lerp_to_gamma(pole, t)
}

/// "The Optical Astrolabe" — a generative, trait-driven persona identity instrument.
/// Renders four automatic LOD tiers across micro badges through portrait studies:
/// 1. Recessed optical squircle housing, outer calibration vernier ticks & warm specular rim
/// 2. Real-data-only VAD Emotional Aura Halo when finite contextual VAD is recorded
/// 3. 25-vertex studio-lit refractive character crystal (or deterministic seed constellation)
/// 4. Orbital epoch astrolabe bezel with swept growth arcs, constellation pearls & live halo
pub fn persona_sigil(ui: &Ui, rect: Rect, _label: &str, color: Color32, spec: &PersonaSigilSpec) {
    let size = rect.width().min(rect.height());
    if !(size.is_finite() && size > 1.0_f32) {
        return;
    }
    let clip = ui.painter().clip_rect().intersect(rect);
    if !(clip.width() > 0.0_f32 && clip.height() > 0.0_f32) {
        return;
    }

    let lod = SigilLod::from_size(size);
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let ink = p.ink(color);
    let center = rect.center();
    let radius = (size * 0.22_f32).round().clamp(3.0_f32, 16.0_f32) as u8;
    let painter = ui.painter().with_clip_rect(clip);

    // Strictly real-data-only finite VAD (never fabricated when absent or non-finite).
    let finite_vad = spec
        .vad
        .filter(|[v, a, d]| v.is_finite() && a.is_finite() && d.is_finite())
        .map(|[v, a, d]| {
            [
                v.clamp(-1.0_f32, 1.0_f32),
                a.clamp(-1.0_f32, 1.0_f32),
                d.clamp(-1.0_f32, 1.0_f32),
            ]
        });

    // Dominant axis angle (drives epoch pearl alignment and arousal corona symmetry).
    let dom_idx = if let Some(vals) = spec.inclinations {
        let mut best_i = 0usize;
        let mut best_v = f32::NEG_INFINITY;
        for (i, &raw) in vals.iter().enumerate() {
            let v = if raw.is_finite() { raw } else { -2.0_f32 };
            if v > best_v {
                best_v = v;
                best_i = i;
            }
        }
        best_i
    } else {
        (spec.seed as usize) % 12
    };
    let dom_angle = std::f32::consts::TAU * (dom_idx as f32) / 12.0_f32 - std::f32::consts::FRAC_PI_2;

    // Layer 1: Squircle optical housing + warm specular bevel + recessed circular aperture well.
    let housing = p
        .panel
        .lerp_to_gamma(color, if dark { 0.12_f32 } else { 0.08_f32 });
    painter.rect_filled(rect, radius, housing);

    if size >= 24.0_f32 {
        let inset = (f32::from(radius) * 0.72_f32).max(2.0_f32);
        let x0 = rect.left() + inset;
        let x1 = rect.right() - inset;
        let warm_top = if dark {
            Color32::from_rgba_unmultiplied(255, 243, 218, 46)
        } else {
            Color32::from_rgba_unmultiplied(255, 253, 246, 215)
        };
        if x1 > x0 {
            painter.line_segment(
                [
                    egui::pos2(x0, rect.top() + 1.0_f32),
                    egui::pos2(x1, rect.top() + 1.0_f32),
                ],
                Stroke::new(1.0_f32, warm_top),
            );
        }
        // Subtle upper-right side catchlight echoing the studio keylight direction.
        if size >= 34.0_f32 {
            let y0 = rect.top() + inset;
            let y1 = (rect.center().y - size * 0.05_f32).max(y0);
            if y1 > y0 {
                painter.line_segment(
                    [
                        egui::pos2(rect.right() - 1.0_f32, y0),
                        egui::pos2(rect.right() - 1.0_f32, y1),
                    ],
                    Stroke::new(
                        0.85_f32,
                        if dark {
                            Color32::from_rgba_unmultiplied(255, 236, 198, 30)
                        } else {
                            Color32::from_rgba_unmultiplied(255, 252, 244, 155)
                        },
                    ),
                );
            }
        }
    }

    if size >= 20.0_f32 {
        let mut bezel = if spec.active {
            ink.gamma_multiply(if dark { 0.76_f32 } else { 0.66_f32 })
        } else {
            housing.lerp_to_gamma(ink, if dark { 0.30_f32 } else { 0.24_f32 })
        };
        if !spec.active && size >= 24.0_f32 {
            if let Some([v, a, _]) = finite_vad {
                let aura_col = vad_aura_color(v, color, p, dark);
                let glaze = (0.20_f32 + 0.18_f32 * v.abs().max(a.abs())).clamp(0.20_f32, 0.38_f32);
                bezel = bezel.lerp_to_gamma(aura_col, glaze);
            }
        }
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, bezel),
            egui::StrokeKind::Inside,
        );
    }

    let well_r = size
        * match lod {
            SigilLod::Micro => 0.43_f32,
            SigilLod::Compact => 0.405_f32,
            SigilLod::Standard => 0.395_f32,
            SigilLod::Portrait => 0.390_f32,
        };
    let plinth = p
        .plinth
        .lerp_to_gamma(color, if dark { 0.05_f32 } else { 0.04_f32 });
    painter.circle_filled(center, well_r, plinth);

    // Outer calibration vernier bezel scale (machined watchmaker divisions outside well_r).
    // Strictly LOD-gated at `size >= 36.0_f32` and bounded inside `radius <= 0.475 * size`.
    if size >= 36.0_f32 {
        let max_outer_r = (size * 0.475_f32)
            .min(size * 0.5_f32 - 1.45_f32)
            .max(well_r + 0.8_f32);
        let channel_span = (max_outer_r - well_r).max(0.0_f32);
        if channel_span >= 0.85_f32 {
            let tick_r0 = (well_r + 0.55_f32).min(max_outer_r - 0.35_f32);
            let cardinal_col = if dark {
                p.amber
                    .lerp_to_gamma(Color32::from_rgb(248, 240, 224), 0.52_f32)
                    .gamma_multiply(0.74_f32)
            } else {
                p.muted
                    .lerp_to_gamma(p.amber, 0.32_f32)
                    .gamma_multiply(0.76_f32)
            };
            let major_col = p
                .muted
                .gamma_multiply(if dark { 0.48_f32 } else { 0.50_f32 });
            let minor_col = p
                .hairline
                .lerp_to_gamma(p.muted, 0.36_f32)
                .gamma_multiply(if dark { 0.58_f32 } else { 0.56_f32 });

            let trig: &[(f32, f32)] = match lod {
                SigilLod::Micro | SigilLod::Compact => &[],
                SigilLod::Standard => &vernier_trig_24()[..],
                SigilLod::Portrait => &vernier_trig_36()[..],
            };
            if lod == SigilLod::Portrait {
                let channel_r = (well_r + channel_span * 0.52_f32).min(max_outer_r - 0.7_f32);
                painter.circle_stroke(
                    center,
                    channel_r,
                    Stroke::new(
                        0.6_f32,
                        p.hairline.gamma_multiply(if dark { 0.62_f32 } else { 0.54_f32 }),
                    ),
                );
            }
            if !trig.is_empty() {
                let divisions = trig.len();
                let cardinal_mod = divisions / 4;
                let major_mod = divisions / 12;
                for (k, &(ca, sa)) in trig.iter().enumerate() {
                    let is_cardinal = k % cardinal_mod == 0;
                    let is_major = k % major_mod == 0;
                    let (len_frac, width, col) = if is_cardinal {
                        (
                            0.88_f32,
                            if lod == SigilLod::Portrait {
                                1.05_f32
                            } else {
                                0.85_f32
                            },
                            cardinal_col,
                        )
                    } else if is_major {
                        (
                            0.64_f32,
                            if lod == SigilLod::Portrait {
                                0.8_f32
                            } else {
                                0.7_f32
                            },
                            major_col,
                        )
                    } else {
                        (0.40_f32, 0.6_f32, minor_col)
                    };
                    let tick_r1 = (tick_r0 + (max_outer_r - tick_r0) * len_frac).min(max_outer_r);
                    if tick_r1 > tick_r0 + 0.25_f32 {
                        let p0 = center + egui::vec2(ca * tick_r0, sa * tick_r0);
                        let p1 = center + egui::vec2(ca * tick_r1, sa * tick_r1);
                        painter.line_segment([p0, p1], Stroke::new(width, col));
                    }
                }
            }
            if lod == SigilLod::Portrait {
                // Warm 12-o'clock index pip for instant astrolabe orientation.
                let pip_r = (well_r + channel_span * 0.92_f32).min(max_outer_r);
                let north = center + egui::vec2(0.0_f32, -pip_r);
                painter.circle_filled(north, 1.05_f32, cardinal_col);

                // Dominant-axis cardinal vernier ticks derived strictly from the persona's
                // top 2 strongest `|inclination|` values for an unmistakable trait silhouette.
                if let Some(vals) = spec.inclinations {
                    let mut by_mag: [(usize, f32, f32); 12] = std::array::from_fn(|i| {
                        let raw = vals[i];
                        let clamped = if raw.is_finite() {
                            raw.clamp(-1.0_f32, 1.0_f32)
                        } else {
                            0.0_f32
                        };
                        (i, clamped.abs(), clamped)
                    });
                    by_mag.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    let trig24 = vernier_trig_24();
                    for (rank, &(axis_idx, mag, signed_val)) in by_mag.iter().take(2).enumerate() {
                        if mag <= 0.08_f32 {
                            continue;
                        }
                        let (ca, sa) = trig24[axis_idx * 2];
                        let tick_col = if rank == 0 {
                            if dark {
                                color
                                    .lerp_to_gamma(p.amber, 0.32_f32)
                                    .gamma_multiply(0.92_f32)
                            } else {
                                ink.lerp_to_gamma(p.amber, 0.22_f32)
                                    .gamma_multiply(0.88_f32)
                            }
                        } else if signed_val >= 0.0_f32 {
                            ink.gamma_multiply(if dark { 0.72_f32 } else { 0.68_f32 })
                        } else {
                            p.muted
                                .lerp_to_gamma(ink, 0.45_f32)
                                .gamma_multiply(0.72_f32)
                        };
                        let tick_w = if rank == 0 { 1.45_f32 } else { 1.10_f32 };
                        let r_in = (well_r + 0.25_f32).min(max_outer_r - 0.35_f32);
                        let r_out = (r_in + (max_outer_r - r_in) * (0.72_f32 + 0.28_f32 * mag))
                            .min(max_outer_r);
                        if r_out > r_in + 0.25_f32 {
                            let q0 = center + egui::vec2(ca * r_in, sa * r_in);
                            let q1 = center + egui::vec2(ca * r_out, sa * r_out);
                            painter.line_segment([q0, q1], Stroke::new(tick_w, tick_col));
                            if rank == 0 {
                                painter.circle_filled(q1, 1.15_f32, tick_col);
                            }
                        }
                    }
                }
            }
        }
    }

    if size >= 22.0_f32 {
        let well_rim = if dark {
            Color32::from_rgba_unmultiplied(0, 0, 0, 118)
        } else {
            p.hairline.lerp_to_gamma(p.muted, 0.26_f32)
        };
        painter.circle_stroke(center, well_r, Stroke::new(0.8_f32, well_rim));

        // Two-stage warm specular rim highlight along upper-right optical aperture bevel.
        let warm_outer = if dark {
            Color32::from_rgb(248, 214, 152).gamma_multiply(0.32_f32)
        } else {
            p.amber.gamma_multiply(0.28_f32)
        };
        paint_arc(
            &painter,
            center,
            (well_r + 0.2_f32).max(1.0_f32),
            -1.60_f32,
            -0.08_f32,
            if size >= 34.0_f32 { 16 } else { 10 },
            Stroke::new(
                match lod {
                    SigilLod::Micro => 0.8_f32,
                    SigilLod::Compact => 1.05_f32,
                    SigilLod::Standard => 1.35_f32,
                    SigilLod::Portrait => 1.75_f32,
                },
                warm_outer,
            ),
        );

        let warm_core = if dark {
            Color32::from_rgba_unmultiplied(255, 246, 224, if size >= 34.0_f32 { 128 } else { 96 })
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 252, 232)
        };
        paint_arc(
            &painter,
            center,
            (well_r - 0.65_f32).max(1.0_f32),
            -1.26_f32,
            -0.30_f32,
            if size >= 34.0_f32 { 14 } else { 8 },
            Stroke::new(
                match lod {
                    SigilLod::Micro => 0.7_f32,
                    SigilLod::Compact => 0.85_f32,
                    SigilLod::Standard => 1.05_f32,
                    SigilLod::Portrait => 1.30_f32,
                },
                warm_core,
            ),
        );

        // Delicate opposite cool bounce reflection on lower-left lens wall.
        if size >= 34.0_f32 {
            let cool_bounce = if dark {
                Color32::from_rgba_unmultiplied(184, 206, 236, 36)
            } else {
                p.hairline
                    .lerp_to_gamma(p.muted, 0.26_f32)
                    .gamma_multiply(0.55_f32)
            };
            paint_arc(
                &painter,
                center,
                (well_r - 0.65_f32).max(1.0_f32),
                1.76_f32,
                2.68_f32,
                10,
                Stroke::new(0.75_f32, cool_bounce),
            );
        }
    }

    // Real-data-only VAD Emotional Aura Halo (strictly hidden when spec.vad is None or non-finite).
    if let Some([valence, arousal, dominance]) = finite_vad {
        let aura_col = vad_aura_color(valence, color, p, dark);
        let valence_mag = valence.abs();
        let arousal_norm = (arousal + 1.0_f32) * 0.5_f32;
        let dom_norm = (dominance + 1.0_f32) * 0.5_f32;
        let intensity = (0.36_f32 + 0.44_f32 * valence_mag + 0.20_f32 * arousal.abs())
            .clamp(0.30_f32, 1.0_f32);

        // Soft 3-tier concentric radial emotional glow behind the crystal.
        let r_outer = well_r * (0.90_f32 + 0.05_f32 * arousal_norm);
        let r_mid = well_r * (0.74_f32 + 0.06_f32 * dom_norm);
        let r_inner = well_r * 0.52_f32;
        painter.circle_filled(
            center,
            r_outer,
            aura_col.gamma_multiply(intensity * if dark { 0.11_f32 } else { 0.09_f32 }),
        );
        painter.circle_filled(
            center,
            r_mid,
            aura_col.gamma_multiply(intensity * if dark { 0.13_f32 } else { 0.10_f32 }),
        );
        painter.circle_filled(
            center,
            r_inner,
            aura_col.gamma_multiply(intensity * if dark { 0.10_f32 } else { 0.07_f32 }),
        );

        // Calibrated emotional corona ring (dominance modulates boundary firmness).
        let corona_r = (well_r - (size * 0.028_f32).clamp(0.85_f32, 1.8_f32)).max(1.0_f32);
        let corona_w =
            (size * 0.028_f32 * (0.75_f32 + 0.65_f32 * dom_norm)).clamp(0.85_f32, 2.2_f32);
        painter.circle_stroke(
            center,
            corona_r,
            Stroke::new(
                corona_w,
                aura_col.gamma_multiply(intensity * if dark { 0.46_f32 } else { 0.42_f32 }),
            ),
        );

        // Arousal energy corona brackets (high activation) or calm mist ring (composed low arousal).
        if size >= 26.0_f32 && arousal > 0.18_f32 {
            let span = (0.34_f32 + 0.46_f32 * ((arousal - 0.18_f32) / 0.82_f32)).clamp(0.34_f32, 0.80_f32);
            let arc_r = (corona_r - 0.6_f32).max(1.0_f32);
            let arc_stroke = Stroke::new(
                if size >= 34.0_f32 { 1.35_f32 } else { 1.0_f32 },
                aura_col.gamma_multiply((0.52_f32 + 0.28_f32 * arousal).clamp(0.52_f32, 0.80_f32)),
            );
            paint_arc(
                &painter,
                center,
                arc_r,
                dom_angle - span * 0.5_f32,
                dom_angle + span * 0.5_f32,
                10,
                arc_stroke,
            );
            let opp = dom_angle + std::f32::consts::PI;
            paint_arc(
                &painter,
                center,
                arc_r,
                opp - span * 0.42_f32,
                opp + span * 0.42_f32,
                10,
                arc_stroke,
            );
        } else if size >= 34.0_f32 && arousal < -0.25_f32 {
            painter.circle_stroke(
                center,
                well_r * 0.68_f32,
                Stroke::new(
                    0.7_f32,
                    aura_col.gamma_multiply(if dark { 0.24_f32 } else { 0.22_f32 }),
                ),
            );
        }
    }

    // Calm active breathing halo (2.2 rad/s, 83ms / 12 Hz cadence — strictly 0Hz when inactive).
    if spec.active {
        let t = ui.input(|i| i.time);
        let phase = ((t * 2.2_f64).sin() as f32) * 0.5_f32 + 0.5_f32;
        ui.ctx()
            .request_repaint_after(calm_animation_interval(83));
        let aura_alpha = (0.12_f32 + 0.16_f32 * phase) * if dark { 1.0_f32 } else { 0.80_f32 };
        let aura_r = well_r * (0.94_f32 + 0.05_f32 * phase);
        painter.circle_stroke(
            center,
            aura_r,
            Stroke::new(
                if size >= 34.0_f32 { 2.4_f32 } else { 1.45_f32 },
                ink.gamma_multiply(aura_alpha),
            ),
        );
        painter.circle_stroke(
            center,
            well_r,
            Stroke::new(
                if size >= 34.0_f32 { 1.15_f32 } else { 0.9_f32 },
                ink.gamma_multiply(0.28_f32 + 0.30_f32 * phase),
            ),
        );
    }

    // Layer 3 (under-track): Orbital Epoch Astrolabe tracks & swept growth arc (`size >= 22`).
    let orbit_r = well_r
        * match lod {
            SigilLod::Micro => 0.90_f32,
            SigilLod::Compact => 0.90_f32,
            SigilLod::Standard => 0.89_f32,
            SigilLod::Portrait => 0.885_f32,
        };
    let mut epoch_pearls: Vec<(Pos2, f32, Color32, bool)> = Vec::new();
    if size >= 22.0_f32 {
        let pearl_lead = if dark {
            color.lerp_to_gamma(Color32::from_rgb(255, 248, 234), 0.50_f32)
        } else {
            ink
        };
        let growth_hue = p.amber.lerp_to_gamma(ink, 0.35_f32);
        let base_pearl_r = (size * 0.044_f32).clamp(1.35_f32, 3.1_f32);
        let inner_track_r = orbit_r - (size * 0.042_f32).clamp(1.4_f32, 3.1_f32);

        match spec.epoch {
            0 => {
                paint_dotted_ring(
                    &painter,
                    center,
                    orbit_r,
                    if size >= 34.0_f32 { 24 } else { 16 },
                    0.42_f32,
                    Stroke::new(
                        0.85_f32,
                        p.muted.gamma_multiply(if dark { 0.42_f32 } else { 0.48_f32 }),
                    ),
                );
            }
            1 => {
                painter.circle_stroke(
                    center,
                    orbit_r,
                    Stroke::new(
                        0.9_f32,
                        ink.gamma_multiply(if dark { 0.38_f32 } else { 0.34_f32 }),
                    ),
                );
                let pos = center + egui::vec2(dom_angle.cos() * orbit_r, dom_angle.sin() * orbit_r);
                epoch_pearls.push((pos, base_pearl_r, pearl_lead, size >= 34.0_f32));
            }
            2 => {
                painter.circle_stroke(
                    center,
                    orbit_r,
                    Stroke::new(
                        0.85_f32,
                        ink.gamma_multiply(if dark { 0.34_f32 } else { 0.30_f32 }),
                    ),
                );
                painter.circle_stroke(
                    center,
                    inner_track_r,
                    Stroke::new(0.65_f32, p.hairline.gamma_multiply(0.80_f32)),
                );
                let sweep = 1.85_f32;
                let a0 = dom_angle - sweep;
                paint_arc(
                    &painter,
                    center,
                    orbit_r,
                    a0,
                    dom_angle,
                    18,
                    Stroke::new(if size >= 34.0_f32 { 1.45_f32 } else { 1.1_f32 }, growth_hue),
                );
                let p_old = center + egui::vec2(a0.cos() * orbit_r, a0.sin() * orbit_r);
                let p_new =
                    center + egui::vec2(dom_angle.cos() * orbit_r, dom_angle.sin() * orbit_r);
                epoch_pearls.push((
                    p_old,
                    base_pearl_r * 0.78_f32,
                    p.amber.gamma_multiply(0.86_f32),
                    false,
                ));
                epoch_pearls.push((
                    p_new,
                    base_pearl_r * 1.08_f32,
                    p.amber.lerp_to_gamma(pearl_lead, 0.35_f32),
                    size >= 34.0_f32,
                ));
            }
            epochs => {
                painter.circle_stroke(
                    center,
                    orbit_r,
                    Stroke::new(
                        0.95_f32,
                        ink.gamma_multiply(if dark { 0.42_f32 } else { 0.36_f32 }),
                    ),
                );
                painter.circle_stroke(
                    center,
                    inner_track_r,
                    Stroke::new(0.7_f32, p.hairline.gamma_multiply(0.85_f32)),
                );
                if lod == SigilLod::Portrait {
                    let vernier_stroke = Stroke::new(0.65_f32, p.hairline.gamma_multiply(0.85_f32));
                    let trig = vernier_trig_24();
                    for k in 0..12 {
                        let (ca, sa) = trig[k * 2];
                        let q0 = center + egui::vec2(ca * inner_track_r, sa * inner_track_r);
                        let q1 = center + egui::vec2(ca * orbit_r, sa * orbit_r);
                        painter.line_segment([q0, q1], vernier_stroke);
                    }
                }
                let count = (epochs as usize).min(6);
                let sweep = (1.85_f32 + 0.42_f32 * ((count - 2) as f32)).min(3.75_f32);
                let start_a = dom_angle - sweep;
                paint_arc(
                    &painter,
                    center,
                    orbit_r,
                    start_a,
                    dom_angle,
                    24,
                    Stroke::new(
                        if size >= 34.0_f32 { 1.55_f32 } else { 1.15_f32 },
                        growth_hue,
                    ),
                );
                let denom = (count.saturating_sub(1)).max(1) as f32;
                for idx in 0..count {
                    let frac = (idx as f32) / denom;
                    let a = start_a + sweep * frac;
                    let pos = center + egui::vec2(a.cos() * orbit_r, a.sin() * orbit_r);
                    let newest = idx + 1 == count;
                    let pr = base_pearl_r * (0.64_f32 + 0.48_f32 * frac);
                    let col = if newest {
                        p.amber.lerp_to_gamma(pearl_lead, 0.35_f32)
                    } else {
                        ink.lerp_to_gamma(p.amber, 0.45_f32 + 0.45_f32 * frac)
                            .gamma_multiply(0.72_f32 + 0.25_f32 * frac)
                    };
                    epoch_pearls.push((pos, pr, col, newest && size >= 34.0_f32));
                }
            }
        }
    }

    // Studio upper-right sidelight direction.
    let light_x = 0.68_f32;
    let light_y = -0.73_f32;

    // Layer 2 (traits available) OR Layer 4 (fallback seed constellation).
    if let Some(vals) = spec.inclinations {
        let crystal_r = well_r
            * match lod {
                SigilLod::Micro => 0.88_f32,
                SigilLod::Compact => 0.78_f32,
                SigilLod::Standard => 0.76_f32,
                SigilLod::Portrait => 0.75_f32,
            };
        let (valence, arousal, dominance) = match finite_vad {
            Some([v, a, d]) => (v, a, d),
            None => (0.0_f32, 0.0_f32, 0.0_f32),
        };
        let has_vad = finite_vad.is_some();

        // Baseline ghost silhouette beneath live crystal when viewing contextual state.
        if spec.contextual && size >= 34.0_f32 {
            if let Some(base_vals) = spec.baseline {
                let base_pts = crystal_star_points(center, crystal_r, &base_vals, 0.64_f32);
                let mut ghost = egui::Mesh::default();
                let ghost_fill = p.muted.gamma_multiply(if dark { 0.07_f32 } else { 0.08_f32 });
                ghost.colored_vertex(center, ghost_fill);
                for &pt in &base_pts {
                    ghost.colored_vertex(pt, ghost_fill);
                }
                for j in 0u32..24 {
                    ghost.add_triangle(0, 1 + j, 1 + ((j + 1) % 24));
                }
                painter.add(ghost);
                painter.add(egui::Shape::closed_line(
                    base_pts.to_vec(),
                    Stroke::new(
                        0.85_f32,
                        p.muted.gamma_multiply(if dark { 0.44_f32 } else { 0.52_f32 }),
                    ),
                ));
            }
        }

        // Single 25-vertex, 24-triangle studio-lit refractive character crystal mesh.
        let valley_factor = (0.64_f32 - 0.16_f32 * arousal).clamp(0.46_f32, 0.80_f32);
        let pts = crystal_star_points(center, crystal_r, &vals, valley_factor);

        let shadow = if dark {
            p.plinth.lerp_to_gamma(color, 0.46_f32)
        } else {
            ink.lerp_to_gamma(Color32::from_rgb(28, 28, 30), 0.22_f32)
        };
        let mid = if dark {
            color
        } else {
            ink.lerp_to_gamma(color, 0.42_f32)
        };
        let highlight = if dark {
            color.lerp_to_gamma(Color32::from_rgb(255, 250, 240), 0.68_f32)
        } else {
            color.lerp_to_gamma(Color32::from_rgb(255, 252, 246), 0.54_f32)
        };

        let mut core_base = if dark {
            color.lerp_to_gamma(Color32::from_rgb(252, 249, 242), 0.48_f32)
        } else {
            color.lerp_to_gamma(Color32::from_rgb(255, 253, 248), 0.36_f32)
        };
        if has_vad {
            let vad_tint = if valence >= 0.0_f32 {
                Color32::from_rgb(248, 206, 134)
            } else {
                Color32::from_rgb(138, 178, 224)
            };
            core_base = core_base.lerp_to_gamma(vad_tint, valence.abs() * 0.38_f32);
        }

        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(center, core_base.gamma_multiply(0.94_f32));
        for (j, &pt) in pts.iter().enumerate() {
            let delta = pt - center;
            let len = delta.length().max(0.001_f32);
            let nx = delta.x / len;
            let ny = delta.y / len;
            let ndotl = (nx * light_x + ny * light_y).clamp(-1.0_f32, 1.0_f32);
            let lit = ndotl * 0.5_f32 + 0.5_f32;
            let is_apex = j % 2 == 0;
            let vertex_color = if is_apex {
                let raw = vals[j / 2];
                let norm = ((if raw.is_finite() {
                    raw.clamp(-1.0_f32, 1.0_f32)
                } else {
                    0.0_f32
                }) + 1.0_f32)
                    * 0.5_f32;
                let shade = (lit * 0.78_f32 + norm * 0.22_f32).clamp(0.0_f32, 1.0_f32);
                crystal_facet_color(shadow, mid, highlight, shade, 0.90_f32)
            } else {
                let shade = (lit * 0.56_f32).clamp(0.0_f32, 1.0_f32);
                crystal_facet_color(shadow, mid, highlight, shade, 0.78_f32)
            };
            mesh.colored_vertex(pt, vertex_color);
        }
        for j in 0u32..24 {
            mesh.add_triangle(0, 1 + j, 1 + ((j + 1) % 24));
        }
        painter.add(mesh);

        // Crisp refractive contour around the crystal perimeter.
        let rim_w = (size / 44.0_f32).clamp(0.75_f32, 1.45_f32);
        let rim_col = if dark {
            color.lerp_to_gamma(Color32::from_rgb(255, 251, 242), 0.36_f32)
        } else {
            ink.gamma_multiply(0.92_f32)
        };
        painter.add(egui::Shape::closed_line(pts.to_vec(), Stroke::new(rim_w, rim_col)));

        // Internal facet ridge hairlines + top-2 dominant sparkle tips (`size >= 34`).
        if size >= 34.0_f32 {
            let mut ranked: [(usize, f32); 12] = std::array::from_fn(|k| {
                let v = if vals[k].is_finite() {
                    vals[k].clamp(-1.0_f32, 1.0_f32)
                } else {
                    -2.0_f32
                };
                (k, v)
            });
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

            let ridge_stroke = Stroke::new(
                0.7_f32,
                if dark {
                    Color32::from_rgba_unmultiplied(255, 250, 240, 48)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 130)
                },
            );
            for &(axis_idx, val) in ranked.iter().take(3) {
                if val > 0.05_f32 {
                    painter.line_segment([center, pts[axis_idx * 2]], ridge_stroke);
                }
            }

            for (rank, &(axis_idx, val)) in ranked.iter().take(2).enumerate() {
                if val <= 0.15_f32 {
                    continue;
                }
                let tip = pts[axis_idx * 2];
                let halo_r = if rank == 0 {
                    (size * 0.055_f32).clamp(2.0_f32, 4.0_f32)
                } else {
                    (size * 0.042_f32).clamp(1.6_f32, 3.0_f32)
                };
                let dot_r = if rank == 0 {
                    (size * 0.028_f32).clamp(1.1_f32, 2.0_f32)
                } else {
                    (size * 0.022_f32).clamp(0.9_f32, 1.6_f32)
                };
                painter.circle_filled(tip, halo_r, color.gamma_multiply(0.26_f32));
                painter.circle_filled(
                    tip,
                    dot_r,
                    if dark {
                        Color32::from_rgb(255, 252, 245)
                    } else {
                        ink
                    },
                );
                if rank == 0 && lod == SigilLod::Portrait {
                    let glint_span = (size * 0.045_f32).clamp(2.2_f32, 3.6_f32);
                    let glint_col = if dark {
                        Color32::from_rgba_unmultiplied(255, 252, 244, 195)
                    } else {
                        ink.gamma_multiply(0.65_f32)
                    };
                    let glint_stroke = Stroke::new(0.8_f32, glint_col);
                    painter.line_segment(
                        [
                            tip - egui::vec2(glint_span, 0.0_f32),
                            tip + egui::vec2(glint_span, 0.0_f32),
                        ],
                        glint_stroke,
                    );
                    painter.line_segment(
                        [
                            tip - egui::vec2(0.0_f32, glint_span),
                            tip + egui::vec2(0.0_f32, glint_span),
                        ],
                        glint_stroke,
                    );
                }
            }
        }

        // Luminous VAD nucleus (scaled by dominance; hollow pinhole when dominance < -0.2).
        let base_nuc = (crystal_r * 0.16_f32).clamp(1.4_f32, 5.2_f32);
        let nuc_r = (base_nuc * (1.0_f32 + 0.38_f32 * dominance)).clamp(1.25_f32, 6.8_f32);
        let neutral_nuc = if dark {
            color.lerp_to_gamma(Color32::from_rgb(255, 251, 242), 0.72_f32)
        } else {
            ink.lerp_to_gamma(Color32::from_rgb(255, 253, 248), 0.45_f32)
        };
        let nuc_color = if has_vad {
            let shift = if valence >= 0.0_f32 {
                Color32::from_rgb(255, 224, 158)
            } else {
                Color32::from_rgb(168, 206, 246)
            };
            neutral_nuc.lerp_to_gamma(shift, valence.abs() * 0.68_f32)
        } else {
            neutral_nuc
        };
        if has_vad && dominance < -0.2_f32 {
            painter.circle_filled(center, nuc_r, nuc_color);
            painter.circle_filled(center, (nuc_r * 0.54_f32).max(0.85_f32), plinth);
        } else {
            painter.circle_filled(center, nuc_r, nuc_color);
            if size >= 34.0_f32 {
                painter.circle_filled(
                    center + egui::vec2(nuc_r * 0.28_f32, -nuc_r * 0.28_f32),
                    (nuc_r * 0.34_f32).max(0.65_f32),
                    if dark {
                        Color32::from_rgb(255, 253, 248)
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 215)
                    },
                );
            }
        }
    } else {
        // Layer 4: Pure deterministic faceted geometric Seed Crystal (zero monogram letters).
        let mut rng = spec.seed | 1;
        let lobes = 6 + ((spec.seed as usize) % 3); // 6, 7, or 8 crystal apices
        let crystal_r = well_r
            * match lod {
                SigilLod::Micro => 0.86_f32,
                SigilLod::Compact => 0.79_f32,
                SigilLod::Standard => 0.77_f32,
                SigilLod::Portrait => 0.76_f32,
            };
        let base_rot = next_prng(&mut rng) * std::f32::consts::TAU;
        let sector = std::f32::consts::TAU / (lobes as f32);
        let half_sector = sector * 0.5_f32;
        let mut apex_radii = Vec::with_capacity(lobes);
        let mut pts = Vec::with_capacity(lobes * 2);
        for i in 0..lobes {
            let r_a = crystal_r * (0.56_f32 + 0.44_f32 * next_prng(&mut rng));
            apex_radii.push(r_a);
            let a = base_rot + (i as f32) * sector;
            pts.push(center + egui::vec2(a.cos() * r_a, a.sin() * r_a));
            pts.push(center); // valley placeholder filled after all apices are sampled
        }
        let valley_ratio = 0.52_f32 + 0.14_f32 * next_prng(&mut rng);
        for i in 0..lobes {
            let avg = 0.5_f32 * (apex_radii[i] + apex_radii[(i + 1) % lobes]);
            let r_v = (avg * valley_ratio).max(crystal_r * 0.24_f32);
            let a_v = base_rot + (i as f32) * sector + half_sector;
            pts[i * 2 + 1] = center + egui::vec2(a_v.cos() * r_v, a_v.sin() * r_v);
        }

        // Studio-lit faceted crystal mesh matching Layer 2 refractive grammar.
        let shadow = if dark {
            p.plinth.lerp_to_gamma(color, 0.44_f32)
        } else {
            ink.lerp_to_gamma(Color32::from_rgb(30, 30, 32), 0.22_f32)
        };
        let mid = if dark {
            color
        } else {
            ink.lerp_to_gamma(color, 0.42_f32)
        };
        let highlight = if dark {
            color.lerp_to_gamma(Color32::from_rgb(255, 250, 240), 0.66_f32)
        } else {
            color.lerp_to_gamma(Color32::from_rgb(255, 252, 246), 0.52_f32)
        };
        let core_fill = if dark {
            color.lerp_to_gamma(Color32::from_rgb(252, 249, 242), 0.46_f32)
        } else {
            color.lerp_to_gamma(Color32::from_rgb(255, 253, 248), 0.34_f32)
        };
        let mut hull = egui::Mesh::default();
        hull.colored_vertex(center, core_fill.gamma_multiply(0.90_f32));
        for (j, &pt) in pts.iter().enumerate() {
            let delta = pt - center;
            let len = delta.length().max(0.001_f32);
            let ndotl =
                ((delta.x / len) * light_x + (delta.y / len) * light_y).clamp(-1.0_f32, 1.0_f32);
            let lit = ndotl * 0.5_f32 + 0.5_f32;
            let is_apex = j % 2 == 0;
            let shade = if is_apex {
                (lit * 0.80_f32 + 0.20_f32).clamp(0.0_f32, 1.0_f32)
            } else {
                (lit * 0.54_f32).clamp(0.0_f32, 1.0_f32)
            };
            let col = crystal_facet_color(
                shadow,
                mid,
                highlight,
                shade,
                if is_apex { 0.88_f32 } else { 0.72_f32 },
            );
            hull.colored_vertex(pt, col);
        }
        let n_u32 = pts.len() as u32;
        for j in 0..n_u32 {
            hull.add_triangle(0, 1 + j, 1 + ((j + 1) % n_u32));
        }
        painter.add(hull);

        // Refractive crystal perimeter + internal star ridges.
        let rim_w = (size / 46.0_f32).clamp(0.75_f32, 1.35_f32);
        let rim_col = if dark {
            color.lerp_to_gamma(Color32::from_rgb(255, 251, 242), 0.34_f32)
        } else {
            ink.gamma_multiply(0.88_f32)
        };
        painter.add(egui::Shape::closed_line(pts.clone(), Stroke::new(rim_w, rim_col)));

        if size >= 24.0_f32 {
            let ridge_stroke = Stroke::new(
                0.7_f32,
                if dark {
                    Color32::from_rgba_unmultiplied(255, 250, 240, 44)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 120)
                },
            );
            for i in 0..lobes {
                painter.line_segment([center, pts[i * 2]], ridge_stroke);
            }
            // Inner rotated geometric astrolabe ring & diamond core
            let inner_r = crystal_r * 0.32_f32;
            painter.circle_stroke(
                center,
                inner_r,
                Stroke::new(
                    0.7_f32,
                    ink.gamma_multiply(if dark { 0.36_f32 } else { 0.32_f32 }),
                ),
            );
            // Dominant crystal tip sparkle
            let best_i = apex_radii
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .map(|(i, _)| i)
                .unwrap_or(0);
            let tip = pts[best_i * 2];
            let dot_r = (size * 0.030_f32).clamp(1.0_f32, 2.0_f32);
            painter.circle_filled(tip, dot_r * 1.9_f32, color.gamma_multiply(0.24_f32));
            painter.circle_filled(
                tip,
                dot_r,
                if dark {
                    Color32::from_rgb(255, 252, 245)
                } else {
                    ink
                },
            );
        }

        // Luminous geometric seed nucleus (never a monogram letter).
        let nuc_r = (crystal_r * 0.16_f32).clamp(1.4_f32, 4.6_f32);
        let nuc_col = if dark {
            color.lerp_to_gamma(Color32::from_rgb(255, 251, 242), 0.72_f32)
        } else {
            ink.lerp_to_gamma(Color32::from_rgb(255, 253, 248), 0.45_f32)
        };
        painter.circle_filled(center, nuc_r, nuc_col);
        if size >= 32.0_f32 {
            painter.circle_filled(
                center + egui::vec2(nuc_r * 0.28_f32, -nuc_r * 0.28_f32),
                (nuc_r * 0.34_f32).max(0.65_f32),
                if dark {
                    Color32::from_rgb(255, 253, 248)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 215)
                },
            );
        }
    }

    // Layer 3 (pearls): Paint luminous orbital epoch pearls above crystal tips.
    for (pos, pr, fill, glint) in epoch_pearls {
        paint_orbital_pearl(&painter, pos, pr, fill, plinth, dark, glint);
    }
}

/// Deterministic fallback persona mark delegating to the Optical Astrolabe engine.
pub fn persona_mark(ui: &Ui, rect: Rect, label: &str, color: Color32) {
    persona_sigil(ui, rect, label, color, &PersonaSigilSpec::seeded(label));
}

/// Paint delicate physical-instrument specimen card chrome: a 1px top inner specular sheen
/// (`p.specular`) and an optional refined top accent hairline cleanly inside the card corners.
pub fn specimen_card_chrome(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: f32,
    accent: Option<egui::Color32>,
    p: theme::Palette,
    dark: bool,
) {
    if !(rect.width() > 4.0_f32 && rect.height() > 4.0_f32) {
        return;
    }
    let clip = painter.clip_rect().intersect(rect);
    if !(clip.width() > 0.0_f32 && clip.height() > 0.0_f32) {
        return;
    }
    let draw = painter.with_clip_rect(clip);
    let safe_radius = if radius.is_finite() {
        radius.max(0.0_f32)
    } else {
        0.0_f32
    };
    let max_inset = (rect.width() * 0.25_f32).max(2.0_f32);
    let inset = (safe_radius * 0.65_f32).clamp(2.0_f32, max_inset);
    let x0 = rect.left() + inset;
    let x1 = rect.right() - inset;
    if x1 <= x0 {
        return;
    }
    let light_ivory_catchlight = Color32::from_rgba_unmultiplied(255, 255, 255, 195);
    if let Some(col) = accent {
        let ink = p.ink(col);
        let accent_alpha = if dark { 0.76_f32 } else { 0.70_f32 };
        draw.line_segment(
            [
                egui::pos2(x0, rect.top() + 0.9_f32),
                egui::pos2(x1, rect.top() + 0.9_f32),
            ],
            Stroke::new(1.75_f32, ink.gamma_multiply(accent_alpha)),
        );
        draw.line_segment(
            [
                egui::pos2(x0, rect.top() + 2.35_f32),
                egui::pos2(x1, rect.top() + 2.35_f32),
            ],
            Stroke::new(
                1.0_f32,
                if dark {
                    p.specular.gamma_multiply(0.65_f32)
                } else {
                    light_ivory_catchlight
                },
            ),
        );
    } else {
        draw.line_segment(
            [
                egui::pos2(x0, rect.top() + 1.0_f32),
                egui::pos2(x1, rect.top() + 1.0_f32),
            ],
            Stroke::new(
                1.0_f32,
                if dark {
                    p.specular
                } else {
                    light_ivory_catchlight
                },
            ),
        );
    }
}

/// Atomic semantic pill tag with WCAG-AA contrast (`p.ink_on`) on a calibrated surface wash.
pub fn pill_tag(
    ui: &mut Ui,
    text: &str,
    tone: Color32,
    mono: bool,
    dot: bool,
) -> egui::Response {
    let p = theme::palette(ui);
    let fill = p.wash(tone);
    let ink = p.ink_on(tone, fill);
    let border = p.border_for(tone);
    let rich = if mono {
        RichText::new(text).monospace().size(11.0_f32).color(ink)
    } else {
        medium(text, 12.0_f32).color(ink)
    };
    let pad_l = if dot { 15.0_f32 } else { 7.0_f32 };
    let pad_r = 7.0_f32;
    let pad_y = 2.5_f32;
    let row_cap = ui.max_rect().width().max(60.0_f32);
    let max_text_w = (row_cap - pad_l - pad_r).max(24.0_f32);
    let natural = egui::WidgetText::from(rich.clone()).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let clipped = natural.size().x > max_text_w;
    let galley = if clipped {
        egui::WidgetText::from(rich).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_text_w,
            egui::FontSelection::Default,
        )
    } else {
        natural
    };
    let desired = egui::vec2(
        (galley.size().x + pad_l + pad_r).ceil().min(row_cap),
        (galley.size().y + pad_y * 2.0_f32).ceil(),
    );
    let (rect, mut resp) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        5.0_f32,
        fill,
        Stroke::new(0.85_f32, border),
        egui::StrokeKind::Inside,
    );
    if dot {
        let dot_c = egui::pos2(rect.left() + 7.5_f32, rect.center().y);
        painter.circle_filled(dot_c, 3.5_f32, ink.gamma_multiply(0.22_f32));
        painter.circle_filled(dot_c, 2.1_f32, ink);
    }
    let gh = galley.size().y;
    painter.galley(
        egui::pos2(rect.left() + pad_l, rect.center().y - gh * 0.5_f32),
        galley,
        ink,
    );
    if clipped {
        resp = resp.on_hover_text(text);
    }
    resp
}

/// Recessed segmented tab rail with optional per-tab numeric badges and semantic tinting.
/// Returns `true` when the active selection changed.
pub fn segmented_tabs<T: PartialEq + Copy>(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    current: &mut T,
    items: &[(T, &str, Option<usize>)],
    tone: Option<Color32>,
) -> bool {
    let p = theme::palette(ui);
    let rail_fill = if p.dark { p.plinth } else { p.header };
    let mut changed = false;
    ui.push_id(id, |ui| {
        egui::Frame::new()
            .fill(rail_fill)
            .stroke(Stroke::new(1.0_f32, p.hairline))
            .corner_radius(7)
            .inner_margin(egui::Margin::same(3))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(3.0_f32, 3.0_f32);
                    for &(value, label, count) in items {
                        let active = *current == value;
                        let count_text = count.map(|n| n.to_string());
                        let label_rich = if active {
                            semibold(label, 13.0_f32)
                        } else {
                            medium(label, 13.0_f32)
                        };
                        let label_galley = egui::WidgetText::from(label_rich).into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                        let count_galley = count_text.as_deref().map(|txt| {
                            egui::WidgetText::from(RichText::new(txt).monospace().size(10.5_f32))
                                .into_galley(
                                    ui,
                                    Some(egui::TextWrapMode::Extend),
                                    f32::INFINITY,
                                    egui::FontSelection::Default,
                                )
                        });
                        let pad_x = 10.0_f32;
                        let pad_y = 4.5_f32;
                        let count_w = count_galley
                            .as_ref()
                            .map_or(0.0_f32, |g| g.size().x + 14.0_f32);
                        let total_w = (pad_x * 2.0_f32 + label_galley.size().x + count_w).ceil();
                        let total_h = (label_galley.size().y + pad_y * 2.0_f32)
                            .max(26.0_f32)
                            .ceil();
                        let (rect, resp) = ui
                            .allocate_exact_size(egui::vec2(total_w, total_h), egui::Sense::click());
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        let hovered = resp.hovered();
                        let focused = resp.has_focus();
                        let (fill, stroke, text_col) = if active {
                            if let Some(accent_tone) = tone {
                                let f = p.wash(accent_tone);
                                let ink = p.ink_on(accent_tone, f);
                                (f, Stroke::new(1.0_f32, p.border_for(accent_tone)), ink)
                            } else {
                                (p.panel, Stroke::new(1.0_f32, p.border), p.text)
                            }
                        } else if hovered {
                            (
                                p.hover.gamma_multiply(0.78_f32),
                                Stroke::NONE,
                                p.text,
                            )
                        } else {
                            (Color32::TRANSPARENT, Stroke::NONE, p.muted)
                        };
                        let painter = ui.painter();
                        if fill != Color32::TRANSPARENT {
                            painter.rect_filled(rect, 5.0_f32, fill);
                        }
                        let final_stroke = if focused {
                            Stroke::new(
                                1.2_f32,
                                tone.map(|t| p.ink(t)).unwrap_or(p.accent),
                            )
                        } else {
                            stroke
                        };
                        if final_stroke != Stroke::NONE {
                            painter.rect_stroke(
                                rect,
                                5.0_f32,
                                final_stroke,
                                egui::StrokeKind::Inside,
                            );
                        }
                        if active && tone.is_none() && rect.width() > 10.0_f32 {
                            painter.line_segment(
                                [
                                    egui::pos2(rect.left() + 4.0_f32, rect.top() + 1.0_f32),
                                    egui::pos2(rect.right() - 4.0_f32, rect.top() + 1.0_f32),
                                ],
                                Stroke::new(1.0_f32, p.specular),
                            );
                        }
                        let label_x = rect.left() + pad_x;
                        let label_w = label_galley.size().x;
                        let label_h = label_galley.size().y;
                        painter.galley(
                            egui::pos2(label_x, rect.center().y - label_h * 0.5_f32),
                            label_galley,
                            text_col,
                        );
                        if let Some(cg) = count_galley {
                            let badge_w = cg.size().x + 9.0_f32;
                            let badge_h = (cg.size().y + 3.0_f32).min(rect.height() - 6.0_f32);
                            let badge_rect = Rect::from_center_size(
                                egui::pos2(
                                    label_x + label_w + 5.0_f32 + badge_w * 0.5_f32,
                                    rect.center().y,
                                ),
                                egui::vec2(badge_w, badge_h),
                            );
                            let (badge_fill, badge_ink) = if active {
                                let bf = if let Some(accent_tone) = tone {
                                    p.panel.lerp_to_gamma(
                                        accent_tone,
                                        if p.dark { 0.28_f32 } else { 0.18_f32 },
                                    )
                                } else {
                                    p.header
                                };
                                let bi = if let Some(accent_tone) = tone {
                                    p.ink_on(accent_tone, bf)
                                } else {
                                    p.text
                                };
                                (bf, bi)
                            } else {
                                (p.field, p.muted)
                            };
                            painter.rect_filled(badge_rect, 4.0_f32, badge_fill);
                            let cg_sz = cg.size();
                            painter.galley(
                                egui::pos2(
                                    badge_rect.center().x - cg_sz.x * 0.5_f32,
                                    badge_rect.center().y - cg_sz.y * 0.5_f32,
                                ),
                                cg,
                                badge_ink,
                            );
                        }
                        resp.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                ui.is_enabled(),
                                active,
                                label,
                            )
                        });
                        if resp.clicked() && !active {
                            *current = value;
                            changed = true;
                        }
                    }
                });
            });
    });
    changed
}

/// Editorial uppercase tracked section header with optional right-aligned metadata and hairline rule.
pub fn section_header(ui: &mut Ui, title: &str, meta: Option<&str>) {
    let p = theme::palette(ui);
    ui.horizontal(|ui| {
        if let Some(m) = meta.filter(|s| !s.is_empty()) {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.add(
                    egui::Label::new(RichText::new(m).size(11.5_f32).color(p.muted)).truncate(),
                );
                ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                    ui.add(egui::Label::new(caption(title, p.muted)).truncate());
                });
            });
        } else {
            ui.add(egui::Label::new(caption(title, p.muted)).truncate());
        }
    });
    ui.add_space(2.0_f32);
    divider_h(ui);
    ui.add_space(4.0_f32);
}

/// Crisp 1px horizontal hairline divider spanning available width.
pub fn divider_h(ui: &mut Ui) {
    let p = theme::palette(ui);
    let w = ui.available_width().max(1.0_f32);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 1.0_f32), egui::Sense::hover());
    ui.painter().line_segment(
        [
            egui::pos2(rect.left(), rect.center().y),
            egui::pos2(rect.right(), rect.center().y),
        ],
        Stroke::new(1.0_f32, p.hairline),
    );
}

/// Crisp 1px vertical hairline divider of the given height.
pub fn divider_v(ui: &mut Ui, height: f32) {
    let p = theme::palette(ui);
    let h = height.max(1.0_f32);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(1.0_f32, h), egui::Sense::hover());
    ui.painter().line_segment(
        [
            egui::pos2(rect.center().x, rect.top()),
            egui::pos2(rect.center().x, rect.bottom()),
        ],
        Stroke::new(1.0_f32, p.hairline),
    );
}

/// Recessed Studio search input with leading magnifying-glass icon and trailing clear button.
/// Returns `true` when the query text changed.
pub fn search_field(
    ui: &mut Ui,
    query: &mut String,
    hint: &str,
    id_salt: impl std::hash::Hash,
) -> bool {
    let p = theme::palette(ui);
    let edit_id = ui.id().with(("studio-search-field", id_salt));
    let focused = ui.memory(|m| m.has_focus(edit_id));
    let has_text = !query.is_empty();
    let mut changed = false;
    let stroke = if focused {
        Stroke::new(1.2_f32, p.accent)
    } else {
        Stroke::new(1.0_f32, p.border)
    };
    egui::Frame::new()
        .fill(p.field)
        .stroke(stroke)
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                let (icon_rect, _) = ui.allocate_exact_size(
                    egui::vec2(13.0_f32, 13.0_f32),
                    egui::Sense::hover(),
                );
                theme::paint_icon(
                    ui.painter(),
                    icon_rect,
                    Icon::Search,
                    if focused { p.accent } else { p.muted },
                );
                let clear_reserve = if has_text { 22.0_f32 } else { 0.0_f32 };
                let edit_w = (ui.available_width() - clear_reserve).max(40.0_f32);
                let resp = ui.add(
                    egui::TextEdit::singleline(query)
                        .id(edit_id)
                        .frame(false)
                        .hint_text(hint)
                        .desired_width(edit_w),
                );
                if resp.changed() {
                    changed = true;
                }
                if has_text {
                    let (clear_rect, clear_resp) = ui.allocate_exact_size(
                        egui::vec2(18.0_f32, 18.0_f32),
                        egui::Sense::click(),
                    );
                    let clear_resp = clear_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Clear search");
                    if clear_resp.hovered() || clear_resp.has_focus() {
                        ui.painter().rect_filled(clear_rect, 4.0_f32, p.hover);
                    }
                    theme::paint_icon(
                        ui.painter(),
                        clear_rect.shrink(4.0_f32),
                        Icon::Close,
                        if clear_resp.hovered() { p.text } else { p.muted },
                    );
                    if clear_resp.clicked() {
                        query.clear();
                        changed = true;
                        ui.memory_mut(|m| m.request_focus(edit_id));
                    }
                }
            });
        });
    changed
}

static SOFTWARE_GL: OnceLock<bool> = OnceLock::new();

fn env_forces_software_gl() -> bool {
    std::env::var("LIBGL_ALWAYS_SOFTWARE")
        .map(|v| {
            let trimmed = v.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

/// Inspect the active OpenGL renderer once during app initialization so software
/// rasterizers (Mesa `llvmpipe`/`softpipe`/`swrast`/`lavapipe`, SwiftShader, etc.)
/// are detected even on CUDA-GPU hosts whose X11/Xvfb display uses software GL.
pub fn init_gl_renderer(gl: Option<&eframe::glow::Context>) {
    use eframe::glow::HasContext;
    let _ = SOFTWARE_GL.get_or_init(|| {
        if env_forces_software_gl() {
            return true;
        }
        let Some(gl) = gl else {
            return true;
        };
        let renderer = unsafe { gl.get_parameter_string(eframe::glow::RENDERER) };
        let lower = renderer.to_ascii_lowercase();
        lower.contains("llvmpipe")
            || lower.contains("softpipe")
            || lower.contains("swrast")
            || lower.contains("swiftshader")
            || lower.contains("lavapipe")
            || lower.contains("software")
            || lower.contains("gdi generic")
            || lower.contains("microsoft basic render")
    });
}

/// Returns `true` when the desktop UI is rendering via a software OpenGL rasterizer.
pub fn is_software_gl() -> bool {
    if let Some(&cached) = SOFTWARE_GL.get() {
        return cached;
    }
    env_forces_software_gl()
}

/// Calm 12 Hz rotating 270° minimalist arc spinner painted inside `rect`.
///
/// Returns `default_ms` on hardware-accelerated GL displays (including remote
/// Colab / cloud API hosts without a local CUDA GPU), or throttles animations
/// to at least 300ms (~3.3 Hz) strictly on software OpenGL rasterizers so UI
/// redraws do not burn CPU cores.
pub fn calm_animation_interval(default_ms: u64) -> std::time::Duration {
    let ms = if is_software_gl() {
        default_ms.max(300)
    } else {
        default_ms
    };
    std::time::Duration::from_millis(ms)
}

/// Replaces `egui::Spinner` to avoid 60+ Hz VSync wakeups during in-flight reads.
pub fn calm_spinner(ui: &mut Ui, rect: Rect, color: Color32) {
    let size = rect.width().min(rect.height());
    if !size.is_finite() || size < 2.0_f32 || !ui.is_rect_visible(rect) {
        return;
    }
    let t = ui.input(|i| i.time);
    ui.ctx()
        .request_repaint_after(calm_animation_interval(83));

    let center = rect.center();
    let stroke_w = (size * 0.12_f32).clamp(1.25_f32, 2.5_f32);
    let radius = (size * 0.5_f32 - stroke_w * 0.5_f32).max(1.0_f32);
    let phase = if t.is_finite() {
        (t * 0.85_f64).rem_euclid(1.0_f64) as f32
    } else {
        0.0_f32
    };
    let start_angle = phase * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
    let end_angle = start_angle + std::f32::consts::TAU * 0.75_f32;

    let painter = ui.painter();
    painter.circle_stroke(
        center,
        radius,
        Stroke::new(stroke_w, color.gamma_multiply(0.16_f32)),
    );
    paint_arc(
        painter,
        center,
        radius,
        start_angle,
        end_angle,
        24,
        Stroke::new(stroke_w, color),
    );
    let cap_r = stroke_w * 0.5_f32;
    let p_start = center + egui::vec2(start_angle.cos() * radius, start_angle.sin() * radius);
    let p_end = center + egui::vec2(end_angle.cos() * radius, end_angle.sin() * radius);
    painter.circle_filled(p_start, cap_r, color);
    painter.circle_filled(p_end, cap_r, color);
}

/// Inline calm spinner allocating a square `diameter x diameter` slot with hover sense.
pub fn inline_calm_spinner(ui: &mut egui::Ui, diameter: f32, color: egui::Color32) -> egui::Response {
    let side = if diameter.is_finite() {
        diameter.max(2.0_f32)
    } else {
        14.0_f32
    };
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(side), egui::Sense::hover());
    calm_spinner(ui, rect, color);
    response
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DotGridKey {
    cols: usize,
    rows: usize,
    pitch_q: u32,
    crosshairs: bool,
    col_mod4: u8,
    row_mod4: u8,
    dot_col: Color32,
    cross_col: Color32,
}

struct DotGridEntry {
    key: DotGridKey,
    origin: Pos2,
    mesh: Arc<egui::Mesh>,
}

const DOT_GRID_CACHE_CAP: usize = 16;

thread_local! {
    static DOT_GRID_CACHE: RefCell<Vec<DotGridEntry>> = const { RefCell::new(Vec::new()) };
}

/// Paints a cached, single-`Arc<egui::Mesh>` Swiss calibration dot grid clipped to
/// `painter.clip_rect()`, optionally embedding every-4th `+` crosshair ticks inside
/// the same mesh. Automatically coarsens on `is_software_gl()` so software OpenGL
/// stays fast.
pub fn paint_cached_dot_grid(
    painter: &egui::Painter,
    rect: egui::Rect,
    p: crate::desktop::theme::Palette,
    pitch: f32,
    crosshairs: bool,
) {
    if !rect.is_finite()
        || rect.width() <= 0.0_f32
        || rect.height() <= 0.0_f32
        || !pitch.is_finite()
        || pitch < 2.0_f32
    {
        return;
    }
    let clip = painter.clip_rect().intersect(rect);
    if !clip.is_finite() || clip.width() <= 0.0_f32 || clip.height() <= 0.0_f32 {
        return;
    }

    let sw_gl = is_software_gl();
    let draw_crosshairs = crosshairs && !sw_gl;
    let max_dots: usize = if sw_gl { 2_048 } else { 16_384 };
    let base_pitch = if sw_gl {
        (pitch * 2.0_f32).max(40.0_f32)
    } else {
        pitch.max(8.0_f32)
    };
    let est_cols = (clip.width() / base_pitch).ceil().max(1.0_f32);
    let est_rows = (clip.height() / base_pitch).ceil().max(1.0_f32);
    let eff_pitch = if est_cols * est_rows > max_dots as f32 {
        let mult = ((est_cols * est_rows) / (max_dots as f32)).sqrt().ceil().max(1.0_f32);
        base_pitch * mult
    } else {
        base_pitch
    };

    let margin = if draw_crosshairs { 3.5_f32 } else { 1.0_f32 };
    let first_col = ((clip.left() - margin - rect.left() - eff_pitch * 0.5_f32) / eff_pitch)
        .ceil()
        .max(0.0_f32) as usize;
    let first_row = ((clip.top() - margin - rect.top() - eff_pitch * 0.5_f32) / eff_pitch)
        .ceil()
        .max(0.0_f32) as usize;
    let last_col_f = ((clip.right() + margin - rect.left() - eff_pitch * 0.5_f32) / eff_pitch).floor();
    let last_row_f = ((clip.bottom() + margin - rect.top() - eff_pitch * 0.5_f32) / eff_pitch).floor();
    if last_col_f < first_col as f32 || last_row_f < first_row as f32 {
        return;
    }
    let cols = (last_col_f as usize).saturating_sub(first_col) + 1;
    let rows = (last_row_f as usize).saturating_sub(first_row) + 1;
    let total = cols.saturating_mul(rows);
    if total == 0 || total > max_dots.saturating_mul(2) {
        return;
    }

    let origin = egui::pos2(
        rect.left() + eff_pitch * (first_col as f32 + 0.5_f32),
        rect.top() + eff_pitch * (first_row as f32 + 0.5_f32),
    );
    let dot_col = p.muted.gamma_multiply(if p.dark { 0.08_f32 } else { 0.09_f32 });
    let cross_col = p.muted.gamma_multiply(if p.dark { 0.14_f32 } else { 0.16_f32 });
    let key = DotGridKey {
        cols,
        rows,
        pitch_q: (eff_pitch * 16.0_f32).round() as u32,
        crosshairs: draw_crosshairs,
        col_mod4: (first_col % 4) as u8,
        row_mod4: (first_row % 4) as u8,
        dot_col,
        cross_col,
    };

    let mesh = DOT_GRID_CACHE.with(|cache| {
        let mut entries = cache.borrow_mut();
        if let Some(pos) = entries.iter().position(|e| e.key == key) {
            if pos > 0 {
                let entry = entries.remove(pos);
                entries.insert(0, entry);
            }
            let entry = &mut entries[0];
            let delta = origin - entry.origin;
            if delta.x.abs() > 0.01_f32 || delta.y.abs() > 0.01_f32 {
                let mesh_mut = Arc::make_mut(&mut entry.mesh);
                for v in &mut mesh_mut.vertices {
                    v.pos += delta;
                }
                entry.origin = origin;
            }
            return Arc::clone(&entry.mesh);
        }

        let extra_quads = if draw_crosshairs { total / 16 + 1 } else { 0 };
        let quad_cap = total.saturating_add(extra_quads);
        let mut built = egui::Mesh::default();
        built.reserve_vertices(quad_cap.saturating_mul(4));
        built.reserve_triangles(quad_cap.saturating_mul(2));

        let half = 0.85_f32;
        let arm = 3.0_f32;
        let thick = 0.45_f32;
        for r in 0..rows {
            let y = origin.y + (r as f32) * eff_pitch;
            let is_cross_row = draw_crosshairs && ((first_row + r) % 4 == 0);
            for c in 0..cols {
                let x = origin.x + (c as f32) * eff_pitch;
                if is_cross_row && ((first_col + c) % 4 == 0) {
                    built.add_colored_rect(
                        Rect::from_min_max(egui::pos2(x - arm, y - thick), egui::pos2(x + arm, y + thick)),
                        cross_col,
                    );
                    built.add_colored_rect(
                        Rect::from_min_max(egui::pos2(x - thick, y - arm), egui::pos2(x + thick, y + arm)),
                        cross_col,
                    );
                } else {
                    built.add_colored_rect(
                        Rect::from_min_max(egui::pos2(x - half, y - half), egui::pos2(x + half, y + half)),
                        dot_col,
                    );
                }
            }
        }
        let arc_mesh = Arc::new(built);
        entries.insert(
            0,
            DotGridEntry {
                key,
                origin,
                mesh: Arc::clone(&arc_mesh),
            },
        );
        if entries.len() > DOT_GRID_CACHE_CAP {
            entries.truncate(DOT_GRID_CACHE_CAP);
        }
        arc_mesh
    });

    if !mesh.is_empty() {
        painter
            .with_clip_rect(clip)
            .add(egui::Shape::mesh(mesh));
    }
}

/// Crisp Studio keycap badge (`p.plinth` fill, `0.75px p.border`, `CornerRadius::same(4)`, mono `10.5pt`).
pub fn paint_keycap(ui: &mut egui::Ui, label: &str, p: crate::desktop::theme::Palette) {
    let galley = egui::WidgetText::from(
        RichText::new(label)
            .monospace()
            .size(10.5_f32)
            .color(p.muted),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let sz = egui::vec2(
        (galley.size().x + 10.0_f32).ceil(),
        (galley.size().y + 5.0_f32).ceil(),
    );
    let (rect, _) = ui.allocate_exact_size(sz, egui::Sense::hover());
    ui.painter().rect(
        rect,
        egui::CornerRadius::same(4),
        p.plinth,
        Stroke::new(0.75_f32, p.border),
        egui::StrokeKind::Inside,
    );
    let g_sz = galley.size();
    ui.painter().galley(
        egui::pos2(
            rect.center().x - g_sz.x * 0.5_f32,
            rect.center().y - g_sz.y * 0.5_f32,
        ),
        galley,
        p.muted,
    );
}

/// Stores measured layout height under `id` and caps convergence `request_repaint()`
/// to at most 2 consecutive frames so fractional scrollbar or wrapping rounding can
/// never oscillate into an infinite repaint loop. Returns the effective stored height.
pub fn update_layout_height_bounded(ctx: &egui::Context, id: egui::Id, measured: f32) -> f32 {
    let prev = ctx.data(|d| d.get_temp::<f32>(id));
    if !measured.is_finite() {
        return prev.unwrap_or(0.0_f32);
    }
    if let Some(p) = prev {
        if (p - measured).abs() <= 1.0_f32 {
            return p;
        }
    }
    let frame = ctx.cumulative_frame_nr();
    let streak_id = id.with("layout-conv-streak");
    let (prev_frame, prev_streak) = ctx
        .data(|d| d.get_temp::<(u64, u8)>(streak_id))
        .unwrap_or((0, 0));
    let streak = if prev_streak > 0 && frame <= prev_frame.saturating_add(1) {
        prev_streak.saturating_add(1)
    } else {
        1
    };
    ctx.data_mut(|d| d.insert_temp(streak_id, (frame, streak)));
    if streak <= 2 {
        ctx.data_mut(|d| d.insert_temp(id, measured));
        ctx.request_repaint();
        measured
    } else {
        prev.unwrap_or(measured)
    }
}

/// Visual state classification for [`state_card`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateKind {
    Empty,
    Loading,
    Error,
}

/// Studio status surface for empty states, in-flight loading, or error recovery with action slot.
pub fn state_card(
    ui: &mut Ui,
    kind: StateKind,
    title: &str,
    detail: &str,
    add_actions: impl FnOnce(&mut Ui),
) {
    let p = theme::palette(ui);
    let (fill, border_col, accent_opt, title_col, detail_col, well_fill) = match kind {
        StateKind::Empty => (
            p.field,
            p.border,
            None,
            p.text,
            p.muted,
            if p.dark { p.plinth } else { p.header },
        ),
        StateKind::Loading => {
            let f = p.wash(theme::TEAL);
            let ink = p.ink_on(theme::TEAL, f);
            (
                f,
                p.border_for(theme::TEAL),
                Some(theme::TEAL),
                p.text,
                p.muted,
                p.panel.lerp_to_gamma(ink, if p.dark { 0.14_f32 } else { 0.08_f32 }),
            )
        }
        StateKind::Error => {
            let f = p.wash(theme::CORAL);
            let ink = p.ink_on(theme::CORAL, f);
            (
                f,
                p.border_for(theme::CORAL),
                Some(theme::CORAL),
                ink,
                p.ink_on(p.text, f),
                p.panel.lerp_to_gamma(theme::CORAL, if p.dark { 0.18_f32 } else { 0.12_f32 }),
            )
        }
    };
    let shadow = match kind {
        StateKind::Empty => egui::Shadow::NONE,
        StateKind::Loading | StateKind::Error => p.shadow(),
    };
    let radius = 8.0_f32;
    let resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border_col))
        .corner_radius(radius)
        .shadow(shadow)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0_f32;
                let (well, _) =
                    ui.allocate_exact_size(egui::vec2(28.0_f32, 28.0_f32), egui::Sense::hover());
                ui.painter().rect(
                    well,
                    7.0_f32,
                    well_fill,
                    Stroke::new(0.85_f32, p.hairline),
                    egui::StrokeKind::Inside,
                );
                match kind {
                    StateKind::Empty => {
                        let c = well.center();
                        ui.painter().circle_stroke(
                            c,
                            7.0_f32,
                            Stroke::new(1.25_f32, p.muted.gamma_multiply(0.75_f32)),
                        );
                        ui.painter()
                            .circle_filled(c, 2.0_f32, p.muted.gamma_multiply(0.75_f32));
                    }
                    StateKind::Loading => {
                        let ink = p.ink_on(theme::TEAL, well_fill);
                        calm_spinner(ui, well.shrink(5.0_f32), ink);
                    }
                    StateKind::Error => {
                        let ink = p.ink_on(theme::CORAL, well_fill);
                        theme::paint_icon(ui.painter(), well.shrink(6.0_f32), Icon::Alert, ink);
                    }
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0_f32;
                    ui.add(egui::Label::new(semibold(title, 15.0_f32).color(title_col)).wrap());
                    if !detail.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(detail)
                                    .size(theme::SMALL_TEXT)
                                    .color(detail_col),
                            )
                            .wrap(),
                        );
                    }
                    ui.add_space(3.0_f32);
                    ui.horizontal_wrapped(add_actions);
                });
            });
        })
        .response;
    specimen_card_chrome(ui.painter(), resp.rect, radius, accent_opt, p, p.dark);
}

/// Recessed monospace code / command / data surface with optional header bar and copy button.
pub fn code_block(ui: &mut Ui, header: Option<&str>, text: &str, copyable: bool) {
    let p = theme::palette(ui);
    let body_fill = if p.dark { p.plinth } else { p.field };
    let show_bar = header.is_some_and(|h| !h.is_empty()) || copyable;
    egui::Frame::new()
        .fill(body_fill)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(7)
        .inner_margin(egui::Margin::ZERO)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if show_bar {
                egui::Frame::new()
                    .fill(p.header)
                    .corner_radius(egui::CornerRadius {
                        nw: 7,
                        ne: 7,
                        sw: 0,
                        se: 0,
                    })
                    .inner_margin(egui::Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            if copyable {
                                let copy_id = ui.id().with((
                                    "studio-code-copy",
                                    header,
                                    text.len(),
                                    sigil_seed(text),
                                ));
                                let now = ui.input(|i| i.time);
                                let copied_at =
                                    ui.ctx().data(|d| d.get_temp::<f64>(copy_id));
                                let remaining_secs = copied_at.and_then(|t| {
                                    let elapsed = now - t;
                                    (0.0_f64..1.5_f64)
                                        .contains(&elapsed)
                                        .then_some(1.5_f64 - elapsed)
                                });
                                let just_copied = remaining_secs.is_some();
                                if let Some(rem) = remaining_secs {
                                    let remaining_ms =
                                        ((rem * 1000.0_f64).ceil() as u64).clamp(50, 1500);
                                    ui.ctx().request_repaint_after(
                                        std::time::Duration::from_millis(remaining_ms),
                                    );
                                }
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    let btn_label = if just_copied { "Copied" } else { "Copy" };
                                    let btn_col = if just_copied {
                                        p.ink_on(theme::GREEN, p.header)
                                    } else {
                                        p.muted
                                    };
                                    let galley = egui::WidgetText::from(medium(btn_label, 11.5_f32))
                                        .into_galley(
                                            ui,
                                            Some(egui::TextWrapMode::Extend),
                                            f32::INFINITY,
                                            egui::FontSelection::Default,
                                        );
                                    let icon_w = 12.0_f32;
                                    let gap = 4.0_f32;
                                    let pad_x = 6.0_f32;
                                    let pad_y = 2.5_f32;
                                    let btn_size = egui::vec2(
                                        (pad_x * 2.0_f32 + icon_w + gap + galley.size().x).ceil(),
                                        (galley.size().y.max(icon_w) + pad_y * 2.0_f32).ceil(),
                                    );
                                    let (rect, resp) =
                                        ui.allocate_exact_size(btn_size, egui::Sense::click());
                                    let resp = resp
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Copy to clipboard");
                                    if resp.hovered() || resp.has_focus() {
                                        ui.painter().rect_filled(rect, 4.0_f32, p.hover);
                                    }
                                    let fg = if resp.hovered() && !just_copied {
                                        p.text
                                    } else {
                                        btn_col
                                    };
                                    let icon_rect = Rect::from_center_size(
                                        egui::pos2(
                                            rect.left() + pad_x + icon_w * 0.5_f32,
                                            rect.center().y,
                                        ),
                                        egui::vec2(icon_w, icon_w),
                                    );
                                    theme::paint_icon(
                                        ui.painter(),
                                        icon_rect,
                                        if just_copied { Icon::Check } else { Icon::Copy },
                                        fg,
                                    );
                                    let gh = galley.size().y;
                                    ui.painter().galley(
                                        egui::pos2(
                                            icon_rect.right() + gap,
                                            rect.center().y - gh * 0.5_f32,
                                        ),
                                        galley,
                                        fg,
                                    );
                                    if resp.clicked() {
                                        ui.ctx().copy_text(text.to_owned());
                                        ui.ctx().data_mut(|d| d.insert_temp(copy_id, now));
                                    }
                                    ui.with_layout(
                                        egui::Layout::left_to_right(Align::Center),
                                        |ui| {
                                            if let Some(h) = header.filter(|s| !s.is_empty()) {
                                                ui.add(
                                                    egui::Label::new(caption(h, p.muted))
                                                        .truncate(),
                                                );
                                            }
                                        },
                                    );
                                });
                            } else if let Some(h) = header.filter(|s| !s.is_empty()) {
                                ui.add(egui::Label::new(caption(h, p.muted)).truncate());
                            }
                        });
                    });
                divider_h(ui);
            }
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            RichText::new(text)
                                .monospace()
                                .size(12.5_f32)
                                .line_height(Some(17.5_f32))
                                .color(p.text),
                        )
                        .wrap()
                        .selectable(true),
                    );
                });
        });
}

/// Full-viewport modal / sheet backdrop scrim calibrated to the active Studio theme.
pub fn backdrop_scrim(ctx: &egui::Context, id: egui::Id, order: egui::Order) -> egui::Response {
    let screen = ctx.content_rect();
    let scrim_color = theme::Palette::new(ctx.style().visuals.dark_mode).backdrop_scrim();
    egui::Area::new(id)
        .order(order)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .movable(false)
        .constrain(false)
        .fade_in(false)
        .show(ctx, |ui| {
            let (_rect, resp) =
                ui.allocate_exact_size(screen.size(), egui::Sense::click_and_drag());
            ui.painter().rect_filled(screen, 0.0_f32, scrim_color);
            resp
        })
        .inner
}

/// Understated editorial pagination control returning `(prev_clicked, next_clicked)`.
pub fn editorial_pager(
    ui: &mut Ui,
    range_text: &str,
    has_prev: bool,
    has_next: bool,
) -> (bool, bool) {
    let p = theme::palette(ui);
    let mut prev = false;
    let mut next = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0_f32;
        ui.label(
            RichText::new(range_text)
                .monospace()
                .size(11.5_f32)
                .color(p.muted),
        );
        let mut step_btn = |text: &str, enabled: bool| -> bool {
            let mut resp = ui.add_enabled(
                enabled,
                egui::Button::new(RichText::new(text).size(12.0_f32))
                    .small()
                    .wrap_mode(egui::TextWrapMode::Extend),
            );
            if enabled {
                resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            }
            resp.clicked()
        };
        prev = step_btn("‹ Prev", has_prev);
        next = step_btn("Next ›", has_next);
    });
    (prev, next)
}

/// Recessed `-1.0..+1.0` bipolar precision fader with `0.0` calibration notch,
/// hollow dashed track when `None`, and double-click (or right-click / Delete) to clear.
/// Returns `true` when `*value` changed.
pub fn bipolar_fader(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    value: &mut Option<f32>,
    label: &str,
    tone: Color32,
) -> bool {
    let p = theme::palette(ui);
    let ink = p.ink(tone);
    let mut changed = false;
    let current = value.map(|v| {
        if v.is_finite() {
            v.clamp(-1.0_f32, 1.0_f32)
        } else {
            0.0_f32
        }
    });

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0_f32;
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let readout_rich = match current {
                    Some(v) => mono_bold(format!("{v:+.2}"), 11.5_f32).color(ink),
                    None => RichText::new("—")
                        .monospace()
                        .size(11.5_f32)
                        .color(p.muted),
                };
                ui.label(readout_rich);
                ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                    let label_rich = if current.is_some() {
                        semibold(label, 12.5_f32).color(p.text)
                    } else {
                        RichText::new(label).size(12.5_f32).color(p.muted)
                    };
                    ui.add(egui::Label::new(label_rich).truncate());
                });
            });
        });

        let track_w = ui.available_width().max(80.0_f32);
        let track_h = 22.0_f32;
        let (track_rect, _) =
            ui.allocate_exact_size(egui::vec2(track_w, track_h), egui::Sense::hover());
        let interact_id = ui.id().with(("studio-bipolar-fader", id));
        let mut resp = ui.interact(track_rect, interact_id, egui::Sense::click_and_drag());
        resp = resp.on_hover_cursor(egui::CursorIcon::ResizeHorizontal);

        let pad_x = 7.0_f32;
        let x_min = track_rect.left() + pad_x;
        let x_max = (track_rect.right() - pad_x).max(x_min + 1.0_f32);
        let x_mid = (x_min + x_max) * 0.5_f32;
        let cy = track_rect.center().y;
        let slot_h = 8.0_f32;
        let slot = Rect::from_min_max(
            egui::pos2(x_min, cy - slot_h * 0.5_f32),
            egui::pos2(x_max, cy + slot_h * 0.5_f32),
        );

        let shift_held = ui.input(|i| i.modifiers.shift);
        if resp.double_clicked() || resp.secondary_clicked() {
            if value.is_some() {
                *value = None;
                changed = true;
            }
        } else if resp.dragged() || resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let t = ((pos.x - x_min) / (x_max - x_min)).clamp(0.0_f32, 1.0_f32);
                let raw = t * 2.0_f32 - 1.0_f32;
                let snapped = if !shift_held && raw.abs() < 0.03_f32 {
                    0.0_f32
                } else {
                    (raw * 100.0_f32).round() / 100.0_f32
                };
                if current.is_none_or(|prev| (prev - snapped).abs() > 1e-4_f32) {
                    *value = Some(snapped);
                    changed = true;
                }
            }
        }
        if resp.has_focus() {
            let step = if shift_held { 0.01_f32 } else { 0.05_f32 };
            let (left_k, right_k, clear_k) = ui.input(|i| {
                (
                    i.key_pressed(egui::Key::ArrowLeft),
                    i.key_pressed(egui::Key::ArrowRight),
                    i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace),
                )
            });
            if clear_k && value.is_some() {
                *value = None;
                changed = true;
            } else if left_k || right_k {
                let base = current.unwrap_or(0.0_f32);
                let delta = if right_k { step } else { -step };
                let next = (((base + delta).clamp(-1.0_f32, 1.0_f32)) * 100.0_f32).round() / 100.0_f32;
                if current.is_none_or(|prev| (prev - next).abs() > 1e-4_f32) {
                    *value = Some(next);
                    changed = true;
                }
            }
        }

        let live_val = value.map(|v| {
            if v.is_finite() {
                v.clamp(-1.0_f32, 1.0_f32)
            } else {
                0.0_f32
            }
        });
        let hovered = resp.hovered() || resp.dragged() || resp.has_focus();
        let painter = ui.painter();

        if let Some(v) = live_val {
            let slot_fill = if p.dark { p.plinth } else { p.field };
            let slot_stroke = if resp.has_focus() {
                Stroke::new(1.2_f32, ink)
            } else if hovered {
                Stroke::new(1.0_f32, p.border.lerp_to_gamma(ink, 0.45_f32))
            } else {
                Stroke::new(1.0_f32, p.border)
            };
            painter.rect(
                slot,
                4.0_f32,
                slot_fill,
                slot_stroke,
                egui::StrokeKind::Inside,
            );

            // Calibration ticks at -1.0, 0.0, +1.0
            let notch_col = p.muted.gamma_multiply(if p.dark { 0.65_f32 } else { 0.72_f32 });
            painter.line_segment(
                [
                    egui::pos2(x_mid, slot.top() - 3.0_f32),
                    egui::pos2(x_mid, slot.bottom() + 3.0_f32),
                ],
                Stroke::new(1.0_f32, notch_col),
            );
            for end_x in [x_min + 1.0_f32, x_max - 1.0_f32] {
                painter.line_segment(
                    [
                        egui::pos2(end_x, slot.top() - 1.5_f32),
                        egui::pos2(end_x, slot.top()),
                    ],
                    Stroke::new(0.8_f32, p.hairline),
                );
            }

            let x_val = x_min + (v + 1.0_f32) * 0.5_f32 * (x_max - x_min);
            if (x_val - x_mid).abs() >= 1.0_f32 {
                let fill_rect = Rect::from_min_max(
                    egui::pos2(x_mid.min(x_val), slot.top() + 1.0_f32),
                    egui::pos2(x_mid.max(x_val), slot.bottom() - 1.0_f32),
                );
                painter.rect_filled(
                    fill_rect,
                    2.5_f32,
                    ink.gamma_multiply(if p.dark { 0.48_f32 } else { 0.34_f32 }),
                );
            }

            let thumb_r = if resp.dragged() { 7.0_f32 } else { 6.2_f32 };
            let thumb_c = egui::pos2(x_val, cy);
            painter.circle_filled(
                thumb_c,
                thumb_r + 1.0_f32,
                if p.dark {
                    Color32::from_rgba_unmultiplied(0, 0, 0, 95)
                } else {
                    Color32::from_rgba_unmultiplied(28, 25, 22, 24)
                },
            );
            let thumb_fill = if resp.dragged() { ink } else { p.panel };
            painter.circle_filled(thumb_c, thumb_r, thumb_fill);
            painter.circle_stroke(thumb_c, thumb_r, Stroke::new(1.5_f32, ink));
            let pip_col = if resp.dragged() {
                if p.dark {
                    Color32::from_rgb(35, 29, 26)
                } else {
                    Color32::from_rgb(255, 253, 248)
                }
            } else {
                ink
            };
            painter.circle_filled(thumb_c, 2.0_f32, pip_col);
        } else {
            // Single recessed hairline trough + center zero tick for unset (`None`) state.
            let trough_fill = if p.dark {
                p.plinth.gamma_multiply(0.75_f32)
            } else {
                p.field.gamma_multiply(0.85_f32)
            };
            let trough_col = if resp.has_focus() {
                ink.gamma_multiply(0.85_f32)
            } else if hovered {
                p.muted.gamma_multiply(0.85_f32)
            } else {
                p.hairline
            };
            let tick_col = if hovered {
                p.muted.gamma_multiply(0.85_f32)
            } else {
                p.muted.gamma_multiply(0.55_f32)
            };
            let trough = Rect::from_min_max(
                egui::pos2(x_min, cy - 1.5_f32),
                egui::pos2(x_max, cy + 1.5_f32),
            );
            painter.rect(
                trough,
                1.5_f32,
                trough_fill,
                Stroke::new(1.0_f32, trough_col),
                egui::StrokeKind::Inside,
            );
            painter.line_segment(
                [
                    egui::pos2(x_mid, slot.top() - 2.5_f32),
                    egui::pos2(x_mid, slot.bottom() + 2.5_f32),
                ],
                Stroke::new(1.0_f32, tick_col),
            );
            painter.circle_filled(egui::pos2(x_mid, cy), 4.5_f32, p.panel);
            painter.circle_stroke(
                egui::pos2(x_mid, cy),
                4.5_f32,
                Stroke::new(1.2_f32, if hovered { ink } else { tick_col }),
            );
        }

        let tip = match live_val {
            Some(v) => format!("{label}: {v:+.2} · Drag to adjust, double-click to clear"),
            None => format!("{label}: unset · Click or drag to set"),
        };
        resp.on_hover_text(tip);
    });

    changed
}

/// Compact frameless Studio sheet header with display title, optional subtitle,
/// optional `ESC` keycap hint, and close button. Returns `true` when close is clicked.
pub fn sheet_header_bar(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    show_esc_hint: bool,
) -> bool {
    let p = theme::palette(ui);
    let mut closed = false;
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if theme::icon_button(ui, Icon::Close, "Close").clicked() {
                closed = true;
            }
            if show_esc_hint {
                paint_keycap(ui, "ESC", p);
            }
            ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(safe_display(title, 22.0_f32, p.text)).truncate());
            });
        });
    });
    if let Some(sub) = subtitle.filter(|s| !s.is_empty()) {
        ui.add_space(1.0_f32);
        ui.add(egui::Label::new(RichText::new(sub).size(12.5_f32).color(p.muted)).wrap());
    }
    ui.add_space(5.0_f32);
    divider_h(ui);
    ui.add_space(6.0_f32);
    closed
}

/// Recessed single-border Studio surface card (`p.canvas`, subtly tinted with
/// `accent` and bordered with `p.border_for` when accented) with top
/// [`specimen_card_chrome`] catchlight and optional accent hairline.
pub fn editorial_card<R>(
    ui: &mut Ui,
    accent: Option<Color32>,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> egui::InnerResponse<R> {
    let p = theme::palette(ui);
    let fill = match accent {
        Some(c) => p
            .canvas
            .lerp_to_gamma(c, if p.dark { 0.06_f32 } else { 0.04_f32 }),
        None => p.canvas,
    };
    let stroke = match accent {
        Some(c) => Stroke::new(1.0_f32, p.border_for(c)),
        None => Stroke::new(1.0_f32, p.border),
    };
    let resp = egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(11, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui)
        });
    specimen_card_chrome(ui.painter(), resp.response.rect, 8.0_f32, accent, p, p.dark);
    resp
}

/// Compact monospace character-epoch badge (`E{epoch}`) with calibrated wash and hover tooltip.
pub fn epoch_pill(ui: &mut Ui, epoch: u64, tone: Color32) {
    let p = theme::palette(ui);
    let effective_tone = if epoch > 1 { p.amber } else { tone };
    let fill = p.wash(effective_tone);
    let ink = p.ink_on(effective_tone, fill);
    let border = p.border_for(effective_tone);
    let galley = egui::WidgetText::from(mono_bold(format!("E{epoch}"), 10.5_f32).color(ink))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        );
    let w = (galley.size().x + 10.0_f32).ceil();
    let h = (galley.size().y + 3.0_f32).max(16.0_f32).ceil();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
    ui.painter().rect(
        rect,
        5.0_f32,
        fill,
        Stroke::new(0.75_f32, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        egui::pos2(
            rect.center().x - galley.size().x * 0.5_f32,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
    resp.on_hover_text(format!("Active character epoch {epoch}"));
}

/// Compact uppercase editorial section eyebrow with zero heavy box chrome.
pub fn quiet_section_label(ui: &mut Ui, text: &str) {
    let p = theme::palette(ui);
    ui.add(egui::Label::new(caption(text, p.muted)).truncate());
}

/// Structural surface fill for [`modal_sheet`] and [`modal_frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModalSurface {
    /// Recessed Studio canvas (`p.canvas`) — ideal when the sheet body contains `p.panel` cards.
    Canvas,
    /// Elevated Studio panel (`p.panel`) — ideal for compact forms and confirmation dialogs.
    Panel,
}

/// Top hairline chrome policy painted onto the modal window layer via [`specimen_card_chrome`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModalChrome {
    /// Canonical Studio accent top hairline (`Some(p.accent)`) + specular bevel.
    AccentDefault,
    /// Custom semantic accent top hairline + specular bevel.
    Accent(Color32),
    /// No top chrome painted over the window frame.
    None,
}

/// Canonical Studio frameless modal frame (`p.canvas` or `p.panel`, `1px p.border`,
/// elevated shadow, and calibrated corner radius / inner margin).
pub fn modal_frame(
    p: theme::Palette,
    surface: ModalSurface,
    corner_radius: u8,
    inner_margin: egui::Margin,
) -> egui::Frame {
    let fill = match surface {
        ModalSurface::Canvas => p.canvas,
        ModalSurface::Panel => p.panel,
    };
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(egui::CornerRadius::same(corner_radius))
        .inner_margin(inner_margin)
        .shadow(p.elevated_shadow())
}

/// Declarative configuration for [`modal_sheet`], encapsulating Studio's canonical frameless
/// modal sheet pattern (`backdrop_scrim`, `set_sublayer`, `modal_frame`,
/// `egui::Window::title_bar(false)`, `sheet_header_bar`, `specimen_card_chrome`,
/// and guarded `Key::Escape` + scrim-click dismissal).
#[derive(Clone, Copy, Debug)]
pub struct ModalSheetSpec<'a> {
    pub id: egui::Id,
    pub title: &'a str,
    pub header_title: Option<&'a str>,
    pub subtitle: Option<&'a str>,
    pub show_header: bool,
    pub order: egui::Order,
    pub surface: ModalSurface,
    pub chrome: ModalChrome,
    pub corner_radius: u8,
    pub inner_margin: egui::Margin,
    pub viewport_margin: f32,
    pub default_size: egui::Vec2,
    pub min_size: egui::Vec2,
    pub max_size: Option<egui::Vec2>,
    pub fixed_width: Option<f32>,
    pub resizable: bool,
    pub anchored: bool,
    pub vscroll: bool,
    pub fade_out: bool,
    pub dismissible: bool,
    pub close_on_scrim: bool,
    pub close_on_escape: bool,
    pub escape_while_typing: bool,
    pub show_esc_hint: Option<bool>,
}

impl<'a> ModalSheetSpec<'a> {
    /// Start a canonical resizable foreground Studio sheet (`p.canvas`, `10px` radius,
    /// `640×520` default size, `260×180` min size, `sheet_header_bar`, accent chrome,
    /// and guarded scrim-click + `Escape` dismissal).
    pub fn new(id: impl std::hash::Hash, title: &'a str) -> Self {
        Self {
            id: egui::Id::new(id),
            title,
            header_title: None,
            subtitle: None,
            show_header: true,
            order: egui::Order::Foreground,
            surface: ModalSurface::Canvas,
            chrome: ModalChrome::AccentDefault,
            corner_radius: 10,
            inner_margin: egui::Margin::symmetric(16, 14),
            viewport_margin: 14.0_f32,
            default_size: egui::vec2(640.0_f32, 520.0_f32),
            min_size: egui::vec2(260.0_f32, 180.0_f32),
            max_size: None,
            fixed_width: None,
            resizable: true,
            anchored: false,
            vscroll: false,
            fade_out: true,
            dismissible: true,
            close_on_scrim: true,
            close_on_escape: true,
            escape_while_typing: false,
            show_esc_hint: None,
        }
    }

    pub fn header_title(mut self, title: &'a str) -> Self {
        self.header_title = Some(title);
        self
    }

    pub fn subtitle(mut self, subtitle: &'a str) -> Self {
        self.subtitle = (!subtitle.is_empty()).then_some(subtitle);
        self
    }

    pub fn maybe_subtitle(mut self, subtitle: Option<&'a str>) -> Self {
        self.subtitle = subtitle.filter(|s| !s.is_empty());
        self
    }

    pub fn surface(mut self, surface: ModalSurface) -> Self {
        self.surface = surface;
        self
    }

    pub fn chrome(mut self, chrome: ModalChrome) -> Self {
        self.chrome = chrome;
        self
    }

    pub fn accent(mut self, color: Color32) -> Self {
        self.chrome = ModalChrome::Accent(color);
        self
    }

    pub fn inner_margin(mut self, margin: egui::Margin) -> Self {
        self.inner_margin = margin;
        self
    }

    pub fn viewport_margin(mut self, margin: f32) -> Self {
        self.viewport_margin = margin;
        self
    }

    pub fn default_size(mut self, size: egui::Vec2) -> Self {
        self.default_size = size;
        self
    }

    pub fn min_size(mut self, size: egui::Vec2) -> Self {
        self.min_size = size;
        self
    }

    pub fn max_size(mut self, size: egui::Vec2) -> Self {
        self.max_size = Some(size);
        self
    }

    /// Configure a non-resizable, center-anchored fixed-width dialog sheet (clamped to viewport).
    pub fn fixed_width(mut self, width: f32) -> Self {
        self.fixed_width = Some(width);
        self.resizable = false;
        self.anchored = true;
        self
    }

    pub fn vscroll(mut self, vscroll: bool) -> Self {
        self.vscroll = vscroll;
        self
    }

    pub fn fade_out(mut self, fade_out: bool) -> Self {
        self.fade_out = fade_out;
        self
    }

    /// Master switch for user dismissal (header close button, scrim click, Escape, and `ESC` hint).
    pub fn dismissible(mut self, dismissible: bool) -> Self {
        self.dismissible = dismissible;
        self
    }

    pub fn close_on_scrim(mut self, allow: bool) -> Self {
        self.close_on_scrim = allow;
        self
    }

    pub fn close_on_escape(mut self, allow: bool) -> Self {
        self.close_on_escape = allow;
        self
    }

    /// Allow `Key::Escape` to dismiss even while a text input inside the sheet has focus.
    pub fn escape_while_typing(mut self, allow: bool) -> Self {
        self.escape_while_typing = allow;
        self
    }

    pub fn show_esc_hint(mut self, show: bool) -> Self {
        self.show_esc_hint = Some(show);
        self
    }
}

/// Render a canonical Studio frameless modal sheet over a calibrated backdrop scrim.
///
/// Encapsulates:
/// - full-viewport [`backdrop_scrim`] and `ctx.set_sublayer` ordering
/// - viewport-clamped sizing (`default_size` / `min_size` / `max_size` / `fixed_width`)
/// - frameless [`egui::Window`] using [`modal_frame`]
/// - optional [`sheet_header_bar`]
/// - top [`specimen_card_chrome`] painted onto the window's own layer
/// - popup- and modal-layer-guarded `Key::Escape` + scrim-click dismissal (sets `*open = false`)
///
/// Returns `None` if `*open` was already `false` (or the window was skipped); otherwise
/// returns `Some(inner)` produced by `add_contents`.
pub fn modal_sheet<R>(
    ctx: &egui::Context,
    open: &mut bool,
    spec: ModalSheetSpec<'_>,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> Option<R> {
    if !*open {
        return None;
    }

    let dark = ctx.style().visuals.dark_mode;
    let p = theme::Palette::new(dark);
    let screen = ctx.content_rect();
    let vm = if spec.viewport_margin.is_finite() {
        spec.viewport_margin.max(0.0_f32)
    } else {
        14.0_f32
    };
    let viewport = if screen.width() > vm * 2.0_f32 + 2.0_f32
        && screen.height() > vm * 2.0_f32 + 2.0_f32
    {
        screen.shrink(vm)
    } else {
        screen
    };

    let popup_open_before = egui::Popup::is_any_open(ctx);
    let scrim_id = spec.id.with("scrim");
    let scrim_resp = backdrop_scrim(ctx, scrim_id, spec.order);
    ctx.set_sublayer(
        egui::LayerId::new(spec.order, scrim_id),
        egui::LayerId::new(spec.order, spec.id),
    );

    let frame = modal_frame(p, spec.surface, spec.corner_radius, spec.inner_margin);
    let frame_chrome = frame.total_margin().sum();
    let max_inner_bounds =
        (viewport.size() - frame_chrome - egui::vec2(2.0_f32, 2.0_f32)).max(egui::vec2(1.0_f32, 1.0_f32));
    let max_inner = spec
        .max_size
        .map_or(max_inner_bounds, |m| m.min(max_inner_bounds))
        .max(egui::vec2(1.0_f32, 1.0_f32));
    let default_size = spec
        .default_size
        .min(max_inner)
        .max(egui::vec2(1.0_f32, 1.0_f32));
    let min_size = spec
        .min_size
        .min(max_inner)
        .max(egui::vec2(1.0_f32, 1.0_f32));
    let locked_width = spec.fixed_width.map(|w| w.min(max_inner.x).max(1.0_f32));

    let prev_rect = ctx.memory(|m| m.area_rect(spec.id));
    let mut window = egui::Window::new(spec.title)
        .id(spec.id)
        .order(spec.order)
        .title_bar(false)
        .collapsible(false)
        .resizable(spec.resizable && locked_width.is_none())
        .frame(frame)
        .constrain_to(viewport)
        .vscroll(spec.vscroll);
    if !spec.fade_out {
        window = window.fade_out(false);
    }
    if let Some(width) = locked_width {
        window = window
            .min_width(1.0_f32)
            .max_width(width)
            .default_width(width)
            .max_height(max_inner.y);
        if spec.anchored {
            window = window.anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO);
        } else {
            let outer_est = egui::vec2(width, default_size.y) + frame_chrome;
            window = window.default_pos(viewport.center() - outer_est * 0.5_f32);
        }
    } else {
        window = window
            .default_size(default_size)
            .min_size(min_size)
            .max_size(max_inner);
        if spec.anchored {
            window = window.anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO);
        } else {
            let outer_default = default_size + frame_chrome;
            window = window.default_pos(viewport.center() - outer_default * 0.5_f32);
        }
    }

    let mut header_closed = false;
    let win_resp = window.show(ctx, |ui| {
        if let Some(width) = locked_width {
            ui.set_width(width);
        } else {
            let cur_max = ui.max_rect().size();
            if cur_max.x > max_inner.x || cur_max.y > max_inner.y {
                ui.set_max_size(cur_max.min(max_inner));
            }
        }
        if spec.show_header {
            let esc_hint = spec
                .show_esc_hint
                .unwrap_or(spec.dismissible && spec.close_on_escape);
            let hdr_title = spec.header_title.unwrap_or(spec.title);
            if sheet_header_bar(ui, hdr_title, spec.subtitle, esc_hint) && spec.dismissible {
                header_closed = true;
            }
        }
        add_contents(ui)
    });

    if let Some(resp) = &win_resp {
        let win_rect = resp.response.rect;
        if !viewport.contains_rect(win_rect) && prev_rect != Some(win_rect) {
            ctx.request_repaint();
        }
        let chrome_accent = match spec.chrome {
            ModalChrome::AccentDefault => Some(p.accent),
            ModalChrome::Accent(col) => Some(col),
            ModalChrome::None => None,
        };
        if let Some(accent) = chrome_accent {
            let layer_painter = ctx.layer_painter(resp.response.layer_id);
            specimen_card_chrome(
                &layer_painter,
                win_rect.intersect(viewport),
                f32::from(spec.corner_radius),
                Some(accent),
                p,
                dark,
            );
        }
    }

    let mut dismissed = header_closed;
    if !dismissed
        && spec.dismissible
        && !popup_open_before
        && !egui::Popup::is_any_open(ctx)
        && ctx.memory(|m| m.top_modal_layer().is_none())
    {
        let scrim_clicked = spec.close_on_scrim && scrim_resp.clicked();
        let escape_pressed = !scrim_clicked
            && spec.close_on_escape
            && (spec.escape_while_typing || !ctx.wants_keyboard_input())
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if scrim_clicked || escape_pressed {
            dismissed = true;
        }
    }
    if dismissed {
        *open = false;
    }

    win_resp.and_then(|resp| resp.inner)
}
