//! Run local production tools in a scratch tree or a continuing shared project.
//! The accepted outbox operation owns dispatch. Receipts keep output bytes
//! separate from their later registration, qualification and delivery.
use super::{check_run_paths, Origin};
use crate::neural::{failure, now, store, workspace, Result};
pub(in crate::neural) mod receiving;
mod launch;
pub use receiving::Receiving;
pub(in crate::neural) use receiving::latest as latest_receiving_checks;
pub(in crate::neural) use receiving::publish as publish_receiving_check;
pub(in crate::neural) use receiving::notice as receiving_notice;
pub(in crate::neural) use launch::receiving_launcher;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs::File,
    io::{ErrorKind, Read, Seek, Write},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
#[cfg(unix)]
use std::{
    ffi::CString,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
};

const DEFAULT_EXCERPT_BYTES: usize = 16_384;
const MAX_INLINE_STREAM_BYTES: usize = 32_768;
const MAX_CAPTURED_STREAM_BYTES: u64 = 32 * 1024 * 1024;
const MAX_TOTAL_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
pub(in crate::neural) const MAX_LOCAL_TIMEOUT_SECONDS: u64 = 3_600;
const WORKSPACE_BIN_DIRS: &[&str] = &[
    ".bin",
    ".venv/bin",
    ".venv/Scripts",
    ".local/bin",
    ".local/Scripts",
    ".local/usr/bin",
    "node_modules/.bin",
];
const WORKSPACE_LIB_DIRS: &[&str] = &[
    ".lib",
    ".local/lib",
    ".local/lib64",
    ".local/usr/lib",
    ".local/usr/lib64",
];
const MAX_WORKSPACE_LIB_DIRS: usize = 48;
const MAX_PYVENV_CFG_BYTES: usize = 16 * 1024;

fn read_small_regular_file_nofollow(path: &Path, max_bytes: usize) -> Option<String> {
    #[cfg(not(unix))]
    {
        let link_meta = std::fs::symlink_metadata(path).ok()?;
        if crate::platform::is_reparse_or_symlink(&link_meta) || !link_meta.is_file() {
            return None;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).saturating_add(32));
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit).read_to_end(&mut bytes).ok()?;
    if bytes.len() > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn is_executable_path(path: &Path) -> bool {
    crate::platform::is_executable_file(path)
}

fn venv_site_package_dirs(venv_dir: &Path) -> Vec<PathBuf> {
    let venv_root =
        crate::platform::canonicalize(venv_dir).unwrap_or_else(|_| venv_dir.to_path_buf());
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();
    // Windows virtualenvs store packages directly under Lib/site-packages.
    for direct_rel in ["Lib/site-packages", "lib/site-packages"] {
        let sp = venv_root.join(direct_rel);
        if let Ok(canon) = crate::platform::canonicalize(&sp) {
            if canon.is_dir() && canon.starts_with(&venv_root) && seen.insert(canon.clone()) {
                dirs.push(canon);
            }
        }
    }
    for lib_rel in ["lib", "lib64"] {
        let lib_dir = venv_root.join(lib_rel);
        let Ok(entries) = std::fs::read_dir(&lib_dir) else {
            continue;
        };
        let mut py_dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("python"))
                    && e.path().is_dir()
            })
            .map(|e| e.path())
            .collect();
        py_dirs.sort();
        for py in py_dirs {
            let sp = py.join("site-packages");
            if let Ok(canon) = crate::platform::canonicalize(&sp) {
                if canon.is_dir() && canon.starts_with(&venv_root) && seen.insert(canon.clone()) {
                    dirs.push(canon);
                }
            }
        }
    }
    dirs
}

fn venv_has_installed_packages(venv_dir: &Path) -> bool {
    for sp in venv_site_package_dirs(venv_dir) {
        let Ok(entries) = std::fs::read_dir(&sp) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with('.') || name == "__pycache__" {
                continue;
            }
            return true;
        }
    }
    false
}

fn venv_includes_system_site_packages(venv_dir: &Path) -> bool {
    let Some(cfg) =
        read_small_regular_file_nofollow(&venv_dir.join("pyvenv.cfg"), MAX_PYVENV_CFG_BYTES)
    else {
        return false;
    };
    cfg.lines().any(|line| {
        let mut parts = line.splitn(2, '=');
        let key = parts.next().map(str::trim);
        let val = parts.next().map(str::trim);
        key.is_some_and(|k| k.eq_ignore_ascii_case("include-system-site-packages"))
            && val.is_some_and(|v| v.eq_ignore_ascii_case("true"))
    })
}

fn venv_bin_dirs(venv_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for sub in ["bin", "Scripts"] {
        let candidate = venv_dir.join(sub);
        if candidate.is_dir() {
            dirs.push(candidate);
        }
    }
    dirs
}

fn dir_has_executable(dir: &Path, names: &[&str]) -> bool {
    names.iter().any(|name| {
        crate::platform::executable_candidates(dir, name)
            .iter()
            .any(|candidate| is_executable_path(candidate))
    })
}

/// Returns true iff `.venv` is usable and safe to activate on `PATH` / `VIRTUAL_ENV`.
/// Rejects half-created virtualenvs left behind when `python3 -m venv` fails on missing
/// `ensurepip` (which have `pyvenv.cfg` + `bin/python3` but `include-system-site-packages = false`,
/// no `pip`, and an empty `site-packages/`).
pub(in crate::neural) fn is_usable_venv(venv_dir: &Path) -> bool {
    let bin_dirs = venv_bin_dirs(venv_dir);
    if bin_dirs.is_empty() {
        return false;
    }
    let has_python = bin_dirs
        .iter()
        .any(|dir| dir_has_executable(dir, &["python3", "python"]));
    if !has_python {
        return false;
    }
    if bin_dirs
        .iter()
        .any(|dir| dir_has_executable(dir, &["pip", "pip3"]))
    {
        return true;
    }
    if venv_includes_system_site_packages(venv_dir) {
        return true;
    }
    venv_has_installed_packages(venv_dir)
}

fn canonical_workspace_dir(workspace_root: &Path, relative: &str) -> Option<PathBuf> {
    let candidate = workspace_root.join(relative);
    if !candidate.is_dir() {
        return None;
    }
    let canonical = crate::platform::canonicalize(&candidate).ok()?;
    (canonical.is_dir() && canonical.starts_with(workspace_root)).then_some(canonical)
}

/// Resolve a planned subdirectory path strictly inside `workspace_root` even before it is
/// created on disk, refusing any existing symlink/reparse point or non-directory component.
fn planned_workspace_subdir(workspace_root: &Path, components: &[&str]) -> Option<PathBuf> {
    let mut current = workspace_root.to_path_buf();
    for &part in components {
        if part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\', '\0']) {
            return None;
        }
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_dir() {
                    return None;
                }
                let canonical = crate::platform::canonicalize(&current).ok()?;
                if !canonical.is_dir() || !canonical.starts_with(workspace_root) {
                    return None;
                }
                current = canonical;
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(current)
}

/// Create and open a nested directory strictly inside `workspace_root` using
/// descriptor-anchored `mkdirat` + `openat(..., O_DIRECTORY | O_NOFOLLOW)`.
/// Refuses symlinks at any component so workspace symlinks can never redirect
/// host directory creation, symlink writes, or file writes outside the workspace.
#[cfg(unix)]
fn ensure_workspace_subdir(workspace_root: &Path, components: &[&str]) -> Option<(File, PathBuf)> {
    use std::os::fd::{AsRawFd, FromRawFd};

    let mut parent = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(workspace_root)
        .ok()?;
    let mut joined = workspace_root.to_path_buf();
    for &part in components {
        if part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\', '\0']) {
            return None;
        }
        let cname = CString::new(part.as_bytes()).ok()?;
        if unsafe { libc::mkdirat(parent.as_raw_fd(), cname.as_ptr(), 0o755) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != ErrorKind::AlreadyExists {
                return None;
            }
        }
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                cname.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        parent = unsafe { File::from_raw_fd(fd) };
        joined.push(part);
    }
    let canonical = crate::platform::canonicalize(&joined).ok()?;
    (canonical.is_dir() && canonical.starts_with(workspace_root)).then_some((parent, canonical))
}

#[cfg(not(unix))]
fn ensure_workspace_subdir(workspace_root: &Path, components: &[&str]) -> Option<((), PathBuf)> {
    let mut joined = workspace_root.to_path_buf();
    for &part in components {
        if part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\', '\0']) {
            return None;
        }
        joined.push(part);
        if let Err(err) = std::fs::create_dir(&joined) {
            if err.kind() != ErrorKind::AlreadyExists {
                return None;
            }
        }
        let meta = std::fs::symlink_metadata(&joined).ok()?;
        if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_dir() {
            return None;
        }
    }
    let canonical = crate::platform::canonicalize(&joined).ok()?;
    (canonical.is_dir() && canonical.starts_with(workspace_root)).then_some(((), canonical))
}

fn is_multiarch_lib_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.contains("-linux-") || name.contains("-gnu"))
}

fn skip_lib_subdir(name: &str) -> bool {
    name.starts_with('.')
        || name.starts_with("python")
        || matches!(name, "node_modules" | "__pycache__" | "pkgconfig" | "cmake")
}

fn contains_shared_lib_file(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.filter_map(|entry| entry.ok()).any(|entry| {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            return false;
        };
        let is_shared_lib =
            name.ends_with(".so") || name.contains(".so.") || name.ends_with(".dylib");
        is_shared_lib && entry.path().is_file()
    })
}

fn collect_workspace_lib_dirs(workspace_root: &Path) -> Vec<PathBuf> {
    let mut base_dirs = Vec::new();
    let mut lib_paths = Vec::new();
    let mut seen_libs = BTreeSet::new();
    for &rel in WORKSPACE_LIB_DIRS {
        if lib_paths.len() >= MAX_WORKSPACE_LIB_DIRS {
            break;
        }
        if let Some(dir) = canonical_workspace_dir(workspace_root, rel) {
            if seen_libs.insert(dir.clone()) {
                base_dirs.push(dir.clone());
                lib_paths.push(dir);
            }
        }
    }
    let mut multiarch_subdirs = Vec::new();
    let mut other_subdirs = Vec::new();
    let mut depth1_walk = Vec::new();
    let mut seen_walk = BTreeSet::new();
    for dir in base_dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut dir_multiarch = Vec::new();
        let mut dir_other = Vec::new();
        let mut dir_walk = Vec::new();
        for entry in entries.filter_map(|entry| entry.ok()) {
            #[cfg(unix)]
            if entry
                .file_type()
                .is_ok_and(|ft| !ft.is_dir() && !ft.is_symlink())
            {
                continue;
            }
            let file_name = entry.file_name();
            if file_name.to_str().is_some_and(skip_lib_subdir) {
                continue;
            }
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Ok(canonical) = crate::platform::canonicalize(&path) else {
                continue;
            };
            if !canonical.is_dir() || !canonical.starts_with(workspace_root) {
                continue;
            }
            if is_multiarch_lib_dir(&path) || is_multiarch_lib_dir(&canonical) {
                dir_multiarch.push(canonical.clone());
            } else if contains_shared_lib_file(&canonical) {
                dir_other.push(canonical.clone());
            }
            if seen_walk.insert(canonical.clone()) {
                dir_walk.push(canonical);
            }
        }
        dir_multiarch.sort();
        dir_other.sort();
        dir_walk.sort();
        multiarch_subdirs.extend(dir_multiarch);
        other_subdirs.extend(dir_other);
        depth1_walk.extend(dir_walk);
    }
    let mut depth2_subdirs = Vec::new();
    for dir in depth1_walk {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut dir_sub = Vec::new();
        for entry in entries.filter_map(|entry| entry.ok()) {
            #[cfg(unix)]
            if entry
                .file_type()
                .is_ok_and(|ft| !ft.is_dir() && !ft.is_symlink())
            {
                continue;
            }
            let file_name = entry.file_name();
            if file_name.to_str().is_some_and(skip_lib_subdir) {
                continue;
            }
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Ok(canonical) = crate::platform::canonicalize(&path) else {
                continue;
            };
            if !canonical.is_dir() || !canonical.starts_with(workspace_root) {
                continue;
            }
            if contains_shared_lib_file(&canonical) {
                dir_sub.push(canonical);
            }
        }
        dir_sub.sort();
        depth2_subdirs.extend(dir_sub);
    }
    for sub in multiarch_subdirs
        .into_iter()
        .chain(other_subdirs)
        .chain(depth2_subdirs)
    {
        if lib_paths.len() >= MAX_WORKSPACE_LIB_DIRS {
            break;
        }
        if seen_libs.insert(sub.clone()) {
            lib_paths.push(sub);
        }
    }
    lib_paths
}

fn collect_workspace_data_dirs(workspace_root: &Path) -> Vec<PathBuf> {
    const DATA_DIRS: &[&str] = &[".local/share", ".local/usr/share"];
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for &rel in DATA_DIRS {
        if let Some(dir) = canonical_workspace_dir(workspace_root, rel) {
            if seen.insert(dir.clone()) {
                out.push(dir);
            }
        }
    }
    out
}

