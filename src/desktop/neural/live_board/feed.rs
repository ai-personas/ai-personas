//! Hold a place in one activity's timeline, independently of new arrivals,
//! with prepared-statement SQLite queries and a bounded content-addressed LRU
//! cache for immutable decoded event/object JSON payloads.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Hold {
    pub(super) at: i64,
    through: i64,
}

impl Hold {
    pub(super) fn new(at: i64, observed: i64) -> Self {
        Self {
            at,
            through: observed.max(at),
        }
    }

    /// Partition the filtered, ordered rows: visible / already recorded after
    /// our place / newly arrived. The counts are events, not decisions or runs.
    fn ends(self, matches: &[usize], events: &[Value]) -> (usize, usize) {
        let at_end = matches.partition_point(|&i| event_seq(&events[i]).unwrap_or(0) <= self.at);
        if self.through <= self.at {
            return (at_end, at_end);
        }
        let through_end = at_end
            + matches[at_end..]
                .partition_point(|&i| event_seq(&events[i]).unwrap_or(0) <= self.through);
        (at_end, through_end)
    }
}

impl Board {
    pub(super) fn follow_control(&mut self, ui: &mut Ui, events: &[Value], cursor: i64) -> usize {
        let first_seq = events.first().and_then(event_seq);
        if self.indexed != events.len() || self.first_seq != first_seq {
            self.index(events);
        }
        let latest = self.matches.len();
        let (end, seen) = self
            .hold
            .map_or((latest, latest), |h| h.ends(&self.matches, events));
        let (later, new) = (seen - end, latest - seen);
        let counts = match (later, new) {
            (0, 0) => String::new(),
            (0, n) => format!("{n} new"),
            (n, 0) => format!("{n} later"),
            (l, n) => format!("{l} later · {n} new"),
        };
        let paused = self.hold.is_some();
        // A number inside the toggle can truncate the distinction between
        // later and new. Let the existing wrapping toolbar lay out both.
        let label = if paused {
            "Return to latest"
        } else {
            "Pause feed"
        };
        let toggle = ui
            .add(
                egui::Button::new(RichText::new(label).small())
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selected(paused),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let toggle = if paused {
            toggle.on_hover_text(format!("Follow the latest again. In this filter: {later} later events were already recorded; {new} arrived since you held the feed."))
        } else {
            toggle.on_hover_text("Keep your place while new events arrive")
        };
        if toggle.clicked() {
            toggle.request_focus();
            if paused {
                self.hold = None;
                self.jump_to_latest = true;
                return latest;
            }
            self.hold = Some(Hold::new(cursor, cursor));
        }
        if !counts.is_empty() {
            ui.label(
                RichText::new(counts)
                    .small()
                    .color(theme::palette(ui).ink(theme::ACCENT)),
            );
        }
        if let (Some(hold), Some(&i)) = (self.hold, self.matches.get(end)) {
            if ui
                .small_button("Next event →")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Read the next event in this filter. Keep the feed held.")
                .clicked()
            {
                if let Some(next) = event_seq(&events[i]) {
                    self.hold = Some(Hold::new(next, hold.through));
                    self.expanded = Some(next);
                    self.jump_to_latest = true;
                    return end + 1;
                }
            }
        }
        end
    }
}

#[allow(dead_code)]
mod payload_cache {
    use rusqlite::{params, Connection, OptionalExtension};
    use serde_json::{json, Value};
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex, OnceLock};

    const MAX_CACHED_DIGESTS: usize = 2_048;
    const MAX_CACHED_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
    const MAX_SINGLE_OBJECT_BYTES: usize = 2 * 1024 * 1024;

    struct CachedPayload {
        value: Option<Arc<Value>>,
        approx_bytes: usize,
        generation: u64,
    }

    /// Bounded O(1)-amortized LRU cache keyed by immutable content-addressed
    /// SHA-256 object digest (`objects.digest`). Because `objects` rows are
    /// content-addressed, cached decoded JSON payloads never go stale.
    pub(in super::super) struct DigestPayloadCache {
        entries: HashMap<Arc<str>, CachedPayload>,
        lru: VecDeque<(Arc<str>, u64)>,
        total_bytes: usize,
        clock: u64,
        max_entries: usize,
        max_bytes: usize,
    }

    impl Default for DigestPayloadCache {
        fn default() -> Self {
            Self::with_limits(MAX_CACHED_DIGESTS, MAX_CACHED_PAYLOAD_BYTES)
        }
    }

    impl DigestPayloadCache {
        pub(in super::super) fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
            let cap = max_entries.max(1);
            Self {
                entries: HashMap::with_capacity(cap.min(256)),
                lru: VecDeque::with_capacity(cap.min(256)),
                total_bytes: 0,
                clock: 0,
                max_entries: cap,
                max_bytes: max_bytes.max(4096),
            }
        }

        fn next_generation(&mut self) -> u64 {
            self.clock = self.clock.wrapping_add(1);
            if self.clock == 0 {
                // Normalize generations on u64 wraparound.
                self.lru.clear();
                for (idx, (key, entry)) in self.entries.iter_mut().enumerate() {
                    let stamp = (idx as u64) + 1;
                    entry.generation = stamp;
                    self.lru.push_back((Arc::clone(key), stamp));
                }
                self.clock = (self.entries.len() as u64) + 1;
            }
            self.clock
        }

        fn compact_queue_if_needed(&mut self) {
            let threshold = self
                .entries
                .len()
                .saturating_mul(4)
                .max(self.max_entries.saturating_mul(2));
            if self.lru.len() <= threshold {
                return;
            }
            let entries = &self.entries;
            self.lru.retain(|(key, stamp)| {
                entries
                    .get(key.as_ref())
                    .is_some_and(|entry| entry.generation == *stamp)
            });
        }

