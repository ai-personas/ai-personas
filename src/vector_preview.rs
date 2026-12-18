//! Render the same SVG geometry and embedded fonts for the desktop and persona image input.
use std::path::Path;
use std::sync::{Arc, OnceLock};

pub const INTER_REGULAR_TTF: &[u8] = include_bytes!("desktop/fonts/Inter-Regular.ttf");
pub const DEJAVU_SANS_MONO_TTF: &[u8] = include_bytes!("desktop/fonts/DejaVuSansMono.ttf");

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

pub fn render(bytes: &[u8], maximum_upscale: f32, resources: Option<&Path>) -> Result<Preview, String> {
    Ok(render_with_tree(bytes, maximum_upscale, resources)?.0)
}

/// The desktop can inspect the same resolved paths it rendered. Inspection
/// presentation stays separate from the image supplied to a persona.
pub fn render_with_tree(bytes: &[u8], maximum_upscale: f32, resources: Option<&Path>) -> Result<(Preview, resvg::usvg::Tree), String> {
    let omitted = std::sync::atomic::AtomicUsize::new(0);
    let mut options = resvg::usvg::Options {
        font_family: "Inter Variable".into(),
        fontdb: Arc::clone(shared_fontdb()),
        ..Default::default()
    };
    if let Some(directory) = resources {
        options.resources_dir = Some(directory.to_owned());
    } else {
        options.image_href_resolver.resolve_string = Box::new(|_, _| {
            omitted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            None
        });
    }
    let tree = resvg::usvg::Tree::from_data(bytes, &options).map_err(|error| error.to_string())?;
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
