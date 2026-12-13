//! Run local production tools in a scratch tree or a continuing shared project.
//! The accepted outbox operation owns dispatch. Receipts keep output bytes
//! separate from their later registration, qualification and delivery.
use super::{check_run_paths, Origin};
use crate::neural::{failure, now, store, workspace, Result};
#[allow(dead_code)]
mod receiving;
mod launch;
pub use receiving::Receiving;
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
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};
#[cfg(unix)]
use std::{
    ffi::CString,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
};

const DEFAULT_EXCERPT_BYTES: usize = 2048;
const MAX_INLINE_STREAM_BYTES: usize = 24_576;
const MAX_CAPTURED_STREAM_BYTES: u64 = 32 * 1024 * 1024;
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

/// A small pointer for rediscovery. Do not replay commands, file lists or
/// streams into every decision after a package has been checked.
pub(in crate::neural) fn latest_receiving_checks(
    db: &Connection,
    work: &str,
) -> Result<BTreeMap<String, Value>> {
    let mut statement = db.prepare_cached(
        "SELECT seq,actor,digest FROM (
            SELECT e.seq,e.actor,e.digest,row_number() OVER (
                PARTITION BY json_extract(CAST(o.bytes AS TEXT),'$.delivery') ORDER BY e.seq DESC
            ) AS recency FROM events e JOIN objects o ON o.digest=e.digest
            WHERE e.work=?1 AND e.kind='delivery_check'
        ) WHERE recency=1",
    )?;
    let mut rows = statement.query([work])?;
    let mut checks = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let digest = row.get_ref(2)?.as_str()?;
        let body: Value = store::object(db, digest)?;
        let edition = body["delivery"]
            .as_str()
            .ok_or_else(|| failure("Receiving event has no edition"))?;
        let sequence: i64 = row.get(0)?;
        let actor: String = row.get(1)?;
        let mut view = json!({
            "event":format!("experience:event-{sequence}@1"), "actor":actor,
            "receipt":body["receipt"], "dispatch":body["dispatch"],
            "process_started":body["process_started"], "exit_code":body["exit_code"], "run_succeeded":body["success"]
        });
        if let Some(route) = body.get("receiving_environment") {
            view["receiving_environment"] = route.clone();
        }
        checks.insert(edition.to_owned(), view);
    }
    Ok(checks)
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

