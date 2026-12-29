//! Render the same SVG geometry and embedded fonts for the desktop and persona image input.
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

pub const INTER_REGULAR_TTF: &[u8] = include_bytes!("desktop/fonts/Inter-Regular.ttf");
pub const DEJAVU_SANS_MONO_TTF: &[u8] = include_bytes!("desktop/fonts/DejaVuSansMono.ttf");

const MAX_EXTERNAL_IMAGE_BYTES: usize = 32 * 1024 * 1024;

pub fn shared_fontdb() -> &'static Arc<resvg::usvg::fontdb::Database> {
    static DB: OnceLock<Arc<resvg::usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = resvg::usvg::fontdb::Database::new();
        db.load_font_source(resvg::usvg::fontdb::Source::Binary(Arc::new(
            INTER_REGULAR_TTF,
        )));
        db.load_font_source(resvg::usvg::fontdb::Source::Binary(Arc::new(
            DEJAVU_SANS_MONO_TTF,
        )));
        db.set_sans_serif_family("Inter Variable");
        db.set_serif_family("Inter Variable");
        db.set_monospace_family("DejaVu Sans Mono");
        Arc::new(db)
    })
}

pub struct Preview {
    pub pixels: resvg::tiny_skia::Pixmap,
    pub omitted_external_images: usize,
    pub source_width: f32,
    pub source_height: f32,
    pub scale: f32,
    pub downscaled: bool,
}

fn sniff_confined_image_mime(path: &Path, data: &[u8]) -> Option<&'static str> {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg") || e.eq_ignore_ascii_case("svgz"))
    {
        return Some("image/svg+xml");
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn read_confined_resource(canon_root: &Path, href: &str) -> Option<(PathBuf, Vec<u8>)> {
    let mut normalized = href;
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest;
    }
    if !crate::files::canonical_relative_path(normalized) {
        return None;
    }
    let mut candidate = canon_root.to_path_buf();
    let mut parts = normalized.split('/').peekable();
    while let Some(part) = parts.next() {
        candidate.push(part);
        let meta = std::fs::symlink_metadata(&candidate).ok()?;
        if crate::platform::is_reparse_or_symlink(&meta) {
            return None;
        }
        if parts.peek().is_none() && !meta.is_file() {
            return None;
        }
    }
    let canon_target = crate::platform::canonicalize(&candidate).ok()?;
    if !canon_target.starts_with(canon_root) || canon_target == canon_root {
        return None;
    }
    let file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(&canon_target)
                .ok()?
        }
        #[cfg(not(unix))]
        {
            crate::platform::open_nonblocking_read(&canon_target).ok()?
        }
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_EXTERNAL_IMAGE_BYTES as u64 {
        return None;
    }
    let mut data = Vec::new();
    file.take(MAX_EXTERNAL_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() > MAX_EXTERNAL_IMAGE_BYTES {
        return None;
    }
    Some((canon_target, data))
}

pub fn render(bytes: &[u8], maximum_upscale: f32, resources: Option<&Path>) -> Result<Preview, String> {
    Ok(render_with_tree(bytes, maximum_upscale, resources)?.0)
}

