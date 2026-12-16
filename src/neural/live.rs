//! Optional, ephemeral observations for local Studio windows.
//! A progress file is never part of an archive, decision, prompt or wake event.
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Serialize, Deserialize)]
pub struct ReplyDraft {
    pub text: String,
    pub truncated: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Progress {
    pub stream_bytes: u64,
    pub observed_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    invocation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_draft: Option<ReplyDraft>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_preview: Option<String>,
}

fn address(root: &Path, call: &str) -> PathBuf {
    root.join(format!(
        ".stream-{}",
        crate::store::sha256_bytes(call.as_bytes())
    ))
}

#[cfg(not(unix))]
fn lock_address(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

pub fn read(root: &Path, call: &str) -> Option<Progress> {
    let path = address(root, call);
    let file = File::open(&path).ok()?;
    let mut progress: Progress = serde_json::from_reader(&file).ok()?;
    #[cfg(unix)]
    let owned = session::locked_by_owner(&file).unwrap_or(false);
    #[cfg(not(unix))]
    let owned = File::open(lock_address(&path))
        .ok()
        .and_then(|lock| session::locked_by_owner(&lock).ok())
        .unwrap_or(false);
    if (progress.reply_draft.is_some() || progress.live_preview.is_some())
        && (progress.invocation.as_deref() != Some(call) || !owned)
    {
        progress.reply_draft = None;
        progress.live_preview = None;
    }
    Some(progress)
}

pub(super) fn remove(root: &Path, call: &str) {
    let path = address(root, call);
    let _ = std::fs::remove_file(&path);
    #[cfg(not(unix))]
    let _ = std::fs::remove_file(lock_address(&path));
}

mod message_receipt;
pub use message_receipt::{inspect as message_receipt, participation_terms, rejected_decision};
pub(super) use message_receipt::{operator_answer, roster_publication};
mod session;
pub(crate) use session::{finish_requested, request_finish, SessionOwner};
pub use session::{observe_runner, RunScope, RunnerObservation, RunnerSession};

const BYTE_ONLY_PUBLISH_INTERVAL: Duration = Duration::from_millis(150);

pub(super) struct Publisher {
    path: PathBuf,
    invocation: String,
    published: Progress,
    revision: u64,
    preview_revision: u64,
    last: Option<Instant>,
    // A reader may display a draft or live preview only while this process holds its exact inode.
    owner: Option<File>,
}

impl Publisher {
    pub fn new(root: &Path, call: &str) -> Self {
        Self {
            path: address(root, call),
            invocation: call.to_owned(),
            published: Progress::default(),
            revision: 0,
            preview_revision: 0,
            last: None,
            owner: None,
        }
    }

    pub fn observe(&mut self, cancellation: &crate::provider::Cancellation) {
        let bytes = cancellation.stream_bytes();
        let reply_change = cancellation.public_reply_since(self.revision);
        let preview_change = cancellation.live_preview_since(self.preview_revision);
        let bytes_changed = bytes > self.published.stream_bytes;
        let draft_changed = match &reply_change {
            Some((_, next)) => {
                next.as_ref().map(|(text, truncated)| (text.as_str(), *truncated))
                    != self
                        .published
                        .reply_draft
                        .as_ref()
                        .map(|d| (d.text.as_str(), d.truncated))
            }
            None => false,
        };
        let preview_changed = match &preview_change {
            Some((_, next)) => next.as_deref() != self.published.live_preview.as_deref(),
            None => false,
        };
        if !draft_changed && !preview_changed {
            if let Some((rev, _)) = reply_change {
                self.revision = rev;
            }
            if let Some((prev_rev, _)) = preview_change {
                self.preview_revision = prev_rev;
            }
            if !bytes_changed
                || self
                    .last
                    .is_some_and(|at| at.elapsed() < BYTE_ONLY_PUBLISH_INTERVAL)
            {
                return;
            }
        }
        let (revision, draft) = match reply_change {
            Some((revision, draft)) => (
                revision,
                draft.map(|(text, truncated)| ReplyDraft { text, truncated }),
            ),
            None => (self.revision, self.published.reply_draft.clone()),
        };
        let (preview_revision, live_preview) = match preview_change {
            Some((preview_revision, preview)) => (preview_revision, preview),
            None => (self.preview_revision, self.published.live_preview.clone()),
        };
        let has_live_text = draft.is_some() || live_preview.is_some();
        if !has_live_text {
            // Withdraw even if a replacement file cannot be written.
            self.owner = None;
        }
        self.last = Some(Instant::now());
        let progress = Progress {
            stream_bytes: bytes,
            observed_at: if bytes_changed {
                super::now()
            } else {
                self.published.observed_at
            },
            invocation: has_live_text.then(|| self.invocation.clone()),
            reply_draft: draft,
            live_preview,
        };
        // An unavailable display must never interrupt an authorized call.
        #[cfg(unix)]
        if let Ok(mut file) = tempfile::NamedTempFile::new_in(self.path.parent().unwrap()) {
            use std::os::fd::AsRawFd;
            if has_live_text
                && unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
            {
                return;
            }
            if serde_json::to_writer(&mut file, &progress).is_ok() {
                if let Ok(published) = file.persist(&self.path) {
                    self.owner = has_live_text.then_some(published);
                    self.published = progress;
                    self.revision = revision;
                    self.preview_revision = preview_revision;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let mut acquired_lock = None;
            if has_live_text && self.owner.is_none() {
                let Ok(f) = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(lock_address(&self.path))
                else {
                    return;
                };
                if !crate::platform::try_lock_exclusive(&f).unwrap_or(false) {
                    return;
                }
                acquired_lock = Some(f);
            }
            if let Ok(mut file) = tempfile::NamedTempFile::new_in(self.path.parent().unwrap()) {
                if serde_json::to_writer(&mut file, &progress).is_ok()
                    && file.persist(&self.path).is_ok()
                {
                    if has_live_text {
                        if let Some(f) = acquired_lock {
                            self.owner = Some(f);
                        }
                    } else {
                        self.owner = None;
                    }
                    self.published = progress;
                    self.revision = revision;
                    self.preview_revision = preview_revision;
                }
            }
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.owner = None;
        let _ = std::fs::remove_file(&self.path);
        #[cfg(not(unix))]
        let _ = std::fs::remove_file(lock_address(&self.path));
    }
}
