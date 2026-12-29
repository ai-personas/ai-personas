use super::*;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Person,
    TaskRole,
    Activity,
    Event,
    Request,
    Delivery,
    File,
}

impl Kind {
    // Events are an exact lookup, not another catalogue to list or scan.
    pub const FILTERS: [Self; 6] = [
        Self::Person,
        Self::Activity,
        Self::TaskRole,
        Self::Request,
        Self::Delivery,
        Self::File,
    ];

    pub fn filter_index(self) -> Option<usize> {
        match self {
            Self::Person => Some(0),
            Self::Activity => Some(1),
            Self::TaskRole => Some(2),
            Self::Request => Some(3),
            Self::Delivery => Some(4),
            Self::File => Some(5),
            Self::Event => None,
        }
    }

    pub fn filter(self) -> &'static str {
        match self {
            Self::Person => "Personas",
            Self::TaskRole => "Task roles",
            Self::Activity => "Activities",
            Self::Event => "Event",
            Self::Request => "Requests",
            Self::Delivery => "Deliveries",
            Self::File => "Files",
        }
    }

    fn filter_folded(self) -> &'static str {
        match self {
            Self::Person => "personas",
            Self::TaskRole => "task roles",
            Self::Activity => "activities",
            Self::Event => "event",
            Self::Request => "requests",
            Self::Delivery => "deliveries",
            Self::File => "files",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::Person => "PERSONA",
            Self::TaskRole => "ROLE",
            Self::Activity => "ACTIVITY",
            Self::Event => "EVENT",
            Self::Request => "REQUEST",
            Self::Delivery => "DELIVERY",
            Self::File => "FILE",
        }
    }

    pub fn icon(self) -> Icon {
        match self {
            Self::Person | Self::TaskRole => Icon::People,
            Self::Activity | Self::Event => Icon::Activity,
            Self::Request => Icon::Questions,
            Self::Delivery => Icon::Folder,
            Self::File => Icon::Files,
        }
    }

    pub fn accent(self) -> Color32 {
        match self {
            Self::Person => theme::ACCENT,
            Self::TaskRole => Color32::from_rgb(232, 178, 94),
            Self::Activity => theme::BLUE,
            Self::Event => PURPLE,
            Self::Request => Color32::from_rgb(237, 133, 130),
            Self::Delivery => theme::GREEN,
            Self::File => TEAL,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MatchReason {
    Filename,
    Title,
    Reference,
    Member,
    Cue,
    Activity,
    Detail,
}

impl MatchReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Filename => "FILENAME",
            Self::Title => "TITLE",
            Self::Reference => "REF",
            Self::Member => "MEMBER",
            Self::Cue => "CUE",
            Self::Activity => "BRIEF",
            Self::Detail => "DETAIL",
        }
    }

    pub fn accent(self) -> Color32 {
        match self {
            Self::Filename => TEAL,
            Self::Title => theme::ACCENT,
            Self::Reference => PURPLE,
            Self::Member => theme::GREEN,
            Self::Cue => Color32::from_rgb(232, 178, 94),
            Self::Activity => theme::BLUE,
            Self::Detail => Color32::from_rgb(160, 166, 172),
        }
    }
}

pub(super) struct Entry {
    pub kind: Kind,
    pub reference: String,
    pub work: String,
    pub title: String,
    pub subtitle: String,
    pub actor: String,
    pub badge: String,
    pub members: Vec<String>,
    title_folded: String,
    subtitle_folded: String,
    reference_folded: String,
    members_folded: String,
    cues_folded: String,
    search: String,
}

