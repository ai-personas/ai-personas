//! Capture a persona-selected tree as reviewable bytes, not an automatic issue.
//! Every file is read through an anchored descriptor. The manifest describes
//! the bytes actually read, not a simultaneous snapshot of a changing project.
use super::{directory_entries, open_relative, open_root_dir};
use crate::neural::{failure, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    path::Path,
};

pub(crate) const MAX_BUNDLE_DEPTH: usize = 64;
pub(crate) const MAX_BUNDLE_FILES: usize = 2_000;
pub(crate) const MAX_BUNDLE_SINGLE_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const MAX_BUNDLE_TOTAL_UNCOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_BUNDLE_ZIP_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
struct BundleLimits {
    max_depth: usize,
    max_files: usize,
    max_single_file_bytes: u64,
    max_total_uncompressed_bytes: u64,
    max_zip_bytes: usize,
}

const DEFAULT_BUNDLE_LIMITS: BundleLimits = BundleLimits {
    max_depth: MAX_BUNDLE_DEPTH,
    max_files: MAX_BUNDLE_FILES,
    max_single_file_bytes: MAX_BUNDLE_SINGLE_FILE_BYTES,
    max_total_uncompressed_bytes: MAX_BUNDLE_TOTAL_UNCOMPRESSED_BYTES,
    max_zip_bytes: MAX_BUNDLE_ZIP_BYTES,
};

struct BoundedCursor {
    inner: Cursor<Vec<u8>>,
    limit: usize,
}

