//! Inline SVG/data-URI texture cache and workspace-local image URI resolution.
use super::{cached_markdown_events, content_digest, MarkdownStyle};
use crate::desktop::theme;
use eframe::egui::{self, Color32, Stroke, Ui};
use pulldown_cmark::{Event, Tag};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

const MAX_TRACKED_LOCAL_IMAGE_URIS: usize = 512;
const MAX_LOCAL_IMAGE_RESOLVE_CACHE_ENTRIES: usize = 512;
const MAX_INLINE_TEXTURE_CACHE_ENTRIES: usize = 32;
const INLINE_TEX_CACHE_MAX_BYTES: usize = 24 * 1024 * 1024;
pub(super) const MAX_INLINE_SVG_BYTES: usize = 256 * 1024;
const MAX_DATA_URI_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_DATA_URI_IMAGE_PIXELS: u64 = 16_777_216;
const MAX_DATA_URI_IMAGE_SIDE: u32 = 1600;

fn local_image_uris() -> &'static Mutex<VecDeque<String>> {
    static URIS: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();
    URIS.get_or_init(|| Mutex::new(VecDeque::new()))
}

#[derive(Default)]
struct LocalImageResolveCache {
    order: VecDeque<(std::path::PathBuf, String)>,
    entries: HashMap<(std::path::PathBuf, String), Option<String>>,
}

fn local_image_resolve_cache() -> &'static Mutex<LocalImageResolveCache> {
    static CACHE: OnceLock<Mutex<LocalImageResolveCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LocalImageResolveCache::default()))
}

fn has_explicit_uri_scheme(target: &str) -> bool {
    let before_slash = target.split(['/', '\\', '?', '#']).next().unwrap_or("");
    before_slash.contains(':') || url::Url::parse(target).is_ok()
}

fn resolve_local_image_uri_uncached(base: &std::path::Path, trimmed: &str) -> Option<String> {
    let canon_base = std::fs::canonicalize(base).ok()?;
    let base_url = url::Url::from_directory_path(&canon_base).ok()?;
    let resolved = base_url.join(trimmed).ok()?;
    if resolved.scheme() != "file" {
        return None;
    }
    let candidate = resolved.to_file_path().ok()?;
    let canon_target = std::fs::canonicalize(&candidate).ok()?;
    if !canon_target.starts_with(&canon_base) || !canon_target.is_file() {
        return None;
    }
    url::Url::from_file_path(&canon_target)
        .ok()
        .map(|u| u.to_string())
}

pub(super) fn resolve_local_image_uri(base: &std::path::Path, target: &str) -> Option<String> {
    let trimmed = target.trim();
    if trimmed.is_empty()
        || trimmed.bytes().any(|b| b <= 0x1F || b == 0x7F)
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || has_explicit_uri_scheme(trimmed)
    {
        return None;
    }
    let key = (base.to_path_buf(), trimmed.to_owned());
    {
        let guard = local_image_resolve_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = guard.entries.get(&key) {
            return cached.clone();
        }
    }
    let resolved = resolve_local_image_uri_uncached(base, trimmed);
    let mut guard = local_image_resolve_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !guard.entries.contains_key(&key) {
        while guard.entries.len() >= MAX_LOCAL_IMAGE_RESOLVE_CACHE_ENTRIES {
            let Some(oldest) = guard.order.pop_front() else {
                guard.entries.clear();
                break;
            };
            guard.entries.remove(&oldest);
        }
        guard.order.push_back(key.clone());
    }
    guard.entries.insert(key, resolved.clone());
    resolved
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DataImageFormat {
    Raster(image::ImageFormat),
    Svg,
}

fn parse_safe_data_image_uri(uri: &str) -> Option<(DataImageFormat, &str)> {
    let trimmed = uri.trim();
    let rest = trimmed
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("data:"))
        .map(|_| &trimmed[5..])?;
    let (meta, payload) = rest.split_once(',')?;
    let mut parts = meta.split(';');
    let mime = parts.next()?.trim();
    let is_base64 = parts.any(|param| param.trim().eq_ignore_ascii_case("base64"));
    if !is_base64 {
        return None;
    }
    let fmt = if mime.eq_ignore_ascii_case("image/png") {
        DataImageFormat::Raster(image::ImageFormat::Png)
    } else if mime.eq_ignore_ascii_case("image/jpeg") || mime.eq_ignore_ascii_case("image/jpg") {
        DataImageFormat::Raster(image::ImageFormat::Jpeg)
    } else if mime.eq_ignore_ascii_case("image/gif") {
        DataImageFormat::Raster(image::ImageFormat::Gif)
    } else if mime.eq_ignore_ascii_case("image/webp") {
        DataImageFormat::Raster(image::ImageFormat::WebP)
    } else if mime.eq_ignore_ascii_case("image/svg+xml") {
        DataImageFormat::Svg
    } else {
        return None;
    };
    Some((fmt, payload))
}

