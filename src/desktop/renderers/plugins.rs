//! Declarative sandboxed external renderer plugins and built-in host tool adapters.
//!
//! User plugin manifests are discovered from `$PERSONAS_RENDERERS_DIR`,
//! `$XDG_CONFIG_HOME/personas-studio/renderers`, and
//! `<home>/.config/personas-studio/renderers`. Workspace plugins from
//! `$PERSONAS_WORKSPACE_RENDERERS_DIR` or explicit `<workspace_root>/.personas/renderers`
//! are never auto-executed without explicit user trust (keyed by canonical path +
//! manifest SHA-256). Each plugin executes inside an isolated temporary directory
//! with a clean cross-platform environment, Linux seccomp-BPF arch verification +
//! network denial, its own process group, `O_NOFOLLOW` output reads, and a hard
//! timeout/cancel kill.

use super::{
    decode_text_bytes,
    visual::{self, ImageBackdrop, ImageCanvasState},
    FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
    RendererDescriptor, RendererGroup, RendererRegistry, SectionMarkerTone, ShellAction,
    ViewCapabilities, ViewCommand,
};
use crate::desktop::{data_view, design, document, html_view, page_view, theme};
use eframe::egui::{self, Color32, Pos2, Rect, RichText, Stroke};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Cursor, Read};
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, OnceLock, RwLock,
};
use std::time::{Duration, Instant, SystemTime};

const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
const MAX_DEFAULT_PLUGIN_PRIORITY: i16 = 70;
const MAX_RASTER_DIM: u32 = 16_384;
const MAX_RASTER_ALLOC_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_PLUGIN_MAX_INPUT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_VIDEO_INPUT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_VIDEO_STAGED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PLUGIN_OUTPUT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PLUGIN_DIAGNOSTIC_BYTES: usize = 16 * 1024;
const MAX_RASTER_PIXELS: u64 = 64 * 1024 * 1024;
const FFMPEG_SHEET_CACHE_CAP: usize = 6;
const FFMPEG_MEM_HASH_CAP: usize = 16 * 1024 * 1024;
const MEDIA_PROBE_CACHE_CAP: usize = 128;
const PATH_CACHE_MAX_ENTRIES: usize = 128;
pub(crate) const MAX_DECODED_PCM_FRAMES: u64 = 64 * 1024 * 1024;

static NEXT_VIDEO_TEX_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_PLUGIN_TEX_ID: AtomicU64 = AtomicU64::new(1);

/// Non-secret library/runtime/data path environment variables allowed to pass
/// through into sandboxed plugins when requested via `env_passthrough`.
const ALLOWED_ENV_PASSTHROUGH: &[&str] = &[
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "PYTHONPATH",
    "PYTHONHOME",
    "NODE_PATH",
    "RUBYLIB",
    "PERL5LIB",
    "LUA_PATH",
    "LUA_CPATH",
    "CLASSPATH",
    "PKG_CONFIG_PATH",
    "XDG_DATA_DIRS",
    "XDG_CONFIG_DIRS",
    "FONTCONFIG_PATH",
    "FONTCONFIG_FILE",
    "GI_TYPELIB_PATH",
    "GSETTINGS_SCHEMA_DIR",
    "GTK_PATH",
    "GTK_THEME",
    "QT_PLUGIN_PATH",
    "QT_QPA_PLATFORM",
    "QT_QPA_PLATFORM_PLUGIN_PATH",
    "QML2_IMPORT_PATH",
    "GS_LIB",
    "MAGICK_HOME",
    "MAGICK_CONFIGURE_PATH",
    "TEXMFHOME",
    "TEXINPUTS",
    "BIBINPUTS",
    "BSTINPUTS",
    "KICAD_SYMBOL_DIR",
    "KICAD_FOOTPRINT_DIR",
    "KICAD6_SYMBOL_DIR",
    "KICAD7_SYMBOL_DIR",
    "KICAD8_SYMBOL_DIR",
    "KICAD9_SYMBOL_DIR",
    "OPENSCADPATH",
    "FREECAD_USER_HOME",
    "BLENDER_SYSTEM_SCRIPTS",
    "BLENDER_USER_SCRIPTS",
    "NO_COLOR",
    "TZ",
];

fn is_allowed_env_passthrough(name: &str) -> bool {
    ALLOWED_ENV_PASSTHROUGH.contains(&name)
}

thread_local! {
    static PLUGIN_DELEGATE_DEPTH: Cell<u32> = const { Cell::new(0) };
    static ACTIVE_PLUGIN_CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

pub(crate) fn with_active_cancel<T>(cancel: Arc<AtomicBool>, f: impl FnOnce() -> T) -> T {
    struct CancelGuard(Option<Arc<AtomicBool>>);
    impl Drop for CancelGuard {
        fn drop(&mut self) {
            ACTIVE_PLUGIN_CANCEL.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }
    let prev = ACTIVE_PLUGIN_CANCEL.with(|slot| slot.borrow_mut().replace(cancel));
    let _guard = CancelGuard(prev);
    f()
}

pub(crate) fn is_active_plugin_cancelled() -> bool {
    ACTIVE_PLUGIN_CANCEL.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    })
}

fn active_plugin_cancel_flag() -> Option<Arc<AtomicBool>> {
    ACTIVE_PLUGIN_CANCEL.with(|slot| slot.borrow().clone())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaStreamKind {
    VideoAndAudio,
    VideoOnly,
    AudioOnly,
    Neither,
}

/// Real audio metadata extracted via `ffprobe` for compressed audio formats and
/// audio-only video containers (`.mp4`, `.mov`, `.webm`, `.mkv`).
#[derive(Clone, Debug, Default)]
pub(crate) struct AudioSourceMeta {
    pub format_tag: String,
    pub codec_label: String,
    pub bitrate_bps: Option<u64>,
    pub source_sample_rate: Option<u32>,
    pub source_channels: Option<u16>,
    pub is_audio_only_video_container: bool,
}

/// Unified stream + container probe result from `ffprobe -of json`.
#[derive(Clone, Debug, Default)]
pub(crate) struct MediaProbeInfo {
    pub has_video: bool,
    pub has_audio: bool,
    pub duration_secs: Option<f64>,
    pub video_dimensions: Option<(u32, u32)>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub audio_sample_rate: Option<u32>,
    pub audio_channels: Option<u16>,
    pub audio_bitrate_bps: Option<u64>,
    pub format_bitrate_bps: Option<u64>,
}

impl MediaProbeInfo {
    pub(crate) fn stream_kind(&self) -> MediaStreamKind {
        match (self.has_video, self.has_audio) {
            (true, true) => MediaStreamKind::VideoAndAudio,
            (true, false) => MediaStreamKind::VideoOnly,
            (false, true) => MediaStreamKind::AudioOnly,
            (false, false) => MediaStreamKind::Neither,
        }
    }

    pub(crate) fn effective_audio_bitrate(&self) -> Option<u64> {
        self.audio_bitrate_bps
            .or_else(|| (!self.has_video).then_some(self.format_bitrate_bps).flatten())
    }

    pub(crate) fn audio_source_meta(
        &self,
        format_tag: &str,
        is_video_container: bool,
    ) -> AudioSourceMeta {
        let tag = format_tag.trim().to_ascii_uppercase();
        let codec_label = self
            .audio_codec
            .as_deref()
            .map(format_audio_codec_label)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| tag.clone());
        AudioSourceMeta {
            format_tag: if tag.is_empty() {
                "AUDIO".to_owned()
            } else {
                tag
            },
            codec_label,
            bitrate_bps: self.effective_audio_bitrate(),
            source_sample_rate: self.audio_sample_rate,
            source_channels: self.audio_channels,
            is_audio_only_video_container: is_video_container && !self.has_video && self.has_audio,
        }
    }

    fn video_meta(&self) -> VideoProbeMeta {
        VideoProbeMeta {
            duration_secs: self.duration_secs,
            dimensions: self.video_dimensions,
            codec: self.video_codec.clone(),
        }
    }
}

pub(crate) fn format_audio_codec_label(codec_name: &str) -> String {
    let lower = codec_name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "" => String::new(),
        "mp3" => "MP3".to_owned(),
        "aac" => "AAC".to_owned(),
        "opus" => "Opus".to_owned(),
        "vorbis" => "Vorbis".to_owned(),
        "flac" => "FLAC".to_owned(),
        "alac" => "ALAC".to_owned(),
        "ac3" => "AC-3".to_owned(),
        "eac3" => "E-AC-3".to_owned(),
        "wmav1" | "wmav2" | "wmapro" | "wmalossless" => "WMA".to_owned(),
        "pcm_s16le" | "pcm_s16be" => "16-bit PCM".to_owned(),
        "pcm_s24le" | "pcm_s24be" => "24-bit PCM".to_owned(),
        "pcm_s32le" | "pcm_s32be" => "32-bit PCM".to_owned(),
        "pcm_f32le" | "pcm_f32be" => "32-bit Float".to_owned(),
        "pcm_f64le" | "pcm_f64be" => "64-bit Float".to_owned(),
        "pcm_u8" | "pcm_s8" => "8-bit PCM".to_owned(),
        "mp2" => "MP2".to_owned(),
        "amr_nb" | "amr_wb" => "AMR".to_owned(),
        "dts" => "DTS".to_owned(),
        other => other.to_ascii_uppercase(),
    }
}

fn json_parse_u64(val: &serde_json::Value) -> Option<u64> {
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn json_parse_f64(val: &serde_json::Value) -> Option<f64> {
    val.as_f64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|d| d.is_finite() && *d > 0.0)
}

/// Parse `ffprobe -v error -show_entries stream=...:stream_disposition=attached_pic:format=... -of json`.
pub(crate) fn parse_ffprobe_json(json_bytes: &[u8]) -> Option<MediaProbeInfo> {
    let root: serde_json::Value = serde_json::from_slice(json_bytes).ok()?;
    let mut info = MediaProbeInfo::default();

    if let Some(format) = root.get("format") {
        info.duration_secs = format.get("duration").and_then(json_parse_f64);
        info.format_bitrate_bps = format
            .get("bit_rate")
            .and_then(json_parse_u64)
            .filter(|&b| b > 0);
    }

    let mut fallback_video_dur: Option<f64> = None;
    let mut fallback_audio_dur: Option<f64> = None;

    if let Some(streams) = root.get("streams").and_then(serde_json::Value::as_array) {
        for stream in streams {
            let codec_type = stream
                .get("codec_type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let attached_pic = stream
                .get("disposition")
                .and_then(|d| d.get("attached_pic"))
                .and_then(json_parse_u64)
                .is_some_and(|v| v != 0);
            match codec_type {
                "video" if !attached_pic => {
                    if !info.has_video {
                        info.has_video = true;
                        info.video_codec = stream
                            .get("codec_name")
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let w = stream
                            .get("width")
                            .and_then(json_parse_u64)
                            .and_then(|v| u32::try_from(v).ok())
                            .filter(|&n| n > 0);
                        let h = stream
                            .get("height")
                            .and_then(json_parse_u64)
                            .and_then(|v| u32::try_from(v).ok())
                            .filter(|&n| n > 0);
                        if let (Some(w), Some(h)) = (w, h) {
                            info.video_dimensions = Some((w, h));
                        }
                        fallback_video_dur = stream.get("duration").and_then(json_parse_f64);
                    }
                }
                "audio" => {
                    if !info.has_audio {
                        info.has_audio = true;
                        info.audio_codec = stream
                            .get("codec_name")
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        info.audio_sample_rate = stream
                            .get("sample_rate")
                            .and_then(json_parse_u64)
                            .and_then(|v| u32::try_from(v).ok())
                            .filter(|&sr| sr > 0);
                        info.audio_channels = stream
                            .get("channels")
                            .and_then(json_parse_u64)
                            .and_then(|v| u16::try_from(v).ok())
                            .filter(|&ch| ch > 0);
                        info.audio_bitrate_bps = stream
                            .get("bit_rate")
                            .and_then(json_parse_u64)
                            .filter(|&b| b > 0);
                        fallback_audio_dur = stream.get("duration").and_then(json_parse_f64);
                    }
                }
                _ => {}
            }
        }
    }

    if info.duration_secs.is_none() {
        info.duration_secs = fallback_video_dur.or(fallback_audio_dur);
    }

    Some(info)
}

/// Choose bounded PCM decode parameters `(sample_rate, channels, estimated_frames)`
/// preserving full native bandwidth (up to 48 kHz) for tracks up to ~20 minutes and
/// gracefully stepping down sample rate for multi-hour recordings so decoding stays fast
/// with O(1) memory.
pub(crate) fn choose_audio_decode_params(info: &MediaProbeInfo) -> (u32, u16, u64) {
    let decode_channels = info.audio_channels.unwrap_or(2).clamp(1, 4);
    let base_rate = info.audio_sample_rate.unwrap_or(44_100).clamp(8_000, 48_000);
    let Some(dur) = info.duration_secs.filter(|d| d.is_finite() && *d > 0.0) else {
        return (base_rate, decode_channels, 0);
    };
    const TARGET_MAX_FRAMES: f64 = 58_000_000.0;
    let decode_rate = if dur * f64::from(base_rate) <= TARGET_MAX_FRAMES {
        base_rate
    } else {
        let needed = (TARGET_MAX_FRAMES / dur).floor() as u32;
        if needed >= 24_000 {
            24_000.min(base_rate)
        } else if needed >= 22_050 {
            22_050.min(base_rate)
        } else if needed >= 16_000 {
            16_000.min(base_rate)
        } else if needed >= 11_025 {
            11_025.min(base_rate)
        } else {
            8_000.min(base_rate)
        }
    };
    let estimated_frames = (dur * f64::from(decode_rate))
        .round()
        .clamp(0.0, MAX_DECODED_PCM_FRAMES as f64) as u64;
    (decode_rate, decode_channels, estimated_frames)
}

pub(crate) struct CappedPcmReader<R> {
    inner: R,
    remaining: u64,
    capped: Arc<AtomicBool>,
}

impl<R> CappedPcmReader<R> {
    pub(crate) fn new(inner: R, max_bytes: u64) -> Self {
        Self {
            inner,
            remaining: max_bytes,
            capped: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn capped_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.capped)
    }

    pub(crate) fn was_capped(&self) -> bool {
        self.capped.load(Ordering::Acquire)
    }
}

impl<R: Read> Read for CappedPcmReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            if !self.capped.load(Ordering::Acquire) {
                let mut probe = [0u8; 1];
                loop {
                    match self.inner.read(&mut probe) {
                        Ok(0) => break,
                        Ok(_) => {
                            self.capped.store(true, Ordering::Release);
                            break;
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            self.capped.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
            }
            return Ok(0);
        }
        let max_take = (buf.len() as u64).min(self.remaining) as usize;
        let n = self.inner.read(&mut buf[..max_take])?;
        self.remaining = self.remaining.saturating_sub(n as u64);
        Ok(n)
    }
}

fn media_probe_cache_key(filename: &str, size: u64) -> Option<(String, u64)> {
    if size == 0 {
        return None;
    }
    let base = filename
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(filename);
    if base.is_empty() {
        return None;
    }
    Some((base.to_ascii_lowercase(), size))
}

fn media_probe_cache() -> &'static Mutex<VecDeque<((String, u64), MediaProbeInfo)>> {
    static CACHE: OnceLock<Mutex<VecDeque<((String, u64), MediaProbeInfo)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(MEDIA_PROBE_CACHE_CAP)))
}

