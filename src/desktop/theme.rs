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

static THEME_EPOCH: AtomicU64 = AtomicU64::new(1);
static THEME_CHANGED_PASS: AtomicU64 = AtomicU64::new(0);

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

pub const ACCENT: Color32 = Color32::from_rgb(225, 139, 94);
pub const BLUE: Color32 = Color32::from_rgb(46, 94, 163);
pub const GREEN: Color32 = Color32::from_rgb(120, 191, 153);
pub const TEAL: Color32 = Color32::from_rgb(103, 198, 185);
pub const CORAL: Color32 = Color32::from_rgb(237, 133, 130);
pub const BODY_TEXT: f32 = 16.0;
pub const SMALL_TEXT: f32 = 13.0;
pub const MONO_TEXT: f32 = 14.0;
pub const MIN_ZOOM: f32 = 0.75;
pub const MAX_ZOOM: f32 = 3.0;

const INK_CACHE_LIMIT: usize = 4096;
const WHITE_LUM: f32 = 0.2126_f32 + 0.7152_f32 + 0.0722_f32;
const BLACK_LUM: f32 = 0.0_f32;

thread_local! {
    static INK_CACHE: RefCell<[HashMap<u64, Color32>; 2]> =
        RefCell::new([HashMap::new(), HashMap::new()]);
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
                canvas: Color32::from_rgb(27, 29, 31),
                panel: Color32::from_rgb(38, 40, 43),
                header: Color32::from_rgb(47, 50, 54),
                field: Color32::from_rgb(29, 31, 34),
                border: Color32::from_rgb(64, 67, 72),
                text: Color32::from_rgb(243, 240, 232),
                muted: Color32::from_rgb(180, 182, 184),
                hover: Color32::from_rgb(55, 58, 62),
                selection: Color32::from_rgb(77, 59, 50),
                accent: Color32::from_rgb(244, 174, 139),
                plinth: Color32::from_rgb(23, 25, 28),
                specular: Color32::from_rgba_unmultiplied(255, 249, 238, 18),
                hairline: Color32::from_rgb(52, 55, 59),
                amber: Color32::from_rgb(232, 178, 94),
                teal: Color32::from_rgb(103, 198, 185),
                coral: Color32::from_rgb(244, 146, 142),
                green: Color32::from_rgb(120, 191, 153),
                purple: Color32::from_rgb(184, 162, 230),
                blue: Color32::from_rgb(130, 174, 236),
                tighter: Color32::TRANSPARENT,
                text_lum: 0.0_f32,
                alt_text: Color32::TRANSPARENT,
                alt_text_lum: 0.0_f32,
            }
        } else {
            Self {
                dark: false,
                canvas: Color32::from_rgb(245, 242, 235),
                panel: Color32::from_rgb(253, 252, 248),
                header: Color32::from_rgb(237, 234, 224),
                field: Color32::from_rgb(249, 247, 241),
                border: Color32::from_rgb(212, 208, 198),
                text: Color32::from_rgb(34, 35, 32),
                muted: Color32::from_rgb(90, 91, 83),
                hover: Color32::from_rgb(230, 227, 217),
                selection: Color32::from_rgb(241, 219, 203),
                accent: Color32::from_rgb(144, 63, 41),
                plinth: Color32::from_rgb(236, 231, 220),
                specular: Color32::from_rgba_unmultiplied(255, 255, 255, 195),
                hairline: Color32::from_rgb(225, 220, 209),
                amber: Color32::from_rgb(130, 82, 14),
                teal: Color32::from_rgb(22, 106, 98),
                coral: Color32::from_rgb(166, 52, 52),
                green: Color32::from_rgb(34, 110, 68),
                purple: Color32::from_rgb(96, 70, 158),
                blue: Color32::from_rgb(42, 86, 152),
                tighter: Color32::TRANSPARENT,
                text_lum: 0.0_f32,
                alt_text: Color32::TRANSPARENT,
                alt_text_lum: 0.0_f32,
            }
        };
        let text_lum = Self::relative_luminance(egui::Rgba::from(p.text));
        let header_contrast = Self::contrast_ratio(
            Self::relative_luminance(egui::Rgba::from(p.header)),
            text_lum,
        );
        let selection_contrast = Self::contrast_ratio(
            Self::relative_luminance(egui::Rgba::from(p.selection)),
            text_lum,
        );
        p.tighter = if selection_contrast < header_contrast {
            p.selection
        } else {
            p.header
        };
        p.text_lum = text_lum;
        p.alt_text = if text_lum > 0.5_f32 {
            Color32::from_rgb(34, 35, 32)
        } else {
            Color32::from_rgb(243, 240, 232)
        };
        p.alt_text_lum = Self::relative_luminance(egui::Rgba::from(p.alt_text));
        p
    }

    fn relative_luminance(rgb: egui::Rgba) -> f32 {
        0.2126_f32 * rgb.r() + 0.7152_f32 * rgb.g() + 0.0722_f32 * rgb.b()
    }

    fn contrast_ratio(a: f32, b: f32) -> f32 {
        (a.max(b) + 0.05_f32) / (a.min(b) + 0.05_f32)
    }

    /// Preserve each status or persona's hue while guaranteeing WCAG AA (`>= 4.5:1`)
    /// across `panel`, `field`, `canvas`, `header`, `hover`, and `selection` surfaces
    /// by targeting whichever of `self.header` and `self.selection` is tighter.
    pub fn ink(self, color: Color32) -> Color32 {
        self.ink_on(color, self.tighter)
    }

    /// Preserve a status or persona's hue while guaranteeing WCAG AA (`>= 4.5:1`,
    /// targeting `5.5:1` for anti-aliased glyph headroom) against an arbitrary
    /// background fill `bg` (opaque or semi-transparent tinted chip fill).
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
        // Composite semi-transparent tinted fills over `self.header` (our tightest structural
        // surface in both Graphite Dark and Paper Light) so resolved ink stays legible on
        // `panel`, `field`, `canvas`, and `header` alike without washing out badge hues.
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
        let foreground = egui::Rgba::from(fg_opaque);
        let value = Self::relative_luminance(foreground);
        let target_contrast = 5.5_f32;
        if Self::contrast_ratio(value, surface) >= target_contrast {
            return fg_opaque;
        }

        let ordered: [(Color32, f32); 4] = if self.text_lum > surface {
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
        let (anchor_c32, anchor_lum) = ordered
            .iter()
            .copied()
            .find(|&(_, lum)| Self::contrast_ratio(lum, surface) >= target_contrast)
            .unwrap_or_else(|| {
                ordered
                    .into_iter()
                    .max_by(|&(_, la), &(_, lb)| {
                        let ra = Self::contrast_ratio(la, surface);
                        let rb = Self::contrast_ratio(lb, surface);
                        ra.total_cmp(&rb)
                    })
                    .unwrap_or((self.text, self.text_lum))
            });

        let anchor = egui::Rgba::from(anchor_c32);
        let desired_lum = if anchor_lum > surface {
            (target_contrast * (surface + 0.05_f32) - 0.05_f32).min(anchor_lum)
        } else {
            ((surface + 0.05_f32) / target_contrast - 0.05_f32).max(anchor_lum)
        };
        let denom = anchor_lum - value;
        if denom.abs() <= 1e-6_f32 {
            return anchor_c32;
        }
        let mut mix = ((desired_lum - value) / denom).clamp(0.0_f32, 1.0_f32);
        let mix_with = |t: f32| -> Color32 {
            egui::Rgba::from_rgb(
                foreground.r() * (1.0_f32 - t) + anchor.r() * t,
                foreground.g() * (1.0_f32 - t) + anchor.g() * t,
                foreground.b() * (1.0_f32 - t) + anchor.b() * t,
            )
            .into()
        };
        let mut out = mix_with(mix);
        // Guard against 8-bit sRGB quantization dipping below WCAG AA on tight fills.
        while Self::contrast_ratio(Self::relative_luminance(egui::Rgba::from(out)), surface)
            < 4.55_f32
            && mix < 1.0_f32
        {
            mix = (mix + 0.04_f32).min(1.0_f32);
            out = mix_with(mix);
        }
        out
    }

    /// Subtle semantic tinted surface wash calibrated for Graphite Dark vs Paper Light.
    pub fn wash(&self, color: Color32) -> Color32 {
        self.panel
            .lerp_to_gamma(color, if self.dark { 0.16_f32 } else { 0.09_f32 })
    }

    /// Calibrated semantic border blending `self.border` toward WCAG-safe `self.ink(color)`.
    pub fn border_for(&self, color: Color32) -> Color32 {
        let ink = self.ink(color);
        self.border
            .lerp_to_gamma(ink, if self.dark { 0.42_f32 } else { 0.34_f32 })
    }

    /// Resting card / folio elevation shadow (flat on Dark, warm tactile lift on Light).
    pub fn shadow(&self) -> egui::Shadow {
        if self.dark {
            egui::Shadow::NONE
        } else {
            egui::Shadow {
                offset: [0, 2],
                blur: 8,
                spread: 0,
                color: Color32::from_rgba_unmultiplied(28, 25, 22, 12),
            }
        }
    }

    /// Elevated floating shadow for windows, sheets, and overlays.
    pub fn elevated_shadow(&self) -> egui::Shadow {
        if self.dark {
            egui::Shadow {
                offset: [0, 8],
                blur: 24,
                spread: 0,
                color: Color32::from_rgba_unmultiplied(6, 7, 9, 132),
            }
        } else {
            egui::Shadow {
                offset: [0, 6],
                blur: 22,
                spread: 0,
                color: Color32::from_rgba_unmultiplied(28, 25, 22, 34),
            }
        }
    }

    /// Modal / sheet backdrop veil calibrated for Graphite Dark and Paper Light.
    pub fn backdrop_scrim(&self) -> Color32 {
        if self.dark {
            Color32::from_rgba_unmultiplied(10, 11, 13, 148)
        } else {
            Color32::from_rgba_unmultiplied(28, 25, 22, 64)
        }
    }

    /// Contrast-safe softer muted text token (`>= 4.55:1` WCAG AA across `panel`, `field`, `canvas`, and `header`).
    pub fn muted_subtle(&self) -> Color32 {
        if self.dark {
            Color32::from_rgb(154, 158, 162)
        } else {
            Color32::from_rgb(104, 105, 97)
        }
    }
}
pub fn palette(ui: &Ui) -> Palette {
    Palette::new(ui.visuals().dark_mode)
}

