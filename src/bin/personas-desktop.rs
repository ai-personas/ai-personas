//! Native foreground UI. The existing Rust helpers own all runtime operations.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#[path = "../desktop/mod.rs"]
mod desktop;

fn run_wasi_worker() -> eframe::Result {
    if let Err(error) = ai_personas::neural::commands::wasi_worker() {
        eprintln!("{error}");
        std::process::exit(1);
    }
    Ok(())
}

fn run_compute_worker() -> eframe::Result {
    if let Err(error) = ai_personas::neural::workspace::compute_worker() {
        eprintln!("{error}");
        std::process::exit(1);
    }
    Ok(())
}

fn main() -> eframe::Result {
    let mut args = std::env::args_os();
    let _ = args.next();
    if let (Some(arg), None) = (args.next(), args.next()) {
        let arg_os = arg.as_os_str();
        if arg_os == std::ffi::OsStr::new("--wasi-worker") {
            return run_wasi_worker();
        }
        if arg_os == std::ffi::OsStr::new("--compute-worker") {
            return run_compute_worker();
        }
    }
    // Cap Mesa llvmpipe software-GL rasterizer threads unless explicitly overridden.
    // Hardware OpenGL drivers ignore LP_NUM_THREADS, whereas Mesa llvmpipe (including
    // inside CUDA-GPU Docker/X11/Xvfb containers) otherwise spawns 16-32 CPU threads.
    if std::env::var_os("LP_NUM_THREADS").is_none() {
        std::env::set_var("LP_NUM_THREADS", "2");
    }
    desktop::run()
}
