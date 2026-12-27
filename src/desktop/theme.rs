//! Shared visual language for the desktop editors and their controls.
use eframe::egui::{self, Color32, FontId, Pos2, Rect, RichText, Stroke, Ui};
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
};

pub(crate) static THEME_EPOCH: AtomicU64 = AtomicU64::new(1);
static THEME_CHANGED_PASS: AtomicU64 = AtomicU64::new(0);
static FONT_ATLAS_RESET_GEN: AtomicU64 = AtomicU64::new(0);

/// Rebuild `egui`'s font atlas cleanly from the currently installed font definitions
/// and bump `THEME_EPOCH` / `THEME_CHANGED_PASS` so cached galleys drop stale UVs.
pub(crate) fn reset_fonts_cleanly(ctx: &egui::Context) {
    let reset_gen = FONT_ATLAS_RESET_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let mut defs = ctx.fonts_mut(|f| f.definitions().clone());
    defs.families.retain(|family, _| {
        !matches!(
            family,
            egui::FontFamily::Name(name) if name.starts_with("studio/atlas-reset-")
        )
    });
    defs.families.insert(
        egui::FontFamily::Name(format!("studio/atlas-reset-{reset_gen}").into()),
        Vec::new(),
    );
    ctx.set_fonts(defs);
    THEME_EPOCH.fetch_add(1, Ordering::Relaxed);
    THEME_CHANGED_PASS.store(ctx.cumulative_pass_nr(), Ordering::Relaxed);
    ctx.request_repaint();
}

/// Monotonic cache key for `Arc<egui::Galley>` caches.
/// Changes on DPI (`pixels_per_point`), zoom factor, dark/light mode, and across the
/// delayed post-toggle font-atlas rebuild frame so cached galleys never hold stale atlas UVs.
pub fn galley_epoch(ctx: &egui::Context) -> u64 {
    let base = THEME_EPOCH.load(Ordering::Relaxed);
    let changed_pass = THEME_CHANGED_PASS.load(Ordering::Relaxed);
    let settled = u64::from(ctx.cumulative_pass_nr() > changed_pass);
    let scale = ctx.pixels_per_point().to_bits() ^ ctx.zoom_factor().to_bits().rotate_left(7);
    let dark_bit = u64::from(ctx.style().visuals.dark_mode);
    (u64::from(scale) << 32) | (((base << 2) | (settled << 1) | dark_bit) & 0xFFFF_FFFF)
}

pub const ACCENT: Color32 = Color32::from_rgb(236, 170, 118);
pub const AMBER: Color32 = Color32::from_rgb(234, 184, 104);
pub const BLUE: Color32 = Color32::from_rgb(118, 178, 244);
pub const GREEN: Color32 = Color32::from_rgb(116, 210, 158);
pub const TEAL: Color32 = Color32::from_rgb(100, 206, 178);
pub const CORAL: Color32 = Color32::from_rgb(240, 128, 134);
#[allow(dead_code)]
pub const DISPLAY_TEXT: f32 = 22.0;
pub const HEADING_TEXT: f32 = 17.0;
#[allow(dead_code)]
pub const SUBHEADING_TEXT: f32 = 14.5;
pub const BODY_TEXT: f32 = 13.0;
pub const BUTTON_TEXT: f32 = 12.5;
pub const MONO_TEXT: f32 = 12.0;
pub const SMALL_TEXT: f32 = 11.5;
pub const CAPTION_TEXT: f32 = 10.5;
#[allow(dead_code)]
pub const MICRO_TEXT: f32 = 10.0;
pub const RADIUS_XS: f32 = 4.0;
pub const RADIUS_SM: f32 = 6.0;
#[allow(dead_code)]
pub const RADIUS_MD: f32 = 10.0;
#[allow(dead_code)]
pub const RADIUS_LG: f32 = 14.0;
pub const CONTROL_H: f32 = 26.0;
#[allow(dead_code)]
pub const FONT_SEMIBOLD: &str = "Studio semibold";
#[allow(dead_code)]
pub const FONT_ITALIC: &str = "Studio italic";
pub const MIN_ZOOM: f32 = 0.75;
pub const MAX_ZOOM: f32 = 3.0;

const INK_CACHE_LIMIT: usize = 4096;
const WHITE_LUM: f32 = 0.2126_f32 + 0.7152_f32 + 0.0722_f32;
const BLACK_LUM: f32 = 0.0_f32;
const PERSONA_JEWEL_L: f32 = 0.76_f32;
const PERSONA_JEWEL_C: f32 = 0.145_f32;
const JEWEL_ARC_START_DEG: f32 = 146.0_f32;
const JEWEL_ARC_SPAN_DEG: f32 = 302.0_f32; // skips muddy olive/chartreuse [88°..146°] (58° gap)
const OLIVE_GAP_DEG: f32 = 58.0_f32;
const GOLDEN_ANGLE_DEG: f32 = 137.507_764_f32;

thread_local! {
    static INK_CACHE: RefCell<[HashMap<u64, Color32>; 2]> =
        RefCell::new([HashMap::new(), HashMap::new()]);
}

/// Converts a linear sRGB channel value in `[0.0, 1.0]` to an 8-bit sRGB channel
/// using the standard IEC 61966-2-1 transfer function (NaN-safe, saturating).
#[inline]
pub fn linear_to_srgb_u8(linear: f32) -> u8 {
    if linear.is_nan() || linear <= 0.0_f32 {
        return 0;
    }
    if linear >= 1.0_f32 {
        return 255;
    }
    let encoded = if linear <= 0.003_130_8_f32 {
        12.92_f32 * linear
    } else {
        1.055_f32 * linear.powf(1.0_f32 / 2.4_f32) - 0.055_f32
    };
    (encoded * 255.0_f32).round().clamp(0.0_f32, 255.0_f32) as u8
}

/// Converts an 8-bit sRGB channel in `0..=255` to a linear-light value in `[0.0, 1.0]`
/// using the standard IEC 61966-2-1 inverse transfer function.
#[inline]
pub fn srgb_u8_to_linear(channel: u8) -> f32 {
    let s = f32::from(channel) / 255.0_f32;
    if s <= 0.040_45_f32 {
        s / 12.92_f32
    } else {
        ((s + 0.055_f32) / 1.055_f32).powf(2.4_f32)
    }
}

/// Converts an sRGB `Color32` (un-premultiplying if semi-transparent) into
/// Björn Ottosson's perceptual OKLab `(L, a, b)` coordinates (`L ∈ [0.0, 1.0]`).
pub fn srgb_to_oklab(color: Color32) -> (f32, f32, f32) {
    let opaque = if color.a() == 255 {
        color
    } else {
        color.to_opaque()
    };
    let r = srgb_u8_to_linear(opaque.r());
    let g = srgb_u8_to_linear(opaque.g());
    let b = srgb_u8_to_linear(opaque.b());

    let l = 0.412_221_46_f32 * r + 0.536_332_55_f32 * g + 0.051_445_995_f32 * b;
    let m = 0.211_903_5_f32 * r + 0.680_699_5_f32 * g + 0.107_396_96_f32 * b;
    let s = 0.088_302_46_f32 * r + 0.281_718_85_f32 * g + 0.629_978_7_f32 * b;

    let l_ = l.cbrt();
    let m_ = m.cbrt();
    let s_ = s.cbrt();

    let ok_l = 0.210_454_26_f32 * l_ + 0.793_617_8_f32 * m_ - 0.004_072_047_f32 * s_;
    let ok_a = 1.977_998_5_f32 * l_ - 2.428_592_2_f32 * m_ + 0.450_593_7_f32 * s_;
    let ok_b = 0.025_904_037_f32 * l_ + 0.782_771_77_f32 * m_ - 0.808_675_77_f32 * s_;
    (ok_l, ok_a, ok_b)
}

#[inline]
fn lms_cbrt_to_linear_srgb(l_: f32, m_: f32, s_: f32) -> (f32, f32, f32) {
    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;
    (
        4.076_741_7_f32 * l3 - 3.307_711_6_f32 * m3 + 0.230_969_94_f32 * s3,
        -1.268_438_0_f32 * l3 + 2.609_757_4_f32 * m3 - 0.341_319_40_f32 * s3,
        -0.004_196_086_f32 * l3 - 0.703_418_60_f32 * m3 + 1.707_614_7_f32 * s3,
    )
}

/// Converts OKLab `(L, a, b)` coordinates to unclamped linear sRGB `(r, g, b)`.
/// Any component outside `[0.0, 1.0]` lies outside the sRGB gamut.
#[inline]
fn oklab_to_linear_srgb(l: f32, a: f32, b: f32) -> (f32, f32, f32) {
    let l_ = l + 0.396_337_78_f32 * a + 0.215_803_76_f32 * b;
    let m_ = l - 0.105_561_35_f32 * a - 0.063_854_17_f32 * b;
    let s_ = l - 0.089_484_18_f32 * a - 1.291_485_5_f32 * b;
    lms_cbrt_to_linear_srgb(l_, m_, s_)
}

/// Converts OKLab `(L, a, b)` coordinates to an opaque sRGB `Color32`
/// (NaN-safe; out-of-gamut linear channels saturate into `0..=255`).
#[inline]
#[allow(dead_code)]
pub fn oklab_to_srgb(l: f32, a: f32, b: f32) -> Color32 {
    if !(l.is_finite() && a.is_finite() && b.is_finite()) {
        return Color32::BLACK;
    }
    let (r_lin, g_lin, b_lin) = oklab_to_linear_srgb(l, a, b);
    Color32::from_rgb(
        linear_to_srgb_u8(r_lin),
        linear_to_srgb_u8(g_lin),
        linear_to_srgb_u8(b_lin),
    )
}

