//! Files selected from the workspace and the runtime's portable computation interface.
pub(crate) mod open;
pub mod bundle;
pub(crate) mod stage;
use super::{failure, store, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
};
#[cfg(unix)]
use std::{
    ffi::{CStr, CString},
    fs::Permissions,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::PermissionsExt,
        },
    },
};

#[cfg(unix)]
pub(crate) type WorkspaceEntry = File;

#[cfg(not(unix))]
pub(crate) enum WorkspaceEntry {
    Dir(PathBuf),
    File(File),
}

#[cfg(not(unix))]
impl WorkspaceEntry {
    pub(crate) fn metadata(&self) -> io::Result<std::fs::Metadata> {
        match self {
            Self::Dir(path) => std::fs::symlink_metadata(path),
            Self::File(file) => file.metadata(),
        }
    }

    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Dir(path) => Ok(Self::Dir(path.clone())),
            Self::File(file) => Ok(Self::File(file.try_clone()?)),
        }
    }

    pub(crate) fn sync_all(&self) -> io::Result<()> {
        match self {
            Self::Dir(_) => Ok(()),
            Self::File(file) => file.sync_all(),
        }
    }

    fn dir_path(&self) -> Result<&Path> {
        match self {
            Self::Dir(path) => Ok(path.as_path()),
            Self::File(_) => Err(failure("Expected a workspace directory")),
        }
    }
}

#[cfg(not(unix))]
impl Read for WorkspaceEntry {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::File(file) => file.read(buf),
            Self::Dir(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot read bytes from a directory",
            )),
        }
    }
}

pub(crate) const MAX_WALK_DEPTH: usize = 64;
const MAX_LIST_ENTRIES: usize = 10_000;
const MAX_DIRECT_READ_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_FIND_EXCERPT_BYTES: usize = 240;
pub(crate) const MAX_FIND_MATCHES: usize = 100;
const MAX_FIND_ENTRIES: usize = 10_000;
const MAX_FIND_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RECORDED_WALK_ERRORS: usize = 32;

fn push_walk_error(errors: &mut Vec<String>, total: &mut usize, message: String) {
    *total = total.saturating_add(1);
    if errors.len() < MAX_RECORDED_WALK_ERRORS {
        errors.push(message);
    }
}

/// Inspect the regular-file byte length of a workspace path via anchored descriptors
/// without reading file contents into RAM.
pub(super) fn stat_regular_file(directory: &Path, name: &str) -> Result<u64> {
    let (_, file) = open_entry(directory, name)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(failure(
            "The selected workspace entry is not a regular file",
        ));
    }
    Ok(meta.len())
}

/// Walk from the open workspace directory and read at most `max_bytes` into RAM.
/// A rename or symlink substitution cannot redirect a later path component to an
/// unrelated host file.
pub(super) fn read_file_capped(
    directory: &Path,
    name: &str,
    max_bytes: u64,
) -> Result<(PathBuf, Vec<u8>)> {
    let (path, file) = open_entry(directory, name)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(failure(
            "The selected workspace entry is not a regular file",
        ));
    }
    if meta.len() > max_bytes {
        if max_bytes == MAX_DIRECT_READ_BYTES {
            return Err(failure(format!(
                "Workspace file {name:?} is {} bytes, exceeding the {} MiB direct-read cap ({} bytes); inspect it in bounded ranges or via command.local",
                meta.len(),
                MAX_DIRECT_READ_BYTES / (1024 * 1024),
                MAX_DIRECT_READ_BYTES
            )));
        }
        return Err(failure(format!(
            "Workspace file {name:?} is {} bytes, exceeding the {max_bytes} B read cap",
            meta.len()
        )));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        if max_bytes == MAX_DIRECT_READ_BYTES {
            return Err(failure(format!(
                "Workspace file {name:?} exceeded the {} MiB direct-read cap ({} bytes) while reading; inspect it in bounded ranges or via command.local",
                MAX_DIRECT_READ_BYTES / (1024 * 1024),
                MAX_DIRECT_READ_BYTES
            )));
        }
        return Err(failure(format!(
            "Workspace file {name:?} exceeded the {max_bytes} B read cap while reading"
        )));
    }
    Ok((path, bytes))
}

/// Walk from the open workspace directory. A rename or symlink substitution
/// cannot redirect a later path component to an unrelated host file.
pub(super) fn read_file(directory: &Path, name: &str) -> Result<(PathBuf, Vec<u8>)> {
    read_file_capped(directory, name, MAX_DIRECT_READ_BYTES)
}

fn hash_open_file_streaming(file: &mut WorkspaceEntry) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Stream SHA-256 and byte length of a regular workspace file through anchored descriptors
/// without reading the entire file into RAM.
pub(super) fn hash_file_streaming(directory: &Path, name: &str) -> Result<(String, u64)> {
    let (_, mut file) = open_entry(directory, name)?;
    if !file.metadata()?.is_file() {
        return Err(failure(
            "The selected workspace entry is not a regular file",
        ));
    }
    hash_open_file_streaming(&mut file)
}

fn open_entry(directory: &Path, name: &str) -> Result<(PathBuf, WorkspaceEntry)> {
    let path = Path::new(name);
    let relative = if path.is_absolute() {
        path.strip_prefix(directory)?
    } else {
        path
    };
    let root = open_root_dir(directory)?;
    Ok((directory.join(relative), open_relative(&root, relative)?))
}

#[cfg(unix)]
fn open_relative(root: &WorkspaceEntry, relative: &Path) -> Result<WorkspaceEntry> {
    let mut parent = root.try_clone()?;
    let mut components = relative.components().peekable();
    while let Some(part) = components.next() {
        let name = match part {
            Component::Normal(name) => CString::new(name.as_bytes())?,
            Component::CurDir => continue,
            _ => return Err(failure("Select a regular file inside the workspace")),
        };
        let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        if components.peek().is_some() {
            flags |= libc::O_DIRECTORY;
        }
        // openat uses the live parent descriptor. The new File takes sole ownership.
        let next = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
        if next < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        parent = unsafe { File::from_raw_fd(next) };
    }
    Ok(parent)
}

#[cfg(not(unix))]
fn open_relative(root: &WorkspaceEntry, relative: &Path) -> Result<WorkspaceEntry> {
    let mut current = root.dir_path()?.to_path_buf();
    let mut components = relative.components().peekable();
    let mut stepped = false;
    while let Some(part) = components.next() {
        let name = match part {
            Component::Normal(name) => name,
            Component::CurDir => continue,
            _ => return Err(failure("Select a regular file inside the workspace")),
        };
        stepped = true;
        current.push(name);
        let meta = std::fs::symlink_metadata(&current)?;
        if crate::platform::is_reparse_or_symlink(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "symlinks and reparse points are not followed in workspace",
            )
            .into());
        }
        if components.peek().is_some() && !meta.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a directory").into());
        }
    }
    if !stepped {
        return Ok(WorkspaceEntry::Dir(current));
    }
    let meta = std::fs::symlink_metadata(&current)?;
    if crate::platform::is_reparse_or_symlink(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "symlinks and reparse points are not followed in workspace",
        )
        .into());
    }
    if meta.is_dir() {
        Ok(WorkspaceEntry::Dir(current))
    } else {
        Ok(WorkspaceEntry::File(File::open(&current)?))
    }
}

