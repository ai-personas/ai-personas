#[allow(dead_code)]
pub mod fabric;
pub(crate) mod fmt;
pub(crate) mod sqlite_ro;
pub(crate) mod file_picker;
pub(crate) mod artifacts;
pub(crate) mod renderers;
pub(crate) mod delta;
pub(crate) mod flow;
mod folder_nav;
mod file_desk;
mod page_view;
mod document;
mod html_view;
mod data_view;
pub(crate) mod office_view;
pub(crate) mod llm_tracker;
pub mod colab_ui;
mod local_llm_ui;
mod providers;
mod helpers;
pub(crate) mod mesh;
mod theme;
mod design;
mod timings;
mod neural;
mod start;

use clap::Parser;
use std::path::PathBuf;

fn parse_operator(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("operator name cannot be blank".into());
    }
    Ok(trimmed.to_owned())
}

#[derive(Parser)]
#[command(
    name = "personas-desktop",
    version,
    about = "Personas desktop workspace for Linux, macOS, and Windows"
)]
struct Options {
    /// Open this workspace folder instead of the library.
    #[arg(long = "state-root", value_name = "DIR")]
    state_root: Option<PathBuf>,
    /// Local author name for numerical workspace actions in this window.
    #[arg(long, default_value = "user", value_parser = parse_operator)]
    operator: String,
    /// Open a local file in the Studio file viewer. May be repeated.
    #[arg(long = "open-file", value_name = "FILE")]
    files: Vec<PathBuf>,
    /// Files supplied by a file manager or as positional arguments.
    #[arg(value_name = "FILES")]
    paths: Vec<PathBuf>,
}
#[cfg(target_os = "linux")]
pub(crate) fn has_accessible_dri_device() -> bool {
    let Ok(entries) = std::fs::read_dir("/dev/dri") else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        name.to_str().is_some_and(|s| s.starts_with("renderD"))
            && std::fs::OpenOptions::new()
                .read(true)
                .open(entry.path())
                .is_ok()
    })
}

fn likely_software_gl() -> bool {
    if std::env::var("LIBGL_ALWAYS_SOFTWARE")
        .ok()
        .is_some_and(|v| {
            let trimmed = v.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        })
    {
        return true;
    }
    #[cfg(target_os = "linux")]
    if !has_accessible_dri_device() {
        return true;
    }
    false
}

pub fn run() -> eframe::Result {
    let mut options = Options::parse();
    if options.state_root.is_none() && options.files.is_empty() && options.paths.len() == 1 {
        let candidate = helpers::expand(&options.paths[0]);
        if candidate.is_dir() && candidate.join("neural.sqlite").is_file() {
            options.state_root = Some(candidate);
            options.paths.clear();
        }
    }
    options.state_root = options.state_root.map(|p| helpers::expand(&p));
    options.files.append(&mut options.paths);
    let inherited_inner_size = std::env::var("AI_PERSONAS_INHERIT_INNER_SIZE")
        .ok()
        .and_then(|raw| {
            let (w, h) = raw.split_once('x')?;
            let w = w.trim().parse::<f32>().ok()?;
            let h = h.trim().parse::<f32>().ok()?;
            (w.is_finite() && h.is_finite() && w >= 780.0_f32 && h >= 560.0_f32).then_some([w, h])
        });
    let inherited_maximized = std::env::var("AI_PERSONAS_INHERIT_MAXIMIZED")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let inherited_fullscreen = std::env::var("AI_PERSONAS_INHERIT_FULLSCREEN")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_title("Persona Studio")
        .with_inner_size(inherited_inner_size.unwrap_or([1600.0_f32, 960.0_f32]))
        .with_min_inner_size([780.0_f32, 560.0_f32])
        .with_app_id("org.ai-personas.desktop");
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("art/studio-mark.png")) {
        viewport = viewport.with_icon(icon);
    }
    if inherited_maximized {
        viewport = viewport.with_maximized(true);
    }
    if inherited_fullscreen {
        viewport = viewport.with_fullscreen(true);
    }
    let native = eframe::NativeOptions {
        depth_buffer: 24,
        dithering: !likely_software_gl(),
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Personas",
        native,
        Box::new(move |cc| {
            design::init_gl_renderer(cc.gl.as_deref());
            if inherited_maximized {
                cc.egui_ctx
                    .send_viewport_cmd(eframe::egui::ViewportCommand::Maximized(true));
            }
            if inherited_fullscreen {
                cc.egui_ctx
                    .send_viewport_cmd(eframe::egui::ViewportCommand::Fullscreen(true));
            }
            let app: Box<dyn eframe::App> =
                Box::new(start::App::new(cc, options.state_root, options.operator));
            Ok(Box::new(file_desk::Host::new(app, cc, options.files)))
        }),
    )
}