fn collect_workspace_pkgconfig_dirs(workspace_root: &Path, lib_paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for base in lib_paths {
        let pc = base.join("pkgconfig");
        if let Ok(canon) = crate::platform::canonicalize(&pc) {
            if canon.is_dir() && canon.starts_with(workspace_root) && seen.insert(canon.clone()) {
                out.push(canon);
            }
        }
    }
    for rel in [".local/share/pkgconfig", ".local/usr/share/pkgconfig"] {
        if let Some(dir) = canonical_workspace_dir(workspace_root, rel) {
            if seen.insert(dir.clone()) {
                out.push(dir);
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn write_file_if_changed(dir_fd: &File, name: &str, body: &str) -> bool {
    use std::os::fd::AsRawFd;

    let dir = Path::new("/proc/self/fd").join(dir_fd.as_raw_fd().to_string());
    let target = dir.join(name);
    if let Ok(meta) = target.symlink_metadata() {
        if !meta.is_file() {
            return false;
        }
    }
    if read_small_regular_file_nofollow(&target, body.len().max(MAX_PYVENV_CFG_BYTES)).as_deref()
        == Some(body)
    {
        return true;
    }
    let Ok(mut temp) = tempfile::NamedTempFile::new_in(&dir) else {
        return false;
    };
    if temp.write_all(body.as_bytes()).is_err() {
        return false;
    }
    temp.persist(&target).is_ok()
}

#[cfg(target_os = "linux")]
fn maybe_wire_workspace_apt_config(
    workspace_root: &Path,
    program: &str,
    environment: &mut Vec<(OsString, OsString)>,
) {
    use std::os::fd::AsRawFd;

    if unsafe { libc::geteuid() } == 0
        || environment.iter().any(|(k, _)| k == "APT_CONFIG")
        || !Path::new("/usr/bin/apt-get").is_file()
        || is_dir_writable(Path::new("/var/lib/apt/lists"))
        || !is_dir_writable(workspace_root)
    {
        return;
    }
    let prog_name = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    let may_invoke_apt = matches!(
        prog_name,
        "apt" | "apt-get" | "apt-cache" | "sh" | "bash" | "dash" | "zsh"
    );
    let existing_conf = canonical_workspace_dir(workspace_root, ".cache/apt")
        .map(|apt| apt.join("apt.conf"))
        .filter(|p| p.symlink_metadata().ok().is_some_and(|m| m.is_file()));
    if !may_invoke_apt && existing_conf.is_none() {
        return;
    }
    let Some((apt_root_fd, apt_root)) = ensure_workspace_subdir(workspace_root, &[".cache", "apt"])
    else {
        return;
    };
    if ensure_workspace_subdir(workspace_root, &[".cache", "apt", "lists", "partial"]).is_none()
        || ensure_workspace_subdir(workspace_root, &[".cache", "apt", "archives", "partial"])
            .is_none()
    {
        return;
    }
    let Some((conf_d_fd, conf_d)) =
        ensure_workspace_subdir(workspace_root, &[".cache", "apt", "conf.d"])
    else {
        return;
    };
    if let Ok(entries) = std::fs::read_dir("/etc/apt/apt.conf.d") {
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name();
            if name.to_str() == Some("docker-clean") {
                continue;
            }
            let Ok(c_name) = CString::new(name.as_os_str().as_bytes()) else {
                continue;
            };
            let Ok(c_src) = CString::new(entry.path().as_os_str().as_bytes()) else {
                continue;
            };
            // Anchored to `conf_d_fd` (O_DIRECTORY | O_NOFOLLOW); atomic EEXIST skips
            // existing entries without following symlinks.
            unsafe {
                let _ = libc::symlinkat(c_src.as_ptr(), conf_d_fd.as_raw_fd(), c_name.as_ptr());
            }
        }
    }
    let esc = |p: &Path| -> Option<String> {
        let s = p.to_str()?;
        if s.contains(['"', '\\', '\n', '\r', '\0']) {
            return None;
        }
        Some(s.to_owned())
    };
    let (Some(lists_s), Some(archives_s), Some(pkgcache_s), Some(srcpkgcache_s), Some(conf_d_s)) = (
        esc(&apt_root.join("lists")),
        esc(&apt_root.join("archives")),
        esc(&apt_root.join("pkgcache.bin")),
        esc(&apt_root.join("srcpkgcache.bin")),
        esc(&conf_d),
    ) else {
        return;
    };
    let conf_body = format!(
        "Dir::Etc::parts \"{conf_d_s}\";\n\
         Dir::State::lists \"{lists_s}\";\n\
         Dir::Cache::archives \"{archives_s}\";\n\
         Dir::Cache::pkgcache \"{pkgcache_s}\";\n\
         Dir::Cache::srcpkgcache \"{srcpkgcache_s}\";\n\
         Debug::NoLocking \"true\";\n\
         APT::Get::List-Cleanup \"false\";\n"
    );
    let override_body = format!(
        "Dir::State::lists \"{lists_s}\";\n\
         Dir::Cache::archives \"{archives_s}\";\n\
         Dir::Cache::pkgcache \"{pkgcache_s}\";\n\
         Dir::Cache::srcpkgcache \"{srcpkgcache_s}\";\n\
         Debug::NoLocking \"true\";\n\
         APT::Get::List-Cleanup \"false\";\n\
         #clear APT::Update::Post-Invoke;\n\
         #clear DPkg::Post-Invoke;\n"
    );
    if write_file_if_changed(&conf_d_fd, "99zz-ai-personas-workspace", &override_body)
        && write_file_if_changed(&apt_root_fd, "apt.conf", &conf_body)
    {
        set_env_var(
            environment,
            "APT_CONFIG",
            apt_root.join("apt.conf").into_os_string(),
        );
    }
}

fn collect_workspace_python_site_dirs(workspace_root: &Path) -> Vec<PathBuf> {
    const PYTHON_LIB_BASES: &[&str] = &[
        ".local/lib",
        ".local/lib64",
        ".local/usr/lib",
        ".local/usr/lib64",
    ];
    let mut seen_bases = BTreeSet::new();
    let mut seen_pkg_dirs = BTreeSet::new();
    let mut pkg_paths = Vec::new();
    for direct_rel in [".local/Lib/site-packages", ".local/lib/site-packages"] {
        if let Some(dir) = canonical_workspace_dir(workspace_root, direct_rel) {
            if seen_pkg_dirs.insert(dir.clone()) {
                pkg_paths.push(dir);
            }
        }
    }
    for &rel in PYTHON_LIB_BASES {
        let Some(base) = canonical_workspace_dir(workspace_root, rel) else {
            continue;
        };
        if !seen_bases.insert(base.clone()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&base) else {
            continue;
        };
        let mut py_dirs: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let file_name = entry.file_name();
                let name = file_name.to_str()?;
                if !name.starts_with("python") {
                    return None;
                }
                let path = entry.path();
                if !path.is_dir() {
                    return None;
                }
                let canonical = crate::platform::canonicalize(&path).ok()?;
                (canonical.is_dir() && canonical.starts_with(workspace_root)).then_some(canonical)
            })
            .collect();
        py_dirs.sort();
        for py_dir in py_dirs {
            for pkg_subdir in ["site-packages", "dist-packages"] {
                let candidate = py_dir.join(pkg_subdir);
                if !candidate.is_dir() {
                    continue;
                }
                if let Ok(canonical) = crate::platform::canonicalize(&candidate) {
                    if canonical.is_dir()
                        && canonical.starts_with(workspace_root)
                        && seen_pkg_dirs.insert(canonical.clone())
                    {
                        pkg_paths.push(canonical);
                    }
                }
            }
        }
    }
    pkg_paths
}

fn collect_host_python_user_site_dirs(environment: &[(OsString, OsString)]) -> Vec<PathBuf> {
    let Some(user_base) = environment
        .iter()
        .find(|(k, _)| env_key_matches(k, "PYTHONUSERBASE"))
        .map(|(_, v)| PathBuf::from(v))
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| host_home_dir(environment).map(|home| home.join(".local")))
    else {
        return Vec::new();
    };
    let mut seen_bases = BTreeSet::new();
    let mut seen_pkg_dirs = BTreeSet::new();
    let mut pkg_paths = Vec::new();
    for lib_rel in ["lib", "lib64"] {
        let base_candidate = user_base.join(lib_rel);
        if !base_candidate.is_dir() {
            continue;
        }
        let Ok(base) = crate::platform::canonicalize(&base_candidate) else {
            continue;
        };
        if !base.is_dir() || !seen_bases.insert(base.clone()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&base) else {
            continue;
        };
        let mut py_dirs: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let file_name = entry.file_name();
                let name = file_name.to_str()?;
                if !name.starts_with("python") {
                    return None;
                }
                let path = entry.path();
                if !path.is_dir() {
                    return None;
                }
                let canonical = crate::platform::canonicalize(&path).ok()?;
                canonical.is_dir().then_some(canonical)
            })
            .collect();
        py_dirs.sort();
        py_dirs.dedup();
        for py_dir in py_dirs {
            let candidate = py_dir.join("site-packages");
            if !candidate.is_dir() {
                continue;
            }
            if let Ok(canonical) = crate::platform::canonicalize(&candidate) {
                if canonical.is_dir() && seen_pkg_dirs.insert(canonical.clone()) {
                    pkg_paths.push(canonical);
                }
            }
        }
    }
    pkg_paths
}

fn env_key_matches(existing: &OsStr, key: &str) -> bool {
    #[cfg(windows)]
    {
        existing
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(key))
    }
    #[cfg(not(windows))]
    {
        existing == key
    }
}

fn set_env_var(environment: &mut Vec<(OsString, OsString)>, key: &str, value: OsString) {
    if let Some((_, existing)) = environment
        .iter_mut()
        .find(|(k, _)| env_key_matches(k, key))
    {
        *existing = value;
    } else {
        environment.push((OsString::from(key), value));
        environment.sort();
    }
}

fn set_env_var_default(environment: &mut Vec<(OsString, OsString)>, key: &str, value: OsString) {
    if !environment.iter().any(|(k, _)| env_key_matches(k, key)) {
        set_env_var(environment, key, value);
    }
}

fn set_env_var_default_ci(
    environment: &mut Vec<(OsString, OsString)>,
    key: &str,
    value: OsString,
) {
    if !environment
        .iter()
        .any(|(k, _)| k.to_str().is_some_and(|s| s.eq_ignore_ascii_case(key)))
    {
        set_env_var(environment, key, value);
    }
}

fn is_dir_writable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        path.is_dir() && unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        path.is_dir()
            && std::fs::metadata(path).is_ok_and(|m| !m.permissions().readonly())
    }
}

fn host_home_dir(environment: &[(OsString, OsString)]) -> Option<PathBuf> {
    environment
        .iter()
        .find(|(k, _)| {
            k.to_str()
                .is_some_and(|s| s == "HOME" || (cfg!(windows) && s.eq_ignore_ascii_case("USERPROFILE")))
        })
        .map(|(_, v)| PathBuf::from(v))
        .filter(|p| !p.as_os_str().is_empty())
}

fn host_dir_writable(environment: &[(OsString, OsString)], subdir: &str) -> bool {
    let Some(home) = host_home_dir(environment) else {
        return false;
    };
    let dir = home.join(subdir);
    if dir.symlink_metadata().is_ok() {
        is_dir_writable(&dir)
    } else {
        is_dir_writable(&home)
    }
}

fn is_dangerous_loader_or_injection_env_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    if upper.starts_with("DYLD_") {
        return true;
    }
    matches!(
        upper.as_str(),
        "LD_PRELOAD"
            | "LD_LIBRARY_PATH"
            | "LD_AUDIT"
            | "LD_DEBUG"
            | "LD_DEBUG_OUTPUT"
            | "LD_DYNAMIC_WEAK"
            | "LD_ORIGIN_PATH"
            | "LD_PROFILE"
            | "LD_SHOW_AUXV"
            | "LD_USE_LOAD_BIAS"
            | "LD_AOUT_LIBRARY_PATH"
            | "LD_AOUT_PRELOAD"
            | "GCONV_PATH"
            | "GETCONF_DIR"
            | "HOSTALIASES"
            | "LOCALDOMAIN"
            | "LOCPATH"
            | "MALLOC_TRACE"
            | "NIS_PATH"
            | "NLSPATH"
            | "RESOLV_HOST_CONF"
            | "RES_OPTIONS"
            | "GLIBC_TUNABLES"
            | "BASH_ENV"
            | "ENV"
            | "CDPATH"
            | "GLOBIGNORE"
            | "PROMPT_COMMAND"
            | "PS4"
            | "SHELLOPTS"
            | "BASHOPTS"
            | "IFS"
            | "PYTHONSTARTUP"
            | "PYTHONBREAKPOINT"
            | "NODE_OPTIONS"
            | "RUBYOPT"
            | "PERL5OPT"
            | "PERL5LIB"
            | "PERLLIB"
            | "JAVA_TOOL_OPTIONS"
            | "_JAVA_OPTIONS"
    )
}

fn scrub_dangerous_loader_env(environment: &mut Vec<(OsString, OsString)>) {
    environment.retain(|(k, _)| {
        let key = k.to_string_lossy();
        !is_dangerous_loader_or_injection_env_key(&key)
    });
}

fn strip_workspace_and_relative_path_entries(
    environment: &mut Vec<(OsString, OsString)>,
    workspace_root: &Path,
) {
    let Some(existing) = environment
        .iter()
        .find(|(k, _)| env_key_matches(k, "PATH"))
        .map(|(_, v)| v.clone())
    else {
        return;
    };
    let canon_ws =
        crate::platform::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let filtered: Vec<PathBuf> = std::env::split_paths(&existing)
        .filter(|dir| {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                return false;
            }
            if dir.starts_with(workspace_root) || dir.starts_with(&canon_ws) {
                return false;
            }
            if crate::platform::canonicalize(dir)
                .is_ok_and(|canon_dir| canon_dir.starts_with(&canon_ws))
            {
                return false;
            }
            true
        })
        .collect();
    if let Ok(joined) = std::env::join_paths(filtered) {
        set_env_var(environment, "PATH", joined);
    }
}

