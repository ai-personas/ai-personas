//! Cross-platform OS primitives so Linux, macOS, and Windows share uniform
//! file locking, process-group cleanup, safe directory checks, and metadata.
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus},
};

pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let canon = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        Ok(strip_windows_verbatim_prefix(canon))
    }
    #[cfg(not(windows))]
    {
        Ok(canon)
    }
}

#[cfg(windows)]
fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path;
    };
    let has_trailing_space_or_dot = |p: &str| {
        p.split(['\\', '/'])
            .any(|seg| seg.ends_with(' ') || seg.ends_with('.'))
    };
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        let stripped = format!(r"\\{unc}");
        if stripped.encode_utf16().count() < 260 && !has_trailing_space_or_dot(&stripped) {
            return PathBuf::from(stripped);
        }
        return path;
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        let is_drive_path = bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'\\');
        if is_drive_path
            && rest.encode_utf16().count() < 260
            && !has_trailing_space_or_dot(rest)
        {
            return PathBuf::from(rest);
        }
    }
    path
}

pub fn home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Some(home);
    }
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            return Some(profile);
        }
        if let (Some(drive), Some(path)) = (
            std::env::var_os("HOMEDRIVE").filter(|v| !v.is_empty()),
            std::env::var_os("HOMEPATH").filter(|v| !v.is_empty()),
        ) {
            let mut joined = drive;
            joined.push(path);
            let candidate = PathBuf::from(joined);
            if candidate.is_absolute() {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn os_str_bytes(s: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut out = Vec::new();
        for unit in s.encode_wide() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    }
    #[cfg(not(any(unix, windows)))]
    {
        s.to_string_lossy().as_bytes().to_vec()
    }
}

pub fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if !fs::metadata(path).is_ok_and(|m| m.is_file()) {
            return false;
        }
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        if !fs::metadata(path).is_ok_and(|m| m.is_file()) {
            return false;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| format!(".{}", s.to_ascii_lowercase()));
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into());
        match ext {
            Some(e) => pathext
                .split(';')
                .any(|p| p.trim().eq_ignore_ascii_case(&e)),
            None => false,
        }
    }
}

pub fn configure_no_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

pub fn configure_tokio_no_window(command: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

pub fn apply_clean_env(command: &mut Command, stage_dir: &Path, inherit_path: bool) {
    command.env_clear();
    #[cfg(windows)]
    {
        for key in ["SystemRoot", "WINDIR", "SYSTEMDRIVE", "PATHEXT"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        if inherit_path {
            if let Some(path) = std::env::var_os("PATH") {
                command.env("PATH", path);
            }
        }
        command
            .env("USERPROFILE", stage_dir)
            .env("TEMP", stage_dir)
            .env("TMP", stage_dir)
            .env("LOCALAPPDATA", stage_dir);
    }
    #[cfg(not(windows))]
    {
        command.env("HOME", stage_dir).env("TMPDIR", stage_dir);
        if inherit_path {
            if let Some(path) = std::env::var_os("PATH") {
                command.env("PATH", path);
            }
        }
    }
}

pub fn configure_process_group(cmd: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
    }
    #[cfg(not(any(unix, windows)))]
    {
        cmd
    }
}

#[cfg(windows)]
fn windows_taskkill_path() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("WINDIR").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join("taskkill.exe")
}

#[cfg(windows)]
mod win_proc {
    use std::ffi::c_void;

    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    pub const STILL_ACTIVE: u32 = 259;
    pub const ERROR_ACCESS_DENIED: u32 = 5;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct FileTime {
        pub dw_low_date_time: u32,
        pub dw_high_date_time: u32,
    }

    impl FileTime {
        pub fn to_i64(self) -> i64 {
            let raw = (u64::from(self.dw_high_date_time) << 32) | u64::from(self.dw_low_date_time);
            raw as i64
        }
    }

    pub struct HandleGuard(*mut c_void);

    impl HandleGuard {
        pub fn open_query_limited(pid: u32) -> Result<Self, u32> {
            // SAFETY: `OpenProcess` is a standard Win32 call; non-null handles are closed on Drop.
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if handle.is_null() {
                Err(unsafe { GetLastError() })
            } else {
                Ok(Self(handle))
            }
        }

