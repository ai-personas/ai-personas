//! Extensible, multi-view file format probing and rendering registry.
//!
//! Any desktop surface (File Desk, Artifacts sheet, Delivery Desk preview,
//! Focus Drawer quick-peek, File History) can probe a file once via `probe`
//! and request all applicable views from `RendererRegistry::standard()`.
//! Additional renderers can be registered in Rust via `RendererRegistry::register`
//! or supplied declaratively as sandboxed JSON renderer manifests in `plugins`.

pub(crate) mod canvas_kit;
pub(crate) mod chrome_kit;
pub mod code;
pub mod diagram;
pub mod diff;
pub mod gerber;
pub mod kicad;
pub mod notebook;
pub mod pdf;
pub mod plugins;
pub mod probe;
pub(crate) mod search_kit;
pub mod shell;
pub mod spice;
pub mod structured;
pub mod visual;

use eframe::egui::{self, Color32};
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

pub use probe::{
    probe_bytes, probe_file, probe_path, probe_stat, FileProbe, FormatPresentation,
    ProbeConfidence,
};
pub use shell::{ProvenanceBadge, ShellChrome, ViewerShell};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RendererGroup {
    Primary,
    Visual,
    Structured,
    Source,
    Binary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RenderProfile {
    #[default]
    FullDesk,
    InlineBounded { max_bytes: u64 },
}

impl RenderProfile {
    pub fn max_bytes(self) -> Option<u64> {
        match self {
            Self::FullDesk => None,
            Self::InlineBounded { max_bytes } => Some(max_bytes),
        }
    }

    pub fn hosted_chrome(&self) -> bool {
        match self {
            Self::FullDesk | Self::InlineBounded { .. } => true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RendererDescriptor {
    pub id: String,
    pub label: String,
    pub group: RendererGroup,
    pub max_bytes: Option<u64>,
    pub supports_inline: bool,
    pub description: String,
}

impl RendererDescriptor {
    pub fn builtin(
        id: &'static str,
        label: &'static str,
        group: RendererGroup,
        _base_priority: i16,
        max_bytes: Option<u64>,
        supports_inline: bool,
        description: &'static str,
    ) -> Self {
        Self {
            id: id.to_owned(),
            label: label.to_owned(),
            group,
            max_bytes,
            supports_inline,
            description: description.to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RendererOffer {
    pub id: String,
    pub label: String,
    pub group: RendererGroup,
    pub score: i16,
    pub description: String,
}

#[derive(Clone, Debug, Default)]
pub struct ViewCapabilities {
    pub searchable: bool,
    pub copyable: bool,
    pub zoomable: bool,
    pub wrappable: bool,
}

#[derive(Clone, Debug)]
pub enum ViewCommand {
    Find(String),
    Copy,
    ResetZoom,
    ToggleWrap,
}

#[derive(Clone, Debug)]
pub struct MetadataChip {
    pub label: String,
    pub tone: Option<Color32>,
}

impl MetadataChip {
    pub fn plain(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            tone: None,
        }
    }

    pub fn tinted(label: impl Into<String>, tone: Color32) -> Self {
        Self {
            label: label.into(),
            tone: Some(tone),
        }
    }
}

#[derive(Clone, Debug)]
pub enum ShellAction {
    OpenMember { name: String },
    SwitchRenderer(String),
    CopyText(String),
    Toast(String),
}

#[derive(Clone, Debug)]
pub struct RenderInput {
    pub path: Option<PathBuf>,
    pub display_name: String,
    pub probe: FileProbe,
    pub bytes: Option<Arc<[u8]>>,
    pub allow_adjacent_resources: bool,
}

impl RenderInput {
    pub fn from_bytes(
        display_name: impl Into<String>,
        bytes: Vec<u8>,
        declared_mime: Option<&str>,
    ) -> Self {
        let display_name = display_name.into();
        let probe = probe_bytes(&display_name, &bytes, declared_mime);
        Self {
            path: None,
            display_name,
            probe,
            bytes: Some(Arc::from(bytes)),
            allow_adjacent_resources: false,
        }
    }

    pub fn read_bytes_capped(&self, max_bytes: u64) -> Result<(Vec<u8>, bool), String> {
        if let Some(buf) = &self.bytes {
            let cap = (max_bytes as usize).min(buf.len());
            let truncated = buf.len() > cap;
            return Ok((buf[..cap].to_vec(), truncated));
        }
        let Some(path) = &self.path else {
            return Err("No file path or byte buffer available.".into());
        };
        let mut file = File::open(path).map_err(|e| format!("Could not open file: {e}"))?;
        let limit = max_bytes.saturating_add(1);
        let hint = file
            .metadata()
            .ok()
            .map(|m| m.len().min(limit).min(64 * 1024 * 1024) as usize)
            .unwrap_or(0);
        let mut out = Vec::with_capacity(hint);
        file.by_ref()
            .take(limit)
            .read_to_end(&mut out)
            .map_err(|e| format!("Could not read file: {e}"))?;
        let truncated = (out.len() as u64) > max_bytes;
        if truncated {
            out.truncate(max_bytes as usize);
        }
        Ok((out, truncated))
    }

    pub fn read_text_capped(&self, max_bytes: u64) -> Result<(String, bool), String> {
        if let Some(buf) = &self.bytes {
            let cap = (max_bytes as usize).min(buf.len());
            let truncated = buf.len() > cap;
            let decoded = decode_text_bytes_inner(&buf[..cap], truncated)
                .ok_or_else(|| "File bytes are not valid UTF-8 or UTF-16 text.".to_owned())?;
            return Ok((decoded, truncated));
        }
        let (raw, truncated) = self.read_bytes_capped(max_bytes)?;
        let decoded = decode_text_vec_inner(raw, truncated)
            .ok_or_else(|| "File bytes are not valid UTF-8 or UTF-16 text.".to_owned())?;
        Ok((decoded, truncated))
    }
}

fn looks_like_text_bytes(sample: &[u8]) -> bool {
    if sample.contains(&0) {
        return false;
    }
    let ctrl = sample
        .iter()
        .filter(|&&b| matches!(b, 1..=7 | 14..=26 | 28..=31 | 127))
        .count();
    ctrl == 0 || (sample.len() >= 50 && ctrl * 50 < sample.len())
}

fn decode_latin1_fallback(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let ch = match b {
            0x80 => '\u{20AC}',
            0x82 => '\u{201A}',
            0x83 => '\u{0192}',
            0x84 => '\u{201E}',
            0x85 => '\u{2026}',
            0x86 => '\u{2020}',
            0x87 => '\u{2021}',
            0x88 => '\u{02C6}',
            0x89 => '\u{2030}',
            0x8A => '\u{0160}',
            0x8B => '\u{2039}',
            0x8C => '\u{0152}',
            0x8E => '\u{017D}',
            0x91 => '\u{2018}',
            0x92 => '\u{2019}',
            0x93 => '\u{201C}',
            0x94 => '\u{201D}',
            0x95 => '\u{2022}',
            0x96 => '\u{2013}',
            0x97 => '\u{2014}',
            0x98 => '\u{02DC}',
            0x99 => '\u{2122}',
            0x9A => '\u{0161}',
            0x9B => '\u{203A}',
            0x9C => '\u{0153}',
            0x9E => '\u{017E}',
            0x9F => '\u{0178}',
            _ => char::from(b),
        };
        out.push(ch);
    }
    out
}

fn decode_text_vec_inner(raw: Vec<u8>, truncated: bool) -> Option<String> {
    if raw.starts_with(&[0xff, 0xfe])
        || raw.starts_with(&[0xfe, 0xff])
        || raw.starts_with(&[0xef, 0xbb, 0xbf])
    {
        return decode_text_bytes_inner(&raw, truncated);
    }
    let sample = &raw[..raw.len().min(4096)];
    if !looks_like_text_bytes(sample) {
        return None;
    }
    match String::from_utf8(raw) {
        Ok(s) => Some(s),
        Err(e) => {
            let err = e.utf8_error();
            let valid = err.valid_up_to();
            let bytes = e.as_bytes();
            if err.error_len().is_none()
                && (truncated || bytes[..valid].iter().any(|&b| b >= 0x80))
            {
                let mut raw = e.into_bytes();
                raw.truncate(valid);
                return String::from_utf8(raw).ok();
            }
            Some(decode_latin1_fallback(bytes))
        }
    }
}

pub fn decode_text_bytes(bytes: &[u8]) -> Option<String> {
    decode_text_bytes_inner(bytes, false)
}

fn decode_text_bytes_inner(bytes: &[u8], truncated: bool) -> Option<String> {
    if let Some((rest, le)) = bytes
        .strip_prefix(&[0xff, 0xfe])
        .map(|s| (s, true))
        .or_else(|| bytes.strip_prefix(&[0xfe, 0xff]).map(|s| (s, false)))
    {
        let even = rest.len() - (rest.len() % 2);
        let mut units: Vec<u16> = rest[..even]
            .chunks_exact(2)
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        if truncated && units.last().is_some_and(|&u| (0xD800..=0xDBFF).contains(&u)) {
            units.pop();
        }
        return Some(String::from_utf16_lossy(&units));
    }
    let (body, has_utf8_bom) = match bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        Some(rest) => (rest, true),
        None => (bytes, false),
    };
    let sample = &body[..body.len().min(4096)];
    if !looks_like_text_bytes(sample) {
        return None;
    }
    match std::str::from_utf8(body) {
        Ok(s) => Some(s.to_owned()),
        Err(err) => {
            let valid = err.valid_up_to();
            if err.error_len().is_none()
                && (truncated || has_utf8_bom || body[..valid].iter().any(|&b| b >= 0x80))
            {
                return std::str::from_utf8(&body[..valid]).ok().map(str::to_owned);
            }
            if has_utf8_bom {
                return Some(String::from_utf8_lossy(body).into_owned());
            }
            Some(decode_latin1_fallback(body))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionMarkerTone {
    Added,
    Modified,
}

pub trait RenderedView: Send {
    fn renderer_id(&self) -> &str;
    fn label(&self) -> &str;
    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities::default()
    }
    /// Returns `true` when this view draws its own floating canvas HUD capsule so the
    /// hosting shell can avoid duplicating zoom controls or colliding with the HUD.
    fn has_own_hud(&self) -> bool {
        false
    }
    fn on_command(&mut self, _cmd: ViewCommand, _ctx: &egui::Context) {}
    fn find_next(&mut self) {}
    fn find_prev(&mut self) {}
    fn find_status(&self) -> Option<(usize, usize)> {
        None
    }
    fn find_matches_capped(&self) -> bool {
        false
    }
    /// Returns a concise notice when this view omits, truncates, downscales, or
    /// partially parses content so hosting shells can display an always-visible
    /// amber honesty banner.
    fn truncation_notice(&self) -> Option<String> {
        None
    }
    fn set_hosted_chrome(&mut self, _hosted: bool) {}
    fn set_section_markers(&mut self, _markers: &[(usize, SectionMarkerTone)]) {}
    fn scroll_to_section(&mut self, _ordinal: usize) {}
    fn metadata_chips(&self) -> Vec<MetadataChip> {
        Vec::new()
    }
    fn ui(&mut self, ui: &mut egui::Ui, actions: &mut Vec<ShellAction>);
}

pub trait FileRenderer: Send + Sync {
    fn descriptor(&self) -> &RendererDescriptor;
    fn score(&self, probe: &FileProbe, profile: RenderProfile) -> Option<i16>;
    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String>;
    /// Returns `true` for renderers that spawn external subprocesses (plugins,
    /// `ffmpeg`, etc.) and therefore must never block the UI thread synchronously.
    fn runs_external_process(&self) -> bool {
        false
    }
}

pub struct RenderOutcome {
    pub view: Box<dyn RenderedView>,
    pub offers: Vec<RendererOffer>,
    pub active_id: String,
    pub fallback_note: Option<String>,
}

pub struct RendererRegistry {
    renderers: Vec<Arc<dyn FileRenderer>>,
}

impl RendererRegistry {
    pub fn empty() -> Self {
        Self {
            renderers: Vec::new(),
        }
    }

    pub fn register(&mut self, renderer: Arc<dyn FileRenderer>) {
        let id = renderer.descriptor().id.clone();
        if let Some(slot) = self.renderers.iter_mut().find(|r| r.descriptor().id == id) {
            *slot = renderer;
        } else {
            self.renderers.push(renderer);
        }
    }

    pub fn descriptors(&self) -> Vec<RendererDescriptor> {
        self.renderers.iter().map(|r| r.descriptor().clone()).collect()
    }

    pub fn standard() -> Arc<Self> {
        static STANDARD: OnceLock<Arc<RendererRegistry>> = OnceLock::new();
        STANDARD
            .get_or_init(|| {
                let mut reg = Self::empty();
                code::register(&mut reg);
                diff::register(&mut reg);
                structured::register(&mut reg);
                notebook::register(&mut reg);
                reg.register(Arc::new(pdf::PdfDocRenderer));
                diagram::register(&mut reg);
                visual::register(&mut reg);
                gerber::register(&mut reg);
                kicad::register(&mut reg);
                spice::register(&mut reg);
                crate::desktop::artifacts::register_native_viewers(&mut reg);
                plugins::register_discovered(&mut reg);
                Arc::new(reg)
            })
            .clone()
    }

    pub fn match_all(&self, probe: &FileProbe, profile: RenderProfile) -> Vec<RendererOffer> {
        let mut offers = Vec::with_capacity(4);
        let profile_cap = profile.max_bytes();
        for renderer in &self.renderers {
            let desc = renderer.descriptor();
            if matches!(profile, RenderProfile::InlineBounded { .. }) && !desc.supports_inline {
                continue;
            }
            let effective_cap = match (desc.max_bytes, profile_cap) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            if let Some(limit) = effective_cap {
                if probe.size > limit && desc.group != RendererGroup::Binary {
                    continue;
                }
            }
            if let Some(score) = renderer.score(probe, profile) {
                offers.push(RendererOffer {
                    id: desc.id.clone(),
                    label: desc.label.clone(),
                    group: desc.group,
                    score,
                    description: desc.description.clone(),
                });
            }
        }
        offers.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
        offers
    }

    pub fn is_external_renderer(&self, id: &str) -> bool {
        self.renderers
            .iter()
            .find(|r| r.descriptor().id == id)
            .is_some_and(|r| r.runs_external_process())
    }

    pub(crate) fn render_by_id(
        &self,
        id: &str,
        input: &RenderInput,
    ) -> Result<Box<dyn RenderedView>, String> {
        let renderer = self
            .renderers
            .iter()
            .find(|r| r.descriptor().id == id)
            .ok_or_else(|| format!("Renderer `{id}` is not registered."))?;
        renderer.render(input)
    }

    pub(crate) fn render_by_id_hosted(
        &self,
        id: &str,
        input: &RenderInput,
        hosted: bool,
    ) -> Result<Box<dyn RenderedView>, String> {
        let mut view = self.render_by_id(id, input)?;
        view.set_hosted_chrome(hosted);
        Ok(view)
    }

    pub fn render_with_fallback(
        &self,
        input: &RenderInput,
        preferred_id: Option<&str>,
        profile: RenderProfile,
    ) -> Result<RenderOutcome, String> {
        let offers = self.match_all(&input.probe, profile);
        let mut order: Vec<usize> = Vec::with_capacity(offers.len());
        if let Some(pref) = preferred_id {
            if let Some(idx) = offers.iter().position(|o| o.id == pref) {
                order.push(idx);
            }
        }
        for idx in 0..offers.len() {
            if !order.contains(&idx) {
                order.push(idx);
            }
        }
        let mut errors: Vec<String> = Vec::new();
        for idx in order {
            let id = offers[idx].id.as_str();
            if let Some(renderer) = self.renderers.iter().find(|r| r.descriptor().id == id) {
                match renderer.render(input) {
                    Ok(mut view) => {
                        view.set_hosted_chrome(profile.hosted_chrome());
                        let fallback_note = if errors.is_empty() {
                            None
                        } else {
                            Some(errors.join(" · "))
                        };
                        let active_id = offers[idx].id.clone();
                        return Ok(RenderOutcome {
                            active_id,
                            view,
                            offers,
                            fallback_note,
                        });
                    }
                    Err(err) => {
                        errors.push(format!("{}: {err}", renderer.descriptor().label));
                    }
                }
            }
        }
        Err(if errors.is_empty() {
            format!("No registered renderer matches `{}`.", input.probe.format_id)
        } else {
            errors.join(" · ")
        })
    }
}