pub fn font_display() -> egui::FontFamily {
    static FAMILY: OnceLock<egui::FontFamily> = OnceLock::new();
    FAMILY
        .get_or_init(|| egui::FontFamily::Name("Studio display".into()))
        .clone()
}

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
        .get_or_init(|| egui::FontFamily::Name("Studio semibold".into()))
        .clone()
}

pub fn font_italic() -> egui::FontFamily {
    static FAMILY: OnceLock<egui::FontFamily> = OnceLock::new();
    FAMILY
        .get_or_init(|| egui::FontFamily::Name("Studio italic".into()))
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

    let has_system_cjk = if let Some(cjk_bytes) = probe_system_cjk_fallback() {
        fonts.font_data.insert(
            "System CJK Fallback".into(),
            egui::FontData::from_owned(cjk_bytes).into(),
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
    prop.insert(1, "DejaVu Sans Mono".into());
    prop.insert(2, "Fullwidth Fallback".into());
    if has_system_cjk {
        prop.push("System CJK Fallback".into());
    }

    let mono = fonts
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default();
    mono.insert(0, "JetBrains Mono".into());
    mono.insert(1, "DejaVu Sans Mono".into());
    mono.insert(2, "Fullwidth Fallback".into());
    if has_system_cjk {
        mono.push("System CJK Fallback".into());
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
    let mut style = egui::Style::default();
    style.visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    style.spacing.item_spacing = egui::vec2(7.0, 5.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.interact_size = egui::vec2(28.0, 28.0);
    style.spacing.window_margin = egui::Margin::same(14);
    style.spacing.menu_margin = egui::Margin::same(6);
    style.spacing.tooltip_width = 360.0;
    style.spacing.combo_width = 160.0;
    style.spacing.indent = 16.0;
    style.spacing.scroll.floating = true;
    style.spacing.scroll.bar_width = 5.0;
    style.spacing.scroll.floating_width = 2.0;
    style.spacing.scroll.floating_allocated_width = 0.0;
    style.spacing.scroll.bar_inner_margin = 3.0;
    style.spacing.scroll.bar_outer_margin = 2.0;
    style.spacing.scroll.handle_min_length = 28.0;
    style.spacing.scroll.foreground_color = true;
    style.spacing.scroll.dormant_background_opacity = 0.0;
    style.spacing.scroll.active_background_opacity = 0.0;
    style.spacing.scroll.interact_background_opacity = 0.22;
    style.spacing.scroll.dormant_handle_opacity = 0.0;
    style.spacing.scroll.active_handle_opacity = 0.24;
    style.spacing.scroll.interact_handle_opacity = 0.45;
    for (text, size) in [
        (egui::TextStyle::Body, BODY_TEXT),
        (egui::TextStyle::Small, SMALL_TEXT),
    ] {
        style.text_styles.insert(text, FontId::proportional(size));
    }
    style
        .text_styles
        .insert(egui::TextStyle::Button, FontId::new(14.5, font_medium()));
    style
        .text_styles
        .insert(egui::TextStyle::Heading, FontId::new(28.0, font_display()));
    style
        .text_styles
        .insert(egui::TextStyle::Monospace, FontId::monospace(MONO_TEXT));
    let v = &mut style.visuals;
    v.panel_fill = p.panel;
    v.window_fill = p.panel;
    v.extreme_bg_color = p.field;
    v.text_edit_bg_color = Some(p.field);
    v.code_bg_color = p.field;
    v.faint_bg_color = p.panel.lerp_to_gamma(p.header, if dark { 0.32 } else { 0.28 });
    v.weak_text_color = Some(p.muted);
    v.selection.bg_fill = p.selection;
    v.selection.stroke = Stroke::new(1.0_f32, if dark { Color32::WHITE } else { p.text });
    v.hyperlink_color = p.accent;
    v.text_cursor.stroke = Stroke::new(2.0_f32, p.accent);
    v.warn_fg_color = p.ink(ACCENT);
    v.error_fg_color = p.ink(CORAL);
    v.window_corner_radius = egui::CornerRadius::same(9);
    v.menu_corner_radius = egui::CornerRadius::same(6);
    v.window_stroke = Stroke::new(1.0_f32, p.border);
    v.window_shadow = p.elevated_shadow();
    v.popup_shadow = egui::Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: if dark {
            Color32::from_rgba_unmultiplied(6, 7, 9, 112)
        } else {
            Color32::from_rgba_unmultiplied(28, 25, 22, 26)
        },
    };
    v.disabled_alpha = 0.62_f32;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.border);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.widgets.noninteractive.bg_fill = p.panel;
    v.widgets.noninteractive.weak_bg_fill = p.header;
    v.widgets.noninteractive.corner_radius = egui::CornerRadius::same(5);
    v.widgets.inactive.weak_bg_fill = p.header;
    v.widgets.inactive.bg_fill = p.header;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.border.lerp_to_gamma(p.muted, 0.2_f32));
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.widgets.hovered.weak_bg_fill = p.hover;
    v.widgets.hovered.bg_fill = p.hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.border.lerp_to_gamma(p.muted, 0.55_f32));
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, p.text);
    let strong = if dark {
        Color32::from_rgb(252, 250, 245)
    } else {
        Color32::from_rgb(28, 29, 26)
    };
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
        widget.corner_radius = egui::CornerRadius::same(5);
        widget.expansion = 0.0;
    }
    v.widgets.open.weak_bg_fill = p.header;
    v.widgets.open.bg_fill = p.hover;
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, p.border.lerp_to_gamma(p.accent, 0.55_f32));
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.collapsing_header_frame = false;
    v.indent_has_left_vline = true;
    ctx.set_style(style);
    ctx.set_zoom_factor(if zoom.is_finite() { zoom.clamp(MIN_ZOOM, MAX_ZOOM) } else { 1.0 });
}