pub(crate) fn record_media_probe_info(filename: &str, size: u64, info: MediaProbeInfo) {
    let Some(key) = media_probe_cache_key(filename, size) else {
        return;
    };
    let mut guard = media_probe_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(idx) = guard.iter().position(|(k, _)| k == &key) {
        guard.remove(idx);
    } else if guard.len() >= MEDIA_PROBE_CACHE_CAP {
        guard.pop_front();
    }
    guard.push_back((key, info));
}

pub(crate) fn cached_media_probe_info(filename: &str, size: u64) -> Option<MediaProbeInfo> {
    let key = media_probe_cache_key(filename, size)?;
    let guard = media_probe_cache().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .iter()
        .rev()
        .find(|(k, _)| k == &key)
        .map(|(_, info)| info.clone())
}

pub(crate) type WaveFromPcmReaderFn = fn(
    reader: &mut dyn Read,
    decode_rate: u32,
    decode_channels: u16,
    estimated_frames: u64,
    meta: AudioSourceMeta,
    renderer_id: &'static str,
    renderer_label: &'static str,
    is_cancelled: &dyn Fn() -> bool,
    was_capped: &dyn Fn() -> bool,
) -> Result<Box<dyn RenderedView>, String>;

static PCM_WAVE_VIEW_BUILDER: OnceLock<WaveFromPcmReaderFn> = OnceLock::new();

pub(crate) fn register_pcm_wave_view_builder(builder: WaveFromPcmReaderFn) {
    let _ = PCM_WAVE_VIEW_BUILDER.set(builder);
}

fn plugin_image_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_RASTER_DIM);
    limits.max_image_height = Some(MAX_RASTER_DIM);
    limits.max_alloc = Some(MAX_RASTER_ALLOC_BYTES);
    limits
}

struct DelegateDepthGuard;

impl DelegateDepthGuard {
    fn enter() -> Self {
        PLUGIN_DELEGATE_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        Self
    }
}

impl Drop for DelegateDepthGuard {
    fn drop(&mut self) {
        PLUGIN_DELEGATE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

fn default_priority() -> i16 {
    60
}

fn default_timeout_secs() -> u64 {
    15
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginOutputKind {
    #[serde(alias = "Text", alias = "TEXT")]
    Text,
    #[serde(alias = "Markdown", alias = "MARKDOWN", alias = "md")]
    Markdown,
    #[serde(alias = "Html", alias = "HTML", alias = "htm")]
    Html,
    #[serde(alias = "Json", alias = "JSON")]
    Json,
    #[serde(alias = "Svg", alias = "SVG")]
    Svg,
    #[serde(alias = "Png", alias = "PNG")]
    Png,
}

impl PluginOutputKind {
    fn output_filename(self) -> &'static str {
        match self {
            Self::Text => "output.txt",
            Self::Markdown => "output.md",
            Self::Html => "output.html",
            Self::Json => "output.json",
            Self::Svg => "output.svg",
            Self::Png => "output.png",
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Text => "text/plain",
            Self::Markdown => "text/markdown",
            Self::Html => "text/html",
            Self::Json => "application/json",
            Self::Svg => "image/svg+xml",
            Self::Png => "image/png",
        }
    }

    fn renderer_group(self) -> RendererGroup {
        match self {
            Self::Text => RendererGroup::Source,
            Self::Markdown | Self::Html => RendererGroup::Primary,
            Self::Json => RendererGroup::Structured,
            Self::Svg | Self::Png => RendererGroup::Visual,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Markdown => "Markdown",
            Self::Html => "HTML",
            Self::Json => "JSON",
            Self::Svg => "SVG",
            Self::Png => "PNG",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ExternalPluginManifest {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub format_ids: Vec<String>,
    #[serde(default)]
    pub mime_prefixes: Vec<String>,
    #[serde(default = "default_priority")]
    pub priority: i16,
    pub command: Vec<String>,
    pub output_kind: PluginOutputKind,
    #[serde(default)]
    pub output_mime: Option<String>,
    #[serde(default)]
    pub requires_tool: Option<String>,
    #[serde(default)]
    pub env_passthrough: Vec<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub supports_inline: bool,
}

impl ExternalPluginManifest {
    pub fn validate(&self) -> Result<(), String> {
        let id = self.id.trim();
        if id.is_empty() {
            return Err("manifest `id` must be non-empty".into());
        }
        if id.starts_with("builtin.") {
            return Err(format!("manifest `id` `{id}` cannot use reserved `builtin.` prefix"));
        }
        if self.label.trim().is_empty() {
            return Err("manifest `label` must be non-empty".into());
        }
        if self.command.is_empty() || self.command[0].trim().is_empty() {
            return Err("manifest `command` must specify an executable".into());
        }
        if self.command.iter().any(|arg| arg.contains('\0')) {
            return Err("manifest `command` contains NUL byte".into());
        }
        if self
            .requires_tool
            .as_deref()
            .is_some_and(|tool| tool.contains('\0'))
        {
            return Err("manifest `requires_tool` contains NUL byte".into());
        }
        if self.env_passthrough.iter().any(|var| var.contains('\0')) {
            return Err("manifest `env_passthrough` contains NUL byte".into());
        }
        if self
            .output_mime
            .as_deref()
            .is_some_and(|mime| mime.contains('\0'))
        {
            return Err("manifest `output_mime` contains NUL byte".into());
        }
        if self.extensions.is_empty()
            && self.format_ids.is_empty()
            && self.mime_prefixes.is_empty()
        {
            return Err(
                "manifest must specify at least one of `extensions`, `format_ids`, or `mime_prefixes`"
                    .into(),
            );
        }
        Ok(())
    }
}

fn trust_allowlist_file_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(xdg)
                .join("personas-studio")
                .join("trusted_workspace_renderers.json"),
        );
    }
    ai_personas::platform::home_dir().map(|home| {
        home.join(".config")
            .join("personas-studio")
            .join("trusted_workspace_renderers.json")
    })
}

fn load_trust_allowlist_from_disk() -> BTreeMap<PathBuf, String> {
    let Some(path) = trust_allowlist_file_path() else {
        return BTreeMap::new();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return BTreeMap::new();
    };
    let Ok(raw) = serde_json::from_slice::<BTreeMap<String, String>>(&bytes) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (k, v) in raw {
        let digest = v.trim().to_ascii_lowercase();
        if digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            out.insert(PathBuf::from(k), digest);
        }
    }
    out
}

fn workspace_plugin_trust_store() -> &'static RwLock<BTreeMap<PathBuf, String>> {
    static TRUSTED: OnceLock<RwLock<BTreeMap<PathBuf, String>>> = OnceLock::new();
    TRUSTED.get_or_init(|| RwLock::new(load_trust_allowlist_from_disk()))
}

/// Returns `true` iff `(canonical_path, sha256)` is explicitly present in the
/// user's trusted workspace renderer allowlist.
pub fn is_workspace_plugin_trusted(canonical_path: &Path, sha256: &str) -> bool {
    let key = ai_personas::platform::canonicalize(canonical_path)
        .unwrap_or_else(|_| canonical_path.to_path_buf());
    let guard = workspace_plugin_trust_store()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .get(&key)
        .is_some_and(|expected| expected.eq_ignore_ascii_case(sha256))
}

/// Register optional host-tool adapters (`ffmpeg` interactive audio waveform/FFT
/// analyzer and `ffmpeg` video contact sheets, resolved lazily on first media probe)
/// and all trusted discovered external plugins (whose `requires_tool` probes are
/// deferred until a matching file is scored so startup never blocks on `PATH` scans).
///
/// The universal `"builtin.hex"` renderer is registered by
/// `RendererRegistry::standard()` via `artifacts::register_native_viewers()`.
pub fn register_discovered(reg: &mut RendererRegistry) {
    reg.register(Arc::new(FfmpegAudioWaveRenderer::lazy()));
    reg.register(Arc::new(FfmpegVideoContactSheetRenderer::lazy()));
    for manifest in discover_manifests() {
        reg.register(Arc::new(ExternalPluginRenderer::new(manifest)));
    }
}

fn discover_plugin_dirs_tagged(
    workspace_root: Option<&Path>,
    skip_missing: bool,
) -> Vec<(PathBuf, bool)> {
    let mut candidates: Vec<(PathBuf, bool)> = Vec::with_capacity(5);
    if let Some(ws_env) = std::env::var_os("PERSONAS_WORKSPACE_RENDERERS_DIR") {
        if !ws_env.is_empty() {
            candidates.push((PathBuf::from(ws_env), true));
        }
    }
    if let Some(root) = workspace_root {
        candidates.push((root.join(".personas").join("renderers"), true));
    }
    if let Some(env_dir) = std::env::var_os("PERSONAS_RENDERERS_DIR") {
        if !env_dir.is_empty() {
            candidates.push((PathBuf::from(env_dir), false));
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            candidates.push((
                PathBuf::from(xdg)
                    .join("personas-studio")
                    .join("renderers"),
                false,
            ));
        }
    }
    if let Some(home) = ai_personas::platform::home_dir() {
        candidates.push((
            home.join(".config")
                .join("personas-studio")
                .join("renderers"),
            false,
        ));
    }

    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut dirs: Vec<(PathBuf, bool)> = Vec::with_capacity(candidates.len());
    for (dir, is_workspace) in candidates {
        let key = match ai_personas::platform::canonicalize(&dir) {
            Ok(canon) => canon,
            Err(err) if skip_missing && err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => dir.clone(),
        };
        if seen.insert(key) {
            dirs.push((dir, is_workspace));
        }
    }
    dirs
}

/// Discover active plugin manifests across trusted user directories and
/// explicitly trust-allowlisted workspace directories.
pub fn discover_manifests() -> Vec<ExternalPluginManifest> {
    discover_manifests_for_workspace(None)
}

/// Discover active plugin manifests including an explicit `workspace_root`'s
/// `.personas/renderers` directory. Workspace manifests are activated ONLY when
/// their `(canonical_path, sha256)` appears in the explicit user trust allowlist.
pub fn discover_manifests_for_workspace(
    workspace_root: Option<&Path>,
) -> Vec<ExternalPluginManifest> {
    let dirs = discover_plugin_dirs_tagged(workspace_root, true);
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    let mut manifests: Vec<ExternalPluginManifest> = Vec::new();

    for (dir, is_workspace) in dirs {
        for (manifest, canon_path, sha256) in discover_manifests_with_digests_in(&dir) {
            if is_workspace && !is_workspace_plugin_trusted(&canon_path, &sha256) {
                eprintln!(
                    "personas-desktop: workspace renderer plugin `{}` ({}) is untrusted/disabled (sha256 {})",
                    manifest.id,
                    canon_path.display(),
                    &sha256[..12]
                );
                continue;
            }
            if seen_ids.insert(manifest.id.clone()) {
                manifests.push(manifest);
            }
        }
    }
    manifests
}