impl Entry {
    #[allow(clippy::too_many_arguments)]
    fn new(
        kind: Kind,
        reference: &str,
        work: &str,
        title: &str,
        subtitle: String,
        actor: &str,
        badge: String,
        members: Vec<String>,
        members_extra: &str,
        cues_extra: &str,
    ) -> Self {
        let title_folded = title.to_lowercase();
        let subtitle_folded = subtitle.to_lowercase();
        let reference_folded = reference.to_lowercase();
        let members_folded = members_extra.to_lowercase();
        let cues_folded = cues_extra.to_lowercase();
        let filter_folded = kind.filter_folded();
        let mut search = String::with_capacity(
            filter_folded.len()
                + title_folded.len()
                + subtitle_folded.len()
                + reference_folded.len()
                + work.len()
                + actor.len()
                + badge.len()
                + members_folded.len()
                + cues_folded.len()
                + 8,
        );
        search.push_str(filter_folded);
        search.push('\n');
        search.push_str(&title_folded);
        search.push('\n');
        search.push_str(&subtitle_folded);
        search.push('\n');
        search.push_str(&reference_folded);
        search.push('\n');
        push_lowercase(&mut search, work);
        search.push('\n');
        push_lowercase(&mut search, actor);
        search.push('\n');
        push_lowercase(&mut search, &badge);
        search.push('\n');
        search.push_str(&members_folded);
        search.push('\n');
        search.push_str(&cues_folded);
        Self {
            kind,
            reference: reference.into(),
            work: work.into(),
            title: title.into(),
            subtitle,
            actor: actor.into(),
            badge,
            members,
            title_folded,
            subtitle_folded,
            reference_folded,
            members_folded,
            cues_folded,
            search,
        }
    }
}

struct EarlierFile {
    path: String,
    work: String,
    recorded_by: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CatalogStamp {
    status_loaded: bool,
    assets_len: usize,
    deliveries_len: usize,
    requests_len: usize,
    works_len: usize,
    personas_len: usize,
    roles_len: usize,
    members_total: usize,
    earlier_len: usize,
    latest_asset_receipt: i64,
    latest_asset_retire_seq: i64,
    meta_revisions: u64,
}

impl CatalogStamp {
    fn capture(app: &App, earlier_len: usize, latest_asset_retire_seq: i64) -> Self {
        let rev_sum = |key: &str| -> u64 {
            app.records(key).iter().fold(0u64, |acc, r| {
                acc.wrapping_add(r["reference"]["revision"].as_u64().unwrap_or(0))
            })
        };
        let request_updates = app.records("human_requests").iter().fold(0u64, |acc, r| {
            acc.wrapping_add(r["body"]["updated"].as_i64().unwrap_or(0) as u64)
        });
        let meta_revisions = rev_sum("human_requests")
            .wrapping_add(request_updates)
            .wrapping_add(rev_sum("deliveries"))
            .wrapping_add(rev_sum("work"))
            .wrapping_add(rev_sum("personas"))
            .wrapping_add(rev_sum("human_task_roles"));
        let members_total = app
            .home_index
            .activities
            .iter()
            .map(|a| a.members.len())
            .sum();
        Self {
            status_loaded: !app.snapshot.status.is_null(),
            assets_len: app.snapshot.assets.len(),
            deliveries_len: app.home_index.deliveries.len(),
            requests_len: app.records("human_requests").len(),
            works_len: app.home_index.activities.len(),
            personas_len: app.records("personas").len(),
            roles_len: app.records("human_task_roles").len(),
            members_total,
            earlier_len,
            latest_asset_receipt: app.home_index.latest_asset_receipt,
            latest_asset_retire_seq,
            meta_revisions,
        }
    }
}

#[derive(Default)]
pub(super) struct Index {
    pub generation: Option<u64>,
    pub entries: Vec<Entry>,
    activity_titles: HashMap<String, String>,
    persona_ids: HashSet<String>,
    events_seen: usize,
    events_first_seq: Option<i64>,
    latest_asset_retire_seq: i64,
    catalog_stamp: Option<CatalogStamp>,
    earlier: BTreeMap<String, EarlierFile>,
}

impl Index {
    pub fn clear_and_shrink(&mut self) {
        self.generation = None;
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.activity_titles.clear();
        self.activity_titles.shrink_to_fit();
        self.persona_ids.clear();
        self.persona_ids.shrink_to_fit();
        self.events_seen = 0;
        self.events_first_seq = None;
        self.latest_asset_retire_seq = 0;
        self.catalog_stamp = None;
        self.earlier.clear();
    }

