//! Compatible native renderers. Inputs are staged; only derived previews are written.
//! No shell, macros, generated programs, provider calls, or automatic installations.
use super::{drawing_layers::Register, loader, Body, Decoded, Source};
use std::{
    collections::HashMap,
    ffi::OsString,
    io::{Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;

const JOB_TIMEOUT: Duration = Duration::from_secs(45);
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_SCH_SIBLING_FILES: usize = 32;
const MAX_SCH_SIBLING_BYTES: u64 = 32 * 1024 * 1024;

#[cfg(target_arch = "aarch64")]
const MULTIARCH_LIB: &str = "aarch64-linux-gnu";
#[cfg(not(target_arch = "aarch64"))]
const MULTIARCH_LIB: &str = "x86_64-linux-gnu";

#[derive(Clone, Copy)]
enum Kind {
    Pdf,
    Html,
    Font,
    StillImage,
    Office,
    Board,
    Schematic,
    Footprint,
    Symbol,
    Video,
    Audio,
    Dxf,
    Cad,
    Scad,
    Hdf5,
    Blender,
    Gerber,
    Dwg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum KiCadKiface {
    Pcbnew,
    Eeschema,
}

impl KiCadKiface {
    fn label(self) -> &'static str {
        match self {
            Self::Pcbnew => "PCB/footprint (_pcbnew.kiface)",
            Self::Eeschema => "schematic/symbol (_eeschema.kiface)",
        }
    }
}

impl Kind {
    fn kicad_kiface(self) -> Option<KiCadKiface> {
        match self {
            Self::Board | Self::Footprint => Some(KiCadKiface::Pcbnew),
            Self::Schematic | Self::Symbol => Some(KiCadKiface::Eeschema),
            _ => None,
        }
    }
}

pub(super) struct Route {
    pub label: &'static str,
    pub extensions: &'static [&'static str],
    kind: Kind,
    tools: &'static [&'static str],
    python_modules: &'static [&'static str],
}

// Extend this registry and the matching preparation/page renderer together.
// A registered extension is not a promise that its optional renderer is installed.
pub(super) const ROUTES: &[Route] = &[
    Route {
        label: "Font specimen",
        extensions: &["ttf", "otf", "ttc", "otc", "woff", "woff2"],
        kind: Kind::Font,
        tools: &["python3"],
        python_modules: &["PIL"],
    },
    Route {
        label: "Still image · FFmpeg",
        extensions: &["avif", "heic", "heif", "jxl", "exr", "psd", "jp2", "j2k", "pcx"],
        kind: Kind::StillImage,
        tools: &["ffmpeg"],
        python_modules: &[],
    },
    Route {
        label: "HTML pages",
        extensions: &["html", "htm", "xhtml"],
        kind: Kind::Html,
        tools: &["pdfinfo", "pdftoppm"],
        python_modules: &[],
    },
    Route {
        label: "PDF pages · Poppler",
        extensions: &["pdf"],
        kind: Kind::Pdf,
        tools: &["pdfinfo", "pdftoppm"],
        python_modules: &[],
    },
    Route {
        label: "Office pages · LibreOffice + Poppler",
        extensions: &["doc", "docx", "odt", "rtf", "ppt", "pptx", "odp"],
        kind: Kind::Office,
        tools: &["soffice", "pdfinfo", "pdftoppm"],
        python_modules: &[],
    },
    Route {
        label: "PCB layers · KiCad CLI 9+",
        extensions: &["kicad_pcb"],
        kind: Kind::Board,
        tools: &["kicad-cli"],
        python_modules: &[],
    },
    Route {
        label: "Schematic sheets · KiCad CLI 9+",
        extensions: &["kicad_sch"],
        kind: Kind::Schematic,
        tools: &["kicad-cli"],
        python_modules: &[],
    },
    Route {
        label: "PCB footprint · KiCad CLI 9+",
        extensions: &["kicad_mod"],
        kind: Kind::Footprint,
        tools: &["kicad-cli"],
        python_modules: &[],
    },
    Route {
        label: "Schematic symbols · KiCad CLI 9+",
        extensions: &["kicad_sym"],
        kind: Kind::Symbol,
        tools: &["kicad-cli"],
        python_modules: &[],
    },
    Route {
        label: "DXF drawing · ezdxf",
        extensions: &["dxf"],
        kind: Kind::Dxf,
        tools: &["python3"],
        python_modules: &["ezdxf"],
    },
    Route {
        label: "STEP / IGES / FreeCAD · Open CASCADE",
        extensions: &["step", "stp", "iges", "igs", "fcstd"],
        kind: Kind::Cad,
        tools: &["python3"],
        python_modules: &["OCP"],
    },
    Route {
        label: "OpenSCAD model · OpenSCAD",
        extensions: &["scad"],
        kind: Kind::Scad,
        tools: &["openscad"],
        python_modules: &[],
    },
    Route {
        label: "HDF5 datasets · h5py",
        extensions: &["h5", "hdf5", "hdf"],
        kind: Kind::Hdf5,
        tools: &["python3"],
        python_modules: &["h5py"],
    },
    Route {
        label: "Blender scene · background GLB export",
        extensions: &["blend"],
        kind: Kind::Blender,
        tools: &["blender"],
        python_modules: &[],
    },
    Route {
        label: "Gerber / Excellon layer · Gerbonara / gerbv",
        extensions: &[
            "gbr", "ger", "gerber", "gtl", "gbl", "gts", "gbs", "gto", "gbo", "gtp", "gbp", "gko",
            "gml", "gm1", "gm2", "gm3", "drl", "xln", "exc",
        ],
        kind: Kind::Gerber,
        tools: &["python3"],
        python_modules: &["gerbonara"],
    },
    Route {
        label: "DWG drawing · LibreDWG + ezdxf",
        extensions: &["dwg"],
        kind: Kind::Dwg,
        tools: &["dwg2dxf", "python3"],
        python_modules: &["ezdxf"],
    },
    Route {
        label: "Video frame inspection · FFmpeg",
        extensions: &[
            "mp4", "mov", "webm", "avi", "mkv", "m4v", "mpeg", "mpg", "ogv", "vob", "wmv", "flv",
        ],
        kind: Kind::Video,
        tools: &["ffprobe", "ffmpeg"],
        python_modules: &[],
    },
    Route {
        label: "Audio waveform · FFmpeg",
        extensions: &[
            "wav", "mp3", "ogg", "oga", "opus", "flac", "m4a", "aac", "aif", "aiff", "wma", "ac3",
        ],
        kind: Kind::Audio,
        tools: &["ffmpeg"],
        python_modules: &[],
    },
];

pub(super) fn route(extension: &str) -> Option<&'static Route> {
    ROUTES.iter().find(|route| {
        route.extensions.contains(&extension)
            || (matches!(route.kind, Kind::Gerber)
                && crate::desktop::renderers::probe::is_numbered_gerber_ext(extension))
    })
}

fn is_executable_file(path: &Path) -> bool {
    ai_personas::platform::is_executable_file(path)
}