fn discover_manifests_with_digests_in(dir: &Path) -> Vec<(ExternalPluginManifest, PathBuf, String)> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = read_dir
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        })
        .collect();
    paths.sort();

    let mut out = Vec::new();
    for path in paths {
        let meta = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => m,
            _ => continue,
        };
        if meta.len() > MAX_MANIFEST_BYTES {
            eprintln!(
                "personas-desktop: skipping renderer plugin {}: manifest exceeds {} bytes",
                path.display(),
                MAX_MANIFEST_BYTES
            );
            continue;
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(err) => {
                eprintln!(
                    "personas-desktop: skipping renderer plugin {}: {err}",
                    path.display()
                );
                continue;
            }
        };
        let manifest: ExternalPluginManifest = match serde_json::from_slice(&bytes) {
            Ok(m) => m,
            Err(err) => {
                eprintln!(
                    "personas-desktop: skipping renderer plugin {}: invalid JSON: {err}",
                    path.display()
                );
                continue;
            }
        };
        if let Err(err) = manifest.validate() {
            eprintln!(
                "personas-desktop: skipping renderer plugin {}: {err}",
                path.display()
            );
            continue;
        }
        let canonical_path =
            ai_personas::platform::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let sha256 = hex::encode(Sha256::digest(&bytes));
        out.push((manifest, canonical_path, sha256));
    }
    out
}

pub struct ExternalPluginRenderer {
    manifest: ExternalPluginManifest,
    descriptor: RendererDescriptor,
    tool_available: OnceLock<bool>,
    user_promoted: bool,
}

impl ExternalPluginRenderer {
    pub fn new(manifest: ExternalPluginManifest) -> Self {
        Self::with_user_promoted(manifest, false)
    }

    pub fn with_user_promoted(manifest: ExternalPluginManifest, user_promoted: bool) -> Self {
        let description = if manifest.description.trim().is_empty() {
            format!(
                "External {} plugin ({})",
                manifest.output_kind.label(),
                manifest.label
            )
        } else {
            manifest.description.clone()
        };
        let tool_available = OnceLock::new();
        if manifest
            .requires_tool
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            let _ = tool_available.set(true);
        }
        let descriptor = RendererDescriptor {
            id: manifest.id.clone(),
            label: manifest.label.clone(),
            group: manifest.output_kind.renderer_group(),
            max_bytes: manifest.max_bytes.or(Some(DEFAULT_PLUGIN_MAX_INPUT_BYTES)),
            supports_inline: manifest.supports_inline,
            description,
        };
        Self {
            manifest,
            descriptor,
            tool_available,
            user_promoted,
        }
    }

    fn effective_priority(&self) -> i16 {
        if self.user_promoted {
            self.manifest.priority.clamp(1, 100)
        } else {
            self.manifest.priority.clamp(1, MAX_DEFAULT_PLUGIN_PRIORITY)
        }
    }

    fn is_tool_available(&self) -> bool {
        *self.tool_available.get_or_init(|| {
            match self
                .manifest
                .requires_tool
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(tool) => resolve_executable(tool).is_ok(),
                None => true,
            }
        })
    }

    fn matches_probe(&self, probe: &FileProbe) -> bool {
        if self
            .manifest
            .format_ids
            .iter()
            .any(|id| !id.is_empty() && id.eq_ignore_ascii_case(&probe.format_id))
        {
            return true;
        }
        if self.manifest.extensions.iter().any(|raw| {
            let clean = raw.trim().trim_start_matches('.');
            !clean.is_empty()
                && (clean.eq_ignore_ascii_case(&probe.ext)
                    || (!probe.compound_ext.is_empty()
                        && clean.eq_ignore_ascii_case(&probe.compound_ext)))
        }) {
            return true;
        }
        if !probe.declared_mime.is_empty()
            && self.manifest.mime_prefixes.iter().any(|prefix| {
                let p = prefix.trim();
                !p.is_empty() && starts_with_ascii_ignore_case(&probe.declared_mime, p)
            })
        {
            return true;
        }
        false
    }
}

impl FileRenderer for ExternalPluginRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, profile: RenderProfile) -> Option<i16> {
        if self.tool_available.get() == Some(&false) {
            return None;
        }
        if matches!(profile, RenderProfile::InlineBounded { .. }) && !self.manifest.supports_inline
        {
            return None;
        }
        if let Some(limit) = self.descriptor.max_bytes {
            if probe.size > limit {
                return None;
            }
        }
        if let Some(limit) = profile.max_bytes() {
            if probe.size > limit {
                return None;
            }
        }
        if !self.matches_probe(probe) {
            return None;
        }
        self.is_tool_available()
            .then_some(self.effective_priority())
    }

    fn runs_external_process(&self) -> bool {
        true
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        if PLUGIN_DELEGATE_DEPTH.with(|d| d.get()) > 0 {
            return Err("Nested external plugin invocation is suppressed.".into());
        }
        self.manifest.validate()?;
        if !self.is_tool_available() {
            let tool = self
                .manifest
                .requires_tool
                .as_deref()
                .map(str::trim)
                .unwrap_or("required tool");
            return Err(format!(
                "Plugin `{}` requires `{tool}`, which was not found on PATH.",
                self.manifest.label
            ));
        }

        let cap = self
            .descriptor
            .max_bytes
            .unwrap_or(DEFAULT_PLUGIN_MAX_INPUT_BYTES);
        let stage = tempfile::Builder::new()
            .prefix("personas-plugin-")
            .tempdir()
            .map_err(|e| format!("Could not create plugin sandbox directory: {e}"))?;

        let input_filename = sanitized_input_filename(&input.probe.ext);
        let input_path = stage.path().join(&input_filename);
        let output_path = stage.path().join(self.manifest.output_kind.output_filename());
        stage_plugin_input(input, &input_path, cap, &self.manifest.label)?;

        let executable = resolve_executable(&self.manifest.command[0])?;
        let input_str = input_path.to_string_lossy().into_owned();
        let output_str = output_path.to_string_lossy().into_owned();

        let mut used_output_placeholder = false;
        let args: Vec<String> = self.manifest.command[1..]
            .iter()
            .map(|arg| {
                if arg.contains("{output}") {
                    used_output_placeholder = true;
                }
                arg.replace("{input}", &input_str)
                    .replace("{output}", &output_str)
            })
            .collect();

        let timeout_secs = self.manifest.timeout_secs.clamp(1, 120);
        let stdout_bytes = run_sandboxed_plugin(
            &executable,
            &args,
            stage.path(),
            Duration::from_secs(timeout_secs),
            &self.manifest.label,
            !used_output_placeholder,
            &self.manifest.env_passthrough,
        )?;

        let output_bytes = match std::fs::symlink_metadata(&output_path) {
            Ok(meta) => {
                if ai_personas::platform::is_reparse_or_symlink(&meta) || !meta.is_file() {
                    return Err(format!(
                        "Plugin `{}` produced a symlink or non-regular output file; refusing to read.",
                        self.manifest.label
                    ));
                }
                read_file_capped(&output_path, MAX_PLUGIN_OUTPUT_BYTES)?
            }
            Err(_) if !used_output_placeholder && !stdout_bytes.is_empty() => stdout_bytes,
            Err(_) => {
                return Err(format!(
                    "Plugin `{}` completed without producing `{}`.",
                    self.manifest.label,
                    self.manifest.output_kind.output_filename()
                ));
            }
        };

        let output_len = output_bytes.len();
        let derived_name = format!(
            "{}.{}",
            self.manifest.id.replace(['/', '\\'], "_"),
            self.manifest.output_kind.output_filename()
        );
        let effective_mime = self
            .manifest
            .output_mime
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.manifest.output_kind.mime());
        let derived = RenderInput::from_bytes(derived_name, output_bytes, Some(effective_mime));

        // Delegate to the highest-priority built-in view (`code` / `structured` / `visual` / `html`)
        // registered in `RendererRegistry::standard()`, guarded against plugin re-entry.
        {
            let _guard = DelegateDepthGuard::enter();
            let reg = RendererRegistry::standard();
            let offers = reg.match_all(&derived.probe, RenderProfile::FullDesk);
            for offer in offers {
                if offer.id == "builtin.hex"
                    || offer.id == self.descriptor.id
                    || reg.is_external_renderer(&offer.id)
                {
                    continue;
                }
                if let Ok(inner) = reg.render_by_id(&offer.id, &derived) {
                    return Ok(Box::new(PluginDelegatingView::new(
                        self.descriptor.id.clone(),
                        self.descriptor.label.clone(),
                        self.manifest.output_kind,
                        output_len,
                        inner,
                    )));
                }
            }
            if self.manifest.output_kind == PluginOutputKind::Html {
                if let Ok(inner) = html_view::renderer().render(&derived) {
                    return Ok(Box::new(PluginDelegatingView::new(
                        self.descriptor.id.clone(),
                        self.descriptor.label.clone(),
                        self.manifest.output_kind,
                        output_len,
                        inner,
                    )));
                }
            }
        }

        // Self-contained native fallback view when no matching built-in renderer claimed the output.
        PluginFallbackView::from_output(
            self.descriptor.id.clone(),
            self.descriptor.label.clone(),
            self.manifest.output_kind,
            derived.bytes.as_deref().unwrap_or(&[]),
        )
        .map(|v| Box::new(v) as Box<dyn RenderedView>)
    }
}

fn starts_with_ascii_ignore_case(haystack: &str, prefix: &str) -> bool {
    haystack
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    if n.len() > h.len() {
        return false;
    }
    let first = n[0];
    if first.is_ascii_lowercase() {
        let first_upper = first.to_ascii_uppercase();
        for i in 0..=(h.len() - n.len()) {
            let b = h[i];
            if (b == first || b == first_upper) && h[i..i + n.len()].eq_ignore_ascii_case(n) {
                return true;
            }
        }
    } else {
        for i in 0..=(h.len() - n.len()) {
            if h[i] == first && h[i..i + n.len()].eq_ignore_ascii_case(n) {
                return true;
            }
        }
    }
    false
}

fn stage_plugin_input(
    input: &RenderInput,
    dst: &Path,
    cap: u64,
    label: &str,
) -> Result<(), String> {
    if let Some(buf) = &input.bytes {
        if (buf.len() as u64) > cap {
            return Err(format!("Input exceeds plugin `{label}` limit ({cap} bytes)."));
        }
        return std::fs::write(dst, &**buf)
            .map_err(|e| format!("Could not stage plugin input: {e}"));
    }
    let Some(path) = &input.path else {
        return Err("No file path or byte buffer available.".into());
    };
    let mut src = File::open(path).map_err(|e| format!("Could not open file: {e}"))?;
    if let Ok(meta) = src.metadata() {
        if meta.is_file() && meta.len() > cap {
            return Err(format!("Input exceeds plugin `{label}` limit ({cap} bytes)."));
        }
    }
    let mut dst_file =
        File::create(dst).map_err(|e| format!("Could not stage plugin input: {e}"))?;
    let mut limited = src.by_ref().take(cap.saturating_add(1));
    let copied = io::copy(&mut limited, &mut dst_file)
        .map_err(|e| format!("Could not stage plugin input: {e}"))?;
    if copied > cap {
        return Err(format!("Input exceeds plugin `{label}` limit ({cap} bytes)."));
    }
    Ok(())
}

fn sanitized_input_filename(ext: &str) -> String {
    let clean: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(12)
        .collect();
    if clean.is_empty() {
        "input".to_owned()
    } else {
        format!("input.{clean}")
    }
}

struct PathLookupCache {
    raw_path: Option<std::ffi::OsString>,
    safe_path: std::ffi::OsString,
    safe_dirs: Vec<PathBuf>,
    resolved: HashMap<String, Option<PathBuf>>,
}

impl PathLookupCache {
    fn from_raw(raw_path: Option<std::ffi::OsString>) -> Self {
        let fallback = || {
            (
                vec![
                    PathBuf::from("/usr/local/bin"),
                    PathBuf::from("/usr/bin"),
                    PathBuf::from("/bin"),
                ],
                std::ffi::OsString::from("/usr/local/bin:/usr/bin:/bin"),
            )
        };
        let (safe_dirs, safe_path) = if let Some(raw) = raw_path.as_deref() {
            let dirs: Vec<PathBuf> = std::env::split_paths(raw)
                .filter(|dir| dir.is_absolute() && dir.is_dir())
                .collect();
            if !dirs.is_empty() {
                match std::env::join_paths(&dirs) {
                    Ok(joined) => (dirs, joined),
                    Err(_) => fallback(),
                }
            } else {
                fallback()
            }
        } else {
            fallback()
        };
        Self {
            raw_path,
            safe_path,
            safe_dirs,
            resolved: HashMap::new(),
        }
    }
}

fn path_lookup_cache() -> &'static RwLock<PathLookupCache> {
    static CACHE: OnceLock<RwLock<PathLookupCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(PathLookupCache::from_raw(std::env::var_os("PATH"))))
}

fn minimal_safe_path() -> std::ffi::OsString {
    let raw = std::env::var_os("PATH");
    let lock = path_lookup_cache();
    {
        let guard = lock.read().unwrap_or_else(|e| e.into_inner());
        if guard.raw_path == raw {
            return guard.safe_path.clone();
        }
    }
    let refreshed = PathLookupCache::from_raw(raw);
    let out = refreshed.safe_path.clone();
    let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
    *guard = refreshed;
    out
}

