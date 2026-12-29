//! Studio surfaces and persona visual instruments shared by the launcher and workspace.
use super::theme::{self, Icon};
use eframe::egui::{self, Align, Color32, FontFamily, FontId, Pos2, Rect, RichText, Stroke, Ui};
use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

fn rich_with_font(text: String, size: f32, family: FontFamily) -> RichText {
    RichText::new(text).font(FontId::new(size, family))
}

#[allow(dead_code)]
pub fn display(text: impl Into<String>, size: f32) -> RichText {
    rich_with_font(text.into(), size, theme::font_display())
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

#[allow(dead_code)]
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

#[allow(dead_code)]
pub fn is_display_safe(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with(['$', '~', '+', '-']) {
        return false;
    }

    let mut has_whitespace = false;
    let mut underscores = 0usize;
    let mut non_ws_chars = 0usize;
    let mut digit_chars = 0usize;
    let mut run_len = 0usize;
    let mut run_has_digit = false;
    let mut run_has_alpha = false;
    let mut token_hyphens = 0usize;
    let mut token_has_digit = false;
    let mut token_has_upper = false;
    let bytes = trimmed.as_bytes();

    for (i, ch) in trimmed.char_indices() {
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
            if token_hyphens > 0
                && (token_has_digit || (token_hyphens >= 2 && !token_has_upper))
            {
                return false;
            }
            has_whitespace = true;
            token_hyphens = 0;
            token_has_digit = false;
            token_has_upper = false;
            continue;
        }
        non_ws_chars += 1;
        if ch.is_ascii_digit() {
            digit_chars += 1;
            token_has_digit = true;
        }
        if ch.is_uppercase() {
            token_has_upper = true;
        }

        match ch {
            '`' | '{' | '}' | '[' | ']' | '<' | '>' | '\\' | '|' | '~' | '^' | ';' | '%' | '/'
            | '@' | '=' | '(' | ')' => {
                return false;
            }
            '_' => {
                underscores += 1;
                if underscores >= 2 {
                    return false;
                }
            }
            '.' if bytes.get(i + 1).is_some_and(u8::is_ascii_alphanumeric) => {
                return false;
            }
            '#' if trimmed[i + 1..]
                .bytes()
                .take_while(u8::is_ascii_hexdigit)
                .count()
                >= 4 =>
            {
                return false;
            }
            ':' if bytes.get(i + 1) == Some(&b':') => {
                return false;
            }
            '-' => {
                if bytes.get(i + 1) == Some(&b'>') {
                    return false;
                }
                if bytes.get(i + 1) == Some(&b'-')
                    && ((i > 0 && bytes[i - 1].is_ascii_alphanumeric())
                        || bytes.get(i + 2).is_some_and(u8::is_ascii_alphanumeric))
                {
                    return false;
                }
                if i > 0
                    && i + 1 < bytes.len()
                    && bytes[i - 1].is_ascii_alphanumeric()
                    && bytes[i + 1].is_ascii_alphanumeric()
                {
                    token_hyphens += 1;
                }
            }
            _ => {}
        }
    }

    if token_hyphens > 0 {
        if token_has_digit || (token_hyphens >= 2 && !token_has_upper) {
            return false;
        }
        if !has_whitespace && !token_has_upper {
            return false;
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

fn operational_display_size(size: f32) -> f32 {
    if !size.is_finite() {
        return theme::HEADING_TEXT;
    }
    let scaled = if size > theme::SUBHEADING_TEXT {
        theme::SUBHEADING_TEXT + (size - theme::SUBHEADING_TEXT) * 0.45_f32
    } else {
        size
    };
    scaled.clamp(theme::BODY_TEXT, theme::DISPLAY_TEXT)
}

fn operational_italic_size(size: f32) -> f32 {
    if !size.is_finite() {
        return theme::BODY_TEXT;
    }
    let scaled = if size > theme::SUBHEADING_TEXT {
        theme::SUBHEADING_TEXT + (size - theme::SUBHEADING_TEXT) * 0.45_f32
    } else {
        size
    };
    scaled.clamp(theme::MICRO_TEXT, theme::DISPLAY_TEXT)
}

fn operational_heading_tracking(effective_size: f32) -> f32 {
    if effective_size >= 18.0_f32 {
        -0.30_f32
    } else if effective_size >= 15.0_f32 {
        -0.18_f32
    } else {
        0.0_f32
    }
}

fn safe_display_inner(text: String, size: f32, color: Color32) -> RichText {
    let effective = operational_display_size(size);
    let tracking = operational_heading_tracking(effective);
    let rt = semibold(text, effective).color(color);
    if tracking != 0.0_f32 {
        rt.extra_letter_spacing(tracking)
    } else {
        rt
    }
}

/// Crisp operational display title (`Inter SemiBold`) with tight optical tracking and
/// capped sizing across the Studio scale (`BODY_TEXT`..`DISPLAY_TEXT`).
pub fn safe_display(text: impl Into<String>, size: f32, color: egui::Color32) -> egui::RichText {
    safe_display_inner(text.into(), size, color)
}

fn safe_display_italic_inner(text: String, size: f32, color: Color32) -> RichText {
    let effective = operational_italic_size(size);
    let tracking = operational_heading_tracking(effective);
    let rt = italic(text, effective).color(color);
    if tracking != 0.0_f32 {
        rt.extra_letter_spacing(tracking)
    } else {
        rt
    }
}

/// Crisp operational display italic (`Inter Italic`) with tight tracking at heading sizes
/// and sensible capped sizing.
pub fn safe_display_italic(
    text: impl Into<String>,
    size: f32,
    color: Color32,
) -> RichText {
    safe_display_italic_inner(text.into(), size, color)
}

/// Crisp operational heading (`Inter SemiBold`) with tight optical tracking and capped
/// sizing (backwards-compatible successor to the retired serif display helper).
pub fn safe_display_serif(
    text: impl Into<String>,
    size: f32,
    color: Color32,
) -> RichText {
    safe_display_inner(text.into(), size, color)
}

/// Resolve a crisp operational italic `FontId` (`Inter Italic`) with sensible capped
/// sizing for inner thoughts, cards, and editorial snippets.
pub fn display_italic_font_for(_text: &str, size: f32) -> FontId {
    FontId::new(operational_italic_size(size), theme::font_italic())
}

/// Compact, readable model identifier for pills and headers (e.g. `"Qwen/Qwen3.5-9B-Instruct-GGUF"` -> `"Qwen3.5-9B"`, `"openai/gpt-5.6-luna"` -> `"gpt-5.6-luna"`).
#[allow(dead_code)]
pub fn short_model_badge(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let without_trailing_slash = trimmed.trim_end_matches('/');
    let mut name = without_trailing_slash
        .rsplit('/')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed);

    // Strip Ollama / GGUF quantization tags (e.g. `Qwen3.5-9B-GGUF:Q4_K_M` -> `Qwen3.5-9B-GGUF`).
    if let Some((base, tag)) = name.rsplit_once(':') {
        let tag_up = tag.trim().to_ascii_uppercase();
        if base.chars().count() >= 6
            && (tag_up.starts_with('Q')
                || tag_up.starts_with("IQ")
                || tag_up.starts_with("F16")
                || tag_up.starts_with("BF16")
                || tag_up.starts_with("FP8")
                || tag_up == "LATEST")
        {
            name = base.trim_end();
        }
    }

    const SUFFIXES: &[&str] = &["-gguf", ".gguf", "-instruct", "-preview"];
    loop {
        let mut stripped = false;
        for &suffix in SUFFIXES {
            if name.len() > suffix.len() {
                let split = name.len() - suffix.len();
                if name.is_char_boundary(split) && name[split..].eq_ignore_ascii_case(suffix) {
                    let candidate = name[..split].trim_end();
                    if candidate.chars().count() >= 6 {
                        name = candidate;
                        stripped = true;
                        break;
                    }
                }
            }
        }
        if !stripped {
            break;
        }
    }

    super::fmt::truncate_chars(name, 24)
}

/// Asymmetric organic breath curve in `[0.0, 1.0]` with a brisk `38%` smoothstep inhale
/// followed by a calm `62%` smoothstep exhale.
pub fn organic_breath(time: f64, period_secs: f64, phase: f64) -> f32 {
    if !time.is_finite() || !period_secs.is_finite() || period_secs <= 0.0_f64 {
        return 0.0_f32;
    }
    let offset = if phase.is_finite() { phase } else { 0.0_f64 };
    let u = ((time / period_secs) + offset).rem_euclid(1.0_f64) as f32;
    const INHALE: f32 = 0.38_f32;
    if u < INHALE {
        let t = (u / INHALE).clamp(0.0_f32, 1.0_f32);
        (t * t * (3.0_f32 - 2.0_f32 * t)).clamp(0.0_f32, 1.0_f32)
    } else {
        let t = ((u - INHALE) / (1.0_f32 - INHALE)).clamp(0.0_f32, 1.0_f32);
        (1.0_f32 - t * t * (3.0_f32 - 2.0_f32 * t)).clamp(0.0_f32, 1.0_f32)
    }
}

pub fn caption(text: &str, color: Color32) -> RichText {
    RichText::new(text.to_uppercase())
        .font(FontId::new(theme::CAPTION_TEXT, FontFamily::Monospace))
        .extra_letter_spacing(0.9_f32)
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
    let pres = crate::desktop::renderers::probe_path(trimmed, None);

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

/// Outer frame geometry for [`persona_sigil`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SigilHousing {
    /// Classic recessed optical squircle housing (default; backward-compatible for compact/micro sigils).
    #[default]
    Squircle,
    /// Un-caged circular horological medallion with outer breathing VAD aura and exposed bezel.
    Medallion,
}

/// Live embodied cognitive/communicative posture rendered inside [`persona_sigil`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SigilFocus {
    /// Neutral / quiet / observing posture.
    #[default]
    Calm,
    /// Inward reflection (`thinking_self`): standing neural sine wave resonating around the core.
    ThinkingSelf,
    /// Outward address (`addressing_peer`): focused directional outward glow along peer/dominant vector.
    AddressingPeer,
}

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
    pub housing: SigilHousing,
    pub focus: SigilFocus,
    /// Optional target angle in screen radians (`-FRAC_PI_2` = 12 o'clock) for `SigilFocus::AddressingPeer`.
    pub peer_angle: Option<f32>,
    /// Show the miniature 12-axis Character Compass ring around the aperture (`size >= 36.0`).
    pub compass_ring: bool,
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
            housing: SigilHousing::Squircle,
            focus: SigilFocus::Calm,
            peer_angle: None,
            compass_ring: false,
        }
    }

    #[allow(dead_code)]
    pub fn into_medallion(mut self) -> Self {
        self.housing = SigilHousing::Medallion;
        self.compass_ring = true;
        self
    }

    #[allow(dead_code)]
    pub fn thinking_self(mut self, enabled: bool) -> Self {
        if enabled {
            self.focus = SigilFocus::ThinkingSelf;
        } else if self.focus == SigilFocus::ThinkingSelf {
            self.focus = SigilFocus::Calm;
        }
        self
    }

    #[allow(dead_code)]
    pub fn addressing_peer(mut self, enabled: bool, angle_rad: Option<f32>) -> Self {
        if enabled {
            self.focus = SigilFocus::AddressingPeer;
            self.peer_angle = angle_rad.filter(|a| a.is_finite());
        } else if self.focus == SigilFocus::AddressingPeer {
            self.focus = SigilFocus::Calm;
            self.peer_angle = None;
        }
        self
    }
}