pub(super) fn executable(name: &str) -> Option<PathBuf> {
    if name == "kicad-cli" {
        if let Some(env_path) = std::env::var_os("KICAD_CLI") {
            let path = PathBuf::from(env_path);
            if !path.as_os_str().is_empty() && is_executable_file(&path) {
                return ai_personas::platform::canonicalize(&path).ok();
            }
        }
    }
    let office_names = ["soffice", "libreoffice"];
    #[cfg(windows)]
    let python_names = ["python3", "python"];
    let single_name = [name];
    #[cfg(windows)]
    let candidates: &[&str] = if name == "soffice" {
        &office_names
    } else if name == "python3" {
        &python_names
    } else {
        &single_name
    };
    #[cfg(not(windows))]
    let candidates: &[&str] = if name == "soffice" {
        &office_names
    } else {
        &single_name
    };
    if let Some(path_env) = std::env::var_os("PATH") {
        for folder in std::env::split_paths(&path_env) {
            // Never discover an executable in the generated file's working directory.
            if !folder.is_absolute() {
                continue;
            }
            for candidate in candidates {
                for path in ai_personas::platform::executable_candidates(&folder, candidate) {
                    if is_executable_file(&path) {
                        return ai_personas::platform::canonicalize(&path).ok();
                    }
                }
            }
        }
    }
    let home = ai_personas::platform::home_dir().filter(|p| p.is_absolute());
    let mut fallbacks = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if name == "kicad-cli" {
            fallbacks.push(PathBuf::from(
                "/Applications/KiCad/KiCad.app/Contents/MacOS/kicad-cli",
            ));
            if let Some(h) = &home {
                fallbacks.push(h.join("Applications/KiCad/KiCad.app/Contents/MacOS/kicad-cli"));
            }
        } else if name == "openscad" {
            fallbacks.push(PathBuf::from(
                "/Applications/OpenSCAD.app/Contents/MacOS/OpenSCAD",
            ));
        } else if name == "soffice" {
            fallbacks.push(PathBuf::from(
                "/Applications/LibreOffice.app/Contents/MacOS/soffice",
            ));
        } else if name == "blender" {
            fallbacks.push(PathBuf::from(
                "/Applications/Blender.app/Contents/MacOS/Blender",
            ));
        }
        for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
            for candidate in candidates {
                fallbacks.push(Path::new(dir).join(candidate));
            }
        }
    }
    #[cfg(windows)]
    {
        let program_roots: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)"]
            .iter()
            .filter_map(|k| std::env::var_os(k).filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .collect();
        if name == "kicad-cli" {
            let mut kicad_roots: Vec<PathBuf> =
                program_roots.iter().map(|r| r.join("KiCad")).collect();
            if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
                kicad_roots.push(PathBuf::from(local).join("Programs").join("KiCad"));
            }
            for kicad_root in kicad_roots {
                if let Ok(entries) = std::fs::read_dir(&kicad_root) {
                    let mut versions: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.is_dir())
                        .collect();
                    versions.sort();
                    versions.reverse();
                    for ver in versions {
                        fallbacks.push(ver.join("bin").join("kicad-cli.exe"));
                    }
                }
                fallbacks.push(kicad_root.join("bin").join("kicad-cli.exe"));
            }
        } else if name == "openscad" {
            for root in &program_roots {
                fallbacks.push(root.join("OpenSCAD").join("openscad.exe"));
            }
        } else if name == "soffice" {
            for root in &program_roots {
                fallbacks.push(root.join("LibreOffice").join("program").join("soffice.exe"));
            }
        }
    }
    #[cfg(not(windows))]
    {
        if name == "kicad-cli" {
            if let Some(h) = &home {
                fallbacks.push(h.join(".local/bin/kicad-cli"));
            }
            fallbacks.push(PathBuf::from("/usr/bin/kicad-cli"));
            fallbacks.push(PathBuf::from("/usr/local/bin/kicad-cli"));
            if let Some(h) = &home {
                fallbacks.push(h.join(".local/opt/iris-kicad9-ppa/usr/bin/kicad-cli"));
            }
        } else if name == "openscad" {
            if let Some(h) = &home {
                fallbacks.push(h.join(".local/bin/openscad"));
            }
            fallbacks.push(PathBuf::from("/usr/bin/openscad"));
            fallbacks.push(PathBuf::from("/usr/local/bin/openscad"));
        }
    }
    #[cfg(windows)]
    let _ = &home;
    for path in fallbacks {
        if is_executable_file(&path) {
            return ai_personas::platform::canonicalize(&path).ok();
        }
    }
    None
}

fn kicad_exe_root(exe: &Path) -> Option<PathBuf> {
    let bin = exe.parent()?;
    let parent = bin.parent()?;
    if parent.file_name().and_then(|s| s.to_str()) == Some("usr") {
        parent.parent().map(Path::to_path_buf)
    } else {
        Some(parent.to_path_buf())
    }
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if dir.is_dir() && !dirs.contains(&dir) {
        dirs.push(dir);
    }
}

fn kicad_ld_library_path(exe: &Path) -> Option<OsString> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(custom) = std::env::var_os("KICAD_LIB_DIRS") {
        for dir in std::env::split_paths(&custom) {
            push_unique_dir(&mut dirs, dir);
        }
    }
    let is_system_install = exe.starts_with("/usr/bin") || exe.starts_with("/usr/local/bin");
    if !is_system_install {
        if let Some(root) = kicad_exe_root(exe) {
            if root != Path::new("/") {
                push_unique_dir(&mut dirs, root.join("usr/lib").join(MULTIARCH_LIB));
                push_unique_dir(
                    &mut dirs,
                    root.join("usr/lib").join(MULTIARCH_LIB).join("kicad"),
                );
                push_unique_dir(&mut dirs, root.join("lib").join(MULTIARCH_LIB));
                push_unique_dir(
                    &mut dirs,
                    root.join("lib").join(MULTIARCH_LIB).join("kicad"),
                );
                push_unique_dir(&mut dirs, root.join("usr/lib"));
                push_unique_dir(&mut dirs, root.join("lib"));
            }
        }
    }
    if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
        for dir in std::env::split_paths(&existing) {
            push_unique_dir(&mut dirs, dir);
        }
    }
    if !is_system_install {
        let home = ai_personas::platform::home_dir().filter(|p| p.is_absolute());
        if let Some(h) = &home {
            push_unique_dir(
                &mut dirs,
                h.join(".local/share/iris-kicad9-deps/usr/lib")
                    .join(MULTIARCH_LIB),
            );
            push_unique_dir(
                &mut dirs,
                h.join(".local/opt/iris-kicad/usr/lib").join(MULTIARCH_LIB),
            );
            push_unique_dir(
                &mut dirs,
                h.join(".local/opt/iris-kicad/usr/lib")
                    .join(MULTIARCH_LIB)
                    .join("kicad"),
            );
            push_unique_dir(
                &mut dirs,
                h.join(".local/opt/iris-apt-jammy/usr/lib")
                    .join(MULTIARCH_LIB),
            );
        }
    }
    if dirs.is_empty() {
        None
    } else {
        std::env::join_paths(dirs).ok()
    }
}

fn kicad_xdg_data_dirs(exe: &Path) -> Option<OsString> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(root) = kicad_exe_root(exe) {
        if root != Path::new("/") {
            push_unique_dir(&mut dirs, root.join("usr/share"));
            push_unique_dir(&mut dirs, root.join("share"));
        }
    }
    if dirs.is_empty() {
        return None;
    }
    if let Some(existing) = std::env::var_os("XDG_DATA_DIRS") {
        for dir in std::env::split_paths(&existing) {
            push_unique_dir(&mut dirs, dir);
        }
    } else {
        push_unique_dir(&mut dirs, PathBuf::from("/usr/local/share"));
        push_unique_dir(&mut dirs, PathBuf::from("/usr/share"));
    }
    std::env::join_paths(dirs).ok()
}

fn configure_kicad_env(cmd: &mut Command, exe: &Path) {
    if let Some(ld_path) = kicad_ld_library_path(exe) {
        cmd.env("LD_LIBRARY_PATH", ld_path);
    }
    if let Some(data_dirs) = kicad_xdg_data_dirs(exe) {
        cmd.env("XDG_DATA_DIRS", data_dirs);
    }
}