/// Converts OKLCH `(L, C, hue_deg)` coordinates to an opaque sRGB `Color32`
/// (NaN-safe; negative chroma clamps to `0.0`).
#[inline]
#[allow(dead_code)]
pub fn oklch_to_srgb(l: f32, c: f32, hue_deg: f32) -> Color32 {
    if !(l.is_finite() && c.is_finite() && hue_deg.is_finite()) {
        return Color32::BLACK;
    }
    let chroma = c.max(0.0_f32);
    let h = hue_deg.to_radians();
    oklab_to_srgb(l, chroma * h.cos(), chroma * h.sin())
}

#[inline]
fn in_srgb_gamut(r: f32, g: f32, b: f32) -> bool {
    (0.0_f32..=1.0_f32).contains(&r)
        && (0.0_f32..=1.0_f32).contains(&g)
        && (0.0_f32..=1.0_f32).contains(&b)
}

/// Evaluates OKLCH `(l, c, h)` in linear sRGB using precomputed LMS hue slopes
/// `(k_l, k_m, k_s)`, preserving exact hue and taking `c = target_c.min(C_max(l, h))`
/// so out-of-gamut lightness levels pull chroma cleanly to the sRGB boundary without
/// channel-clipping hue shift.
#[inline]
fn oklch_in_gamut_linear(
    l: f32,
    target_c: f32,
    k_l: f32,
    k_m: f32,
    k_s: f32,
) -> (f32, f32, f32) {
    let neutral = l * l * l;
    if target_c <= 0.0_f32 {
        return (neutral, neutral, neutral);
    }
    let to_lin = |c: f32| -> (f32, f32, f32) {
        lms_cbrt_to_linear_srgb(l + c * k_l, l + c * k_m, l + c * k_s)
    };
    let full = to_lin(target_c);
    if in_srgb_gamut(full.0, full.1, full.2) {
        return full;
    }
    let mut c_lo = 0.0_f32;
    let mut c_hi = target_c;
    let mut best = (neutral, neutral, neutral);
    for _ in 0..12 {
        let c_mid = 0.5_f32 * (c_lo + c_hi);
        let rgb = to_lin(c_mid);
        if in_srgb_gamut(rgb.0, rgb.1, rgb.2) {
            c_lo = c_mid;
            best = rgb;
        } else {
            c_hi = c_mid;
        }
    }
    best
}