/// Deterministic FNV-1a + Murmur3 avalanche seed so neighboring names disperse cleanly.
#[inline]
fn sigil_seed(label: &str) -> u32 {
    theme::persona_seed(label)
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

const MESH_POOL_CAP: usize = 128;

thread_local! {
    static MESH_POOL: RefCell<Vec<Arc<egui::Mesh>>> = const { RefCell::new(Vec::new()) };
}

/// Populate a pooled `Arc<egui::Mesh>` (reusing prior-frame buffers once `epaint` drops
/// `Shape::Mesh`) and submit it to `painter`. Zero heap allocations in steady state.
/// Clears `vertices`/`indices` directly instead of calling `Mesh::clear()`, which drops
/// vertex capacity in `epaint 0.33.3`.
pub(crate) fn paint_pooled_mesh(
    painter: &egui::Painter,
    verts_hint: usize,
    tris_hint: usize,
    build: impl FnOnce(&mut egui::Mesh),
) {
    let arc_mesh = MESH_POOL.with(|pool| {
        let mut entries = pool.borrow_mut();
        for entry in entries.iter_mut() {
            if let Some(mesh) = Arc::get_mut(entry) {
                mesh.vertices.clear();
                mesh.indices.clear();
                mesh.texture_id = egui::TextureId::default();
                build(mesh);
                return Arc::clone(entry);
            }
        }
        let mut fresh = egui::Mesh::default();
        fresh.reserve_vertices(verts_hint);
        fresh.reserve_triangles(tris_hint);
        build(&mut fresh);
        let arc = Arc::new(fresh);
        if entries.len() < MESH_POOL_CAP {
            entries.push(Arc::clone(&arc));
        }
        arc
    });
    if !arc_mesh.is_empty() {
        painter.add(egui::Shape::mesh(arc_mesh));
    }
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
    let sw_gl = is_software_gl();
    let steps = if sw_gl {
        (segments / 2).clamp(6, 10)
    } else {
        segments.max(2)
    };
    let inv = 1.0_f32 / (steps as f32);
    let span = end_angle - start_angle;
    if sw_gl {
        let mut pts = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let a = start_angle + span * ((i as f32) * inv);
            pts.push(center + egui::vec2(a.cos() * radius, a.sin() * radius));
        }
        painter.add(egui::Shape::Path(egui::epaint::PathShape::line(pts, stroke)));
        return;
    }
    let mut prev = center + egui::vec2(start_angle.cos() * radius, start_angle.sin() * radius);
    for i in 1..=steps {
        let a = start_angle + span * ((i as f32) * inv);
        let cur = center + egui::vec2(a.cos() * radius, a.sin() * radius);
        painter.line_segment([prev, cur], stroke);
        prev = cur;
    }
}

fn paint_closed_poly_stroke(painter: &egui::Painter, pts: &[Pos2], stroke: Stroke) {
    let n = pts.len();
    if n < 2 {
        return;
    }
    if is_software_gl() {
        painter.add(egui::Shape::Path(egui::epaint::PathShape::closed_line(
            pts.to_vec(),
            stroke,
        )));
        return;
    }
    for i in 0..n {
        painter.line_segment([pts[i], pts[(i + 1) % n]], stroke);
    }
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

fn unit_circle_trig_16() -> &'static [(f32, f32); 16] {
    static LUT: OnceLock<[(f32, f32); 16]> = OnceLock::new();
    LUT.get_or_init(|| {
        let step = std::f32::consts::TAU / 16.0_f32;
        std::array::from_fn(|k| {
            let a = (k as f32) * step - std::f32::consts::FRAC_PI_2;
            (a.cos(), a.sin())
        })
    })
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

/// `(cos θ, sin θ, sin(6θ))` LUT for the inward standing neural sine wave.
fn neural_wave_lut_48() -> &'static [(f32, f32, f32); 48] {
    static LUT: OnceLock<[(f32, f32, f32); 48]> = OnceLock::new();
    LUT.get_or_init(|| {
        let step = std::f32::consts::TAU / 48.0_f32;
        std::array::from_fn(|k| {
            let phase = (k as f32) * step;
            let a = phase - std::f32::consts::FRAC_PI_2;
            (a.cos(), a.sin(), (6.0_f32 * phase).sin())
        })
    })
}

/// Organic two-peak "lub-dub" cardiac pulse in `[0.0, 1.0]`.
/// `arousal` in `[-1.0, 1.0]` gently modulates cadence (~0.68 Hz calm to ~1.16 Hz aroused).
fn lub_dub_pulse(time_s: f64, arousal: f32) -> f32 {
    if !time_s.is_finite() {
        return 0.0_f32;
    }
    let a = if arousal.is_finite() {
        arousal.clamp(-1.0_f32, 1.0_f32)
    } else {
        0.0_f32
    };
    let hz = f64::from(0.92_f32 + 0.24_f32 * a);
    let phase = (time_s * hz).rem_euclid(1.0_f64) as f32;
    let d1 = (phase - 0.14_f32) / 0.055_f32;
    let lub = (-0.5_f32 * d1 * d1).exp();
    let d2 = (phase - 0.34_f32) / 0.068_f32;
    let dub = 0.64_f32 * (-0.5_f32 * d2 * d2).exp();
    let breath = 0.14_f32 * ((((time_s * 1.38_f64).sin() as f32) * 0.5_f32) + 0.5_f32);
    (lub.max(dub) * 0.86_f32 + breath).clamp(0.0_f32, 1.0_f32)
}

/// Single triangle-fan radial gradient (`16` tris on `is_software_gl()`, `24` tris on HW GL).
fn paint_radial_aura_mesh(
    painter: &egui::Painter,
    center: Pos2,
    outer_r: f32,
    inner_col: Color32,
    sw_gl: bool,
) {
    if !(outer_r.is_finite() && outer_r > 1.0_f32) || inner_col.a() == 0 {
        return;
    }
    let trig: &[(f32, f32)] = if sw_gl {
        &unit_circle_trig_16()[..]
    } else {
        &vernier_trig_24()[..]
    };
    let n = trig.len();
    paint_pooled_mesh(painter, n + 1, n, |mesh| {
        mesh.colored_vertex(center, inner_col);
        for &(ca, sa) in trig {
            mesh.colored_vertex(
                center + egui::vec2(ca * outer_r, sa * outer_r),
                Color32::TRANSPARENT,
            );
        }
        let n_u32 = n as u32;
        for i in 0..n_u32 {
            mesh.add_triangle(0, 1 + i, 1 + ((i + 1) % n_u32));
        }
    });
}

/// Watchmaker's moonphase crescent ribbon hugging the upper-left bezel (`-3π/4`).
/// Transparent-background-safe, 0.0 Hz static when idle/asleep (`10` tris sw_gl when `inner_r < 20`, else `18` tris).
fn paint_moonlit_crescent(
    painter: &egui::Painter,
    center: Pos2,
    inner_r: f32,
    max_thick: f32,
    col: Color32,
    sw_gl: bool,
) {
    if !(inner_r > 2.0_f32 && max_thick > 0.4_f32) {
        return;
    }
    let center_a = -2.356_194_5_f32; // -3π/4 (~10:30 o'clock)
    let half_span = 0.72_f32;
    let steps: usize = if sw_gl && inner_r < 20.0_f32 { 6 } else { 10 };
    paint_pooled_mesh(painter, (steps + 1) * 2, steps * 2 - 2, |mesh| {
        for i in 0..=steps {
            let u = (i as f32) / (steps as f32);
            let a = center_a - half_span + 2.0_f32 * half_span * u;
            let (sa, ca) = a.sin_cos();
            let taper = (u * std::f32::consts::PI).sin().max(0.0_f32);
            let r_out = inner_r + max_thick * taper.powf(1.35_f32);
            let shade = 0.22_f32 + 0.78_f32 * taper;
            mesh.colored_vertex(
                center + egui::vec2(ca * inner_r, sa * inner_r),
                col.gamma_multiply(shade * 0.72_f32),
            );
            mesh.colored_vertex(
                center + egui::vec2(ca * r_out, sa * r_out),
                col.gamma_multiply(shade),
            );
        }
        for i in 0..steps {
            let v0 = (i * 2) as u32;
            let v1 = v0 + 1;
            let v2 = v0 + 2;
            let v3 = v0 + 3;
            if i == 0 {
                mesh.add_triangle(v0, v3, v2);
            } else if i + 1 == steps {
                mesh.add_triangle(v0, v1, v2);
            } else {
                mesh.add_triangle(v0, v1, v3);
                mesh.add_triangle(v0, v3, v2);
            }
        }
    });
}

#[derive(Clone, Copy)]
struct SigilDrawCtx {
    center: Pos2,
    size: f32,
    well_r: f32,
    color: Color32,
    ink: Color32,
    p: theme::Palette,
    dark: bool,
    sw_gl: bool,
}