pub(super) fn is_safe_data_image_uri(uri: &str) -> bool {
    parse_safe_data_image_uri(uri).is_some()
}

#[derive(Clone)]
enum CachedTextureValue {
    Ok {
        texture: egui::TextureHandle,
        natural_size: [u32; 2],
        is_svg: bool,
    },
    Err,
}

#[derive(Clone)]
struct InlineTextureEntry {
    value: CachedTextureValue,
    bytes: usize,
    stamp: u64,
}

const MAX_DATA_URI_PTR_CACHE_ENTRIES: usize = 32;

/// O(1) sampled fingerprint over 16 windows + length used solely to validate
/// steady-state `(ptr, len)` data-URI key hits without re-hashing multi-MB
/// base64 strings every frame.
fn sampled_data_uri_fp(uri: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let bytes = uri.as_bytes();
    let len = bytes.len();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    len.hash(&mut h);
    if len <= 1024 {
        bytes.hash(&mut h);
        return h.finish();
    }
    bytes[..64].hash(&mut h);
    bytes[len - 64..].hash(&mut h);
    let inner = len - 128;
    for i in 1..=14 {
        let off = (64 + (inner * i) / 15).min(len - 64);
        bytes[off..off + 64].hash(&mut h);
    }
    h.finish()
}

#[derive(Clone)]
struct DataUriPtrKeyEntry {
    ptr: usize,
    len: usize,
    sample_fp: u64,
    key: (u64, usize),
}

#[derive(Clone, Default)]
struct InlineTextureCache {
    clock: u64,
    total_bytes: usize,
    entries: HashMap<(u64, usize), InlineTextureEntry>,
    ptr_keys: Vec<DataUriPtrKeyEntry>,
}

fn inline_svg_texture_cache_id() -> egui::Id {
    egui::Id::new("studio/document/inline_svg_texture_cache")
}

fn inline_data_image_texture_cache_id() -> egui::Id {
    egui::Id::new("studio/document/inline_data_image_texture_cache")
}

impl InlineTextureCache {
    fn resolve_ptr_key(&mut self, uri: &str) -> Option<(u64, usize)> {
        let ptr = uri.as_ptr() as usize;
        let len = uri.len();
        let sample_fp = sampled_data_uri_fp(uri);
        if let Some(pos) = self
            .ptr_keys
            .iter()
            .position(|e| e.ptr == ptr && e.len == len && e.sample_fp == sample_fp)
        {
            let key = self.ptr_keys[pos].key;
            if pos > 0 {
                let entry = self.ptr_keys.remove(pos);
                self.ptr_keys.insert(0, entry);
            }
            return Some(key);
        }
        None
    }

    fn remember_ptr_key(&mut self, uri: &str, key: (u64, usize)) {
        let ptr = uri.as_ptr() as usize;
        let len = uri.len();
        let sample_fp = sampled_data_uri_fp(uri);
        if let Some(pos) = self
            .ptr_keys
            .iter()
            .position(|e| e.ptr == ptr && e.len == len)
        {
            let mut entry = self.ptr_keys.remove(pos);
            entry.sample_fp = sample_fp;
            entry.key = key;
            self.ptr_keys.insert(0, entry);
            return;
        }
        while self.ptr_keys.len() >= MAX_DATA_URI_PTR_CACHE_ENTRIES {
            self.ptr_keys.pop();
        }
        self.ptr_keys.insert(
            0,
            DataUriPtrKeyEntry {
                ptr,
                len,
                sample_fp,
                key,
            },
        );
    }

    fn get(&mut self, key: (u64, usize)) -> Option<CachedTextureValue> {
        let entry = self.entries.get_mut(&key)?;
        self.clock = self.clock.wrapping_add(1);
        entry.stamp = self.clock;
        Some(entry.value.clone())
    }

