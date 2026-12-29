use super::{activity_title, inbox, s, BTreeMap, Value};
use std::{
    cmp::Reverse,
    fmt::Write,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

/// Process-global monotonic generation counter so reopening a workspace
/// in-process never collides with static `egui::Context::data` caches keyed by
/// `(root, home_index.generation)`.
static NEXT_HOME_INDEX_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_home_index_generation() -> u64 {
    NEXT_HOME_INDEX_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// A current self-declaration, not a persona membership or an outside-step claim.
/// Keep the operator's literal name; display search may fold it, identity must not.
#[derive(Clone)]
pub(super) struct HumanRole {
    pub operator: String,
    pub label: &'static str,
    pub note: String,
    pub reference: String,
}

#[derive(Clone)]
pub(super) struct Activity {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub phase: String,
    pub members: Vec<String>,
    pub roles: Vec<HumanRole>,
    pub deliveries: Vec<usize>,
}

/// Exact uniqueness tracker for broadcast delivery events.
/// Order-independent and idempotent: re-seeing the same `seq` keeps `Unique(seq)`,
/// while seeing any second distinct `seq` transitions permanently to `Multiple`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IssuedSeq {
    Unique(i64),
    Multiple,
}

impl IssuedSeq {
    fn record(&mut self, seq: i64) {
        if *self != Self::Unique(seq) {
            *self = Self::Multiple;
        }
    }

    fn unique(self) -> Option<i64> {
        match self {
            Self::Unique(seq) => Some(seq),
            Self::Multiple => None,
        }
    }
}

fn update_max(map: &mut BTreeMap<String, i64>, key: &str, seq: i64) {
    if let Some(existing) = map.get_mut(key) {
        *existing = (*existing).max(seq);
    } else {
        map.insert(key.to_owned(), seq);
    }
}

fn update_min(map: &mut BTreeMap<String, i64>, key: &str, seq: i64) {
    if let Some(existing) = map.get_mut(key) {
        *existing = (*existing).min(seq);
    } else {
        map.insert(key.to_owned(), seq);
    }
}

fn insert_sorted_unique(map: &mut BTreeMap<String, Vec<i64>>, key: &str, seq: i64) {
    if let Some(seqs) = map.get_mut(key) {
        match seqs.last() {
            Some(&last) if seq > last => seqs.push(seq),
            Some(&last) if seq == last => {}
            _ => {
                if let Err(pos) = seqs.binary_search(&seq) {
                    seqs.insert(pos, seq);
                }
            }
        }
    } else {
        map.insert(key.to_owned(), vec![seq]);
    }
}

fn write_handle(buf: &mut String, record: &Value) {
    buf.clear();
    let r = &record["reference"];
    let _ = write!(buf, "{}:{}@{}", s(r, "kind"), s(r, "id"), r["revision"]);
}

/// Index the committed snapshot once. Repainting a streaming call only reads
/// these lists and the small changing set of active calls and tool effects.
#[derive(Clone, Default)]
pub(super) struct Index {
    pub generation: u64,
    pub latest_asset_receipt: i64,
    pub activities: Vec<Activity>,
    pub participations: BTreeMap<String, Vec<usize>>,
    pub requests: Vec<usize>,
    pub deliveries: Vec<usize>,
    pub persona_labels: BTreeMap<String, String>,
    positions: BTreeMap<String, usize>,
    last_event: BTreeMap<String, i64>,
    tool_results: BTreeMap<String, BTreeMap<String, i64>>,
    issued: BTreeMap<String, IssuedSeq>,
    receiving_checks: BTreeMap<String, Vec<i64>>,
    request_events: BTreeMap<String, i64>,
    request_origins: BTreeMap<String, i64>,
    decision_requests: BTreeMap<String, Vec<i64>>,
}

/// Off-thread builder that maintains an incremental, order-independent `Index`
/// on the monitor thread and publishes `Arc<Index>` snapshots to the UI.
#[derive(Default)]
pub(super) struct Builder {
    inner: Index,
}

impl Builder {
    pub(super) fn build(
        &mut self,
        status: &Value,
        older_events: &[Value],
        newer_events: &[Value],
        work_agg: Option<&BTreeMap<String, (usize, i64, i64)>>,
    ) -> Arc<Index> {
        if let Some(agg) = work_agg {
            self.inner.seed_work_events(agg);
        }
        self.inner
            .refresh_with_older(status, older_events, newer_events);
        Arc::new(self.inner.clone())
    }
}

impl Index {
    pub(super) fn delivery_issue(&self, reference: &str) -> Option<i64> {
        self.issued.get(reference).and_then(|s| s.unique())
    }

    pub(super) fn receiving_checks(&self, delivery: &str) -> &[i64] {
        self.receiving_checks.get(delivery).map(Vec::as_slice).unwrap_or_default()
    }

    pub(super) fn request_event(&self, reference: &str) -> Option<i64> {
        self.request_events.get(reference).copied()
    }

    pub(super) fn request_origin(&self, reference: &str) -> Option<i64> {
        self.request_origins.get(reference).copied()
    }

    pub(super) fn decision_requests(&self, work: &str) -> &[i64] {
        self.decision_requests.get(work).map(Vec::as_slice).unwrap_or_default()
    }

    pub(super) fn latest_event(&self, work: &str) -> Option<i64> {
        self.last_event.get(work).copied()
    }

    pub(super) fn latest_tool_event(&self, work: &str, person: &str) -> Option<i64> {
        self.tool_results.get(work)?.get(person).copied()
    }

    pub fn activity(&self, id: &str) -> Option<&Activity> {
        self.activities.get(*self.positions.get(id)?)
    }

    pub fn persona_label<'a>(&'a self, id: &'a str) -> &'a str {
        self.persona_labels
            .get(id)
            .map(String::as_str)
            .unwrap_or(id)
    }

    /// Order-independent seeding of per-work latest event sequence from SQLite
    /// `(count, max_seq, max_created)` aggregates so Phase-0 activity ordering
    /// is accurate from the very first frame.
    pub(super) fn seed_work_events(&mut self, work_agg: &BTreeMap<String, (usize, i64, i64)>) {
        for (work, &(count, max_seq, _max_created)) in work_agg {
            if count == 0 {
                continue;
            }
            update_max(&mut self.last_event, work, max_seq);
        }
    }

    pub(super) fn refresh_with_older(
        &mut self,
        status: &Value,
        older_events: &[Value],
        newer_events: &[Value],
    ) {
        self.generation = next_home_index_generation();
        self.ingest_events(older_events);
        self.ingest_events(newer_events);
        self.rebuild_status_tables(status);
    }

    fn ingest_events(&mut self, events: &[Value]) {
        for event in events {
            let (Some(work), Some(seq)) = (event["work"].as_str(), event["event"].as_i64()) else {
                continue;
            };
            update_max(&mut self.last_event, work, seq);
            let body = &event["body"];
            let kind = s(event, "kind");
            match kind {
                "tool_result" => {
                    // Synchronous operation receipts declare whether the decision
                    // initialized the persona. External effects require an ordinary
                    // decision and keep their effect ID instead of that flag.
                    if body["context"] == "complete"
                        && (body["bootstrap"] == false
                            || (body["bootstrap"].is_null() && body["effect"].is_string()))
                        && event["actor"] == event["target"]
                        && event["invocation"].is_string()
                        && body["tool"].is_string()
                        && event["tool_outcome"]["result"].is_string()
                    {
                        if let Some(person) = event["actor"].as_str() {
                            if let Some(by_person) = self.tool_results.get_mut(work) {
                                update_max(by_person, person, seq);
                            } else {
                                let mut by_person = BTreeMap::new();
                                by_person.insert(person.to_owned(), seq);
                                self.tool_results.insert(work.to_owned(), by_person);
                            }
                        }
                    }
                    if matches!(
                        body["tool"].as_str(),
                        Some("asset.save" | "asset.register" | "asset.import" | "asset.organize")
                    ) {
                        self.latest_asset_receipt = self.latest_asset_receipt.max(seq);
                    }
                }
                "delivery" if event["target"] == "*" => {
                    if let Some(reference) = body["reference"].as_str() {
                        if let Some(slot) = self.issued.get_mut(reference) {
                            slot.record(seq);
                        } else {
                            self.issued
                                .insert(reference.to_owned(), IssuedSeq::Unique(seq));
                        }
                    }
                }
                "explicit_resume" if event["invocation"].is_null() => {
                    insert_sorted_unique(&mut self.decision_requests, work, seq);
                }
                "delivery_check" => {
                    if let Some(reference) = body["delivery"].as_str() {
                        insert_sorted_unique(&mut self.receiving_checks, reference, seq);
                    }
                }
                "human_request" | "human_request_packet" if event["target"] == "user" => {
                    if let Some(reference) = body["reference"].as_str() {
                        update_min(&mut self.request_origins, reference, seq);
                    }
                }
                _ => {}
            }
            if let Some(reference) = body["human_request"].as_str().or_else(|| {
                body["reference"]
                    .as_str()
                    .filter(|r| r.starts_with("human_request:"))
            }) {
                update_max(&mut self.request_events, reference, seq);
            }
        }
    }

    fn rebuild_status_tables(&mut self, status: &Value) {
        let rows = |key: &str| status[key].as_array().map(Vec::as_slice).unwrap_or(&[]);
        self.persona_labels.clear();
        for persona in rows("personas") {
            let body = &persona["body"];
            let id = s(body, "id");
            if id.is_empty() || self.persona_labels.contains_key(id) {
                continue;
            }
            let label = body["label"]
                .as_str()
                .filter(|label| !label.trim().is_empty())
                .unwrap_or(id);
            self.persona_labels.insert(id.to_owned(), label.to_owned());
        }
        let parts = rows("participation");
        self.participations.clear();
        let mut members = BTreeMap::<&str, Vec<String>>::new();
        for (index, part) in parts.iter().enumerate() {
            let body = &part["body"];
            let (person, work) = (s(body, "persona"), s(body, "work"));
            if let Some(list) = self.participations.get_mut(person) {
                list.push(index);
            } else {
                self.participations.insert(person.to_owned(), vec![index]);
            }
            members.entry(work).or_default().push(person.to_owned());
        }
        for list in self.participations.values_mut() {
            list.sort_by_cached_key(|&i| Reverse(parts[i]["write_order"].as_i64()));
        }
        let mut handle_buf = String::with_capacity(64);
        let requests = rows("human_requests");
        let mut request_keys: Vec<(usize, Option<i64>, Option<i64>)> = requests
            .iter()
            .enumerate()
            .filter_map(|(i, r)| {
                let body = &r["body"];
                if !matches!(s(body, "state"), "open" | "in_progress") {
                    return None;
                }
                write_handle(&mut handle_buf, r);
                Some((
                    i,
                    body["updated"].as_i64(),
                    self.request_events.get(handle_buf.as_str()).copied(),
                ))
            })
            .collect();
        request_keys.sort_by_key(|&(_, updated, event)| Reverse((updated, event)));
        self.requests.clear();
        self.requests
            .extend(request_keys.into_iter().map(|(i, _, _)| i));

        let deliveries = rows("deliveries");
        let mut delivery_keys: Vec<(usize, Option<i64>)> = deliveries
            .iter()
            .enumerate()
            .map(|(i, d)| {
                write_handle(&mut handle_buf, d);
                (i, self.delivery_issue(handle_buf.as_str()))
            })
            .collect();
        delivery_keys.sort_by_key(|&(_, seq)| Reverse(seq));
        self.deliveries.clear();
        self.deliveries
            .extend(delivery_keys.into_iter().map(|(i, _)| i));

        let mut by_work = BTreeMap::<&str, Vec<usize>>::new();
        for &i in &self.deliveries {
            by_work
                .entry(s(&deliveries[i]["body"], "work"))
                .or_default()
                .push(i);
        }
        let mut roles = BTreeMap::<&str, Vec<HumanRole>>::new();
        for record in rows("human_task_roles") {
            let b = &record["body"];
            if b["state"] != "active" {
                continue;
            }
            let label = match b["role"].as_str() {
                Some("owner") => "Task owner",
                Some("contributor") => "Contributor",
                _ => continue,
            };
            roles.entry(s(b, "work")).or_default().push(HumanRole {
                operator: s(b, "operator").into(),
                label,
                note: s(b, "note").into(),
                reference: inbox::handle(record),
            });
        }
        self.activities = rows("work")
            .iter()
            .map(|r| {
                let body = &r["body"];
                let id = s(body, "id");
                let mut people = roles.remove(id).unwrap_or_default();
                if body["phase"] != "open" || body["kind"] == "social" {
                    people.clear();
                }
                people.sort_by(|a, b| {
                    (a.label != "Task owner", &a.operator)
                        .cmp(&(b.label != "Task owner", &b.operator))
                });
                Activity {
                    id: id.into(),
                    roles: people,
                    deliveries: by_work.remove(id).unwrap_or_default(),
                    title: activity_title(body).into(),
                    kind: body["kind"].as_str().unwrap_or("task").into(),
                    phase: s(body, "phase").into(),
                    members: members.remove(id).unwrap_or_default(),
                }
            })
            .collect();
        self.activities
            .sort_by_cached_key(|row| Reverse(self.last_event.get(&row.id).copied()));
        self.positions.clear();
        for (i, row) in self.activities.iter().enumerate() {
            self.positions.insert(row.id.clone(), i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generation_is_strictly_monotonic_across_reopened_builders() {
        let status = json!({});
        let mut first_open = Builder::default();
        let g1 = first_open.build(&status, &[], &[], None).generation;
        let g2 = first_open.build(&status, &[], &[], None).generation;

        // Reopening a workspace creates a fresh Builder::default(); its generation
        // must never reset to 0/1 and collide with prior static egui cache keys.
        let mut reopened = Builder::default();
        let g3 = reopened.build(&status, &[], &[], None).generation;
        let g4 = reopened.build(&status, &[], &[], None).generation;

        assert!(g1 > 0);
        assert!(g1 < g2);
        assert!(g2 < g3);
        assert!(g3 < g4);
    }

    #[test]
    fn issued_seq_is_idempotent_and_marks_multiple_order_independently() {
        let mut seq = IssuedSeq::Unique(42);
        seq.record(42);
        assert_eq!(seq.unique(), Some(42));
        seq.record(99);
        assert_eq!(seq.unique(), None);
        seq.record(42);
        assert_eq!(seq.unique(), None);
    }
}