fn append_env_path_if_missing(
    environment: &mut Vec<(OsString, OsString)>,
    key: &str,
    suffix: &Path,
) {
    let single = suffix.to_path_buf();
    append_env_paths(environment, key, std::slice::from_ref(&single));
}

fn append_env_paths(
    environment: &mut Vec<(OsString, OsString)>,
    key: &str,
    suffix: &[PathBuf],
) {
    if suffix.is_empty() {
        return;
    }
    let mut paths: Vec<PathBuf> = environment
        .iter()
        .find(|(k, _)| env_key_matches(k, key))
        .map(|(_, v)| v.as_os_str())
        .filter(|current| !current.is_empty())
        .map(|current| std::env::split_paths(current).collect())
        .unwrap_or_default();
    let mut canonical_existing: Vec<Option<PathBuf>> = paths
        .iter()
        .map(|p| crate::platform::canonicalize(p).ok())
        .collect();
    let mut changed = false;
    for candidate in suffix {
        let canonical_suffix = crate::platform::canonicalize(candidate).ok();
        let already_present = paths
            .iter()
            .zip(&canonical_existing)
            .any(|(existing, existing_canon)| {
                existing.as_path() == candidate.as_path()
                    || (canonical_suffix.is_some() && existing_canon == &canonical_suffix)
            });
        if !already_present {
            paths.push(candidate.clone());
            canonical_existing.push(canonical_suffix);
            changed = true;
        }
    }
    if changed {
        if let Ok(new_value) = std::env::join_paths(paths) {
            set_env_var(environment, key, new_value);
        }
    }
}

fn decimal_len_usize(n: usize) -> usize {
    if n == 0 {
        1
    } else {
        (n.ilog10() as usize) + 1
    }
}

fn utf8_floor_boundary(text: &str, max_index: usize) -> usize {
    let mut end = max_index.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn utf8_ceil_boundary(text: &str, min_index: usize) -> usize {
    let mut start = min_index.min(text.len());
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    start
}

struct TruncatedText {
    text: String,
    head_end: usize,
    tail_start: usize,
    omitted_bytes: usize,
    cr_collapsed: bool,
}

fn collapse_cr_overwrites(text: &str) -> Cow<'_, str> {
    if !text.as_bytes().contains(&b'\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len().min(64 * 1024));
    for segment in text.split_inclusive('\n') {
        let (body, newline) = match segment.strip_suffix('\n') {
            Some(stripped) => (stripped, "\n"),
            None => (segment, ""),
        };
        let body = body.strip_suffix('\r').unwrap_or(body);
        let cleaned = if body.as_bytes().contains(&b'\r') {
            body.rsplit('\r')
                .find(|part| !part.is_empty())
                .unwrap_or("")
        } else {
            body
        };
        out.push_str(cleaned);
        out.push_str(newline);
    }
    Cow::Owned(out)
}

fn truncate_head_tail(text: &str, max_bytes: usize) -> Option<TruncatedText> {
    use std::fmt::Write as _;

    if text.len() <= max_bytes {
        return None;
    }
    const FIXED_MARKER_LEN: usize = "\n... [truncated  bytes, ~ lines; bytes ..] ...\n".len();
    let max_marker_len = FIXED_MARKER_LEN + 4 * decimal_len_usize(text.len());
    let content_budget = max_bytes.saturating_sub(max_marker_len);
    let head_budget = content_budget / 4;
    let tail_budget = content_budget.saturating_sub(head_budget);
    let mut head_end = utf8_floor_boundary(text, head_budget);
    if let Some(pos) = text[..head_end].rfind('\n') {
        if pos >= head_budget / 2 {
            head_end = pos + 1;
        }
    }
    let mut tail_start = utf8_ceil_boundary(text, text.len().saturating_sub(tail_budget))
        .max(head_end);
    if let Some(rel) = text[tail_start..].find('\n') {
        if tail_start + rel + 1 < text.len() && rel <= tail_budget / 2 {
            tail_start = tail_start + rel + 1;
        }
    }
    let omitted_bytes = tail_start.saturating_sub(head_end);
    let omitted_lines = text.as_bytes()[head_end..tail_start]
        .iter()
        .filter(|&&b| b == b'\n')
        .count();
    let head_raw = &text[..head_end];
    let tail_raw = &text[tail_start..];
    let head_display = collapse_cr_overwrites(head_raw);
    let tail_display = collapse_cr_overwrites(tail_raw);
    let cr_collapsed = head_display.as_ref() != head_raw || tail_display.as_ref() != tail_raw;
    let mut out =
        String::with_capacity(head_display.len() + max_marker_len + tail_display.len());
    out.push_str(&head_display);
    let _ = write!(
        out,
        "\n... [truncated {omitted_bytes} bytes, ~{omitted_lines} lines; bytes {head_end}..{tail_start}] ...\n"
    );
    out.push_str(&tail_display);
    Some(TruncatedText {
        text: out,
        head_end,
        tail_start,
        omitted_bytes,
        cr_collapsed,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Run {
    /// Single executable name on PATH (e.g. "bash", "python3", "ffmpeg") or executable file path — mutually exclusive with `command`. Put flags/paths in `arguments` (or use `command` for a shell command line).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub program: String,
    /// Optional shell command line sugar (mutually exclusive with `program` and `arguments`), desugared cleanly to `program = "bash", arguments = ["-c", command]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Execution directory: defaults to "workspace" when `receiving` is omitted, and "scratch" when `receiving` is set. Pass "scratch" for an isolated temp dir without shared workspace files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<Directory>,
    /// Receiving check in fresh scratch with exact issued files only; do not combine with files, stdin, stdin_text, or directory:workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receiving: Option<Receiving>,
    /// Literal CLI arguments (flags, subcommands, file paths, or ["-c", "..."] for bash/sh). Do NOT combine with `command` or put CLI args/paths in `stdin_text`.
    #[serde(default)]
    pub arguments: Vec<String>,
    /// Relative paths mapped to exact asset revisions or byte objects (workspace mode never overwrites differing files).
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// Required relative regular files to capture after exit; missing files set success=false.
    #[serde(default)]
    pub outputs: Vec<String>,
    /// Optional relative regular files to capture if present after exit without failing success if absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs_optional: Vec<String>,
    /// Exact asset revision or byte object for stdin.
    #[serde(default)]
    pub stdin: Option<String>,
    /// Inline UTF-8 text piped to stdin when `stdin` is omitted (e.g. script source for `python3 -` or piped text data). NEVER pass CLI flags or file paths here — put those in `arguments`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin_text: Option<String>,
    /// Streams to include inline as UTF-8 text (`["stdout","stderr"]`; also accepts `true`/`false` or `"stdout"`/`"stderr"`/`"both"`; capped at 32 KiB head+tail; full stream is always retained as an object).
    #[serde(
        default,
        skip_serializing_if = "BTreeSet::is_empty",
        deserialize_with = "deserialize_return_text"
    )]
    pub return_text: BTreeSet<Stream>,
    /// Optional process deadline in seconds; omit for no deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Directory {
    #[default]
    Scratch,
    Workspace,
}

impl Directory {
    fn is_scratch(&self) -> bool {
        *self == Self::Scratch
    }
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    Stdout,
    Stderr,
}

fn parse_return_text_token<E: serde::de::Error>(
    raw: &str,
) -> std::result::Result<BTreeSet<Stream>, E> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "stdout" => Ok(BTreeSet::from([Stream::Stdout])),
        "stderr" => Ok(BTreeSet::from([Stream::Stderr])),
        "both" => Ok(BTreeSet::from([Stream::Stdout, Stream::Stderr])),
        _ => Err(E::invalid_value(
            serde::de::Unexpected::Str(raw),
            &"\"stdout\", \"stderr\", \"both\", boolean, null, or an array of stream names",
        )),
    }
}

fn deserialize_return_text<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<BTreeSet<Stream>, D::Error> {
    struct ReturnTextVisitor;

    impl<'de> serde::de::Visitor<'de> for ReturnTextVisitor {
        type Value = BTreeSet<Stream>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(
                "an array of stream names ([\"stdout\",\"stderr\"]), a stream string (\"stdout\"|\"stderr\"|\"both\"), a boolean, or null",
            )
        }

        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(BTreeSet::new())
        }

        fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(BTreeSet::new())
        }

        fn visit_bool<E: serde::de::Error>(self, v: bool) -> std::result::Result<Self::Value, E> {
            if v {
                Ok(BTreeSet::from([Stream::Stdout, Stream::Stderr]))
            } else {
                Ok(BTreeSet::new())
            }
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
            parse_return_text_token(v)
        }

        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut out = BTreeSet::new();
            while let Some(item) = seq.next_element::<String>()? {
                out.extend(parse_return_text_token::<A::Error>(&item)?);
            }
            Ok(out)
        }
    }

    d.deserialize_any(ReturnTextVisitor)
}

fn has_shell_operator(program: &str) -> bool {
    program.contains("&&")
        || program.contains("||")
        || program.contains('|')
        || program.contains(';')
}

fn is_path_like(program: &str) -> bool {
    program.contains('/') || (cfg!(windows) && program.contains('\\'))
}

/// Whether `program` is a whole command line (shell operators, or an executable followed by
/// whitespace-separated arguments) rather than an executable name or a path that merely
/// contains spaces. A path-like first word only counts as an executable when it names an
/// existing file (resolved against `cwd`, or only when absolute while `cwd` is unknown), so
/// legitimate executable paths containing spaces are never misreported as command lines.
fn program_looks_like_command_line(program: &str, cwd: Option<&Path>) -> bool {
    if has_shell_operator(program) {
        return true;
    }
    let mut words = program.split_whitespace();
    let (Some(head), Some(_)) = (words.next(), words.next()) else {
        return false;
    };
    if !is_path_like(head) {
        return true;
    }
    let head = Path::new(head);
    match cwd {
        Some(cwd) => cwd.join(head).is_file(),
        None => head.is_absolute() && head.is_file(),
    }
}

fn shell_command_program_error(program: &str, arguments: &[String]) -> String {
    const MAX_ECHO: usize = 160;
    const MAX_EXAMPLE: usize = 4096;
    let live = crate::secret_hygiene::collect_live_secrets(&[]);
    let safe_program = crate::secret_hygiene::redact_text(program, &live).text;
    let safe_args: Vec<String> = arguments
        .iter()
        .map(|arg| crate::secret_hygiene::redact_text(arg, &live).text)
        .collect();
    let quoted = |text: &str| serde_json::to_string(text).unwrap_or_else(|_| format!("{text:?}"));
    let trimmed = safe_program.trim();
    let got = if trimmed.len() > MAX_ECHO {
        let end = utf8_floor_boundary(trimmed, MAX_ECHO);
        quoted(&format!("{}...", &trimmed[..end]))
    } else {
        quoted(trimmed)
    };
    let script = if trimmed.len() <= MAX_EXAMPLE {
        quoted(trimmed)
    } else {
        quoted("<your full command line>")
    };
    let split_example = (!has_shell_operator(trimmed)
        && !trimmed.contains(['\'', '"', '`', '$', '>', '<', '\\', '&', '\n', '\r']))
    .then(|| {
        let mut words = trimmed.split_whitespace();
        let exe = words.next()?;
        let args: Vec<&str> = words.chain(safe_args.iter().map(String::as_str)).collect();
        if args.is_empty() || trimmed.len() > MAX_EXAMPLE {
            return None;
        }
        Some(format!(
            r#"{{"program": {}, "arguments": {}}}"#,
            quoted(exe),
            serde_json::to_string(&args).ok()?
        ))
    })
    .flatten();
    let shell_example = format!(r#"{{"program": "bash", "arguments": ["-c", {script}]}}"#);
    let fold_note = if safe_args.is_empty() || split_example.is_some() {
        ""
    } else {
        " (fold your existing arguments into that command string)"
    };
    let message = match split_example {
        Some(example) => format!(
            r#"program must be a single executable name (like "bash" or "python3") or an executable file path, not a full command line (got {got}). Put flags/paths in "arguments", e.g. {example}, or run it as a shell command with {shell_example}."#
        ),
        None => format!(
            r#"program must be a single executable name (like "bash" or "python3") or an executable file path, not a full command line (got {got}). Run it as a shell command with {shell_example}{fold_note}, or put the executable in "program" and each flag/path in "arguments"."#
        ),
    };
    crate::secret_hygiene::redact_text(&message, &live).text
}

fn push_diagnostic_sample(out: &mut String, bytes: &[u8]) {
    const MAX_HALF: usize = 8 * 1024;
    if bytes.len() <= MAX_HALF * 2 {
        out.push_str(&String::from_utf8_lossy(bytes));
    } else {
        out.push_str(&String::from_utf8_lossy(&bytes[..MAX_HALF]));
        out.push('\n');
        out.push_str(&String::from_utf8_lossy(&bytes[bytes.len() - MAX_HALF..]));
    }
}

struct FailureHintContext<'a> {
    project: &'a Path,
    shared_directory: &'a Path,
    process_started: bool,
    exit: Option<i32>,
    error: Option<&'a str>,
    stdout: &'a [u8],
    stderr: &'a [u8],
    live_secrets: &'a crate::secret_hygiene::LiveSecretSet,
}