    fn insert(&mut self, key: (u64, usize), value: CachedTextureValue, bytes: usize) {
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
        }
        if bytes > INLINE_TEX_CACHE_MAX_BYTES {
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_INLINE_TEXTURE_CACHE_ENTRIES
                || self.total_bytes.saturating_add(bytes) > INLINE_TEX_CACHE_MAX_BYTES)
        {
            let Some(&oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.stamp)
                .map(|(k, _)| k)
            else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            InlineTextureEntry {
                value,
                bytes,
                stamp: self.clock,
            },
        );
    }
}

pub(super) fn load_inline_svg_texture(
    ctx: &egui::Context,
    svg_source: &str,
) -> Option<(egui::TextureHandle, [u32; 2])> {
    if svg_source.is_empty() || svg_source.len() > MAX_INLINE_SVG_BYTES {
        return None;
    }
    let digest = content_digest(svg_source);
    let key = (digest, svg_source.len());
    let cached = ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<InlineTextureCache>(inline_svg_texture_cache_id())
            .get(key)
    });
    if let Some(hit) = cached {
        return match hit {
            CachedTextureValue::Ok {
                texture,
                natural_size,
                ..
            } => Some((texture, natural_size)),
            CachedTextureValue::Err => None,
        };
    }
    let decoded = ai_personas::vector_preview::render(svg_source.as_bytes(), 2.0_f32, None)
        .ok()
        .and_then(|preview| {
            let pixmap = preview.pixels;
            let (w, h) = (pixmap.width(), pixmap.height());
            if w == 0 || h == 0 {
                return None;
            }
            let image = egui::ColorImage::from_rgba_premultiplied(
                [w as usize, h as usize],
                pixmap.data(),
            );
            let tex_bytes = (w as usize).saturating_mul(h as usize).saturating_mul(4);
            let texture = ctx.load_texture(
                format!("studio-md-svg-{digest:016x}"),
                image,
                egui::TextureOptions::LINEAR,
            );
            Some((texture, [w, h], tex_bytes))
        });
    let (value, tex_bytes) = match &decoded {
        Some((texture, natural_size, tex_bytes)) => (
            CachedTextureValue::Ok {
                texture: texture.clone(),
                natural_size: *natural_size,
                is_svg: true,
            },
            *tex_bytes,
        ),
        None => (CachedTextureValue::Err, 0),
    };
    ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<InlineTextureCache>(inline_svg_texture_cache_id())
            .insert(key, value, tex_bytes);
    });
    decoded.map(|(texture, natural_size, _)| (texture, natural_size))
}

fn decode_data_uri_color_image(uri: &str) -> Option<(egui::ColorImage, [u32; 2], bool)> {
    use base64::Engine as _;
    let (fmt, payload) = parse_safe_data_image_uri(uri)?;
    let max_decoded_bytes = match fmt {
        DataImageFormat::Svg => MAX_INLINE_SVG_BYTES,
        DataImageFormat::Raster(_) => MAX_DATA_URI_IMAGE_BYTES,
    };
    let max_cleaned_bytes = max_decoded_bytes.saturating_mul(2);
    let mut cleaned = Vec::with_capacity(payload.len().min(max_cleaned_bytes));
    for b in payload.bytes().filter(|b| !b.is_ascii_whitespace()) {
        if cleaned.len() >= max_cleaned_bytes {
            return None;
        }
        cleaned.push(b);
    }
    if cleaned.is_empty() {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .ok()?;
    match fmt {
        DataImageFormat::Svg => {
            if decoded.is_empty() || decoded.len() > MAX_INLINE_SVG_BYTES {
                return None;
            }
            let preview = ai_personas::vector_preview::render(&decoded, 2.0_f32, None).ok()?;
            let pixmap = preview.pixels;
            let (w, h) = (pixmap.width(), pixmap.height());
            if w == 0 || h == 0 {
                return None;
            }
            let img = egui::ColorImage::from_rgba_premultiplied(
                [w as usize, h as usize],
                pixmap.data(),
            );
            Some((img, [w, h], true))
        }
        DataImageFormat::Raster(img_fmt) => {
            if decoded.is_empty() || decoded.len() > MAX_DATA_URI_IMAGE_BYTES {
                return None;
            }
            let make_reader = || {
                let mut r = image::ImageReader::new(std::io::Cursor::new(&decoded));
                r.set_format(img_fmt);
                let mut limits = image::Limits::default();
                limits.max_image_width = Some(4096);
                limits.max_image_height = Some(4096);
                limits.max_alloc = Some(64 * 1024 * 1024);
                r.limits(limits);
                r
            };
            let (w, h) = make_reader().into_dimensions().ok()?;
            if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_DATA_URI_IMAGE_PIXELS {
                return None;
            }
            let dynamic = make_reader().decode().ok()?;
            let display = if w.max(h) > MAX_DATA_URI_IMAGE_SIDE {
                dynamic.thumbnail(MAX_DATA_URI_IMAGE_SIDE, MAX_DATA_URI_IMAGE_SIDE)
            } else {
                dynamic
            }
            .into_rgba8();
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [display.width() as usize, display.height() as usize],
                display.as_raw(),
            );
            Some((img, [w, h], false))
        }
    }
}