pub(crate) fn mkdir_child(parent: &WorkspaceEntry, part: &OsStr) -> io::Result<()> {
    #[cfg(unix)]
    {
        let c = CString::new(part.as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        if unsafe { libc::mkdirat(parent.as_raw_fd(), c.as_ptr(), 0o755) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        match parent {
            WorkspaceEntry::Dir(dir) => std::fs::create_dir(dir.join(part)),
            WorkspaceEntry::File(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "parent is not a directory",
            )),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

impl EntryKind {
    pub(super) fn is_dir(self) -> bool {
        self == Self::Dir
    }

    pub(super) fn is_file(self) -> bool {
        self == Self::File
    }

    pub(super) fn is_symlink(self) -> bool {
        self == Self::Symlink
    }
}

pub(super) struct DirEntry {
    pub(super) name: OsString,
    pub(super) kind: EntryKind,
}

#[cfg(unix)]
unsafe fn clear_errno() {
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    {
        *libc::__error() = 0;
    }
    #[cfg(any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "emscripten",
        target_os = "hurd",
    ))]
    {
        *libc::__errno_location() = 0;
    }
    #[cfg(any(target_os = "android", target_os = "netbsd", target_os = "openbsd"))]
    {
        *libc::__errno() = 0;
    }
}

#[cfg(unix)]
fn fstatat_nofollow(parent: &WorkspaceEntry, name: &CStr) -> io::Result<Option<libc::stat>> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    let rc = unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(err);
    }
    Ok(Some(unsafe { st.assume_init() }))
}

// Enumerate directly through the open directory descriptor via fdopendir(dup(fd))
// so macOS never attempts read_dir("/dev/fd/<n>") (which fails with ENOTDIR).
#[cfg(unix)]
pub(super) fn directory_entries(opened: &WorkspaceEntry) -> io::Result<Vec<DirEntry>> {
    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }
    }

    let dup_fd = unsafe { libc::fcntl(opened.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let dir = unsafe { libc::fdopendir(dup_fd) };
    if dir.is_null() {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(dup_fd);
        }
        return Err(err);
    }
    let guard = DirGuard(dir);
    unsafe {
        libc::rewinddir(guard.0);
    }
    let mut entries = Vec::new();
    loop {
        unsafe {
            clear_errno();
        }
        let entry = unsafe { libc::readdir(guard.0) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                return Err(err);
            }
            break;
        }
        let c_name = unsafe {
            let name_ptr = std::ptr::addr_of!((*entry).d_name).cast::<libc::c_char>();
            CStr::from_ptr(name_ptr)
        };
        let name_bytes = c_name.to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        let d_type = unsafe { (*entry).d_type };
        let kind = match d_type {
            libc::DT_REG => EntryKind::File,
            libc::DT_DIR => EntryKind::Dir,
            libc::DT_LNK => EntryKind::Symlink,
            libc::DT_UNKNOWN => match fstatat_nofollow(opened, c_name)? {
                Some(st) => match st.st_mode & libc::S_IFMT {
                    libc::S_IFREG => EntryKind::File,
                    libc::S_IFDIR => EntryKind::Dir,
                    libc::S_IFLNK => EntryKind::Symlink,
                    _ => EntryKind::Other,
                },
                None => continue,
            },
            _ => EntryKind::Other,
        };
        entries.push(DirEntry {
            name: OsString::from_vec(name_bytes.to_vec()),
            kind,
        });
    }
    Ok(entries)
}

#[cfg(unix)]
fn entry_file_len(parent: &WorkspaceEntry, name: &OsStr) -> io::Result<Option<u64>> {
    let c_name = CString::new(name.as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    Ok(fstatat_nofollow(parent, &c_name)?.map(|st| u64::try_from(st.st_size).unwrap_or(0)))
}

#[cfg(not(unix))]
pub(super) fn directory_entries(opened: &WorkspaceEntry) -> io::Result<Vec<DirEntry>> {
    let path = match opened {
        WorkspaceEntry::Dir(path) => path,
        WorkspaceEntry::File(_) => {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "not a directory",
            ));
        }
    };
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let kind = if file_type.is_symlink() {
            EntryKind::Symlink
        } else if file_type.is_dir() {
            EntryKind::Dir
        } else if file_type.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        entries.push(DirEntry {
            name: entry.file_name(),
            kind,
        });
    }
    Ok(entries)
}

#[cfg(not(unix))]
fn entry_file_len(parent: &WorkspaceEntry, name: &OsStr) -> io::Result<Option<u64>> {
    let path = match parent {
        WorkspaceEntry::Dir(dir) => dir.join(name),
        WorkspaceEntry::File(_) => {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "not a directory",
            ));
        }
    };
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => Ok(Some(meta.len())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
pub(super) struct StagedFile {
    parent: File,
    tmp_name: CString,
    armed: bool,
}

#[cfg(unix)]
impl StagedFile {
    pub(super) fn create(
        parent: &WorkspaceEntry,
        bytes: &[u8],
        mode: Option<u32>,
    ) -> io::Result<Self> {
        for _ in 0..64 {
            let mut rand_bytes = [0u8; 12];
            getrandom::fill(&mut rand_bytes)
                .map_err(|e| io::Error::other(format!("randomness unavailable: {e}")))?;
            let tmp_name = CString::new(format!(".personas-tmp-{}", hex::encode(rand_bytes)))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    tmp_name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(err);
            }
            let mut file = unsafe { File::from_raw_fd(fd) };
            let parent_clone = match parent.try_clone() {
                Ok(p) => p,
                Err(err) => {
                    unsafe {
                        libc::unlinkat(parent.as_raw_fd(), tmp_name.as_ptr(), 0);
                    }
                    return Err(err);
                }
            };
            let staged = Self {
                parent: parent_clone,
                tmp_name,
                armed: true,
            };
            if let Some(m) = mode {
                file.set_permissions(Permissions::from_mode(m))?;
            }
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            return Ok(staged);
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate unique temporary file in directory",
        ))
    }

    pub(super) fn commit(mut self, leaf: &OsStr, overwrite: bool) -> io::Result<()> {
        let leaf_c = CString::new(leaf.as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        if overwrite {
            if unsafe {
                libc::renameat(
                    self.parent.as_raw_fd(),
                    self.tmp_name.as_ptr(),
                    self.parent.as_raw_fd(),
                    leaf_c.as_ptr(),
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            self.armed = false;
            Ok(())
        } else {
            if unsafe {
                libc::linkat(
                    self.parent.as_raw_fd(),
                    self.tmp_name.as_ptr(),
                    self.parent.as_raw_fd(),
                    leaf_c.as_ptr(),
                    0,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            self.armed = false;
            if unsafe { libc::unlinkat(self.parent.as_raw_fd(), self.tmp_name.as_ptr(), 0) } != 0
            {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(err);
                }
            }
            Ok(())
        }
    }
}

#[cfg(unix)]
impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.armed {
            unsafe {
                libc::unlinkat(self.parent.as_raw_fd(), self.tmp_name.as_ptr(), 0);
            }
        }
    }
}

#[cfg(not(unix))]
pub(super) struct StagedFile {
    dir: PathBuf,
    temp: tempfile::NamedTempFile,
}

#[cfg(not(unix))]
impl StagedFile {
    pub(super) fn create(
        parent: &WorkspaceEntry,
        bytes: &[u8],
        _mode: Option<u32>,
    ) -> io::Result<Self> {
        let dir = match parent {
            WorkspaceEntry::Dir(path) => path.clone(),
            WorkspaceEntry::File(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "parent is not a directory",
                ));
            }
        };
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        Ok(Self { dir, temp })
    }

    pub(super) fn commit(self, leaf: &OsStr, overwrite: bool) -> io::Result<()> {
        let target = self.dir.join(leaf);
        if overwrite {
            self.temp.persist(target).map_err(|e| e.error)?;
        } else {
            self.temp.persist_noclobber(target).map_err(|e| e.error)?;
        }
        Ok(())
    }
}