        fn evict_to_budget(&mut self) {
            while self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
                let Some((oldest_key, queued_stamp)) = self.lru.pop_front() else {
                    self.entries.clear();
                    self.total_bytes = 0;
                    break;
                };
                let should_remove = self
                    .entries
                    .get(oldest_key.as_ref())
                    .is_some_and(|entry| entry.generation == queued_stamp);
                if should_remove {
                    if let Some(removed) = self.entries.remove(oldest_key.as_ref()) {
                        self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
                    }
                }
            }
            self.compact_queue_if_needed();
        }

        pub(in super::super) fn get(&mut self, digest: &str) -> Option<Option<Arc<Value>>> {
            let key = Arc::clone(self.entries.get_key_value(digest)?.0);
            let stamp = self.next_generation();
            let result = {
                let entry = self.entries.get_mut(digest)?;
                entry.generation = stamp;
                entry.value.clone()
            };
            self.lru.push_back((key, stamp));
            self.compact_queue_if_needed();
            Some(result)
        }

        pub(in super::super) fn insert(
            &mut self,
            digest: &str,
            value: Option<Arc<Value>>,
            raw_bytes_len: usize,
        ) {
            if raw_bytes_len > MAX_SINGLE_OBJECT_BYTES || raw_bytes_len > self.max_bytes {
                return;
            }
            let approx_bytes = raw_bytes_len.saturating_add(digest.len()).saturating_add(64);
            let stamp = self.next_generation();
            let key: Arc<str> = Arc::from(digest);
            if let Some(prev) = self.entries.insert(
                Arc::clone(&key),
                CachedPayload {
                    value,
                    approx_bytes,
                    generation: stamp,
                },
            ) {
                self.total_bytes = self.total_bytes.saturating_sub(prev.approx_bytes);
            }
            self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
            self.lru.push_back((key, stamp));
            self.evict_to_budget();
        }
    }

    fn global_digest_cache() -> &'static Mutex<DigestPayloadCache> {
        static CACHE: OnceLock<Mutex<DigestPayloadCache>> = OnceLock::new();
        CACHE.get_or_init(|| Mutex::new(DigestPayloadCache::default()))
    }

    /// Resolve and decode an immutable content-addressed JSON object from `objects`
    /// using `db.prepare_cached(...)` and the bounded global digest LRU cache.
    /// Zero-copy borrows the SQLite BLOB page slice on cache misses and skips all
    /// BLOB reads and `serde_json` parsing on cache hits.
    pub(in super::super) fn cached_object_payload(
        db: &Connection,
        digest: &str,
    ) -> rusqlite::Result<Option<Arc<Value>>> {
        if digest.is_empty() {
            return Ok(None);
        }
        {
            let mut cache = global_digest_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(hit) = cache.get(digest) {
                return Ok(hit);
            }
        }

        let mut stmt = db.prepare_cached("SELECT bytes FROM objects WHERE digest = ?1")?;
        let fetched: Option<(Option<Arc<Value>>, usize)> = stmt
            .query_row([digest], |row| {
                let blob = row.get_ref(0)?.as_blob()?;
                let parsed = serde_json::from_slice::<Value>(blob).ok().map(Arc::new);
                Ok((parsed, blob.len()))
            })
            .optional()?;

        let Some((parsed, byte_len)) = fetched else {
            return Ok(None);
        };

        let mut cache = global_digest_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(digest, parsed.clone(), byte_len);
        Ok(parsed)
    }

    /// Return the latest event sequence for `work` via `db.prepare_cached(...)`.
    pub(in super::super) fn load_latest_work_cursor_cached(
        db: &Connection,
        work: &str,
    ) -> rusqlite::Result<i64> {
        let mut stmt =
            db.prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM events WHERE work = ?1")?;
        stmt.query_row([work], |row| row.get(0))
    }

    /// Incremental activity feed loader backed by `db.prepare_cached(...)` and the
    /// bounded content-addressed digest LRU cache. Fetches lightweight `events`
    /// headers first so cached digests avoid reading multi-kilobyte `objects.bytes`
    /// BLOBs or re-running JSON deserialization during high-frequency live draft ticks.
    pub(in super::super) fn load_work_events_cached(
        db: &Connection,
        work: &str,
        after_seq: i64,
        limit: usize,
    ) -> rusqlite::Result<Vec<Value>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let raw_headers: Vec<(i64, String, String, String, String, String, Option<String>, i64)> = {
            let mut stmt = db.prepare_cached(
                "SELECT seq, work, actor, target, kind, digest, invocation, created
                 FROM events
                 WHERE work = ?1 AND seq > ?2
                 ORDER BY seq ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![work, after_seq, limit_i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut events = Vec::with_capacity(raw_headers.len());
        for (seq, work_id, actor, target, kind, digest, invocation, created) in raw_headers {
            let body = cached_object_payload(db, &digest)?
                .map(|arc| (*arc).clone())
                .unwrap_or(Value::Null);
            events.push(json!({
                "event": seq,
                "seq": seq,
                "work": work_id,
                "actor": actor,
                "target": target,
                "kind": kind,
                "digest": digest,
                "invocation": invocation,
                "created": created,
                "body": body,
            }));
        }
        Ok(events)
    }
}

#[allow(unused_imports)]
pub(super) use payload_cache::{
    cached_object_payload, load_latest_work_cursor_cached, load_work_events_cached,
    DigestPayloadCache,
};