        pub fn is_still_active(&self) -> bool {
            let mut exit_code: u32 = 0;
            // SAFETY: `self.0` is an open process handle with `PROCESS_QUERY_LIMITED_INFORMATION`.
            unsafe { GetExitCodeProcess(self.0, &mut exit_code) != 0 && exit_code == STILL_ACTIVE }
        }

        pub fn creation_time_ticks(&self) -> Option<i64> {
            let mut creation = FileTime::default();
            let mut exit = FileTime::default();
            let mut kernel = FileTime::default();
            let mut user = FileTime::default();
            // SAFETY: `self.0` is an open process handle and all out-pointers are valid stack structs.
            let ok = unsafe {
                GetProcessTimes(self.0, &mut creation, &mut exit, &mut kernel, &mut user)
            };
            (ok != 0).then_some(creation.to_i64())
        }
    }

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively by this guard.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
        fn GetProcessTimes(
            h_process: *mut c_void,
            lp_creation_time: *mut FileTime,
            lp_exit_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }
}

#[cfg(windows)]
mod win_lock {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;

    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    const ERROR_IO_PENDING: i32 = 997;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }

    fn zero_overlapped() -> Overlapped {
        Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: std::ptr::null_mut(),
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            h_file: *mut c_void,
            dw_flags: u32,
            dw_reserved: u32,
            n_number_of_bytes_to_lock_low: u32,
            n_number_of_bytes_to_lock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn UnlockFileEx(
            h_file: *mut c_void,
            dw_reserved: u32,
            n_number_of_bytes_to_unlock_low: u32,
            n_number_of_bytes_to_unlock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
    }

    pub fn try_lock(file: &File, exclusive: bool) -> io::Result<bool> {
        let flags = if exclusive {
            LOCKFILE_FAIL_IMMEDIATELY | LOCKFILE_EXCLUSIVE_LOCK
        } else {
            LOCKFILE_FAIL_IMMEDIATELY
        };
        let mut overlapped = zero_overlapped();
        // SAFETY: `file.as_raw_handle()` is a valid OS handle for this call and
        // `overlapped` is a zero-initialized `OVERLAPPED` struct.
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle(),
                flags,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(ERROR_LOCK_VIOLATION | ERROR_IO_PENDING)
        ) {
            Ok(false)
        } else {
            Err(err)
        }
    }

    pub fn unlock(file: &File) {
        let mut overlapped = zero_overlapped();
        // SAFETY: `file.as_raw_handle()` is a valid OS handle matching the range locked by `try_lock`.
        unsafe {
            let _ = UnlockFileEx(
                file.as_raw_handle(),
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            );
        }
    }
}

pub fn kill_process_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Some(pid) = i32::try_from(child.id()).ok().filter(|&p| p > 1) {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = child.kill();
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let pid = child.id().to_string();
        let _ = Command::new(windows_taskkill_path())
            .args(["/PID", &pid, "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        let _ = child.kill();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = child.kill();
    }
}

pub fn kill_process_group_by_pid(pid: u32) {
    if pid <= 1 {
        return;
    }
    #[cfg(unix)]
    {
        if let Ok(raw_pid) = libc::pid_t::try_from(pid) {
            if raw_pid > 1 {
                // SAFETY: negative pid targets the process group leader; direct pid is a fallback.
                unsafe {
                    libc::kill(-raw_pid, libc::SIGKILL);
                    libc::kill(raw_pid, libc::SIGKILL);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let pid_str = pid.to_string();
        let _ = Command::new(windows_taskkill_path())
            .args(["/PID", &pid_str, "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_start_ticks(stat: &str) -> Option<i64> {
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(19)?.parse::<i64>().ok()
}

pub fn process_start_ticks(pid: u32) -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        if pid == 0 {
            return None;
        }
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_proc_stat_start_ticks(&stat)
    }
    #[cfg(windows)]
    {
        if pid == 0 {
            return None;
        }
        let guard = win_proc::HandleGuard::open_query_limited(pid).ok()?;
        guard.creation_time_ticks()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = pid;
        None
    }
}

pub fn is_same_process_alive(pid: u32, expected_start_ticks: Option<i64>) -> bool {
    if pid <= 1 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if raw_pid <= 1 {
            return false;
        }
        let alive = unsafe { libc::kill(raw_pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !alive {
            return false;
        }
        if let Some(expected) = expected_start_ticks {
            #[cfg(target_os = "linux")]
            {
                match fs::read_to_string(format!("/proc/{pid}/stat")) {
                    Ok(stat) => {
                        if let Some(actual) = parse_proc_stat_start_ticks(&stat) {
                            return actual == expected;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
                    Err(_) => {}
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                if let Some(actual) = process_start_ticks(pid) {
                    return actual == expected;
                }
            }
        }
        true
    }
    #[cfg(windows)]
    {
        match win_proc::HandleGuard::open_query_limited(pid) {
            Ok(guard) => {
                if !guard.is_still_active() {
                    return false;
                }
                if let Some(expected) = expected_start_ticks {
                    guard.creation_time_ticks() == Some(expected)
                } else {
                    true
                }
            }
            Err(win_proc::ERROR_ACCESS_DENIED) => expected_start_ticks.is_none(),
            Err(_) => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = expected_start_ticks;
        false
    }
}

pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

pub fn open_nonblocking_read(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(true);
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return Ok(false),
                _ => return Err(err),
            }
        }
    }
    #[cfg(windows)]
    {
        win_lock::try_lock(file, true)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "file locking is unsupported on this platform",
        ))
    }
}

pub fn try_lock_shared(file: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
                return Ok(true);
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return Ok(false),
                _ => return Err(err),
            }
        }
    }
    #[cfg(windows)]
    {
        win_lock::try_lock(file, false)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "file locking is unsupported on this platform",
        ))
    }
}