pub(super) fn load_data_uri_image_texture(
    ctx: &egui::Context,
    uri: &str,
) -> Option<(egui::TextureHandle, [u32; 2], bool)> {
    if !is_safe_data_image_uri(uri) {
        return None;
    }
    let fast_hit = ctx.data_mut(|data| {
        let cache =
            data.get_temp_mut_or_default::<InlineTextureCache>(inline_data_image_texture_cache_id());
        cache
            .resolve_ptr_key(uri)
            .and_then(|key| cache.get(key))
    });
    if let Some(hit) = fast_hit {
        return match hit {
            CachedTextureValue::Ok {
                texture,
                natural_size,
                is_svg,
            } => Some((texture, natural_size, is_svg)),
            CachedTextureValue::Err => None,
        };
    }
    let digest = content_digest(uri);
    let key = (digest, uri.len());
    let cached = ctx.data_mut(|data| {
        let cache =
            data.get_temp_mut_or_default::<InlineTextureCache>(inline_data_image_texture_cache_id());
        let hit = cache.get(key);
        if hit.is_some() {
            cache.remember_ptr_key(uri, key);
        }
        hit
    });
    if let Some(hit) = cached {
        return match hit {
            CachedTextureValue::Ok {
                texture,
                natural_size,
                is_svg,
            } => Some((texture, natural_size, is_svg)),
            CachedTextureValue::Err => None,
        };
    }
    let loaded = decode_data_uri_color_image(uri).map(|(color_image, natural_size, is_svg)| {
        let [tex_w, tex_h] = color_image.size;
        let tex_bytes = tex_w.saturating_mul(tex_h).saturating_mul(4);
        let texture = ctx.load_texture(
            format!("studio-md-data-img-{digest:016x}"),
            color_image,
            egui::TextureOptions::LINEAR,
        );
        (texture, natural_size, is_svg, tex_bytes)
    });
    let (value, tex_bytes) = match &loaded {
        Some((texture, natural_size, is_svg, tex_bytes)) => (
            CachedTextureValue::Ok {
                texture: texture.clone(),
                natural_size: *natural_size,
                is_svg: *is_svg,
            },
            *tex_bytes,
        ),
        None => (CachedTextureValue::Err, 0),
    };
    ctx.data_mut(|data| {
        let cache =
            data.get_temp_mut_or_default::<InlineTextureCache>(inline_data_image_texture_cache_id());
        cache.insert(key, value, tex_bytes);
        if tex_bytes <= INLINE_TEX_CACHE_MAX_BYTES {
            cache.remember_ptr_key(uri, key);
        }
    });
    loaded.map(|(texture, natural_size, is_svg, _)| (texture, natural_size, is_svg))
}

fn resolve_local_image_uri_for_forget(base: &std::path::Path, target: &str) -> Option<String> {
    if let Some(uri) = resolve_local_image_uri(base, target) {
        return Some(uri);
    }
    let trimmed = target.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || has_explicit_uri_scheme(trimmed)
    {
        return None;
    }
    let canon_base = std::fs::canonicalize(base).ok()?;
    let base_url = url::Url::from_directory_path(&canon_base).ok()?;
    let resolved = base_url.join(trimmed).ok()?;
    if resolved.scheme() != "file" {
        return None;
    }
    let candidate = resolved.to_file_path().ok()?;
    if !candidate.starts_with(&canon_base) {
        return None;
    }
    url::Url::from_file_path(&candidate)
        .ok()
        .map(|u| u.to_string())
}