fn is_hidden_name(name: &OsStr) -> bool {
    #[cfg(unix)]
    {
        name.as_bytes().starts_with(b".")
    }
    #[cfg(not(unix))]
    {
        name.to_str().is_some_and(|s| s.starts_with('.'))
    }
}

fn is_pycache_dir(name: &OsStr, kind: EntryKind) -> bool {
    kind.is_dir() && name == OsStr::new("__pycache__")
}

pub(crate) fn open_root_dir(root: &Path) -> Result<WorkspaceEntry> {
    #[cfg(unix)]
    {
        let dir = File::open(root)?;
        if !dir.metadata()?.is_dir() {
            return Err(failure("Workspace root is not a directory"));
        }
        Ok(dir)
    }
    #[cfg(not(unix))]
    {
        let canon = crate::platform::canonicalize(root)?;
        let meta = std::fs::symlink_metadata(&canon)?;
        if !meta.is_dir() || crate::platform::is_reparse_or_symlink(&meta) {
            return Err(failure("Workspace root is not a directory"));
        }
        Ok(WorkspaceEntry::Dir(canon))
    }
}

enum OpenChild<T> {
    Opened(T),
    Missing,
    Symlink,
    Unreadable(String),
}

fn open_child_dir(parent: &WorkspaceEntry, name: &OsStr) -> Result<OpenChild<WorkspaceEntry>> {
    #[cfg(unix)]
    {
        let c = CString::new(name.as_bytes())?;
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK
            | libc::O_DIRECTORY;
        let fd = unsafe { libc::openat(parent.as_raw_fd(), c.as_ptr(), flags) };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOENT | libc::ENOTDIR) => Ok(OpenChild::Missing),
                Some(libc::ELOOP) => Ok(OpenChild::Symlink),
                Some(libc::EACCES | libc::EPERM | libc::EIO | libc::ENAMETOOLONG) => {
                    Ok(OpenChild::Unreadable(err.to_string()))
                }
                _ => Err(err.into()),
            };
        }
        Ok(OpenChild::Opened(unsafe { File::from_raw_fd(fd) }))
    }
    #[cfg(not(unix))]
    {
        let path = parent.dir_path()?.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if crate::platform::is_reparse_or_symlink(&meta) {
                    Ok(OpenChild::Symlink)
                } else if !meta.is_dir() {
                    Ok(OpenChild::Missing)
                } else {
                    Ok(OpenChild::Opened(WorkspaceEntry::Dir(path)))
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(OpenChild::Missing),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                Ok(OpenChild::Unreadable(err.to_string()))
            }
            Err(err) => Err(err.into()),
        }
    }
}

fn open_child_file(parent: &WorkspaceEntry, name: &OsStr) -> Result<OpenChild<File>> {
    #[cfg(unix)]
    {
        let c = CString::new(name.as_bytes())?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        let fd = unsafe { libc::openat(parent.as_raw_fd(), c.as_ptr(), flags) };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOENT | libc::ENOTDIR | libc::EISDIR) => Ok(OpenChild::Missing),
                Some(libc::ELOOP) => Ok(OpenChild::Symlink),
                Some(libc::EACCES | libc::EPERM | libc::EIO | libc::ENAMETOOLONG) => {
                    Ok(OpenChild::Unreadable(err.to_string()))
                }
                _ => Err(err.into()),
            };
        }
        Ok(OpenChild::Opened(unsafe { File::from_raw_fd(fd) }))
    }
    #[cfg(not(unix))]
    {
        let path = parent.dir_path()?.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if crate::platform::is_reparse_or_symlink(&meta) {
                    return Ok(OpenChild::Symlink);
                }
                if !meta.is_file() {
                    return Ok(OpenChild::Missing);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(OpenChild::Missing),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                return Ok(OpenChild::Unreadable(err.to_string()));
            }
            Err(err) => return Err(err.into()),
        }
        match File::open(&path) {
            Ok(file) => Ok(OpenChild::Opened(file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(OpenChild::Missing),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                Ok(OpenChild::Unreadable(err.to_string()))
            }
            Err(err) => Err(err.into()),
        }
    }
}