fn prepend_env_paths(
    environment: &mut Vec<(OsString, OsString)>,
    key: &str,
    prefix: &[PathBuf],
) {
    if prefix.is_empty() {
        return;
    }
    let existing = environment
        .iter()
        .find(|(k, _)| env_key_matches(k, key))
        .map(|(_, v)| v.clone());
    let tail: Vec<PathBuf> = existing
        .as_deref()
        .filter(|current| !current.is_empty())
        .map(|current| {
            std::env::split_paths(current)
                .filter(|path| !prefix.contains(path))
                .collect()
        })
        .unwrap_or_default();
    if let Ok(new_value) = std::env::join_paths(prefix.iter().cloned().chain(tail)) {
        set_env_var(environment, key, new_value);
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

fn decimal_len_u64(n: u64) -> usize {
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
    let head_display = collapse_cr_overwrites(&text[..head_end]);
    let tail_display = collapse_cr_overwrites(&text[tail_start..]);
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
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Run {
    /// Single executable name on PATH (e.g. "bash", "python3", "ffmpeg") or executable file path — NEVER a full command line with spaces/flags/pipes. Put flags/paths in `arguments` (or use program:"bash", arguments:["-c", "..."]).
    pub program: String,
    /// IMPORTANT: defaults to "scratch" (isolated temp dir WITHOUT shared workspace files, .venv, or .local packages). Pass "workspace" for shared project work, file access, and installing/using workspace tools or Python packages.
    #[serde(default, skip_serializing_if = "Directory::is_scratch")]
    pub directory: Directory,
    /// Receiving check in fresh scratch with exact issued files only; do not combine with files, stdin, stdin_text, or directory:workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receiving: Option<Receiving>,
    /// Literal CLI arguments (flags, subcommands, file paths, or ["-c", "..."] for bash/sh). Do NOT put CLI args/paths in `program` or `stdin_text`.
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
    /// Streams to include inline as UTF-8 text (capped at 24 KiB head+tail; full stream is always retained as an object).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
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
    let quoted = |text: &str| serde_json::to_string(text).unwrap_or_else(|_| format!("{text:?}"));
    let trimmed = program.trim();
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
        let args: Vec<&str> = words.chain(arguments.iter().map(String::as_str)).collect();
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
    let fold_note = if arguments.is_empty() || split_example.is_some() {
        ""
    } else {
        " (fold your existing arguments into that command string)"
    };
    match split_example {
        Some(example) => format!(
            r#"program must be a single executable name (like "bash" or "python3") or an executable file path, not a full command line (got {got}). Put flags/paths in "arguments", e.g. {example}, or run it as a shell command with {shell_example}."#
        ),
        None => format!(
            r#"program must be a single executable name (like "bash" or "python3") or an executable file path, not a full command line (got {got}). Run it as a shell command with {shell_example}{fold_note}, or put the executable in "program" and each flag/path in "arguments"."#
        ),
    }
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

fn build_failure_hint(
    input: &Run,
    project: &Path,
    shared_directory: &Path,
    process_started: bool,
    exit: Option<i32>,
    error: Option<&str>,
    stdout: &[u8],
    stderr: &[u8],
) -> Option<String> {
    let failed_exit = process_started && exit.is_some_and(|code| code != 0);
    let is_plain_scratch = input.directory == Directory::Scratch && input.receiving.is_none();
    let check_stdin_args = failed_exit && input.arguments.is_empty() && input.stdin_text.is_some();
    if !failed_exit {
        if is_plain_scratch
            && !process_started
            && error.is_some_and(|msg| msg.contains("was not found"))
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
    let sample_cap = stderr.len().min(16 * 1024 + 1) + stdout.len().min(16 * 1024 + 1) + 2;
    let mut combined = String::with_capacity(sample_cap);
    push_diagnostic_sample(&mut combined, stderr);
    combined.push('\n');
    push_diagnostic_sample(&mut combined, stdout);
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

    if failed_exit && input.arguments.is_empty() {
        if let Some(raw_stdin) = input.stdin_text.as_deref() {
            let trimmed = raw_stdin.trim();
            if !trimmed.is_empty() && !trimmed.contains('\n') && !trimmed.contains('\r') {
                let matches_file = !trimmed.contains('\0')
                    && (project.join(trimmed).is_file()
                        || shared_directory.join(trimmed).is_file());
                let is_short_line = trimmed.len() <= 200;
                if is_short_line || matches_file {
                    let has_usage_error = combined_lower.contains("usage:")
                        || combined_lower.contains("required:")
                        || combined_lower.contains("arguments are required")
                        || combined_lower.contains("missing operand")
                        || combined_lower.contains("missing file operand");
                    let has_name_error = combined.contains("NameError")
                        && (matches_file || !trimmed.contains(['(', ')', '=', ';', '{', '}']));
                    if has_usage_error || has_name_error {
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

    (!hints.is_empty()).then(|| hints.join(" "))
}

impl Run {
    pub(in crate::neural) fn validate_program(&self) -> Result<()> {
        if self.program.trim().is_empty() || self.program.contains('\0') {
            return Err(failure("Name the local executable to run"));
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
            if self.directory != Directory::Scratch
                || !self.files.is_empty()
                || self.stdin.is_some()
                || self.stdin_text.is_some()
            {
                let mut conflicts = Vec::new();
                if self.directory != Directory::Scratch { conflicts.push("directory:workspace"); }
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
    ) -> Result<(BTreeMap<String, String>, BTreeMap<String, String>)> {
        self.validate_program()?;
        if self.timeout_seconds == Some(0) {
            return Err(failure(
                "Choose a positive timeout_seconds or omit the deadline",
            ));
        }
        if self.stdin.is_some() && self.stdin_text.is_some() {
            return Err(failure("Specify either stdin or stdin_text, not both"));
        }
        let files = self.project_inputs(db)?;
        let mut all_outputs =
            Vec::with_capacity(self.outputs.len() + self.outputs_optional.len());
        all_outputs.extend_from_slice(&self.outputs);
        all_outputs.extend_from_slice(&self.outputs_optional);
        check_run_paths(&self.arguments, &files, &all_outputs)?;
        let mut digests = BTreeMap::new();
        for reference in files.values().chain(&self.stdin) {
            if !digests.contains_key(reference.as_str()) {
                let digest = resolve_byte_digest(db, reference)?;
                digests.insert(reference.clone(), digest);
            }
        }
        Ok((files, digests))
    }

    pub(crate) fn validated_inputs(&self, db: &Connection) -> Result<BTreeMap<String, String>> {
        Ok(self.validated_inputs_with_digests(db)?.0)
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

fn load_verified_resource_bytes(db: &Connection, digest: &str) -> Result<Arc<[u8]>> {
    let bytes = store::bytes_arc(db, digest)?;
    if crate::neural::provider_evidence::historical_view(db, digest, &bytes)?.is_some() {
        return Err(failure(
            "Use asset.read to inspect the public metadata of this historical provider receipt",
        ));
    }
    Ok(bytes)
}

fn read_stream(mut file: File) -> Result<Vec<u8>> {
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
        return Ok(bytes);
    }
    // Bound captured output to prevent OOM on runaway stdout/stderr while
    // retaining both head and tail slices and an explicit omission marker
    // inside a single pre-allocated buffer (avoiding separate multi-MB head/tail buffers).
    let max = MAX_CAPTURED_STREAM_BYTES as usize;
    let head_len = max / 4;
    let mut bytes = Vec::with_capacity(max + 64);
    std::io::Read::by_ref(&mut file)
        .take(head_len as u64)
        .read_to_end(&mut bytes)?;
    // Trim up to 3 trailing bytes if they form an incomplete UTF-8 sequence.
    let mut trim = 0usize;
    while trim < 3 && !bytes.is_empty() {
        let check_start = bytes.len().saturating_sub(4);
        if std::str::from_utf8(&bytes[check_start..]).is_ok() {
            break;
        }
        bytes.pop();
        trim += 1;
    }
    let head_actual_len = bytes.len();
    const STREAM_MARKER_FIXED_LEN: usize =
        "\n... [stream output exceeded  MiB capture limit; omitted  of  total bytes] ...\n".len();
    let max_marker_len = STREAM_MARKER_FIXED_LEN
        + decimal_len_u64(MAX_CAPTURED_STREAM_BYTES / (1024 * 1024))
        + 2 * decimal_len_u64(end);
    let tail_budget = max
        .saturating_sub(head_actual_len)
        .saturating_sub(max_marker_len);
    let tail_start = end.saturating_sub(tail_budget as u64);
    file.seek(SeekFrom::Start(tail_start))?;
    // Probe up to 3 leading bytes of tail to skip UTF-8 continuation bytes
    // before streaming the marker and remaining tail directly into `bytes`.
    let probe_limit = tail_budget.min(3);
    let mut prefix = [0u8; 3];
    let mut probe_n = 0usize;
    while probe_n < probe_limit {
        match file.read(&mut prefix[probe_n..probe_limit]) {
            Ok(0) => break,
            Ok(n) => probe_n += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let mut skip = 0usize;
    while skip < probe_n && (prefix[skip] & 0xC0) == 0x80 {
        skip += 1;
    }
    let actual_omitted = tail_start
        .saturating_add(skip as u64)
        .saturating_sub(head_actual_len as u64);
    write!(
        bytes,
        "\n... [stream output exceeded {} MiB capture limit; omitted {} of {} total bytes] ...\n",
        MAX_CAPTURED_STREAM_BYTES / (1024 * 1024),
        actual_omitted,
        end
    )?;
    bytes.extend_from_slice(&prefix[skip..probe_n]);
    let remaining_tail = (tail_budget - probe_n) as u64;
    if remaining_tail > 0 {
        file.take(remaining_tail).read_to_end(&mut bytes)?;
    }
    Ok(bytes)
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

struct PreparedStream<'a> {
    blob: PreparedBlob<'a>,
    excerpt: Option<(String, bool)>,
}

impl<'a> PreparedStream<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        match std::str::from_utf8(bytes) {
            Ok(text) => {
                let display = collapse_cr_overwrites(text);
                let excerpt = match truncate_head_tail(&display, DEFAULT_EXCERPT_BYTES) {
                    Some(truncated) => (truncated.text, false),
                    None => (display.into_owned(), true),
                };
                Self {
                    blob: PreparedBlob::with_utf8(bytes, true),
                    excerpt: Some(excerpt),
                }
            }
            Err(_) => Self {
                blob: PreparedBlob::with_utf8(bytes, false),
                excerpt: None,
            },
        }
    }

    fn store_value(self, db: &Connection) -> Result<Value> {
        let mut v = self.blob.store_value(db)?;
        if let Some((excerpt, complete)) = self.excerpt {
            v["excerpt"] = Value::String(excerpt);
            v["excerpt_complete"] = Value::Bool(complete);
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
    let selected: BTreeSet<Stream> = run["intent"]
        .get("return_text")
        .map(BTreeSet::<Stream>::deserialize)
        .transpose()?
        .unwrap_or_default();
    for mode in selected {
        let name = match mode {
            Stream::Stdout => "stdout",
            Stream::Stderr => "stderr",
        };
        let observed = &mut run[name];
        let object_ref = observed["object"]
            .as_str()
            .ok_or_else(|| failure("Missing local stream reference"))?
            .to_owned();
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
        match std::str::from_utf8(&bytes) {
            Ok(text) => match truncate_head_tail(text, MAX_INLINE_STREAM_BYTES) {
                Some(truncated) => {
                    *observed = json!({
                        "object": object_ref,
                        "bytes": length,
                        "head_range": [0, truncated.head_end],
                        "tail_range": [truncated.tail_start, length],
                        "text": truncated.text,
                        "truncated": true,
                        "omitted_bytes": truncated.omitted_bytes,
                        "note": format!("Complete stream retained at {object_ref}; use asset.read with {{start, end}} for omitted ranges."),
                    });
                }
                None => {
                    *observed = json!({
                        "object": object_ref,
                        "reference": object_ref,
                        "bytes": length,
                        "range": [0, length],
                        "text": text,
                    });
                }
            },
            Err(_) => {
                observed["text_unavailable"] = json!("Stream is not UTF-8; exact bytes retained")
            }
        }
    }
    // In the shared tree the actor needs the actual command alongside the
    // result (e.g. which relative path produced a diagnostic). Keep one copy.
    if let Some(obj) = run.as_object_mut() {
        obj.remove("intent");
        if obj["host"]["directory_mode"] != "workspace" {
            obj.remove("arguments");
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

/// Only called by the runner after pending → dispatched. In particular there
/// is no command retry on an error, cancellation or interrupted process.
pub(crate) fn run(
    root: &Path,
    shared_directory: &Path,
    origin: Origin<'_>,
    input: Run,
    mut stop: impl FnMut() -> bool,
) -> Result<Value> {
    let mut workspace = store::Store::open(root)?;
    // At dispatch even a same-decision issue is committed. Resolve names and
    // verify the issuing decision, writing decisions and bytes in one snapshot.
    let db = store::open_inspection(root)?;
    let (inputs, input_digests) = input.validated_inputs_with_digests(&db)?;
    let edition = input.receiving.as_ref().map(|s| crate::neural::issued_files::Edition::open(&db, &s.delivery)).transpose()?;
    let scratch = input
        .directory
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
        let bytes = load_verified_resource_bytes(&db, digest)?;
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
    let mut environment = crate::host_command::command_environment();
    let receiver = input.receiving.as_ref().and_then(|_| receiving_launcher());
    if input.receiving.is_none() {
        set_env_var_default(
            &mut environment,
            "PYTHONDONTWRITEBYTECODE",
            OsString::from("1"),
        );
    }
    // Wire workspace-local tool paths, libraries, and writable install prefixes only for
    // non-receiving `directory: "workspace"` runs. Both `receiving` checks and ordinary
    // `directory: "scratch"` runs stay isolated from mutable shared-workspace tool state.
    if input.receiving.is_none() && input.directory == Directory::Workspace {
        // Expose local loopback LLM / Colab proxy API environment variables when the workspace
        // uses Local LLM or Google Colab CLI and the loopback endpoint and proxy key resolve
        // cleanly. Only local loopback proxy tokens are ever injected — never Google OAuth/ADC.
        let runtime_cfg = store::required(&db, "config", "runtime")
            .ok()
            .and_then(|rec| serde_json::from_value::<crate::neural::runner::Config>(rec.body).ok());
        if let Some(cfg) = runtime_cfg.as_ref() {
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
            prepend_env_paths(&mut environment, "PATH", &bin_paths);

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
                prepend_env_paths(&mut environment, "PYTHONPATH", &python_site_dirs);
                append_env_paths(&mut environment, "PYTHONPATH", &host_python_site_dirs);
            }

            let lib_paths = collect_workspace_lib_dirs(&workspace_root);
            prepend_env_paths(&mut environment, "LD_LIBRARY_PATH", &lib_paths);
            #[cfg(target_os = "macos")]
            prepend_env_paths(&mut environment, "DYLD_LIBRARY_PATH", &lib_paths);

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
                prepend_env_paths(&mut environment, "XDG_DATA_DIRS", &data_dirs);
            }

            let pkgconfig_dirs = collect_workspace_pkgconfig_dirs(&workspace_root, &lib_paths);
            prepend_env_paths(&mut environment, "PKG_CONFIG_PATH", &pkgconfig_dirs);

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
                maybe_wire_workspace_apt_config(&workspace_root, &input.program, &mut environment);
            }
        }
    }
    let mut host = json!({"os":std::env::consts::OS,"arch":std::env::consts::ARCH,
        "effective_uid":crate::platform::effective_uid(),"working_directory":project,"directory_mode":input.directory,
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
                    let bytes = load_verified_resource_bytes(&db, digest)?;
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
            &input.program,
            &input.arguments,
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
            .args(&input.arguments)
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
                            input.program, interp
                        ));
                    }
                }
                err.into()
            })?;
        process_started = true;
        let launched = Instant::now();
        let mut poll_interval = Duration::from_millis(1);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status),
                outcome => {
                    if outcome.is_ok() {
                        cancelled = stop();
                        let elapsed = launched.elapsed();
                        timed_out = !cancelled
                            && input
                                .timeout_seconds
                                .is_some_and(|s| elapsed.as_secs() >= s);
                        if !cancelled && !timed_out {
                            let sleep_for = match input.timeout_seconds {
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
                    input.timeout_seconds.unwrap_or_default()
                ))
            } else {
                cancelled.then(|| "Stopped by workspace control".to_owned())
            },
        ),
        Err(error) => (None, None, Some(error.to_string())),
    };
    let stdout = read_stream(stdout)?;
    let stderr = read_stream(stderr)?;
    let mut outputs = BTreeMap::new();
    let mut file_errors = BTreeMap::new();
    if process_started {
        for name in &input.outputs {
            match workspace::read_file(project, name) {
                Ok((_, data)) => {
                    outputs.insert(name, data);
                }
                Err(e) => {
                    file_errors.insert(name, e.to_string());
                }
            }
        }
        for name in &input.outputs_optional {
            if outputs.contains_key(name) || file_errors.contains_key(name) {
                continue;
            }
            match workspace::read_file(project, name) {
                Ok((_, data)) => {
                    outputs.insert(name, data);
                }
                Err(e) => {
                    if e.downcast_ref::<std::io::Error>()
                        .is_none_or(|io| io.kind() != ErrorKind::NotFound)
                    {
                        file_errors.insert(name, e.to_string());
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
        project,
        shared_directory,
        process_started,
        exit,
        error.as_deref(),
        &stdout,
        &stderr,
    );
    // Perform UTF-8 validation, CR-collapsed excerpt building, and multi-MB SHA-256
    // hashing outside the SQLite IMMEDIATE write transaction to minimize lock hold time.
    let prepared_stdout = PreparedStream::new(&stdout);
    let prepared_stderr = PreparedStream::new(&stderr);
    let prepared_outputs: Vec<(&String, PreparedBlob<'_>)> = outputs
        .iter()
        .map(|(name, bytes)| (*name, PreparedBlob::from_bytes(bytes)))
        .collect();
    let prepared_stdin_text = if input.stdin.is_none() {
        input
            .stdin_text
            .as_deref()
            .map(|text| PreparedBlob::with_utf8(text.as_bytes(), true))
    } else {
        None
    };
    let id = {
        let mut hasher = Sha256::new();
        serde_json::to_writer(&mut hasher, &origin)?;
        format!("local-{}", hex::encode(hasher.finalize()))
    };
    workspace.transaction(|db| {
        let mut stored_outputs = BTreeMap::new();
        for (name, blob) in &prepared_outputs {
            stored_outputs.insert(*name, blob.store_value(db)?);
        }
        let stdout_val = prepared_stdout.store_value(db)?;
        let stderr_val = prepared_stderr.store_value(db)?;
        let ok = process_started && exit == Some(0) && error.is_none() && !cancelled;
        let mut body = json!({"format":"local-project-run-v1","engine":"local","origin":"persona","actor":origin.actor,
            "work":origin.work,"invocation":origin.invocation,"operation":origin.operation,"intent":input,
            "argv0":input.program,"arguments":input.arguments,"files_supplied":files,"stdin":stdin_source,"host":host,
            "process_started":process_started,"process_succeeded":ok,"exit_code":exit,"signal":signal,"cancelled":cancelled,"timed_out":timed_out,
            "error":error,"outputs":stored_outputs,"missing_outputs":missing,"file_errors":file_errors,
            "stdout":stdout_val,"stderr":stderr_val,"started":started,"finished":now(),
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