/// Deterministic FNV-1a + Murmur3 avalanche 32-bit seed so neighboring persona
/// identifiers disperse cleanly across hues and crystal sigil facets.
#[inline]
#[allow(dead_code)]
pub fn persona_seed(id: &str) -> u32 {
    let mut hash = id.bytes().fold(0x811c_9dc5_u32, |h, byte| {
        (h ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    hash ^= hash >> 16;
    hash = hash.wrapping_mul(0x85eb_ca6b);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(0xc2b2_ae35);
    hash ^= hash >> 16;
    hash
}

/// Gamut-preserving OKLCH jewel color for a persona hue angle (`L = 0.76, C = 0.145`).
#[inline]
#[allow(dead_code)]
fn persona_jewel_color(hue_deg: f32) -> Color32 {
    if !hue_deg.is_finite() {
        return Color32::BLACK;
    }
    let (sin_h, cos_h) = hue_deg.to_radians().sin_cos();
    let k_l = 0.396_337_78_f32 * cos_h + 0.215_803_76_f32 * sin_h;
    let k_m = -0.105_561_35_f32 * cos_h - 0.063_854_17_f32 * sin_h;
    let k_s = -0.089_484_18_f32 * cos_h - 1.291_485_5_f32 * sin_h;
    let (r, g, b) = oklch_in_gamut_linear(PERSONA_JEWEL_L, PERSONA_JEWEL_C, k_l, k_m, k_s);
    Color32::from_rgb(
        linear_to_srgb_u8(r),
        linear_to_srgb_u8(g),
        linear_to_srgb_u8(b),
    )
}

/// Curated OKLCH jewel hues for built-in studio personas (spaced `>= 52°` across the
/// primary quintet to prevent blue-cluster collisions while remaining unmistakably iconic).
#[inline]
#[allow(dead_code)]
fn curated_persona_hue(id: &str) -> Option<f32> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 12 {
        return None;
    }
    let mut buf = [0_u8; 12];
    for (dst, &src) in buf.iter_mut().zip(trimmed.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    match &buf[..trimmed.len()] {
        b"kestrel" => Some(292.0_f32),
        b"lyra" => Some(234.0_f32),
        b"solis" => Some(74.0_f32),
        b"veritas" => Some(20.0_f32),
        b"orion" => Some(166.0_f32),
        b"mira" => Some(42.0_f32),
        b"tavi" => Some(294.0_f32),
        b"orin" => Some(168.0_f32),
        b"lea" => Some(232.0_f32),
        b"vale" => Some(78.0_f32),
        b"ada" | b"ada-atlas" => Some(346.0_f32),
        b"aster" => Some(72.0_f32),
        b"bryn" => Some(292.0_f32),
        b"cleo" => Some(166.0_f32),
        b"devon" => Some(234.0_f32),
        _ => None,
    }
}

/// Deterministic hashed hue spanning the 302° jewel arc (skipping muddy olive/chartreuse
/// `[88°..146°]`) for custom persona identifiers.
#[inline]
#[allow(dead_code)]
fn hashed_persona_hue(id: &str) -> f32 {
    let hash = persona_seed(id);
    let t = ((hash >> 8) as f32) / 16_777_216.0_f32;
    (JEWEL_ARC_START_DEG + t * JEWEL_ARC_SPAN_DEG) % 360.0_f32
}

/// Analytical OKLCH jewel hue engine anchoring built-in studio personas to maximally
/// separated jewel hues (`L = 0.76, C = 0.145`) and spanning the 302° jewel arc
/// (skipping muddy olive/chartreuse `[88°..146°]`) for custom IDs.
#[allow(dead_code)]
pub fn persona_color(id: &str) -> Color32 {
    let hue_deg = curated_persona_hue(id).unwrap_or_else(|| hashed_persona_hue(id));
    persona_jewel_color(hue_deg)
}

#[inline]
#[allow(dead_code)]
fn circular_hue_dist(a: f32, b: f32) -> f32 {
    let d = (a - b).abs() % 360.0_f32;
    d.min(360.0_f32 - d)
}

/// Deterministic cohort-aware OKLCH Golden-Angle persona color assigner.
///
/// - Deduplicates & sorts IDs canonically so input order never shifts hues.
/// - `N == 1` falls back directly to [`persona_color`].
/// - `2 <= N <= 6`: exact equidistant `360°/N` slots inside the 302° jewel arc
///   (`180°, 120°, 90°, 72°, 60°` — zero olive).
/// - `N == 7`: endpoints of the 302° jewel arc (`ΔH >= 50.33°`, wrap `58.0°` — zero olive).
/// - `N >= 8`: full 360° spacing (`45.0°` at `N=8`) + subtle even/odd OKLCH L/C micro-stagger.
/// - Slots are assigned in golden-angle (`137.508°`) order so adjacent personas jump
///   across opposite sides of the wheel.
#[allow(dead_code)]
pub fn cohort_persona_colors<'a, I>(ids: I) -> std::collections::BTreeMap<String, Color32>
where
    I: IntoIterator<Item = &'a str>,
{
    let sorted: std::collections::BTreeSet<&'a str> = ids
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let n = sorted.len();
    let mut out = std::collections::BTreeMap::new();
    if n == 0 {
        return out;
    }
    if n == 1 {
        if let Some(&only) = sorted.iter().next() {
            out.insert(only.to_owned(), persona_color(only));
        }
        return out;
    }

    let mut remaining: Vec<f32> = Vec::with_capacity(n);
    if n <= 6 {
        let step = 360.0_f32 / (n as f32);
        let margin = (step - OLIVE_GAP_DEG) * 0.5_f32;
        for i in 0..n {
            remaining.push((JEWEL_ARC_START_DEG + margin + (i as f32) * step) % 360.0_f32);
        }
    } else if n == 7 {
        let step = JEWEL_ARC_SPAN_DEG / 6.0_f32;
        for i in 0..n {
            remaining.push((JEWEL_ARC_START_DEG + (i as f32) * step) % 360.0_f32);
        }
    } else {
        let step = 360.0_f32 / (n as f32);
        for i in 0..n {
            remaining.push((142.5_f32 + (i as f32) * step) % 360.0_f32);
        }
    }

    let anchor = remaining[0];
    for (rank, id) in sorted.into_iter().enumerate() {
        let target = (anchor + (rank as f32) * GOLDEN_ANGLE_DEG) % 360.0_f32;
        let best_idx = remaining
            .iter()
            .enumerate()
            .min_by(|(_, &a), (_, &b)| {
                circular_hue_dist(a, target).total_cmp(&circular_hue_dist(b, target))
            })
            .map_or(0, |(idx, _)| idx);
        let hue = remaining.remove(best_idx);
        let (l, c) = if n >= 8 && rank % 2 == 1 {
            (0.73_f32, 0.120_f32)
        } else {
            (0.76_f32, 0.115_f32)
        };
        out.insert(id.to_owned(), oklch_to_srgb(l, c, hue));
    }
    out
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub canvas: Color32,
    pub panel: Color32,
    pub header: Color32,
    pub field: Color32,
    pub border: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub hover: Color32,
    pub selection: Color32,
    pub accent: Color32,
    /// Recessed optical aperture well inside persona sigils and instruments.
    pub plinth: Color32,
    /// 1px top inner bevel and lens catchlight sheen.
    pub specular: Color32,
    /// Ultra-fine Swiss grid and calibration dividers.
    pub hairline: Color32,
    /// Warm honey amber for evolution orbits and active highlights.
    pub amber: Color32,
    /// Theme-calibrated semantic tokens guaranteeing readable contrast on Studio surfaces.
    pub teal: Color32,
    pub coral: Color32,
    pub green: Color32,
    pub purple: Color32,
    pub blue: Color32,
    tighter: Color32,
    text_lum: f32,
    alt_text: Color32,
    alt_text_lum: f32,
}
impl Palette {
    pub fn new(dark: bool) -> Self {
        static DARK: OnceLock<Palette> = OnceLock::new();
        static LIGHT: OnceLock<Palette> = OnceLock::new();
        if dark {
            *DARK.get_or_init(|| Self::build(true))
        } else {
            *LIGHT.get_or_init(|| Self::build(false))
        }
    }

    fn build(dark: bool) -> Self {
        let mut p = if dark {
            Self {
                dark: true,
                canvas: Color32::from_rgb(20, 19, 23),
                panel: Color32::from_rgb(28, 28, 33),
                header: Color32::from_rgb(36, 36, 43),
                field: Color32::from_rgb(15, 16, 22),
                border: Color32::from_rgb(58, 59, 70),
                text: Color32::from_rgb(243, 238, 228),
                muted: Color32::from_rgb(178, 180, 192),
                hover: Color32::from_rgb(42, 46, 60),
                selection: Color32::from_rgb(52, 44, 46),
                accent: Color32::from_rgb(236, 170, 118),
                plinth: Color32::from_rgb(12, 13, 18),
                specular: Color32::from_rgba_unmultiplied(252, 240, 216, 24),
                hairline: Color32::from_rgb(40, 44, 58),
                amber: AMBER,
                teal: Color32::from_rgb(100, 206, 178),
                coral: Color32::from_rgb(240, 128, 134),
                green: Color32::from_rgb(116, 210, 158),
                purple: Color32::from_rgb(186, 148, 244),
                blue: Color32::from_rgb(118, 178, 244),
                tighter: Color32::TRANSPARENT,
                text_lum: 0.0_f32,
                alt_text: Color32::TRANSPARENT,
                alt_text_lum: 0.0_f32,
            }
        } else {
            Self {
                dark: false,
                canvas: Color32::from_rgb(240, 235, 225),
                panel: Color32::from_rgb(252, 250, 245),
                header: Color32::from_rgb(234, 227, 214),
                field: Color32::from_rgb(246, 242, 234),
                border: Color32::from_rgb(154, 144, 128),
                text: Color32::from_rgb(33, 30, 26),
                muted: Color32::from_rgb(82, 77, 68),
                hover: Color32::from_rgb(224, 216, 202),
                selection: Color32::from_rgb(238, 219, 200),
                accent: Color32::from_rgb(146, 56, 26),
                plinth: Color32::from_rgb(226, 219, 204),
                specular: Color32::from_rgba_unmultiplied(255, 253, 247, 215),
                hairline: Color32::from_rgb(219, 211, 196),
                amber: Color32::from_rgb(124, 74, 8),
                teal: Color32::from_rgb(12, 96, 82),
                coral: Color32::from_rgb(162, 38, 48),
                green: Color32::from_rgb(22, 98, 56),
                purple: Color32::from_rgb(92, 60, 160),
                blue: Color32::from_rgb(26, 78, 148),
                tighter: Color32::TRANSPARENT,
                text_lum: 0.0_f32,
                alt_text: Color32::TRANSPARENT,
                alt_text_lum: 0.0_f32,
            }
        };
        let text_lum = Self::relative_luminance(egui::Rgba::from(p.text));
        p.tighter = [
            p.panel,
            p.field,
            p.canvas,
            p.plinth,
            p.header,
            p.hover,
            p.selection,
        ]
        .into_iter()
        .min_by(|&a, &b| {
            let ca = Self::contrast_ratio(
                Self::relative_luminance(egui::Rgba::from(a)),
                text_lum,
            );
            let cb = Self::contrast_ratio(
                Self::relative_luminance(egui::Rgba::from(b)),
                text_lum,
            );
            ca.total_cmp(&cb)
        })
        .unwrap_or(p.header);
        p.text_lum = text_lum;
        p.alt_text = if text_lum > 0.5_f32 {
            Color32::from_rgb(33, 30, 26)
        } else {
            Color32::from_rgb(243, 238, 228)
        };
        p.alt_text_lum = Self::relative_luminance(egui::Rgba::from(p.alt_text));
        p
    }

    #[inline]
    fn relative_luminance_linear(r: f32, g: f32, b: f32) -> f32 {
        0.2126_f32 * r + 0.7152_f32 * g + 0.0722_f32 * b
    }

    fn relative_luminance(rgb: egui::Rgba) -> f32 {
        Self::relative_luminance_linear(rgb.r(), rgb.g(), rgb.b())
    }

    fn contrast_ratio(a: f32, b: f32) -> f32 {
        (a.max(b) + 0.05_f32) / (a.min(b) + 0.05_f32)
    }

    /// Preserve each status or persona's OKLCH hue while guaranteeing WCAG AA (`>= 4.55:1`,
    /// targeting `5.5:1`) across all seven Studio surfaces (`panel`, `field`, `canvas`,
    /// `plinth`, `header`, `hover`, and `selection`).
    pub fn ink(self, color: Color32) -> Color32 {
        self.ink_on(color, self.tighter)
    }

    /// Preserve a status or persona's OKLCH hue and maximum in-gamut chroma while
    /// guaranteeing WCAG AA (`>= 4.55:1`, targeting `5.5:1` for anti-aliased glyph
    /// headroom) against an arbitrary background fill `bg` (opaque or semi-transparent).
    pub fn ink_on(&self, color: Color32, bg: Color32) -> Color32 {
        let mode = usize::from(self.dark);
        let key = (u64::from(u32::from_ne_bytes(color.to_array())) << 32)
            | u64::from(u32::from_ne_bytes(bg.to_array()));
        if let Some(cached) = INK_CACHE.with(|cache| cache.borrow()[mode].get(&key).copied()) {
            return cached;
        }
        let computed = self.compute_ink_on(color, bg);
        INK_CACHE.with(|cache| {
            let mut tables = cache.borrow_mut();
            let table = &mut tables[mode];
            if table.len() >= INK_CACHE_LIMIT {
                table.clear();
            }
            table.insert(key, computed);
        });
        computed
    }

    fn compute_ink_on(&self, color: Color32, bg: Color32) -> Color32 {
        const TARGET_CONTRAST: f32 = 5.5_f32;
        const MIN_AA_CONTRAST: f32 = 4.55_f32;
        const ACHROMATIC_CHROMA: f32 = 0.015_f32;
        const L_MIN: f32 = 0.05_f32;
        const L_MAX: f32 = 0.98_f32;

        // Composite semi-transparent tinted fills over `self.header` (our structural
        // chrome surface in both Nocturnal Atelier Dark and Sunlit Vellum Light) so
        // resolved ink stays legible across `panel`, `field`, `canvas`, and `header`.
        let opaque_bg = if bg.a() == 255 {
            bg
        } else {
            self.header.blend(bg)
        };
        let surface = Self::relative_luminance(egui::Rgba::from(opaque_bg));
        let fg_opaque = if color.a() == 255 {
            color
        } else {
            color.to_opaque()
        };
        let value = Self::relative_luminance(egui::Rgba::from(fg_opaque));
        if Self::contrast_ratio(value, surface) >= TARGET_CONTRAST {
            return fg_opaque;
        }

        let (l0, a0, b0) = srgb_to_oklab(fg_opaque);
        let c0 = (a0 * a0 + b0 * b0).sqrt();
        // Keep achromatic inputs (like `p.muted` / neutral grays) strictly neutral (`C = 0`).
        let (target_c, cos_h, sin_h) = if c0 < ACHROMATIC_CHROMA || !c0.is_finite() {
            (0.0_f32, 1.0_f32, 0.0_f32)
        } else {
            (c0, a0 / c0, b0 / c0)
        };

        // Hue-only LMS slopes remain constant across the entire lightness binary search.
        let k_l = 0.396_337_78_f32 * cos_h + 0.215_803_76_f32 * sin_h;
        let k_m = -0.105_561_35_f32 * cos_h - 0.063_854_17_f32 * sin_h;
        let k_s = -0.089_484_18_f32 * cos_h - 1.291_485_5_f32 * sin_h;

        let light_ext = oklch_in_gamut_linear(L_MAX, target_c, k_l, k_m, k_s);
        let dark_ext = oklch_in_gamut_linear(L_MIN, target_c, k_l, k_m, k_s);
        let c_light = Self::contrast_ratio(
            Self::relative_luminance_linear(light_ext.0, light_ext.1, light_ext.2),
            surface,
        );
        let c_dark = Self::contrast_ratio(
            Self::relative_luminance_linear(dark_ext.0, dark_ext.1, dark_ext.2),
            surface,
        );
        let go_lighter = c_light >= c_dark;

        let (extreme_l, extreme_rgb, extreme_cr) = if go_lighter {
            (L_MAX, light_ext, c_light)
        } else {
            (L_MIN, dark_ext, c_dark)
        };

        let to_c32 = |(r, g, b): (f32, f32, f32)| -> Color32 {
            Color32::from_rgb(
                linear_to_srgb_u8(r),
                linear_to_srgb_u8(g),
                linear_to_srgb_u8(b),
            )
        };

        let fallback = || -> Color32 {
            let ordered: [(Color32, f32); 4] = if go_lighter {
                [
                    (self.text, self.text_lum),
                    (Color32::WHITE, WHITE_LUM),
                    (self.alt_text, self.alt_text_lum),
                    (Color32::BLACK, BLACK_LUM),
                ]
            } else {
                [
                    (self.text, self.text_lum),
                    (Color32::BLACK, BLACK_LUM),
                    (self.alt_text, self.alt_text_lum),
                    (Color32::WHITE, WHITE_LUM),
                ]
            };
            ordered
                .into_iter()
                .find(|&(_, lum)| Self::contrast_ratio(lum, surface) >= MIN_AA_CONTRAST)
                .map_or(self.text, |(c, _)| c)
        };

        // If the input is already at or beyond the search bound in the winning direction,
        // avoid pulling it backwards (reducing contrast).
        if (go_lighter && l0 >= L_MAX) || (!go_lighter && l0 <= L_MIN) {
            return if Self::contrast_ratio(value, surface) >= MIN_AA_CONTRAST {
                fg_opaque
            } else {
                fallback()
            };
        }

        // If even `L = 0.05` / `L = 0.98` cannot hit `5.5:1`, use it when it still passes
        // WCAG AA (`>= 4.55:1`); otherwise fall back cleanly (`self.text` / white / black).
        if extreme_cr < TARGET_CONTRAST {
            let cand = to_c32(extreme_rgb);
            return if Self::contrast_ratio(
                Self::relative_luminance(egui::Rgba::from(cand)),
                surface,
            ) >= MIN_AA_CONTRAST
            {
                cand
            } else {
                fallback()
            };
        }

        // Strictly monotonic luminance threshold along `L ∈ [L_MIN, L_MAX]`.
        let desired_lum = if go_lighter {
            TARGET_CONTRAST * (surface + 0.05_f32) - 0.05_f32
        } else {
            (surface + 0.05_f32) / TARGET_CONTRAST - 0.05_f32
        };
        let clamped_l0 = l0.clamp(L_MIN, L_MAX);
        let (mut lo, mut hi) = if go_lighter {
            (clamped_l0, L_MAX)
        } else {
            (L_MIN, clamped_l0)
        };
        let mut best_l = extreme_l;
        let mut best_rgb = extreme_rgb;

        for _ in 0..14 {
            let mid = 0.5_f32 * (lo + hi);
            let rgb = oklch_in_gamut_linear(mid, target_c, k_l, k_m, k_s);
            let y = Self::relative_luminance_linear(rgb.0, rgb.1, rgb.2);
            let meets = if go_lighter {
                y >= desired_lum
            } else {
                y <= desired_lum
            };
            if meets {
                best_l = mid;
                best_rgb = rgb;
                if go_lighter {
                    hi = mid;
                } else {
                    lo = mid;
                }
            } else if go_lighter {
                lo = mid;
            } else {
                hi = mid;
            }
        }

        let mut out = to_c32(best_rgb);
        // Guard against 8-bit sRGB quantization dipping slightly below `5.5:1`.
        let step = if go_lighter { 0.003_f32 } else { -0.003_f32 };
        let mut l_cur = best_l;
        for _ in 0..4 {
            if Self::contrast_ratio(Self::relative_luminance(egui::Rgba::from(out)), surface)
                >= TARGET_CONTRAST
            {
                break;
            }
            l_cur = (l_cur + step).clamp(L_MIN, L_MAX);
            out = to_c32(oklch_in_gamut_linear(l_cur, target_c, k_l, k_m, k_s));
            if l_cur == extreme_l {
                break;
            }
        }

        if Self::contrast_ratio(Self::relative_luminance(egui::Rgba::from(out)), surface)
            < MIN_AA_CONTRAST
        {
            return fallback();
        }
        out
    }

    /// Subtle semantic tinted surface wash calibrated for Nocturnal Atelier Dark vs Sunlit Vellum Light.
    pub fn wash(&self, color: Color32) -> Color32 {
        self.panel
            .lerp_to_gamma(color, if self.dark { 0.16_f32 } else { 0.09_f32 })
    }

    /// Calibrated semantic border blending `self.border` toward WCAG-safe `self.ink(color)`.
    pub fn border_for(&self, color: Color32) -> Color32 {
        let ink = self.ink(color);
        self.border
            .lerp_to_gamma(ink, if self.dark { 0.42_f32 } else { 0.56_f32 })
    }

    /// Resting card / folio elevation shadow (flat on software GL for fast llvmpipe in both
    /// themes; subtle ambient lift on hardware GL).
    pub fn shadow(&self) -> egui::Shadow {
        if crate::desktop::design::is_software_gl() {
            return egui::Shadow::NONE;
        }
        if self.dark {
            egui::Shadow {
                offset: [0, 3],
                blur: 10,
                spread: 0,
                color: Color32::from_rgba_unmultiplied(4, 5, 10, 88),
            }
        } else {
            egui::Shadow {
                offset: [0, 2],
                blur: 8,
                spread: 0,
                color: Color32::from_rgba_unmultiplied(28, 24, 20, 14),
            }
        }
    }

    /// Elevated floating shadow for windows, sheets, and overlays (reduced crisp blur on software GL).
    pub fn elevated_shadow(&self) -> egui::Shadow {
        let sw_gl = crate::desktop::design::is_software_gl();
        if self.dark {
            egui::Shadow {
                offset: [0, 8],
                blur: if sw_gl { 8 } else { 24 },
                spread: 0,
                color: Color32::from_rgba_unmultiplied(4, 5, 10, 148),
            }
        } else {
            egui::Shadow {
                offset: [0, 6],
                blur: if sw_gl { 8 } else { 24 },
                spread: 0,
                color: Color32::from_rgba_unmultiplied(28, 24, 20, 38),
            }
        }
    }

    /// Modal / sheet backdrop veil calibrated for Nocturnal Atelier Dark and Sunlit Vellum Light.
    pub fn backdrop_scrim(&self) -> Color32 {
        if self.dark {
            Color32::from_rgba_unmultiplied(6, 7, 12, 182)
        } else {
            Color32::from_rgba_unmultiplied(28, 24, 20, 108)
        }
    }

    /// Contrast-safe softer muted text token (`>= 4.65:1` WCAG AA across all seven Studio surfaces).
    pub fn muted_subtle(&self) -> Color32 {
        if self.dark {
            Color32::from_rgb(148, 152, 168)
        } else {
            Color32::from_rgb(98, 92, 82)
        }
    }
}
pub fn palette(ui: &Ui) -> Palette {
    Palette::new(ui.visuals().dark_mode)
}

#[allow(dead_code)]
pub fn font_display() -> egui::FontFamily {
    static FAMILY: OnceLock<egui::FontFamily> = OnceLock::new();
    FAMILY
        .get_or_init(|| egui::FontFamily::Name("Studio display".into()))
        .clone()
}

#[allow(dead_code)]
pub fn font_display_italic() -> egui::FontFamily {
    static FAMILY: OnceLock<egui::FontFamily> = OnceLock::new();
    FAMILY
        .get_or_init(|| egui::FontFamily::Name("Studio display italic".into()))
        .clone()
}

pub fn font_medium() -> egui::FontFamily {
    static FAMILY: OnceLock<egui::FontFamily> = OnceLock::new();
    FAMILY
        .get_or_init(|| egui::FontFamily::Name("Studio medium".into()))
        .clone()
}

pub fn font_semibold() -> egui::FontFamily {
    static FAMILY: OnceLock<egui::FontFamily> = OnceLock::new();
    FAMILY
        .get_or_init(|| egui::FontFamily::Name(FONT_SEMIBOLD.into()))
        .clone()
}

pub fn font_italic() -> egui::FontFamily {
    static FAMILY: OnceLock<egui::FontFamily> = OnceLock::new();
    FAMILY
        .get_or_init(|| egui::FontFamily::Name(FONT_ITALIC.into()))
        .clone()
}

pub fn font_mono_bold() -> egui::FontFamily {
    static FAMILY: OnceLock<egui::FontFamily> = OnceLock::new();
    FAMILY
        .get_or_init(|| egui::FontFamily::Name("Studio mono bold".into()))
        .clone()
}

/// Validate that `bytes` holds a well-formed TrueType/OpenType face 0 (single
/// SFNT or TTC collection) before handing it to `egui`/`epaint`, which panics
/// on malformed font payloads.
fn is_valid_sfnt_face0(bytes: &[u8]) -> bool {
    let read_u16 = |off: usize| -> Option<u16> {
        let slice = bytes.get(off..off + 2)?;
        Some(u16::from_be_bytes([slice[0], slice[1]]))
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let slice = bytes.get(off..off + 4)?;
        Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    };

    let Some(magic) = bytes.get(0..4) else {
        return false;
    };
    let sfnt_offset = if magic == b"ttcf" {
        let Some(num_faces) = read_u32(8) else {
            return false;
        };
        if num_faces == 0 {
            return false;
        }
        let Some(off) = read_u32(12) else {
            return false;
        };
        off as usize
    } else {
        0
    };

    let Some(face_magic) = bytes.get(sfnt_offset..sfnt_offset + 4) else {
        return false;
    };
    if !matches!(
        face_magic,
        b"\x00\x01\x00\x00" | b"OTTO" | b"true"
    ) {
        return false;
    }
    let Some(num_tables) = read_u16(sfnt_offset + 4).map(usize::from) else {
        return false;
    };
    if !(5..=128).contains(&num_tables) {
        return false;
    }
    let Some(dir_end) = sfnt_offset
        .checked_add(12)
        .and_then(|v| v.checked_add(num_tables.saturating_mul(16)))
    else {
        return false;
    };
    if dir_end > bytes.len() {
        return false;
    }

    let (
        mut has_head,
        mut has_hhea,
        mut has_maxp,
        mut has_hmtx,
        mut has_cmap,
        mut has_glyf,
        mut has_loca,
        mut has_cff,
    ) = (false, false, false, false, false, false, false, false);
    for i in 0..num_tables {
        let rec = sfnt_offset + 12 + i * 16;
        let Some(tag) = bytes.get(rec..rec + 4) else {
            return false;
        };
        let (Some(off), Some(len)) = (read_u32(rec + 8), read_u32(rec + 12)) else {
            return false;
        };
        let Some(end) = (off as usize).checked_add(len as usize) else {
            return false;
        };
        if end > bytes.len() {
            return false;
        }
        match tag {
            b"head" if len >= 54 => has_head = true,
            b"hhea" if len >= 36 => has_hhea = true,
            b"maxp" if len >= 6 => has_maxp = true,
            b"hmtx" if len >= 4 => has_hmtx = true,
            b"cmap" if len >= 4 => has_cmap = true,
            b"glyf" if len > 0 => has_glyf = true,
            b"loca" if len > 0 => has_loca = true,
            b"CFF " | b"CFF2" if len > 0 => has_cff = true,
            _ => {}
        }
    }
    let has_outlines = (has_glyf && has_loca) || has_cff;
    has_head && has_hhea && has_maxp && has_hmtx && has_cmap && has_outlines
}

/// Probe common system CJK fallback fonts at runtime so CJK ideographs and
/// punctuation render cleanly when present on the host without inflating the
/// embedded binary.
fn probe_system_cjk_fallback() -> Option<Vec<u8>> {
    const CANDIDATES: &[&str] = &[
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttf",
        "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "C:\\Windows\\Fonts\\meiryo.ttc",
        "C:\\Windows\\Fonts\\msyh.ttc",
    ];
    const MAX_SYSTEM_FONT_BYTES: u64 = 32 * 1024 * 1024;
    for path in CANDIDATES {
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if !meta.is_file() || meta.len() < 1024 || meta.len() > MAX_SYSTEM_FONT_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if is_valid_sfnt_face0(&bytes) {
            return Some(bytes);
        }
    }
    None
}

pub fn install_fonts(ctx: &egui::Context) {
    let installed_id = egui::Id::new("studio/fonts-installed");
    if ctx
        .data(|d| d.get_temp::<bool>(installed_id))
        .unwrap_or(false)
    {
        return;
    }
    let mut fonts = egui::FontDefinitions::default();
    for (name, bytes) in [
        ("Inter", ai_personas::vector_preview::INTER_REGULAR_TTF),
        (
            "Inter Medium",
            include_bytes!("fonts/Inter-Medium.ttf").as_slice(),
        ),
        (
            "Inter SemiBold",
            include_bytes!("fonts/Inter-SemiBold.ttf").as_slice(),
        ),
        (
            "Inter Italic",
            include_bytes!("fonts/Inter-Italic.ttf").as_slice(),
        ),
        (
            "Instrument Serif",
            include_bytes!("fonts/InstrumentSerif-Regular.ttf").as_slice(),
        ),
        (
            "Instrument Serif Italic",
            include_bytes!("fonts/InstrumentSerif-Italic.ttf").as_slice(),
        ),
        (
            "JetBrains Mono",
            include_bytes!("fonts/JetBrainsMono-Regular.ttf").as_slice(),
        ),
        (
            "JetBrains Mono SemiBold",
            include_bytes!("fonts/JetBrainsMono-SemiBold.ttf").as_slice(),
        ),
        (
            "DejaVu Sans Mono",
            ai_personas::vector_preview::DEJAVU_SANS_MONO_TTF,
        ),
        (
            "Fullwidth Fallback",
            include_bytes!("fonts/FullwidthFallback.ttf").as_slice(),
        ),
    ] {
        fonts
            .font_data
            .insert(name.into(), egui::FontData::from_static(bytes).into());
    }

    static SYSTEM_CJK_FALLBACK_STATIC: OnceLock<Option<&'static [u8]>> = OnceLock::new();
    let has_system_cjk = if let Some(cjk_bytes) = *SYSTEM_CJK_FALLBACK_STATIC.get_or_init(|| {
        probe_system_cjk_fallback()
            .map(|cjk_bytes| &*Box::leak(cjk_bytes.into_boxed_slice()))
    }) {
        fonts.font_data.insert(
            "System CJK Fallback".into(),
            egui::FontData::from_static(cjk_bytes).into(),
        );
        true
    } else {
        false
    };

    let prop = fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default();
    prop.insert(0, "Inter".into());
    prop.insert(1, "Fullwidth Fallback".into());
    if has_system_cjk {
        prop.insert(2, "System CJK Fallback".into());
    }
    // Append embedded DejaVu Sans Mono at the VERY END of Proportional fallback so geometric
    // UI symbols (`▾`, `▸`, `☐`, `☑`) missing from Inter & stock fallbacks never render as `□`
    // while normal Latin/CJK text stays 100% proportional Inter.
    prop.push("DejaVu Sans Mono".into());

    let mono = fonts
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default();
    mono.insert(0, "JetBrains Mono".into());
    mono.insert(1, "DejaVu Sans Mono".into());
    mono.insert(2, "Fullwidth Fallback".into());
    if has_system_cjk {
        mono.insert(3, "System CJK Fallback".into());
    }

    let prop_chain = fonts.families[&egui::FontFamily::Proportional].clone();
    let mono_chain = fonts.families[&egui::FontFamily::Monospace].clone();

    for (family, face) in [
        (font_display(), "Instrument Serif"),
        (font_display_italic(), "Instrument Serif Italic"),
        (font_medium(), "Inter Medium"),
        (font_semibold(), "Inter SemiBold"),
        (font_italic(), "Inter Italic"),
    ] {
        let mut faces = prop_chain.clone();
        faces.insert(0, face.into());
        fonts.families.insert(family, faces);
    }

    let mut mono_bold_faces = mono_chain;
    mono_bold_faces.insert(0, "JetBrains Mono SemiBold".into());
    fonts.families.insert(font_mono_bold(), mono_bold_faces);

    ctx.set_fonts(fonts);
    ctx.data_mut(|d| d.insert_temp(installed_id, true));
}
pub fn apply(ctx: &egui::Context, dark: bool, zoom: f32) {
    let prev_dark = ctx.style().visuals.dark_mode;
    if prev_dark != dark {
        THEME_EPOCH.fetch_add(1, Ordering::Relaxed);
        THEME_CHANGED_PASS.store(ctx.cumulative_pass_nr(), Ordering::Relaxed);
        ctx.request_repaint();
    }
    let p = Palette::new(dark);
    let sw_gl = crate::desktop::design::is_software_gl();
    let mut style = egui::Style::default();
    if sw_gl {
        style.animation_time = 0.0;
    }
    style.visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    style.spacing.item_spacing = egui::vec2(6.0, 5.0);
    style.spacing.button_padding = egui::vec2(9.0, 4.0);
    style.spacing.interact_size = egui::vec2(CONTROL_H, CONTROL_H);
    style.spacing.window_margin = egui::Margin::same(14);
    style.spacing.menu_margin = egui::Margin::same(6);
    style.spacing.tooltip_width = 360.0;
    style.spacing.combo_width = 160.0;
    style.spacing.indent = 16.0;
    style.spacing.scroll.floating = true;
    style.spacing.scroll.bar_width = 6.0;
    style.spacing.scroll.floating_width = 2.0;
    style.spacing.scroll.floating_allocated_width = 0.0;
    style.spacing.scroll.bar_inner_margin = 3.0;
    style.spacing.scroll.bar_outer_margin = 2.0;
    style.spacing.scroll.handle_min_length = 28.0;
    style.spacing.scroll.foreground_color = true;
    style.spacing.scroll.dormant_background_opacity = 0.0;
    style.spacing.scroll.active_background_opacity = 0.0;
    style.spacing.scroll.interact_background_opacity = 0.22;
    style.spacing.scroll.dormant_handle_opacity = 0.26;
    style.spacing.scroll.active_handle_opacity = 0.48;
    style.spacing.scroll.interact_handle_opacity = 0.72;
    for (text, size) in [
        (egui::TextStyle::Body, BODY_TEXT),
        (egui::TextStyle::Small, SMALL_TEXT),
    ] {
        style.text_styles.insert(text, FontId::proportional(size));
    }
    style
        .text_styles
        .insert(egui::TextStyle::Button, FontId::new(BUTTON_TEXT, font_medium()));
    style
        .text_styles
        .insert(egui::TextStyle::Heading, FontId::new(HEADING_TEXT, font_semibold()));
    style
        .text_styles
        .insert(egui::TextStyle::Monospace, FontId::monospace(MONO_TEXT));
    let v = &mut style.visuals;
    let strong = if dark {
        Color32::from_rgb(252, 247, 238)
    } else {
        Color32::from_rgb(24, 21, 18)
    };
    let control_border = if dark {
        Color32::from_rgb(92, 102, 126)
    } else {
        Color32::from_rgb(130, 122, 108)
    };
    let hovered_border = if dark {
        Color32::from_rgb(126, 136, 162)
    } else {
        Color32::from_rgb(98, 92, 82)
    };
    v.panel_fill = p.panel;
    v.window_fill = p.panel;
    v.extreme_bg_color = p.field;
    v.text_edit_bg_color = Some(p.field);
    v.code_bg_color = p.field;
    v.faint_bg_color = p.panel.lerp_to_gamma(p.header, if dark { 0.32 } else { 0.28 });
    v.weak_text_color = Some(p.muted);
    v.selection.bg_fill = p.selection;
    v.selection.stroke = Stroke::new(1.0_f32, strong);
    v.hyperlink_color = p.accent;
    v.text_cursor.stroke = Stroke::new(2.0_f32, p.accent);
    v.warn_fg_color = p.ink(ACCENT);
    v.error_fg_color = p.ink(CORAL);
    v.window_corner_radius = egui::CornerRadius::from(RADIUS_MD);
    v.menu_corner_radius = egui::CornerRadius::from(RADIUS_SM);
    v.window_stroke = Stroke::new(1.0_f32, p.border);
    v.window_shadow = p.elevated_shadow();
    v.popup_shadow = egui::Shadow {
        offset: [0, 4],
        blur: if sw_gl { 6 } else { 14 },
        spread: 0,
        color: if dark {
            Color32::from_rgba_unmultiplied(4, 5, 10, 124)
        } else {
            Color32::from_rgba_unmultiplied(28, 24, 20, 28)
        },
    };
    v.disabled_alpha = 0.62_f32;
    v.widgets.noninteractive.bg_stroke =
        Stroke::new(1.0_f32, if dark { p.border } else { p.hairline });
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.widgets.noninteractive.bg_fill = p.panel;
    v.widgets.noninteractive.weak_bg_fill = p.header;
    v.widgets.noninteractive.corner_radius = egui::CornerRadius::from(RADIUS_SM);
    v.widgets.inactive.weak_bg_fill = p.header;
    v.widgets.inactive.bg_fill = p.header;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, control_border);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.widgets.hovered.weak_bg_fill = p.hover;
    v.widgets.hovered.bg_fill = p.hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, hovered_border);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.widgets.active.weak_bg_fill = p.selection;
    v.widgets.active.bg_fill = p.selection;
    v.widgets.active.bg_stroke = Stroke::new(1.5_f32, strong);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, strong);
    for widget in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        widget.corner_radius = egui::CornerRadius::from(RADIUS_SM);
        widget.expansion = 0.0;
    }
    v.widgets.open.weak_bg_fill = p.header;
    v.widgets.open.bg_fill = p.hover;
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, p.border.lerp_to_gamma(p.accent, 0.55_f32));
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.collapsing_header_frame = false;
    v.indent_has_left_vline = true;
    ctx.set_style(style);
    if sw_gl {
        let disable_feathering = ctx.pixels_per_point() >= 1.5
            || crate::desktop::design::framebuffer_pixels() >= 4_000_000;
        ctx.tessellation_options_mut(|opts| {
            opts.bezier_tolerance = 0.75;
            opts.round_text_to_pixels = true;
            opts.round_rects_to_pixels = true;
            opts.round_line_segments_to_pixels = true;
            if disable_feathering {
                opts.feathering = false;
            }
        });
    }
    ctx.set_zoom_factor(if zoom.is_finite() { zoom.clamp(MIN_ZOOM, MAX_ZOOM) } else { 1.0 });
}

