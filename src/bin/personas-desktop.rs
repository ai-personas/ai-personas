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
    // Limit glibc per-thread malloc arenas before worker threads initialize to prevent
    // multi-arena RSS bloat across Studio background workers on Linux.
    #[cfg(target_os = "linux")]
    if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
        std::env::set_var("MALLOC_ARENA_MAX", "2");
        #[cfg(target_env = "gnu")]
        unsafe {
            libc::mallopt(libc::M_ARENA_MAX, 2);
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
    }
    // Cap Mesa llvmpipe software-GL rasterizer threads unless explicitly overridden.
    // Hardware OpenGL drivers ignore LP_NUM_THREADS, whereas Mesa llvmpipe (including
    // inside CUDA-GPU Docker/X11/Xvfb containers) otherwise spawns 16-32 CPU threads.
    if std::env::var_os("LP_NUM_THREADS").is_none() {
        std::env::set_var("LP_NUM_THREADS", "2");
    }
    #[cfg(target_os = "linux")]
    configure_linux_graphics_env();
    desktop::run()
}

#[cfg(target_os = "linux")]
fn detect_active_x11_display() -> Option<String> {
    use std::os::unix::net::UnixStream;
    let entries = std::fs::read_dir("/tmp/.X11-unix").ok()?;
    let mut nums: Vec<u32> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            let n = s.strip_prefix('X')?.parse::<u32>().ok()?;
            UnixStream::connect(e.path()).ok()?;
            Some(n)
        })
        .collect();
    nums.sort_unstable();
    nums.first().map(|n| format!(":{n}"))
}

#[cfg(target_os = "linux")]
fn has_active_x11_display() -> bool {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixStream};

    let Ok(raw) = std::env::var("DISPLAY") else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let local_spec = trimmed
        .strip_prefix("unix:")
        .or_else(|| trimmed.strip_prefix(':'));
    if let Some(spec) = local_spec {
        let display_num = spec.split('.').next().unwrap_or("");
        if let Ok(n) = display_num.parse::<u32>() {
            let sock = format!("/tmp/.X11-unix/X{n}");
            if UnixStream::connect(&sock).is_ok() {
                return true;
            }
            if SocketAddr::from_abstract_name(sock.as_bytes())
                .is_ok_and(|addr| UnixStream::connect_addr(&addr).is_ok())
            {
                return true;
            }
            return false;
        }
        return false;
    }
    if trimmed.starts_with('/') {
        return UnixStream::connect(trimmed).is_ok();
    }
    // Non-local (TCP/SSH-forwarded) DISPLAY specifications are left to Xlib/winit.
    true
}

#[cfg(target_os = "linux")]
fn has_active_wayland_display() -> bool {
    let Ok(wl) = std::env::var("WAYLAND_DISPLAY") else {
        return false;
    };
    let trimmed = wl.trim();
    if trimmed.is_empty() {
        return false;
    }
    let sock_path = if std::path::Path::new(trimmed).is_absolute() {
        std::path::PathBuf::from(trimmed)
    } else if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        let rt = rt.trim();
        if rt.is_empty() {
            return false;
        }
        std::path::PathBuf::from(rt).join(trimmed)
    } else {
        return false;
    };
    std::os::unix::net::UnixStream::connect(sock_path).is_ok()
}

#[cfg(target_os = "linux")]
fn configure_linux_graphics_env() {
    if std::env::var_os("LIBGL_ALWAYS_SOFTWARE").is_none()
        && !desktop::has_accessible_dri_device()
    {
        std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
    }
    let has_wayland = has_active_wayland_display();
    let has_x11 = has_active_x11_display();
    if !has_wayland && std::env::var_os("WAYLAND_DISPLAY").is_some() {
        // Clear stale WAYLAND_DISPLAY so winit cleanly falls back to X11.
        std::env::remove_var("WAYLAND_DISPLAY");
    }
    if !has_x11 && !has_wayland {
        if let Some(display) = detect_active_x11_display() {
            std::env::set_var("DISPLAY", display);
        } else {
            eprintln!(
                "Persona Studio requires a graphical display (DISPLAY or WAYLAND_DISPLAY). On a headless Linux host, run under Xvfb (e.g. `xvfb-run -a personas-desktop`)."
            );
            std::process::exit(1);
        }
    }
}
