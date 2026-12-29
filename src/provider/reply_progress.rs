//! An opt-in observer sees only the parser's short public reply excerpt. The
//! decision carrier and all parsing state stay inside the dispatching collector.
use super::public_reply::PublicReply;
use std::{
    fmt,
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct State {
    bound: bool,
    closed: bool,
    revision: u64,
    reply: Option<(String, bool)>,
}

pub(super) struct ReplyProgress {
    invocation: String,
    state: Mutex<State>,
}

impl fmt::Debug for ReplyProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReplyProgress")
    }
}

impl ReplyProgress {
    pub(super) fn new(invocation: &str) -> Self {
        Self {
            invocation: invocation.to_owned(),
            state: Mutex::default(),
        }
    }

    pub(super) fn bind(self: &Arc<Self>, invocation: &str, effort: &str) -> Option<Projection> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if invocation != self.invocation || state.bound || state.closed {
            return None;
        }
        state.bound = true;
        Some(Projection {
            observer: Arc::clone(self),
            expected_effort: effort.to_owned(),
            item: None,
            dirty: false,
        })
    }

    pub(super) fn since(&self, revision: u64) -> Option<(u64, Option<(String, bool)>)> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (state.revision != revision).then(|| (state.revision, state.reply.clone()))
    }

    fn publish(&self, reply: Option<(&str, bool)>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || state.reply.as_ref().map(|(s, t)| (s.as_str(), *t)) == reply {
            return;
        }
        match (&mut state.reply, reply) {
            (Some((buf, trunc)), Some((s, t))) => {
                buf.clear();
                buf.push_str(s);
                *trunc = t;
            }
            (slot, next) => {
                *slot = next.map(|(s, t)| (s.to_owned(), t));
            }
        }
        state.revision = state.revision.wrapping_add(1);
    }

    pub(super) fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        if state.reply.take().is_some() {
            state.revision = state.revision.wrapping_add(1);
        }
    }
}

struct ItemPrefix {
    index: usize,
    bytes: usize,
    head: [u8; 16],
    head_len: u8,
    tail: [u8; 16],
    tail_len: u8,
    finished: bool,
    parser: PublicReply,
}

impl ItemPrefix {
    fn new(index: usize, invocation: &str) -> Self {
        Self {
            index,
            bytes: 0,
            head: [0; 16],
            head_len: 0,
            tail: [0; 16],
            tail_len: 0,
            finished: false,
            parser: PublicReply::new(invocation),
        }
    }

    fn matches_prefix(&self, text: &str) -> bool {
        if self.bytes == 0 {
            return true;
        }
        if text.len() < self.bytes || !text.is_char_boundary(self.bytes) {
            return false;
        }
        let raw = text.as_bytes();
        let head_len = usize::from(self.head_len);
        let tail_len = usize::from(self.tail_len);
        raw.get(..head_len) == Some(&self.head[..head_len])
            && raw.get(self.bytes - tail_len..self.bytes) == Some(&self.tail[..tail_len])
    }

    fn record_snapshot(&mut self, text: &str) {
        let raw = text.as_bytes();
        let head_len = raw.len().min(self.head.len());
        self.head[..head_len].copy_from_slice(&raw[..head_len]);
        self.head_len = head_len as u8;
        let tail_len = raw.len().min(self.tail.len());
        self.tail[..tail_len].copy_from_slice(&raw[raw.len() - tail_len..]);
        self.tail_len = tail_len as u8;
        self.bytes = raw.len();
    }
}

pub(super) struct Projection {
    observer: Arc<ReplyProgress>,
    pub(super) expected_effort: String,
    item: Option<ItemPrefix>,
    dirty: bool,
}

impl Projection {
    pub(super) fn has_active_reply(&self) -> bool {
        self.item
            .as_ref()
            .is_some_and(|item| item.parser.current().is_some())
    }

    pub(super) fn unbind_item_buffered(&mut self) {
        if self.item.take().is_some() {
            self.dirty = true;
        }
    }