pub fn badge(ui: &mut Ui, text: &str, color: Color32) {
    let p = palette(ui);
    let tint = p.ink(color);
    let fill = tint.gamma_multiply(if p.dark { 0.13_f32 } else { 0.10_f32 });
    let ink = p.ink_on(color, fill);
    let rich = RichText::new(text).size(CAPTION_TEXT).color(ink);
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(
            0.75_f32,
            tint.gamma_multiply(if p.dark { 0.34_f32 } else { 0.28_f32 }),
        ))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .corner_radius(RADIUS_XS);
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let desired = galley.size() + frame.total_margin().sum();
    ui.allocate_ui_with_layout(
        desired,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            frame.show(ui, |ui| {
                ui.add(
                    egui::Label::new(galley)
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(false),
                );
            });
        },
    );
}
/// High-emphasis primary action button widget that delegates to [`primary_btn`]
/// (or [`disabled_action_btn`] when disabled).
pub struct PrimaryButton<'a> {
    label: &'a str,
}

impl egui::Widget for PrimaryButton<'_> {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        primary_btn(ui, self.label)
    }
}

/// High-emphasis primary action button widget that delegates to [`primary_btn`],
/// automatically using live theme palette, hover/active states, and calibrated
/// WCAG-AA neutral disabled styling when wrapped in `ui.add_enabled(...)`.
pub fn primary<'a>(label: &'a str) -> PrimaryButton<'a> {
    PrimaryButton { label }
}