fn is_executable_file(path: &Path) -> bool {
    ai_personas::platform::is_executable_file(path)
}

fn resolve_executable(program: &str) -> Result<PathBuf, String> {
    let candidate = Path::new(program);
    if candidate.is_absolute() {
        if is_executable_file(candidate) {
            return Ok(ai_personas::platform::canonicalize(candidate)
                .unwrap_or_else(|_| candidate.to_path_buf()));
        }
        if let (Some(parent), Some(name)) = (candidate.parent(), candidate.file_name().and_then(|s| s.to_str())) {
            for full in ai_personas::platform::executable_candidates(parent, name) {
                if is_executable_file(&full) {
                    return Ok(ai_personas::platform::canonicalize(&full).unwrap_or(full));
                }
            }
        }
        return Err(format!(
            "Plugin executable `{program}` does not exist or is not executable."
        ));
    }
    if program.contains('/') || program.contains('\\') {
        return Err(format!(
            "Plugin executable `{program}` must be an absolute path or a bare command name on PATH."
        ));
    }
    let raw = std::env::var_os("PATH");
    let lock = path_lookup_cache();
    let dirs = {
        let guard = lock.read().unwrap_or_else(|e| e.into_inner());
        if guard.raw_path == raw {
            if let Some(cached) = guard.resolved.get(program) {
                return cached
                    .clone()
                    .ok_or_else(|| format!("Plugin executable `{program}` was not found on PATH."));
            }
            Some(guard.safe_dirs.clone())
        } else {
            None
        }
    };
    let dirs = match dirs {
        Some(dirs) => dirs,
        None => {
            let refreshed = PathLookupCache::from_raw(raw.clone());
            let dirs = refreshed.safe_dirs.clone();
            let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
            if guard.raw_path != raw {
                *guard = refreshed;
            }
            dirs
        }
    };
    let mut found: Option<PathBuf> = None;
    'outer: for dir in &dirs {
        for full in ai_personas::platform::executable_candidates(dir, program) {
            if is_executable_file(&full) {
                found = Some(ai_personas::platform::canonicalize(&full).unwrap_or(full));
                break 'outer;
            }
        }
    }
    {
        let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
        if guard.raw_path == raw && guard.resolved.len() < PATH_CACHE_MAX_ENTRIES {
            guard.resolved.insert(program.to_owned(), found.clone());
        }
    }
    found.ok_or_else(|| format!("Plugin executable `{program}` was not found on PATH."))
}

#[cfg(target_os = "linux")]
const fn expected_audit_arch() -> Option<u32> {
    #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
    {
        Some(0xC000_003E) // AUDIT_ARCH_X86_64
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        Some(0xC000_00B7) // AUDIT_ARCH_AARCH64
    }
    #[cfg(all(target_arch = "x86", target_endian = "little"))]
    {
        Some(0x4000_0003) // AUDIT_ARCH_I386
    }
    #[cfg(all(target_arch = "arm", target_endian = "little"))]
    {
        Some(0x4000_0028) // AUDIT_ARCH_ARM
    }
    #[cfg(all(target_arch = "riscv64", target_endian = "little"))]
    {
        Some(0xC000_00F3) // AUDIT_ARCH_RISCV64
    }
    #[cfg(all(target_arch = "riscv32", target_endian = "little"))]
    {
        Some(0x4000_00F3) // AUDIT_ARCH_RISCV32
    }
    #[cfg(all(target_arch = "powerpc64", target_endian = "little"))]
    {
        Some(0xC000_0015) // AUDIT_ARCH_PPC64LE
    }
    #[cfg(all(target_arch = "powerpc64", target_endian = "big"))]
    {
        Some(0x8000_0015) // AUDIT_ARCH_PPC64
    }
    #[cfg(all(target_arch = "s390x", target_endian = "big"))]
    {
        Some(0x8000_0016) // AUDIT_ARCH_S390X
    }
    #[cfg(all(target_arch = "loongarch64", target_endian = "little"))]
    {
        Some(0xC000_0102) // AUDIT_ARCH_LOONGARCH64
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_endian = "little"),
        all(target_arch = "aarch64", target_endian = "little"),
        all(target_arch = "x86", target_endian = "little"),
        all(target_arch = "arm", target_endian = "little"),
        all(target_arch = "riscv64", target_endian = "little"),
        all(target_arch = "riscv32", target_endian = "little"),
        all(target_arch = "powerpc64", target_endian = "little"),
        all(target_arch = "powerpc64", target_endian = "big"),
        all(target_arch = "s390x", target_endian = "big"),
        all(target_arch = "loongarch64", target_endian = "little"),
    )))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
fn deny_network(command: &mut Command) {
    const SECCOMP_DATA_NR_OFFSET: u32 = 0;
    const SECCOMP_DATA_ARCH_OFFSET: u32 = 4;
    #[cfg(target_endian = "little")]
    const SECCOMP_DATA_ARG0_LO_OFFSET: u32 = 16;
    #[cfg(target_endian = "big")]
    const SECCOMP_DATA_ARG0_LO_OFFSET: u32 = 20;

    let Some(expected_arch) = expected_audit_arch() else {
        unsafe {
            command.pre_exec(|| {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "seccomp audit architecture unavailable for plugin sandbox",
                ))
            });
        }
        return;
    };

    let ins = |code: u16, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let ld = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    let eq = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    let ret = (libc::BPF_RET | libc::BPF_K) as u16;
    let eperm = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    // Verify seccomp_data.arch to block foreign-ABI syscall number confusion,
    // deny SYS_setsid (preventing escape from the killable process group),
    // SYS_socketpair, and SYS_sendto outright, and allow SYS_socket only
    // for local AF_UNIX IPC while blocking AF_INET, AF_INET6, and all other
    // network socket domains with EPERM.
    let filter = [
        // [0] Load seccomp_data.arch
        ins(ld, 0, 0, SECCOMP_DATA_ARCH_OFFSET),
        // [1] If arch == expected_arch -> [3], else -> [2] (EPERM)
        ins(eq, 1, 0, expected_arch),
        // [2] Reject foreign-architecture syscalls
        ins(ret, 0, 0, eperm),
        // [3] Load syscall number from seccomp_data.nr
        ins(ld, 0, 0, SECCOMP_DATA_NR_OFFSET),
        // [4] If SYS_setsid -> [10] (EPERM), else -> [5]
        ins(eq, 5, 0, libc::SYS_setsid as u32),
        // [5] If SYS_socketpair -> [10] (EPERM), else -> [6]
        ins(eq, 4, 0, libc::SYS_socketpair as u32),
        // [6] If SYS_sendto -> [10] (EPERM), else -> [7]
        ins(eq, 3, 0, libc::SYS_sendto as u32),
        // [7] If SYS_socket -> [8], else -> [11] (ALLOW)
        ins(eq, 0, 3, libc::SYS_socket as u32),
        // [8] Load args[0] (socket domain)
        ins(ld, 0, 0, SECCOMP_DATA_ARG0_LO_OFFSET),
        // [9] If AF_UNIX -> [11] (ALLOW), else -> [10] (EPERM)
        ins(eq, 1, 0, libc::AF_UNIX as u32),
        // [10] Reject setsid, non-AF_UNIX sockets, socketpair, and sendto with EPERM
        ins(ret, 0, 0, eperm),
        // [11] Allow syscall
        ins(ret, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    // SAFETY: Only prctl and errno inspection run inside the forked child prior
    // to exec. `filter` is moved into the closure and remains alive until prctl copies it.
    unsafe {
        command.pre_exec(move || {
            let program = libc::sock_fprog {
                len: filter.len() as u16,
                filter: filter.as_ptr().cast_mut(),
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &program,
                    0,
                    0,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn kill_child_group(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Some(pid) = i32::try_from(child.id()).ok().filter(|&p| p > 1) {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = child.kill();
    }
    #[cfg(not(unix))]
    {
        ai_personas::platform::kill_process_tree(child);
    }
    let _ = child.wait();
}

fn drain_capped(mut pipe: impl Read, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = pipe.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if out.len() < max_bytes {
            let take = (max_bytes - out.len()).min(n);
            out.extend_from_slice(&buf[..take]);
        }
    }
    Ok(out)
}

fn drain_tail(mut pipe: impl Read, keep: usize) -> io::Result<Vec<u8>> {
    if keep == 0 {
        let mut sink = [0u8; 4096];
        while pipe.read(&mut sink)? != 0 {}
        return Ok(Vec::new());
    }
    let mut ring: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    let mut pos = 0usize;
    let mut wrapped = false;
    loop {
        let n = pipe.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let mut slice = &buf[..n];
        if !wrapped && ring.len() < keep {
            let take = (keep - ring.len()).min(slice.len());
            ring.extend_from_slice(&slice[..take]);
            slice = &slice[take..];
            if ring.len() == keep && !slice.is_empty() {
                wrapped = true;
                pos = 0;
            }
        }
        if !slice.is_empty() {
            wrapped = true;
            if slice.len() >= keep {
                ring.copy_from_slice(&slice[slice.len() - keep..]);
                pos = 0;
            } else {
                let first = (keep - pos).min(slice.len());
                ring[pos..pos + first].copy_from_slice(&slice[..first]);
                let rem = slice.len() - first;
                if rem > 0 {
                    ring[..rem].copy_from_slice(&slice[first..]);
                    pos = rem;
                } else {
                    pos = (pos + first) % keep;
                }
            }
        }
    }
    if !wrapped {
        return Ok(ring);
    }
    let mut kept = Vec::with_capacity(keep);
    kept.extend_from_slice(&ring[pos..]);
    kept.extend_from_slice(&ring[..pos]);
    Ok(kept)
}

fn read_file_capped(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let sym_meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("Could not stat plugin output: {e}"))?;
    if ai_personas::platform::is_reparse_or_symlink(&sym_meta) || !sym_meta.is_file() {
        return Err("Refusing to read symlink or non-regular plugin output file.".into());
    }
    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = open_opts
        .open(path)
        .map_err(|e| format!("Could not open plugin output: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Could not stat opened plugin output: {e}"))?;
    if !meta.is_file() {
        return Err("Refusing to read non-regular plugin output file.".into());
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "Plugin output exceeded maximum allowed size ({max_bytes} bytes)."
        ));
    }
    let hint = (meta.len() as usize).min(16 * 1024 * 1024);
    let mut out = Vec::with_capacity(hint);
    file.by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| format!("Could not read plugin output: {e}"))?;
    if (out.len() as u64) > max_bytes {
        return Err(format!(
            "Plugin output exceeded maximum allowed size ({max_bytes} bytes)."
        ));
    }
    Ok(out)
}

fn run_sandboxed_plugin(
    executable: &Path,
    args: &[String],
    sandbox_dir: &Path,
    timeout: Duration,
    label: &str,
    capture_full_stdout: bool,
    env_passthrough: &[String],
) -> Result<Vec<u8>, String> {
    if is_active_plugin_cancelled() {
        return Err(format!("Plugin `{label}` cancelled."));
    }
    let mut command = Command::new(executable);
    command.args(args).current_dir(sandbox_dir);
    ai_personas::platform::apply_clean_env(&mut command, sandbox_dir, false);
    command
        .env("PATH", minimal_safe_path())
        .env("XDG_CACHE_HOME", sandbox_dir)
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for raw_name in env_passthrough {
        let name = raw_name.trim();
        if !is_allowed_env_passthrough(name) {
            continue;
        }
        if let Some(val) = std::env::var_os(name) {
            if !val.is_empty() && !val.to_string_lossy().contains('\0') {
                command.env(name, val);
            }
        }
    }

    ai_personas::platform::configure_no_window(&mut command);
    ai_personas::platform::configure_process_group(&mut command);

    #[cfg(target_os = "linux")]
    deny_network(&mut command);

    let mut child = command
        .spawn()
        .map_err(|e| format!("Could not start plugin `{label}`: {e}"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("Plugin `{label}` stdout pipe unavailable."))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("Plugin `{label}` stderr pipe unavailable."))?;

    let deadline = Instant::now() + timeout;
    let stdout_cap = if capture_full_stdout {
        (MAX_PLUGIN_OUTPUT_BYTES as usize).saturating_add(1)
    } else {
        MAX_PLUGIN_DIAGNOSTIC_BYTES
    };

    std::thread::scope(|threads| {
        let out_handle = threads.spawn(move || drain_capped(stdout, stdout_cap));
        let err_handle = threads.spawn(move || drain_tail(stderr, MAX_PLUGIN_DIAGNOSTIC_BYTES));

        let mut poll_ms = 2u64;
        let status = loop {
            if is_active_plugin_cancelled() {
                kill_child_group(&mut child);
                break Err(format!("Plugin `{label}` cancelled."));
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        kill_child_group(&mut child);
                        break Err(format!(
                            "Plugin `{label}` timed out after {}s.",
                            timeout.as_secs()
                        ));
                    }
                    let wait = Duration::from_millis(poll_ms)
                        .min(deadline.saturating_duration_since(now));
                    std::thread::sleep(wait);
                    poll_ms = (poll_ms * 2).min(30);
                }
                Err(err) => {
                    kill_child_group(&mut child);
                    break Err(format!("Could not monitor plugin `{label}`: {err}"));
                }
            }
        }?;

        let out_bytes = out_handle
            .join()
            .map_err(|_| format!("Could not read stdout from plugin `{label}`."))?
            .map_err(|e| format!("Could not read stdout from plugin `{label}`: {e}"))?;
        let err_bytes = err_handle
            .join()
            .map_err(|_| format!("Could not read stderr from plugin `{label}`."))?
            .map_err(|e| format!("Could not read stderr from plugin `{label}`: {e}"))?;

        if !status.success() {
            let diag = String::from_utf8_lossy(&err_bytes).trim().to_owned();
            return Err(if diag.is_empty() {
                format!("Plugin `{label}` exited with {status}.")
            } else {
                format!("Plugin `{label}` exited with {status}: {diag}")
            });
        }
        if capture_full_stdout && (out_bytes.len() as u64) > MAX_PLUGIN_OUTPUT_BYTES {
            return Err(format!(
                "Plugin `{label}` stdout exceeded maximum allowed size ({MAX_PLUGIN_OUTPUT_BYTES} bytes)."
            ));
        }
        Ok(out_bytes)
    })
}