#[cfg(all(
    target_os = "linux",
    target_endian = "little",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn deny_network(command: &mut Command) {
    // Allow AF_UNIX (1) local IPC required by GTK/wxWidgets/Cairo subprocesses,
    // while denying AF_INET (2), AF_INET6 (10), and all other non-Unix domains
    // (plus foreign syscall architectures) with EPERM so subprocesses cannot
    // open network sockets.
    const SECCOMP_DATA_NR_OFFSET: u32 = 0;
    const SECCOMP_DATA_ARCH_OFFSET: u32 = 4;
    const SECCOMP_DATA_ARG0_OFFSET: u32 = 16;
    #[cfg(target_arch = "x86_64")]
    const EXPECTED_AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const EXPECTED_AUDIT_ARCH: u32 = 0xC000_00B7;

    let ins = |code: u16, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let ld = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    let eq = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    let ret = (libc::BPF_RET | libc::BPF_K) as u16;
    let eperm = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    let filter = [
        ins(ld, 0, 0, SECCOMP_DATA_ARCH_OFFSET),
        ins(eq, 1, 0, EXPECTED_AUDIT_ARCH),
        ins(ret, 0, 0, eperm),
        ins(ld, 0, 0, SECCOMP_DATA_NR_OFFSET),
        ins(eq, 1, 0, libc::SYS_socket as u32),
        ins(eq, 0, 3, libc::SYS_socketpair as u32),
        ins(ld, 0, 0, SECCOMP_DATA_ARG0_OFFSET),
        ins(eq, 1, 0, libc::AF_UNIX as u32),
        ins(ret, 0, 0, eperm),
        ins(ret, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    // SAFETY: only prctl and errno inspection run in the forked child. The BPF
    // program and its pointer remain valid until the kernel copies the filter.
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
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(all(
    target_os = "linux",
    not(all(
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))
))]
fn fallback_audit_arch() -> Option<u32> {
    #[cfg(all(target_arch = "x86", target_endian = "little"))]
    return Some(0x4000_0003); // AUDIT_ARCH_I386
    #[cfg(all(target_arch = "arm", target_endian = "little"))]
    return Some(0x4000_0028); // AUDIT_ARCH_ARM
    #[cfg(all(target_arch = "riscv64", target_endian = "little"))]
    return Some(0xC000_00F3); // AUDIT_ARCH_RISCV64
    #[cfg(all(target_arch = "riscv32", target_endian = "little"))]
    return Some(0x4000_00F3); // AUDIT_ARCH_RISCV32
    #[cfg(all(target_arch = "powerpc64", target_endian = "little"))]
    return Some(0xC000_0015); // AUDIT_ARCH_PPC64LE
    #[cfg(all(target_arch = "powerpc64", target_endian = "big"))]
    return Some(0x8000_0015); // AUDIT_ARCH_PPC64
    #[cfg(all(target_arch = "powerpc", target_endian = "big"))]
    return Some(0x0000_0014); // AUDIT_ARCH_PPC
    #[cfg(all(target_arch = "s390x", target_endian = "big"))]
    return Some(0x8000_0016); // AUDIT_ARCH_S390X
    #[cfg(all(target_arch = "loongarch64", target_endian = "little"))]
    return Some(0xC000_0102); // AUDIT_ARCH_LOONGARCH64
    #[allow(unreachable_code)]
    None
}

#[cfg(all(
    target_os = "linux",
    not(all(
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))
))]
fn deny_network(command: &mut Command) {
    // Fallback for non-x86_64/aarch64 Linux targets: validate seccomp_data.arch
    // before checking syscall numbers, and fail closed on unknown architectures.
    const SECCOMP_DATA_NR_OFFSET: u32 = 0;
    const SECCOMP_DATA_ARCH_OFFSET: u32 = 4;
    let Some(expected_arch) = fallback_audit_arch() else {
        unsafe {
            command.pre_exec(|| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "seccomp architecture audit constant unavailable",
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
    let filter = [
        ins(ld, 0, 0, SECCOMP_DATA_ARCH_OFFSET),
        ins(eq, 1, 0, expected_arch),
        ins(ret, 0, 0, eperm),
        ins(ld, 0, 0, SECCOMP_DATA_NR_OFFSET),
        ins(eq, 1, 0, libc::SYS_socket as u32),
        ins(eq, 0, 1, libc::SYS_connect as u32),
        ins(ret, 0, 0, eperm),
        ins(ret, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    // SAFETY: only prctl and errno inspection run in the forked child. The BPF
    // program and its pointer remain valid until the kernel copies the filter.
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
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn summarize_kicad_error(output: &str) -> String {
    let useful = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.contains("api.v1.schema.json"))
        .find(|line| {
            line.contains("Failed to load")
                || line.contains("cannot open shared object")
                || line.contains("Error:")
        })
        .or_else(|| {
            output
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.contains("api.v1.schema.json"))
        });
    match useful {
        Some(line) => line.chars().take(220).collect(),
        None => "shared library or kiface failed to load".to_owned(),
    }
}

fn kicad_kiface_available(kiface: KiCadKiface) -> Result<(), String> {
    let Some(exe) = executable("kicad-cli") else {
        return Err(
            "Missing renderer: kicad-cli. Install it on this computer and reload the preview."
                .into(),
        );
    };
    let ld_path = kicad_ld_library_path(&exe);
    let cache_key = (exe.clone(), ld_path, kiface);
    type KifaceCacheMap = HashMap<(PathBuf, Option<OsString>, KiCadKiface), Result<(), String>>;
    static CACHE: OnceLock<Mutex<KifaceCacheMap>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(cached) = guard.get(&cache_key) {
            return cached.clone();
        }
    }

    let result = (|| -> Result<(), String> {
        let dir = tempfile::Builder::new()
            .prefix("personas-kicad-probe-")
            .tempdir()
            .map_err(|e| format!("Could not stage KiCad probe: {e}"))?;
        let folder = dir.path();
        let mut log = tempfile::tempfile().map_err(|e| e.to_string())?;

        let (command_args, expected_file, expected_dir) = match kiface {
            KiCadKiface::Pcbnew => {
                let pcb = folder.join("probe.kicad_pcb");
                let out = folder.join("probe.svg");
                std::fs::write(&pcb, b"(kicad_pcb (version 20240108) (generator \"probe\"))\n")
                    .map_err(|e| e.to_string())?;
                let mut a = args(&[
                    "pcb",
                    "export",
                    "svg",
                    "--mode-single",
                    "--page-size-mode",
                    "2",
                    "--exclude-drawing-sheet",
                    "--layers",
                    "F.Cu,Edge.Cuts",
                    "--output",
                ]);
                a.push(out.as_os_str().into());
                a.push(pcb.as_os_str().into());
                (a, Some(out), None)
            }
            KiCadKiface::Eeschema => {
                let sch = folder.join("probe.kicad_sch");
                let out_dir = folder.join("sheets");
                std::fs::create_dir(&out_dir).map_err(|e| e.to_string())?;
                std::fs::write(&sch, b"(kicad_sch (version 20231120) (generator \"probe\"))\n")
                    .map_err(|e| e.to_string())?;
                let mut a = args(&["sch", "export", "svg", "--output"]);
                a.push(out_dir.as_os_str().into());
                a.push(sch.as_os_str().into());
                (a, None, Some(out_dir))
            }
        };

        let mut cmd = Command::new(&exe);
        ai_personas::platform::apply_clean_env(&mut cmd, folder, true);
        cmd.args(&command_args)
            .current_dir(folder)
            .env("XDG_CACHE_HOME", folder)
            .env("XDG_CONFIG_HOME", folder)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log.try_clone().map_err(|e| e.to_string())?);
        ai_personas::platform::configure_no_window(&mut cmd);
        ai_personas::platform::configure_process_group(&mut cmd);
        configure_kicad_env(&mut cmd, &exe);
        #[cfg(target_os = "linux")]
        deny_network(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Could not start kicad-cli: {e}"))?;
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                _ => {
                    ai_personas::platform::kill_process_tree(&mut child);
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let mut bytes = Vec::new();
        let _ = log.seek(SeekFrom::Start(0));
        let _ = log.by_ref().take(64 * 1024).read_to_end(&mut bytes);
        let output = String::from_utf8_lossy(&bytes);

        let Some(status) = status else {
            return Err(format!(
                "KiCad CLI {} probe timed out after {}s.",
                kiface.label(),
                PROBE_TIMEOUT.as_secs()
            ));
        };
        if !status.success() {
            let reason = summarize_kicad_error(&output);
            return Err(format!(
                "KiCad CLI {} SVG export unavailable: {reason}",
                kiface.label()
            ));
        }
        let produced_svg = if let Some(out) = expected_file {
            std::fs::metadata(&out).is_ok_and(|m| m.is_file() && m.len() > 0)
        } else if let Some(out_dir) = expected_dir {
            std::fs::read_dir(&out_dir)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|e| e.path())
                .any(|p| {
                    p.is_file()
                        && p.extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
                        && std::fs::metadata(&p).is_ok_and(|m| m.len() > 0)
                })
        } else {
            false
        };
        if !produced_svg {
            let reason = summarize_kicad_error(&output);
            return Err(format!(
                "KiCad CLI {} produced no SVG output: {reason}",
                kiface.label()
            ));
        }
        Ok(())
    })();

    if let Ok(mut guard) = cache.lock() {
        guard.insert(cache_key, result.clone());
    }
    result
}

fn python_module_available(module: &str) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(&available) = guard.get(module) {
            return available;
        }
    }
    let Some(python) = executable("python3") else {
        return false;
    };
    let stage = std::env::temp_dir();
    let mut cmd = Command::new(python);
    ai_personas::platform::apply_clean_env(&mut cmd, &stage, true);
    #[cfg(not(windows))]
    cmd.env_remove("HOME");
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        cmd.env("APPDATA", appdata);
    }
    cmd.args([
        "-E",
        "-c",
        "import importlib.util, sys; sys.exit(0 if importlib.util.find_spec(sys.argv[1]) is not None else 1)",
        module,
    ])
    .env("LC_ALL", "C")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    ai_personas::platform::configure_no_window(&mut cmd);
    ai_personas::platform::configure_process_group(&mut cmd);
    #[cfg(target_os = "linux")]
    deny_network(&mut cmd);
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(15));
            }
            _ => {
                ai_personas::platform::kill_process_tree(&mut child);
                let _ = child.wait();
                break false;
            }
        }
    };
    if let Ok(mut guard) = cache.lock() {
        guard.insert(module.to_owned(), ok);
    }
    ok
}