fn disabled_action_btn(ui: &mut Ui, label: &str, p: Palette) -> egui::Response {
    let fill = p.header;
    let stroke = Stroke::new(1.0_f32, p.border);
    let ink = p.muted;
    ui.scope(|ui| {
        // Keep interaction/AccessKit disabled while painting a clearly legible recessed
        // fill (`p.header`), crisp `1.0px p.border` stroke, and `p.muted` ink (`>= 6.5:1`
        // contrast in both Nocturnal Atelier Dark and Sunlit Vellum Light) instead of
        // disappearing into the bar under `disabled_alpha`.
        if ui.is_visible() {
            ui.set_opacity(1.0_f32);
        }
        let w = &mut ui.visuals_mut().widgets;
        for widget in [
            &mut w.noninteractive,
            &mut w.inactive,
            &mut w.hovered,
            &mut w.active,
        ] {
            widget.weak_bg_fill = fill;
            widget.bg_fill = fill;
            widget.bg_stroke = stroke;
            widget.fg_stroke = Stroke::new(1.0_f32, ink);
        }
        ui.add(
            egui::Button::new(
                RichText::new(label)
                    .font(FontId::new(BUTTON_TEXT, font_semibold()))
                    .color(ink),
            )
            .corner_radius(RADIUS_SM)
            .wrap_mode(egui::TextWrapMode::Extend),
        )
    })
    .inner
}