struct PluginDelegatingView {
    renderer_id: String,
    label: String,
    prefix_chips: Vec<MetadataChip>,
    inner: Box<dyn RenderedView>,
}

impl PluginDelegatingView {
    fn new(
        renderer_id: String,
        label: String,
        output_kind: PluginOutputKind,
        output_bytes_len: usize,
        inner: Box<dyn RenderedView>,
    ) -> Self {
        let mut prefix_chips = Vec::with_capacity(if output_bytes_len > 0 { 2 } else { 1 });
        prefix_chips.push(MetadataChip::tinted(
            format!("Plugin · {}", output_kind.label()),
            theme::BLUE,
        ));
        if output_bytes_len > 0 {
            prefix_chips.push(MetadataChip::plain(format!(
                "Output {}",
                format_compact_bytes(output_bytes_len as u64)
            )));
        }
        Self {
            renderer_id,
            label,
            prefix_chips,
            inner,
        }
    }
}

impl RenderedView for PluginDelegatingView {
    fn renderer_id(&self) -> &str {
        &self.renderer_id
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn capabilities(&self) -> ViewCapabilities {
        self.inner.capabilities()
    }

    fn has_own_hud(&self) -> bool {
        self.inner.has_own_hud()
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        self.inner.on_command(cmd, ctx);
    }

    fn find_next(&mut self) {
        self.inner.find_next();
    }

    fn find_prev(&mut self) {
        self.inner.find_prev();
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        self.inner.find_status()
    }

    fn find_matches_capped(&self) -> bool {
        self.inner.find_matches_capped()
    }

    fn truncation_notice(&self) -> Option<String> {
        self.inner.truncation_notice()
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.inner.set_hosted_chrome(hosted);
    }

    fn set_section_markers(&mut self, markers: &[(usize, SectionMarkerTone)]) {
        self.inner.set_section_markers(markers);
    }

    fn scroll_to_section(&mut self, ordinal: usize) {
        self.inner.scroll_to_section(ordinal);
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let inner_chips = self.inner.metadata_chips();
        let mut chips = Vec::with_capacity(self.prefix_chips.len() + inner_chips.len());
        chips.extend(self.prefix_chips.iter().cloned());
        chips.extend(inner_chips);
        chips
    }

    fn ui(&mut self, ui: &mut egui::Ui, actions: &mut Vec<ShellAction>) {
        if let Some(first) = self.prefix_chips.first_mut() {
            first.tone = Some(theme::palette(ui).blue);
        }
        self.inner.ui(ui, actions);
    }
}

fn compute_line_ranges(text: &str) -> Vec<(usize, usize)> {
    let base = text.as_ptr() as usize;
    text.lines()
        .map(|line| {
            let start = line.as_ptr() as usize - base;
            (start, start + line.len())
        })
        .collect()
}

fn recompute_text_matches(
    text: &str,
    line_ranges: &[(usize, usize)],
    find: &str,
    matched_lines: &mut Vec<bool>,
) {
    let trimmed = find.trim();
    if trimmed.is_empty() {
        matched_lines.clear();
        return;
    }
    let needle_lower = trimmed.to_ascii_lowercase();
    matched_lines.clear();
    matched_lines.reserve(line_ranges.len());
    for &(start, end) in line_ranges {
        matched_lines.push(contains_ascii_case_insensitive(
            &text[start..end],
            &needle_lower,
        ));
    }
}

fn rebuild_wrapped_find_rows(
    text: &str,
    line_ranges: &[(usize, usize)],
    matched_lines: &[bool],
    wrap_cols: usize,
    out: &mut Vec<(usize, usize, bool)>,
) {
    let cols = wrap_cols.max(8);
    out.clear();
    out.reserve(line_ranges.len());
    for (row, &(start, end)) in line_ranges.iter().enumerate() {
        let matched = matched_lines.get(row).copied().unwrap_or(false);
        let line = &text[start..end];
        if line.is_empty() {
            out.push((start, end, matched));
            continue;
        }
        if line.is_ascii() {
            let mut offset = 0_usize;
            let bytes = line.as_bytes();
            while offset < bytes.len() {
                let remain = bytes.len() - offset;
                let step = if remain <= cols {
                    remain
                } else {
                    let min_break = (cols * 3) / 4;
                    bytes[offset + min_break..offset + cols]
                        .iter()
                        .rposition(|&b| b == b' ' || b == b'\t')
                        .map(|rel| min_break + rel + 1)
                        .unwrap_or(cols)
                };
                out.push((start + offset, start + offset + step, matched));
                offset += step;
            }
        } else {
            let mut chunk_start = 0_usize;
            let mut count = 0_usize;
            let mut last_ws_end: Option<usize> = None;
            let min_break = (cols * 3) / 4;
            for (idx, ch) in line.char_indices() {
                if count >= cols {
                    let split = last_ws_end.unwrap_or(idx);
                    let actual_split = if split > chunk_start { split } else { idx };
                    out.push((start + chunk_start, start + actual_split, matched));
                    chunk_start = actual_split;
                    count = line[chunk_start..idx].chars().count();
                    last_ws_end = None;
                }
                count += 1;
                if count >= min_break && ch.is_whitespace() {
                    last_ws_end = Some(idx + ch.len_utf8());
                }
            }
            if chunk_start < line.len() {
                out.push((start + chunk_start, start + line.len(), matched));
            }
        }
    }
}

enum FallbackPayload {
    Text {
        text: String,
        line_ranges: Vec<(usize, usize)>,
        find: String,
        matched_lines: Vec<bool>,
        wrap: bool,
        wrapped_cols: usize,
        wrapped_rows: Vec<(usize, usize, bool)>,
    },
    Markdown {
        text: String,
    },
    Json {
        value: serde_json::Value,
        pretty: String,
    },
    Image {
        tex_name: String,
        pending: Option<egui::ColorImage>,
        texture: Option<egui::TextureHandle>,
        dims_label: String,
        zoom: f32,
        fit: bool,
    },
}

struct PluginFallbackView {
    renderer_id: String,
    label: String,
    chips: Vec<MetadataChip>,
    payload: FallbackPayload,
    hosted_chrome: bool,
}

impl PluginFallbackView {
    fn from_output(
        renderer_id: String,
        label: String,
        output_kind: PluginOutputKind,
        bytes: &[u8],
    ) -> Result<Self, String> {
        let mut chips = Vec::with_capacity(2);
        chips.push(MetadataChip::tinted(
            format!("Plugin · {}", output_kind.label()),
            theme::BLUE,
        ));
        let payload = match output_kind {
            PluginOutputKind::Text | PluginOutputKind::Html => {
                let text = decode_text_bytes(bytes)
                    .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned());
                let line_ranges = compute_line_ranges(&text);
                chips.push(MetadataChip::plain(format!("{} lines", line_ranges.len())));
                FallbackPayload::Text {
                    text,
                    line_ranges,
                    find: String::new(),
                    matched_lines: Vec::new(),
                    wrap: false,
                    wrapped_cols: 0,
                    wrapped_rows: Vec::new(),
                }
            }
            PluginOutputKind::Markdown => {
                let text = decode_text_bytes(bytes)
                    .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned());
                chips.push(MetadataChip::plain(format!("{} lines", text.lines().count())));
                FallbackPayload::Markdown { text }
            }
            PluginOutputKind::Json => {
                let value: serde_json::Value = serde_json::from_slice(bytes)
                    .map_err(|e| format!("Plugin returned invalid JSON: {e}"))?;
                let pretty = serde_json::to_string_pretty(&value)
                    .unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned());
                chips.push(MetadataChip::plain("JSON tree"));
                FallbackPayload::Json { value, pretty }
            }
            PluginOutputKind::Svg => {
                let preview = ai_personas::vector_preview::render(bytes, 2.0, None)
                    .map_err(|e| format!("Plugin returned invalid SVG: {e}"))?;
                let pixmap = preview.pixels;
                let dims = (pixmap.width() as usize, pixmap.height() as usize);
                let image = egui::ColorImage::from_rgba_premultiplied(
                    [dims.0, dims.1],
                    pixmap.data(),
                );
                let dims_label = format!("{} × {} px", dims.0, dims.1);
                chips.push(MetadataChip::plain(dims_label.clone()));
                let tex_id = NEXT_PLUGIN_TEX_ID.fetch_add(1, Ordering::Relaxed);
                FallbackPayload::Image {
                    tex_name: format!("plugin-img-{tex_id}"),
                    pending: Some(image),
                    texture: None,
                    dims_label,
                    zoom: 1.0,
                    fit: true,
                }
            }
            PluginOutputKind::Png => {
                let mut dim_reader =
                    image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
                dim_reader.limits(plugin_image_limits());
                let (w, h) = dim_reader
                    .into_dimensions()
                    .map_err(|e| format!("Plugin returned invalid PNG: {e}"))?;
                if w > MAX_RASTER_DIM
                    || h > MAX_RASTER_DIM
                    || u64::from(w).saturating_mul(u64::from(h)) > MAX_RASTER_PIXELS
                {
                    return Err(format!(
                        "Plugin PNG dimensions {w} × {h} exceed preview budget."
                    ));
                }
                let mut dec_reader =
                    image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
                dec_reader.limits(plugin_image_limits());
                let decoded = dec_reader
                    .decode()
                    .map_err(|e| format!("Plugin returned invalid PNG: {e}"))?;
                let rgba = decoded.into_rgba8();
                let dims = (rgba.width() as usize, rgba.height() as usize);
                let image =
                    egui::ColorImage::from_rgba_unmultiplied([dims.0, dims.1], rgba.as_raw());
                let dims_label = format!("{} × {} px", dims.0, dims.1);
                chips.push(MetadataChip::plain(dims_label.clone()));
                let tex_id = NEXT_PLUGIN_TEX_ID.fetch_add(1, Ordering::Relaxed);
                FallbackPayload::Image {
                    tex_name: format!("plugin-img-{tex_id}"),
                    pending: Some(image),
                    texture: None,
                    dims_label,
                    zoom: 1.0,
                    fit: true,
                }
            }
        };
        Ok(Self {
            renderer_id,
            label,
            chips,
            payload,
            hosted_chrome: false,
        })
    }
}

