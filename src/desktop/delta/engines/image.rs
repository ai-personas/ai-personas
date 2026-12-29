//! Image and SVG thumbnail decoding and pixel-heatmap visual delta engine.

use super::super::{DefaultInspectMode, DeltaResult, DeltaVisual, ImageDeltaData};
use super::{
    binary_summary_result, finish_result, make_preview_payload, media_base_lc,
    DeltaComputeContext, DeltaEngine, CHIP_ADD, CHIP_INFO, CHIP_MOD, CHIP_MUTED,
};
use crate::desktop::renderers::probe::FileProbe;
use eframe::egui::{Color32, ColorImage};
use std::io::Cursor;
use std::sync::Arc;

const CAP_IMAGE: u64 = 32 * 1024 * 1024;
const CAP_SVG_BYTES: usize = 8 * 1024 * 1024;
const IMAGE_MAX_PIXELS: u64 = 64 * 1024 * 1024;
const IMAGE_MAX_DIM: u32 = 8192;
const IMAGE_MAX_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
const IMAGE_THUMB_MAX_DIM: u32 = 512;
const HEATMAP_DELTA_THRESHOLD: i16 = 14;

pub struct ImageDeltaEngine;

impl DeltaEngine for ImageDeltaEngine {
    fn id(&self) -> &'static str {
        "delta.image"
    }

    fn score(&self, probe: &FileProbe) -> Option<i16> {
        let fmt = probe.format_id.as_str();
        let ext = probe.ext.as_str();
        let mime = media_base_lc(&probe.declared_mime);
        let is_supported_fmt = matches!(
            fmt,
            "svg"
                | "png"
                | "jpeg"
                | "gif"
                | "webp"
                | "bmp"
                | "ico"
                | "tiff"
                | "qoi"
                | "dds"
                | "hdr"
                | "ff"
        );
        let is_supported_ext = matches!(
            ext,
            "svg"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "bmp"
                | "ico"
                | "tif"
                | "tiff"
                | "qoi"
                | "tga"
                | "pnm"
                | "pgm"
                | "ppm"
                | "pbm"
                | "pam"
        );
        let is_supported_mime = mime.starts_with("image/")
            && !matches!(fmt, "psd" | "avif" | "heic")
            && !matches!(ext, "psd" | "avif" | "heic" | "heif");
        if is_supported_fmt || is_supported_ext || is_supported_mime {
            Some(96)
        } else {
            None
        }
    }

    fn max_bytes(&self, _probe: &FileProbe) -> u64 {
        CAP_IMAGE
    }

    fn compute(&self, ctx: &DeltaComputeContext<'_>) -> DeltaResult {
        compute_image_result(ctx)
    }
}

fn svg_fontdb() -> &'static Arc<resvg::usvg::fontdb::Database> {
    ai_personas::vector_preview::shared_fontdb()
}

fn decode_svg_thumb(bytes: &[u8]) -> Result<([usize; 2], ColorImage), String> {
    if bytes.len() > CAP_SVG_BYTES {
        return Err("SVG exceeds 8 MiB delta preview limit".to_owned());
    }
    let mut options = resvg::usvg::Options {
        font_family: "Inter Variable".into(),
        fontdb: Arc::clone(svg_fontdb()),
        ..Default::default()
    };
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    options.image_href_resolver.resolve_data = Box::new(|_, _, _| None);

    let tree = resvg::usvg::Tree::from_data(bytes, &options).map_err(|e| e.to_string())?;
    let size = tree.size();
    let src_w = size.width().max(1.0);
    let src_h = size.height().max(1.0);
    let orig_dims = [src_w.ceil() as usize, src_h.ceil() as usize];

    let max_side = src_w.max(src_h);
    let scale = if max_side > IMAGE_THUMB_MAX_DIM as f32 {
        IMAGE_THUMB_MAX_DIM as f32 / max_side
    } else {
        (IMAGE_THUMB_MAX_DIM as f32 / max_side).clamp(1.0, 2.0)
    };
    let target_w = (src_w * scale)
        .round()
        .clamp(1.0, IMAGE_THUMB_MAX_DIM as f32) as u32;
    let target_h = (src_h * scale)
        .round()
        .clamp(1.0, IMAGE_THUMB_MAX_DIM as f32) as u32;

    let mut pixmap = resvg::tiny_skia::Pixmap::new(target_w, target_h)
        .ok_or_else(|| "SVG dimensions are invalid".to_owned())?;
    let sx = target_w as f32 / src_w;
    let sy = target_h as f32 / src_h;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(sx, sy),
        &mut pixmap.as_mut(),
    );
    let img = ColorImage::from_rgba_premultiplied(
        [target_w as usize, target_h as usize],
        pixmap.data(),
    );
    Ok((orig_dims, img))
}