/// Normalize a workspace-relative file path to canonical forward-slash form,
/// rejecting absolute paths, traversal (`..`), backslashes, NUL bytes, trailing
/// slashes, and empty paths.
pub fn normalize_relative_path(path: &str) -> Result<String> {
    if path.is_empty()
        || path.contains(['\0', '\\'])
        || path.starts_with('/')
        || path.ends_with('/')
        || Path::new(path).is_absolute()
    {
        return Err(failure(format!(
            "Choose a relative file path inside the workspace: {path:?}"
        )));
    }
    let mut parts = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => {
                let s = part
                    .to_str()
                    .ok_or_else(|| failure("Workspace path must be valid UTF-8"))?;
                if s.is_empty() {
                    return Err(failure(format!(
                        "Choose a relative file path inside the workspace: {path:?}"
                    )));
                }
                parts.push(s);
            }
            Component::CurDir => {}
            _ => {
                return Err(failure(format!(
                    "Choose a relative file path inside the workspace: {path:?}"
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(failure(format!(
            "Choose a relative file path inside the workspace: {path:?}"
        )));
    }
    Ok(parts.join("/"))
}

/// Validate a workspace-relative directory or file subpath (accepting `""` or `"."`
/// for the workspace root) and reject absolute paths, `..`, backslashes, and NUL bytes.
pub(crate) fn validate_relative_subpath(raw: &str) -> Result<String> {
    if raw.is_empty() || raw == "." {
        return Ok(String::new());
    }
    if raw.contains(['\0', '\\']) || Path::new(raw).is_absolute() {
        return Err(failure(format!(
            "Choose a relative path inside the workspace: {raw:?}"
        )));
    }
    let mut parts = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(part) => {
                let part = part
                    .to_str()
                    .ok_or_else(|| failure("Workspace path must be valid UTF-8"))?;
                parts.push(part);
            }
            Component::CurDir => {}
            _ => {
                return Err(failure(format!(
                    "Choose a relative path inside the workspace: {raw:?}"
                )));
            }
        }
    }
    Ok(parts.join("/"))
}

fn validate_relative_file_path(path: &str) -> Result<()> {
    let _ = normalize_relative_path(path)?;
    Ok(())
}

fn split_parent_leaf(path: &str) -> Result<(Vec<&str>, &str)> {
    validate_relative_file_path(path)?;
    let mut parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    let leaf = parts
        .pop()
        .ok_or_else(|| failure("Choose a relative file path inside the workspace"))?;
    Ok((parts, leaf))
}

struct ListEntry {
    name: String,
    kind: &'static str,
    utf8_name: bool,
    bytes: Option<u64>,
}

struct ListCtx {
    recursive: bool,
    max_depth: usize,
    include_hidden: bool,
    entries: Vec<ListEntry>,
    truncated: bool,
    skipped_symlinks: usize,
    skipped_depth_limit: usize,
    skipped_unreadable: usize,
    errors: Vec<String>,
    walk_errors_total: usize,
}

fn walk_list(
    dir_fd: &WorkspaceEntry,
    prefix: &str,
    prefix_utf8: bool,
    depth: usize,
    ctx: &mut ListCtx,
) -> Result<()> {
    let raw_entries = match directory_entries(dir_fd) {
        Ok(entries) => entries,
        Err(err) if depth > 1 => {
            ctx.skipped_unreadable += 1;
            push_walk_error(
                &mut ctx.errors,
                &mut ctx.walk_errors_total,
                format!("{prefix}: {err}"),
            );
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    };
    let mut items: Vec<(OsString, EntryKind, Option<u64>)> = Vec::new();
    for entry in raw_entries {
        let name = entry.name;
        if !ctx.include_hidden && is_hidden_name(&name) {
            continue;
        }
        let kind = entry.kind;
        if !ctx.include_hidden && is_pycache_dir(&name, kind) {
            continue;
        }
        let bytes = if kind.is_file() {
            match entry_file_len(dir_fd, &name) {
                Ok(Some(len)) => Some(len),
                Ok(None) => continue,
                Err(err) => {
                    let display = if prefix.is_empty() {
                        name.to_string_lossy().into_owned()
                    } else {
                        format!("{prefix}/{}", name.to_string_lossy())
                    };
                    ctx.skipped_unreadable += 1;
                    push_walk_error(
                        &mut ctx.errors,
                        &mut ctx.walk_errors_total,
                        format!("{display}: {err}"),
                    );
                    None
                }
            }
        } else {
            None
        };
        items.push((name, kind, bytes));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, kind, bytes) in items {
        if ctx.entries.len() >= MAX_LIST_ENTRIES {
            ctx.truncated = true;
            return Ok(());
        }
        let kind_label = if kind.is_dir() {
            "directory"
        } else if kind.is_file() {
            "file"
        } else if kind.is_symlink() {
            "symlink"
        } else {
            "other"
        };
        let utf8_name = prefix_utf8 && name.to_str().is_some();
        let display = if prefix.is_empty() {
            name.to_string_lossy().into_owned()
        } else {
            format!("{prefix}/{}", name.to_string_lossy())
        };
        ctx.entries.push(ListEntry {
            name: display.clone(),
            kind: kind_label,
            utf8_name,
            bytes,
        });
        if kind.is_symlink() {
            ctx.skipped_symlinks += 1;
        } else if kind.is_dir() {
            if depth < ctx.max_depth {
                match open_child_dir(dir_fd, &name)? {
                    OpenChild::Opened(child) => {
                        walk_list(&child, &display, utf8_name, depth + 1, ctx)?;
                        if ctx.truncated {
                            return Ok(());
                        }
                    }
                    OpenChild::Missing => {}
                    OpenChild::Symlink => {
                        ctx.skipped_symlinks += 1;
                    }
                    OpenChild::Unreadable(msg) => {
                        ctx.skipped_unreadable += 1;
                        push_walk_error(
                            &mut ctx.errors,
                            &mut ctx.walk_errors_total,
                            format!("{display}: {msg}"),
                        );
                    }
                }
            } else if ctx.recursive {
                ctx.skipped_depth_limit += 1;
            }
        }
    }
    Ok(())
}

pub fn list(
    directory: &Path,
    subpath: &str,
    offset: usize,
    page_size: usize,
    recursive: bool,
    max_depth: Option<usize>,
    include_hidden: bool,
) -> Result<Value> {
    let started = std::time::Instant::now();
    let (selected, opened) = open_entry(directory, subpath)?;
    if !opened.metadata()?.is_dir() {
        return Err(failure("Choose a directory to list"));
    }
    let effective_max = if recursive {
        match max_depth {
            Some(depth) if depth == 0 || depth > MAX_WALK_DEPTH => {
                return Err(failure(format!(
                    "workspace.list max_depth must be between 1 and {MAX_WALK_DEPTH} (got {depth})"
                )));
            }
            Some(depth) => depth,
            None => MAX_WALK_DEPTH,
        }
    } else {
        1
    };
    let mut ctx = ListCtx {
        recursive,
        max_depth: effective_max,
        include_hidden,
        entries: Vec::new(),
        truncated: false,
        skipped_symlinks: 0,
        skipped_depth_limit: 0,
        skipped_unreadable: 0,
        errors: Vec::new(),
        walk_errors_total: 0,
    };
    walk_list(&opened, "", true, 1, &mut ctx)?;
    let count = ctx.entries.len();
    let page: Vec<_> = ctx
        .entries
        .into_iter()
        .skip(offset)
        .take(page_size)
        .map(|entry| {
            let mut item = json!({
                "name": entry.name,
                "kind": entry.kind,
                "utf8_name": entry.utf8_name,
            });
            if let Some(bytes) = entry.bytes {
                item["bytes"] = json!(bytes);
            }
            item
        })
        .collect();
    let end = offset.saturating_add(page.len());
    let next_offset = (!page.is_empty() && end < count).then_some(end);
    let errors_truncated = ctx.walk_errors_total > ctx.errors.len();
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut result = json!({
        "directory": selected.strip_prefix(directory)?,
        "entries": page,
        "total": count,
        "total_is_capped": ctx.truncated,
        "offset": offset,
        "next_offset": next_offset,
        "recursive": recursive,
        "include_hidden": include_hidden,
        "contents_supplied": false,
        "lead_only_not_full_read": true,
        "skipped_symlinks": ctx.skipped_symlinks,
        "skipped_depth_limit": ctx.skipped_depth_limit,
        "skipped_unreadable": ctx.skipped_unreadable,
        "errors": ctx.errors,
        "walk_errors_total": ctx.walk_errors_total,
        "errors_truncated": errors_truncated,
        "elapsed_ms": elapsed_ms,
    });
    if let Some(depth) = max_depth {
        result["max_depth"] = json!(depth);
    }
    if ctx.truncated {
        result["truncated"] = json!(true);
    }
    Ok(result)
}

fn file_write_locks() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn with_file_write_lock<T>(
    root: &Path,
    rel_path: &str,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let canon_root = crate::platform::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let key = canon_root.join(rel_path);
    let file_lock = {
        let mut map = file_write_locks()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    };
    struct Cleanup {
        key: PathBuf,
        lock: Arc<Mutex<()>>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let mut map = file_write_locks()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get(&self.key) {
                if Arc::ptr_eq(entry, &self.lock) && Arc::strong_count(entry) == 2 {
                    map.remove(&self.key);
                }
            }
        }
    }
    let cleanup = Cleanup {
        key,
        lock: file_lock,
    };
    let _guard = cleanup.lock.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

pub(super) fn normalize_expected_sha256(raw: Option<&str>) -> Option<&str> {
    raw.map(|s| {
        let trimmed = s.trim();
        trimmed.strip_prefix("object:").unwrap_or(trimmed)
    })
}

fn is_transient_sqlite_busy(err: &super::Error) -> bool {
    err.downcast_ref::<rusqlite::Error>().is_some_and(|sql_err| {
        matches!(
            sql_err,
            rusqlite::Error::SqliteFailure(inner, _)
                if matches!(
                    inner.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    })
}

fn put_bytes_retry_busy(db: &Connection, media: &str, bytes: &[u8]) -> Result<String> {
    const MAX_ATTEMPTS: usize = 8;
    static JITTER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for attempt in 1..=MAX_ATTEMPTS {
        match store::put_bytes(db, media, bytes) {
            Ok(digest) => return Ok(digest),
            Err(err) if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS => {
                let seq = JITTER_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| u64::from(d.subsec_nanos()))
                    .unwrap_or(0);
                let mut mix = nanos
                    ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                    ^ (attempt as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
                mix ^= mix >> 30;
                mix = mix.wrapping_mul(0xbf58_476d_1ce4_e5b9);
                mix ^= mix >> 27;
                let cap = 40u64
                    .saturating_mul((attempt as u64).saturating_add(1))
                    .min(250);
                let span = cap.saturating_sub(40).saturating_add(1);
                let ms = 40u64.saturating_add(mix % span);
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("MAX_ATTEMPTS >= 1")
}

/// Write UTF-8 text atomically strictly inside `root` (creating missing parent
/// directories via anchored descriptors, refusing symlinks and path traversal).
///
/// Enforces optimistic concurrency:
/// - Absent file requires `expected_sha256.is_none()` and commits with no-clobber (`linkat`).
/// - Existing file with `overwrite == false` or `expected_sha256.is_some()` requires
///   exact `expected_sha256 == Some(actual_disk_sha256)`.
pub fn write_file(
    db: &Connection,
    root: &Path,
    path: &str,
    text: &str,
    overwrite: bool,
    expected_sha256: Option<&str>,
) -> Result<Value> {
    let normalized = normalize_relative_path(path)?;
    let path = normalized.as_str();
    let (parents, leaf) = split_parent_leaf(path)?;
    let expected_sha256 = normalize_expected_sha256(expected_sha256);
    with_file_write_lock(root, path, || {
        let root_fd = open_root_dir(root)?;
        let (existed, existing_mode) = match open_relative(&root_fd, Path::new(path)) {
            Ok(mut file) => {
                let meta = file.metadata()?;
                if !meta.is_file() {
                    return Err(failure(
                        "The selected workspace entry is not a regular file",
                    ));
                }
                if !overwrite || expected_sha256.is_some() {
                    let (actual_sha256, actual_bytes) = hash_open_file_streaming(&mut file)?;
                    match expected_sha256 {
                        Some(expected) if expected == actual_sha256 => {}
                        Some(expected) => {
                            return Err(failure(format!(
                                "Optimistic concurrency conflict on {path:?}: expected_sha256={expected}, actual_sha256={actual_sha256}, actual_bytes={actual_bytes}"
                            )));
                        }
                        None => {
                            return Err(failure(format!(
                                "Optimistic concurrency conflict on {path:?}: file already exists (expected_sha256=none, actual_sha256={actual_sha256}, actual_bytes={actual_bytes}); pass expected_sha256={actual_sha256:?} or overwrite=true to replace it"
                            )));
                        }
                    }
                }
                #[cfg(unix)]
                let mode = Some(meta.permissions().mode() & 0o777);
                #[cfg(not(unix))]
                let mode: Option<u32> = None;
                (true, mode)
            }
            Err(err)
                if err
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                if let Some(expected) = expected_sha256 {
                    return Err(failure(format!(
                        "Optimistic concurrency conflict on {path:?}: expected_sha256={expected}, but file does not exist on disk (actual_sha256=none, actual_bytes=0)"
                    )));
                }
                (false, None)
            }
            Err(err) => return Err(err),
        };
        let mut parent = root_fd;
        for part in parents {
            // A concurrent creator may win; open_relative refuses symlinks.
            if let Err(err) = mkdir_child(&parent, OsStr::new(part)) {
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err.into());
                }
            }
            parent = open_relative(&parent, Path::new(part))?;
            if !parent.metadata()?.is_dir() {
                return Err(failure(format!("Not a directory: {part:?}")));
            }
        }
        let bytes = text.as_bytes();
        #[cfg(unix)]
        let mode = Some(existing_mode.unwrap_or_else(|| {
            if bytes.starts_with(b"#!") {
                0o755
            } else {
                0o644
            }
        }));
        #[cfg(not(unix))]
        let mode = {
            let _ = existing_mode;
            None
        };
        let staged = StagedFile::create(&parent, bytes, mode)?;
        // Persist content-addressed bytes into SQLite (with bounded SQLITE_BUSY retry)
        // BEFORE the final atomic disk swap so DB errors never leave disk out of sync.
        let digest = put_bytes_retry_busy(db, "text/plain; charset=utf-8", bytes)?;
        let allow_replace = existed || overwrite;
        if let Err(err) = staged.commit(OsStr::new(leaf), allow_replace) {
            if !allow_replace && err.kind() == io::ErrorKind::AlreadyExists {
                if let Ok((actual_sha256, actual_bytes)) = hash_file_streaming(root, path) {
                    return Err(failure(format!(
                        "Optimistic concurrency conflict on {path:?}: file was created concurrently on disk (expected_sha256=none, actual_sha256={actual_sha256}, actual_bytes={actual_bytes})"
                    )));
                }
            }
            return Err(err.into());
        }
        parent.sync_all()?;
        Ok(json!({
            "path": path,
            "bytes": bytes.len(),
            "sha256": digest,
            "object": format!("object:{digest}"),
            "created_or_updated": if existed { "updated" } else { "created" },
        }))
    })
}

/// Pure deterministic exact-text edit helper for both pre-validation and disk execution.
/// Rejects empty `old_text`, missing `old_text` (reporting whether `new_text` already
/// exists in `content`), ambiguous multi-matches when `replace_all` is false, and
/// no-op edits (`updated == content`).
pub fn apply_exact_edit(
    content: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
) -> Result<String> {
    if old_text.is_empty() {
        return Err(failure("old_text must be non-empty"));
    }
    let count = content.matches(old_text).count();
    if count == 0 {
        let new_present = !new_text.is_empty() && content.contains(new_text);
        if new_present {
            return Err(failure(
                "old_text not found; new_text already exists in the file (the edit may already have been applied)",
            ));
        }
        return Err(failure(
            "old_text not found (new_text is not present in the file either)",
        ));
    }
    if !replace_all && count > 1 {
        return Err(failure(format!(
            "old_text matched {count} times; provide more surrounding context or set replace_all=true"
        )));
    }
    let updated = if replace_all {
        content.replace(old_text, new_text)
    } else {
        content.replacen(old_text, new_text, 1)
    };
    if updated == content {
        return Err(failure(
            "edit is a no-op (updated content is identical to current content)",
        ));
    }
    Ok(updated)
}

/// Replace exact UTF-8 text atomically strictly inside `root` (no symlink or
/// traversal escape). Checks `expected_sha256` against live disk bytes before
/// matching `old_text`, rejects no-op edits, and reports whether `new_text` is
/// already present when `old_text` is missing.
pub fn edit_file(
    db: &Connection,
    root: &Path,
    path: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
    expected_sha256: Option<&str>,
) -> Result<Value> {
    if old_text.is_empty() {
        return Err(failure("old_text must be non-empty"));
    }
    let normalized = normalize_relative_path(path)?;
    let path = normalized.as_str();
    let (parents, leaf) = split_parent_leaf(path)?;
    let expected_sha256 = normalize_expected_sha256(expected_sha256);
    with_file_write_lock(root, path, || {
        let mut parent = open_root_dir(root)?;
        for part in parents {
            parent = open_relative(&parent, Path::new(part))?;
            if !parent.metadata()?.is_dir() {
                return Err(failure(format!("Not a directory: {part:?}")));
            }
        }
        let file = open_relative(&parent, Path::new(leaf))?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(failure(
                "The selected workspace entry is not a regular file",
            ));
        }
        if meta.len() > MAX_DIRECT_READ_BYTES {
            return Err(failure(format!(
                "Workspace file {path:?} is {} bytes, exceeding the {} MiB direct-edit cap ({} bytes)",
                meta.len(),
                MAX_DIRECT_READ_BYTES / (1024 * 1024),
                MAX_DIRECT_READ_BYTES
            )));
        }
        #[cfg(unix)]
        let mode = Some(meta.permissions().mode() & 0o777);
        #[cfg(not(unix))]
        let mode: Option<u32> = None;
        let mut raw = Vec::new();
        let mut capped = file.take(MAX_DIRECT_READ_BYTES + 1);
        capped.read_to_end(&mut raw)?;
        // Drop the open read handle before replacing the file (required on Windows).
        drop(capped);
        if raw.len() as u64 > MAX_DIRECT_READ_BYTES {
            return Err(failure(format!(
                "Workspace file {path:?} exceeded the {} MiB direct-edit cap ({} bytes) while reading",
                MAX_DIRECT_READ_BYTES / (1024 * 1024),
                MAX_DIRECT_READ_BYTES
            )));
        }
        let actual_sha256 = crate::store::sha256_bytes(&raw);
        let actual_bytes = raw.len();
        if let Some(expected) = expected_sha256 {
            if actual_sha256 != expected {
                return Err(failure(format!(
                    "Optimistic concurrency conflict editing {path:?}: expected_sha256={expected}, actual_sha256={actual_sha256}, actual_bytes={actual_bytes}"
                )));
            }
        }
        let content = String::from_utf8(raw)
            .map_err(|_| failure(format!("File {path:?} is not valid UTF-8")))?;
        let count = content.matches(old_text).count();
        let updated = apply_exact_edit(&content, old_text, new_text, replace_all)
            .map_err(|err| failure(format!("Cannot edit {path:?}: {err}")))?;
        let replacements = if replace_all { count } else { 1 };
        let bytes = updated.as_bytes();
        let staged = StagedFile::create(&parent, bytes, mode)?;
        // Persist content-addressed bytes into SQLite (with bounded SQLITE_BUSY retry)
        // BEFORE the final atomic disk swap so DB errors never leave disk out of sync.
        let digest = put_bytes_retry_busy(db, "text/plain; charset=utf-8", bytes)?;
        staged.commit(OsStr::new(leaf), true)?;
        parent.sync_all()?;
        Ok(json!({
            "path": path,
            "replacements": replacements,
            "bytes": bytes.len(),
            "sha256": digest,
            "previous_sha256": actual_sha256,
            "object": format!("object:{digest}"),
        }))
    })
}

fn utf8_floor_boundary(s: &str, max_index: usize) -> usize {
    let mut i = max_index.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn utf8_ceil_boundary(s: &str, min_index: usize) -> usize {
    let mut i = min_index.min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn line_excerpt(line: &str, match_start: usize, max_bytes: usize) -> (String, bool) {
    if line.len() <= max_bytes {
        return (line.to_owned(), false);
    }
    let half = max_bytes / 2;
    let raw_start = match_start.saturating_sub(half);
    let raw_end = raw_start.saturating_add(max_bytes).min(line.len());
    let raw_start = if raw_end == line.len() {
        line.len().saturating_sub(max_bytes)
    } else {
        raw_start
    };
    let start = utf8_ceil_boundary(line, raw_start);
    let end = utf8_floor_boundary(line, raw_end).max(start);
    let mut excerpt = String::new();
    if start > 0 {
        excerpt.push_str("...");
    }
    excerpt.push_str(&line[start..end]);
    if end < line.len() {
        excerpt.push_str("...");
    }
    (excerpt, start > 0 || end < line.len())
}

struct FindCtx<'a> {
    query: &'a str,
    compiled: Option<&'a regex::Regex>,
    include_hidden: bool,
    limit: usize,
    max_entries: usize,
    max_total_bytes: u64,
    matches: Vec<Value>,
    truncated: bool,
    entries_visited: usize,
    files_searched: usize,
    bytes_searched: u64,
    skipped_oversized: usize,
    skipped_binary_or_non_utf8: usize,
    skipped_symlinks: usize,
    skipped_depth_limit: usize,
    skipped_unreadable: usize,
    errors: Vec<String>,
    walk_errors_total: usize,
}

fn search_open_file(file: File, rel_path: &str, ctx: &mut FindCtx<'_>) -> Result<()> {
    if ctx.bytes_searched >= ctx.max_total_bytes {
        ctx.truncated = true;
        return Ok(());
    }
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => {
            ctx.skipped_unreadable += 1;
            push_walk_error(
                &mut ctx.errors,
                &mut ctx.walk_errors_total,
                format!("{rel_path}: {err}"),
            );
            return Ok(());
        }
    };
    if !meta.is_file() {
        return Ok(());
    }
    if meta.len() > MAX_SEARCH_FILE_BYTES {
        ctx.skipped_oversized += 1;
        return Ok(());
    }
    if ctx.bytes_searched.saturating_add(meta.len()) > ctx.max_total_bytes {
        ctx.truncated = true;
        return Ok(());
    }
    let mut buf = Vec::new();
    if let Err(err) = file.take(MAX_SEARCH_FILE_BYTES + 1).read_to_end(&mut buf) {
        ctx.skipped_unreadable += 1;
        push_walk_error(
            &mut ctx.errors,
            &mut ctx.walk_errors_total,
            format!("{rel_path}: {err}"),
        );
        return Ok(());
    }
    if buf.len() as u64 > MAX_SEARCH_FILE_BYTES {
        ctx.skipped_oversized += 1;
        return Ok(());
    }
    if ctx.bytes_searched.saturating_add(buf.len() as u64) > ctx.max_total_bytes {
        ctx.truncated = true;
        return Ok(());
    }
    if buf.contains(&0) {
        ctx.skipped_binary_or_non_utf8 += 1;
        return Ok(());
    }
    let Ok(text) = std::str::from_utf8(&buf) else {
        ctx.skipped_binary_or_non_utf8 += 1;
        return Ok(());
    };
    ctx.files_searched += 1;
    ctx.bytes_searched = ctx.bytes_searched.saturating_add(buf.len() as u64);
    let mut line_byte_offset = 0usize;
    for (idx, raw_line) in text.split_inclusive('\n').enumerate() {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let found = match ctx.compiled {
            Some(re) => re.find(line).map(|m| m.start()),
            None => line.find(ctx.query),
        };
        if let Some(match_start) = found {
            if ctx.matches.len() >= ctx.limit {
                ctx.truncated = true;
                return Ok(());
            }
            let (excerpt, excerpt_truncated) =
                line_excerpt(line, match_start, MAX_FIND_EXCERPT_BYTES);
            ctx.matches.push(json!({
                "path": rel_path,
                "line": idx + 1,
                "byte_offset": line_byte_offset.saturating_add(match_start),
                "excerpt": excerpt,
                "excerpt_truncated": excerpt_truncated,
            }));
        }
        line_byte_offset = line_byte_offset.saturating_add(raw_line.len());
    }
    Ok(())
}

fn walk_find(
    dir_fd: &WorkspaceEntry,
    prefix: &str,
    depth: usize,
    ctx: &mut FindCtx<'_>,
) -> Result<()> {
    if ctx.truncated {
        return Ok(());
    }
    if depth > MAX_WALK_DEPTH {
        ctx.skipped_depth_limit += 1;
        return Ok(());
    }
    let raw_entries = match directory_entries(dir_fd) {
        Ok(entries) => entries,
        Err(err) if depth > 0 => {
            ctx.skipped_unreadable += 1;
            push_walk_error(
                &mut ctx.errors,
                &mut ctx.walk_errors_total,
                format!("{prefix}: {err}"),
            );
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    };
    let mut items: Vec<(OsString, EntryKind)> = Vec::new();
    for entry in raw_entries {
        let name = entry.name;
        if !ctx.include_hidden && is_hidden_name(&name) {
            continue;
        }
        let kind = entry.kind;
        if kind.is_symlink() {
            ctx.skipped_symlinks += 1;
            continue;
        }
        if !ctx.include_hidden && is_pycache_dir(&name, kind) {
            continue;
        }
        items.push((name, kind));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, kind) in items {
        if ctx.truncated {
            return Ok(());
        }
        if ctx.entries_visited >= ctx.max_entries || ctx.bytes_searched >= ctx.max_total_bytes {
            ctx.truncated = true;
            return Ok(());
        }
        ctx.entries_visited += 1;
        let rel = if prefix.is_empty() {
            name.to_string_lossy().into_owned()
        } else {
            format!("{prefix}/{}", name.to_string_lossy())
        };
        if kind.is_dir() {
            if depth < MAX_WALK_DEPTH {
                match open_child_dir(dir_fd, &name)? {
                    OpenChild::Opened(child) => {
                        walk_find(&child, &rel, depth + 1, ctx)?;
                    }
                    OpenChild::Missing => {}
                    OpenChild::Symlink => {
                        ctx.skipped_symlinks += 1;
                    }
                    OpenChild::Unreadable(msg) => {
                        ctx.skipped_unreadable += 1;
                        push_walk_error(
                            &mut ctx.errors,
                            &mut ctx.walk_errors_total,
                            format!("{rel}: {msg}"),
                        );
                    }
                }
            } else {
                ctx.skipped_depth_limit += 1;
            }
        } else if kind.is_file() {
            match open_child_file(dir_fd, &name)? {
                OpenChild::Opened(file) => {
                    search_open_file(file, &rel, ctx)?;
                }
                OpenChild::Missing => {}
                OpenChild::Symlink => {
                    ctx.skipped_symlinks += 1;
                }
                OpenChild::Unreadable(msg) => {
                    ctx.skipped_unreadable += 1;
                    push_walk_error(
                        &mut ctx.errors,
                        &mut ctx.walk_errors_total,
                        format!("{rel}: {msg}"),
                    );
                }
            }
        }
    }
    Ok(())
}

/// Walk `root` (or `path_prefix` inside `root`) skipping symlinks, hidden
/// entries by default, binary files, and files > 2 MiB. Returns bounded line
/// matches with explicit validation of `max_matches` (`1..=100`) and honest
/// scope-skip receipts.
pub fn find_text(
    root: &Path,
    query: &str,
    regex: bool,
    path_prefix: Option<&str>,
    include_hidden: bool,
    max_matches: usize,
) -> Result<Value> {
    let started = std::time::Instant::now();
    if query.is_empty() {
        return Err(failure("Provide a non-empty search query"));
    }
    if max_matches == 0 || max_matches > MAX_FIND_MATCHES {
        return Err(failure(format!(
            "workspace.find max_matches must be between 1 and {MAX_FIND_MATCHES} (got {max_matches})"
        )));
    }
    let compiled = regex
        .then(|| regex::RegexBuilder::new(query).size_limit(1 << 20).build())
        .transpose()
        .map_err(|e| failure(format!("Invalid regular expression: {e}")))?;
    let limit = max_matches;
    let root_fd = open_root_dir(root)?;
    let prefix_clean = match path_prefix {
        None => String::new(),
        Some(raw) => validate_relative_subpath(raw)?,
    };
    let start_fd = if prefix_clean.is_empty() {
        root_fd
    } else {
        open_relative(&root_fd, Path::new(&prefix_clean))?
    };
    let mut ctx = FindCtx {
        query,
        compiled: compiled.as_ref(),
        include_hidden,
        limit,
        max_entries: MAX_FIND_ENTRIES,
        max_total_bytes: MAX_FIND_TOTAL_BYTES,
        matches: Vec::new(),
        truncated: false,
        entries_visited: 0,
        files_searched: 0,
        bytes_searched: 0,
        skipped_oversized: 0,
        skipped_binary_or_non_utf8: 0,
        skipped_symlinks: 0,
        skipped_depth_limit: 0,
        skipped_unreadable: 0,
        errors: Vec::new(),
        walk_errors_total: 0,
    };
    #[cfg(unix)]
    {
        let start_meta = start_fd.metadata()?;
        if start_meta.is_file() {
            search_open_file(start_fd, &prefix_clean, &mut ctx)?;
        } else if start_meta.is_dir() {
            walk_find(&start_fd, &prefix_clean, 0, &mut ctx)?;
        } else {
            return Err(failure(
                "path_prefix must name a directory or regular file inside the workspace",
            ));
        }
    }
    #[cfg(not(unix))]
    {
        match start_fd {
            WorkspaceEntry::File(file) => {
                search_open_file(file, &prefix_clean, &mut ctx)?;
            }
            WorkspaceEntry::Dir(_) => {
                walk_find(&start_fd, &prefix_clean, 0, &mut ctx)?;
            }
        }
    }
    let errors_truncated = ctx.walk_errors_total > ctx.errors.len();
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(json!({
        "query": query,
        "regex": regex,
        "path_prefix": if prefix_clean.is_empty() { Value::Null } else { json!(prefix_clean) },
        "include_hidden": include_hidden,
        "max_matches": limit,
        "matches": ctx.matches,
        "match_count": ctx.matches.len(),
        "truncated": ctx.truncated,
        "lead_only_not_full_read": true,
        "files_searched": ctx.files_searched,
        "scanned_bytes": ctx.bytes_searched,
        "skipped_oversized": ctx.skipped_oversized,
        "skipped_binary_or_non_utf8": ctx.skipped_binary_or_non_utf8,
        "skipped_symlinks": ctx.skipped_symlinks,
        "skipped_depth_limit": ctx.skipped_depth_limit,
        "skipped_unreadable": ctx.skipped_unreadable,
        "errors": ctx.errors,
        "walk_errors_total": ctx.walk_errors_total,
        "errors_truncated": errors_truncated,
        "elapsed_ms": elapsed_ms,
    }))
}

pub(super) struct Program {
    pub source: String,
    pub bytes: Vec<u8>,
}
impl Program {
    pub fn format(&self) -> &'static str {
        if self.bytes.starts_with(b"\0asm") {
            "wasm"
        } else {
            "wat"
        }
    }
}

pub(super) fn program(db: &Connection, reference: &str) -> Result<Program> {
    let record = store::exact(db, reference)?;
    if record.reference.kind != "asset" {
        return Err(failure(
            "compute.run requires an exact program asset revision",
        ));
    }
    let digest = record.body["blob"]
        .as_str()
        .ok_or_else(|| failure("Program bytes unavailable"))?;
    let bytes = store::bytes(db, digest)?;
    if !bytes.starts_with(b"\0asm") {
        std::str::from_utf8(&bytes)
            .map_err(|_| failure("Use a WebAssembly binary module or UTF-8 WebAssembly text"))?;
    }
    Ok(Program {
        source: format!("object:{digest}"),
        bytes,
    })
}

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum WorkerProgram {
    Text(String),
    Binary { wasm_base64: String },
}

/// The worker runs only the retained module through the import-free compute ABI.
/// Its process lifetime allows pause and cancel to interrupt a long calculation.
pub(super) async fn compute(
    program: Program,
    input: String,
    stopped: impl Fn() -> bool,
) -> Result<crate::computation::Outcome> {
    use tokio::io::AsyncWriteExt;
    // An application update can unlink the running binary while its decisions
    // are still in flight. Linux can execute the same open image directly.
    #[cfg(target_os = "linux")]
    let executable = std::path::PathBuf::from("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let executable = std::env::current_exe()?;
    let mut command = tokio::process::Command::new(executable);
    crate::platform::configure_tokio_no_window(&mut command);
    command.env_clear().env("LC_ALL", "C");
    #[cfg(windows)]
    for key in ["SystemRoot", "WINDIR", "SYSTEMDRIVE", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let mut child = command
        .arg("--compute-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| failure("Worker input unavailable"))?;
    let module = if program.format() == "wasm" {
        WorkerProgram::Binary {
            wasm_base64: STANDARD.encode(program.bytes),
        }
    } else {
        WorkerProgram::Text(String::from_utf8(program.bytes)?)
    };
    let payload = serde_json::to_vec(&(module, input))?;
    let completed = async move {
        stdin.write_all(&payload).await?;
        drop(stdin);
        let output = child.wait_with_output().await?;
        if !output.status.success() {
            return Err(failure(format!(
                "Computation worker exited with {}",
                output.status
            )));
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    tokio::pin!(completed);
    loop {
        tokio::select! {
            result = &mut completed => return result,
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                if stopped() { return Err(failure("Computation interrupted by workspace control")); }
            }
        }
    }
}

pub fn compute_worker() -> Result<()> {
    let (module, input): (WorkerProgram, String) =
        serde_json::from_reader(std::io::stdin().lock())?;
    let bytes = match module {
        WorkerProgram::Text(text) => text.into_bytes(),
        WorkerProgram::Binary { wasm_base64 } => STANDARD.decode(wasm_base64)?,
    };
    serde_json::to_writer(
        std::io::stdout().lock(),
        &crate::computation::execute_bytes(&bytes, &input),
    )?;
    Ok(())
}

pub(super) fn byte_digest(db: &Connection, reference: &str) -> Result<String> {
    if let Some(digest) = reference.strip_prefix("object:") {
        let known: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE digest=?1)",
            [digest],
            |r| r.get(0),
        )?;
        if known {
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

pub(super) async fn controlled<T>(
    future: impl std::future::Future<Output = Result<T>>,
    stopped: &mut impl FnMut() -> bool,
) -> Result<T> {
    tokio::pin!(future);
    loop {
        if stopped() {
            return Err(failure(
                "Operation interrupted by workspace control",
            ));
        }
        tokio::select! {
            result = &mut future => return result,
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
    }
}

pub(super) fn node_executable() -> Result<PathBuf> {
    let path = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|p| p.is_absolute())
        .flat_map(|p| crate::platform::executable_candidates(&p, "node"))
        .find(|p| crate::platform::is_executable_file(p))
        .ok_or_else(|| failure("A Node.js host with --permission is required on PATH"))?;
    crate::platform::canonicalize(&path).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_relative_subpath_and_read_file_capped_enforce_bounds() {
        assert_eq!(validate_relative_subpath("").unwrap(), "");
        assert_eq!(validate_relative_subpath(".").unwrap(), "");
        assert_eq!(validate_relative_subpath("./src/lib.rs").unwrap(), "src/lib.rs");
        assert!(validate_relative_subpath("../outside").is_err());
        assert!(validate_relative_subpath("/etc/passwd").is_err());
        assert!(validate_relative_subpath("a\\b").is_err());
        assert!(validate_relative_subpath("a\0b").is_err());

        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("big.txt"), "x".repeat(256)).expect("write");
        assert_eq!(stat_regular_file(tmp.path(), "big.txt").unwrap(), 256);
        assert!(read_file_capped(tmp.path(), "big.txt", 100).is_err());
        assert_eq!(read_file_capped(tmp.path(), "big.txt", 256).unwrap().1.len(), 256);
    }

    #[test]
    fn walk_find_enforces_entry_and_byte_caps() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for i in 0..8 {
            std::fs::write(
                tmp.path().join(format!("file_{i:02}.txt")),
                format!("content line {i}\n"),
            )
            .expect("write");
        }
        let root_fd = open_root_dir(tmp.path()).expect("open root");
        let mut ctx = FindCtx {
            query: "nope",
            compiled: None,
            include_hidden: false,
            limit: 10,
            max_entries: 3,
            max_total_bytes: 1024 * 1024,
            matches: Vec::new(),
            truncated: false,
            entries_visited: 0,
            files_searched: 0,
            bytes_searched: 0,
            skipped_oversized: 0,
            skipped_binary_or_non_utf8: 0,
            skipped_symlinks: 0,
            skipped_depth_limit: 0,
            skipped_unreadable: 0,
            errors: Vec::new(),
            walk_errors_total: 0,
        };
        walk_find(&root_fd, "", 0, &mut ctx).expect("walk_find");
        assert!(ctx.truncated);
        assert_eq!(ctx.entries_visited, 3);
    }
}