fn filled_action_btn(
    ui: &mut Ui,
    label: &str,
    p: Palette,
    fill: Color32,
    hover: Color32,
    active: Color32,
    ink: Color32,
) -> egui::Response {
    if !ui.is_enabled() {
        return disabled_action_btn(ui, label, p);
    }
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        w.inactive.weak_bg_fill = fill;
        w.inactive.bg_fill = fill;
        w.inactive.bg_stroke = Stroke::new(1.0_f32, fill);
        w.inactive.fg_stroke = Stroke::new(1.0_f32, ink);
        w.hovered.weak_bg_fill = hover;
        w.hovered.bg_fill = hover;
        w.hovered.bg_stroke = Stroke::new(1.0_f32, p.text);
        w.hovered.fg_stroke = Stroke::new(1.0_f32, ink);
        w.active.weak_bg_fill = active;
        w.active.bg_fill = active;
        w.active.bg_stroke = Stroke::new(1.5_f32, p.text);
        w.active.fg_stroke = Stroke::new(1.0_f32, ink);
        ui.add(
            egui::Button::new(
                RichText::new(label)
                    .font(FontId::new(BUTTON_TEXT, font_semibold()))
                    .color(ink),
            )
            .corner_radius(RADIUS_SM)
            .wrap_mode(egui::TextWrapMode::Extend),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
    })
    .inner
}

/// Palette-aware high-emphasis primary action button with WCAG-AA contrast and pointing-hand cursor.
pub fn primary_btn(ui: &mut Ui, label: &str) -> egui::Response {
    let p = palette(ui);
    let (fill, hover, active, ink) = if p.dark {
        (
            Color32::from_rgb(232, 180, 104),
            Color32::from_rgb(242, 194, 122),
            Color32::from_rgb(214, 162, 86),
            Color32::from_rgb(22, 18, 14),
        )
    } else {
        (
            Color32::from_rgb(158, 66, 36),
            Color32::from_rgb(142, 56, 28),
            Color32::from_rgb(124, 46, 22),
            Color32::from_rgb(252, 250, 245),
        )
    };
    filled_action_btn(ui, label, p, fill, hover, active, ink)
}

/// Palette-aware destructive action button with WCAG-AA contrast and pointing-hand cursor.
pub fn danger_btn(ui: &mut Ui, label: &str) -> egui::Response {
    let p = palette(ui);
    let (fill, hover, active, ink) = if p.dark {
        (
            Color32::from_rgb(240, 128, 134),
            Color32::from_rgb(248, 146, 152),
            Color32::from_rgb(222, 110, 116),
            Color32::from_rgb(22, 18, 14),
        )
    } else {
        (
            Color32::from_rgb(166, 42, 52),
            Color32::from_rgb(148, 34, 44),
            Color32::from_rgb(128, 28, 36),
            Color32::from_rgb(252, 250, 245),
        )
    };
    filled_action_btn(ui, label, p, fill, hover, active, ink)
}

/// Subtle semantic-wash action button with WCAG-AA ink on its fill and pointing-hand cursor.
pub fn tinted_btn(ui: &mut Ui, label: &str, tone: Color32) -> egui::Response {
    let p = palette(ui);
    if !ui.is_enabled() {
        return disabled_action_btn(ui, label, p);
    }
    let fill = p.wash(tone);
    let ink = p.ink_on(tone, fill);
    let border = p.border_for(tone);
    let hover_fill = p
        .panel
        .lerp_to_gamma(tone, if p.dark { 0.24_f32 } else { 0.15_f32 });
    let hover_ink = p.ink_on(tone, hover_fill);
    let active_fill = p
        .panel
        .lerp_to_gamma(tone, if p.dark { 0.30_f32 } else { 0.21_f32 });
    let active_ink = p.ink_on(tone, active_fill);
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        w.inactive.weak_bg_fill = fill;
        w.inactive.bg_fill = fill;
        w.inactive.bg_stroke = Stroke::new(1.0_f32, border);
        w.inactive.fg_stroke = Stroke::new(1.0_f32, ink);
        w.hovered.weak_bg_fill = hover_fill;
        w.hovered.bg_fill = hover_fill;
        w.hovered.bg_stroke = Stroke::new(1.0_f32, hover_ink.gamma_multiply(0.75_f32));
        w.hovered.fg_stroke = Stroke::new(1.0_f32, hover_ink);
        w.active.weak_bg_fill = active_fill;
        w.active.bg_fill = active_fill;
        w.active.bg_stroke = Stroke::new(1.25_f32, active_ink);
        w.active.fg_stroke = Stroke::new(1.0_f32, active_ink);
        ui.add(
            egui::Button::new(
                RichText::new(label).font(FontId::new(BUTTON_TEXT, font_semibold())),
            )
            .corner_radius(RADIUS_SM)
            .wrap_mode(egui::TextWrapMode::Extend),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
    })
    .inner
}