fn image_decode_limits() -> ::image::Limits {
    let mut limits = ::image::Limits::default();
    limits.max_image_width = Some(IMAGE_MAX_DIM);
    limits.max_image_height = Some(IMAGE_MAX_DIM);
    limits.max_alloc = Some(IMAGE_MAX_ALLOC_BYTES);
    limits
}

fn decode_raster_thumb(bytes: &[u8], ext: &str) -> Result<([usize; 2], ColorImage), String> {
    let make_reader = || {
        let mut r = ::image::ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .unwrap_or_else(|_| ::image::ImageReader::new(Cursor::new(bytes)));
        if r.format().is_none() {
            if let Some(fmt) = ::image::ImageFormat::from_extension(ext) {
                r.set_format(fmt);
            }
        }
        r.limits(image_decode_limits());
        r
    };

    if let Ok((w, h)) = make_reader().into_dimensions() {
        if w == 0 || h == 0 {
            return Err("Image has zero dimensions".to_owned());
        }
        if w > IMAGE_MAX_DIM || h > IMAGE_MAX_DIM {
            return Err(format!(
                "Image {w}\u{00d7}{h} exceeds {IMAGE_MAX_DIM}px safety limit"
            ));
        }
        let pixels = u64::from(w).saturating_mul(u64::from(h));
        if pixels > IMAGE_MAX_PIXELS {
            return Err(format!("Image {w}\u{00d7}{h} exceeds 64 MP safety limit"));
        }
    }

    let decoded = make_reader()
        .decode()
        .map_err(|e| format!("Image decode failed: {e}"))?;

    let orig_w = decoded.width();
    let orig_h = decoded.height();
    if orig_w == 0 || orig_h == 0 {
        return Err("Image has zero dimensions".to_owned());
    }
    if orig_w > IMAGE_MAX_DIM || orig_h > IMAGE_MAX_DIM {
        return Err(format!(
            "Image {orig_w}\u{00d7}{orig_h} exceeds {IMAGE_MAX_DIM}px safety limit"
        ));
    }
    if u64::from(orig_w).saturating_mul(u64::from(orig_h)) > IMAGE_MAX_PIXELS {
        return Err(format!(
            "Image {orig_w}\u{00d7}{orig_h} exceeds 64 MP safety limit"
        ));
    }

    let resized = if orig_w > IMAGE_THUMB_MAX_DIM || orig_h > IMAGE_THUMB_MAX_DIM {
        decoded.resize(
            IMAGE_THUMB_MAX_DIM,
            IMAGE_THUMB_MAX_DIM,
            ::image::imageops::FilterType::Triangle,
        )
    } else {
        decoded
    };
    let rgba = resized.to_rgba8();
    if rgba.width() == 0 || rgba.height() == 0 {
        return Err("Resized image has zero dimensions".to_owned());
    }
    let img = ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    );
    Ok(([orig_w as usize, orig_h as usize], img))
}