/// Miniature 12-axis live Character Compass ring in `[r_in, r_out]`:
/// tangential baseline ticks, radial live contextual needles, and signed delta glow.
fn paint_character_compass_ring(
    painter: &egui::Painter,
    ctx: SigilDrawCtx,
    r_in: f32,
    r_out: f32,
    live: Option<[f32; 12]>,
    baseline: Option<[f32; 12]>,
    contextual: bool,
) {
    let span = r_out - r_in;
    if !span.is_finite() || span < 1.2_f32 {
        return;
    }
    let p = ctx.p;
    let r_mid = r_in + span * 0.55_f32;
    painter.circle_stroke(
        ctx.center,
        r_mid,
        Stroke::new(
            0.6_f32,
            p.hairline.gamma_multiply(if ctx.dark { 0.78_f32 } else { 0.68_f32 }),
        ),
    );
    // Warm 12-o'clock brass index pip.
    let north_col = if ctx.dark {
        p.amber.lerp_to_gamma(p.text, 0.32_f32).gamma_multiply(0.85_f32)
    } else {
        p.ink(p.amber).gamma_multiply(0.82_f32)
    };
    painter.circle_filled(
        ctx.center + egui::vec2(0.0_f32, -(r_out + 0.15_f32)),
        (ctx.size * 0.018_f32).clamp(0.95_f32, 1.45_f32),
        north_col,
    );

    let sanitize = |v: f32| if v.is_finite() { v.clamp(-1.0_f32, 1.0_f32) } else { 0.0_f32 };
    let r_of = |v: f32| r_in + span * (0.12_f32 + 0.86_f32 * ((v + 1.0_f32) * 0.5_f32));
    let trig = vernier_trig_24();
    let tick_half = (ctx.size * 0.022_f32).clamp(1.0_f32, 1.9_f32);
    let base_col = p.muted.gamma_multiply(if ctx.dark { 0.66_f32 } else { 0.62_f32 });
    let pos_delta_col = if ctx.dark {
        p.amber.lerp_to_gamma(p.teal, 0.35_f32)
    } else {
        p.ink(p.amber)
    };
    let neg_delta_col = if ctx.dark {
        p.purple.lerp_to_gamma(p.blue, 0.45_f32)
    } else {
        p.ink(p.blue)
    };

    for k in 0..12 {
        let (ca, sa) = trig[k * 2];
        let (tx, ty) = (-sa, ca);

        // Subtle spoke divider tick so all 12 axes stay legible even without inclinations.
        let spoke_p0 = ctx.center + egui::vec2(ca * r_in, sa * r_in);
        let spoke_p1 = ctx.center + egui::vec2(ca * (r_in + span * 0.32_f32), sa * (r_in + span * 0.32_f32));
        painter.line_segment(
            [spoke_p0, spoke_p1],
            Stroke::new(0.55_f32, p.hairline.gamma_multiply(0.65_f32)),
        );

        let base_v = baseline.map(|b| sanitize(b[k]));
        let live_v = live.map(|l| sanitize(l[k]));

        if let Some(bv) = base_v {
            let rb = r_of(bv);
            let bc = ctx.center + egui::vec2(ca * rb, sa * rb);
            painter.line_segment(
                [
                    bc - egui::vec2(tx * tick_half, ty * tick_half),
                    bc + egui::vec2(tx * tick_half, ty * tick_half),
                ],
                Stroke::new(0.85_f32, base_col),
            );
        }

        if let Some(lv) = live_v {
            let rl = r_of(lv);
            let delta = base_v.map_or(0.0_f32, |bv| lv - bv);
            let shifted = contextual && delta.abs() >= 0.08_f32;
            let shift_col = if delta >= 0.0_f32 { pos_delta_col } else { neg_delta_col };

            // Signed delta glow spanning `[r_base, r_live]`.
            if shifted {
                if let Some(bv) = base_v {
                    let rb = r_of(bv);
                    let mag = ((delta.abs() - 0.08_f32) / 0.92_f32).clamp(0.18_f32, 1.0_f32);
                    let d0 = ctx.center + egui::vec2(ca * rb, sa * rb);
                    let d1 = ctx.center + egui::vec2(ca * rl, sa * rl);
                    if !ctx.sw_gl {
                        painter.line_segment(
                            [d0, d1],
                            Stroke::new(
                                2.2_f32 + 1.3_f32 * mag,
                                shift_col.gamma_multiply(0.28_f32 * mag),
                            ),
                        );
                    }
                    painter.line_segment(
                        [d0, d1],
                        Stroke::new(1.25_f32, shift_col.gamma_multiply(0.88_f32)),
                    );
                }
            }

            // Live contextual radial needle from inner lip to `rl`.
            let needle_col = if shifted {
                shift_col.gamma_multiply(0.92_f32)
            } else if ctx.dark {
                ctx.color.lerp_to_gamma(p.text, 0.25_f32).gamma_multiply(0.76_f32)
            } else {
                ctx.ink.gamma_multiply(0.76_f32)
            };
            let n0 = ctx.center + egui::vec2(ca * r_in, sa * r_in);
            let n1 = ctx.center + egui::vec2(ca * rl, sa * rl);
            painter.line_segment(
                [n0, n1],
                Stroke::new(if shifted { 1.2_f32 } else { 0.95_f32 }, needle_col),
            );

            // Jewel needle tip pip (plus halo on shifted axes at hardware GL).
            if ctx.size >= 46.0_f32 || shifted {
                if shifted && !ctx.sw_gl {
                    let mag = ((delta.abs() - 0.08_f32) / 0.92_f32).clamp(0.20_f32, 1.0_f32);
                    painter.circle_filled(
                        n1,
                        1.7_f32 + 1.1_f32 * mag,
                        shift_col.gamma_multiply(0.28_f32 * mag),
                    );
                }
                painter.circle_filled(
                    n1,
                    if shifted { 1.15_f32 } else { 0.85_f32 },
                    needle_col,
                );
            }
        }
    }
}

/// Inward standing 6-lobe harmonic neural sine wave for `SigilFocus::ThinkingSelf`.
/// Zero heap allocations, zero runtime trig (uses `neural_wave_lut_48()`).
fn paint_inward_neural_wave(
    painter: &egui::Painter,
    ctx: SigilDrawCtx,
    osc: f32,
    inward: f32,
) {
    let wave_col = if ctx.dark {
        ctx.p.purple.lerp_to_gamma(ctx.color, 0.30_f32)
    } else {
        ctx.p.ink(ctx.p.purple)
    };
    if ctx.size < 24.0_f32 {
        painter.circle_stroke(
            ctx.center,
            ctx.well_r * 0.82_f32,
            Stroke::new(0.95_f32, wave_col.gamma_multiply(0.65_f32)),
        );
        return;
    }
    let lut = neural_wave_lut_48();
    let stride = if ctx.sw_gl { 2 } else { 1 };
    let r_mid = ctx.well_r * (0.83_f32 - 0.035_f32 * inward);
    let amp = (ctx.well_r * 0.082_f32).clamp(1.1_f32, 3.8_f32);
    let r_min = ctx.well_r * 0.62_f32;
    let r_max = ctx.well_r * 0.94_f32;

    let sample_pt = |idx: usize| -> Pos2 {
        let (ca, sa, ws) = lut[idx];
        let r = (r_mid + amp * ws * osc).clamp(r_min, r_max);
        ctx.center + egui::vec2(ca * r, sa * r)
    };

    // Pass 1: soft amethyst resonance glow (skipped on software GL).
    if !ctx.sw_gl {
        let glow_stroke = Stroke::new(
            if ctx.size >= 46.0_f32 { 2.5_f32 } else { 1.9_f32 },
            wave_col.gamma_multiply(if ctx.dark { 0.22_f32 } else { 0.16_f32 }),
        );
        let first = sample_pt(0);
        let mut prev = first;
        let mut i = stride;
        while i < 48 {
            let cur = sample_pt(i);
            painter.line_segment([prev, cur], glow_stroke);
            prev = cur;
            i += stride;
        }
        painter.line_segment([prev, first], glow_stroke);
    }

    // Pass 2: crisp standing neural sine filament.
    let core_stroke = Stroke::new(
        if ctx.size >= 46.0_f32 { 1.2_f32 } else { 0.95_f32 },
        wave_col.gamma_multiply(if ctx.dark { 0.78_f32 } else { 0.72_f32 }),
    );
    if ctx.sw_gl {
        let mut pts = Vec::with_capacity(48 / stride + 1);
        let mut i = 0;
        while i < 48 {
            pts.push(sample_pt(i));
            i += stride;
        }
        painter.add(egui::Shape::Path(egui::epaint::PathShape::closed_line(
            pts,
            core_stroke,
        )));
    } else {
        let first = sample_pt(0);
        let mut prev = first;
        let mut i = stride;
        while i < 48 {
            let cur = sample_pt(i);
            painter.line_segment([prev, cur], core_stroke);
            prev = cur;
            i += stride;
        }
        painter.line_segment([prev, first], core_stroke);
    }

    // Pass 3 (Portrait): inward resonance ticks from contracting troughs toward crystal core.
    if ctx.size >= 46.0_f32 {
        let tick_len = (ctx.well_r * 0.085_f32).clamp(1.3_f32, 3.4_f32);
        let tick_stroke = Stroke::new(0.85_f32, wave_col.gamma_multiply(0.55_f32));
        for idx in [2usize, 6, 10, 14, 18, 22, 26, 30, 34, 38, 42, 46] {
            let (ca, sa, ws) = lut[idx];
            if ws * osc < -0.22_f32 {
                let r = (r_mid + amp * ws * osc).clamp(r_min, r_max);
                let p0 = ctx.center + egui::vec2(ca * r, sa * r);
                let p1 = ctx.center + egui::vec2(ca * (r - tick_len), sa * (r - tick_len));
                painter.line_segment([p0, p1], tick_stroke);
            }
        }
    }
}

/// Directional outward radial fan mesh for `SigilFocus::AddressingPeer` (`12` tris sw_gl / `20` tris HW GL).
fn paint_outward_peer_glow_fan(
    painter: &egui::Painter,
    ctx: SigilDrawCtx,
    r_in: f32,
    r_out: f32,
    target_angle: f32,
    pulse: f32,
) {
    if !r_out.is_finite() || !r_in.is_finite() || r_out <= r_in + 0.5_f32 {
        return;
    }
    let beam_col = if ctx.dark {
        ctx.color.lerp_to_gamma(ctx.p.amber, 0.38_f32)
    } else {
        ctx.ink.lerp_to_gamma(ctx.p.amber, 0.28_f32)
    };
    let half_cone = 0.62_f32;
    let steps: usize = if ctx.sw_gl { 6 } else { 10 };
    let base_alpha = (if ctx.dark { 0.44_f32 } else { 0.30_f32 }) * (0.72_f32 + 0.28_f32 * pulse);
    paint_pooled_mesh(painter, (steps + 1) * 2, steps * 2, |mesh| {
        for i in 0..=steps {
            let u = (i as f32) / (steps as f32);
            let a = target_angle - half_cone + 2.0_f32 * half_cone * u;
            let (sa, ca) = a.sin_cos();
            let falloff = (u * std::f32::consts::PI).sin().max(0.0_f32);
            mesh.colored_vertex(
                ctx.center + egui::vec2(ca * r_in, sa * r_in),
                beam_col.gamma_multiply(base_alpha * falloff),
            );
            mesh.colored_vertex(
                ctx.center + egui::vec2(ca * r_out, sa * r_out),
                Color32::TRANSPARENT,
            );
        }
        for i in 0..steps {
            let v0 = (i * 2) as u32;
            let v1 = v0 + 1;
            let v2 = v0 + 2;
            let v3 = v0 + 3;
            mesh.add_triangle(v0, v1, v3);
            mesh.add_triangle(v0, v3, v2);
        }
    });
}