    #[cfg(test)]
    pub(super) fn seed_for_test(&mut self, count: usize) {
        self.generation = Some(7);
        self.entries.clear();
        self.entries.reserve(count);
        for i in 0..count {
            self.entries.push(Entry::new(
                Kind::File,
                &format!("asset:doc-{i}@1"),
                "work-1",
                &format!("Document {i}.md"),
                "Retained file".into(),
                "alice",
                "MD".into(),
                vec!["alice".into()],
                "alice",
                "cue",
            ));
        }
        self.activity_titles
            .insert("work-1".into(), "activity one".into());
        self.persona_ids.insert("alice".into());
        self.events_seen = count;
    }

    pub fn is_persona(&self, id: &str) -> bool {
        !id.is_empty() && self.persona_ids.contains(id)
    }

    pub fn may_refresh(&self, app: &App) -> bool {
        self.generation != Some(app.home_index.generation)
            || app.events.len() != self.events_seen
            || app.events.first().and_then(event_seq) != self.events_first_seq
    }

    pub fn refresh(&mut self, app: &App) -> bool {
        let current_first_seq = app.events.first().and_then(event_seq);
        let events_changed = app.events.len() != self.events_seen
            || current_first_seq != self.events_first_seq;
        let gen_changed = self.generation != Some(app.home_index.generation);
        if !gen_changed && !events_changed {
            return false;
        }
        self.generation = Some(app.home_index.generation);

        // If Phase-2 historical backfill prepended older events (or the timeline reset),
        // rescan from index 0 so earlier `file_reference` events are automatically indexed.
        if current_first_seq != self.events_first_seq || app.events.len() < self.events_seen {
            if app.events.len() < self.events_seen {
                self.earlier.clear();
                self.latest_asset_retire_seq = 0;
            }
            self.events_seen = 0;
        }
        // Only committed and resolved file operations receive this projection.
        // Read each one once even if live calls keep refreshing the workspace.
        for e in &app.events[self.events_seen..] {
            let outcome = &e["tool_outcome"];
            if let (Some(reference), Some(path)) = (
                outcome["file_reference"].as_str(),
                outcome["file_path"].as_str(),
            ) {
                if !path.is_empty() && reference.starts_with("asset:") {
                    self.earlier
                        .entry(reference.into())
                        .or_insert_with(|| EarlierFile {
                            path: path.into(),
                            work: s(e, "work").into(),
                            recorded_by: s(e, "actor").into(),
                        });
                }
            }
            if e["kind"] == "tool_result" && e["body"]["tool"] == "asset.retire" {
                if let Some(seq) = event_seq(e) {
                    self.latest_asset_retire_seq = self.latest_asset_retire_seq.max(seq);
                }
            }
        }
        self.events_seen = app.events.len();
        self.events_first_seq = current_first_seq;

        let stamp = CatalogStamp::capture(app, self.earlier.len(), self.latest_asset_retire_seq);
        if self.catalog_stamp == Some(stamp) {
            return false;
        }
        self.catalog_stamp = Some(stamp);

        self.activity_titles.clear();
        self.activity_titles.reserve(app.home_index.activities.len());
        for a in &app.home_index.activities {
            self.activity_titles.insert(a.id.clone(), a.title.to_lowercase());
        }
        let mut files: HashMap<&str, &str> = HashMap::with_capacity(app.snapshot.assets.len());
        for a in &app.snapshot.assets {
            files.insert(s(a, "reference"), s(&a["body"], "path"));
        }
        let file_names = |body: &Value| {
            body["artifacts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|r| files.get(r).copied().unwrap_or(r))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let requests = app.records("human_requests");
        let personas = app.records("personas");
        self.entries.clear();
        let estimated = requests.len()
            + personas.len()
            + app.home_index.deliveries.len()
            + app.home_index.activities.len()
            + app.snapshot.assets.len()
            + self.earlier.len();
        if self.entries.capacity() < estimated {
            self.entries.reserve(estimated - self.entries.len());
        }
        let rows = &mut self.entries;
        let mut request_rows = requests
            .iter()
            .map(|r| {
                let body = &r["body"];
                let requester = s(body, "requester");
                let author = app.label(requester);
                let state = s(body, "state");
                let phase_label = inbox::phase(state).0;
                let subtitle = format!("Human request  ·  {phase_label}  ·  From {author}");
                let subtitle = match (state, body["claimed_by"].as_str()) {
                    ("in_progress", Some(holder)) => format!("{subtitle}  ·  Held by {holder}"),
                    _ => subtitle,
                };
                let member_files = file_names(body);
                let cues = format!(
                    "{}\n{}\n{}",
                    s(body, "action"),
                    s(body, "return_requested"),
                    s(&body["field_packet"], "instructions"),
                );
                let entry = Entry::new(
                    Kind::Request,
                    &inbox::handle(r),
                    s(body, "work"),
                    s(body, "title"),
                    subtitle,
                    requester,
                    phase_label.to_ascii_uppercase(),
                    Vec::new(),
                    &member_files,
                    &cues,
                );
                (
                    !matches!(state, "open" | "in_progress"),
                    std::cmp::Reverse(body["updated"].as_i64()),
                    entry,
                )
            })
            .collect::<Vec<_>>();
        request_rows.sort_by_key(|(closed, updated, _)| (*closed, *updated));
        let mut requests = request_rows.into_iter().peekable();
        while requests.peek().is_some_and(|(closed, _, _)| !closed) {
            if let Some((_, _, entry)) = requests.next() {
                rows.push(entry);
            }
        }
        self.persona_ids.clear();
        self.persona_ids.reserve(personas.len());
        for r in personas {
            let body = &r["body"];
            let id = s(body, "id");
            if !id.is_empty() {
                self.persona_ids.insert(id.to_owned());
            }
            let author = s(body, "seed_author");
            let epoch_tag = body["epoch"]
                .as_u64()
                .filter(|&e| e > 0)
                .map(|e| format!("E{e}"))
                .unwrap_or_default();
            let subtitle = if author.is_empty() {
                "Persona".into()
            } else {
                format!("Persona  ·  Starting profile by {author}")
            };
            rows.push(Entry::new(
                Kind::Person,
                id,
                "",
                app.label(id),
                subtitle,
                id,
                epoch_tag,
                Vec::new(),
                "",
                "",
            ));
        }
        for &i in &app.home_index.deliveries {
            let r = &app.records("deliveries")[i];
            let body = &r["body"];
            let owner = s(body, "owner");
            let author = app.label(owner);
            let count = body["artifacts"].as_array().map_or(0, Vec::len);
            let count_text = counted(count as u64, "file", "files");
            let subtitle = format!("Delivery  ·  By {author}  ·  {count_text}");
            let member_files = file_names(body);
            rows.push(Entry::new(
                Kind::Delivery,
                &inbox::handle(r),
                s(body, "work"),
                s(body, "title"),
                subtitle,
                owner,
                count_text,
                Vec::new(),
                &member_files,
                s(body, "supported_use"),
            ));
        }
        for activity in &app.home_index.activities {
            let mut names = activity
                .members
                .iter()
                .map(|id| app.label(id).to_owned())
                .collect::<Vec<_>>();
            for role in &activity.roles {
                let label = format!("{} · {}", role.operator, role.label);
                rows.push(Entry::new(
                    Kind::TaskRole,
                    &role.reference,
                    &activity.id,
                    &label,
                    format!("Human role  ·  {}", activity.title),
                    "",
                    "HUMAN ROLE".to_owned(),
                    Vec::new(),
                    "",
                    &role.note,
                ));
                names.push(label);
            }
            let names = names.join(", ");
            let (kind_label, kind_badge) = if activity.kind == "social" {
                ("Conversation", "CONVERSATION")
            } else {
                ("Activity", "ACTIVITY")
            };
            let subtitle = if names.is_empty() {
                kind_label.into()
            } else {
                format!("{kind_label}  ·  {names}")
            };
            let persona_members: Vec<String> = activity
                .members
                .iter()
                .filter(|id| self.persona_ids.contains(id.as_str()))
                .take(3)
                .cloned()
                .collect();
            rows.push(Entry::new(
                Kind::Activity,
                &activity.id,
                &activity.id,
                &activity.title,
                subtitle,
                "",
                kind_badge.to_owned(),
                persona_members,
                &names,
                &activity.phase,
            ));
        }
        for asset in &app.snapshot.assets {
            let body = &asset["body"];
            let reference = s(asset, "reference");
            let (state, state_badge) = if body["retired"] == true {
                ("Retired", "RETIRED")
            } else if asset["current"] == true {
                ("Current", "")
            } else {
                ("Earlier edition", "EARLIER")
            };
            let author_id = body["last_content_author"]
                .as_str()
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| s(body, "owner"));
            let mut subtitle = format!("File  ·  {}  ·  {state}", edition(reference));
            if !author_id.is_empty() {
                subtitle.push_str("  ·  By ");
                subtitle.push_str(app.label(author_id));
            }
            let path = files[reference];
            let cues_text = if body["cues"].is_null() {
                s(asset, "media").to_owned()
            } else {
                format!("{}\n{}", body["cues"], s(asset, "media"))
            };
            rows.push(Entry::new(
                Kind::File,
                reference,
                s(body, "work"),
                if path.is_empty() { reference } else { path },
                subtitle,
                author_id,
                state_badge.to_owned(),
                Vec::new(),
                "",
                &cues_text,
            ));
        }
        for (reference, file) in &self.earlier {
            if files.contains_key(reference.as_str()) {
                continue;
            }
            let subtitle = format!(
                "File  ·  {}  ·  Earlier edition  ·  Recorded by {}",
                edition(reference),
                app.label(&file.recorded_by)
            );
            rows.push(Entry::new(
                Kind::File,
                reference,
                &file.work,
                &file.path,
                subtitle,
                &file.recorded_by,
                "EARLIER".to_owned(),
                Vec::new(),
                "",
                "",
            ));
        }
        rows.extend(requests.map(|(_, _, entry)| entry));
        true
    }

    fn matches_query(&self, e: &Entry, query: &str, tokens: &[&str], exact: bool) -> bool {
        if exact {
            e.reference_folded == query
        } else if tokens.is_empty() {
            true
        } else {
            let mut activity: Option<Option<&str>> = None;
            tokens.iter().all(|t| {
                e.search.contains(t)
                    || (!e.work.is_empty()
                        && activity
                            .get_or_insert_with(|| {
                                self.activity_titles.get(&e.work).map(String::as_str)
                            })
                            .is_some_and(|a| a.contains(t)))
            })
        }
    }

    pub fn search_and_counts(
        &self,
        query: &str,
        kind: Option<Kind>,
    ) -> (usize, [usize; 6], Vec<usize>) {
        let query = query.trim().to_lowercase();
        let tokens: Vec<&str> = query.split_whitespace().collect();
        let exact = is_exact_reference(&query, &tokens);
        let rank_hits = !tokens.is_empty() && !exact;
        let mut total = 0usize;
        let mut counts = [0usize; 6];
        let mut buckets: [Vec<usize>; 4] = Default::default();
        let mut plain_hits: Vec<usize> = Vec::new();
        for (i, e) in self.entries.iter().enumerate() {
            if !self.matches_query(e, &query, &tokens, exact) {
                continue;
            }
            total += 1;
            if let Some(pos) = e.kind.filter_index() {
                counts[pos] += 1;
            }
            if kind.is_none_or(|k| k == e.kind) {
                if rank_hits {
                    let rank = title_rank(&e.title_folded, &query, &tokens);
                    buckets[rank as usize].push(i);
                } else {
                    plain_hits.push(i);
                }
            }
        }
        let hits = if rank_hits {
            flatten_buckets(buckets)
        } else {
            plain_hits
        };
        (total, counts, hits)
    }

    pub fn match_reason(
        &self,
        entry_idx: usize,
        tokens: &[&str],
        exact: bool,
    ) -> Option<MatchReason> {
        if tokens.is_empty() {
            return None;
        }
        let e = self.entries.get(entry_idx)?;
        if exact {
            return Some(MatchReason::Reference);
        }
        if tokens.iter().all(|t| e.title_folded.contains(t)) {
            return Some(if e.kind == Kind::File {
                MatchReason::Filename
            } else {
                MatchReason::Title
            });
        }
        if !e.members_folded.is_empty() && tokens.iter().all(|t| e.members_folded.contains(t)) {
            return Some(MatchReason::Member);
        }
        if !e.cues_folded.is_empty() && tokens.iter().all(|t| e.cues_folded.contains(t)) {
            return Some(MatchReason::Cue);
        }
        if tokens.iter().all(|t| e.reference_folded.contains(t)) {
            return Some(MatchReason::Reference);
        }
        let activity = (!e.work.is_empty())
            .then(|| self.activity_titles.get(&e.work))
            .flatten();
        if activity.is_some_and(|a| tokens.iter().all(|t| a.contains(t))) {
            return Some(MatchReason::Activity);
        }
        if tokens.iter().all(|t| e.subtitle_folded.contains(t)) {
            return Some(MatchReason::Detail);
        }
        // Multi-token hit spanning fields: report the specific non-title field that matched.
        if tokens
            .iter()
            .any(|t| !e.title_folded.contains(t) && e.members_folded.contains(t))
        {
            Some(MatchReason::Member)
        } else if tokens
            .iter()
            .any(|t| !e.title_folded.contains(t) && e.cues_folded.contains(t))
        {
            Some(MatchReason::Cue)
        } else if tokens
            .iter()
            .any(|t| !e.title_folded.contains(t) && e.reference_folded.contains(t))
        {
            Some(MatchReason::Reference)
        } else if activity
            .is_some_and(|a| tokens.iter().any(|t| !e.title_folded.contains(t) && a.contains(t)))
        {
            Some(MatchReason::Activity)
        } else if e.kind == Kind::File && tokens.iter().any(|t| e.title_folded.contains(t)) {
            Some(MatchReason::Filename)
        } else {
            Some(MatchReason::Detail)
        }
    }

    pub fn search(&self, query: &str, kind: Option<Kind>) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        let tokens: Vec<&str> = query.split_whitespace().collect();
        let exact = is_exact_reference(&query, &tokens);
        let rank_hits = !tokens.is_empty() && !exact;
        if !rank_hits {
            return self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| kind.is_none_or(|k| k == e.kind))
                .filter(|(_, e)| self.matches_query(e, &query, &tokens, exact))
                .map(|(i, _)| i)
                .collect();
        }
        let mut buckets: [Vec<usize>; 4] = Default::default();
        for (i, e) in self.entries.iter().enumerate() {
            if kind.is_some_and(|k| k != e.kind) {
                continue;
            }
            if !self.matches_query(e, &query, &tokens, exact) {
                continue;
            }
            let rank = title_rank(&e.title_folded, &query, &tokens);
            buckets[rank as usize].push(i);
        }
        flatten_buckets(buckets)
    }
}