impl RenderedView for PluginFallbackView {
    fn renderer_id(&self) -> &str {
        &self.renderer_id
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn capabilities(&self) -> ViewCapabilities {
        match &self.payload {
            FallbackPayload::Text { .. } => ViewCapabilities {
                searchable: true,
                copyable: true,
                zoomable: false,
                wrappable: true,
            },
            FallbackPayload::Markdown { .. } | FallbackPayload::Json { .. } => ViewCapabilities {
                searchable: false,
                copyable: true,
                zoomable: false,
                wrappable: false,
            },
            FallbackPayload::Image { .. } => ViewCapabilities {
                searchable: false,
                copyable: false,
                zoomable: !self.hosted_chrome,
                wrappable: false,
            },
        }
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match (&mut self.payload, cmd) {
            (
                FallbackPayload::Text {
                    text,
                    line_ranges,
                    find,
                    matched_lines,
                    wrapped_cols,
                    ..
                },
                ViewCommand::Find(q),
            ) => {
                if *find != q {
                    *find = q;
                    recompute_text_matches(text, line_ranges, find, matched_lines);
                    *wrapped_cols = 0;
                }
            }
            (FallbackPayload::Text { wrap, .. }, ViewCommand::ToggleWrap) => *wrap = !*wrap,
            (FallbackPayload::Text { text, .. }, ViewCommand::Copy)
            | (FallbackPayload::Markdown { text }, ViewCommand::Copy) => {
                ctx.copy_text(text.clone());
            }
            (FallbackPayload::Json { pretty, .. }, ViewCommand::Copy) => {
                ctx.copy_text(pretty.clone());
            }
            (FallbackPayload::Image { zoom, fit, .. }, ViewCommand::ResetZoom) => {
                *zoom = 1.0;
                *fit = true;
            }
            _ => {}
        }
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        self.chips.clone()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _actions: &mut Vec<ShellAction>) {
        let p = theme::palette(ui);
        if let Some(first) = self.chips.first_mut() {
            first.tone = Some(p.blue);
        }
        match &mut self.payload {
            FallbackPayload::Text {
                text,
                line_ranges,
                find,
                matched_lines,
                wrap,
                wrapped_cols,
                wrapped_rows,
            } => {
                let has_find = !find.trim().is_empty();
                if !has_find && !*wrap {
                    egui::ScrollArea::both()
                        .id_salt(("plugin-text", &self.renderer_id))
                        .show(ui, |ui| {
                            document::code(ui, text, "");
                        });
                } else if !*wrap {
                    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
                    let hl_ink = p.ink_on(p.accent, p.selection);
                    egui::ScrollArea::both()
                        .id_salt(("plugin-text", &self.renderer_id))
                        .show_rows(ui, row_height, line_ranges.len(), |ui, row_range| {
                            for row in row_range {
                                let (start, end) = line_ranges[row];
                                let line = &text[start..end];
                                let matched = matched_lines.get(row).copied().unwrap_or(false);
                                let rich = if matched {
                                    RichText::new(line)
                                        .monospace()
                                        .background_color(p.selection)
                                        .color(hl_ink)
                                } else {
                                    RichText::new(line).monospace().color(p.text)
                                };
                                ui.add(
                                    egui::Label::new(rich).wrap_mode(egui::TextWrapMode::Extend),
                                );
                            }
                        });
                } else if !has_find {
                    egui::ScrollArea::vertical()
                        .id_salt(("plugin-text", &self.renderer_id))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(text.as_str()).monospace().color(p.text),
                                )
                                .wrap(),
                            );
                        });
                } else {
                    let mono_font = ui
                        .style()
                        .text_styles
                        .get(&egui::TextStyle::Monospace)
                        .cloned()
                        .unwrap_or_else(|| egui::FontId::monospace(theme::MONO_TEXT));
                    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
                    let char_w = ui.fonts_mut(|f| f.glyph_width(&mono_font, '0')).max(6.0_f32);
                    let avail_w = (ui.available_width() - 16.0_f32).max(64.0_f32);
                    let target_cols = (avail_w / char_w).floor().max(16.0_f32) as usize;
                    if *wrapped_cols != target_cols {
                        rebuild_wrapped_find_rows(
                            text,
                            line_ranges,
                            matched_lines,
                            target_cols,
                            wrapped_rows,
                        );
                        *wrapped_cols = target_cols;
                    }
                    let hl_ink = p.ink_on(p.accent, p.selection);
                    egui::ScrollArea::vertical()
                        .id_salt(("plugin-text-wrap-find", &self.renderer_id))
                        .auto_shrink([false, false])
                        .show_rows(ui, row_height, wrapped_rows.len(), |ui, row_range| {
                            for row in row_range {
                                let (start, end, matched) = wrapped_rows[row];
                                let slice = &text[start..end];
                                let rich = if matched {
                                    RichText::new(slice)
                                        .monospace()
                                        .background_color(p.selection)
                                        .color(hl_ink)
                                } else {
                                    RichText::new(slice).monospace().color(p.text)
                                };
                                ui.add(
                                    egui::Label::new(rich).wrap_mode(egui::TextWrapMode::Extend),
                                );
                            }
                        });
                }
            }
            FallbackPayload::Markdown { text } => {
                egui::ScrollArea::vertical()
                    .id_salt(("plugin-md", &self.renderer_id))
                    .show(ui, |ui| {
                        document::markdown(ui, text);
                    });
            }
            FallbackPayload::Json { value, .. } => {
                egui::ScrollArea::vertical()
                    .id_salt(("plugin-json", &self.renderer_id))
                    .show(ui, |ui| {
                        data_view::parameters(ui, value);
                    });
            }
            FallbackPayload::Image {
                tex_name,
                pending,
                texture,
                dims_label,
                zoom,
                fit,
            } => {
                if texture.is_none() {
                    if let Some(img) = pending.take() {
                        *texture = Some(ui.ctx().load_texture(
                            tex_name.clone(),
                            img,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                }
                let Some(tex) = texture.as_ref() else {
                    return;
                };
                if !self.hosted_chrome {
                    ui.horizontal(|ui| {
                        if ui.small_button("Fit").clicked() {
                            *fit = true;
                        }
                        if ui.small_button("100%").clicked() {
                            *fit = false;
                            *zoom = 1.0;
                        }
                        if ui.small_button("−").clicked() {
                            *fit = false;
                            *zoom = (*zoom / 1.25).clamp(0.1, 8.0);
                        }
                        if ui.small_button("+").clicked() {
                            *fit = false;
                            *zoom = (*zoom * 1.25).clamp(0.1, 8.0);
                        }
                        ui.weak(dims_label.as_str());
                    });
                    ui.add_space(4.0);
                }
                let viewport = ui.available_rect_before_wrap();
                egui::ScrollArea::both()
                    .id_salt(("plugin-img-scroll", &self.renderer_id))
                    .show(ui, |ui| {
                        let avail = ui.available_size();
                        let tex_size = tex.size_vec2().max(egui::vec2(1.0, 1.0));
                        let scale = if *fit {
                            (avail.x / tex_size.x).min(avail.y / tex_size.y).min(1.0).max(0.05)
                        } else {
                            *zoom
                        };
                        let draw_size = tex_size * scale;
                        let (rect, _) = ui.allocate_exact_size(draw_size, egui::Sense::hover());
                        ui.painter().image(
                            tex.id(),
                            rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    });
                if self.hosted_chrome && viewport.width() >= 160.0_f32 && viewport.height() >= 64.0_f32 {
                    let safe = super::shell::hud_safe_zones(ui.ctx());
                    let inset = 10.0_f32;
                    let hud_h = 26.0_f32;
                    let br_reserve = if safe.bottom_right_width > 0.0_f32 {
                        safe.bottom_right_width + 8.0_f32
                    } else {
                        0.0_f32
                    };
                    let right_limit = (viewport.right() - inset - br_reserve)
                        .max(viewport.left() + inset + 120.0_f32);
                    let est_w = 172.0_f32.min((viewport.width() - inset * 2.0_f32).max(120.0_f32));
                    let fits_same_row = viewport.left() + inset + est_w <= right_limit + 1.0_f32;
                    let (hud_left, hud_bottom, hud_right) = if fits_same_row {
                        let ideal = viewport.center().x - est_w * 0.5_f32;
                        let left = if ideal + est_w <= right_limit {
                            ideal.max(viewport.left() + inset)
                        } else {
                            (right_limit - est_w).max(viewport.left() + inset)
                        };
                        (left, viewport.bottom() - inset, right_limit.max(left + 120.0_f32))
                    } else {
                        let lifted_bottom = if safe.bottom_right_height > 0.0_f32 {
                            viewport.bottom() - inset - safe.bottom_right_height - 6.0_f32
                        } else {
                            viewport.bottom() - inset
                        };
                        let left = (viewport.center().x - est_w * 0.5_f32)
                            .max(viewport.left() + inset);
                        (
                            left,
                            lifted_bottom.max(viewport.top() + inset + hud_h),
                            (viewport.right() - inset).max(left + 120.0_f32),
                        )
                    };
                    let hud_max = Rect::from_min_max(
                        Pos2::new(hud_left, hud_bottom - hud_h),
                        Pos2::new(hud_right, hud_bottom),
                    );
                    let hud_bg = Color32::from_rgba_unmultiplied(
                        p.header.r(),
                        p.header.g(),
                        p.header.b(),
                        if p.dark { 228 } else { 238 },
                    );
                    let active_ink = p.ink_on(p.accent, hud_bg);
                    let _ = ui.scope_builder(
                        egui::UiBuilder::new()
                            .id_salt(("plugin-img-hud", &self.renderer_id))
                            .max_rect(hud_max)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                        |ui| {
                            ui.set_clip_rect(viewport.intersect(ui.clip_rect()));
                            egui::Frame::new()
                                .fill(hud_bg)
                                .stroke(Stroke::new(0.95_f32, p.border))
                                .corner_radius(egui::CornerRadius::same(13))
                                .inner_margin(egui::Margin::symmetric(8, 2))
                                .show(ui, |ui| {
                                    ui.set_height(22.0_f32);
                                    ui.spacing_mut().item_spacing.x = 3.0_f32;
                                    ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 1.0_f32);
                                    ui.spacing_mut().interact_size.y = 20.0_f32;
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                design::medium("−", 11.5_f32).color(p.text),
                                            )
                                            .small()
                                            .frame(false),
                                        )
                                        .clicked()
                                    {
                                        *fit = false;
                                        *zoom = (*zoom / 1.25).clamp(0.1, 8.0);
                                    }
                                    let pct_lbl = if *fit {
                                        "100%".to_owned()
                                    } else {
                                        format!("{}%", (*zoom * 100.0_f32).round() as i32)
                                    };
                                    let is_100 = !*fit && (*zoom - 1.0).abs() < 0.01;
                                    let pct_rt = if is_100 {
                                        design::mono_bold(pct_lbl, 10.5_f32).color(active_ink)
                                    } else {
                                        RichText::new(pct_lbl)
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(p.text)
                                    };
                                    if ui
                                        .add(
                                            egui::Button::new(pct_rt)
                                                .small()
                                                .frame(false),
                                        )
                                        .on_hover_text("Reset to 100%")
                                        .clicked()
                                    {
                                        *fit = false;
                                        *zoom = 1.0;
                                    }
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                design::medium("+", 11.5_f32).color(p.text),
                                            )
                                            .small()
                                            .frame(false),
                                        )
                                        .clicked()
                                    {
                                        *fit = false;
                                        *zoom = (*zoom * 1.25).clamp(0.1, 8.0);
                                    }
                                    ui.label(RichText::new("·").size(11.0_f32).color(p.muted));
                                    if ui
                                        .add(
                                            egui::Button::new(if *fit {
                                                design::semibold("Fit", 11.0_f32).color(active_ink)
                                            } else {
                                                design::medium("Fit", 11.0_f32).color(p.text)
                                            })
                                            .small()
                                            .frame(false),
                                        )
                                        .clicked()
                                    {
                                        *fit = true;
                                    }
                                });
                        },
                    );
                }
            }
        }
    }
}

fn is_compressed_audio_probe(probe: &FileProbe) -> bool {
    let mime = probe
        .declared_mime
        .split(';')
        .next()
        .map(str::trim)
        .unwrap_or("");
    let fmt = probe.format_id.as_str();
    let ext = probe.ext.as_str();
    // PCM WAV and Standard MIDI have dedicated zero-subprocess Rust renderers.
    if fmt.eq_ignore_ascii_case("wav")
        || fmt.eq_ignore_ascii_case("mid")
        || fmt.eq_ignore_ascii_case("midi")
    {
        return false;
    }
    matches!(
        fmt.to_ascii_lowercase().as_str(),
        "mp3" | "m4a" | "aac" | "ogg" | "oga" | "opus" | "flac" | "aif" | "aiff" | "wma" | "ac3"
    ) || matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp3" | "m4a" | "aac" | "ogg" | "oga" | "opus" | "flac" | "aif" | "aiff" | "wma" | "ac3"
    ) || (starts_with_ascii_ignore_case(mime, "audio/")
        && !mime.eq_ignore_ascii_case("audio/wav")
        && !mime.eq_ignore_ascii_case("audio/x-wav")
        && !mime.eq_ignore_ascii_case("audio/wave")
        && !mime.eq_ignore_ascii_case("audio/vnd.wave")
        && !mime.eq_ignore_ascii_case("audio/midi")
        && !mime.eq_ignore_ascii_case("audio/x-midi")
        && !mime.eq_ignore_ascii_case("audio/mid"))
}

fn is_video_container_probe(probe: &FileProbe) -> bool {
    if is_compressed_audio_probe(probe)
        || probe.format_id.eq_ignore_ascii_case("wav")
        || probe.format_id.eq_ignore_ascii_case("mid")
        || probe.format_id.eq_ignore_ascii_case("midi")
    {
        return false;
    }
    matches!(
        probe.format_id.to_ascii_lowercase().as_str(),
        "mp4" | "webm" | "mkv" | "mov" | "avi" | "m4v" | "mpeg" | "mpg" | "ogv" | "vob" | "wmv" | "flv"
    ) || matches!(
        probe.ext.to_ascii_lowercase().as_str(),
        "mp4" | "webm" | "mkv" | "mov" | "avi" | "m4v" | "mpeg" | "mpg" | "ogv" | "vob" | "wmv" | "flv"
    )
}

/// Built-in host adapter that decodes compressed audio (`.mp3`, `.m4a`, `.aac`,
/// `.ogg`, `.flac`, `.opus`, etc.) and audio-only or audio-bearing media containers
/// (`.mp4`, `.mov`, `.webm`, `.mkv`) via `ffmpeg` into the native interactive
/// `sound_view::Wave` waveform + RMS + 64-bin FFT spectrum analyzer.
pub struct FfmpegAudioWaveRenderer {
    ffmpeg_path: OnceLock<Option<PathBuf>>,
    descriptor: RendererDescriptor,
}

impl FfmpegAudioWaveRenderer {
    fn make_descriptor() -> RendererDescriptor {
        RendererDescriptor::builtin(
            "builtin.ffmpeg_audio_wave",
            "Waveform",
            RendererGroup::Visual,
            90,
            Some(MAX_VIDEO_INPUT_BYTES),
            true,
            "Interactive waveform, RMS envelope, and 64-bin FFT spectrum decoded via ffmpeg",
        )
    }