/// Focused bezel rim beacon arc + directional pip for `SigilFocus::AddressingPeer`.
fn paint_outward_peer_beacon(
    painter: &egui::Painter,
    ctx: SigilDrawCtx,
    arc_r: f32,
    target_angle: f32,
    pulse: f32,
) {
    let beam_col = if ctx.dark {
        ctx.color.lerp_to_gamma(ctx.p.amber, 0.44_f32)
    } else {
        ctx.ink.lerp_to_gamma(ctx.p.amber, 0.28_f32)
    };
    let gain = 0.72_f32 + 0.28_f32 * pulse;
    paint_arc(
        painter,
        ctx.center,
        arc_r,
        target_angle - 0.42_f32,
        target_angle + 0.42_f32,
        if ctx.sw_gl { 8 } else { 14 },
        Stroke::new(
            if ctx.size >= 34.0_f32 { 1.65_f32 } else { 1.15_f32 },
            beam_col.gamma_multiply(0.88_f32 * gain),
        ),
    );
    let pip_pos = ctx.center + egui::vec2(target_angle.cos() * arc_r, target_angle.sin() * arc_r);
    let pip_r = (ctx.size * 0.032_f32).clamp(1.1_f32, 2.2_f32);
    if !ctx.sw_gl {
        painter.circle_filled(pip_pos, pip_r * 1.9_f32, beam_col.gamma_multiply(0.28_f32 * gain));
    }
    painter.circle_filled(
        pip_pos,
        pip_r,
        if ctx.dark {
            beam_col.lerp_to_gamma(ctx.p.text, 0.45_f32)
        } else {
            beam_col
        },
    );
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
    let warm = if dark { p.amber } else { p.ink(p.amber) };
    let cool = if dark { p.blue } else { p.ink(p.blue) };
    let neutral = if dark {
        base_color.lerp_to_gamma(p.text, 0.30_f32)
    } else {
        p.ink(base_color).lerp_to_gamma(p.muted, 0.28_f32)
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

    let sw_gl = is_software_gl();
    let medallion = spec.housing == SigilHousing::Medallion;
    let target_angle = spec.peer_angle.filter(|a| a.is_finite()).unwrap_or(dom_angle);
    let arousal_val = finite_vad.map_or(0.0_f32, |[_, a, _]| a);

    // Single animation clock read & per-pass deduplicated repaint schedule — strictly 0.0 Hz
    // when `!spec.active` or on software OpenGL (`llvmpipe`, which renders a steady active
    // ring instead of burning CPU on continuous pulse rasterization), and at most ONE
    // `calm_animation_interval(100)` request per pass on hardware GL.
    let (pulse, wave_osc, wave_inward) = if spec.active {
        if sw_gl {
            (0.55_f32, 0.5_f32, 0.25_f32)
        } else {
            let t = ui.input(|i| i.time);
            {
                static LAST_SIGIL_REPAINT_PASS: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(u64::MAX);
                let pass = ui.ctx().cumulative_pass_nr();
                if LAST_SIGIL_REPAINT_PASS.swap(pass, std::sync::atomic::Ordering::Relaxed) != pass {
                    ui.ctx()
                        .request_repaint_after(calm_animation_interval(100));
                }
            }
            let osc = if t.is_finite() {
                (t * 3.1_f64).cos() as f32
            } else {
                0.72_f32
            };
            (lub_dub_pulse(t, arousal_val), osc, 0.5_f32 * (1.0_f32 - osc))
        }
    } else {
        (0.0_f32, 0.72_f32, 0.0_f32)
    };

    let well_r = size
        * if medallion {
            match lod {
                SigilLod::Micro => 0.44_f32,
                SigilLod::Compact => 0.38_f32,
                SigilLod::Standard => 0.345_f32,
                SigilLod::Portrait => 0.335_f32,
            }
        } else {
            match lod {
                SigilLod::Micro => 0.43_f32,
                SigilLod::Compact => 0.405_f32,
                SigilLod::Standard => 0.395_f32,
                SigilLod::Portrait => 0.390_f32,
            }
        };
    let bezel_r = if medallion {
        size * match lod {
            SigilLod::Micro => 0.475_f32,
            SigilLod::Compact => 0.415_f32,
            SigilLod::Standard | SigilLod::Portrait => 0.415_f32,
        }
    } else {
        (size * 0.475_f32)
            .min(size * 0.5_f32 - 1.45_f32)
            .max(well_r + 0.8_f32)
    };
    let aura_max_r = size * 0.495_f32;
    let dctx = SigilDrawCtx {
        center,
        size,
        well_r,
        color,
        ink,
        p,
        dark,
        sw_gl,
    };

    // Layer 0 & Layer 1: Living horological medallion housing OR classic squircle housing.
    let housing = p
        .panel
        .lerp_to_gamma(color, if dark { 0.12_f32 } else { 0.08_f32 });
    let plinth = p
        .plinth
        .lerp_to_gamma(color, if dark { 0.05_f32 } else { 0.04_f32 });

    if medallion {
        if size >= 22.0_f32 {
            let aura_hue = if let Some([v, _, _]) = finite_vad {
                vad_aura_color(v, color, p, dark)
            } else if spec.active {
                color.lerp_to_gamma(p.amber, 0.22_f32)
            } else {
                p.blue.lerp_to_gamma(p.muted, 0.48_f32)
            };
            if spec.active {
                let aura_r = (bezel_r + (aura_max_r - bezel_r) * (0.62_f32 + 0.38_f32 * pulse))
                    .min(aura_max_r);
                let inner_alpha =
                    (0.34_f32 + 0.28_f32 * pulse) * if dark { 1.0_f32 } else { 0.68_f32 };
                paint_radial_aura_mesh(
                    &painter,
                    center,
                    aura_r,
                    aura_hue.gamma_multiply(inner_alpha),
                    sw_gl,
                );
            } else {
                // Hushed 0.0 Hz static aura + watchmaker's moonlit crescent when idle/asleep.
                let aura_r = (bezel_r + (aura_max_r - bezel_r) * 0.65_f32).min(aura_max_r);
                let inner_alpha = (if finite_vad.is_some() {
                    0.22_f32
                } else {
                    0.14_f32
                }) * if dark { 1.0_f32 } else { 0.60_f32 };
                paint_radial_aura_mesh(
                    &painter,
                    center,
                    aura_r,
                    aura_hue.gamma_multiply(inner_alpha),
                    sw_gl,
                );
                let moon_col = if dark {
                    Color32::from_rgb(190, 210, 240).gamma_multiply(0.76_f32)
                } else {
                    p.muted
                        .lerp_to_gamma(p.blue, 0.38_f32)
                        .gamma_multiply(0.62_f32)
                };
                let moon_in = bezel_r + 0.45_f32;
                let moon_thick = (size * 0.052_f32)
                    .clamp(1.4_f32, 4.0_f32)
                    .min((aura_max_r - moon_in).max(0.0_f32));
                paint_moonlit_crescent(&painter, center, moon_in, moon_thick, moon_col, sw_gl);
            }
            if spec.focus == SigilFocus::AddressingPeer {
                paint_outward_peer_glow_fan(
                    &painter,
                    dctx,
                    well_r * 0.94_f32,
                    aura_max_r,
                    target_angle,
                    pulse,
                );
            }
        }

        let housing_bezel = if spec.epoch == 0 {
            p.panel
                .lerp_to_gamma(color, if dark { 0.07_f32 } else { 0.05_f32 })
        } else {
            housing
        };
        painter.circle_filled(center, bezel_r, housing_bezel);

        let mut bezel_stroke = if spec.active {
            ink.lerp_to_gamma(p.amber, if dark { 0.24_f32 } else { 0.14_f32 })
                .gamma_multiply(if dark { 0.82_f32 } else { 0.72_f32 })
        } else {
            housing_bezel.lerp_to_gamma(
                if dark { p.amber } else { ink },
                if dark { 0.32_f32 } else { 0.28_f32 },
            )
        };
        if !spec.active && size >= 24.0_f32 {
            if let Some([v, a, _]) = finite_vad {
                let aura_col = vad_aura_color(v, color, p, dark);
                let glaze =
                    (0.20_f32 + 0.18_f32 * v.abs().max(a.abs())).clamp(0.20_f32, 0.38_f32);
                bezel_stroke = bezel_stroke.lerp_to_gamma(aura_col, glaze);
            }
        }
        if spec.epoch == 0 {
            // Pre-adoption dashed birth bezel visually signaling "Behind the Curtain".
            let birth_col = bezel_stroke
                .lerp_to_gamma(p.muted, if dark { 0.32_f32 } else { 0.38_f32 })
                .gamma_multiply(if dark { 0.82_f32 } else { 0.78_f32 });
            paint_dotted_ring(
                &painter,
                center,
                bezel_r,
                if size >= 46.0_f32 {
                    32
                } else if size >= 28.0_f32 {
                    24
                } else {
                    16
                },
                0.50_f32,
                Stroke::new(if size >= 34.0_f32 { 1.15_f32 } else { 0.95_f32 }, birth_col),
            );
        } else {
            painter.circle_stroke(center, bezel_r, Stroke::new(1.0_f32, bezel_stroke));
        }

        if size >= 24.0_f32 {
            let catch_col = if dark {
                p.amber
                    .lerp_to_gamma(p.text, 0.55_f32)
                    .gamma_multiply(if spec.epoch == 0 { 0.26_f32 } else { 0.42_f32 })
            } else {
                Color32::from_rgba_unmultiplied(
                    255,
                    253,
                    246,
                    if spec.epoch == 0 { 155 } else { 220 },
                )
            };
            paint_arc(
                &painter,
                center,
                (bezel_r - 0.6_f32).max(1.0_f32),
                -1.35_f32,
                -0.18_f32,
                if sw_gl { 8 } else { 14 },
                Stroke::new(if size >= 34.0_f32 { 1.15_f32 } else { 0.85_f32 }, catch_col),
            );
        }

        painter.circle_filled(center, well_r, plinth);
    } else {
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
                    let glaze =
                        (0.20_f32 + 0.18_f32 * v.abs().max(a.abs())).clamp(0.20_f32, 0.38_f32);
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

        painter.circle_filled(center, well_r, plinth);

        if spec.focus == SigilFocus::AddressingPeer && size >= 22.0_f32 {
            paint_outward_peer_glow_fan(
                &painter,
                dctx,
                well_r * 0.90_f32,
                aura_max_r,
                target_angle,
                pulse,
            );
        }
    }

    // Layer 1b: Miniature 12-axis live Character Compass ring OR legacy calibration vernier bezel.
    if size >= 36.0_f32 {
        if spec.compass_ring && spec.epoch > 0 {
            paint_character_compass_ring(
                &painter,
                dctx,
                well_r + 0.65_f32,
                bezel_r - 0.65_f32,
                spec.inclinations,
                spec.baseline,
                spec.contextual,
            );
        } else if !medallion {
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
    }

    if spec.focus == SigilFocus::AddressingPeer && size >= 22.0_f32 {
        paint_outward_peer_beacon(
            &painter,
            dctx,
            if medallion { bezel_r } else { well_r + 0.4_f32 },
            target_angle,
            pulse,
        );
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

        // Soft radial emotional glow behind the crystal (single pooled Mesh on squircle;
        // medallion already renders the un-caged outer radial breathing VAD aura).
        if !medallion {
            paint_radial_aura_mesh(
                &painter,
                center,
                well_r * (0.90_f32 + 0.05_f32 * arousal_norm),
                aura_col.gamma_multiply(intensity * if dark { 0.30_f32 } else { 0.22_f32 }),
                sw_gl,
            );
        }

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

    // Active lub-dub rim pulse (reuses single top-of-function clock & repaint schedule).
    if spec.active {
        let aura_alpha = (0.14_f32 + 0.22_f32 * pulse) * if dark { 1.0_f32 } else { 0.80_f32 };
        let aura_r = well_r * (0.93_f32 + 0.06_f32 * pulse);
        painter.circle_stroke(
            center,
            aura_r,
            Stroke::new(
                if size >= 34.0_f32 { 2.2_f32 } else { 1.4_f32 },
                ink.gamma_multiply(aura_alpha),
            ),
        );
        painter.circle_stroke(
            center,
            well_r,
            Stroke::new(
                if size >= 34.0_f32 { 1.15_f32 } else { 0.9_f32 },
                ink.gamma_multiply(0.28_f32 + 0.34_f32 * pulse),
            ),
        );
    }

    // Layer 2b: Inward standing neural sine wave when reflecting (`SigilFocus::ThinkingSelf`).
    if spec.focus == SigilFocus::ThinkingSelf {
        paint_inward_neural_wave(&painter, dctx, wave_osc, wave_inward);
    }

    // Layer 3 (under-track): Orbital Epoch Astrolabe tracks & swept growth arc (`size >= 22`).
    let orbit_r = well_r
        * match lod {
            SigilLod::Micro => 0.90_f32,
            SigilLod::Compact => 0.90_f32,
            SigilLod::Standard => 0.89_f32,
            SigilLod::Portrait => 0.885_f32,
        };
    let mut epoch_pearls = [(Pos2::ZERO, 0.0_f32, Color32::TRANSPARENT, false); 6];
    let mut epoch_pearl_len = 0usize;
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
                if epoch_pearl_len < epoch_pearls.len() {
                    epoch_pearls[epoch_pearl_len] = (pos, base_pearl_r, pearl_lead, size >= 34.0_f32);
                    epoch_pearl_len += 1;
                }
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
                if epoch_pearl_len < epoch_pearls.len() {
                    epoch_pearls[epoch_pearl_len] = (
                        p_old,
                        base_pearl_r * 0.78_f32,
                        p.amber.gamma_multiply(0.86_f32),
                        false,
                    );
                    epoch_pearl_len += 1;
                }
                if epoch_pearl_len < epoch_pearls.len() {
                    epoch_pearls[epoch_pearl_len] = (
                        p_new,
                        base_pearl_r * 1.08_f32,
                        p.amber.lerp_to_gamma(pearl_lead, 0.35_f32),
                        size >= 34.0_f32,
                    );
                    epoch_pearl_len += 1;
                }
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
                    if epoch_pearl_len < epoch_pearls.len() {
                        epoch_pearls[epoch_pearl_len] = (pos, pr, col, newest && size >= 34.0_f32);
                        epoch_pearl_len += 1;
                    }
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
                let ghost_fill = p.muted.gamma_multiply(if dark { 0.07_f32 } else { 0.08_f32 });
                paint_pooled_mesh(&painter, 25, 24, |ghost| {
                    ghost.colored_vertex(center, ghost_fill);
                    for &pt in &base_pts {
                        ghost.colored_vertex(pt, ghost_fill);
                    }
                    for j in 0u32..24 {
                        ghost.add_triangle(0, 1 + j, 1 + ((j + 1) % 24));
                    }
                });
                paint_closed_poly_stroke(
                    &painter,
                    &base_pts,
                    Stroke::new(
                        0.85_f32,
                        p.muted.gamma_multiply(if dark { 0.44_f32 } else { 0.52_f32 }),
                    ),
                );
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

        paint_pooled_mesh(&painter, 25, 24, |mesh| {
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
        });

        // Crisp refractive contour around the crystal perimeter.
        let rim_w = (size / 44.0_f32).clamp(0.75_f32, 1.45_f32);
        let rim_col = if dark {
            color.lerp_to_gamma(Color32::from_rgb(255, 251, 242), 0.36_f32)
        } else {
            ink.gamma_multiply(0.92_f32)
        };
        paint_closed_poly_stroke(&painter, &pts, Stroke::new(rim_w, rim_col));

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
        let mut apex_radii = [0.0_f32; 8];
        let mut pts = [center; 16];
        for (i, slot) in apex_radii.iter_mut().take(lobes).enumerate() {
            let r_a = crystal_r * (0.56_f32 + 0.44_f32 * next_prng(&mut rng));
            *slot = r_a;
            let a = base_rot + (i as f32) * sector;
            pts[i * 2] = center + egui::vec2(a.cos() * r_a, a.sin() * r_a);
        }
        let valley_ratio = 0.52_f32 + 0.14_f32 * next_prng(&mut rng);
        for i in 0..lobes {
            let avg = 0.5_f32 * (apex_radii[i] + apex_radii[(i + 1) % lobes]);
            let r_v = (avg * valley_ratio).max(crystal_r * 0.24_f32);
            let a_v = base_rot + (i as f32) * sector + half_sector;
            pts[i * 2 + 1] = center + egui::vec2(a_v.cos() * r_v, a_v.sin() * r_v);
        }
        let seed_pts = &pts[..lobes * 2];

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
        paint_pooled_mesh(&painter, seed_pts.len() + 1, seed_pts.len(), |hull| {
            hull.colored_vertex(center, core_fill.gamma_multiply(0.90_f32));
            for (j, &pt) in seed_pts.iter().enumerate() {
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
            let n_u32 = seed_pts.len() as u32;
            for j in 0..n_u32 {
                hull.add_triangle(0, 1 + j, 1 + ((j + 1) % n_u32));
            }
        });

        // Refractive crystal perimeter + internal star ridges.
        let rim_w = (size / 46.0_f32).clamp(0.75_f32, 1.35_f32);
        let rim_col = if dark {
            color.lerp_to_gamma(Color32::from_rgb(255, 251, 242), 0.34_f32)
        } else {
            ink.gamma_multiply(0.88_f32)
        };
        paint_closed_poly_stroke(&painter, seed_pts, Stroke::new(rim_w, rim_col));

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
                painter.line_segment([center, seed_pts[i * 2]], ridge_stroke);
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
            let best_i = apex_radii[..lobes]
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .map(|(i, _)| i)
                .unwrap_or(0);
            let tip = seed_pts[best_i * 2];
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
    for &(pos, pr, fill, glint) in &epoch_pearls[..epoch_pearl_len] {
        paint_orbital_pearl(&painter, pos, pr, fill, plinth, dark, glint);
    }
}

/// Un-caged circular horological medallion presentation of a persona's living state
/// (breathing radial-gradient VAD aura, moonlit idle crescent, 12-axis live Character
/// Compass ring, and inward/outward neural focus cues). Gracefully adapts at small sizes.
pub fn persona_medallion(
    ui: &Ui,
    rect: Rect,
    label: &str,
    color: Color32,
    spec: &PersonaSigilSpec,
) {
    let mut medallion = *spec;
    medallion.housing = SigilHousing::Medallion;
    medallion.compass_ring = true;
    persona_sigil(ui, rect, label, color, &medallion);
}

/// Deterministic fallback persona mark delegating to the Optical Astrolabe engine.
pub fn persona_mark(ui: &Ui, rect: Rect, label: &str, color: Color32) {
    persona_sigil(ui, rect, label, color, &PersonaSigilSpec::seeded(label));
}

/// Paint physical-instrument specimen card chrome with a 3-stroke glass-and-brass bevel:
/// 1. Outer hairline rim glazing the card perimeter
/// 2. Top 2-tri gradient catchlight `egui::Mesh` (plus optional refined top accent rule)
/// 3. Subtle bottom grounding line anchoring the surface against the canvas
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
    let inset = (safe_radius * 0.72_f32).clamp(2.0_f32, max_inset);
    let x0 = rect.left() + inset;
    let x1 = rect.right() - inset;
    if x1 <= x0 {
        return;
    }
    let sw_gl = is_software_gl();

    // Stroke 1: Outer glass-and-brass hairline rim.
    let outer_hairline = match accent {
        Some(col) => p
            .ink(col)
            .lerp_to_gamma(p.amber, if dark { 0.18_f32 } else { 0.12_f32 })
            .gamma_multiply(if dark { 0.34_f32 } else { 0.26_f32 }),
        None if dark => p
            .amber
            .lerp_to_gamma(p.text, 0.45_f32)
            .gamma_multiply(0.11_f32),
        None => p.muted.gamma_multiply(0.14_f32),
    };
    draw.rect_stroke(
        rect,
        safe_radius,
        Stroke::new(0.85_f32, outer_hairline),
        egui::StrokeKind::Inside,
    );

    // Stroke 2: Optional top accent hairline + top 2-tri gradient catchlight Mesh (4 verts, 2 tris).
    let (y_top, tl_col, tr_col) = if let Some(col) = accent {
        let ink = p.ink(col);
        let accent_alpha = if dark { 0.80_f32 } else { 0.74_f32 };
        draw.line_segment(
            [
                egui::pos2(x0, rect.top() + 0.9_f32),
                egui::pos2(x1, rect.top() + 0.9_f32),
            ],
            Stroke::new(1.5_f32, ink.gamma_multiply(accent_alpha)),
        );
        let (tl, tr) = if dark {
            (
                ink.lerp_to_gamma(p.text, 0.35_f32).gamma_multiply(0.15_f32),
                ink.lerp_to_gamma(p.amber, 0.38_f32).gamma_multiply(0.25_f32),
            )
        } else {
            (
                Color32::from_rgba_unmultiplied(255, 253, 247, 160),
                ink.lerp_to_gamma(Color32::from_rgb(255, 253, 247), 0.78_f32)
                    .gamma_multiply(0.75_f32),
            )
        };
        (rect.top() + 1.65_f32, tl, tr)
    } else {
        let (tl, tr) = if dark {
            (
                p.specular.gamma_multiply(0.72_f32),
                p.amber.lerp_to_gamma(p.text, 0.52_f32).gamma_multiply(0.22_f32),
            )
        } else {
            (
                Color32::from_rgba_unmultiplied(255, 253, 247, 175),
                Color32::from_rgba_unmultiplied(255, 253, 247, 232),
            )
        };
        (rect.top() + 0.75_f32, tl, tr)
    };
    let band_h = if sw_gl {
        2.0_f32
    } else if dark {
        3.25_f32
    } else {
        2.75_f32
    };
    let y_bot = (y_top + band_h).min(rect.bottom() - 1.5_f32);
    if y_bot > y_top + 0.25_f32 {
        paint_pooled_mesh(&draw, 4, 2, |mesh| {
            mesh.colored_vertex(egui::pos2(x0, y_top), tl_col);
            mesh.colored_vertex(egui::pos2(x1, y_top), tr_col);
            mesh.colored_vertex(egui::pos2(x1, y_bot), Color32::TRANSPARENT);
            mesh.colored_vertex(egui::pos2(x0, y_bot), Color32::TRANSPARENT);
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(0, 2, 3);
        });
    }

    // Stroke 3: Subtle bottom grounding line.
    if rect.height() >= 10.0_f32 {
        let ground_col = if dark {
            Color32::from_rgba_unmultiplied(4, 6, 12, 118)
        } else {
            Color32::from_rgba_unmultiplied(42, 34, 24, 34)
        };
        draw.line_segment(
            [
                egui::pos2(x0, rect.bottom() - 0.9_f32),
                egui::pos2(x1, rect.bottom() - 0.9_f32),
            ],
            Stroke::new(1.0_f32, ground_col),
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
    let pad_x = 10.0_f32;
    let pad_y = 4.5_f32;
    let spacing_x = 3.0_f32;
    let spacing_y = 3.0_f32;

    struct MeasuredTab<'a, T> {
        value: T,
        label: &'a str,
        active: bool,
        label_galley: Arc<egui::Galley>,
        count_galley: Option<Arc<egui::Galley>>,
        total_w: f32,
        total_h: f32,
    }

    let mut measured = Vec::with_capacity(items.len());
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
            egui::WidgetText::from(RichText::new(txt).monospace().size(10.5_f32)).into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            )
        });
        let count_w = count_galley
            .as_ref()
            .map_or(0.0_f32, |g| g.size().x + 14.0_f32);
        let total_w = (pad_x * 2.0_f32 + label_galley.size().x + count_w).ceil();
        let total_h = (label_galley.size().y + pad_y * 2.0_f32)
            .max(26.0_f32)
            .ceil();
        measured.push(MeasuredTab {
            value,
            label,
            active,
            label_galley,
            count_galley,
            total_w,
            total_h,
        });
    }

    let paint_tab = |ui: &mut Ui, tab: MeasuredTab<'_, T>, current: &mut T, changed: &mut bool| {
        let MeasuredTab {
            value,
            label,
            active,
            label_galley,
            count_galley,
            total_w,
            total_h,
        } = tab;
        let (rect, resp) =
            ui.allocate_exact_size(egui::vec2(total_w, total_h), egui::Sense::click());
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
            (p.hover.gamma_multiply(0.78_f32), Stroke::NONE, p.text)
        } else {
            (Color32::TRANSPARENT, Stroke::NONE, p.muted)
        };
        let painter = ui.painter();
        if fill != Color32::TRANSPARENT {
            painter.rect_filled(rect, 5.0_f32, fill);
        }
        let final_stroke = if focused {
            Stroke::new(1.2_f32, tone.map(|t| p.ink(t)).unwrap_or(p.accent))
        } else {
            stroke
        };
        if final_stroke != Stroke::NONE {
            painter.rect_stroke(rect, 5.0_f32, final_stroke, egui::StrokeKind::Inside);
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
                    p.panel
                        .lerp_to_gamma(accent_tone, if p.dark { 0.28_f32 } else { 0.18_f32 })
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
            *changed = true;
        }
    };

    let frame = egui::Frame::new()
        .fill(rail_fill)
        .stroke(Stroke::new(1.0_f32, p.hairline))
        .corner_radius(7)
        .inner_margin(egui::Margin::same(3));

    ui.push_id(id, |ui| {
        if ui.layout().prefer_right_to_left() {
            // Inside RTL containers (e.g. `egui::Sides` right closure or `right_to_left` bars),
            // reserve the exact wrapped rail size flush-right first, then paint tabs in LTR order.
            let frame_pad = frame.total_margin().sum();
            let interact_h = ui.spacing().interact_size.y;
            let max_content_w = if ui.is_sizing_pass() {
                f32::INFINITY
            } else {
                (ui.available_width() - frame_pad.x).max(0.0_f32)
            };
            let mut row_counts: Vec<usize> = Vec::new();
            let mut row_count = 0usize;
            let mut row_w = 0.0_f32;
            let mut row_h = 0.0_f32;
            let mut content_w = 0.0_f32;
            let mut content_h = 0.0_f32;
            for tab in &measured {
                if row_count > 0 && row_w + spacing_x + tab.total_w > max_content_w {
                    row_counts.push(row_count);
                    content_w = content_w.max(row_w);
                    content_h += row_h.max(interact_h) + spacing_y;
                    row_count = 1;
                    row_w = tab.total_w;
                    row_h = tab.total_h;
                } else {
                    if row_count > 0 {
                        row_w += spacing_x;
                    }
                    row_count += 1;
                    row_w += tab.total_w;
                    row_h = row_h.max(tab.total_h);
                }
            }
            if row_count > 0 {
                row_counts.push(row_count);
                content_w = content_w.max(row_w);
                content_h += row_h.max(interact_h);
            }
            let outer_size = egui::vec2(content_w + frame_pad.x, content_h + frame_pad.y);
            ui.allocate_ui_with_layout(
                outer_size,
                egui::Layout::top_down(Align::Min),
                |ui| {
                    frame.show(ui, |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(spacing_x, spacing_y);
                        let mut iter = measured.into_iter();
                        for count in row_counts {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(spacing_x, spacing_y);
                                for tab in iter.by_ref().take(count) {
                                    paint_tab(ui, tab, current, &mut changed);
                                }
                            });
                        }
                    });
                },
            );
        } else {
            frame.show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(spacing_x, spacing_y);
                    for tab in measured {
                        paint_tab(ui, tab, current, &mut changed);
                    }
                });
            });
        }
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
    let raw_w = ui.available_width();
    let total_w = if raw_w.is_finite() {
        raw_w.max(80.0_f32)
    } else {
        220.0_f32
    };
    let frame = egui::Frame::new()
        .fill(p.field)
        .stroke(stroke)
        .corner_radius(theme::RADIUS_SM)
        .inner_margin(egui::Margin::symmetric(8, 4));
    let frame_margin_x = frame.total_margin().sum().x.max(18.0_f32);
    let inner_w = (total_w - frame_margin_x).max(40.0_f32);
    frame.show(ui, |ui| {
        ui.set_min_width(inner_w);
        ui.set_max_width(inner_w);
        ui.horizontal(|ui| {
            ui.set_min_height(18.0_f32);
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
            let clear_reserve = if has_text { 26.0_f32 } else { 0.0_f32 };
            let edit_w = (ui.available_width() - clear_reserve).max(16.0_f32);
            let resp = ui.add(
                egui::TextEdit::singleline(query)
                    .id(edit_id)
                    .font(FontId::proportional(theme::BODY_TEXT))
                    .frame(false)
                    .margin(egui::Margin::ZERO)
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
                clear_resp.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        ui.is_enabled(),
                        "Clear search",
                    )
                });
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
static SW_GL_TESS_APPLIED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static FRAMEBUFFER_PIXELS: AtomicU64 = AtomicU64::new(0);
const NO_FRAME_RECORDED: u64 = u64::MAX;
static LAST_FRAME_START_MS: AtomicU64 = AtomicU64::new(NO_FRAME_RECORDED);
static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();
static SW_GL_STREAM_MS_OVERRIDE: OnceLock<Option<u64>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_SOFTWARE_GL_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static TEST_FRAMEBUFFER_PIXELS_OVERRIDE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static TEST_SW_GL_STREAM_MS_OVERRIDE: std::cell::Cell<Option<Option<u64>>> = const { std::cell::Cell::new(None) };
}

fn monotonic_now_ms() -> u64 {
    let epoch = *MONOTONIC_EPOCH.get_or_init(Instant::now);
    epoch.elapsed().as_millis().min(u64::MAX as u128) as u64
}

fn parse_sw_gl_stream_ms(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .map(|ms| ms.clamp(100, 2000))
}

fn sw_gl_stream_ms_env() -> Option<u64> {
    *SW_GL_STREAM_MS_OVERRIDE.get_or_init(|| {
        parse_sw_gl_stream_ms(std::env::var("AI_PERSONAS_SW_GL_STREAM_MS").ok().as_deref())
    })
}

fn software_gl_stream_interval_for(
    sw_gl: bool,
    pixels: u64,
    env_override_ms: Option<u64>,
) -> Duration {
    if !sw_gl {
        return Duration::from_millis(80);
    }
    if let Some(ms) = env_override_ms {
        return Duration::from_millis(ms.clamp(100, 2000));
    }
    if pixels >= 8_000_000 {
        Duration::from_millis(1150)
    } else if pixels >= 6_000_000 {
        Duration::from_millis(1000)
    } else if pixels >= 2_500_000 {
        Duration::from_millis(400)
    } else {
        Duration::from_millis(250)
    }
}

/// Record the active framebuffer's physical pixel count and frame-start timestamp so
/// background data workers can pace software-GL repaints to the display's pixel budget.
pub(crate) fn record_frame_metrics(ctx: &egui::Context) {
    let rect = ctx.content_rect();
    let ppp = ctx.pixels_per_point();
    let w = if rect.width().is_finite() && ppp.is_finite() {
        (rect.width() * ppp).max(0.0_f32) as u64
    } else {
        0
    };
    let h = if rect.height().is_finite() && ppp.is_finite() {
        (rect.height() * ppp).max(0.0_f32) as u64
    } else {
        0
    };
    FRAMEBUFFER_PIXELS.store(w.saturating_mul(h), Ordering::Relaxed);
    LAST_FRAME_START_MS.store(monotonic_now_ms(), Ordering::Relaxed);
    if is_software_gl()
        && (ppp >= 1.5 || framebuffer_pixels() >= 4_000_000)
        && !SW_GL_TESS_APPLIED.swap(true, Ordering::Relaxed)
    {
        ctx.tessellation_options_mut(|opts| {
            opts.feathering = false;
            opts.bezier_tolerance = 0.6_f32;
        });
    }
}

/// Most recently observed physical framebuffer pixel count (`width_px * height_px`).
pub(crate) fn framebuffer_pixels() -> u64 {
    #[cfg(test)]
    if let Some(override_px) = TEST_FRAMEBUFFER_PIXELS_OVERRIDE.with(std::cell::Cell::get) {
        return override_px;
    }
    FRAMEBUFFER_PIXELS.load(Ordering::Relaxed)
}

/// Pixel-aware live streaming refresh cadence: 80ms (12.5 Hz) on hardware GL, or
/// pixel-budgeted pacing on software GL (`llvmpipe`/`softpipe`/`swiftshader`) with an
/// optional `AI_PERSONAS_SW_GL_STREAM_MS` override clamped to `100..=2000` ms.
pub(crate) fn software_gl_stream_interval() -> Duration {
    let pixels = framebuffer_pixels();
    #[cfg(test)]
    let env_override = TEST_SW_GL_STREAM_MS_OVERRIDE
        .with(std::cell::Cell::get)
        .unwrap_or_else(sw_gl_stream_ms_env);
    #[cfg(not(test))]
    let env_override = sw_gl_stream_ms_env();

    software_gl_stream_interval_for(is_software_gl(), pixels, env_override)
}

/// Request a repaint for background data updates. Immediate on hardware GL; on software GL,
/// coalesces all workers into a single frame per `software_gl_stream_interval()` pacing window
/// while OS mouse/keyboard input remains 0ms-latency.
pub(crate) fn request_data_repaint(ctx: &egui::Context) {
    if !is_software_gl() {
        ctx.request_repaint();
        return;
    }
    let last_ms = LAST_FRAME_START_MS.load(Ordering::Relaxed);
    if last_ms == NO_FRAME_RECORDED {
        ctx.request_repaint();
        return;
    }
    let now_ms = monotonic_now_ms();
    let elapsed_ms = now_ms.saturating_sub(last_ms);
    let interval_ms = software_gl_stream_interval().as_millis() as u64;
    if elapsed_ms >= interval_ms {
        ctx.request_repaint();
    } else {
        ctx.request_repaint_after(Duration::from_millis(interval_ms - elapsed_ms));
    }
}

fn env_forces_software_gl_value(val: Option<&str>) -> bool {
    val.map(|v| {
        let trimmed = v.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
    .unwrap_or(false)
}

fn env_forces_software_gl() -> bool {
    env_forces_software_gl_value(std::env::var("LIBGL_ALWAYS_SOFTWARE").ok().as_deref())
}

fn is_software_gl_renderer(renderer: &str) -> bool {
    let lower = renderer.to_ascii_lowercase();
    lower.contains("llvmpipe")
        || lower.contains("softpipe")
        || lower.contains("swrast")
        || lower.contains("swiftshader")
        || lower.contains("lavapipe")
        || lower.contains("software")
        || lower.contains("gdi generic")
        || lower.contains("microsoft basic render")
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
        is_software_gl_renderer(&renderer)
    });
}

/// Returns `true` when the desktop UI is rendering via a software OpenGL rasterizer.
pub fn is_software_gl() -> bool {
    #[cfg(test)]
    if let Some(override_val) = TEST_SOFTWARE_GL_OVERRIDE.with(std::cell::Cell::get) {
        return override_val;
    }
    if let Some(&cached) = SOFTWARE_GL.get() {
        return cached;
    }
    env_forces_software_gl()
}

fn calm_animation_interval_for(default_ms: u64, sw_gl: bool) -> std::time::Duration {
    let ms = if sw_gl {
        default_ms.max(1000)
    } else {
        default_ms
    };
    std::time::Duration::from_millis(ms)
}

/// Calm 12 Hz rotating 270° minimalist arc spinner painted inside `rect`.
///
/// Returns `default_ms` on hardware-accelerated GL displays (including remote
/// Colab / cloud API hosts without a local CUDA GPU), or throttles animations
/// to at least 1000ms (1 Hz) strictly on software OpenGL rasterizers so UI
/// redraws do not burn CPU cores.
pub fn calm_animation_interval(default_ms: u64) -> std::time::Duration {
    calm_animation_interval_for(default_ms, is_software_gl())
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
            let is_cross_row = draw_crosshairs && (first_row + r).is_multiple_of(4);
            for c in 0..cols {
                let x = origin.x + (c as f32) * eff_pitch;
                if is_cross_row && (first_col + c).is_multiple_of(4) {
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
    let (fill, border_col, accent_opt, title_col, detail_col, well_fill, well_border) = match kind {
        StateKind::Empty => (
            p.field,
            p.border,
            None,
            p.text,
            p.muted,
            if p.dark { p.plinth } else { p.header },
            p.hairline,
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
                p.hairline,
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
                p.panel.lerp_to_gamma(theme::CORAL, 0.18_f32),
                p.border_for(theme::CORAL),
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
                    Stroke::new(0.85_f32, well_border),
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
                    ui.add(
                        egui::Label::new(semibold(title, theme::SUBHEADING_TEXT).color(title_col))
                            .wrap(),
                    );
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
                    // Render optional action row without appending trailing bottom space when empty.
                    let avail = ui.available_rect_before_wrap();
                    let gap = 3.0_f32;
                    let row_h = ui.spacing().interact_size.y.max(24.0_f32);
                    let action_max = Rect::from_min_size(
                        egui::pos2(avail.left(), avail.top() + gap),
                        egui::vec2(avail.width().max(0.0_f32), row_h),
                    );
                    let action_layout = if ui.layout().prefer_right_to_left() {
                        egui::Layout::right_to_left(Align::Center)
                    } else {
                        egui::Layout::left_to_right(Align::Center)
                    }
                    .with_main_wrap(true);
                    let mut action_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt("state-card-actions")
                            .max_rect(action_max)
                            .layout(action_layout),
                    );
                    add_actions(&mut action_ui);
                    let action_rect = action_ui.min_rect();
                    if action_rect.width() > 0.0_f32 && action_rect.height() > 0.0_f32 {
                        let used = Rect::from_min_max(
                            egui::pos2(avail.left(), avail.top().min(action_rect.top())),
                            egui::pos2(
                                action_rect.right().max(avail.left()),
                                action_rect.bottom().max(avail.top()),
                            ),
                        );
                        ui.advance_cursor_after_rect(used);
                    }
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
                                    resp.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::WidgetType::Button,
                                            ui.is_enabled(),
                                            if just_copied { "Copied" } else { "Copy code" },
                                        )
                                    });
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
        resp.widget_info(|| {
            if let Some(v) = live_val {
                egui::WidgetInfo::slider(ui.is_enabled(), f64::from(v), label)
            } else {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Slider,
                    ui.is_enabled(),
                    format!("{label} (unset)"),
                )
            }
        });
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
                ui.add(
                    egui::Label::new(
                        semibold(title, theme::HEADING_TEXT)
                            .extra_letter_spacing(-0.2_f32)
                            .color(p.text),
                    )
                    .truncate(),
                );
            });
        });
    });
    if let Some(sub) = subtitle.filter(|s| !s.is_empty()) {
        ui.add_space(1.0_f32);
        ui.add(
            egui::Label::new(RichText::new(sub).size(theme::SMALL_TEXT).color(p.muted)).wrap(),
        );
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
            corner_radius: theme::RADIUS_MD as u8,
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

    let win_rect = win_resp.as_ref().map(|r| r.response.rect);
    let mut dismissed = header_closed;
    if !dismissed
        && spec.dismissible
        && !popup_open_before
        && !egui::Popup::is_any_open(ctx)
        && ctx.memory(|m| m.top_modal_layer().is_none())
    {
        let scrim_clicked = spec.close_on_scrim
            && scrim_resp.clicked()
            && win_rect.is_none_or(|rect| {
                ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                    .is_none_or(|pos| !rect.contains(pos))
            });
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

#[cfg(test)]
mod tests {
    use super::*;

    struct SoftwareGlGuard(Option<bool>);

    impl SoftwareGlGuard {
        fn set(enabled: bool) -> Self {
            let prev = TEST_SOFTWARE_GL_OVERRIDE.with(|cell| cell.replace(Some(enabled)));
            Self(prev)
        }
    }

    impl Drop for SoftwareGlGuard {
        fn drop(&mut self) {
            TEST_SOFTWARE_GL_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }

    struct FramebufferPixelsGuard(Option<u64>);

    impl FramebufferPixelsGuard {
        fn set(pixels: u64) -> Self {
            let prev = TEST_FRAMEBUFFER_PIXELS_OVERRIDE.with(|cell| cell.replace(Some(pixels)));
            Self(prev)
        }
    }

    impl Drop for FramebufferPixelsGuard {
        fn drop(&mut self) {
            TEST_FRAMEBUFFER_PIXELS_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }

    struct SwGlStreamMsGuard(Option<Option<u64>>);

    impl SwGlStreamMsGuard {
        fn set(override_ms: Option<u64>) -> Self {
            let prev = TEST_SW_GL_STREAM_MS_OVERRIDE.with(|cell| cell.replace(Some(override_ms)));
            Self(prev)
        }
    }

    impl Drop for SwGlStreamMsGuard {
        fn drop(&mut self) {
            TEST_SW_GL_STREAM_MS_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }

    fn headless_input(time_s: f64) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(640.0, 480.0))),
            time: Some(time_s),
            predicted_dt: 0.0,
            ..Default::default()
        }
    }

    fn warm_up_context(ctx: &egui::Context) {
        // Drain egui's initial `outstanding = 1` frame and settle CentralPanel layout
        // so subsequent idle passes report `repaint_delay == Duration::MAX`.
        for step in 0..3 {
            let _ = ctx.run(headless_input(step as f64 * 0.5), |ctx| {
                egui::CentralPanel::default().show(ctx, |_| {});
            });
        }
    }

    fn root_repaint_delay(output: &egui::FullOutput) -> Duration {
        output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .expect("root viewport output")
            .repaint_delay
    }

    #[test]
    fn software_gl_renderer_detection() {
        for sw_renderer in [
            "llvmpipe (LLVM 15.0.7, 256 bits)",
            "LLVMPIPE",
            "softpipe",
            "Mesa Softpipe",
            "Google SwiftShader",
            "swiftshader",
            "Mesa swrast",
            "lavapipe",
            "Software Rasterizer",
            "GDI Generic",
            "Microsoft Basic Render Driver",
        ] {
            assert!(
                is_software_gl_renderer(sw_renderer),
                "expected software GL detection for `{sw_renderer}`"
            );
        }

        for hw_renderer in [
            "NVIDIA GeForce RTX 4090/PCIe/SSE2",
            "AMD Radeon RX 7900 XTX",
            "Apple M3 Max",
            "Mesa Intel(R) UHD Graphics 770 (ADL-S GT1)",
            "",
        ] {
            assert!(
                !is_software_gl_renderer(hw_renderer),
                "unexpected software GL detection for hardware renderer `{hw_renderer}`"
            );
        }

        assert!(env_forces_software_gl_value(Some("1")));
        assert!(env_forces_software_gl_value(Some("true")));
        assert!(env_forces_software_gl_value(Some(" TRUE ")));
        assert!(!env_forces_software_gl_value(Some("0")));
        assert!(!env_forces_software_gl_value(Some("false")));
        assert!(!env_forces_software_gl_value(Some("")));
        assert!(!env_forces_software_gl_value(None));
    }

    #[test]
    fn software_gl_enforces_1000ms_repaint_cadence_floor() {
        assert_eq!(
            calm_animation_interval_for(83, true),
            Duration::from_millis(1000)
        );
        assert_eq!(
            calm_animation_interval_for(83, false),
            Duration::from_millis(83)
        );

        let ctx = egui::Context::default();
        warm_up_context(&ctx);

        {
            let _guard = SoftwareGlGuard::set(true);
            assert!(is_software_gl());
            assert_eq!(calm_animation_interval(0), Duration::from_millis(1000));
            assert_eq!(calm_animation_interval(83), Duration::from_millis(1000));
            assert_eq!(calm_animation_interval(100), Duration::from_millis(1000));
            assert_eq!(calm_animation_interval(999), Duration::from_millis(1000));
            assert_eq!(calm_animation_interval(1000), Duration::from_millis(1000));
            assert_eq!(calm_animation_interval(1500), Duration::from_millis(1500));

            let out_sw = ctx.run(headless_input(2.0), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
                    calm_spinner(ui, rect, Color32::from_rgb(90, 145, 220));
                });
            });
            assert_eq!(root_repaint_delay(&out_sw), Duration::from_millis(1000));
        }

        {
            let _guard = SoftwareGlGuard::set(false);
            assert!(!is_software_gl());
            assert_eq!(calm_animation_interval(83), Duration::from_millis(83));
            assert_eq!(calm_animation_interval(100), Duration::from_millis(100));
            assert_eq!(calm_animation_interval(1500), Duration::from_millis(1500));

            let out_hw = ctx.run(headless_input(3.0), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
                    calm_spinner(ui, rect, Color32::from_rgb(90, 145, 220));
                });
            });
            assert_eq!(root_repaint_delay(&out_hw), Duration::from_millis(83));
        }
    }

    #[test]
    fn active_persona_sigil_is_steady_zero_hz_on_software_gl() {
        let ctx = egui::Context::default();
        warm_up_context(&ctx);

        let mut active_medallion = PersonaSigilSpec::seeded("Ada").into_medallion();
        active_medallion.active = true;
        active_medallion.inclinations = Some([0.65_f32; 12]);
        active_medallion.vad = Some([0.35_f32, 0.72_f32, 0.25_f32]);
        active_medallion.focus = SigilFocus::ThinkingSelf;

        let mut active_squircle = PersonaSigilSpec::seeded("Linus").addressing_peer(true, Some(0.5));
        active_squircle.active = true;

        let inactive_spec = PersonaSigilSpec::seeded("Ada").into_medallion();

        // On software GL, active sigils render a steady active ring at strictly 0 Hz (no repaint).
        {
            let _guard = SoftwareGlGuard::set(true);
            for time_s in [2.0, 3.5] {
                let out = ctx.run(headless_input(time_s), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let (r1, _) =
                            ui.allocate_exact_size(egui::vec2(48.0, 48.0), egui::Sense::hover());
                        persona_sigil(
                            ui,
                            r1,
                            "Ada",
                            Color32::from_rgb(90, 145, 220),
                            &active_medallion,
                        );
                        let (r2, _) =
                            ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::hover());
                        persona_sigil(
                            ui,
                            r2,
                            "Linus",
                            Color32::from_rgb(210, 120, 80),
                            &active_squircle,
                        );
                    });
                });
                assert_eq!(root_repaint_delay(&out), Duration::MAX);
                assert!(!ctx.has_requested_repaint());
            }
        }

        // On hardware GL, inactive sigils stay at 0 Hz while active sigils schedule 100ms animation.
        {
            let _guard = SoftwareGlGuard::set(false);
            let out_inactive = ctx.run(headless_input(4.0), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (r, _) =
                        ui.allocate_exact_size(egui::vec2(48.0, 48.0), egui::Sense::hover());
                    persona_sigil(
                        ui,
                        r,
                        "Ada",
                        Color32::from_rgb(90, 145, 220),
                        &inactive_spec,
                    );
                });
            });
            assert_eq!(root_repaint_delay(&out_inactive), Duration::MAX);
            assert!(!ctx.has_requested_repaint());

            let out_active = ctx.run(headless_input(4.5), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (r, _) =
                        ui.allocate_exact_size(egui::vec2(48.0, 48.0), egui::Sense::hover());
                    persona_sigil(
                        ui,
                        r,
                        "Ada",
                        Color32::from_rgb(90, 145, 220),
                        &active_medallion,
                    );
                });
            });
            assert_eq!(root_repaint_delay(&out_active), Duration::from_millis(100));
            assert!(ctx.has_requested_repaint());
        }
    }

    #[test]
    fn software_gl_stream_interval_pixel_tiers_and_env_override() {
        // Hardware GL always stays at 80ms (12.5 Hz) regardless of framebuffer pixel count.
        {
            let _sw = SoftwareGlGuard::set(false);
            let _env = SwGlStreamMsGuard::set(None);
            for pixels in [0, 2_073_600, 3_686_400, 9_847_656] {
                let _px = FramebufferPixelsGuard::set(pixels);
                assert_eq!(
                    software_gl_stream_interval(),
                    Duration::from_millis(80),
                    "HW GL should stay at 80ms for {pixels} px"
                );
            }
        }

        // Software GL scales stream interval by physical pixel-budget tiers.
        {
            let _sw = SoftwareGlGuard::set(true);
            let _env = SwGlStreamMsGuard::set(None);

            // < 2.5 MP (1080p and below) -> 250ms (4.0 Hz)
            for pixels in [0, 1_280 * 720, 1_920 * 1_080, 2_499_999] {
                let _px = FramebufferPixelsGuard::set(pixels);
                assert_eq!(
                    software_gl_stream_interval(),
                    Duration::from_millis(250),
                    "expected 250ms tier for {pixels} px"
                );
            }

            // 2.5 MP .. 6.0 MP (QHD / 1440p) -> 400ms (2.5 Hz)
            for pixels in [2_500_000, 2_560 * 1_440, 5_999_999] {
                let _px = FramebufferPixelsGuard::set(pixels);
                assert_eq!(
                    software_gl_stream_interval(),
                    Duration::from_millis(400),
                    "expected 400ms tier for {pixels} px"
                );
            }

            // 6.0 MP .. 8.0 MP (QHD+ / ultrawide) -> 1000ms (1.0 Hz)
            for pixels in [6_000_000, 7_999_999] {
                let _px = FramebufferPixelsGuard::set(pixels);
                assert_eq!(
                    software_gl_stream_interval(),
                    Duration::from_millis(1000),
                    "expected 1000ms tier for {pixels} px"
                );
            }

            // >= 8.0 MP (4K / HiDPI ultrawide) -> 1150ms (~0.87 Hz)
            for pixels in [8_000_000, 3_840 * 2_160, 4_212 * 2_338] {
                let _px = FramebufferPixelsGuard::set(pixels);
                assert_eq!(
                    software_gl_stream_interval(),
                    Duration::from_millis(1150),
                    "expected 1150ms tier for {pixels} px"
                );
            }

            // Env override parsing clamps into 100..=2000ms and overrides pixel tiers.
            assert_eq!(parse_sw_gl_stream_ms(Some("40")), Some(100));
            assert_eq!(parse_sw_gl_stream_ms(Some(" 420 ")), Some(420));
            assert_eq!(parse_sw_gl_stream_ms(Some("9999")), Some(2000));
            assert_eq!(parse_sw_gl_stream_ms(Some("invalid")), None);
            assert_eq!(parse_sw_gl_stream_ms(None), None);

            let _px = FramebufferPixelsGuard::set(9_847_656);
            let _custom = SwGlStreamMsGuard::set(Some(420));
            assert_eq!(software_gl_stream_interval(), Duration::from_millis(420));
        }

        // `request_data_repaint` coalesces into a delayed repaint inside the pacing window on SW GL.
        let ctx = egui::Context::default();
        warm_up_context(&ctx);
        {
            let _sw = SoftwareGlGuard::set(true);
            let _env = SwGlStreamMsGuard::set(None);
            let _px = FramebufferPixelsGuard::set(9_847_656);
            let out = ctx.run(headless_input(5.0), |ctx| {
                record_frame_metrics(ctx);
                request_data_repaint(ctx);
                egui::CentralPanel::default().show(ctx, |_| {});
            });
            assert_eq!(FRAMEBUFFER_PIXELS.load(Ordering::Relaxed), 640 * 480);
            let delay = root_repaint_delay(&out);
            assert!(
                delay > Duration::ZERO && delay <= Duration::from_millis(1150),
                "expected paced repaint delay within (0, 1150ms], got {delay:?}"
            );
        }
    }

    #[test]
    fn stream_sig_entry_ignores_observed_at_heartbeat_within_same_freshness_bucket() {
        let now_ts = 1_750_000_000i64;
        let mut streams = std::collections::BTreeMap::new();
        let mut prog = ai_personas::neural::live::Progress::default();
        prog.stream_bytes = 512;
        prog.observed_at = now_ts - 2;
        prog.live_preview = Some("Checking layout".to_owned());
        streams.insert("workcell:w1:ada".to_owned(), prog);

        {
            let _sw = SoftwareGlGuard::set(false);
            // Within the recent <=5s freshness bucket, 1s observed_at heartbeat bumps match.
            let sig_t0 = crate::desktop::neural::stream_sigs(&streams, now_ts);
            streams.get_mut("workcell:w1:ada").unwrap().observed_at = now_ts - 1;
            let sig_t1 = crate::desktop::neural::stream_sigs(&streams, now_ts);
            assert_eq!(sig_t0, sig_t1);

            streams.get_mut("workcell:w1:ada").unwrap().observed_at = now_ts;
            let sig_t2 = crate::desktop::neural::stream_sigs(&streams, now_ts);
            assert_eq!(sig_t0, sig_t2);

            // Crossing out of <=5s into 6..=30s flips `is_recent_5s`, then 1s bumps inside 6..=30s match.
            streams.get_mut("workcell:w1:ada").unwrap().observed_at = now_ts - 15;
            let sig_mid_a = crate::desktop::neural::stream_sigs(&streams, now_ts);
            assert_ne!(sig_t0, sig_mid_a);
            streams.get_mut("workcell:w1:ada").unwrap().observed_at = now_ts - 14;
            let sig_mid_b = crate::desktop::neural::stream_sigs(&streams, now_ts);
            assert_eq!(sig_mid_a, sig_mid_b);

            // Crossing past 30s flips `is_fresh_30s`, then further stale bumps stay equal.
            streams.get_mut("workcell:w1:ada").unwrap().observed_at = now_ts - 31;
            let sig_stale_a = crate::desktop::neural::stream_sigs(&streams, now_ts);
            assert_ne!(sig_mid_a, sig_stale_a);
            streams.get_mut("workcell:w1:ada").unwrap().observed_at = now_ts - 40;
            let sig_stale_b = crate::desktop::neural::stream_sigs(&streams, now_ts);
            assert_eq!(sig_stale_a, sig_stale_b);

            // Real stream byte or preview deltas still invalidate the signature immediately on HW GL.
            streams.get_mut("workcell:w1:ada").unwrap().observed_at = now_ts - 1;
            streams.get_mut("workcell:w1:ada").unwrap().stream_bytes = 513;
            let sig_bytes = crate::desktop::neural::stream_sigs(&streams, now_ts);
            assert_ne!(sig_t0, sig_bytes);
        }

        // On software GL (<4K), all streams quantize stream_bytes (64B under 1 KB, 102B >= 1 KB)
        // and hash only the last 320 chars of live text fields while keeping metadata exact.
        {
            let _sw = SoftwareGlGuard::set(true);
            let _px = FramebufferPixelsGuard::set(1_920 * 1_080);
            let tail = "x".repeat(320);
            let p = streams.get_mut("workcell:w1:ada").unwrap();
            p.observed_at = now_ts - 1;
            p.stream_bytes = 512;
            p.live_preview = Some(format!("HEAD_A_{tail}"));
            p.reply_draft = Some(ai_personas::neural::live::ReplyDraft {
                text: format!("DRAFT_HEAD_A_{tail}"),
                truncated: false,
            });
            p.live_peer_text = Some(format!("PEER_HEAD_A_{tail}"));
            let sig_a = crate::desktop::neural::stream_sigs(&streams, now_ts);

            // Sub-64B delta and head-only preview/draft/peer deltas stay coalesced.
            let p = streams.get_mut("workcell:w1:ada").unwrap();
            p.stream_bytes = 560;
            p.live_preview = Some(format!("HEAD_B_DIFFERENT_{tail}"));
            p.reply_draft = Some(ai_personas::neural::live::ReplyDraft {
                text: format!("DRAFT_HEAD_B_DIFFERENT_{tail}"),
                truncated: false,
            });
            p.live_peer_text = Some(format!("PEER_HEAD_B_DIFFERENT_{tail}"));
            let sig_b = crate::desktop::neural::stream_sigs(&streams, now_ts);
            assert_eq!(sig_a, sig_b);

            // Crossing a 64B bucket invalidates.
            streams.get_mut("workcell:w1:ada").unwrap().stream_bytes = 576;
            assert_ne!(sig_a, crate::desktop::neural::stream_sigs(&streams, now_ts));

            // >= 1024 quantizes by 102B (~0.1 KB).
            streams.get_mut("workcell:w1:ada").unwrap().stream_bytes = 2048;
            let sig_kb_a = crate::desktop::neural::stream_sigs(&streams, now_ts);
            streams.get_mut("workcell:w1:ada").unwrap().stream_bytes = 2090;
            assert_eq!(sig_kb_a, crate::desktop::neural::stream_sigs(&streams, now_ts));
            streams.get_mut("workcell:w1:ada").unwrap().stream_bytes = 2160;
            assert_ne!(sig_kb_a, crate::desktop::neural::stream_sigs(&streams, now_ts));

            // Tail preview change invalidates immediately.
            let sig_pre_tail = crate::desktop::neural::stream_sigs(&streams, now_ts);
            streams.get_mut("workcell:w1:ada").unwrap().live_preview =
                Some(format!("HEAD_B_DIFFERENT_{tail}!"));
            assert_ne!(
                sig_pre_tail,
                crate::desktop::neural::stream_sigs(&streams, now_ts)
            );
        }

        // On 4K software GL (>= 6.0 MP), direct (non-workcell) streams also quantize by 256B / 512B.
        {
            let _sw = SoftwareGlGuard::set(true);
            let _px = FramebufferPixelsGuard::set(3_840 * 2_160);
            let mut direct_streams = std::collections::BTreeMap::new();
            let mut dp = ai_personas::neural::live::Progress::default();
            dp.observed_at = now_ts - 1;
            dp.stream_bytes = 512;
            direct_streams.insert("call:ada".to_owned(), dp);
            let sig_4k_a = crate::desktop::neural::stream_sigs(&direct_streams, now_ts);

            direct_streams.get_mut("call:ada").unwrap().stream_bytes = 700;
            assert_eq!(sig_4k_a, crate::desktop::neural::stream_sigs(&direct_streams, now_ts));

            direct_streams.get_mut("call:ada").unwrap().stream_bytes = 768;
            assert_ne!(sig_4k_a, crate::desktop::neural::stream_sigs(&direct_streams, now_ts));

            direct_streams.get_mut("call:ada").unwrap().stream_bytes = 2048;
            let sig_4k_kb = crate::desktop::neural::stream_sigs(&direct_streams, now_ts);
            direct_streams.get_mut("call:ada").unwrap().stream_bytes = 2500;
            assert_eq!(sig_4k_kb, crate::desktop::neural::stream_sigs(&direct_streams, now_ts));
            direct_streams.get_mut("call:ada").unwrap().stream_bytes = 2560;
            assert_ne!(sig_4k_kb, crate::desktop::neural::stream_sigs(&direct_streams, now_ts));
        }
    }
}