pub fn badge(ui: &mut Ui, text: &str, color: Color32) {
    let p = palette(ui);
    let tint = p.ink(color);
    let fill = tint.gamma_multiply(if p.dark { 0.13_f32 } else { 0.10_f32 });
    let ink = p.ink_on(color, fill);
    let rich = RichText::new(text).size(SMALL_TEXT).color(ink);
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(
            0.75_f32,
            tint.gamma_multiply(if p.dark { 0.34_f32 } else { 0.28_f32 }),
        ))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .corner_radius(6);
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
    let fill = if p.dark { p.field } else { p.header };
    let stroke = Stroke::new(1.0_f32, p.hairline);
    let ink = p.muted_subtle();
    ui.scope(|ui| {
        // Keep interaction/AccessKit disabled while painting the calibrated neutral
        // disabled palette at full opacity so ink meets >= 4.6:1 WCAG AA in both
        // Paper Light and Graphite Dark instead of washing out under `disabled_alpha`.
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
                    .font(FontId::new(14.2, font_semibold()))
                    .color(ink),
            )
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
                    .font(FontId::new(14.2, font_semibold()))
                    .color(ink),
            )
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
            Color32::from_rgb(235, 155, 111),
            Color32::from_rgb(244, 170, 128),
            Color32::from_rgb(220, 139, 95),
            Color32::from_rgb(35, 29, 26),
        )
    } else {
        (
            Color32::from_rgb(185, 83, 53),
            Color32::from_rgb(166, 72, 44),
            Color32::from_rgb(146, 61, 36),
            Color32::from_rgb(255, 253, 248),
        )
    };
    filled_action_btn(ui, label, p, fill, hover, active, ink)
}