    pub fn lazy() -> Self {
        Self {
            ffmpeg_path: OnceLock::new(),
            descriptor: Self::make_descriptor(),
        }
    }

    fn resolved_ffmpeg(&self) -> Option<&Path> {
        self.ffmpeg_path
            .get_or_init(|| resolve_executable("ffmpeg").ok())
            .as_deref()
    }
}

impl FileRenderer for FfmpegAudioWaveRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, profile: RenderProfile) -> Option<i16> {
        if self.ffmpeg_path.get().is_some_and(Option::is_none) {
            return None;
        }
        if probe.size > MAX_VIDEO_INPUT_BYTES {
            return None;
        }
        if is_compressed_audio_probe(probe) {
            return self.resolved_ffmpeg().is_some().then_some(90);
        }
        if is_video_container_probe(probe) {
            let cached = cached_media_probe_info(&probe.filename, probe.size)
                .map(|info| info.stream_kind());
            match cached {
                Some(MediaStreamKind::VideoOnly | MediaStreamKind::Neither) => return None,
                Some(MediaStreamKind::AudioOnly) => {
                    return self.resolved_ffmpeg().is_some().then_some(88);
                }
                Some(MediaStreamKind::VideoAndAudio) | None => {
                    if matches!(profile, RenderProfile::InlineBounded { .. }) {
                        return None;
                    }
                    return self.resolved_ffmpeg().is_some().then_some(82);
                }
            }
        }
        None
    }

    fn runs_external_process(&self) -> bool {
        true
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let Some(ffmpeg_path) = self.resolved_ffmpeg() else {
            return Err("ffmpeg was not found on PATH.".into());
        };
        let builder = match PCM_WAVE_VIEW_BUILDER.get().copied() {
            Some(b) => b,
            None => {
                let _ = RendererRegistry::standard();
                PCM_WAVE_VIEW_BUILDER
                    .get()
                    .copied()
                    .ok_or_else(|| "Native audio waveform viewer is unavailable.".to_owned())?
            }
        };

        let stage = tempfile::Builder::new()
            .prefix("personas-audio-")
            .tempdir()
            .map_err(|e| format!("Could not create ffmpeg audio staging directory: {e}"))?;

        let source_path = if let Some(path) = &input.path {
            ai_personas::platform::canonicalize(path).unwrap_or_else(|_| path.clone())
        } else if let Some(buf) = &input.bytes {
            if (buf.len() as u64) > MAX_VIDEO_STAGED_BYTES {
                return Err(format!(
                    "In-memory media exceeds ffmpeg staging limit ({} bytes).",
                    MAX_VIDEO_STAGED_BYTES
                ));
            }
            let staged = stage.path().join(sanitized_input_filename(&input.probe.ext));
            std::fs::write(&staged, &**buf)
                .map_err(|e| format!("Could not stage audio input for ffmpeg: {e}"))?;
            staged
        } else {
            return Err("No file path or byte buffer available.".into());
        };

        let is_video_container = is_video_container_probe(&input.probe);
        let probed = probe_media_info(&source_path, stage.path());
        let info = if let Some(fresh) = probed {
            record_media_probe_info(&input.probe.filename, input.probe.size, fresh.clone());
            if is_video_container && !fresh.has_audio {
                return Err("This media container has no audio stream.".into());
            }
            fresh
        } else {
            cached_media_probe_info(&input.probe.filename, input.probe.size).unwrap_or_default()
        };

        let (decode_rate, decode_channels, estimated_frames) = choose_audio_decode_params(&info);
        let format_tag = audio_format_tag_from_probe(&input.probe, &info);
        let audio_meta = info.audio_source_meta(&format_tag, is_video_container);

        stream_ffmpeg_audio_wave(
            ffmpeg_path,
            &source_path,
            stage.path(),
            decode_rate,
            decode_channels,
            estimated_frames,
            audio_meta,
            builder,
            Duration::from_secs(30),
        )
    }
}

fn audio_format_tag_from_probe(probe: &FileProbe, info: &MediaProbeInfo) -> String {
    if probe.ext.eq_ignore_ascii_case("opus")
        || info
            .audio_codec
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("opus"))
            && probe.format_id.eq_ignore_ascii_case("ogg")
    {
        return "OPUS".to_owned();
    }
    if probe.ext.eq_ignore_ascii_case("webm") && probe.format_id.eq_ignore_ascii_case("mkv") {
        return "WEBM".to_owned();
    }
    let tag = probe.presentation.tag.trim();
    if !tag.is_empty() && !matches!(tag, "FILE" | "BIN") {
        return tag.to_owned();
    }
    if !probe.format_id.is_empty() {
        return probe.format_id.to_ascii_uppercase();
    }
    if !probe.ext.is_empty() {
        return probe.ext.to_ascii_uppercase();
    }
    "AUDIO".to_owned()
}

#[allow(clippy::too_many_arguments)]
fn stream_ffmpeg_audio_wave(
    ffmpeg_path: &Path,
    source_path: &Path,
    sandbox_dir: &Path,
    decode_rate: u32,
    decode_channels: u16,
    estimated_frames: u64,
    audio_meta: AudioSourceMeta,
    builder: WaveFromPcmReaderFn,
    timeout: Duration,
) -> Result<Box<dyn RenderedView>, String> {
    let cancel_flag = active_plugin_cancel_flag();
    let check_cancelled = || {
        cancel_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    };
    if check_cancelled() {
        return Err("Audio waveform decoding cancelled.".into());
    }

    let rate_str = decode_rate.to_string();
    let ch_str = decode_channels.to_string();
    let mut command = Command::new(ffmpeg_path);
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-protocol_whitelist",
            "file,pipe",
            "-i",
        ])
        .arg(source_path)
        .args([
            "-vn",
            "-sn",
            "-dn",
            "-map",
            "0:a:0",
            "-f",
            "s16le",
            "-acodec",
            "pcm_s16le",
            "-ar",
            &rate_str,
            "-ac",
            &ch_str,
            "pipe:1",
        ])
        .current_dir(sandbox_dir);
    ai_personas::platform::apply_clean_env(&mut command, sandbox_dir, false);
    command
        .env("PATH", minimal_safe_path())
        .env("XDG_CACHE_HOME", sandbox_dir)
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    ai_personas::platform::configure_no_window(&mut command);
    ai_personas::platform::configure_process_group(&mut command);

    #[cfg(target_os = "linux")]
    deny_network(&mut command);

    let mut child = command
        .spawn()
        .map_err(|e| format!("Could not start ffmpeg audio decoder: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg audio stdout pipe unavailable.".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "ffmpeg audio stderr pipe unavailable.".to_owned())?;

    let child_slot = Arc::new(Mutex::new(Some(child)));
    let done = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let cancelled_hit = Arc::new(AtomicBool::new(false));
    let deadline = Instant::now() + timeout;

    let frame_bytes = u64::from(decode_channels).saturating_mul(2);
    let max_pcm_bytes = MAX_DECODED_PCM_FRAMES.saturating_mul(frame_bytes);
    let mut capped_stdout = CappedPcmReader::new(stdout, max_pcm_bytes);
    let capped_flag = capped_stdout.capped_flag();
    let check_capped = || capped_flag.load(Ordering::Acquire);

    let (wave_res, err_bytes) = std::thread::scope(|threads| {
        let err_handle = threads.spawn(move || drain_tail(stderr, MAX_PLUGIN_DIAGNOSTIC_BYTES));

        let wd_child = Arc::clone(&child_slot);
        let wd_done = Arc::clone(&done);
        let wd_timed_out = Arc::clone(&timed_out);
        let wd_cancelled = Arc::clone(&cancelled_hit);
        let wd_cancel_flag = cancel_flag.clone();
        let watchdog = threads.spawn(move || {
            let mut poll_ms = 5u64;
            while !wd_done.load(Ordering::Acquire) {
                let is_canc = wd_cancel_flag
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed));
                let now = Instant::now();
                if is_canc || now >= deadline {
                    if is_canc {
                        wd_cancelled.store(true, Ordering::Release);
                    } else {
                        wd_timed_out.store(true, Ordering::Release);
                    }
                    if let Some(mut c) = wd_child
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        kill_child_group(&mut c);
                    }
                    break;
                }
                let wait = Duration::from_millis(poll_ms)
                    .min(deadline.saturating_duration_since(now));
                std::thread::sleep(wait);
                poll_ms = (poll_ms * 2).min(40);
            }
        });

        let res = builder(
            &mut capped_stdout,
            decode_rate,
            decode_channels,
            estimated_frames,
            audio_meta,
            "builtin.ffmpeg_audio_wave",
            "Waveform",
            &check_cancelled,
            &check_capped,
        );
        let hit_cap = capped_stdout.was_capped();
        drop(capped_stdout);
        done.store(true, Ordering::Release);

        if hit_cap || res.is_err() {
            if let Some(mut c) = child_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                kill_child_group(&mut c);
            }
        }

        let _ = watchdog.join();
        let err_bytes = err_handle
            .join()
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        (res, err_bytes)
    });

    let remaining_child = child_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let exit_status = remaining_child.and_then(|mut c| c.wait().ok());

    if cancelled_hit.load(Ordering::Acquire) || check_cancelled() {
        return Err("Audio waveform decoding cancelled.".into());
    }
    if timed_out.load(Ordering::Acquire) {
        return Err(format!(
            "ffmpeg audio decoding timed out after {}s.",
            timeout.as_secs()
        ));
    }

    if let Some(status) = exit_status {
        if !status.success() {
            let diag = String::from_utf8_lossy(&err_bytes).trim().to_owned();
            return Err(if diag.is_empty() {
                format!("ffmpeg audio decoding exited with {status}.")
            } else {
                format!("ffmpeg audio decoding failed: {diag}")
            });
        }
    }
    wave_res
}

#[derive(Clone, PartialEq, Eq)]
enum VideoCacheKey {
    File {
        path: PathBuf,
        len: u64,
        modified: SystemTime,
    },
    Memory {
        len: usize,
        sha256: [u8; 32],
    },
}

#[derive(Clone)]
struct CachedContactSheet {
    image: Arc<egui::ColorImage>,
    source_dims: (u32, u32),
    meta: VideoProbeMeta,
}

/// Automatic built-in host adapter that renders a 2×2 video contact-sheet PNG
/// via `ffmpeg` into the studio `ImageCanvas` when `ffmpeg` is available on `PATH`.
pub struct FfmpegVideoContactSheetRenderer {
    ffmpeg_path: OnceLock<Option<PathBuf>>,
    descriptor: RendererDescriptor,
    cache: Mutex<VecDeque<(VideoCacheKey, CachedContactSheet)>>,
}

impl FfmpegVideoContactSheetRenderer {
    fn make_descriptor() -> RendererDescriptor {
        RendererDescriptor::builtin(
            "builtin.ffmpeg_contact_sheet",
            "Contact Sheet",
            RendererGroup::Visual,
            84,
            Some(MAX_VIDEO_INPUT_BYTES),
            false,
            "2×2 video contact-sheet preview generated locally via ffmpeg",
        )
    }

    pub fn lazy() -> Self {
        Self {
            ffmpeg_path: OnceLock::new(),
            descriptor: Self::make_descriptor(),
            cache: Mutex::new(VecDeque::with_capacity(FFMPEG_SHEET_CACHE_CAP)),
        }
    }

    fn resolved_ffmpeg(&self) -> Option<&Path> {
        self.ffmpeg_path
            .get_or_init(|| resolve_executable("ffmpeg").ok())
            .as_deref()
    }

    fn lookup_cache(&self, key: &VideoCacheKey) -> Option<CachedContactSheet> {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let idx = guard.iter().position(|(k, _)| k == key)?;
        let entry = guard.remove(idx)?;
        let result = entry.1.clone();
        guard.push_back(entry);
        Some(result)
    }

    fn store_cache(&self, key: VideoCacheKey, value: CachedContactSheet) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(idx) = guard.iter().position(|(k, _)| k == &key) {
            guard.remove(idx);
        } else if guard.len() >= FFMPEG_SHEET_CACHE_CAP {
            guard.pop_front();
        }
        guard.push_back((key, value));
    }
}