fn build_failure_hint(input: &Run, ctx: &FailureHintContext<'_>) -> Option<String> {
    let failed_exit = ctx.process_started && ctx.exit.is_some_and(|code| code != 0);
    let is_plain_scratch =
        input.effective_directory() == Directory::Scratch && input.receiving.is_none();
    let (_, resolved_args) = input.resolved_command();
    let check_stdin_args = failed_exit && resolved_args.is_empty() && input.stdin_text.is_some();
    if !failed_exit {
        if is_plain_scratch
            && !ctx.process_started
            && ctx.error.is_some_and(|msg| msg.contains("was not found"))
        {
            return Some(
                "Command ran in isolated 'scratch' directory (without shared workspace files or workspace .local packages). Pass directory: \"workspace\" to access project files and installed packages.".to_owned(),
            );
        }
        return None;
    }
    if !is_plain_scratch && !check_stdin_args {
        return None;
    }

    let mut hints = Vec::new();
    let sample_cap = ctx.stderr.len().min(16 * 1024 + 1) + ctx.stdout.len().min(16 * 1024 + 1) + 2;
    let mut combined = String::with_capacity(sample_cap);
    push_diagnostic_sample(&mut combined, ctx.stderr);
    combined.push('\n');
    push_diagnostic_sample(&mut combined, ctx.stdout);
    let combined_lower = combined.to_ascii_lowercase();

    if is_plain_scratch {
        let scratch_runtime_miss = combined.contains("ModuleNotFoundError")
            || combined.contains("FileNotFoundError")
            || combined.contains("No module named")
            || combined_lower.contains("no such file")
            || combined_lower.contains("command not found");
        if scratch_runtime_miss {
            hints.push(
                "Command ran in isolated 'scratch' directory (without shared workspace files or workspace .local packages). Pass directory: \"workspace\" to access project files and installed packages.".to_owned(),
            );
        }
    }

    if failed_exit && resolved_args.is_empty() {
        if let Some(raw_stdin) = input.stdin_text.as_deref() {
            let trimmed_raw = raw_stdin.trim();
            if !trimmed_raw.is_empty() && !trimmed_raw.contains('\n') && !trimmed_raw.contains('\r') {
                let matches_file = !trimmed_raw.contains('\0')
                    && (ctx.project.join(trimmed_raw).is_file()
                        || ctx.shared_directory.join(trimmed_raw).is_file());
                let is_short_line = trimmed_raw.len() <= 200;
                if is_short_line || matches_file {
                    let has_usage_error = combined_lower.contains("usage:")
                        || combined_lower.contains("required:")
                        || combined_lower.contains("arguments are required")
                        || combined_lower.contains("missing operand")
                        || combined_lower.contains("missing file operand");
                    let has_name_error = combined.contains("NameError")
                        && (matches_file || !trimmed_raw.contains(['(', ')', '=', ';', '{', '}']));
                    if has_usage_error || has_name_error {
                        let safe_stdin =
                            crate::secret_hygiene::redact_text(trimmed_raw, ctx.live_secrets).text;
                        let trimmed = safe_stdin.trim();
                        let snippet = if trimmed.len() > 80 {
                            let end = utf8_floor_boundary(trimmed, 80);
                            format!("{}...", &trimmed[..end])
                        } else {
                            trimmed.to_owned()
                        };
                        let suggested_args = if trimmed.len() <= 80
                            && !matches_file
                            && !trimmed.contains(['\'', '"'])
                            && trimmed.chars().any(char::is_whitespace)
                        {
                            let tokens: Vec<&str> = snippet.split_whitespace().collect();
                            serde_json::to_string(&tokens).unwrap_or_else(|_| {
                                let q = serde_json::to_string(&snippet)
                                    .unwrap_or_else(|_| format!("{snippet:?}"));
                                format!("[{q}]")
                            })
                        } else {
                            let q = serde_json::to_string(&snippet)
                                .unwrap_or_else(|_| format!("{snippet:?}"));
                            format!("[{q}]")
                        };
                        hints.push(format!(
                            "You passed '{snippet}' via stdin_text with empty arguments. CLI file paths/flags must be passed in \"arguments\": {suggested_args}, not stdin_text."
                        ));
                    }
                }
            }
        }
    }

    (!hints.is_empty())
        .then(|| crate::secret_hygiene::redact_text(&hints.join(" "), ctx.live_secrets).text)
}

fn is_single_executable_token(s: &str) -> bool {
    if s.is_empty() || s != s.trim() || matches!(s, "." | "..") || s.starts_with('-') {
        return false;
    }
    s.chars().all(|c| {
        if c.is_whitespace() || c.is_control() {
            return false;
        }
        #[cfg(not(windows))]
        if c == '\\' {
            return false;
        }
        !matches!(
            c,
            '|' | '&'
                | ';'
                | '<'
                | '>'
                | '$'
                | '`'
                | '('
                | ')'
                | '{'
                | '}'
                | '\''
                | '"'
                | '*'
                | '?'
                | '['
                | ']'
                | '~'
                | '='
                | '#'
                | '!'
        )
    })
}

pub(in crate::neural) fn validate_timeout_seconds(timeout_seconds: Option<u64>) -> Result<()> {
    match timeout_seconds {
        Some(0) => Err(failure(
            "Choose a positive timeout_seconds or omit the deadline",
        )),
        Some(t) if t > MAX_LOCAL_TIMEOUT_SECONDS => Err(failure(format!(
            "command.local timeout_seconds must be at most {MAX_LOCAL_TIMEOUT_SECONDS} seconds (got {t})"
        ))),
        _ => Ok(()),
    }
}

impl Run {
    /// Effective execution directory: `Workspace` by default for normal runs,
    /// `Scratch` by default for `receiving` checks unless explicitly overridden.
    pub fn effective_directory(&self) -> Directory {
        self.directory.unwrap_or_else(|| {
            if self.receiving.is_some() {
                Directory::Scratch
            } else {
                Directory::Workspace
            }
        })
    }

    /// Resolve `(argv0, arguments)` without mutating serialized `Run` fields:
    /// - When `program` is absent, `command` is a single executable token, and
    ///   `arguments` is non-empty, resolve directly to `(cmd, arguments)` (no shell).
    /// - Otherwise, when `command` is set (e.g. standalone shell command with empty
    ///   `arguments`), desugar cleanly to `("bash", ["-c", cmd])`.
    /// - Otherwise return `(self.program, self.arguments)` directly.
    pub fn resolved_command(&self) -> (&str, Vec<String>) {
        if let Some(cmd) = &self.command {
            if self.program.trim().is_empty()
                && !self.arguments.is_empty()
                && is_single_executable_token(cmd)
            {
                (cmd.as_str(), self.arguments.clone())
            } else {
                ("bash", vec!["-c".to_owned(), cmd.clone()])
            }
        } else {
            (self.program.as_str(), self.arguments.clone())
        }
    }

    pub(in crate::neural) fn validate_program(&self) -> Result<()> {
        let has_program = !self.program.trim().is_empty();
        if let Some(cmd) = &self.command {
            if has_program {
                return Err(failure(
                    "Specify either `program` or `command`, not both",
                ));
            }
            if !self.arguments.is_empty() {
                if is_single_executable_token(cmd) {
                    return Ok(());
                }
                return Err(failure(
                    "Do not combine `command` with `arguments`; use `program` + `arguments` for direct executable invocation, or pass a standalone shell `command` without `arguments`",
                ));
            }
            if cmd.trim().is_empty() || cmd.contains('\0') {
                return Err(failure("Provide a non-empty shell command without NUL bytes"));
            }
            return Ok(());
        }
        if !has_program || self.program.contains('\0') {
            return Err(failure(
                "Name the local executable (`program`) or provide a shell `command` to run",
            ));
        }
        // Workspace-relative paths cannot be resolved before launch; `launch::executable`
        // repeats this check against the actual working directory once the program is not found.
        let existing_absolute_path = {
            let path = Path::new(&self.program);
            path.is_absolute() && path.exists()
        };
        if self.arguments.is_empty()
            && !existing_absolute_path
            && program_looks_like_command_line(&self.program, None)
        {
            return Err(failure(shell_command_program_error(
                &self.program,
                &self.arguments,
            )));
        }
        Ok(())
    }

    pub(in crate::neural) fn project_inputs(&self, db: &Connection) -> Result<BTreeMap<String, String>> {
        if let Some(subject) = &self.receiving {
            let effective_dir = self.effective_directory();
            if effective_dir != Directory::Scratch
                || !self.files.is_empty()
                || self.stdin.is_some()
                || self.stdin_text.is_some()
            {
                let mut conflicts = Vec::new();
                if effective_dir != Directory::Scratch { conflicts.push("directory:workspace"); }
                if !self.files.is_empty() { conflicts.push("files"); }
                if self.stdin.is_some() { conflicts.push("stdin"); }
                if self.stdin_text.is_some() { conflicts.push("stdin_text"); }
                return Err(failure(format!("A receiving check starts in scratch with only the issued files. Conflicting inputs: {}. Omit files, stdin, and stdin_text and use directory:scratch. For additional retained inputs, omit receiving and use an ordinary scratch run, or include the needed files in the issued assembly. Dependencies are not loaded implicitly. Pass inline check scripts via arguments (e.g. python3 -c ...) instead of stdin_text.", conflicts.join(", "))));
            }
            subject.files(db)
        } else {
            Ok(self.files.clone())
        }
    }

    fn validated_inputs_with_digests(
        &self,
        db: &Connection,
        actor: Option<&str>,
    ) -> Result<(BTreeMap<String, String>, BTreeMap<String, String>)> {
        self.validate_program()?;
        validate_timeout_seconds(self.timeout_seconds)?;
        if self.stdin.is_some() && self.stdin_text.is_some() {
            return Err(failure("Specify either stdin or stdin_text, not both"));
        }
        let files = self.project_inputs(db)?;
        let mut all_outputs =
            Vec::with_capacity(self.outputs.len() + self.outputs_optional.len());
        all_outputs.extend_from_slice(&self.outputs);
        all_outputs.extend_from_slice(&self.outputs_optional);
        let (_, resolved_args) = self.resolved_command();
        check_run_paths(&resolved_args, &files, &all_outputs)?;
        let mut digests = BTreeMap::new();
        for reference in files.values().chain(&self.stdin) {
            if !digests.contains_key(reference.as_str()) {
                let digest = if actor.is_some() {
                    crate::neural::context::byte_resource_for(db, actor, reference)?.digest
                } else {
                    resolve_byte_digest(db, reference)?
                };
                digests.insert(reference.clone(), digest);
            }
        }
        Ok((files, digests))
    }

    pub fn validated_inputs_for(
        &self,
        db: &Connection,
        actor: Option<&str>,
    ) -> Result<BTreeMap<String, String>> {
        Ok(self.validated_inputs_with_digests(db, actor)?.0)
    }
}

fn resolve_byte_digest(db: &Connection, reference: &str) -> Result<String> {
    if let Some(digest) = reference.strip_prefix("object:") {
        let mut stmt = db.prepare_cached("SELECT 1 FROM objects WHERE digest=?1")?;
        if stmt.exists([digest])? {
            return Ok(digest.to_owned());
        }
        return Err(failure("Unknown byte object"));
    }
    let record = store::exact(db, reference)?;
    if record.reference.kind != "asset" || record.reference.handle() != reference {
        return Err(failure("Use an exact asset revision or byte object"));
    }
    record.body["blob"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| failure("Asset has no content"))
}

fn load_verified_resource_bytes(
    db: &Connection,
    actor: Option<&str>,
    reference: &str,
    digest: &str,
) -> Result<Vec<u8>> {
    let resource = crate::neural::context::byte_resource_for(db, actor, reference)?;
    if resource.digest != digest {
        return Err(failure("Resolved resource digest differs from validated digest"));
    }
    Ok(resource.bytes)
}

struct CapturedStream {
    bytes: Vec<u8>,
    observed_bytes: u64,
    capture_complete: bool,
    redacted_secret_count: usize,
}

fn read_stream(mut file: File) -> Result<CapturedStream> {
    let end = file.metadata()?.len();
    file.rewind()?;
    if end <= MAX_CAPTURED_STREAM_BYTES {
        // Reserve spare capacity beyond `end` so `Take::read_to_end`'s final
        // EOF probe does not trigger amortized capacity doubling on multi-MB outputs.
        let mut bytes = Vec::with_capacity((end as usize).saturating_add(64));
        file.take(end).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != end {
            return Err(failure("Output changed while capturing the observed range"));
        }
        return Ok(CapturedStream {
            bytes,
            observed_bytes: end,
            capture_complete: true,
            redacted_secret_count: 0,
        });
    }
    // Bound captured output to prevent OOM on runaway stdout/stderr without ever
    // splicing synthetic marker strings into the stored object bytes.
    let cap = MAX_CAPTURED_STREAM_BYTES as usize;
    let mut bytes = Vec::with_capacity(cap.saturating_add(64));
    file.take(MAX_CAPTURED_STREAM_BYTES).read_to_end(&mut bytes)?;
    // If the prefix is pure UTF-8 cut mid-codepoint at the cap boundary, trim only
    // the 1..=3 trailing incomplete codepoint bytes; never alter binary streams.
    if let Err(err) = std::str::from_utf8(&bytes) {
        if err.error_len().is_none() {
            bytes.truncate(err.valid_up_to());
        }
    }
    Ok(CapturedStream {
        bytes,
        observed_bytes: end,
        capture_complete: false,
        redacted_secret_count: 0,
    })
}