/// Quiet borderless-at-rest Studio button that reveals a surface on hover/focus.
pub fn ghost_btn(ui: &mut Ui, label: &str) -> egui::Response {
    let p = palette(ui);
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        w.inactive.fg_stroke = Stroke::new(1.0_f32, p.muted);
        w.hovered.weak_bg_fill = p.hover;
        w.hovered.bg_fill = p.hover;
        w.hovered.bg_stroke = Stroke::new(1.0_f32, p.hairline);
        w.hovered.fg_stroke = Stroke::new(1.0_f32, p.text);
        w.active.weak_bg_fill = p.selection;
        w.active.bg_fill = p.selection;
        w.active.bg_stroke = Stroke::new(1.0_f32, p.border);
        w.active.fg_stroke = Stroke::new(1.0_f32, p.text);
        ui.add(
            egui::Button::new(RichText::new(label).font(FontId::new(BUTTON_TEXT, font_medium())))
                .corner_radius(RADIUS_SM)
                .frame_when_inactive(false)
                .wrap_mode(egui::TextWrapMode::Extend),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
    })
    .inner
}

#[derive(Clone, Copy)]
pub enum Icon {
    Search,
    Folder,
    Task,
    People,
    Conversation,
    Files,
    Questions,
    Activity,
    Refresh,
    Settings,
    Close,
    ChevronDown,
    ChevronRight,
    Check,
    Alert,
    Plus,
    Copy,
}
pub fn glyph(ui: &mut Ui, icon: Icon, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
    paint_icon(ui.painter(), rect, icon, color);
}
pub fn paint_icon(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    let at = |x: f32, y: f32| {
        Pos2::new(
            rect.left() + x * rect.width(),
            rect.top() + y * rect.height(),
        )
    };
    let stroke = Stroke::new(1.4_f32, color);
    let line = |points: &[(f32, f32)]| {
        painter.add(egui::Shape::line(
            points.iter().map(|&(x, y)| at(x, y)).collect(),
            stroke,
        ));
    };
    let box_at = |x: f32, y: f32, w: f32, h: f32| {
        painter.rect_stroke(
            Rect::from_min_max(at(x, y), at(x + w, y + h)),
            1,
            stroke,
            egui::StrokeKind::Inside,
        );
    };
    match icon {
        Icon::Search => {
            painter.circle_stroke(at(0.43, 0.42), rect.width() * 0.28, stroke);
            line(&[(0.63, 0.63), (0.91, 0.91)]);
        }
        Icon::Folder => {
            line(&[
                (0.1, 0.8),
                (0.1, 0.22),
                (0.4, 0.22),
                (0.5, 0.35),
                (0.9, 0.35),
                (0.9, 0.8),
                (0.1, 0.8),
            ]);
        }
        Icon::Task => {
            line(&[
                (0.35, 0.17),
                (0.18, 0.17),
                (0.18, 0.88),
                (0.82, 0.88),
                (0.82, 0.17),
                (0.65, 0.17),
            ]);
            box_at(0.35, 0.10, 0.30, 0.14);
            line(&[(0.29, 0.46), (0.37, 0.54), (0.50, 0.39)]);
            line(&[(0.57, 0.47), (0.71, 0.47)]);
            line(&[(0.31, 0.69), (0.71, 0.69)]);
        }
        Icon::Files => {
            line(&[
                (0.22, 0.9),
                (0.22, 0.1),
                (0.65, 0.1),
                (0.82, 0.3),
                (0.82, 0.9),
                (0.22, 0.9),
            ]);
            line(&[(0.65, 0.1), (0.65, 0.3), (0.82, 0.3)]);
            line(&[(0.36, 0.50), (0.68, 0.50)]);
            line(&[(0.36, 0.68), (0.68, 0.68)]);
        }
        Icon::People => {
            painter.circle_stroke(at(0.5, 0.3), rect.width() * 0.17, stroke);
            line(&[
                (0.16, 0.88),
                (0.21, 0.67),
                (0.38, 0.57),
                (0.62, 0.57),
                (0.79, 0.67),
                (0.84, 0.88),
            ]);
        }
        Icon::Conversation => {
            line(&[
                (0.1, 0.17),
                (0.9, 0.17),
                (0.9, 0.7),
                (0.45, 0.7),
                (0.24, 0.9),
                (0.24, 0.7),
                (0.1, 0.7),
                (0.1, 0.17),
            ]);
            line(&[(0.28, 0.38), (0.72, 0.38)]);
            line(&[(0.28, 0.52), (0.56, 0.52)]);
        }
        Icon::Questions => {
            let unit = rect.width().min(rect.height());
            painter.circle_stroke(at(0.5, 0.5), unit * 0.40, stroke);
            line(&[
                (0.38, 0.37),
                (0.42, 0.29),
                (0.51, 0.27),
                (0.60, 0.31),
                (0.61, 0.40),
                (0.50, 0.50),
                (0.50, 0.58),
            ]);
            painter.circle_filled(at(0.50, 0.71), (unit * 0.065).max(1.0_f32), color);
        }
        Icon::Activity => {
            line(&[
                (0.05, 0.55),
                (0.28, 0.55),
                (0.4, 0.16),
                (0.57, 0.88),
                (0.7, 0.4),
                (0.8, 0.55),
                (0.95, 0.55),
            ]);
        }
        Icon::Refresh => {
            line(&[
                (0.83, 0.38),
                (0.7, 0.2),
                (0.4, 0.14),
                (0.16, 0.33),
                (0.13, 0.64),
                (0.37, 0.85),
                (0.68, 0.8),
                (0.83, 0.64),
            ]);
            line(&[(0.84, 0.13), (0.84, 0.39), (0.58, 0.39)]);
        }
        Icon::Settings => {
            for y in [0.25, 0.5, 0.75] {
                line(&[(0.1, y), (0.9, y)]);
            }
            for (x, y) in [(0.34, 0.25), (0.65, 0.5), (0.43, 0.75)] {
                painter.circle_filled(at(x, y), rect.width() * 0.08, color);
            }
        }
        Icon::Close => {
            line(&[(0.22, 0.22), (0.78, 0.78)]);
            line(&[(0.78, 0.22), (0.22, 0.78)]);
        }
        Icon::ChevronDown => {
            line(&[(0.20, 0.36), (0.50, 0.66), (0.80, 0.36)]);
        }
        Icon::ChevronRight => {
            line(&[(0.36, 0.20), (0.66, 0.50), (0.36, 0.80)]);
        }
        Icon::Check => {
            line(&[(0.18, 0.54), (0.42, 0.78), (0.84, 0.26)]);
        }
        Icon::Alert => {
            let unit = rect.width().min(rect.height());
            line(&[(0.50, 0.14), (0.88, 0.84), (0.12, 0.84), (0.50, 0.14)]);
            line(&[(0.50, 0.38), (0.50, 0.58)]);
            painter.circle_filled(at(0.50, 0.72), (unit * 0.065).max(1.0_f32), color);
        }
        Icon::Plus => {
            line(&[(0.50, 0.18), (0.50, 0.82)]);
            line(&[(0.18, 0.50), (0.82, 0.50)]);
        }
        Icon::Copy => {
            box_at(0.34, 0.34, 0.50, 0.52);
            line(&[(0.16, 0.66), (0.16, 0.16), (0.66, 0.16)]);
        }
    }
}
pub fn icon_button(ui: &mut Ui, icon: Icon, label: &str) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(CONTROL_H, CONTROL_H), egui::Sense::click());
    let visuals = ui.style().interact(&response);
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, RADIUS_SM, visuals.weak_bg_fill);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            RADIUS_SM,
            Stroke::new(1.0_f32, palette(ui).accent),
            egui::StrokeKind::Inside,
        );
    }
    paint_icon(
        ui.painter(),
        rect.shrink(5.0),
        icon,
        visuals.fg_stroke.color,
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(label)
}

/// Shared document formatting preserves the retained source text.
pub fn message_body(ui: &mut Ui, text: &str) {
    super::document::markdown(ui, text);
}

/// Split a filename or path into `(stem, ext_with_dot)` when the leaf carries a
/// real file extension (e.g. `.py`, `.mp3`, `.kicad_pcb`).
fn split_filename_ext(text: &str) -> (&str, &str) {
    let base_start = text.rfind(['/', '\\']).map_or(0, |i| i + 1);
    let base = &text[base_start..];
    if let Some(dot) = base.rfind('.') {
        let ext = &base[dot..];
        let ext_chars = ext.chars().count();
        if dot > 0
            && (2..=12).contains(&ext_chars)
            && !ext[1..].chars().any(|c| c.is_whitespace() || c == '.')
        {
            return (&text[..base_start + dot], ext);
        }
    }
    (text, "")
}

/// Middle-elide `stem_chars` to `kept_stem` characters while preserving `ext`
/// intact and keeping `…` separated from `.` so narrow cards never render
/// four-dot runs like `extract_instrumental.…` or `extract_instrum….py`.
fn build_elided_filename(stem_chars: &[char], kept_stem: usize, ext: &str) -> String {
    let n = stem_chars.len();
    if kept_stem >= n {
        let mut out: String = stem_chars.iter().collect();
        out.push_str(ext);
        return out;
    }
    let tail_len = if kept_stem <= 2 {
        usize::from(kept_stem >= 2)
    } else {
        (kept_stem / 3).clamp(2, 6).min(kept_stem - 1)
    };
    let head_len = kept_stem.saturating_sub(tail_len).max(1);

    let mut tail_start = n.saturating_sub(tail_len);
    let mut tail_end = n;
    while tail_start < tail_end
        && (stem_chars[tail_start] == '.' || stem_chars[tail_start].is_whitespace())
    {
        tail_start += 1;
    }
    if !ext.is_empty() {
        while tail_end > tail_start && stem_chars[tail_end - 1] == '.' {
            tail_end -= 1;
        }
    }

    let mut head_end = head_len.min(tail_start);
    while head_end > 0
        && (stem_chars[head_end - 1] == '.' || stem_chars[head_end - 1].is_whitespace())
    {
        head_end -= 1;
    }
    if head_end == 0 && head_len > 0 {
        if let Some(first_non_dot) = stem_chars[..tail_start]
            .iter()
            .position(|c| *c != '.' && !c.is_whitespace())
        {
            head_end = first_non_dot + 1;
        }
    }

    let mut fallback_tail_char: Option<char> = None;
    if tail_start >= tail_end && !ext.is_empty() {
        for idx in (head_end..n).rev() {
            let c = stem_chars[idx];
            if c != '.' && !c.is_whitespace() {
                fallback_tail_char = Some(c);
                break;
            }
        }
    }

    let mut out = String::with_capacity(kept_stem + ext.len() + 4);
    for &c in &stem_chars[..head_end] {
        out.push(c);
    }
    out.push('…');
    if tail_len > 0 && tail_start < tail_end {
        for &c in &stem_chars[tail_start..tail_end] {
            out.push(c);
        }
    } else if let Some(c) = fallback_tail_char {
        out.push(c);
    }
    out.push_str(ext);
    out
}