fn resample_color_image(src: &ColorImage, target_w: usize, target_h: usize) -> ColorImage {
    let tw = target_w.max(1);
    let th = target_h.max(1);
    let sw = src.size[0];
    let sh = src.size[1];
    if sw == 0 || sh == 0 || src.pixels.len() != sw.saturating_mul(sh) {
        return ColorImage {
            size: [tw, th],
            source_size: eframe::egui::vec2(tw as f32, th as f32),
            pixels: vec![Color32::TRANSPARENT; tw.saturating_mul(th)],
        };
    }
    if sw == tw && sh == th {
        return src.clone();
    }
    let mut pixels = Vec::with_capacity(tw.saturating_mul(th));
    let scale_x = sw as f32 / tw as f32;
    let scale_y = sh as f32 / th as f32;

    for ty in 0..th {
        let fy = ((ty as f32 + 0.5) * scale_y - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f32;

        for tx in 0..tw {
            let fx = ((tx as f32 + 0.5) * scale_x - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f32;

            let p00 = src.pixels[y0 * sw + x0];
            let p10 = src.pixels[y0 * sw + x1];
            let p01 = src.pixels[y1 * sw + x0];
            let p11 = src.pixels[y1 * sw + x1];

            let bilerp = |c00: u8, c10: u8, c01: u8, c11: u8| -> u8 {
                let top = c00 as f32 + (c10 as f32 - c00 as f32) * wx;
                let bot = c01 as f32 + (c11 as f32 - c01 as f32) * wx;
                (top + (bot - top) * wy).round().clamp(0.0, 255.0) as u8
            };

            pixels.push(Color32::from_rgba_premultiplied(
                bilerp(p00.r(), p10.r(), p01.r(), p11.r()),
                bilerp(p00.g(), p10.g(), p01.g(), p11.g()),
                bilerp(p00.b(), p10.b(), p01.b(), p11.b()),
                bilerp(p00.a(), p10.a(), p01.a(), p11.a()),
            ));
        }
    }

    ColorImage {
        size: [tw, th],
        source_size: eframe::egui::vec2(tw as f32, th as f32),
        pixels,
    }
}

fn compute_pixel_heatmap(
    before: &ColorImage,
    after: &ColorImage,
) -> (ColorImage, ColorImage, f32, Option<[f32; 4]>) {
    let w = after.size[0];
    let h = after.size[1];
    let total = w.saturating_mul(h);
    if w == 0 || h == 0 || after.pixels.len() != total {
        let empty = ColorImage {
            size: [1, 1],
            source_size: eframe::egui::vec2(1.0, 1.0),
            pixels: vec![Color32::TRANSPARENT],
        };
        return (empty.clone(), empty, 0.0, None);
    }
    let aligned_before;
    let before_ref = if before.size == after.size && before.pixels.len() == total {
        before
    } else {
        aligned_before = resample_color_image(before, w, h);
        &aligned_before
    };

    let mut dark_pixels = Vec::with_capacity(total);
    let mut light_pixels = Vec::with_capacity(total);
    let mut changed_count: usize = 0;
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;

    for y in 0..h {
        let row_off = y * w;
        for x in 0..w {
            let idx = row_off + x;
            let pb = before_ref.pixels[idx];
            let pa = after.pixels[idx];

            let dr = (pa.r() as i16 - pb.r() as i16).abs();
            let dg = (pa.g() as i16 - pb.g() as i16).abs();
            let db = (pa.b() as i16 - pb.b() as i16).abs();
            let da = (pa.a() as i16 - pb.a() as i16).abs();
            let max_delta = dr.max(dg).max(db).max(da);

            // Recover approximate unpremultiplied luminance for clean contrast on both themes.
            let lum = ((u32::from(pa.r()) * 77
                + u32::from(pa.g()) * 150
                + u32::from(pa.b()) * 29)
                >> 8) as u8;
            let dark_base = (lum / 3).saturating_add(22);
            let light_base = 224u8.saturating_sub((255u8.saturating_sub(lum)) / 4);

            if max_delta > HEATMAP_DELTA_THRESHOLD {
                changed_count += 1;
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }

                let t = ((max_delta - HEATMAP_DELTA_THRESHOLD) as f32 / 140.0).clamp(0.42, 1.0);
                let is_added = if pa.a() > pb.a().saturating_add(16) {
                    true
                } else if pb.a() > pa.a().saturating_add(16) {
                    false
                } else {
                    let after_energy = i32::from(pa.r())
                        + i32::from(pa.g())
                        + i32::from(pa.b())
                        + i32::from(pa.a());
                    let before_energy = i32::from(pb.r())
                        + i32::from(pb.g())
                        + i32::from(pb.b())
                        + i32::from(pb.a());
                    after_energy >= before_energy
                };

                // Graphite Dark: luminous emerald (+) / glowing coral (−)
                let (dhr, dhg, dhb) = if is_added {
                    (74.0_f32, 232.0_f32, 162.0_f32)
                } else {
                    (248.0_f32, 106.0_f32, 100.0_f32)
                };
                let db_f = dark_base as f32;
                let dr_out = (db_f + (dhr - db_f) * t).round().clamp(0.0, 255.0) as u8;
                let dg_out = (db_f + (dhg - db_f) * t).round().clamp(0.0, 255.0) as u8;
                let db_out = (db_f + (dhb - db_f) * t).round().clamp(0.0, 255.0) as u8;
                let alpha_out = (180.0_f32 + 75.0_f32 * t).round().clamp(0.0, 255.0) as u8;
                dark_pixels.push(Color32::from_rgba_unmultiplied(
                    dr_out, dg_out, db_out, alpha_out,
                ));

                // Paper Light: crisp studio emerald (+) / deep vermilion-coral (−) on warm vellum
                let (lhr, lhg, lhb) = if is_added {
                    (18.0_f32, 144.0_f32, 92.0_f32)
                } else {
                    (204.0_f32, 52.0_f32, 58.0_f32)
                };
                let lb_f = light_base as f32;
                let lr_out = (lb_f + (lhr - lb_f) * t).round().clamp(0.0, 255.0) as u8;
                let lg_out = (lb_f + (lhg - lb_f) * t).round().clamp(0.0, 255.0) as u8;
                let lb_out = (lb_f + (lhb - lb_f) * t).round().clamp(0.0, 255.0) as u8;
                light_pixels.push(Color32::from_rgba_unmultiplied(
                    lr_out, lg_out, lb_out, alpha_out,
                ));
            } else {
                let alpha = pa.a().max(pb.a());
                if alpha < 12 {
                    // Keep transparent regions genuinely transparent so theme checkerboard shines through.
                    dark_pixels.push(Color32::TRANSPARENT);
                    light_pixels.push(Color32::TRANSPARENT);
                } else {
                    let ghost_a = ((u32::from(alpha) * 204) / 255) as u8;
                    dark_pixels.push(Color32::from_rgba_unmultiplied(
                        dark_base, dark_base, dark_base, ghost_a,
                    ));
                    light_pixels.push(Color32::from_rgba_unmultiplied(
                        light_base,
                        light_base.saturating_sub(2),
                        light_base.saturating_sub(6),
                        ghost_a,
                    ));
                }
            }
        }
    }

    let changed_pct = if total > 0 {
        (changed_count as f32 * 100.0) / (total as f32)
    } else {
        0.0
    };
    let bbox = if changed_count > 0 {
        Some([
            min_x as f32 / w as f32,
            min_y as f32 / h as f32,
            (max_x + 1) as f32 / w as f32,
            (max_y + 1) as f32 / h as f32,
        ])
    } else {
        None
    };

    let heatmap_dark = ColorImage {
        size: [w, h],
        source_size: eframe::egui::vec2(w as f32, h as f32),
        pixels: dark_pixels,
    };
    let heatmap_light = ColorImage {
        size: [w, h],
        source_size: eframe::egui::vec2(w as f32, h as f32),
        pixels: light_pixels,
    };
    (heatmap_dark, heatmap_light, changed_pct, bbox)
}

fn compute_image_result(ctx: &DeltaComputeContext<'_>) -> DeltaResult {
    let key = ctx.key;
    let prev_bytes = ctx.prev_bytes.as_deref();
    let curr_bytes = &ctx.curr_bytes;
    let is_svg = ctx.probe.format_id == "svg"
        || ctx.probe.ext == "svg"
        || media_base_lc(ctx.media) == "image/svg+xml";
    let ext = if !ctx.probe.ext.is_empty() {
        ctx.probe.ext.as_str()
    } else {
        ctx.probe.format_id.as_str()
    };

    let decode = |bytes: &[u8]| {
        if is_svg {
            decode_svg_thumb(bytes)
        } else {
            decode_raster_thumb(bytes, ext)
        }
    };

    let (after_size, after_img) = match decode(curr_bytes) {
        Ok(pair) => pair,
        Err(err) => {
            return binary_summary_result(key, ctx.prev_len, ctx.curr_len, Some(err));
        }
    };

    let before_decoded = prev_bytes.and_then(|b| decode(b).ok());
    let (
        before_size,
        before_rgba,
        heatmap_rgba,
        heatmap_light_rgba,
        changed_pct,
        changed_bbox_norm,
        headline,
        chips,
    ) = match before_decoded {
        Some((b_size, b_img)) => {
            let (heatmap_dark, heatmap_light, pct, bbox) = compute_pixel_heatmap(&b_img, &after_img);
            let dims = if b_size == after_size {
                format!("{}\u{00d7}{}", after_size[0], after_size[1])
            } else {
                format!(
                    "{}\u{00d7}{} \u{2192} {}\u{00d7}{}",
                    b_size[0], b_size[1], after_size[0], after_size[1]
                )
            };
            let headline = format!("{pct:.1}% visual delta \u{00b7} {dims}");
            let mut chips = vec![
                (
                    format!("{pct:.1}% changed"),
                    if pct > 0.05 { CHIP_MOD } else { CHIP_MUTED },
                ),
                (
                    format!("{}\u{00d7}{}", after_size[0], after_size[1]),
                    CHIP_INFO,
                ),
            ];
            if is_svg {
                chips.push(("SVG".to_owned(), CHIP_INFO));
            }
            (
                Some(b_size),
                Some(Arc::new(b_img)),
                Some(Arc::new(heatmap_dark)),
                Some(Arc::new(heatmap_light)),
                Some(pct),
                bbox,
                headline,
                chips,
            )
        }
        None => {
            let dims = format!("{}\u{00d7}{}", after_size[0], after_size[1]);
            let label = if is_svg { "New SVG" } else { "New image" };
            let headline = format!("{label} \u{00b7} {dims}");
            let mut chips = vec![("New".to_owned(), CHIP_ADD), (dims, CHIP_INFO)];
            if is_svg {
                chips.push(("SVG".to_owned(), CHIP_INFO));
            }
            (None, None, None, None, None, None, headline, chips)
        }
    };

    let preview = is_svg.then(|| {
        let default_mode = if ctx.prev_bytes.is_some() {
            DefaultInspectMode::DiffFirst
        } else {
            DefaultInspectMode::PreviewFirst
        };
        make_preview_payload(ctx, default_mode, Some("builtin.svg"), None)
    });

    finish_result(
        key.clone(),
        headline,
        chips,
        DeltaVisual::Image(ImageDeltaData {
            before_size,
            after_size,
            before_rgba,
            after_rgba: Arc::new(after_img),
            heatmap_rgba,
            heatmap_light_rgba,
            changed_pct,
            changed_bbox_norm,
            preview,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_dim_images_do_not_panic_in_resample_or_heatmap() {
        let empty = ColorImage {
            size: [0, 0],
            source_size: eframe::egui::Vec2::ZERO,
            pixels: Vec::new(),
        };
        let one = ColorImage {
            size: [1, 1],
            source_size: eframe::egui::vec2(1.0, 1.0),
            pixels: vec![Color32::WHITE],
        };
        let resampled = resample_color_image(&empty, 4, 4);
        assert_eq!(resampled.size, [4, 4]);
        assert_eq!(resampled.pixels.len(), 16);

        let (d, l, pct, bbox) = compute_pixel_heatmap(&empty, &empty);
        assert_eq!(d.size, [1, 1]);
        assert_eq!(l.size, [1, 1]);
        assert_eq!(pct, 0.0);
        assert!(bbox.is_none());

        let (d2, _, _, _) = compute_pixel_heatmap(&empty, &one);
        assert_eq!(d2.size, [1, 1]);
    }

    #[test]
    fn decode_svg_thumb_rejects_oversized_svg() {
        let oversized = vec![b'a'; CAP_SVG_BYTES + 1];
        assert!(decode_svg_thumb(&oversized).is_err());
    }
}