impl Route {
    pub fn availability(&self) -> Result<(), String> {
        if let Some(kiface) = self.kind.kicad_kiface() {
            return kicad_kiface_available(kiface);
        }
        if matches!(self.kind, Kind::Gerber) {
            if executable("gerbv").is_some()
                || (executable("python3").is_some() && python_module_available("gerbonara"))
            {
                return Ok(());
            }
            return Err(
                "Missing Gerber renderer: install gerbv or Python package gerbonara and reload the preview."
                    .into(),
            );
        }
        let missing: Vec<_> = self
            .tools
            .iter()
            .filter(|name| executable(name).is_none())
            .copied()
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "Missing renderer: {}. Install it on this computer and reload the preview.",
                missing.join(", ")
            ));
        }
        let missing_py: Vec<_> = self
            .python_modules
            .iter()
            .filter(|module| !python_module_available(module))
            .copied()
            .collect();
        if !missing_py.is_empty() {
            return Err(format!(
                "Missing Python package(s) for python3: {}. Install them and reload the preview.",
                missing_py.join(", ")
            ));
        }
        Ok(())
    }
}

enum DerivedKind {
    Svg,
    Mesh,
    Json,
    Image,
}
enum Pages {
    Derived(PathBuf, DerivedKind),
    Pdf(PathBuf, usize),
    Svg(Vec<PathBuf>),
    Board(PathBuf),
    Video(PathBuf, f64),
    Audio(PathBuf),
}

pub(super) struct Document {
    directory: tempfile::TempDir,
    pages: Pages,
    pub kind: &'static str,
    pub media: bool,
    pub labels: Vec<String>,
    pub summary: String,
    pub diagnostics: String,
    pub layers: Option<Register>,
    pub white_background: bool,
}

impl Document {
    pub fn pdf_count(&self) -> Option<usize> {
        match self.pages {
            Pages::Pdf(_, count) => Some(count),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(in crate::desktop) struct Cancellation {
    cancelled: Arc<AtomicBool>,
    process: Mutex<Option<Child>>,
}

impl Cancellation {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(super) fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let child = self
            .process
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(child) = child {
            Self::reap_async(child);
        }
    }

    fn reap_async(child: Child) {
        // Detach process-tree termination and wait() onto a dedicated reaper thread
        // so calling cancel() from the egui UI thread never blocks on taskkill or wait().
        let slot = Arc::new(Mutex::new(Some(child)));
        let worker_slot = Arc::clone(&slot);
        if std::thread::Builder::new()
            .name("preview-reaper".into())
            .spawn(move || {
                if let Some(mut child) = worker_slot
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take()
                {
                    ai_personas::platform::kill_process_tree(&mut child);
                    let _ = child.wait();
                }
            })
            .is_err()
        {
            if let Some(mut child) = slot
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            {
                ai_personas::platform::kill_process_tree(&mut child);
                let _ = child.wait();
            }
        }
    }
}

fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(|value| OsString::from(*value)).collect()
}
fn cancelled(cancel: &Cancellation) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err("Preview request cancelled.".into())
    } else {
        Ok(())
    }
}

fn run(
    name: &str,
    arguments: &[OsString],
    folder: &Path,
    cancel: &Cancellation,
) -> Result<String, String> {
    cancelled(cancel)?;
    let exe = executable(name)
        .ok_or_else(|| format!("{name} is not installed or is unavailable on PATH."))?;
    let mut log = tempfile::tempfile().map_err(|e| e.to_string())?;
    let started = Instant::now();
    {
        // Check cancellation before spawning and never hold `cancel.process.lock()`
        // across `cmd.spawn()` so UI cancellation never blocks on process creation.
        cancelled(cancel)?;
        let mut cmd = Command::new(&exe);
        ai_personas::platform::apply_clean_env(&mut cmd, folder, true);
        cmd.args(arguments)
            .current_dir(folder)
            .env("XDG_CACHE_HOME", folder)
            .env("XDG_CONFIG_HOME", folder)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log.try_clone().map_err(|e| e.to_string())?);
        ai_personas::platform::configure_no_window(&mut cmd);
        ai_personas::platform::configure_process_group(&mut cmd);
        // For python3 -E, omit HOME on Unix (and preserve APPDATA on Windows) so
        // site.getusersitepackages() resolves user packages (ezdxf, gerbonara,
        // h5py, OCP, PIL) while keeping caches isolated in `folder`.
        if name == "python3" {
            #[cfg(not(windows))]
            cmd.env_remove("HOME");
            #[cfg(windows)]
            if let Some(appdata) = std::env::var_os("APPDATA") {
                cmd.env("APPDATA", appdata);
            }
            cmd.env("MPLCONFIGDIR", folder);
        }
        if name == "openscad" {
            cmd.env("QT_QPA_PLATFORM", "offscreen")
                .env("XDG_RUNTIME_DIR", folder);
        }
        if name == "kicad-cli" {
            configure_kicad_env(&mut cmd, &exe);
        }
        #[cfg(target_os = "linux")]
        deny_network(&mut cmd);
        let child = cmd
            .spawn()
            .map_err(|e| format!("Could not start {name}: {e}"))?;
        let mut stale_child = None;
        let raced_child = {
            let mut process = cancel
                .process
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            // Closing the viewer must not race a converter starting after cancellation.
            if cancel.is_cancelled() {
                Some(child)
            } else {
                stale_child = process.replace(child);
                None
            }
        };
        if let Some(prev) = stale_child {
            Cancellation::reap_async(prev);
        }
        if let Some(child) = raced_child {
            Cancellation::reap_async(child);
            return Err("Preview request cancelled.".into());
        }
    }
    let status = loop {
        enum PollOutcome {
            Running,
            Exited(std::process::ExitStatus),
            Cancelled(Option<Child>),
            TimedOut(Option<Child>),
            WaitError(Option<Child>, std::io::Error),
        }
        let outcome = {
            let mut process = cancel
                .process
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if cancel.is_cancelled() {
                PollOutcome::Cancelled(process.take())
            } else if started.elapsed() >= JOB_TIMEOUT {
                PollOutcome::TimedOut(process.take())
            } else if let Some(child) = process.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        *process = None;
                        PollOutcome::Exited(status)
                    }
                    Ok(None) => PollOutcome::Running,
                    Err(error) => PollOutcome::WaitError(process.take(), error),
                }
            } else {
                PollOutcome::Cancelled(None)
            }
        };
        match outcome {
            PollOutcome::Running => std::thread::sleep(Duration::from_millis(40)),
            PollOutcome::Exited(status) => break status,
            PollOutcome::Cancelled(child) => {
                if let Some(child) = child {
                    Cancellation::reap_async(child);
                }
                return Err("Preview request cancelled.".into());
            }
            PollOutcome::TimedOut(child) => {
                if let Some(child) = child {
                    Cancellation::reap_async(child);
                }
                return Err(format!(
                    "{name} timed out after {} seconds and was terminated.",
                    JOB_TIMEOUT.as_secs()
                ));
            }
            PollOutcome::WaitError(child, error) => {
                if let Some(child) = child {
                    Cancellation::reap_async(child);
                }
                return Err(format!("Could not observe {name}: {error}"));
            }
        }
    };
    log.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
    log.by_ref()
        .take(MAX_LOG_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let output = String::from_utf8_lossy(&bytes).into_owned();
    if !status.success() {
        return Err(format!("{name} failed ({status}).\n{output}"));
    }
    cancelled(cancel)?;
    Ok(output)
}