impl FileRenderer for FfmpegVideoContactSheetRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, profile: RenderProfile) -> Option<i16> {
        if self.ffmpeg_path.get().is_some_and(Option::is_none) {
            return None;
        }
        if matches!(profile, RenderProfile::InlineBounded { .. }) {
            return None;
        }
        if probe.size > MAX_VIDEO_INPUT_BYTES {
            return None;
        }
        if is_compressed_audio_probe(probe)
            || probe.format_id.eq_ignore_ascii_case("wav")
            || probe.format_id.eq_ignore_ascii_case("mid")
            || probe.format_id.eq_ignore_ascii_case("midi")
        {
            return None;
        }
        if matches!(
            cached_media_probe_info(&probe.filename, probe.size).map(|info| info.stream_kind()),
            Some(MediaStreamKind::AudioOnly | MediaStreamKind::Neither)
        ) {
            return None;
        }
        if matches!(
            probe.format_id.to_ascii_lowercase().as_str(),
            "mp4" | "webm" | "mkv" | "mov" | "avi" | "m4v"
        ) || matches!(
            probe.ext.to_ascii_lowercase().as_str(),
            "mp4" | "webm" | "mkv" | "mov" | "avi" | "m4v"
        ) {
            return self.resolved_ffmpeg().is_some().then_some(84);
        }
        None
    }

    fn runs_external_process(&self) -> bool {
        true
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let Some(ffmpeg_path) = self.resolved_ffmpeg() else {
            return Err("ffmpeg was not found on PATH.".into());
        };

        let (canonical_path, cache_key) = if let Some(path) = &input.path {
            let canonical =
                ai_personas::platform::canonicalize(path).unwrap_or_else(|_| path.clone());
            let key = std::fs::metadata(&canonical).ok().and_then(|m| {
                Some(VideoCacheKey::File {
                    path: canonical.clone(),
                    len: m.len(),
                    modified: m.modified().ok()?,
                })
            });
            (Some(canonical), key)
        } else if let Some(buf) = &input.bytes {
            if (buf.len() as u64) > MAX_VIDEO_STAGED_BYTES {
                return Err(format!(
                    "In-memory video exceeds ffmpeg staging limit ({} bytes).",
                    MAX_VIDEO_STAGED_BYTES
                ));
            }
            let key = (buf.len() <= FFMPEG_MEM_HASH_CAP).then(|| VideoCacheKey::Memory {
                len: buf.len(),
                sha256: Sha256::digest(buf).into(),
            });
            (None, key)
        } else {
            return Err("No file path or byte buffer available.".into());
        };

        if let Some(ref key) = cache_key {
            if let Some(cached) = self.lookup_cache(key) {
                return Ok(Box::new(build_contact_sheet_view(
                    cached.image,
                    cached.source_dims,
                    &cached.meta,
                    input.probe.presentation.tag,
                    &input.display_name,
                )));
            }
        }

        let stage = tempfile::Builder::new()
            .prefix("personas-ffmpeg-")
            .tempdir()
            .map_err(|e| format!("Could not create ffmpeg sandbox directory: {e}"))?;

        let source_path = if let Some(canonical) = canonical_path {
            canonical
        } else if let Some(buf) = &input.bytes {
            let staged = stage.path().join(sanitized_input_filename(&input.probe.ext));
            std::fs::write(&staged, &**buf)
                .map_err(|e| format!("Could not stage video input for ffmpeg: {e}"))?;
            staged
        } else {
            return Err("No file path or byte buffer available.".into());
        };

        let probed = probe_media_info(&source_path, stage.path());
        let meta = if let Some(info) = probed {
            record_media_probe_info(&input.probe.filename, input.probe.size, info.clone());
            if !info.has_video {
                return Err(if info.has_audio {
                    "Audio-only media container (no video stream).".into()
                } else {
                    "No video stream found in this media container.".into()
                });
            }
            info.video_meta()
        } else {
            VideoProbeMeta::default()
        };
        let output_path = stage.path().join("contact_sheet.png");
        let input_str = source_path.to_string_lossy().into_owned();
        let output_str = output_path.to_string_lossy().into_owned();
        let empty_env: [String; 0] = [];

        let mut produced = false;
        if let Some(duration) = meta.duration_secs.filter(|d| d.is_finite() && *d >= 1.5) {
            let t0 = duration * 0.12;
            let t1 = duration * 0.37;
            let t2 = duration * 0.62;
            let t3 = duration * 0.87;
            let filter_graph = concat!(
                "[0:v]scale=480:270:force_original_aspect_ratio=decrease,",
                "pad=486:276:(ow-iw)/2:(oh-ih)/2:color=#1b1d1f[v0];",
                "[1:v]scale=480:270:force_original_aspect_ratio=decrease,",
                "pad=486:276:(ow-iw)/2:(oh-ih)/2:color=#1b1d1f[v1];",
                "[2:v]scale=480:270:force_original_aspect_ratio=decrease,",
                "pad=486:276:(ow-iw)/2:(oh-ih)/2:color=#1b1d1f[v2];",
                "[3:v]scale=480:270:force_original_aspect_ratio=decrease,",
                "pad=486:276:(ow-iw)/2:(oh-ih)/2:color=#1b1d1f[v3];",
                "[v0][v1]hstack=inputs=2[top];",
                "[v2][v3]hstack=inputs=2[bot];",
                "[top][bot]vstack=inputs=2[out]"
            );
            let args: Vec<String> = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-nostdin".into(),
                "-y".into(),
                "-protocol_whitelist".into(),
                "file".into(),
                "-ss".into(),
                format!("{t0:.3}"),
                "-i".into(),
                input_str.clone(),
                "-ss".into(),
                format!("{t1:.3}"),
                "-i".into(),
                input_str.clone(),
                "-ss".into(),
                format!("{t2:.3}"),
                "-i".into(),
                input_str.clone(),
                "-ss".into(),
                format!("{t3:.3}"),
                "-i".into(),
                input_str.clone(),
                "-filter_complex".into(),
                filter_graph.into(),
                "-map".into(),
                "[out]".into(),
                "-frames:v".into(),
                "1".into(),
                "-f".into(),
                "image2".into(),
                output_str.clone(),
            ];
            if run_sandboxed_plugin(
                ffmpeg_path,
                &args,
                stage.path(),
                Duration::from_secs(25),
                "ffmpeg contact sheet",
                false,
                &empty_env,
            )
            .is_ok()
                && std::fs::symlink_metadata(&output_path).is_ok_and(|m| {
                    m.is_file() && !ai_personas::platform::is_reparse_or_symlink(&m)
                })
            {
                produced = true;
            }
        }

        if !produced {
            let fallback_args: Vec<String> = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-nostdin".into(),
                "-y".into(),
                "-protocol_whitelist".into(),
                "file".into(),
                "-i".into(),
                input_str,
                "-vf".into(),
                "scale=480:270:force_original_aspect_ratio=decrease,pad=480:270:(ow-iw)/2:(oh-ih)/2:color=#1b1d1f,tile=2x2:padding=6:margin=6:color=#1b1d1f".into(),
                "-frames:v".into(),
                "1".into(),
                "-f".into(),
                "image2".into(),
                output_str,
            ];
            run_sandboxed_plugin(
                ffmpeg_path,
                &fallback_args,
                stage.path(),
                Duration::from_secs(25),
                "ffmpeg contact sheet",
                false,
                &empty_env,
            )?;
        }

        let png_bytes = read_file_capped(&output_path, MAX_PLUGIN_OUTPUT_BYTES)?;
        let mut dim_reader =
            image::ImageReader::with_format(Cursor::new(&png_bytes), image::ImageFormat::Png);
        dim_reader.limits(plugin_image_limits());
        let (pw, ph) = dim_reader
            .into_dimensions()
            .map_err(|e| format!("ffmpeg produced invalid PNG contact sheet: {e}"))?;
        if pw > MAX_RASTER_DIM
            || ph > MAX_RASTER_DIM
            || u64::from(pw).saturating_mul(u64::from(ph)) > MAX_RASTER_PIXELS
        {
            return Err(format!(
                "Contact-sheet dimensions {pw} × {ph} px exceed preview budget."
            ));
        }
        let mut dec_reader =
            image::ImageReader::with_format(Cursor::new(&png_bytes), image::ImageFormat::Png);
        dec_reader.limits(plugin_image_limits());
        let decoded = dec_reader
            .decode()
            .map_err(|e| format!("ffmpeg produced invalid PNG contact sheet: {e}"))?;
        let w = decoded.width().max(1);
        let h = decoded.height().max(1);
        let rgba = decoded.into_rgba8();
        let color_image = Arc::new(egui::ColorImage::from_rgba_unmultiplied(
            [rgba.width() as usize, rgba.height() as usize],
            rgba.as_raw(),
        ));

        if let Some(key) = cache_key {
            self.store_cache(
                key,
                CachedContactSheet {
                    image: Arc::clone(&color_image),
                    source_dims: (w, h),
                    meta: meta.clone(),
                },
            );
        }

        Ok(Box::new(build_contact_sheet_view(
            color_image,
            (w, h),
            &meta,
            input.probe.presentation.tag,
            &input.display_name,
        )))
    }
}

fn build_contact_sheet_view(
    color_image: Arc<egui::ColorImage>,
    source_dims: (u32, u32),
    meta: &VideoProbeMeta,
    format_tag: &'static str,
    display_name: &str,
) -> FfmpegContactSheetView {
    let (w, h) = source_dims;
    let mut chips = Vec::with_capacity(6);
    chips.push(MetadataChip::tinted("2×2 Sheet", theme::BLUE));
    chips.push(MetadataChip::plain(format_tag));
    if let Some((vw, vh)) = meta.dimensions {
        chips.push(MetadataChip::plain(format!("{vw} × {vh}")));
    }
    if let Some(dur) = meta.duration_secs {
        chips.push(MetadataChip::plain(format_video_duration(dur)));
    }
    if let Some(codec) = &meta.codec {
        chips.push(MetadataChip::plain(codec.to_ascii_uppercase()));
    }
    chips.push(MetadataChip::plain(format!("Sheet {w} × {h} px")));

    let mut summary = format!("{display_name} · Video 2×2 contact sheet");
    if let Some((vw, vh)) = meta.dimensions {
        let _ = write!(summary, " · {vw}×{vh}");
    }
    if let Some(dur) = meta.duration_secs {
        let _ = write!(summary, " · {}", format_video_duration(dur));
    }
    if let Some(codec) = &meta.codec {
        let _ = write!(summary, " · {}", codec.to_ascii_uppercase());
    }

    let tex_id = NEXT_VIDEO_TEX_ID.fetch_add(1, Ordering::Relaxed);
    FfmpegContactSheetView {
        tex_name: format!("ffmpeg-contact-sheet-{tex_id}"),
        pending: Some(color_image),
        texture: None,
        canvas: ImageCanvasState::with_backdrop(ImageBackdrop::Dark),
        source_dims,
        chips,
        copy_payload: summary,
    }
}

#[derive(Clone, Default)]
struct VideoProbeMeta {
    duration_secs: Option<f64>,
    dimensions: Option<(u32, u32)>,
    codec: Option<String>,
}

fn probe_media_info(source: &Path, sandbox_dir: &Path) -> Option<MediaProbeInfo> {
    let ffprobe = resolve_executable("ffprobe").ok()?;
    let args: Vec<String> = vec![
        "-v".into(),
        "error".into(),
        "-protocol_whitelist".into(),
        "file".into(),
        "-show_entries".into(),
        "stream=codec_type,codec_name,sample_rate,channels,bit_rate,width,height,duration:stream_disposition=attached_pic:format=duration,bit_rate".into(),
        "-of".into(),
        "json".into(),
        "-i".into(),
        source.to_string_lossy().into_owned(),
    ];
    let empty_env: [String; 0] = [];
    let stdout = run_sandboxed_plugin(
        &ffprobe,
        &args,
        sandbox_dir,
        Duration::from_secs(5),
        "ffprobe",
        true,
        &empty_env,
    )
    .ok()?;
    parse_ffprobe_json(&stdout)
}

pub(crate) fn probe_media_file(
    path: &Path,
    filename: &str,
    size: u64,
) -> Option<MediaProbeInfo> {
    if let Some(cached) = cached_media_probe_info(filename, size) {
        return Some(cached);
    }
    let stage = tempfile::Builder::new()
        .prefix("personas-ffprobe-")
        .tempdir()
        .ok()?;
    let canonical =
        ai_personas::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let info = probe_media_info(&canonical, stage.path())?;
    record_media_probe_info(filename, size, info.clone());
    Some(info)
}

fn format_video_duration(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let hours = total / 3600;
    let mins = (total % 3600) / 60;
    let rem = total % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem:02}")
    } else {
        format!("{mins}:{rem:02}")
    }
}

struct FfmpegContactSheetView {
    tex_name: String,
    pending: Option<Arc<egui::ColorImage>>,
    texture: Option<egui::TextureHandle>,
    canvas: ImageCanvasState,
    source_dims: (u32, u32),
    chips: Vec<MetadataChip>,
    copy_payload: String,
}

impl RenderedView for FfmpegContactSheetView {
    fn renderer_id(&self) -> &str {
        "builtin.ffmpeg_contact_sheet"
    }

    fn label(&self) -> &str {
        "Contact Sheet"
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
                self.canvas.reset();
                self.canvas.reset_orientation();
            }
            ViewCommand::Copy => {
                ctx.copy_text(self.copy_payload.clone());
            }
            ViewCommand::Find(_) | ViewCommand::ToggleWrap => {}
        }
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        self.chips.clone()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _actions: &mut Vec<ShellAction>) {
        if self.texture.is_none() {
            if let Some(img) = self.pending.take() {
                self.texture = Some(ui.ctx().load_texture(
                    self.tex_name.clone(),
                    egui::ImageData::Color(img),
                    page_view::SAMPLING,
                ));
            }
        }
        if let Some(tex) = &self.texture {
            visual::show(ui, tex, &mut self.canvas, Some(self.source_dims));
        } else {
            ui.weak("No contact-sheet image available.");
        }
    }
}

fn format_compact_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{:.2} MiB", bytes as f64 / MIB)
    }
}