pub(super) fn record_local_image_uri(ctx: &egui::Context, uri: &str) {
    let evicted = {
        let mut guard = local_image_uris()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(pos) = guard.iter().position(|u| u == uri) {
            if let Some(existing) = guard.remove(pos) {
                guard.push_back(existing);
            }
            None
        } else {
            let evicted = if guard.len() >= MAX_TRACKED_LOCAL_IMAGE_URIS {
                guard.pop_front()
            } else {
                None
            };
            guard.push_back(uri.to_owned());
            evicted
        }
    };
    if let Some(evicted_uri) = evicted {
        ctx.forget_image(&evicted_uri);
    }
}

fn collect_markdown_image_targets(text: &str) -> Vec<String> {
    let has_md_img = text.contains("![");
    let has_html_img = text
        .as_bytes()
        .windows(4)
        .any(|w| w.eq_ignore_ascii_case(b"<img"));
    if !has_md_img && !has_html_img {
        return Vec::new();
    }
    let events = cached_markdown_events(text);
    let mut targets = Vec::new();
    for (event, _) in events.iter() {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                targets.push(dest_url.as_ref().to_owned());
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                targets.extend(super::markdown::extract_html_img_srcs(html.as_ref()));
            }
            _ => {}
        }
    }
    targets
}

/// Invalidate only the local `file://` images referenced by one workspace Markdown
/// document, leaving every other cached image across Studio untouched.
pub(crate) fn forget_local_images_for(
    ctx: &egui::Context,
    text: &str,
    base: &std::path::Path,
) {
    {
        let mut guard = local_image_resolve_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.entries.retain(|(b, _), _| b.as_path() != base);
        guard.order.retain(|(b, _)| b.as_path() != base);
    }
    let targets = collect_markdown_image_targets(text);
    if targets.is_empty() {
        return;
    }
    let mut uris = Vec::new();
    for target in &targets {
        if let Some(uri) = resolve_local_image_uri_for_forget(base, target) {
            uris.push(uri);
        }
    }
    if uris.is_empty() {
        return;
    }
    {
        let mut guard = local_image_uris()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|tracked| !uris.iter().any(|u| u == tracked));
    }
    for uri in uris {
        ctx.forget_image(&uri);
    }
}

/// Invalidate only the local `file://` images previously loaded by workspace
/// Markdown previews, leaving every other cached image across Studio untouched.
pub(crate) fn forget_local_images(ctx: &egui::Context) {
    {
        let mut guard = local_image_resolve_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.entries.clear();
        guard.order.clear();
    }
    let uris: Vec<String> = {
        let mut guard = local_image_uris()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_empty() {
            return;
        }
        std::mem::take(&mut *guard).into_iter().collect()
    };
    for uri in uris {
        ctx.forget_image(&uri);
    }
}