/// Run the bundled adapter, never a program from the ZIP. Members have numeric
/// filenames in staging; their original names are labels in the input manifest.
pub(in crate::desktop) fn cam_layers(folder: &Path, cancel: &Cancellation) -> Result<String, String> {
    let script = folder.join("cam_layers.py");
    std::fs::write(&script, include_str!("cam_layers.py")).map_err(|e| e.to_string())?;
    run("python3", &["-E".into(), script.into_os_string()], folder, cancel)
}

fn run_python(
    mode: &str,
    input: &Path,
    output: &Path,
    folder: &Path,
    cancel: &Cancellation,
) -> Result<String, String> {
    let script = folder.join("native_renderers.py");
    std::fs::write(&script, include_str!("native_renderers.py")).map_err(|e| e.to_string())?;
    // Use the trusted staged script directory, ignoring ambient PYTHONPATH.
    // Keep normal installed user packages available (h5py, OCP, ezdxf).
    // Selected artifacts live in a separate input directory, not on sys.path.
    let mut command = args(&["-E"]);
    command.extend([
        script.into_os_string(),
        mode.into(),
        input.as_os_str().into(),
        output.as_os_str().into(),
    ]);
    run("python3", &command, folder, cancel)
}

pub(super) fn archive(
    reader: &mut impl Read,
    format: super::ArchiveFormat,
    member: Option<(usize, &str)>,
    cancel: &Cancellation,
) -> Result<std::fs::File, String> {
    cancelled(cancel)?;
    let directory = tempfile::Builder::new()
        .prefix("personas-archive-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let folder = directory.path();
    let input = folder.join("archive");
    let output = folder.join("result");
    let script = folder.join("archive_reader.py");
    super::input::copy(
        reader,
        &mut std::fs::File::create(&input).map_err(|e| e.to_string())?,
        cancel,
    )?;
    std::fs::write(
        &script,
        if matches!(format, super::ArchiveFormat::System) {
            include_str!("system_archive.py")
        } else {
            include_str!("archive_reader.py")
        },
    )
    .map_err(|e| e.to_string())?;
    // Standard-library parser. Member paths are never used as filesystem destinations.
    let mut command = args(&["-I"]);
    command.extend([
        script.into_os_string(),
        input.into_os_string(),
        output.as_os_str().into(),
    ]);
    if let Some((index, name)) = member {
        command.extend([index.to_string().into(), name.into()]);
    }
    run("python3", &command, folder, cancel)?;
    cancelled(cancel)?;
    std::fs::File::open(output).map_err(|e| e.to_string())
}

fn is_single_normal_filename(name: &std::ffi::OsStr) -> bool {
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    )
}

fn copy_bounded_sibling(
    src: &Path,
    dest: &Path,
    max_bytes: u64,
    cancel: &Cancellation,
) -> Result<Option<u64>, String> {
    cancelled(cancel)?;
    let Ok(mut reader) = std::fs::File::open(src) else {
        return Ok(None);
    };
    let Ok(mut writer) = std::fs::File::create(dest) else {
        return Ok(None);
    };
    let mut limited = reader.by_ref().take(max_bytes.saturating_add(1));
    let copied = match std::io::copy(&mut limited, &mut writer) {
        Ok(n) => n,
        Err(_) => {
            let _ = std::fs::remove_file(dest);
            return Ok(None);
        }
    };
    if copied > max_bytes {
        let _ = std::fs::remove_file(dest);
        return Ok(None);
    }
    Ok(Some(copied))
}