impl BoundedCursor {
    fn new(limit: usize) -> Self {
        Self {
            inner: Cursor::new(Vec::new()),
            limit,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.inner.into_inner()
    }
}

impl Write for BoundedCursor {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let pos = usize::try_from(self.inner.position()).unwrap_or(usize::MAX);
        let end = pos.saturating_add(buf.len());
        if end > self.limit {
            return Err(io::Error::other(format!(
                "Workspace bundle ZIP exceeded the {} B compressed size cap",
                self.limit
            )));
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for BoundedCursor {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

fn is_symlink_open_error(err: &crate::neural::Error) -> bool {
    let Some(io_err) = err.downcast_ref::<io::Error>() else {
        return false;
    };
    #[cfg(unix)]
    if io_err.raw_os_error() == Some(libc::ELOOP) {
        return true;
    }
    #[cfg(not(unix))]
    if io_err.kind() == io::ErrorKind::PermissionDenied
        && io_err
            .to_string()
            .contains("symlinks and reparse points are not followed")
    {
        return true;
    }
    false
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    /// Named project-relative files or directories. Directories include all descendant regular files, including hidden files (excluding `__pycache__` subdirectories and sensitive credential/key files such as `.env`, `.pem`, `.key`, `.git/config`, `.aws/credentials` unless explicitly named). No globs.
    pub paths: Vec<String>,
    /// Exact paths or subtrees to leave out. Each must occur below a selection.
    #[serde(default)]
    pub exclude: Vec<String>,
}

fn check_path(name: &str) -> Result<()> {
    if !crate::files::canonical_relative_path(name)
        || name.split('/').any(|c| c.ends_with([' ', '.']))
    {
        return Err(failure(format!(
            "Use a canonical relative file or directory name, not {name:?}"
        )));
    }
    Ok(())
}

impl Bundle {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.paths.is_empty() {
            return Err(failure(
                "Choose files or named project directories for the ZIP",
            ));
        }
        for name in self.paths.iter().chain(&self.exclude) {
            check_path(name)?;
        }
        for name in &self.exclude {
            if !self.paths.iter().any(|p| Path::new(name).starts_with(p))
                || self.paths.iter().any(|p| Path::new(p).starts_with(name))
            {
                return Err(failure(format!(
                    "Exclude a member below a selected directory, not {name:?}"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Serialize)]
pub struct Member {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

pub struct Capture {
    pub bytes: Vec<u8>,
    pub members: Vec<Member>,
    pub excluded_sensitive_files: Vec<String>,
    pub(crate) skipped_symlinks: usize,
}

impl Capture {
    pub fn receipt(&self) -> serde_json::Value {
        let mut receipt = serde_json::json!({
            "members": self.members.len(),
            "bytes": self.bytes.len(),
            "format": "zip",
            "host_files_written": false,
            "issued": false,
        });
        if !self.excluded_sensitive_files.is_empty() {
            receipt["excluded_sensitive_files"] = serde_json::json!(&self.excluded_sensitive_files);
        }
        if self.skipped_symlinks > 0 {
            receipt["skipped_symlinks"] = serde_json::json!(self.skipped_symlinks);
        }
        receipt
    }
}

pub(crate) fn capture(
    root: &Path,
    input: Bundle,
    stopped: impl FnMut() -> bool,
) -> Result<Capture> {
    capture_with_limits(root, input, DEFAULT_BUNDLE_LIMITS, stopped)
}

fn capture_with_limits(
    root: &Path,
    input: Bundle,
    limits: BundleLimits,
    mut stopped: impl FnMut() -> bool,
) -> Result<Capture> {
    input.validate()?;
    let root = open_root_dir(root)?;
    let explicit_paths: BTreeSet<String> = input.paths.into_iter().collect();
    let mut pending = explicit_paths.clone();
    let mut exclusions: BTreeSet<String> = input.exclude.into_iter().collect();
    let mut excluded_sensitive = BTreeSet::new();
    let mut skipped_symlinks = 0usize;
    let mut total_uncompressed_bytes = 0u64;
    let mut members = Vec::new();
    let mut names = BTreeMap::new();
    let mut zip = zip::ZipWriter::new(BoundedCursor::new(limits.max_zip_bytes));
    let mut buffer = vec![0u8; 64 * 1024];
    let mut check = || {
        if stopped() {
            Err(failure("Bundle capture interrupted by control"))
        } else {
            Ok(())
        }
    };
    while let Some(name) = pending.pop_first() {
        check()?;
        if exclusions.remove(&name) {
            continue;
        }
        check_path(&name)?;
        let depth = name.split('/').count();
        if depth > limits.max_depth {
            return Err(failure(format!(
                "Bundle path {name:?} exceeds maximum directory depth of {}",
                limits.max_depth
            )));
        }
        let mut file = match open_relative(&root, Path::new(&name)) {
            Ok(file) => file,
            Err(err) if is_symlink_open_error(&err) => {
                if !explicit_paths.contains(&name) {
                    skipped_symlinks = skipped_symlinks.saturating_add(1);
                    continue;
                }
                return Err(failure(format!(
                    "Cannot capture {name:?}: symlinks are not followed in workspace bundles"
                )));
            }
            Err(err) => {
                return Err(failure(format!("Cannot capture {name:?}: {err}")));
            }
        };
        let metadata = file.metadata()?;
        if metadata.is_dir() {
            for entry in directory_entries(&file)? {
                check()?;
                let part = entry
                    .name
                    .into_string()
                    .map_err(|_| failure(format!("Non-UTF-8 member under {name:?}")))?;
                let child = format!("{name}/{part}");
                if (part.starts_with(".personas-tmp-") || part.starts_with(".personas-init-"))
                    && !explicit_paths.contains(&child)
                {
                    continue;
                }
                if entry.kind.is_symlink() && !explicit_paths.contains(&child) {
                    exclusions.remove(&child);
                    skipped_symlinks = skipped_symlinks.saturating_add(1);
                    continue;
                }
                if part == "__pycache__" && entry.kind.is_dir() {
                    let child_path = Path::new(&child);
                    exclusions.retain(|excluded| {
                        let excluded_path = Path::new(excluded);
                        if !excluded_path.starts_with(child_path) {
                            return true;
                        }
                        let covered_by_explicit = explicit_paths.iter().any(|p| {
                            let p = Path::new(p);
                            p.starts_with(child_path) && excluded_path.starts_with(p)
                        });
                        if covered_by_explicit {
                            return true;
                        }
                        excluded.as_str() != child.as_str()
                            && open_relative(&root, excluded_path).is_err()
                    });
                    continue;
                }
                if crate::secret_hygiene::is_sensitive_workspace_filename(&child)
                    && !explicit_paths.contains(&child)
                {
                    if exclusions.remove(&child) {
                        continue;
                    }
                    if entry.kind.is_dir() {
                        let child_path = Path::new(&child);
                        exclusions.retain(|excluded| {
                            let excluded_path = Path::new(excluded);
                            if !excluded_path.starts_with(child_path) {
                                return true;
                            }
                            let covered_by_explicit = explicit_paths.iter().any(|p| {
                                let p = Path::new(p);
                                p.starts_with(child_path) && excluded_path.starts_with(p)
                            });
                            if covered_by_explicit {
                                return true;
                            }
                            open_relative(&root, excluded_path).is_err()
                        });
                    }
                    excluded_sensitive.insert(child);
                    continue;
                }
                pending.insert(child);
            }
            continue;
        }
        if !metadata.is_file() {
            return Err(failure(format!("Not a regular file: {name:?}")));
        }
        if members.len() >= limits.max_files {
            return Err(failure(format!(
                "Workspace bundle exceeds maximum of {} files",
                limits.max_files
            )));
        }
        if metadata.len() > limits.max_single_file_bytes {
            return Err(failure(format!(
                "Bundle member {name:?} ({} bytes) exceeds the {} B single-file cap",
                metadata.len(),
                limits.max_single_file_bytes
            )));
        }
        if total_uncompressed_bytes.saturating_add(metadata.len())
            > limits.max_total_uncompressed_bytes
        {
            return Err(failure(format!(
                "Workspace bundle uncompressed size exceeds the {} B total cap",
                limits.max_total_uncompressed_bytes
            )));
        }
        // Independently selected leaves can have conflicting ancestor spellings.
        for ancestor in Path::new(&name)
            .ancestors()
            .filter_map(Path::to_str)
            .filter(|p| !p.is_empty())
        {
            let is_file = ancestor == name;
            let (previous, was_file) = names
                .entry(ancestor.to_lowercase())
                .or_insert_with(|| (ancestor.to_owned(), is_file));
            if previous != ancestor || *was_file != is_file {
                return Err(failure(format!(
                    "Conflicting ZIP paths {previous:?} and {ancestor:?}"
                )));
            }
        }
        #[cfg(unix)]
        let unix_mode = {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 != 0 {
                0o755
            } else {
                0o644
            }
        };
        #[cfg(not(unix))]
        let unix_mode = 0o644;
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default())
            .unix_permissions(unix_mode)
            .large_file(metadata.len() >= u32::MAX as u64);
        zip.start_file(&name, options)?;
        let mut hash = Sha256::new();
        let mut bytes = 0u64;
        loop {
            check()?;
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            bytes = bytes.saturating_add(n as u64);
            if bytes > limits.max_single_file_bytes {
                return Err(failure(format!(
                    "Bundle member {name:?} exceeded the {} B single-file cap while reading",
                    limits.max_single_file_bytes
                )));
            }
            total_uncompressed_bytes = total_uncompressed_bytes.saturating_add(n as u64);
            if total_uncompressed_bytes > limits.max_total_uncompressed_bytes {
                return Err(failure(format!(
                    "Workspace bundle uncompressed size exceeded the {} B total cap while reading",
                    limits.max_total_uncompressed_bytes
                )));
            }
            zip.write_all(&buffer[..n])?;
            hash.update(&buffer[..n]);
        }
        members.push(Member {
            path: name,
            bytes,
            sha256: hex::encode(hash.finalize()),
        });
    }
    if let Some(missing) = exclusions.first() {
        return Err(failure(format!(
            "Excluded path {missing:?} was not found in the selection"
        )));
    }
    let excluded_sensitive_files: Vec<String> = excluded_sensitive.into_iter().collect();
    if members.is_empty() {
        if !excluded_sensitive_files.is_empty() {
            return Err(failure(format!(
                "The selected tree has no non-sensitive regular files to capture (excluded sensitive files: {})",
                excluded_sensitive_files.join(", ")
            )));
        }
        return Err(failure("The selected tree has no regular files to capture"));
    }
    let bytes = zip.finish()?.into_inner();
    check()?;
    Ok(Capture {
        bytes,
        members,
        excluded_sensitive_files,
        skipped_symlinks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_skips_nested_symlinks_rejects_explicit_symlink_and_enforces_caps() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pkg = tmp.path().join("pkg");
        std::fs::create_dir_all(&pkg).expect("mkdir pkg");
        std::fs::write(pkg.join("a.txt"), "alpha").expect("write a");
        std::fs::write(pkg.join("b.txt"), "bravo").expect("write b");

        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside.txt");
            std::fs::write(&outside, "secret outside").expect("write outside");
            std::os::unix::fs::symlink(&outside, pkg.join("link.txt")).expect("symlink");

            // Directory bundle skips nested symlink cleanly instead of aborting on ELOOP.
            let cap = capture(
                tmp.path(),
                Bundle {
                    paths: vec!["pkg".to_owned()],
                    exclude: vec![],
                },
                || false,
            )
            .expect("directory bundle with nested symlink succeeds");
            assert_eq!(cap.skipped_symlinks, 1);
            assert_eq!(cap.members.len(), 2);
            assert_eq!(cap.receipt()["skipped_symlinks"], serde_json::json!(1));

            // Explicitly naming a symlink fails cleanly with a clear error.
            let explicit_err = capture(
                tmp.path(),
                Bundle {
                    paths: vec!["pkg/link.txt".to_owned()],
                    exclude: vec![],
                },
                || false,
            )
            .err()
            .expect("explicit symlink must be rejected")
            .to_string();
            assert!(
                explicit_err.contains("symlink"),
                "expected symlink error, got: {explicit_err}"
            );
        }

        // File-count cap enforced.
        let file_cap_err = capture_with_limits(
            tmp.path(),
            Bundle {
                paths: vec!["pkg".to_owned()],
                exclude: vec![],
            },
            BundleLimits {
                max_files: 1,
                ..DEFAULT_BUNDLE_LIMITS
            },
            || false,
        )
        .err()
        .expect("file count cap must trigger")
        .to_string();
        assert!(file_cap_err.contains("maximum of 1 files"), "{file_cap_err}");

        // Total uncompressed size cap enforced.
        let size_cap_err = capture_with_limits(
            tmp.path(),
            Bundle {
                paths: vec!["pkg".to_owned()],
                exclude: vec![],
            },
            BundleLimits {
                max_total_uncompressed_bytes: 8,
                ..DEFAULT_BUNDLE_LIMITS
            },
            || false,
        )
        .err()
        .expect("total uncompressed cap must trigger")
        .to_string();
        assert!(size_cap_err.contains("total cap"), "{size_cap_err}");

        // Depth cap enforced.
        let deep = pkg.join("d1").join("d2");
        std::fs::create_dir_all(&deep).expect("mkdir deep");
        std::fs::write(deep.join("leaf.txt"), "hi").expect("write leaf");
        let depth_err = capture_with_limits(
            tmp.path(),
            Bundle {
                paths: vec!["pkg".to_owned()],
                exclude: vec![],
            },
            BundleLimits {
                max_depth: 2,
                ..DEFAULT_BUNDLE_LIMITS
            },
            || false,
        )
        .err()
        .expect("depth cap must trigger")
        .to_string();
        assert!(depth_err.contains("maximum directory depth"), "{depth_err}");
    }
}
