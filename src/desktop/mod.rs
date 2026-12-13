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
mod journal;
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
    #[arg(long, visible_alias = "state-root", value_name = "DIR")]
    progress: Option<PathBuf>,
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
pub fn run() -> eframe::Result {
    let mut options = Options::parse();
    if options.progress.is_none() && options.files.is_empty() && options.paths.len() == 1 {
        let candidate = journal::expand(&options.paths[0]);
        if candidate.is_dir() && candidate.join("neural.sqlite").is_file() {
            options.progress = Some(candidate);
            options.paths.clear();
        }
    }
    options.progress = options.progress.map(|p| journal::expand(&p));
    options.files.append(&mut options.paths);
    let native = eframe::NativeOptions {
        depth_buffer: 24,
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Persona Studio")
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("art/studio-mark.png")).expect("embedded Studio icon"))
            .with_inner_size([1440.0_f32, 900.0_f32])
            .with_min_inner_size([780.0_f32, 560.0_f32])
            .with_app_id("org.ai-personas.desktop"),
        ..Default::default()
    };
    eframe::run_native(
        "Personas",
        native,
        Box::new(move |cc| {
            design::init_gl_renderer(cc.gl.as_deref());
            let app: Box<dyn eframe::App> =
                Box::new(start::App::new(cc, options.progress, options.operator));
            Ok(Box::new(file_desk::Host::new(app, cc, options.files)))
        }),
    )
}