/// The desktop can inspect the same resolved paths it rendered. Inspection
/// presentation stays separate from the image supplied to a persona.
pub fn render_with_tree(bytes: &[u8], maximum_upscale: f32, resources: Option<&Path>) -> Result<(Preview, resvg::usvg::Tree), String> {
    let omitted = std::sync::atomic::AtomicUsize::new(0);
    let omitted_ref = &omitted;
    let mut options = resvg::usvg::Options {
        font_family: "Inter Variable".into(),
        fontdb: Arc::clone(shared_fontdb()),
        ..Default::default()
    };
    if let Some(canon_root) = resources.and_then(|dir| crate::platform::canonicalize(dir).ok()) {
        let data_resolver = resvg::usvg::ImageHrefResolver::default_data_resolver();
        options.image_href_resolver.resolve_string = Box::new(move |href, opts| {
            let resolved = read_confined_resource(&canon_root, href).and_then(|(path, data)| {
                let mime = sniff_confined_image_mime(&path, &data)?;
                data_resolver(mime, Arc::new(data), opts)
            });
            if resolved.is_none() {
                omitted_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            resolved
        });
    } else {
        options.image_href_resolver.resolve_string = Box::new(move |_, _| {
            omitted_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            None
        });
    }
    let tree = resvg::usvg::Tree::from_data(bytes, &options).map_err(|error| error.to_string())?;
    drop(options);
    let size = tree.size();
    let max_dim = size.width().max(size.height());
    if !max_dim.is_finite() || max_dim <= 0.0 {
        return Err("SVG preview size is invalid".into());
    }
    let scale = (2400.0 / max_dim).min(maximum_upscale);
    let downscaled = scale < 1.0;
    let width = (size.width() * scale).ceil().max(1.0) as u32;
    let height = (size.height() * scale).ceil().max(1.0) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height).ok_or("SVG preview size is invalid")?;
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    Ok((Preview {
        pixels: pixmap,
        omitted_external_images: omitted.load(std::sync::atomic::Ordering::Relaxed),
        source_width: size.width(),
        source_height: size.height(),
        scale,
        downscaled,
    }, tree))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn red_png_bytes() -> Vec<u8> {
        let mut pixmap = resvg::tiny_skia::Pixmap::new(4, 4).expect("valid pixmap");
        pixmap.fill(resvg::tiny_skia::Color::from_rgba8(255, 0, 0, 255));
        pixmap.encode_png().expect("encode test png")
    }

    fn has_opaque_red_pixel(pixmap: &resvg::tiny_skia::Pixmap) -> bool {
        pixmap
            .data()
            .chunks_exact(4)
            .any(|px| px[0] > 200 && px[1] < 20 && px[2] < 20 && px[3] > 200)
    }

    #[test]
    fn confined_resource_allows_sibling_and_blocks_traversal_absolute_and_symlinks() {
        let outer = tempfile::tempdir().expect("tempdir");
        let allowed_dir = outer.path().join("allowed");
        std::fs::create_dir(&allowed_dir).expect("create allowed dir");
        let png = red_png_bytes();
        let outside_png = outer.path().join("outside.png");
        let sibling_png = allowed_dir.join("sibling.png");
        std::fs::write(&outside_png, &png).expect("write outside png");
        std::fs::write(&sibling_png, &png).expect("write sibling png");

        // Relative sibling inside `resources` renders cleanly.
        let sibling_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image href="sibling.png" width="8" height="8"/></svg>"#;
        let sibling_preview = render(sibling_svg, 1.0, Some(&allowed_dir)).expect("render sibling");
        assert_eq!(sibling_preview.omitted_external_images, 0);
        assert!(has_opaque_red_pixel(&sibling_preview.pixels));

        // Without `resources`, even relative sibling references are omitted.
        let no_res_preview = render(sibling_svg, 1.0, None).expect("render without resources");
        assert_eq!(no_res_preview.omitted_external_images, 1);
        assert!(!has_opaque_red_pixel(&no_res_preview.pixels));

        // Parent traversal `../outside.png` is blocked.
        let traversal_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image href="../outside.png" width="8" height="8"/></svg>"#;
        let traversal_preview =
            render(traversal_svg, 1.0, Some(&allowed_dir)).expect("render traversal");
        assert_eq!(traversal_preview.omitted_external_images, 1);
        assert!(!has_opaque_red_pixel(&traversal_preview.pixels));

        // Absolute host path is blocked (via both `href` and `xlink:href`).
        let abs_href = outside_png.to_string_lossy();
        let abs_svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="8" height="8"><image xlink:href="{abs_href}" width="8" height="8"/></svg>"#
        );
        let abs_preview =
            render(abs_svg.as_bytes(), 1.0, Some(&allowed_dir)).expect("render absolute");
        assert_eq!(abs_preview.omitted_external_images, 1);
        assert!(!has_opaque_red_pixel(&abs_preview.pixels));

        // Symlink inside `resources` pointing outside is blocked.
        #[cfg(unix)]
        {
            let link_path = allowed_dir.join("escape.png");
            std::os::unix::fs::symlink(&outside_png, &link_path).expect("create symlink");
            let link_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image href="escape.png" width="8" height="8"/></svg>"#;
            let link_preview = render(link_svg, 1.0, Some(&allowed_dir)).expect("render symlink");
            assert_eq!(link_preview.omitted_external_images, 1);
            assert!(!has_opaque_red_pixel(&link_preview.pixels));

            // Named FIFO inside `resources` is rejected without hanging.
            let fifo_path = allowed_dir.join("pipe.png");
            let c_fifo = std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes())
                .expect("fifo cstring");
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            let fifo_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image href="pipe.png" width="8" height="8"/></svg>"#;
            let fifo_preview = render(fifo_svg, 1.0, Some(&allowed_dir)).expect("render fifo");
            assert_eq!(fifo_preview.omitted_external_images, 1);
            assert!(!has_opaque_red_pixel(&fifo_preview.pixels));
        }
    }
}
