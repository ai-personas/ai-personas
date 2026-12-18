//! Native foreground UI. The existing Rust helpers own all runtime operations.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#[path = "../desktop/mod.rs"]
mod desktop;

fn stdin_is_pipe() -> bool {
    #[cfg(unix)]
    {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(libc::STDIN_FILENO, &mut st) } == 0 {
            let file_type = st.st_mode & libc::S_IFMT;
            return file_type == libc::S_IFIFO || file_type == libc::S_IFSOCK;
        }
        false
    }
    #[cfg(not(unix))]
    {
        !std::io::IsTerminal::is_terminal(&std::io::stdin())
    }
}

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
    if let Some(worker) = std::env::var_os("AI_PERSONAS_INTERNAL_WORKER") {
        if worker.as_os_str() == std::ffi::OsStr::new("wasi") {
            return run_wasi_worker();
        }
        if worker.as_os_str() == std::ffi::OsStr::new("compute") {
            return run_compute_worker();
        }
    }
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
        // Backward-compatible bare worker args: dispatch when stdin is piped
        // (regardless of any colliding file in CWD) or when stdin is redirected
        // and no file with that name exists in CWD.
        let allow_bare_worker = stdin_is_pipe()
            || (!std::io::IsTerminal::is_terminal(&std::io::stdin())
                && !std::path::Path::new(&arg).exists());
        if allow_bare_worker {
            if arg_os == std::ffi::OsStr::new("wasi-worker") {
                return run_wasi_worker();
            }
            if arg_os == std::ffi::OsStr::new("compute-worker") {
                return run_compute_worker();
            }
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