pub fn unlock_file(file: &File) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) } == 0 {
                break;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }
    #[cfg(windows)]
    {
        win_lock::unlock(file);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
    }
}

pub fn effective_uid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

pub fn exit_signal(status: &ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

pub fn read_file_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut cloned = file.try_clone()?;
        cloned.seek(SeekFrom::Start(offset))?;
        cloned.read(buf)
    }
}

pub fn helper_filename(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

pub fn executable_candidates(dir: &Path, name: &str) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let p = Path::new(name);
        if p.extension().is_some() {
            vec![dir.join(name)]
        } else {
            vec![
                dir.join(format!("{name}.exe")),
                dir.join(format!("{name}.cmd")),
                dir.join(format!("{name}.bat")),
                dir.join(format!("{name}.com")),
                dir.join(name),
            ]
        }
    }
    #[cfg(not(windows))]
    {
        vec![dir.join(name)]
    }
}

pub fn file_identity_key(meta: &fs::Metadata) -> (u64, u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), meta.len())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (meta.creation_time(), meta.last_write_time(), meta.len())
    }
    #[cfg(not(any(unix, windows)))]
    {
        (0, 0, meta.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_proc_stat_field_22_with_nested_parens() {
        let sample = "1070354 (my (weird) proc) R 1070353 1070353 1070353 34818 1070353 4194304 101 0 0 0 0 0 0 0 20 0 1 0 95944458 3432448 253";
        assert_eq!(parse_proc_stat_start_ticks(sample), Some(95_944_458));
        assert_eq!(parse_proc_stat_start_ticks("broken without paren"), None);
    }

    #[test]
    fn liveness_rejects_pid_zero_and_one_and_checks_self() {
        assert!(!is_same_process_alive(0, None));
        assert!(!is_same_process_alive(1, None));
        #[cfg(any(unix, windows))]
        {
            let me = std::process::id();
            let ticks = process_start_ticks(me);
            assert!(is_same_process_alive(me, ticks));
            #[cfg(any(target_os = "linux", windows))]
            {
                let t = ticks.expect("platform provides start ticks for current process");
                assert!(!is_same_process_alive(me, Some(t.wrapping_add(1))));
            }
        }
    }

    #[test]
    fn file_lock_exclusive_and_shared_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock.bin");
        let f1 = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .expect("open f1");
        let f2 = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open f2");
        assert!(try_lock_exclusive(&f1).expect("lock f1"));
        assert!(!try_lock_exclusive(&f2).expect("contended exclusive lock"));
        assert!(!try_lock_shared(&f2).expect("contended shared lock"));
        unlock_file(&f1);
        assert!(try_lock_shared(&f1).expect("shared lock f1"));
        assert!(try_lock_shared(&f2).expect("shared lock f2"));
        unlock_file(&f1);
        unlock_file(&f2);
    }
}