/// Palette-aware destructive action button with WCAG-AA contrast and pointing-hand cursor.
pub fn danger_btn(ui: &mut Ui, label: &str) -> egui::Response {
    let p = palette(ui);
    let (fill, hover, active, ink) = if p.dark {
        (
            Color32::from_rgb(232, 126, 122),
            Color32::from_rgb(242, 144, 140),
            Color32::from_rgb(214, 108, 104),
            Color32::from_rgb(35, 29, 26),
        )
    } else {
        (
            Color32::from_rgb(176, 54, 54),
            Color32::from_rgb(156, 44, 44),
            Color32::from_rgb(136, 36, 36),
            Color32::from_rgb(255, 253, 248),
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
            egui::Button::new(RichText::new(label).font(FontId::new(14.2, font_semibold())))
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
            egui::Button::new(RichText::new(label).font(FontId::new(14.2, font_medium())))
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
    Sessions,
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
        Icon::Sessions => {
            painter.circle_stroke(at(0.5, 0.5), rect.width() * 0.37, stroke);
            line(&[(0.5, 0.23), (0.5, 0.5), (0.7, 0.62)]);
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
    let (rect, response) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::click());
    let visuals = ui.style().interact(&response);
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, 5, visuals.weak_bg_fill);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            5,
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

fn fit_filename_inner<'a>(
    ui: &Ui,
    text: &'a str,
    max_width: f32,
    build_rich: impl Fn(&str) -> RichText,
) -> (Cow<'a, str>, Arc<egui::Galley>) {
    let cap_w = max_width.max(1.0_f32);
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
        let (cand, galley) = elide_prefix_no_dot_run(ui, text, cap_w, &build_rich);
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

    let (cand, galley) = elide_prefix_no_dot_run(ui, text, cap_w, &build_rich);
    (Cow::Owned(cand), galley)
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
    let (_, galley) = fit_filename_inner(ui, text, max_width, build_rich);
    ui.add(
        egui::Label::new(galley)
            .wrap_mode(egui::TextWrapMode::Extend)
            .selectable(false)
            .sense(egui::Sense::hover()),
    )
}