pub(super) fn render_svg_preview_mat(
    ui: &mut Ui,
    texture: &egui::TextureHandle,
    natural_size: [u32; 2],
    avail_w: f32,
    alt: &str,
    p: theme::Palette,
) {
    let nat_w = (natural_size[0] as f32 / 2.0_f32).max(1.0_f32);
    let nat_h = (natural_size[1] as f32 / 2.0_f32).max(1.0_f32);
    let max_w = (avail_w - 28.0_f32).max(40.0_f32);
    let max_h = 520.0_f32;
    let fit = (max_w / nat_w).min(max_h / nat_h).min(1.0_f32);
    let disp_size = egui::vec2((nat_w * fit).max(1.0_f32), (nat_h * fit).max(1.0_f32));
    let paper_mat = Color32::from_rgb(252, 250, 244);
    egui::Frame::new()
        .fill(paper_mat)
        .stroke(Stroke::new(0.75_f32, p.hairline))
        .corner_radius(4)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            let mut img = egui::Image::new(texture)
                .fit_to_exact_size(disp_size)
                .corner_radius(2.0_f32);
            if !alt.is_empty() {
                img = img.alt_text(alt);
            }
            let resp = ui.add(img);
            if !alt.is_empty() {
                resp.on_hover_text(alt);
            }
        });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_prose_image_block(
    ui: &mut Ui,
    target: &str,
    alt: &str,
    base: Option<&std::path::Path>,
    quote_depth: usize,
    details_depth: usize,
    style: MarkdownStyle,
    p: theme::Palette,
) -> bool {
    let scale = style.scale();
    let left_indent =
        (quote_depth as f32) * style.quote_indent_step() + (details_depth as f32) * 12.0_f32 * scale;
    let right_pad = (if quote_depth > 0 {
        10.0_f32 * scale
    } else {
        0.0_f32
    }) + (if details_depth > 0 {
        12.0_f32 * scale
    } else {
        0.0_f32
    });

    if let Some(uri) = base.and_then(|b| resolve_local_image_uri(b, target)) {
        record_local_image_uri(ui.ctx(), &uri);
        if left_indent > 0.0_f32 {
            let max_w = (ui.available_width() - left_indent - right_pad).max(60.0_f32);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0_f32;
                ui.add_space(left_indent);
                ui.vertical(|ui| {
                    ui.set_max_width(max_w);
                    ui.add(
                        egui::Image::new(uri)
                            .max_width(max_w)
                            .corner_radius(4.0_f32)
                            .alt_text(alt),
                    );
                });
            });
        } else {
            ui.add(
                egui::Image::new(uri)
                    .max_width(ui.available_width().max(1.0_f32))
                    .corner_radius(4.0_f32)
                    .alt_text(alt),
            );
        }
        return true;
    }

    if let Some((texture, natural_size, is_svg)) = load_data_uri_image_texture(ui.ctx(), target) {
        let paint_data_img = |ui: &mut Ui, avail_w: f32| {
            if is_svg {
                render_svg_preview_mat(ui, &texture, natural_size, avail_w, alt, p);
            } else {
                let nat_w = (natural_size[0] as f32).max(1.0_f32);
                let nat_h = (natural_size[1] as f32).max(1.0_f32);
                let max_h = 520.0_f32;
                let fit = (avail_w / nat_w).min(max_h / nat_h).min(1.0_f32);
                let disp_size =
                    egui::vec2((nat_w * fit).max(1.0_f32), (nat_h * fit).max(1.0_f32));
                let mut img = egui::Image::new(&texture)
                    .fit_to_exact_size(disp_size)
                    .corner_radius(4.0_f32);
                if !alt.is_empty() {
                    img = img.alt_text(alt);
                }
                let resp = ui.add(img);
                if !alt.is_empty() {
                    resp.on_hover_text(alt);
                }
            }
        };
        if left_indent > 0.0_f32 {
            let max_w = (ui.available_width() - left_indent - right_pad).max(60.0_f32);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0_f32;
                ui.add_space(left_indent);
                ui.vertical(|ui| {
                    ui.set_max_width(max_w);
                    paint_data_img(ui, max_w);
                });
            });
        } else {
            let avail_w = ui.available_width().max(1.0_f32);
            paint_data_img(ui, avail_w);
        }
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_texture_cache_refuses_single_oversized_entry() {
        let mut cache = InlineTextureCache::default();
        cache.insert((1, 10), CachedTextureValue::Err, 1024);
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.total_bytes, 1024);

        cache.insert((2, 20), CachedTextureValue::Err, INLINE_TEX_CACHE_MAX_BYTES + 1);
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.entries.contains_key(&(1, 10)));
        assert_eq!(cache.total_bytes, 1024);
    }

    #[test]
    fn decode_data_uri_enforces_declared_mime_without_sniffing() {
        let gif_1x1 = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
        let spoofed_png = format!("data:image/png;base64,{gif_1x1}");
        assert!(decode_data_uri_color_image(&spoofed_png).is_none());
        let real_gif = format!("data:image/gif;base64,{gif_1x1}");
        assert!(decode_data_uri_color_image(&real_gif).is_some());
    }

    #[test]
    fn collect_markdown_image_targets_finds_html_img_tags() {
        let md = "Hello <img src=\"plots/out.png\" alt=\"plot\" /> and ![md](a.jpg)";
        let targets = collect_markdown_image_targets(md);
        assert!(targets.iter().any(|t| t == "plots/out.png"));
        assert!(targets.iter().any(|t| t == "a.jpg"));
    }
}