fn event_seq(event: &Value) -> Option<i64> {
    event["event"].as_i64().or_else(|| event["seq"].as_i64())
}

fn push_lowercase(out: &mut String, text: &str) {
    if text.bytes().all(|b| !b.is_ascii_uppercase() && b < 0x80) {
        out.push_str(text);
    } else if text.is_ascii() {
        for b in text.bytes() {
            out.push(b.to_ascii_lowercase() as char);
        }
    } else {
        for ch in text.chars() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
}

fn title_rank(title_folded: &str, query: &str, tokens: &[&str]) -> u8 {
    if title_folded == query {
        0
    } else if title_folded.starts_with(query) {
        1
    } else if tokens.iter().all(|t| title_folded.contains(t)) {
        2
    } else {
        3
    }
}

fn flatten_buckets(buckets: [Vec<usize>; 4]) -> Vec<usize> {
    let len: usize = buckets.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(len);
    for bucket in buckets {
        out.extend(bucket);
    }
    out
}

pub(super) fn is_exact_reference(query: &str, tokens: &[&str]) -> bool {
    tokens.len() == 1
        && query.split_once(':').is_some_and(|(kind, id)| {
            matches!(
                kind,
                "asset" | "delivery" | "human_request" | "human_task_role"
            ) && id
                .rsplit_once('@')
                .is_some_and(|(id, n)| !id.is_empty() && n.parse::<u64>().is_ok())
        })
}

fn edition(reference: &str) -> String {
    reference.rsplit_once('@').map_or_else(
        || "Edition unavailable".into(),
        |(_, n)| format!("Revision {n}"),
    )
}
