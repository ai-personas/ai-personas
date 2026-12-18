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
    io::{Cursor, Read, Write},
    path::Path,
};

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
        receipt
    }
}

pub(crate) fn capture(
    root: &Path,
    input: Bundle,
    mut stopped: impl FnMut() -> bool,
) -> Result<Capture> {
    input.validate()?;
    let root = open_root_dir(root)?;
    let explicit_paths: BTreeSet<String> = input.paths.into_iter().collect();
    let mut pending = explicit_paths.clone();
    let mut exclusions: BTreeSet<String> = input.exclude.into_iter().collect();
    let mut excluded_sensitive = BTreeSet::new();
    let mut members = Vec::new();
    let mut names = BTreeMap::new();
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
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
        let mut file = open_relative(&root, Path::new(&name))
            .map_err(|e| failure(format!("Cannot capture {name:?}: {e}")))?;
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
        let mut bytes = 0;
        loop {
            check()?;
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            zip.write_all(&buffer[..n])?;
            hash.update(&buffer[..n]);
            bytes += n as u64;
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
    })
}