/// Redact secrets across all valid UTF-8 spans of a byte buffer while preserving
/// any non-UTF-8 binary byte sequences verbatim so invalid UTF-8 bytes can never
/// bypass secret redaction.
pub(super) fn redact_bytes_preserving_binary<'a>(
    bytes: &'a [u8],
    live_secrets: &crate::secret_hygiene::LiveSecretSet,
) -> (Cow<'a, [u8]>, usize) {
    if let Ok(text) = std::str::from_utf8(bytes) {
        let redacted = crate::secret_hygiene::redact_text(text, live_secrets);
        return if redacted.redacted_count > 0 {
            (Cow::Owned(redacted.text.into_bytes()), redacted.redacted_count)
        } else {
            (Cow::Borrowed(bytes), 0)
        };
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut total_redacted = 0usize;
    let mut remaining = bytes;
    while !remaining.is_empty() {
        match std::str::from_utf8(remaining) {
            Ok(valid) => {
                let redacted = crate::secret_hygiene::redact_text(valid, live_secrets);
                total_redacted = total_redacted.saturating_add(redacted.redacted_count);
                out.extend_from_slice(redacted.text.as_bytes());
                break;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    if let Ok(valid) = std::str::from_utf8(&remaining[..valid_len]) {
                        let redacted = crate::secret_hygiene::redact_text(valid, live_secrets);
                        total_redacted = total_redacted.saturating_add(redacted.redacted_count);
                        out.extend_from_slice(redacted.text.as_bytes());
                    } else {
                        out.extend_from_slice(&remaining[..valid_len]);
                    }
                }
                let invalid_len = err
                    .error_len()
                    .unwrap_or_else(|| remaining.len().saturating_sub(valid_len));
                let step = valid_len.saturating_add(invalid_len);
                out.extend_from_slice(&remaining[valid_len..step]);
                remaining = &remaining[step..];
            }
        }
    }
    if total_redacted > 0 {
        (Cow::Owned(out), total_redacted)
    } else {
        (Cow::Borrowed(bytes), 0)
    }
}

fn redact_captured_stream(
    stream: &mut CapturedStream,
    live_secrets: &crate::secret_hygiene::LiveSecretSet,
) {
    let (redacted_bytes, count) = redact_bytes_preserving_binary(&stream.bytes, live_secrets);
    if count > 0 {
        stream.bytes = redacted_bytes.into_owned();
        stream.redacted_secret_count = count;
    }
}

struct RedactedLocalPersistence {
    intent: Value,
    argv0: String,
    arguments: Vec<String>,
    stdin_text: Option<String>,
}

fn redact_local_run_for_persistence(
    input: &Run,
    live_secrets: &crate::secret_hygiene::LiveSecretSet,
) -> Result<RedactedLocalPersistence> {
    let mut intent = serde_json::to_value(input)?;
    if let Some(obj) = intent.as_object_mut() {
        for field in ["program", "command", "stdin_text"] {
            if let Some(s) = obj.get(field).and_then(Value::as_str).map(str::to_owned) {
                let r = crate::secret_hygiene::redact_text(&s, live_secrets);
                if r.redacted_count > 0 {
                    obj.insert(field.to_owned(), Value::String(r.text));
                }
            }
        }
        if let Some(args) = obj.get_mut("arguments").and_then(Value::as_array_mut) {
            for item in args.iter_mut() {
                if let Some(s) = item.as_str() {
                    let r = crate::secret_hygiene::redact_text(s, live_secrets);
                    if r.redacted_count > 0 {
                        *item = Value::String(r.text);
                    }
                }
            }
        }
    }
    let (resolved_program, resolved_arguments) = input.resolved_command();
    let argv0 = crate::secret_hygiene::redact_text(resolved_program, live_secrets).text;
    let arguments = resolved_arguments
        .iter()
        .map(|arg| crate::secret_hygiene::redact_text(arg, live_secrets).text)
        .collect();
    let stdin_text = input
        .stdin_text
        .as_deref()
        .map(|text| crate::secret_hygiene::redact_text(text, live_secrets).text);
    Ok(RedactedLocalPersistence {
        intent,
        argv0,
        arguments,
        stdin_text,
    })
}