    pub(super) fn observe_item_buffered(&mut self, index: usize, text: &str, complete: bool) {
        let needs_reset = self
            .item
            .as_ref()
            .is_none_or(|item| item.index != index || !item.matches_prefix(text));
        if needs_reset {
            self.unbind_item_buffered();
            self.item = Some(ItemPrefix::new(index, &self.observer.invocation));
        }
        let item = self
            .item
            .get_or_insert_with(|| ItemPrefix::new(index, &self.observer.invocation));
        let mut changed = false;
        if let Some(delta) = text.get(item.bytes..).filter(|d| !d.is_empty()) {
            changed = item.parser.push(delta);
            item.record_snapshot(text);
        }
        if complete && !item.finished {
            changed |= item.parser.finish();
            item.finished = true;
        }
        if changed {
            self.dirty = true;
        }
    }

    pub(super) fn flush(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let current = self.item.as_ref().and_then(|item| item.parser.current());
        self.observer.publish(current);
    }

    pub(super) fn terminal(&mut self, text: &str) {
        // A completed response can be the first snapshot that authoritatively
        // resolves the carrier. Validate it even if no incremental item qualified.
        self.dirty = false;
        let mut parser = PublicReply::new(&self.observer.invocation);
        parser.push(text);
        parser.finish();
        self.observer.publish(parser.current());
    }
}

impl Drop for Projection {
    fn drop(&mut self) {
        self.observer.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observe_item_buffered_handles_utf8_boundary_mismatch_without_panic() {
        let progress = Arc::new(ReplyProgress::new("inv-utf8"));
        let mut proj = progress.bind("inv-utf8", "medium").expect("bind");

        // Snapshot 1 ends at a byte offset (46) that lands inside a 4-byte emoji in Snapshot 2.
        let snap1 = r#"{"version":5,"invocation":"inv-utf8","reply":"abcde"}"#;
        let prefix_before_emoji = r#"{"version":5,"invocation":"inv-utf8","reply":"abcd"#;
        // Pick an exact prefix length inside the 4-byte emoji '🚀' (bytes len..len+4).
        let snap1_short = &snap1[..prefix_before_emoji.len() + 1]; // ends mid-emoji in snap2
        let snap2 = format!("{prefix_before_emoji}🚀 world\"}}");
        assert!(
            !snap2.is_char_boundary(snap1_short.len()),
            "test setup must place previous byte offset inside multi-byte UTF-8 sequence"
        );

        proj.observe_item_buffered(0, snap1_short, false);
        proj.flush();
        let (rev1, reply1) = progress.since(0).expect("first publish");
        assert_eq!(reply1, Some(("abcde".to_owned(), false)));

        // Non-monotonic replacement where previous byte offset is NOT a UTF-8 char boundary
        // must cleanly reset and parse snap2 without panicking.
        proj.observe_item_buffered(0, &snap2, true);
        proj.flush();
        let (rev2, reply2) = progress.since(rev1).expect("second publish");
        assert_eq!(reply2, Some(("abcd🚀 world".to_owned(), false)));

        // Shorter replacement with invalid JSON withdraws the preview cleanly.
        proj.observe_item_buffered(0, "{broken", false);
        proj.flush();
        let (_, reply3) = progress.since(rev2).expect("withdraw publish");
        assert_eq!(reply3, None);
    }

    #[test]
    fn observe_item_buffered_monotonic_decision_v5_append_and_distinct_index_switch() {
        let progress = Arc::new(ReplyProgress::new("inv-v5"));
        let mut proj = progress.bind("inv-v5", "low").expect("bind");

        let part1 = r#"{"version":5,"invocation":"inv-v5","reply":"Café "#;
        let full = r#"{"version":5,"invocation":"inv-v5","reply":"Café résumé"}"#;
        proj.observe_item_buffered(0, part1, false);
        proj.flush();
        let (rev1, r1) = progress.since(0).expect("rev1");
        assert_eq!(r1, Some(("Café ".to_owned(), false)));

        proj.observe_item_buffered(0, full, true);
        proj.flush();
        let (rev2, r2) = progress.since(rev1).expect("rev2");
        assert_eq!(r2, Some(("Café résumé".to_owned(), false)));

        // Switching to a distinct item index resets cleanly.
        let other = r#"{"version":5,"invocation":"inv-v5","reply":"From tool"}"#;
        proj.observe_item_buffered(1, other, true);
        proj.flush();
        let (_, r3) = progress.since(rev2).expect("rev3");
        assert_eq!(r3, Some(("From tool".to_owned(), false)));
    }
}