fn stage_schematic_siblings(
    src_path: &Path,
    input_dir: &Path,
    primary_staged: &Path,
    cancel: &Cancellation,
) -> Result<usize, String> {
    let Some(parent) = src_path.parent() else {
        return Ok(0);
    };
    let Ok(read_dir) = std::fs::read_dir(parent) else {
        return Ok(0);
    };
    let primary_staged_name = primary_staged.file_name();
    let primary_stem = src_path.file_stem();

    let mut matching_pro: Option<(OsString, PathBuf, u64)> = None;
    let mut sibling_sch: Vec<(OsString, PathBuf, u64)> = Vec::new();

    for entry in read_dir.flatten() {
        cancelled(cancel)?;
        let file_name = entry.file_name();
        if !is_single_normal_filename(&file_name) {
            continue;
        }
        if primary_staged_name == Some(file_name.as_os_str()) {
            continue;
        }
        let entry_path = parent.join(&file_name);
        if entry_path == src_path {
            continue;
        }
        // Use symlink_metadata so symlinks cannot escape the source directory.
        let Ok(meta) = std::fs::symlink_metadata(&entry_path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(ext) = entry_path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if ext.eq_ignore_ascii_case("kicad_pro") {
            if primary_stem.is_some() && entry_path.file_stem() == primary_stem {
                matching_pro = Some((file_name, entry_path, meta.len()));
            }
        } else if ext.eq_ignore_ascii_case("kicad_sch") {
            sibling_sch.push((file_name, entry_path, meta.len()));
        }
    }

    sibling_sch.sort_by(|a, b| a.0.cmp(&b.0));

    let mut staged_files = 0usize;
    let mut staged_bytes = 0u64;

    if let Some((file_name, entry_path, len)) = matching_pro {
        if len <= MAX_SCH_SIBLING_BYTES {
            let remaining = MAX_SCH_SIBLING_BYTES.saturating_sub(staged_bytes);
            if let Some(copied) =
                copy_bounded_sibling(&entry_path, &input_dir.join(&file_name), remaining, cancel)?
            {
                staged_bytes = staged_bytes.saturating_add(copied);
                staged_files += 1;
            }
        }
    }

    let mut sch_count = 0usize;
    for (file_name, entry_path, len) in sibling_sch {
        cancelled(cancel)?;
        if sch_count >= MAX_SCH_SIBLING_FILES {
            break;
        }
        let remaining = MAX_SCH_SIBLING_BYTES.saturating_sub(staged_bytes);
        if len > remaining {
            continue;
        }
        if let Some(copied) =
            copy_bounded_sibling(&entry_path, &input_dir.join(&file_name), remaining, cancel)?
        {
            staged_bytes = staged_bytes.saturating_add(copied);
            sch_count += 1;
            staged_files += 1;
        }
    }

    Ok(staged_files)
}

fn export_board_page(
    input: &Path,
    index: usize,
    folder: &Path,
    pending: &Path,
    dest: &Path,
    cancel: &Cancellation,
) -> Result<String, String> {
    let layers = [
        "F.Cu,F.SilkS,Edge.Cuts",
        "B.Cu,B.SilkS,Edge.Cuts",
        "Edge.Cuts",
    ][index];
    let pending_svg = pending.with_extension("svg");
    let mut command = args(&[
        "pcb",
        "export",
        "svg",
        "--mode-single",
        "--page-size-mode",
        "2",
        "--exclude-drawing-sheet",
        "--layers",
        layers,
        "--output",
    ]);
    command.push(pending_svg.as_os_str().into());
    if index == 1 {
        command.push("--mirror".into());
    }
    command.push(input.as_os_str().into());
    let output = run("kicad-cli", &command, folder, cancel)?;
    if !std::fs::metadata(&pending_svg).is_ok_and(|m| m.is_file() && m.len() > 0) {
        let _ = std::fs::remove_file(&pending_svg);
        return Err("KiCad returned no PCB SVG output. No board preview was inferred.".into());
    }
    std::fs::rename(&pending_svg, dest).map_err(|e| e.to_string())?;
    Ok(output)
}

fn collect_exported_svgs(
    output_dir: &Path,
    empty_msg: &str,
) -> Result<(Vec<PathBuf>, Vec<String>), String> {
    let mut files = std::fs::read_dir(output_dir)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
                && std::fs::metadata(path).is_ok_and(|m| m.len() > 0)
        })
        .collect::<Vec<_>>();
    files.sort();
    if files.is_empty() {
        return Err(empty_msg.into());
    }
    let labels = files
        .iter()
        .map(|path| {
            path.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    Ok((files, labels))
}

fn pdf_pages(path: &Path, folder: &Path, cancel: &Cancellation) -> Result<(usize, String), String> {
    let output = run("pdfinfo", &[path.as_os_str().into()], folder, cancel)?;
    let pages = output
        .lines()
        .find_map(|line| line.strip_prefix("Pages:")?.trim().parse::<usize>().ok())
        .filter(|count| *count > 0)
        .ok_or("PDF page count was unavailable; no substitute page count was inferred.")?;
    Ok((pages, output))
}

pub(super) fn prepare(
    source: &Source,
    file: &mut std::fs::File,
    extension: &str,
    route: &Route,
    cancel: &Cancellation,
) -> Result<Arc<Document>, String> {
    route.availability()?;
    cancelled(cancel)?;
    let directory = tempfile::Builder::new()
        .prefix("personas-render-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let folder = directory.path();
    let input_dir = folder.join("input");
    std::fs::create_dir(&input_dir).map_err(|e| e.to_string())?;
    let name = source.name();
    let name = Path::new(&name)
        .file_name()
        .ok_or("The selected file has no filename.")?;
    let mut input = input_dir.join(name);
    // Preserve multi-dot stems (e.g. `board.v1`) by appending the detected extension
    // rather than clobbering the trailing segment with `set_extension`.
    let has_matching_ext = input
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(extension));
    if !has_matching_ext && !extension.is_empty() {
        let mut staged_name = input.file_name().unwrap_or_default().to_os_string();
        staged_name.push(".");
        staged_name.push(extension);
        input.set_file_name(staged_name);
    }
    file.rewind().map_err(|e| e.to_string())?;
    super::input::copy(
        file,
        &mut std::fs::File::create(&input).map_err(|e| e.to_string())?,
        cancel,
    )?;
    cancelled(cancel)?;
    let mut diagnostics = String::new();
    let mut layers = None;
    let (pages, labels, summary) = match route.kind {
        Kind::Html => {
            let source_bytes = std::fs::read(&input).map_err(|e| e.to_string())?;
            let resources = super::formats::html_resources(source, &source_bytes)?;
            let printed = ai_personas::document_print::print_html_with_control(
                &source_bytes,
                &resources,
                || cancel.is_cancelled(),
            )?;
            let pdf = folder.join("document.pdf");
            std::fs::write(&pdf, printed.pdf).map_err(|e| e.to_string())?;
            let count = printed.pages as usize;
            if count == 0 {
                return Err("The printed document contains no pages.".into());
            }
            (Pages::Pdf(pdf, count), Vec::new(), "HTML print layout".into())
        }
        Kind::Pdf | Kind::Office => {
            let pdf = if matches!(route.kind, Kind::Office) {
                let profile = folder.join("office-profile");
                std::fs::create_dir_all(profile.join("user")).map_err(|e| e.to_string())?;
                // Document rendering uses an isolated profile, never a running user session.
                // These are LibreOffice's documented configuration properties, not a sandbox.
                std::fs::write(
                    profile.join("user/registrymodifications.xcu"),
                    br#"<?xml version="1.0"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry">
 <item oor:path="/org.openoffice.Office.Common/Security/Scripting">
  <prop oor:name="MacroSecurityLevel" oor:op="fuse"><value>3</value></prop>
  <prop oor:name="DisableMacrosExecution" oor:op="fuse"><value>true</value></prop>
  <prop oor:name="DisableActiveContent" oor:op="fuse"><value>true</value></prop>
  <prop oor:name="BlockUntrustedRefererLinks" oor:op="fuse"><value>true</value></prop>
 </item>
 <item oor:path="/org.openoffice.Office.Common/Load">
  <prop oor:name="UserDefinedSettings" oor:op="fuse"><value>false</value></prop>
 </item>
</oor:items>"#,
                )
                .map_err(|e| e.to_string())?;
                let profile_url = url::Url::from_directory_path(&profile)
                    .map_err(|_| "Invalid temporary profile path.")?;
                let mut command = args(&[
                    "--headless",
                    "--nologo",
                    "--nodefault",
                    "--nofirststartwizard",
                    "--convert-to",
                    "pdf",
                    "--outdir",
                ]);
                command.push(folder.as_os_str().into());
                command.push(format!("-env:UserInstallation={profile_url}").into());
                command.push(input.as_os_str().into());
                diagnostics.push_str(&run("soffice", &command, folder, cancel)?);
                let mut name = input
                    .file_stem()
                    .ok_or("Missing document name.")?
                    .to_os_string();
                name.push(".pdf");
                folder.join(name)
            } else {
                input.clone()
            };
            let (count, info) = pdf_pages(&pdf, folder, cancel)?;
            diagnostics.push_str(&info);
            let summary = if matches!(route.kind, Kind::Office) {
                "LibreOffice page rendering; layout depends on installed fonts. Spreadsheets use their print layout. The isolated conversion profile disables macros and active content and blocks untrusted document links. This is a derived preview, not an edit to the original."
            } else {
                "PDF pages rendered by Poppler. Interactive forms, embedded programs, and annotations are not executed."
            };
            (Pages::Pdf(pdf, count), Vec::new(), summary.to_owned())
        }
        Kind::Board => {
            // Pre-export page 0 so missing KiCad shared libraries or invalid
            // boards fail here and fall through cleanly to KicadCanvasRenderer.
            let page0 = folder.join("page-0.svg");
            let pending0 = folder.join("pending-0");
            diagnostics.push_str(&export_board_page(
                &input, 0, folder, &pending0, &page0, cancel,
            )?);
            (
                Pages::Board(input),
                vec![
                    "Front copper + silkscreen + outline".into(),
                    "Back copper + silkscreen + outline (mirrored)".into(),
                    "Board outline".into(),
                ],
                "KiCad PCB SVG rendering of the named layers. Inner copper, 3D component models, electrical checks, and fabrication validation are not included. Open a produced GLB/STL/OBJ separately for 3D geometry.".into(),
            )
        }
        Kind::Schematic => {
            let staged_siblings = if let Source::File(src_path) = source {
                stage_schematic_siblings(src_path, &input_dir, &input, cancel)?
            } else {
                0
            };
            let output = folder.join("sheets");
            std::fs::create_dir(&output).map_err(|e| e.to_string())?;
            let mut command = args(&["sch", "export", "svg", "--output"]);
            command.push(output.as_os_str().into());
            command.push(input.as_os_str().into());
            diagnostics.push_str(&run("kicad-cli", &command, folder, cancel)?);
            let (files, labels) = collect_exported_svgs(
                &output,
                "KiCad returned no SVG sheets. No schematic preview was inferred.",
            )?;
            let summary = if staged_siblings > 0 {
                format!(
                    "KiCad schematic SVG export ({staged_siblings} sibling sheet/project file(s) staged). External symbol libraries or linked assets outside this directory may be unavailable. Exported sheets do not establish electrical correctness or completeness."
                )
            } else {
                "KiCad schematic SVG export. External symbol libraries or linked assets outside this directory may be unavailable. Exported sheets do not establish electrical correctness or completeness.".into()
            };
            (Pages::Svg(files), labels, summary)
        }
        Kind::Footprint => {
            let raw_stem = input
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("footprint");
            let safe_stem: String = raw_stem
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let safe_stem = safe_stem.trim_matches('.');
            let safe_stem = if safe_stem.is_empty() {
                "footprint"
            } else {
                safe_stem
            };
            let pretty_dir = folder.join(format!("{safe_stem}.pretty"));
            std::fs::create_dir(&pretty_dir).map_err(|e| e.to_string())?;
            let fp_name = input
                .file_name()
                .ok_or("The selected footprint has no filename.")?;
            std::fs::rename(&input, pretty_dir.join(fp_name)).map_err(|e| e.to_string())?;
            let output = folder.join("footprints");
            std::fs::create_dir(&output).map_err(|e| e.to_string())?;
            let mut command = args(&["fp", "export", "svg", "--output"]);
            command.push(output.as_os_str().into());
            command.push(pretty_dir.as_os_str().into());
            diagnostics.push_str(&run("kicad-cli", &command, folder, cancel)?);
            let (files, labels) = collect_exported_svgs(
                &output,
                "KiCad returned no footprint SVG. No footprint preview was inferred.",
            )?;
            (
                Pages::Svg(files),
                labels,
                "KiCad footprint SVG export via kicad-cli. Pad geometry and silkscreen are rendered from the staged .kicad_mod file; 3D models and board-level clearances are not included.".into(),
            )
        }
        Kind::Symbol => {
            let output = folder.join("symbols");
            std::fs::create_dir(&output).map_err(|e| e.to_string())?;
            let mut command = args(&["sym", "export", "svg", "--output"]);
            command.push(output.as_os_str().into());
            command.push(input.as_os_str().into());
            diagnostics.push_str(&run("kicad-cli", &command, folder, cancel)?);
            let (files, labels) = collect_exported_svgs(
                &output,
                "KiCad returned no symbol SVGs. No symbol preview was inferred.",
            )?;
            (
                Pages::Svg(files),
                labels,
                "KiCad symbol library SVG export via kicad-cli. Each exported symbol unit appears as a separate page; electrical rules and simulation models are not evaluated.".into(),
            )
        }
        Kind::Video => {
            let mut command = args(&[
                "-v",
                "error",
                "-protocol_whitelist",
                "file,pipe",
                "-show_entries",
                "stream=codec_type,codec_name,sample_rate,channels,bit_rate,width,height,duration:stream_disposition=attached_pic:format=duration,bit_rate",
                "-of",
                "json",
                "-i",
            ]);
            command.push(input.as_os_str().into());
            let output = run("ffprobe", &command, folder, cancel)?;
            let json_bytes = output
                .find('{')
                .map(|i| &output.as_bytes()[i..])
                .unwrap_or_else(|| output.as_bytes());
            let info = crate::desktop::renderers::plugins::parse_ffprobe_json(json_bytes)
                .ok_or("Media stream metadata was unavailable.")?;
            let source_size = std::fs::metadata(&input).map(|m| m.len()).unwrap_or(0);
            crate::desktop::renderers::plugins::record_media_probe_info(
                &source.name(),
                source_size,
                info.clone(),
            );
            if !info.has_video {
                return Err(if info.has_audio {
                    "Audio-only media container (no video stream).".into()
                } else {
                    "No video stream found in this media container.".into()
                });
            }
            let duration = info
                .duration_secs
                .filter(|v| v.is_finite() && *v > 0.0)
                .ok_or("Video duration was unavailable. No frame timeline was inferred.")?;
            let labels = (0..8)
                .map(|i| format!("Frame near {:.2} s", duration * i as f64 / 8.0))
                .collect();
            (
                Pages::Video(input, duration),
                labels,
                format!("Video inspection: eight sampled timestamps across {duration:.2} seconds, rendered on demand. Sampled preview frames only; use ▶ Play for full media playback."),
            )
        }
        Kind::Font => {
            let out = folder.join("specimen.png");
            diagnostics.push_str(&run_python("font", &input, &out, folder, cancel)?);
            (
                Pages::Derived(out, DerivedKind::Image),
                vec!["Type specimen".into()],
                "Selected font · first face".into(),
            )
        }
        Kind::StillImage => {
            let out = folder.join("image.png");
            let mut command = args(&[
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-protocol_whitelist",
                "file,pipe",
                "-i",
            ]);
            command.push(input.as_os_str().into());
            command.extend(args(&[
                "-frames:v",
                "1",
                "-vf",
                "scale='min(4096,iw)':'min(4096,ih)':force_original_aspect_ratio=decrease",
                "-update",
                "1",
            ]));
            command.push(out.as_os_str().into());
            diagnostics.push_str(&run("ffmpeg", &command, folder, cancel)?);
            (
                Pages::Derived(out, DerivedKind::Image),
                vec!["Image".into()],
                "Decoded still image".into(),
            )
        }
        Kind::Dxf => {
            let out = folder.join("drawing.svg");
            diagnostics.push_str(&run_python("dxf", &input, &out, folder, cancel)?);
            layers = Some(match std::fs::File::open(out.with_extension("layers.json")) {
                Ok(file) => serde_json::from_reader(std::io::BufReader::new(file))
                    .unwrap_or_else(|e| Register::Unavailable { error: e.to_string() }),
                Err(e) => Register::Unavailable {
                    error: e.to_string(),
                },
            });
            (
                Pages::Derived(out, DerivedKind::Svg),
                vec!["Modelspace · SVG".into()],
                "DXF modelspace only; paper layouts, external references, proxy entities and CAD constraints are not represented.".into(),
            )
        }
        Kind::Cad => {
            let out = folder.join("geometry.stl");
            diagnostics.push_str(&run_python("cad", &input, &out, folder, cancel)?);
            (
                Pages::Derived(out, DerivedKind::Mesh),
                vec!["Tessellated geometry".into()],
                "STEP/IGES or stored FreeCAD BREP decoded by Open CASCADE and tessellated for review; PMI, colors, constraints, parametric history and assembly semantics are not preserved.".into(),
            )
        }
        Kind::Scad => {
            let out = folder.join("model.stl");
            let mut command = args(&["-o"]);
            command.push(out.as_os_str().into());
            command.push(input.as_os_str().into());
            diagnostics.push_str(&run("openscad", &command, folder, cancel)?);
            (
                Pages::Derived(out, DerivedKind::Mesh),
                vec!["OpenSCAD solid · STL".into()],
                "OpenSCAD CSG model compiled offscreen to STL mesh for 3D review; external include/use libraries outside this file are not staged.".into(),
            )
        }
        Kind::Hdf5 => {
            let out = folder.join("datasets.json");
            diagnostics.push_str(&run_python("hdf5", &input, &out, folder, cancel)?);
            (
                Pages::Derived(out, DerivedKind::Json),
                vec!["Dataset catalogue".into()],
                "HDF5 datasets and attributes retain all readable supported values. Links, unsupported values and read errors remain explicit.".into(),
            )
        }
        Kind::Blender => {
            let script = folder.join("blender_export.py");
            std::fs::write(&script, include_str!("blender_export.py"))
                .map_err(|e| e.to_string())?;
            let out = folder.join("scene.glb");
            let mut cmd = args(&[
                "--background",
                "--factory-startup",
                "--disable-autoexec",
                "--python-exit-code",
                "1",
            ]);
            cmd.push(input.as_os_str().into());
            cmd.extend(args(&["--python"]));
            cmd.push(script.as_os_str().into());
            cmd.extend(args(&["--", "--output"]));
            cmd.push(out.as_os_str().into());
            diagnostics.push_str(&run("blender", &cmd, folder, cancel)?);
            (
                Pages::Derived(out, DerivedKind::Mesh),
                vec!["Scene geometry · GLB".into()],
                "Blender scene exported with automatic execution disabled; preview is tessellated geometry, not a full render and may omit animation, materials, lighting and render settings.".into(),
            )
        }
        Kind::Gerber => {
            let out = folder.join("gerber.svg");
            let rendered_by_gerbv = if executable("gerbv").is_some() {
                let mut cmd = args(&["-x", "svg", "-o"]);
                cmd.push(out.as_os_str().into());
                cmd.push(input.as_os_str().into());
                match run("gerbv", &cmd, folder, cancel) {
                    Ok(output) => {
                        diagnostics.push_str(&output);
                        true
                    }
                    Err(error) => {
                        cancelled(cancel)?;
                        let _ = std::fs::remove_file(&out);
                        diagnostics.push_str(&error);
                        if !diagnostics.is_empty() && !diagnostics.ends_with('\n') {
                            diagnostics.push('\n');
                        }
                        false
                    }
                }
            } else {
                false
            };
            if !rendered_by_gerbv {
                match run_python("gerber", &input, &out, folder, cancel) {
                    Ok(output) => diagnostics.push_str(&output),
                    Err(error) => {
                        cancelled(cancel)?;
                        return Err(if diagnostics.is_empty() {
                            error
                        } else {
                            format!("{diagnostics}{error}")
                        });
                    }
                }
            }
            (
                Pages::Derived(out, DerivedKind::Svg),
                vec!["Selected layer · SVG".into()],
                "One selected Gerber or Excellon file rendered as a layer; not a complete stack composition or fabrication validation.".into(),
            )
        }
        Kind::Dwg => {
            let dxf = folder.join("converted.dxf");
            let mut cmd = args(&["-o"]);
            cmd.push(dxf.as_os_str().into());
            cmd.push(input.as_os_str().into());
            diagnostics.push_str(&run("dwg2dxf", &cmd, folder, cancel)?);
            let out = folder.join("drawing.svg");
            diagnostics.push_str(&run_python("converted-dxf", &dxf, &out, folder, cancel)?);
            (
                Pages::Derived(out, DerivedKind::Svg),
                vec!["Converted modelspace · SVG".into()],
                "DWG converted by LibreDWG then rendered as DXF modelspace; version/entity coverage depends on LibreDWG and may omit proxy objects and paper layouts.".into(),
            )
        }
        Kind::Audio => (
            Pages::Audio(input),
            vec!["Whole-file waveform".into()],
            "Audio waveform rendered by FFmpeg. Amplitude is a visual summary and does not transcribe speech or assess audio quality.".into(),
        ),
    };
    Ok(Arc::new(Document {
        directory,
        media: matches!(route.kind, Kind::Audio | Kind::Video),
        kind: route.label.split(" · ").next().unwrap_or(route.label),
        pages,
        labels,
        summary,
        diagnostics,
        layers,
        white_background: !matches!(route.kind, Kind::Board | Kind::Footprint),
    }))
}

pub(super) fn page(
    document: &Document,
    index: usize,
    cancel: &Cancellation,
) -> Result<Decoded, String> {
    cancelled(cancel)?;
    if index >= document.pdf_count().unwrap_or(document.labels.len()) {
        return Err("The requested preview page is unavailable.".into());
    }
    let folder = document.directory.path();
    let base = folder.join(format!("page-{index}"));
    let pending = folder.join(format!("pending-{index}"));
    let path = match &document.pages {
        Pages::Derived(path, _) => path.clone(),
        Pages::Svg(paths) => paths[index].clone(),
        Pages::Pdf(input, _) => {
            let path = base.with_extension("png");
            if !path.is_file() {
                let mut command = args(&[
                    "-f",
                    &(index + 1).to_string(),
                    "-l",
                    &(index + 1).to_string(),
                    "-singlefile",
                    "-scale-to",
                    "2400",
                    "-png",
                ]);
                command.extend([input.as_os_str().into(), pending.as_os_str().into()]);
                run("pdftoppm", &command, folder, cancel)?;
                std::fs::rename(pending.with_extension("png"), &path)
                    .map_err(|e| e.to_string())?;
            }
            path
        }
        Pages::Board(input) => {
            let path = base.with_extension("svg");
            if !path.is_file() {
                export_board_page(input, index, folder, &pending, &path, cancel)?;
            }
            path
        }
        Pages::Video(input, duration) => {
            let path = base.with_extension("png");
            if !path.is_file() {
                let mut command = args(&[
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-nostdin",
                    "-y",
                    "-protocol_whitelist",
                    "file,pipe",
                    "-ss",
                    &(duration * index as f64 / 8.0).to_string(),
                    "-i",
                ]);
                command.push(input.as_os_str().into());
                command.extend(args(&[
                    "-frames:v",
                    "1",
                    "-vf",
                    "scale=1600:1000:force_original_aspect_ratio=decrease",
                    "-update",
                    "1",
                ]));
                command.push(pending.with_extension("png").into_os_string());
                run("ffmpeg", &command, folder, cancel)?;
                std::fs::rename(pending.with_extension("png"), &path)
                    .map_err(|e| e.to_string())?;
            }
            path
        }
        Pages::Audio(input) => {
            let path = base.with_extension("png");
            if !path.is_file() {
                let mut command = args(&[
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-nostdin",
                    "-y",
                    "-protocol_whitelist",
                    "file,pipe",
                    "-i",
                ]);
                command.push(input.as_os_str().into());
                command.extend(args(&[
                    "-filter_complex",
                    "showwavespic=s=1600x400:colors=0x4a7cbe:split_channels=1",
                    "-frames:v",
                    "1",
                    "-update",
                    "1",
                ]));
                command.push(pending.with_extension("png").into_os_string());
                run("ffmpeg", &command, folder, cancel)?;
                std::fs::rename(pending.with_extension("png"), &path)
                    .map_err(|e| e.to_string())?;
            }
            path
        }
    };
    cancelled(cancel)?;
    let mut decoded = match &document.pages {
        Pages::Derived(_, DerivedKind::Svg) | Pages::Svg(_) | Pages::Board(_) => {
            loader::native_drawing(&Source::File(path), cancel)?
        }
        _ => loader::decode(&Source::File(path), cancel)?,
    };
    let supported = matches!(
        (&document.pages, &decoded.body),
        (Pages::Derived(_, DerivedKind::Mesh), Body::Mesh(_))
            | (Pages::Derived(_, DerivedKind::Json), Body::Parameters(..))
            | (_, Body::Image(..))
    );
    if !supported {
        return Err("Compatible renderer returned an unsupported representation.".into());
    }
    decoded.note = match document.pdf_count() {
        Some(count) => format!("{} · Page {} of {count}", document.summary, index + 1),
        None => format!("{} · {}", document.summary, document.labels[index]),
    };
    Ok(decoded)
}