fn elide_prefix_no_dot_run(
    ui: &Ui,
    text: &str,
    cap_w: f32,
    build_rich: &impl Fn(&str) -> RichText,
) -> (String, Arc<egui::Galley>) {
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 1_usize;
    let mut hi = chars.len().saturating_sub(1);
    let mut best: Option<(String, Arc<egui::Galley>)> = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let mut end = mid;
        while end > 0 && (chars[end - 1] == '.' || chars[end - 1].is_whitespace()) {
            end -= 1;
        }
        let mut cand = String::with_capacity(end * 4 + 4);
        for &c in &chars[..end] {
            cand.push(c);
        }
        cand.push('…');
        let galley = egui::WidgetText::from(build_rich(&cand)).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        );
        if galley.size().x <= cap_w {
            best = Some((cand, galley));
            lo = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
    }
    if let Some(found) = best {
        return found;
    }
    let ellipsis = "…".to_owned();
    let galley = egui::WidgetText::from(build_rich(&ellipsis)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    (ellipsis, galley)
}

const ELIDE_CACHE_LIMIT: usize = 2048;

struct ElideCacheKey {
    epoch: u64,
    text: String,
    width_bucket_px: u32,
    font_size_bucket: u32,
    font_family: egui::FontFamily,
    letter_spacing_q: i32,
    italics: bool,
}

impl ElideCacheKey {
    #[inline]
    fn matches(
        &self,
        epoch: u64,
        text: &str,
        width_bucket_px: u32,
        font_size_bucket: u32,
        font_family: &egui::FontFamily,
        letter_spacing_q: i32,
        italics: bool,
    ) -> bool {
        self.epoch == epoch
            && self.width_bucket_px == width_bucket_px
            && self.font_size_bucket == font_size_bucket
            && self.letter_spacing_q == letter_spacing_q
            && self.italics == italics
            && self.text == text
            && &self.font_family == font_family
    }
}

fn elide_cache_hash(
    epoch: u64,
    text: &str,
    width_bucket_px: u32,
    font_size_bucket: u32,
    font_family: &egui::FontFamily,
    letter_spacing_q: i32,
    italics: bool,
) -> u64 {
    let mut h = super::fmt::FNV1A_64_OFFSET_BASIS;
    h = super::fmt::fnv1a_64_mix(h, &epoch.to_le_bytes());
    h = super::fmt::fnv1a_64_mix(h, &width_bucket_px.to_le_bytes());
    h = super::fmt::fnv1a_64_mix(h, &font_size_bucket.to_le_bytes());
    h = super::fmt::fnv1a_64_mix(h, &letter_spacing_q.to_le_bytes());
    h = super::fmt::fnv1a_64_mix(h, &[u8::from(italics)]);
    match font_family {
        egui::FontFamily::Proportional => h = super::fmt::fnv1a_64_mix(h, &[0]),
        egui::FontFamily::Monospace => h = super::fmt::fnv1a_64_mix(h, &[1]),
        egui::FontFamily::Name(name) => {
            h = super::fmt::fnv1a_64_mix(h, &[2]);
            h = super::fmt::fnv1a_64_mix(h, name.as_bytes());
        }
    }
    h = super::fmt::fnv1a_64_mix(h, &[0xff]);
    super::fmt::fnv1a_64_mix(h, text.as_bytes())
}

thread_local! {
    static ELIDE_CACHE: RefCell<HashMap<u64, (ElideCacheKey, Option<String>)>> =
        RefCell::new(HashMap::new());
}

fn compute_fit_filename<'a>(
    ui: &Ui,
    text: &'a str,
    cap_w: f32,
    build_rich: &impl Fn(&str) -> RichText,
) -> (Cow<'a, str>, Arc<egui::Galley>) {
    let full = egui::WidgetText::from(build_rich(text)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    if full.size().x <= cap_w {
        return (Cow::Borrowed(text), full);
    }

    let (stem, ext) = split_filename_ext(text);
    let stem_chars: Vec<char> = stem.chars().collect();
    if stem_chars.len() <= 2 {
        let (cand, galley) = elide_prefix_no_dot_run(ui, text, cap_w, build_rich);
        return (Cow::Owned(cand), galley);
    }

    let mut lo = 2_usize;
    let mut hi = stem_chars.len() - 1;
    let mut best: Option<(String, Arc<egui::Galley>)> = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let cand = build_elided_filename(&stem_chars, mid, ext);
        let galley = egui::WidgetText::from(build_rich(&cand)).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        );
        if galley.size().x <= cap_w {
            best = Some((cand, galley));
            lo = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
    }

    if let Some((cand, galley)) = best {
        return (Cow::Owned(cand), galley);
    }

    let (cand, galley) = elide_prefix_no_dot_run(ui, text, cap_w, build_rich);
    (Cow::Owned(cand), galley)
}

fn fit_filename_inner<'a>(
    ui: &Ui,
    text: &'a str,
    max_width: f32,
    build_rich: impl Fn(&str) -> RichText,
) -> (Cow<'a, str>, Option<Arc<egui::Galley>>) {
    if max_width.is_infinite() && max_width.is_sign_positive() {
        return (Cow::Borrowed(text), None);
    }
    let cap_w = if max_width.is_finite() {
        max_width.max(1.0_f32)
    } else {
        1.0_f32
    };
    let width_bucket_px = cap_w.floor().min(u32::MAX as f32) as u32;
    let bucket_w = (width_bucket_px as f32).max(1.0_f32);

    let probe_job = egui::WidgetText::from(build_rich("")).into_layout_job(
        ui.style(),
        egui::FontSelection::Default,
        ui.text_valign(),
    );
    let cache_params = if probe_job.text.is_empty() && probe_job.sections.len() == 1 {
        let fmt = &probe_job.sections[0].format;
        let epoch = galley_epoch(ui.ctx());
        let font_size_bucket = (fmt.font_id.size * 10.0_f32).round().max(0.0_f32) as u32;
        let letter_spacing_q = (fmt.extra_letter_spacing * 100.0_f32).round() as i32;
        let hash = elide_cache_hash(
            epoch,
            text,
            width_bucket_px,
            font_size_bucket,
            &fmt.font_id.family,
            letter_spacing_q,
            fmt.italics,
        );
        Some((
            hash,
            epoch,
            font_size_bucket,
            fmt.font_id.family.clone(),
            letter_spacing_q,
            fmt.italics,
        ))
    } else {
        None
    };

    if let Some((hash, epoch, font_size_bucket, ref font_family, letter_spacing_q, italics)) =
        cache_params
    {
        let hit = ELIDE_CACHE.with(|cache| {
            cache.borrow().get(&hash).and_then(|(k, v)| {
                k.matches(
                    epoch,
                    text,
                    width_bucket_px,
                    font_size_bucket,
                    font_family,
                    letter_spacing_q,
                    italics,
                )
                .then(|| v.clone())
            })
        });
        if let Some(cached) = hit {
            let cow = match cached {
                None => Cow::Borrowed(text),
                Some(elided) => Cow::Owned(elided),
            };
            return (cow, None);
        }
    }

    let search_w = if cache_params.is_some() {
        bucket_w
    } else {
        cap_w
    };
    let (fitted, galley) = compute_fit_filename(ui, text, search_w, &build_rich);

    if let Some((hash, epoch, font_size_bucket, font_family, letter_spacing_q, italics)) =
        cache_params
    {
        let cached_val = match &fitted {
            Cow::Borrowed(_) => None,
            Cow::Owned(s) => Some(s.clone()),
        };
        let key = ElideCacheKey {
            epoch,
            text: text.to_owned(),
            width_bucket_px,
            font_size_bucket,
            font_family,
            letter_spacing_q,
            italics,
        };
        ELIDE_CACHE.with(|cache| {
            let mut map = cache.borrow_mut();
            if map.len() >= ELIDE_CACHE_LIMIT {
                map.clear();
            }
            map.insert(hash, (key, cached_val));
        });
    }

    (fitted, Some(galley))
}

/// Fit a filename or path into `max_width` using extension-preserving
/// middle-elision (`extract_in…ntal.py`), avoiding `.…` / `….` four-dot runs.
pub fn elide_filename_to_width<'a>(
    ui: &Ui,
    text: &'a str,
    max_width: f32,
    build_rich: impl Fn(&str) -> RichText,
) -> Cow<'a, str> {
    fit_filename_inner(ui, text, max_width, build_rich).0
}

/// Paint a single-line filename label that middle-elides cleanly within
/// `max_width` while keeping the file extension legible.
pub fn filename_label(
    ui: &mut Ui,
    text: &str,
    max_width: f32,
    build_rich: impl Fn(&str) -> RichText,
) -> egui::Response {
    let (fitted, maybe_galley) = fit_filename_inner(ui, text, max_width, &build_rich);
    let galley = maybe_galley.unwrap_or_else(|| {
        egui::WidgetText::from(build_rich(fitted.as_ref())).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
    });
    ui.add(
        egui::Label::new(galley)
            .wrap_mode(egui::TextWrapMode::Extend)
            .selectable(false)
            .sense(egui::Sense::hover()),
    )
}