fn cleanup_surviving_process_group(child_pid: u32) {
    #[cfg(unix)]
    if let Some(raw_pid) = i32::try_from(child_pid).ok().filter(|&p| p > 1) {
        // Check if any grandchild remains in the child's process group before signalling.
        if unsafe { libc::kill(-raw_pid, 0) } == 0 {
            unsafe {
                libc::kill(-raw_pid, libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child_pid;
    }
}

const INLINE_CACHE_BLOB_MAX_BYTES: usize = 4 * 1024 * 1024;

struct PreparedBlob<'a> {
    bytes: &'a [u8],
    media: &'static str,
    precomputed_digest: Option<String>,
}

impl<'a> PreparedBlob<'a> {
    fn from_bytes(bytes: &'a [u8]) -> Self {
        Self::with_utf8(bytes, std::str::from_utf8(bytes).is_ok())
    }

    fn with_utf8(bytes: &'a [u8], is_utf8: bool) -> Self {
        let media = if is_utf8 {
            "text/plain; charset=utf-8"
        } else {
            "application/octet-stream"
        };
        let precomputed_digest = (bytes.len() > INLINE_CACHE_BLOB_MAX_BYTES)
            .then(|| crate::store::sha256_bytes(bytes));
        Self {
            bytes,
            media,
            precomputed_digest,
        }
    }

    fn store_value(&self, db: &Connection) -> Result<Value> {
        let digest = if let Some(digest) = &self.precomputed_digest {
            let mut exists_stmt = db.prepare_cached("SELECT 1 FROM objects WHERE digest=?1")?;
            if !exists_stmt.exists([digest.as_str()])? {
                let mut insert_stmt = db.prepare_cached(
                    "INSERT INTO objects(digest,media,bytes) VALUES(?1,?2,?3) ON CONFLICT(digest) DO NOTHING",
                )?;
                insert_stmt.execute(rusqlite::params![digest, self.media, self.bytes])?;
            }
            digest.clone()
        } else {
            store::put_bytes(db, self.media, self.bytes)?
        };
        Ok(json!({
            "object": format!("object:{digest}"),
            "bytes": self.bytes.len(),
        }))
    }
}

struct PreparedExcerpt {
    text: String,
    complete: bool,
    cr_collapsed: bool,
    head_end: usize,
    tail_start: Option<usize>,
    omitted_bytes: usize,
}

struct PreparedStream<'a> {
    blob: PreparedBlob<'a>,
    excerpt: Option<PreparedExcerpt>,
    observed_bytes: u64,
    capture_complete: bool,
    redacted_secret_count: usize,
}

impl<'a> PreparedStream<'a> {
    fn new(stream: &'a CapturedStream) -> Self {
        let bytes = stream.bytes.as_slice();
        match std::str::from_utf8(bytes) {
            Ok(text) => {
                // Compute head_range / tail_range directly on the raw uncollapsed bytes so
                // asset.read {start, end} always addresses exact byte offsets in `object:<digest>`.
                let excerpt = match truncate_head_tail(text, DEFAULT_EXCERPT_BYTES) {
                    Some(truncated) => PreparedExcerpt {
                        text: truncated.text,
                        complete: false,
                        cr_collapsed: truncated.cr_collapsed,
                        head_end: truncated.head_end,
                        tail_start: Some(truncated.tail_start),
                        omitted_bytes: truncated.omitted_bytes,
                    },
                    None => {
                        let collapsed = collapse_cr_overwrites(text);
                        let cr_collapsed = collapsed.as_ref() != text;
                        PreparedExcerpt {
                            text: collapsed.into_owned(),
                            complete: stream.capture_complete && !cr_collapsed,
                            cr_collapsed,
                            head_end: bytes.len(),
                            tail_start: None,
                            omitted_bytes: 0,
                        }
                    }
                };
                Self {
                    blob: PreparedBlob::with_utf8(bytes, true),
                    excerpt: Some(excerpt),
                    observed_bytes: stream.observed_bytes,
                    capture_complete: stream.capture_complete,
                    redacted_secret_count: stream.redacted_secret_count,
                }
            }
            Err(_) => Self {
                blob: PreparedBlob::with_utf8(bytes, false),
                excerpt: None,
                observed_bytes: stream.observed_bytes,
                capture_complete: stream.capture_complete,
                redacted_secret_count: stream.redacted_secret_count,
            },
        }
    }

    fn store_value(self, db: &Connection) -> Result<Value> {
        let mut v = self.blob.store_value(db)?;
        let total = self.blob.bytes.len();
        v["reference"] = v["object"].clone();
        v["total_bytes"] = json!(total);
        v["observed_bytes"] = json!(self.observed_bytes);
        v["capture_complete"] = json!(self.capture_complete);
        if !self.capture_complete {
            v["capture_omitted_bytes"] = json!(self.observed_bytes.saturating_sub(total as u64));
        }
        let redacted = self.redacted_secret_count > 0;
        if redacted {
            v["secrets_redacted"] = json!(true);
            v["redacted"] = json!(true);
            v["redacted_secret_count"] = json!(self.redacted_secret_count);
        }
        match self.excerpt {
            Some(ex) if ex.complete && self.capture_complete && !ex.cr_collapsed => {
                v["range"] = json!([0, total]);
                v["body_complete"] = json!(!redacted);
                v["lead_only_not_full_read"] = json!(redacted);
                v["excerpt"] = Value::String(ex.text);
                v["excerpt_complete"] = Value::Bool(!redacted);
            }
            Some(ex) => {
                if ex.cr_collapsed {
                    v["cr_collapsed"] = json!(true);
                }
                v["range"] = json!([0, ex.head_end]);
                if let Some(ts) = ex.tail_start {
                    v["head_range"] = json!([0, ex.head_end]);
                    v["tail_range"] = json!([ts, total]);
                    v["truncated"] = json!(true);
                    v["omitted_bytes"] = json!(ex.omitted_bytes);
                } else if !self.capture_complete {
                    v["head_range"] = json!([0, ex.head_end]);
                    v["truncated"] = json!(true);
                    v["omitted_bytes"] = json!(ex.omitted_bytes);
                }
                v["body_complete"] = json!(false);
                v["lead_only_not_full_read"] = json!(true);
                v["excerpt"] = Value::String(ex.text);
                v["excerpt_complete"] = Value::Bool(false);
            }
            None => {
                v["range"] = json!([0, 0]);
                v["body_complete"] = json!(false);
                v["lead_only_not_full_read"] = json!(true);
                if !self.capture_complete {
                    v["truncated"] = json!(true);
                }
            }
        }
        Ok(v)
    }
}

/// Render only the actor's selected streams into the *following input*. The
/// immutable execution receipt retains the intent and byte objects, not a
/// second copy of every log. This projection never dispatches the command.
pub(crate) fn project_streams(db: &Connection, result: &mut Value) -> Result<()> {
    let run = &mut result["result"];
    if run["format"] != "local-project-run-v1" {
        return Ok(());
    }
    let live_secrets = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
    if let Some(hint) = run.get("hint").and_then(Value::as_str).map(str::to_owned) {
        let redacted = crate::secret_hygiene::redact_text(&hint, &live_secrets);
        if redacted.redacted_count > 0 {
            run["hint"] = Value::String(redacted.text);
        }
    }
    if let Some(err) = run.get("error").and_then(Value::as_str).map(str::to_owned) {
        let redacted = crate::secret_hygiene::redact_text(&err, &live_secrets);
        if redacted.redacted_count > 0 {
            run["error"] = Value::String(redacted.text);
        }
    }
    let selected: BTreeSet<Stream> = run["intent"]
        .get("return_text")
        .map(deserialize_return_text)
        .transpose()?
        .unwrap_or_default();
    for mode in [Stream::Stdout, Stream::Stderr] {
        if !selected.contains(&mode) {
            continue;
        }
        let name = match mode {
            Stream::Stdout => "stdout",
            Stream::Stderr => "stderr",
        };
        let observed = &mut run[name];
        let Some(object_ref) = observed["object"].as_str().map(str::to_owned) else {
            return Err(failure("Missing local stream reference"));
        };
        let reference = object_ref
            .strip_prefix("object:")
            .ok_or_else(|| failure("Missing local stream reference"))?;
        let bytes = store::bytes_arc(db, reference)?;
        let length = bytes.len();
        if observed["bytes"].as_u64() != Some(length as u64) {
            return Err(failure(
                "Local stream length differs from the execution receipt",
            ));
        }
        let capture_complete = observed["capture_complete"].as_bool().unwrap_or(true);
        let observed_bytes = observed["observed_bytes"]
            .as_u64()
            .unwrap_or(length as u64);
        let prior_secrets_redacted = observed["secrets_redacted"].as_bool().unwrap_or(false);
        match std::str::from_utf8(&bytes) {
            Ok(text) => match truncate_head_tail(text, MAX_INLINE_STREAM_BYTES) {
                Some(truncated) => {
                    let redacted =
                        crate::secret_hygiene::redact_text(&truncated.text, &live_secrets);
                    let mut projected = json!({
                        "object": object_ref,
                        "reference": object_ref,
                        "bytes": length,
                        "total_bytes": length,
                        "observed_bytes": observed_bytes,
                        "capture_complete": capture_complete,
                        "range": [0, truncated.head_end],
                        "head_range": [0, truncated.head_end],
                        "tail_range": [truncated.tail_start, length],
                        "body_complete": false,
                        "lead_only_not_full_read": true,
                        "text": redacted.text,
                        "truncated": true,
                        "omitted_bytes": truncated.omitted_bytes,
                        "note": format!("Retained stream object at {object_ref}; use asset.read with {{start, end}} for omitted ranges."),
                    });
                    if truncated.cr_collapsed {
                        projected["cr_collapsed"] = json!(true);
                    }
                    if !capture_complete {
                        projected["capture_omitted_bytes"] =
                            json!(observed_bytes.saturating_sub(length as u64));
                    }
                    if prior_secrets_redacted || redacted.redacted_count > 0 {
                        projected["secrets_redacted"] = json!(true);
                        projected["redacted"] = json!(true);
                    }
                    *observed = projected;
                }
                None => {
                    let redacted = crate::secret_hygiene::redact_text(text, &live_secrets);
                    let was_redacted = prior_secrets_redacted || redacted.redacted_count > 0;
                    let mut projected = json!({
                        "object": object_ref,
                        "reference": object_ref,
                        "bytes": length,
                        "total_bytes": length,
                        "observed_bytes": observed_bytes,
                        "capture_complete": capture_complete,
                        "range": [0, length],
                        "body_complete": capture_complete && !was_redacted,
                        "lead_only_not_full_read": !capture_complete || was_redacted,
                        "text": redacted.text,
                    });
                    if !capture_complete {
                        projected["truncated"] = json!(true);
                        projected["capture_omitted_bytes"] =
                            json!(observed_bytes.saturating_sub(length as u64));
                    }
                    if was_redacted {
                        projected["secrets_redacted"] = json!(true);
                        projected["redacted"] = json!(true);
                    }
                    *observed = projected;
                }
            },
            Err(_) => {
                observed["reference"] = json!(object_ref);
                observed["total_bytes"] = json!(length);
                observed["observed_bytes"] = json!(observed_bytes);
                observed["capture_complete"] = json!(capture_complete);
                observed["range"] = json!([0, 0]);
                observed["body_complete"] = json!(false);
                observed["lead_only_not_full_read"] = json!(true);
                if !capture_complete {
                    observed["truncated"] = json!(true);
                    observed["capture_omitted_bytes"] =
                        json!(observed_bytes.saturating_sub(length as u64));
                }
                observed["text_unavailable"] = json!("Stream is not UTF-8; exact bytes retained");
            }
        }
    }
    // In the shared tree the actor needs the actual command alongside the
    // result (e.g. which relative path produced a diagnostic). Keep one copy.
    if let Some(obj) = run.as_object_mut() {
        obj.remove("intent");
        if let Some(argv0) = obj.get("argv0").and_then(Value::as_str).map(str::to_owned) {
            let redacted = crate::secret_hygiene::redact_text(&argv0, &live_secrets);
            if redacted.redacted_count > 0 {
                obj.insert("argv0".to_owned(), Value::String(redacted.text));
            }
        }
        if obj["host"]["directory_mode"] != "workspace" {
            obj.remove("arguments");
        } else if let Some(args) = obj.get_mut("arguments").and_then(Value::as_array_mut) {
            for item in args.iter_mut() {
                if let Some(s) = item.as_str() {
                    let redacted = crate::secret_hygiene::redact_text(s, &live_secrets);
                    if redacted.redacted_count > 0 {
                        *item = Value::String(redacted.text);
                    }
                }
            }
        }
    }
    Ok(())
}

fn shebang_interpreter(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 256];
    let n = file.read(&mut buf).ok()?;
    let rest = buf[..n].strip_prefix(b"#!")?;
    let line = rest
        .split(|&b| b == b'\n' || b == b'\r')
        .next()
        .unwrap_or(&[]);
    let text = std::str::from_utf8(line).ok()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[derive(Deserialize)]
struct LocalProxyRuntimeConfig {
    #[serde(default)]
    allow_local_proxy_env: bool,
    #[serde(default)]
    auth_route: Option<Value>,
    #[serde(default)]
    platform_key_file: Option<Value>,
    #[serde(default)]
    openrouter_key_file: Option<Value>,
    #[serde(default)]
    local_llm: Option<crate::local_llm::WorkspaceLocalLlmConfig>,
    #[serde(default)]
    colab_cli: Option<crate::colab_cli::WorkspaceColabConfig>,
}

/// Only called by the runner after pending → dispatched. In particular there
/// is no command retry on an error, cancellation or interrupted process.
pub(crate) fn run(
    root: &Path,
    shared_directory: &Path,
    origin: Origin<'_>,
    input: Run,
    mut stop: impl FnMut() -> bool,
) -> Result<Value> {
    let wall_started = Instant::now();
    let effective_directory = input.effective_directory();
    let (resolved_program, resolved_arguments) = input.resolved_command();
    let resolved_program = resolved_program.to_owned();
    let mut workspace = store::Store::open(root)?;
    // At dispatch even a same-decision issue is committed. Resolve names and
    // verify the issuing decision, writing decisions and bytes in one snapshot.
    let db = store::open_inspection(root)?;
    let actor_scope = Some(origin.actor);
    let (inputs, input_digests) = input.validated_inputs_with_digests(&db, actor_scope)?;
    let id = {
        let mut hasher = Sha256::new();
        serde_json::to_writer(&mut hasher, &origin)?;
        format!("local-{}", hex::encode(hasher.finalize()))
    };
    let mut environment = crate::host_command::command_environment();
    scrub_dangerous_loader_env(&mut environment);
    let mut injected_proxy_secrets: Vec<String> = Vec::new();
    let receiver = input.receiving.as_ref().and_then(|_| receiving_launcher());
    if input.receiving.is_none() {
        set_env_var_default(
            &mut environment,
            "PYTHONDONTWRITEBYTECODE",
            OsString::from("1"),
        );
    }
    // Wire workspace-local tool paths and writable install prefixes only for
    // non-receiving `directory: "workspace"` runs. Both `receiving` checks and ordinary
    // `directory: "scratch"` runs stay isolated from mutable shared-workspace tool state.
    if input.receiving.is_none() && effective_directory == Directory::Workspace {
        // Only expose loopback Local LLM / Colab proxy bearer tokens when explicitly enabled
        // by operator runtime config (`allow_local_proxy_env == true`, default `false`).
        // Never inject OPENAI_API_KEY or proxy bearer tokens by default, and never Google OAuth/ADC.
        let runtime_cfg = store::required(&db, "config", "runtime")
            .ok()
            .and_then(|rec| serde_json::from_value::<LocalProxyRuntimeConfig>(rec.body).ok());
        if let Some(cfg) = runtime_cfg.as_ref().filter(|c| c.allow_local_proxy_env) {
            let has_other_route = cfg.auth_route.is_some()
                || cfg.platform_key_file.is_some()
                || cfg.openrouter_key_file.is_some();
            if let Some(local) = cfg
                .local_llm
                .as_ref()
                .filter(|_| !has_other_route && cfg.colab_cli.is_none())
            {
                if let Ok(base) =
                    crate::local_llm::normalize_loopback_endpoint_base(&local.endpoint_base)
                {
                    let resolved_key = match crate::local_llm::resolve_local_api_key(&base) {
                        crate::local_llm::ResolvedLocalApiKey::Managed(k)
                        | crate::local_llm::ResolvedLocalApiKey::EnvOverride(k) => Some(k),
                        crate::local_llm::ResolvedLocalApiKey::UnauthenticatedDefault => {
                            Some(crate::local_llm::DEFAULT_FALLBACK_LOCAL_API_KEY.to_owned())
                        }
                        crate::local_llm::ResolvedLocalApiKey::ManagedKeyUnavailable
                        | crate::local_llm::ResolvedLocalApiKey::InvalidEnvKey => None,
                    };
                    if let Some(key) = resolved_key {
                        injected_proxy_secrets.push(key.clone());
                        set_env_var(
                            &mut environment,
                            "AI_PERSONAS_LOCAL_LLM_URL",
                            OsString::from(&base),
                        );
                        set_env_var(
                            &mut environment,
                            "OPENAI_BASE_URL",
                            OsString::from(&base),
                        );
                        set_env_var(&mut environment, "OPENAI_API_KEY", OsString::from(key));
                        let actor_model = store::head(&db, "persona", origin.actor)
                            .ok()
                            .flatten()
                            .and_then(|p| {
                                p.body["provider"]["model"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|m| !m.is_empty())
                                    .map(ToOwned::to_owned)
                            })
                            .or_else(|| {
                                crate::local_llm::load_live_server_state()
                                    .filter(|s| crate::local_llm::endpoint_matches_managed(s, &base))
                                    .map(|s| s.model_id)
                                    .map(|m| m.trim().to_owned())
                                    .filter(|m| !m.is_empty())
                            });
                        if let Some(model) = actor_model {
                            set_env_var(
                                &mut environment,
                                "AI_PERSONAS_LOCAL_LLM_MODEL",
                                OsString::from(model),
                            );
                        }
                    }
                }
            }
            if let Some(colab) = cfg
                .colab_cli
                .as_ref()
                .filter(|_| !has_other_route && cfg.local_llm.is_none())
            {
                let trimmed = colab.endpoint_base.trim();
                let raw_endpoint = if trimmed.is_empty() {
                    crate::colab_cli::runtime::default_endpoint_base(
                        crate::colab_cli::DEFAULT_COLAB_CLI_PORT,
                    )
                } else {
                    trimmed.to_owned()
                };
                if let Ok(base) = crate::local_llm::normalize_loopback_endpoint_base(&raw_endpoint)
                {
                    let resolved_key =
                        match crate::colab_cli::runtime::resolve_colab_api_key(&base) {
                            crate::colab_cli::runtime::ResolvedColabApiKey::Managed(k)
                            | crate::colab_cli::runtime::ResolvedColabApiKey::EnvOverride(k) => {
                                Some(k)
                            }
                            crate::colab_cli::runtime::ResolvedColabApiKey::UnauthenticatedDefault => {
                                Some(crate::colab_cli::DEFAULT_FALLBACK_COLAB_API_KEY.to_owned())
                            }
                            crate::colab_cli::runtime::ResolvedColabApiKey::ManagedKeyUnavailable
                            | crate::colab_cli::runtime::ResolvedColabApiKey::InvalidEnvKey => None,
                        };
                    if let Some(key) = resolved_key {
                        injected_proxy_secrets.push(key.clone());
                        set_env_var(
                            &mut environment,
                            "AI_PERSONAS_COLAB_URL",
                            OsString::from(&base),
                        );
                        set_env_var(
                            &mut environment,
                            "OPENAI_BASE_URL",
                            OsString::from(&base),
                        );
                        set_env_var(&mut environment, "OPENAI_API_KEY", OsString::from(key));
                        let actor_model = store::head(&db, "persona", origin.actor)
                            .ok()
                            .flatten()
                            .and_then(|p| {
                                p.body["provider"]["model"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|m| !m.is_empty())
                                    .map(ToOwned::to_owned)
                            })
                            .or_else(|| {
                                crate::colab_cli::runtime::load_live_colab_state()
                                    .filter(|s| {
                                        crate::colab_cli::runtime::endpoint_matches_managed(
                                            s, &base,
                                        )
                                    })
                                    .map(|s| s.model_id)
                                    .map(|m| m.trim().to_owned())
                                    .filter(|m| !m.is_empty())
                            });
                        if let Some(model) = actor_model {
                            set_env_var(
                                &mut environment,
                                "AI_PERSONAS_COLAB_MODEL",
                                OsString::from(model),
                            );
                        }
                    }
                }
            }
        }
    }
    let extra_secret_refs: Vec<&str> = injected_proxy_secrets.iter().map(String::as_str).collect();
    let live_secrets = crate::secret_hygiene::collect_live_secrets_for_db(&db, &extra_secret_refs);
    let redacted_persistence = redact_local_run_for_persistence(&input, &live_secrets)?;
    let intent = redacted_persistence.intent;
    let existing = |c: &Connection| -> Result<Option<Value>> {
        let Some(r) = store::head(c, "command_run", &id)? else {
            return Ok(None);
        };
        if r.body["intent"] != intent {
            return Err(failure(
                "This command request ID already names a different invocation",
            ));
        }
        Ok(Some(
            json!({"receipt":r.reference.handle(),"result":r.body}),
        ))
    };
    if let Some(previous) = existing(&db)? {
        return Ok(previous);
    }
    let edition = input.receiving.as_ref().map(|s| crate::neural::issued_files::Edition::open(&db, &s.delivery)).transpose()?;
    let scratch = effective_directory
        .is_scratch()
        .then(|| {
            tempfile::Builder::new()
                .prefix("personas-project-")
                .tempdir()
        })
        .transpose()?;
    let project = scratch
        .as_ref()
        .map_or(shared_directory, tempfile::TempDir::path);
    let canonical_project = crate::platform::canonicalize(project).ok();
    let mut files = BTreeMap::new();
    let mut stdin = tempfile::tempfile()?;
    let stdin_source = if let Some(reference) = &input.stdin {
        let digest = match input_digests.get(reference.as_str()) {
            Some(d) => d.as_str(),
            None => return Err(failure("Missing validated stdin digest")),
        };
        let bytes = load_verified_resource_bytes(&db, actor_scope, reference, digest)?;
        stdin.write_all(&bytes)?;
        stdin.rewind()?;
        json!({"reference":reference,"object":format!("object:{digest}"),"bytes":bytes.len()})
    } else if let Some(text) = &input.stdin_text {
        stdin.write_all(text.as_bytes())?;
        stdin.rewind()?;
        Value::Null
    } else {
        Value::Null
    };
    let stdout = tempfile::tempfile()?;
    let stderr = tempfile::tempfile()?;
    let started = now();
    if input.receiving.is_none() && effective_directory == Directory::Workspace {
        set_env_var_default(
            &mut environment,
            "DEBIAN_FRONTEND",
            OsString::from("noninteractive"),
        );
        set_env_var_default(&mut environment, "PIP_NO_INPUT", OsString::from("1"));
        set_env_var_default(
            &mut environment,
            "PIP_DISABLE_PIP_VERSION_CHECK",
            OsString::from("1"),
        );
        if let Some(workspace_root) = canonical_project.clone() {
            let usable_venv = canonical_workspace_dir(&workspace_root, ".venv")
                .filter(|venv_dir| is_usable_venv(venv_dir));
            let workspace_writable = is_dir_writable(&workspace_root);

            // Prevent workspace directories or relative PATH entries from shadowing
            // trusted system executables (append workspace tool directories after system PATH).
            strip_workspace_and_relative_path_entries(&mut environment, &workspace_root);
            let mut bin_paths = Vec::new();
            let mut seen_bins = BTreeSet::new();
            for &rel in WORKSPACE_BIN_DIRS {
                if matches!(rel, ".venv/bin" | ".venv/Scripts") && usable_venv.is_none() {
                    continue;
                }
                let dir = canonical_workspace_dir(&workspace_root, rel).or_else(|| {
                    if !workspace_writable {
                        return None;
                    }
                    match rel {
                        ".local/bin" => {
                            planned_workspace_subdir(&workspace_root, &[".local", "bin"])
                        }
                        ".local/Scripts" if cfg!(windows) => {
                            planned_workspace_subdir(&workspace_root, &[".local", "Scripts"])
                        }
                        _ => None,
                    }
                });
                if let Some(dir) = dir {
                    if seen_bins.insert(dir.clone()) {
                        bin_paths.push(dir);
                    }
                }
            }
            append_env_paths(&mut environment, "PATH", &bin_paths);

            let host_local_writable = host_dir_writable(&environment, ".local");
            if host_local_writable {
                if let Some(home) = host_home_dir(&environment) {
                    let home_local_bin = home.join(".local/bin");
                    if home_local_bin.is_dir() {
                        append_env_path_if_missing(&mut environment, "PATH", &home_local_bin);
                    }
                }
            }

            // Discover host user site-packages before PYTHONUSERBASE defaults to `<workspace>/.local`
            // so host user-installed Python libraries remain importable in workspace mode.
            if let Some(venv_dir) = usable_venv {
                let includes_system_site_packages = venv_includes_system_site_packages(&venv_dir);
                set_env_var(&mut environment, "VIRTUAL_ENV", venv_dir.into_os_string());
                environment.retain(|(k, _)| !env_key_matches(k, "PYTHONHOME"));
                if includes_system_site_packages {
                    let python_site_dirs = collect_workspace_python_site_dirs(&workspace_root);
                    let host_python_site_dirs = collect_host_python_user_site_dirs(&environment);
                    append_env_paths(&mut environment, "PYTHONPATH", &python_site_dirs);
                    append_env_paths(&mut environment, "PYTHONPATH", &host_python_site_dirs);
                }
            } else {
                let python_site_dirs = collect_workspace_python_site_dirs(&workspace_root);
                let host_python_site_dirs = collect_host_python_user_site_dirs(&environment);
                append_env_paths(&mut environment, "PYTHONPATH", &python_site_dirs);
                append_env_paths(&mut environment, "PYTHONPATH", &host_python_site_dirs);
            }

            // Never inject workspace directories into LD_LIBRARY_PATH or DYLD_LIBRARY_PATH.
            let lib_paths = collect_workspace_lib_dirs(&workspace_root);

            let data_dirs = collect_workspace_data_dirs(&workspace_root);
            if !data_dirs.is_empty() {
                let xdg_unset = environment
                    .iter()
                    .find(|(k, _)| env_key_matches(k, "XDG_DATA_DIRS"))
                    .is_none_or(|(_, v)| v.is_empty());
                if xdg_unset {
                    set_env_var(
                        &mut environment,
                        "XDG_DATA_DIRS",
                        OsString::from("/usr/local/share:/usr/share"),
                    );
                }
                append_env_paths(&mut environment, "XDG_DATA_DIRS", &data_dirs);
            }

            let pkgconfig_dirs = collect_workspace_pkgconfig_dirs(&workspace_root, &lib_paths);
            append_env_paths(&mut environment, "PKG_CONFIG_PATH", &pkgconfig_dirs);

            if workspace_writable {
                set_env_var_default(
                    &mut environment,
                    "PIP_CACHE_DIR",
                    workspace_root.join(".cache/pip").into_os_string(),
                );
                set_env_var_default(
                    &mut environment,
                    "PYTHONUSERBASE",
                    workspace_root.join(".local").into_os_string(),
                );
                set_env_var_default_ci(
                    &mut environment,
                    "NPM_CONFIG_CACHE",
                    workspace_root.join(".cache/npm").into_os_string(),
                );
                set_env_var_default_ci(
                    &mut environment,
                    "NPM_CONFIG_PREFIX",
                    workspace_root.join(".local").into_os_string(),
                );
                set_env_var_default(
                    &mut environment,
                    "CARGO_INSTALL_ROOT",
                    workspace_root.join(".local").into_os_string(),
                );
                if !host_dir_writable(&environment, ".cargo") {
                    set_env_var_default(
                        &mut environment,
                        "CARGO_HOME",
                        workspace_root.join(".cache/cargo").into_os_string(),
                    );
                }
                if let Some(home) = host_home_dir(&environment) {
                    let host_pw = home.join(".cache/ms-playwright");
                    if host_pw.is_dir() {
                        set_env_var_default(
                            &mut environment,
                            "PLAYWRIGHT_BROWSERS_PATH",
                            host_pw.into_os_string(),
                        );
                    }
                }
                set_env_var_default(
                    &mut environment,
                    "XDG_CACHE_HOME",
                    workspace_root.join(".cache").into_os_string(),
                );
                let tmpdir_unset = environment
                    .iter()
                    .find(|(k, _)| env_key_matches(k, "TMPDIR"))
                    .is_none_or(|(_, v)| v.is_empty());
                if tmpdir_unset {
                    if let Some((_, tmp_dir)) =
                        ensure_workspace_subdir(&workspace_root, &[".cache", "tmp"])
                    {
                        set_env_var(&mut environment, "TMPDIR", tmp_dir.into_os_string());
                    }
                }
                #[cfg(target_os = "linux")]
                maybe_wire_workspace_apt_config(&workspace_root, &resolved_program, &mut environment);
            }
        }
    }
    let mut host = json!({"os":std::env::consts::OS,"arch":std::env::consts::ARCH,
        "effective_uid":crate::platform::effective_uid(),"working_directory":project,"directory_mode":effective_directory,
        "inherited_environment_sha256":crate::host_command::environment_sha256(&environment)});
    let launcher = std::env::var_os("AI_PERSONAS_LOCAL_LAUNCHER").map(PathBuf::from);
    if let Some(path) = &launcher {
        host["launcher"] = json!({"path":path.to_string_lossy()});
    }
    if input.receiving.is_some() {
        host["receiving_environment"] = json!(if receiver.is_some() { "receiving_launcher" } else { "local_toolchain" });
        if let Some(path) = &receiver {
            host["receiving_launcher"] = json!({"path":path.to_string_lossy()});
        }
    }
    let mut cancelled = false;
    let staged = (|| -> Result<()> {
        if !project.is_dir() {
            return Err(failure(format!(
                "Working directory is unavailable: {}",
                project.display()
            )));
        }
        if !inputs.is_empty() {
            let project_root = workspace::open_root_dir(project)?;
            for (path, reference) in &inputs {
                if stop() { cancelled = true; return Err(failure("Stopped before staging all inputs")); }
                if let Some(issue) = &edition {
                    let (source, bytes) = issue.read(reference, None)?;
                    let digest = source.sha256;
                    let state = workspace::stage::input(&project_root, path, &digest, &bytes)
                        .map_err(|e| failure(format!("Cannot stage {path:?}: {e}")))?;
                    files.insert(path, json!({"reference":reference,"object":format!("object:{digest}"),"bytes":bytes.len(),"staging":state}));
                } else {
                    let digest = match input_digests.get(reference.as_str()) {
                        Some(d) => d.as_str(),
                        None => return Err(failure("Missing validated input digest")),
                    };
                    let bytes = load_verified_resource_bytes(&db, actor_scope, reference, digest)?;
                    let state = workspace::stage::input(&project_root, path, digest, &bytes)
                        .map_err(|e| failure(format!("Cannot stage {path:?}: {e}")))?;
                    files.insert(path, json!({"reference":reference,"object":format!("object:{digest}"),"bytes":bytes.len(),"staging":state}));
                }
            }
        }
        Ok(())
    })();
    drop(edition);
    drop(db);
    let mut process_started = false;
    let mut timed_out = false;
    let terminal = (|| -> Result<_> {
        staged?;
        let mut command = launch::prepare(
            &resolved_program,
            &resolved_arguments,
            project,
            &environment,
            launcher.as_deref(),
            receiver.as_deref(),
            &mut host,
        )?;
        if stop() {
            cancelled = true;
            return Err(failure("Stopped before launch"));
        }
        let command_cwd = canonical_project.unwrap_or_else(|| project.to_path_buf());
        command
            .env_clear()
            .envs(environment)
            .args(&resolved_arguments)
            .current_dir(&command_cwd)
            .stdin(stdin)
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?);
        crate::platform::configure_process_group(&mut command);
        let mut child = command
            .spawn()
            .map_err(|err| -> crate::neural::Error {
                if err.kind() == ErrorKind::NotFound {
                    if let Some(interp) = host["resolved_executable"]
                        .as_str()
                        .and_then(|p| shebang_interpreter(Path::new(p)))
                    {
                        return failure(format!(
                            "Failed to execute {:?}: shebang interpreter {:?} was not found (or ELF dynamic loader is missing): {err}",
                            resolved_program, interp
                        ));
                    }
                }
                err.into()
            })?;
        process_started = true;
        let child_pid = child.id();
        let effective_timeout = input.timeout_seconds.map(|s| s.min(MAX_LOCAL_TIMEOUT_SECONDS));
        let launched = Instant::now();
        let mut poll_interval = Duration::from_millis(1);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    cleanup_surviving_process_group(child_pid);
                    return Ok(status);
                }
                outcome => {
                    if outcome.is_ok() {
                        cancelled = stop();
                        let elapsed = launched.elapsed();
                        timed_out = !cancelled
                            && effective_timeout.is_some_and(|s| elapsed.as_secs() >= s);
                        if !cancelled && !timed_out {
                            let sleep_for = match effective_timeout {
                                Some(s) => poll_interval
                                    .min(Duration::from_secs(s).saturating_sub(elapsed))
                                    .max(Duration::from_millis(1)),
                                None => poll_interval,
                            };
                            std::thread::sleep(sleep_for);
                            poll_interval = (poll_interval * 2).min(Duration::from_millis(80));
                            continue;
                        }
                    }
                    // The child is unreaped; the process group still belongs to this launch.
                    crate::platform::kill_process_tree(&mut child);
                    let status = child.wait()?;
                    cleanup_surviving_process_group(child_pid);
                    outcome?;
                    return Ok(status);
                }
            }
        }
    })();
    let (exit, signal, error) = match terminal {
        Ok(status) => (
            status.code(),
            crate::platform::exit_signal(&status),
            if timed_out {
                Some(format!(
                    "The selected {} s process deadline elapsed",
                    input
                        .timeout_seconds
                        .map(|s| s.min(MAX_LOCAL_TIMEOUT_SECONDS))
                        .unwrap_or_default()
                ))
            } else {
                cancelled.then(|| "Stopped by workspace control".to_owned())
            },
        ),
        Err(error) => (
            None,
            None,
            Some(crate::secret_hygiene::redact_text(&error.to_string(), &live_secrets).text),
        ),
    };
    let mut stdout = read_stream(stdout)?;
    let mut stderr = read_stream(stderr)?;
    redact_captured_stream(&mut stdout, &live_secrets);
    redact_captured_stream(&mut stderr, &live_secrets);
    let mut outputs = BTreeMap::new();
    let mut file_errors = BTreeMap::new();
    let mut total_output_bytes = 0usize;
    if process_started {
        for name in &input.outputs {
            match workspace::read_file(project, name) {
                Ok((_, data)) => {
                    let next_total = total_output_bytes.saturating_add(data.len());
                    if next_total > MAX_TOTAL_OUTPUT_BYTES {
                        file_errors.insert(
                            name,
                            format!(
                                "Captured command outputs exceeded the {} MiB total cap",
                                MAX_TOTAL_OUTPUT_BYTES / (1024 * 1024)
                            ),
                        );
                    } else {
                        total_output_bytes = next_total;
                        outputs.insert(name, data);
                    }
                }
                Err(e) => {
                    file_errors.insert(
                        name,
                        crate::secret_hygiene::redact_text(&e.to_string(), &live_secrets).text,
                    );
                }
            }
        }
        for name in &input.outputs_optional {
            if outputs.contains_key(name) || file_errors.contains_key(name) {
                continue;
            }
            match workspace::read_file(project, name) {
                Ok((_, data)) => {
                    let next_total = total_output_bytes.saturating_add(data.len());
                    if next_total > MAX_TOTAL_OUTPUT_BYTES {
                        file_errors.insert(
                            name,
                            format!(
                                "Captured command outputs exceeded the {} MiB total cap",
                                MAX_TOTAL_OUTPUT_BYTES / (1024 * 1024)
                            ),
                        );
                    } else {
                        total_output_bytes = next_total;
                        outputs.insert(name, data);
                    }
                }
                Err(e) => {
                    if e.downcast_ref::<std::io::Error>()
                        .is_none_or(|io| io.kind() != ErrorKind::NotFound)
                    {
                        file_errors.insert(
                            name,
                            crate::secret_hygiene::redact_text(&e.to_string(), &live_secrets).text,
                        );
                    }
                }
            }
        }
    }
    let missing: Vec<_> = input
        .outputs
        .iter()
        .filter(|p| !outputs.contains_key(p))
        .collect();
    let hint = build_failure_hint(
        &input,
        &FailureHintContext {
            project,
            shared_directory,
            process_started,
            exit,
            error: error.as_deref(),
            stdout: &stdout.bytes,
            stderr: &stderr.bytes,
            live_secrets: &live_secrets,
        },
    );
    // Perform UTF-8 validation, excerpt building on exact raw offsets, and multi-MB SHA-256
    // hashing outside the SQLite IMMEDIATE write transaction to minimize lock hold time.
    let prepared_stdout = PreparedStream::new(&stdout);
    let prepared_stderr = PreparedStream::new(&stderr);
    let prepared_outputs: Vec<(&String, PreparedBlob<'_>)> = outputs
        .iter()
        .map(|(name, bytes)| (*name, PreparedBlob::from_bytes(bytes)))
        .collect();
    let prepared_stdin_text = if input.stdin.is_none() {
        redacted_persistence
            .stdin_text
            .as_deref()
            .map(|text| PreparedBlob::with_utf8(text.as_bytes(), true))
    } else {
        None
    };
    workspace.transaction(|db| {
        if let Some(previous) = existing(db)? {
            return Ok(previous);
        }
        let mut stored_outputs = BTreeMap::new();
        for (name, blob) in &prepared_outputs {
            stored_outputs.insert(*name, blob.store_value(db)?);
        }
        let stdout_val = prepared_stdout.store_value(db)?;
        let stderr_val = prepared_stderr.store_value(db)?;
        let ok = process_started && exit == Some(0) && error.is_none() && !cancelled;
        let elapsed_ms = u64::try_from(wall_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut body = json!({"format":"local-project-run-v1","engine":"local","origin":"persona","actor":origin.actor,
            "work":origin.work,"invocation":origin.invocation,"operation":origin.operation,"intent":&intent,
            "argv0":&redacted_persistence.argv0,"arguments":&redacted_persistence.arguments,"files_supplied":files,"stdin":stdin_source,"host":host,
            "process_started":process_started,"process_succeeded":ok,"exit_code":exit,"signal":signal,"cancelled":cancelled,"timed_out":timed_out,
            "error":error,"outputs":stored_outputs,"missing_outputs":missing,"file_errors":file_errors,
            "stdout":stdout_val,"stderr":stderr_val,"started":started,"finished":now(),"elapsed_ms":elapsed_ms,
            "outputs_complete":missing.is_empty(),"success":ok && missing.is_empty()});
        if let Some(hint) = &hint {
            body["hint"] = json!(hint);
        }
        if let Some(blob) = &prepared_stdin_text {
            body["stdin_text"] = blob.store_value(db)?;
        }
        if let Some(subject) = &input.receiving {
            body["receiving"] = json!(subject);
        }
        let r = store::write(db, "command_run", &id, 0, &body, origin.invocation)?;
        Ok(json!({"receipt":r.handle(),"result":body}))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_run_return_text(val: Value) -> std::result::Result<BTreeSet<Stream>, serde_json::Error> {
        let run: Run = serde_json::from_value(json!({
            "program": "echo",
            "arguments": ["hi"],
            "return_text": val,
        }))?;
        Ok(run.return_text)
    }

    #[test]
    fn return_text_accepts_arrays_booleans_null_and_stream_strings() {
        let both = BTreeSet::from([Stream::Stdout, Stream::Stderr]);
        let stdout_only = BTreeSet::from([Stream::Stdout]);
        let stderr_only = BTreeSet::from([Stream::Stderr]);
        let empty = BTreeSet::new();

        assert_eq!(parse_run_return_text(json!(["stdout", "stderr"])).unwrap(), both);
        assert_eq!(parse_run_return_text(json!(["stdout"])).unwrap(), stdout_only);
        assert_eq!(parse_run_return_text(json!([])).unwrap(), empty);
        assert_eq!(parse_run_return_text(json!(true)).unwrap(), both);
        assert_eq!(parse_run_return_text(json!(false)).unwrap(), empty);
        assert_eq!(parse_run_return_text(Value::Null).unwrap(), empty);
        assert_eq!(parse_run_return_text(json!("stdout")).unwrap(), stdout_only);
        assert_eq!(parse_run_return_text(json!("stderr")).unwrap(), stderr_only);
        assert_eq!(parse_run_return_text(json!("both")).unwrap(), both);
        assert_eq!(parse_run_return_text(json!("  BOTH  ")).unwrap(), both);
        assert_eq!(parse_run_return_text(json!(["both"])).unwrap(), both);

        // Omitted return_text defaults to empty.
        let omitted: Run = serde_json::from_value(json!({
            "program": "echo",
            "arguments": ["hi"],
        }))
        .unwrap();
        assert_eq!(omitted.return_text, empty);

        // Also works directly on &Value as used in project_streams.
        assert_eq!(deserialize_return_text(&json!(true)).unwrap(), both);
        assert_eq!(deserialize_return_text(&json!("stderr")).unwrap(), stderr_only);
        assert_eq!(deserialize_return_text(&Value::Null).unwrap(), empty);
    }

    #[test]
    fn return_text_rejects_invalid_strings_and_types() {
        assert!(parse_run_return_text(json!("bogus")).is_err());
        assert!(parse_run_return_text(json!(42)).is_err());
        assert!(parse_run_return_text(json!(["bogus"])).is_err());
        assert!(parse_run_return_text(json!([42])).is_err());
        assert!(parse_run_return_text(json!({"stdout": true})).is_err());
        assert!(deserialize_return_text(&json!("bogus")).is_err());
        assert!(deserialize_return_text(&json!(42)).is_err());
    }

    #[test]
    fn single_executable_token_command_with_arguments_normalizes_at_resolution_time() {
        let git: Run = serde_json::from_value(json!({
            "command": "git",
            "arguments": ["status"],
        }))
        .unwrap();
        git.validate_program().unwrap();
        assert_eq!(git.resolved_command(), ("git", vec!["status".to_owned()]));
        // Resolution-time only: serialized intent preserves original fields.
        let intent = serde_json::to_value(&git).unwrap();
        assert_eq!(intent["command"], json!("git"));
        assert_eq!(intent["arguments"], json!(["status"]));
        assert!(intent.get("program").is_none());

        let script: Run = serde_json::from_value(json!({
            "command": "./scripts/verify.sh",
            "arguments": ["--fast"],
        }))
        .unwrap();
        script.validate_program().unwrap();
        assert_eq!(
            script.resolved_command(),
            ("./scripts/verify.sh", vec!["--fast".to_owned()])
        );
    }

    #[test]
    fn non_single_token_command_with_arguments_is_rejected() {
        for (cmd, args) in [
            ("git log | head", vec!["-n", "5"]),
            ("-rf", vec!["foo"]),
            ("..", vec!["foo"]),
            (".", vec!["foo"]),
            (" git", vec!["status"]),
            ("git ", vec!["status"]),
            ("FOO=1", vec!["bar"]),
            ("cmd;ls", vec!["foo"]),
        ] {
            let run: Run = serde_json::from_value(json!({
                "command": cmd,
                "arguments": args,
            }))
            .unwrap();
            let err = run
                .validate_program()
                .expect_err(&format!("expected rejection for command={cmd:?}"))
                .to_string();
            assert!(
                err.contains("program") && err.contains("command"),
                "expected clear program vs command message for {cmd:?}, got: {err}"
            );
        }

        // Both program and command remains rejected.
        let both: Run = serde_json::from_value(json!({
            "program": "git",
            "command": "git",
            "arguments": ["status"],
        }))
        .unwrap();
        assert!(both.validate_program().is_err());
    }

    #[test]
    fn standalone_shell_command_with_empty_arguments_preserves_shell_resolution() {
        let shell_run: Run = serde_json::from_value(json!({
            "command": "git status",
            "arguments": [],
        }))
        .unwrap();
        shell_run.validate_program().unwrap();
        assert_eq!(
            shell_run.resolved_command(),
            ("bash", vec!["-c".to_owned(), "git status".to_owned()])
        );
    }

    #[test]
    fn is_single_executable_token_enforces_strict_allowlist_and_metachar_blocklist() {
        for allowed in [
            "git",
            "rg",
            "python3",
            "./verify_zero_axioms.sh",
            "/usr/bin/env",
            "lake",
        ] {
            assert!(
                is_single_executable_token(allowed),
                "expected {allowed:?} to be accepted"
            );
        }

        for rejected in [
            "",
            "   ",
            " git",
            "git ",
            "git status",
            "git\tstatus",
            "git\nstatus",
            "git\0",
            ".",
            "..",
            "-",
            "-rf",
            "a|b",
            "a&b",
            "a;b",
            "a<b",
            "a>b",
            "$SHELL",
            "`id`",
            "(ls)",
            "{ls}",
            "'git'",
            "\"git\"",
            "*.sh",
            "a?b",
            "[a]",
            "~/bin/tool",
            "FOO=1",
            "a#b",
            "a!b",
        ] {
            assert!(
                !is_single_executable_token(rejected),
                "expected {rejected:?} to be rejected"
            );
        }

        #[cfg(not(windows))]
        assert!(!is_single_executable_token("foo\\bar"));
    }

    #[test]
    fn redacts_arguments_stdin_text_and_non_utf8_streams() {
        let secret = "super-secret-runtime-token-9876543210";
        let mut live = crate::secret_hygiene::LiveSecretSet::new();
        live.insert_runtime_env(secret);

        let run: Run = serde_json::from_value(json!({
            "program": "curl",
            "arguments": ["-H", format!("Authorization: Bearer {secret}"), "https://example.com"],
            "stdin_text": format!("token={secret}\n"),
        }))
        .unwrap();
        let persisted = redact_local_run_for_persistence(&run, &live).unwrap();
        assert!(!persisted.intent.to_string().contains(secret));
        assert!(persisted.arguments.iter().all(|a| !a.contains(secret)));
        assert!(!persisted.stdin_text.as_deref().unwrap_or("").contains(secret));
        assert!(persisted.stdin_text.as_deref().unwrap_or("").contains("[REDACTED:"));

        // Non-UTF-8 bytes surrounding a secret must NOT bypass redaction and must be preserved.
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0xff, 0xfe]);
        raw.extend_from_slice(format!("leaked={secret}").as_bytes());
        raw.extend_from_slice(&[0x80, 0xc3, 0x28]);
        let mut stream = CapturedStream {
            bytes: raw,
            observed_bytes: 0,
            capture_complete: true,
            redacted_secret_count: 0,
        };
        redact_captured_stream(&mut stream, &live);
        assert!(stream.redacted_secret_count >= 1);
        assert_eq!(&stream.bytes[..2], &[0xff, 0xfe]);
        assert_eq!(&stream.bytes[stream.bytes.len() - 3..], &[0x80, 0xc3, 0x28]);
        let lossy = String::from_utf8_lossy(&stream.bytes);
        assert!(!lossy.contains(secret));
        assert!(lossy.contains("[REDACTED:"));
    }

    #[test]
    fn scrubs_loader_injection_env_and_never_prepends_workspace_path() {
        let mut env = vec![
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            (OsString::from("HOME"), OsString::from("/home/tester")),
            (OsString::from("LD_PRELOAD"), OsString::from("/tmp/evil.so")),
            (OsString::from("LD_LIBRARY_PATH"), OsString::from("/tmp/lib")),
            (OsString::from("LD_AUDIT"), OsString::from("/tmp/audit.so")),
            (OsString::from("DYLD_INSERT_LIBRARIES"), OsString::from("/tmp/evil.dylib")),
            (OsString::from("DYLD_LIBRARY_PATH"), OsString::from("/tmp/dylib")),
            (OsString::from("BASH_ENV"), OsString::from("/tmp/pwn.sh")),
            (OsString::from("NODE_OPTIONS"), OsString::from("--require=/tmp/pwn.js")),
            (OsString::from("PYTHONSTARTUP"), OsString::from("/tmp/pwn.py")),
        ];
        scrub_dangerous_loader_env(&mut env);
        let keys: Vec<String> = env
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(keys, vec!["PATH".to_owned(), "HOME".to_owned()]);

        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path();
        let ws_bin = ws.join(".bin");
        std::fs::create_dir_all(&ws_bin).expect("mkdir .bin");
        let poisoned_path = std::env::join_paths([
            PathBuf::from("."),
            ws_bin.clone(),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
        ])
        .unwrap();
        set_env_var(&mut env, "PATH", poisoned_path);
        strip_workspace_and_relative_path_entries(&mut env, ws);
        append_env_paths(&mut env, "PATH", std::slice::from_ref(&ws_bin));
        let path_val = env
            .iter()
            .find(|(k, _)| env_key_matches(k, "PATH"))
            .map(|(_, v)| v.clone())
            .unwrap();
        let parts: Vec<PathBuf> = std::env::split_paths(&path_val).collect();
        assert_eq!(parts[0], PathBuf::from("/usr/bin"));
        assert_eq!(parts.last(), Some(&ws_bin));
        assert!(!parts.contains(&PathBuf::from(".")));
    }

    #[test]
    fn validate_timeout_seconds_enforces_positive_and_max_cap() {
        assert!(validate_timeout_seconds(None).is_ok());
        assert!(validate_timeout_seconds(Some(1)).is_ok());
        assert!(validate_timeout_seconds(Some(MAX_LOCAL_TIMEOUT_SECONDS)).is_ok());
        assert!(validate_timeout_seconds(Some(0)).is_err());
        assert!(validate_timeout_seconds(Some(MAX_LOCAL_TIMEOUT_SECONDS + 1)).is_err());
    }
}
