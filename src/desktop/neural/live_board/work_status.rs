//! Keep a chosen continuation, a matching wake and actual execution distinct.
use super::*;

pub(in crate::desktop::neural) fn peer_wakes<'a>(
    c: &'a Value,
    label: impl Fn(&'a str) -> &'a str + 'a,
) -> impl Iterator<Item = String> + 'a {
    c["on_peer_settled"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|reference| format!("peer waits or stops after {reference}"))
        .chain(c["on_peer_publication"].as_array().into_iter().flatten().filter_map(move |watch| {
            let kind = match watch["kind"].as_str()? {
                "delivery" => "public delivery",
                "package_review" => "public finding",
                _ => return None,
            };
            let id = watch["peer"].as_str()?;
            let name = label(id);
            Some(if name == id {
                format!("{kind} from {id}")
            } else {
                format!("{kind} from {name} ({id})")
            })
        }))
}

pub(in crate::desktop::neural) fn wake_event_name(event: &str) -> String {
    if event.contains(':') {
        event.to_owned()
    } else {
        event.replace('_', " ")
    }
}

pub(in crate::desktop::neural) fn wake_labels<'a>(
    c: &'a Value,
    label: impl Fn(&'a str) -> &'a str + 'a,
) -> Vec<String> {
    c["on_events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(wake_event_name)
        .chain(peer_wakes(c, label))
        .collect()
}

pub(super) fn current_wait(b: &Value) -> bool {
    b["continuation"]["kind"] == "wait"
        && b["declined"] != true
        && b["departure"].is_null()
        && b["closed_by_activity"].is_null()
        && b["pending_resume"].is_null()
}

pub(super) fn current_stop(b: &Value) -> bool {
    b["continuation"]["kind"] == "stop"
        && b["declined"] != true
        && b["departure"].is_null()
        && b["closed_by_activity"].is_null()
        && b["pending_resume"].is_null()
}

enum Source {
    Event(i64),
    Edition(String),
}

const WORK_STATUS_CACHE_ID: &str = "live-board-work-status-cache";

struct TurnShare {
    person: String,
    name: String,
    turns: usize,
    hue: Color32,
    state: String,
}

struct WorkStatusCache {
    root: PathBuf,
    work: String,
    home_generation: u64,
    snapshot_generation: u64,
    decisions_generation: u64,
    first_decision_inv: String,
    last_decision_inv: String,
    active_len: usize,
    has_work: bool,
    open: bool,
    part_indices: Vec<usize>,
    waits_count: usize,
    stopped_count: usize,
    matched: usize,
    checked: usize,
    deciding: usize,
    deciding_all: usize,
    withdrawn_count: usize,
    unfinished_indices: Vec<usize>,
    qualified_indices: Vec<usize>,
    open_request_indices: Vec<usize>,
    paused_controls: Vec<(String, String, String, bool)>,
    complete_unreviewed_deliveries: usize,
    turn_shares: Vec<TurnShare>,
    total_turns: usize,
}

// The match and the participation come from one read transaction. Don't open
// an older cached timeline row as its witness if the index no longer agrees.
fn match_source(ui: &mut Ui, app: &App, record: &Value) -> Option<Source> {
    let source = &record["wake_check"]["source"];
    let part = &record["body"];
    match s(source, "kind") {
        "inbox" | "peer_publication" => {
            let seq = source["event"].as_i64()?;
            let envelope = record["wake_check"]["entry"].as_object()?;
            let entry = app.events.binary_search_by_key(&seq, |e| e["event"].as_i64().unwrap_or(-1)).ok()
                .map(|i| &app.events[i]).filter(|e| e["work"] == part["work"] && envelope.iter().all(|(k,v)| e.get(k) == Some(v)));
            let Some(e) = entry else {
                ui.small("Matching event unavailable in this timeline.");
                return None;
            };
            let label = if source["kind"] == "peer_publication" { "Public issue" }
                else if message_receipt::is_peer_message(e) { "Peer message" } else { "Inbox event" };
            ui.link(format!("{label} #{seq} ↗")).on_hover_text(app.event_heading(e)).clicked().then_some(Source::Event(seq))
        }
        "outside_step" | "peer_choice" => {
            let reference = source["reference"].as_str()?;
            let label = if source["kind"] == "outside_step" { "Outside step" } else { "Peer choice" };
            let (_, rev) = reference.rsplit_once('@')?;
            ui.link(format!("{label} · rev {rev} ↗")).on_hover_text(reference).clicked().then(|| Source::Edition(reference.into()))
        }
        _ => None,
    }
}

impl App {
    fn work_status_cache(&self, ctx: &egui::Context) -> Arc<WorkStatusCache> {
        let cache_id = egui::Id::new(WORK_STATUS_CACHE_ID);
        let home_generation = self.home_index.generation;
        let snapshot_generation = self.snapshot_generation;
        let decisions_generation = self.decisions_generation;
        let first_decision_inv = self
            .character_decisions
            .first()
            .map_or("", |d| s(d, "invocation"));
        let last_decision_inv = self
            .character_decisions
            .last()
            .map_or("", |d| s(d, "invocation"));
        let active_len = self.snapshot.active.len();
        if let Some(cached) = ctx.data(|d| d.get_temp::<Arc<WorkStatusCache>>(cache_id)) {
            if cached.root == self.root
                && cached.work == self.work
                && cached.home_generation == home_generation
                && cached.snapshot_generation == snapshot_generation
                && cached.decisions_generation == decisions_generation
                && cached.first_decision_inv == first_decision_inv
                && cached.last_decision_inv == last_decision_inv
                && cached.active_len == active_len
            {
                return cached;
            }
        }
        let work_rec = self
            .records("work")
            .iter()
            .find(|r| r["body"]["id"] == self.work);
        let Some(work) = work_rec else {
            let empty = Arc::new(WorkStatusCache {
                root: self.root.clone(),
                work: self.work.clone(),
                home_generation,
                snapshot_generation,
                decisions_generation,
                first_decision_inv: first_decision_inv.to_owned(),
                last_decision_inv: last_decision_inv.to_owned(),
                active_len,
                has_work: false,
                open: false,
                part_indices: Vec::new(),
                waits_count: 0,
                stopped_count: 0,
                matched: 0,
                checked: 0,
                deciding: 0,
                deciding_all: 0,
                withdrawn_count: 0,
                unfinished_indices: Vec::new(),
                qualified_indices: Vec::new(),
                open_request_indices: Vec::new(),
                paused_controls: Vec::new(),
                complete_unreviewed_deliveries: 0,
                turn_shares: Vec::new(),
                total_turns: 0,
            });
            ctx.data_mut(|d| d.insert_temp(cache_id, Arc::clone(&empty)));
            return empty;
        };
        let open = work["body"]["phase"] == "open";
        let participation = self.records("participation");
        let mut part_indices = Vec::new();
        let mut waits_count = 0usize;
        let mut stopped_count = 0usize;
        let mut matched = 0usize;
        let mut checked = 0usize;
        let mut deciding = 0usize;
        let mut turn_counts: BTreeMap<String, usize> = BTreeMap::new();
        for (idx, r) in participation.iter().enumerate() {
            if r["body"]["work"] != self.work {
                continue;
            }
            part_indices.push(idx);
            let body = &r["body"];
            let pid = s(body, "persona");
            if !pid.is_empty() && !turn_counts.contains_key(pid) {
                turn_counts.insert(pid.to_owned(), 0);
            }
            if open && current_wait(body) {
                waits_count += 1;
                if r["wake_check"]["matched"] == true {
                    matched += 1;
                }
                if r["wake_check"]["matched"].is_boolean() {
                    checked += 1;
                }
                if self.snapshot.active.iter().any(|call| {
                    call["work"] == self.work
                        && call["actor"] == body["persona"]
                        && call["stage"] == "ordinary"
                }) {
                    deciding += 1;
                }
            } else if open && current_stop(body) {
                stopped_count += 1;
            }
        }
        let deciding_all = self
            .snapshot
            .active
            .iter()
            .filter(|call| call["work"] == self.work && call["stage"] == "ordinary")
            .count();
        let ownership = &self.snapshot.status["outcome_ownership"];
        let mut withdrawn_count = 0usize;
        let mut unfinished_indices = Vec::new();
        let mut qualified_indices = Vec::new();
        for (idx, r) in self.records("outcomes").iter().enumerate() {
            if r["body"]["work"] != self.work {
                continue;
            }
            if r["body"]["state"] == "withdrawn"
                || ownership[&inbox::handle(r)]["state"] == "withdrawn"
            {
                withdrawn_count += 1;
                continue;
            }
            if r["body"]["state"] != "claimed_complete" {
                unfinished_indices.push(idx);
            } else if r["body"]["remaining"]
                .as_array()
                .is_some_and(|v| !v.is_empty())
            {
                qualified_indices.push(idx);
            }
        }
        let open_request_indices: Vec<usize> = self
            .records("human_requests")
            .iter()
            .enumerate()
            .filter_map(|(idx, r)| {
                (r["body"]["work"] == self.work
                    && matches!(s(&r["body"], "state"), "open" | "in_progress"))
                .then_some(idx)
            })
            .collect();
        for d in &self.character_decisions {
            if d["work"] == self.work {
                let actor = s(d, "actor");
                if !actor.is_empty() {
                    if let Some(count) = turn_counts.get_mut(actor) {
                        *count += 1;
                    } else {
                        turn_counts.insert(actor.to_owned(), 1);
                    }
                }
            }
        }
        let work_scope = format!("work:{}", self.work);
        let paused_controls: Vec<(String, String, String, bool)> = self
            .records("controls")
            .iter()
            .filter(|c| {
                if c["state"] == "running" {
                    return false;
                }
                let scope = s(c, "scope");
                !scope.starts_with("job:")
                    && (scope == "global"
                        || scope == "admission"
                        || scope == work_scope
                        || scope
                            .strip_prefix("persona:")
                            .is_some_and(|pid| turn_counts.contains_key(pid)))
            })
            .map(|c| {
                let scope = s(c, "scope");
                let is_canceled = s(c, "state") == "canceled";
                let state_word = if is_canceled { "canceled" } else { "paused" };
                let label = if scope == "global" {
                    format!("All scheduling {state_word}")
                } else if scope == "admission" {
                    if is_canceled {
                        "New calls canceled".to_owned()
                    } else {
                        "Draining (new calls paused)".to_owned()
                    }
                } else if let Some(pid) = scope.strip_prefix("persona:") {
                    format!("{} {state_word}", self.label(pid))
                } else if scope == work_scope {
                    format!("Activity scheduling {state_word}")
                } else {
                    format!("{} {}", scope.replace(':', " "), s(c, "state"))
                };
                let reason = c["last_failed_call"]["summary"]
                    .as_str()
                    .unwrap_or(s(c, "reason"))
                    .trim()
                    .to_owned();
                (scope.to_owned(), label, reason, is_canceled)
            })
            .collect();
        let reviews = &self.snapshot.status["delivery_reviews"];
        let complete_unreviewed_deliveries = self
            .records("deliveries")
            .iter()
            .filter(|d| {
                let b = &d["body"];
                if b["work"] != self.work
                    || !matches!(s(b, "scope"), "complete" | "claimed_complete")
                {
                    return false;
                }
                let href = inbox::handle(d);
                let rev = &reviews[&href];
                rev["decision_count"].as_u64().unwrap_or(0) == 0
                    && rev["accepted"].as_bool().is_none()
            })
            .count();
        let mut total_turns = 0usize;
        let mut turn_shares: Vec<TurnShare> = turn_counts
            .into_iter()
            .map(|(person, turns)| {
                total_turns += turns;
                TurnShare {
                    name: self.label(&person).to_owned(),
                    hue: self.color(&person),
                    state: self.persona_state_in(&person, &self.work),
                    person,
                    turns,
                }
            })
            .collect();
        turn_shares.sort_by_cached_key(|t| (std::cmp::Reverse(t.turns), t.name.to_lowercase()));
        let built = Arc::new(WorkStatusCache {
            root: self.root.clone(),
            work: self.work.clone(),
            home_generation,
            snapshot_generation,
            decisions_generation,
            first_decision_inv: first_decision_inv.to_owned(),
            last_decision_inv: last_decision_inv.to_owned(),
            active_len,
            has_work: true,
            open,
            part_indices,
            waits_count,
            stopped_count,
            matched,
            checked,
            deciding,
            deciding_all,
            withdrawn_count,
            unfinished_indices,
            qualified_indices,
            open_request_indices,
            paused_controls,
            complete_unreviewed_deliveries,
            turn_shares,
            total_turns,
        });
        ctx.data_mut(|d| d.insert_temp(cache_id, Arc::clone(&built)));
        built
    }

    pub(super) fn activity_work_status(&mut self, ui: &mut Ui) {
        let cache = self.work_status_cache(ui.ctx());
        if !cache.has_work {
            ui.weak("No activity selected.");
            return;
        }
        let open = cache.open;
        let parts_len = cache.part_indices.len();
        let waits_len = cache.waits_count;
        let stopped_len = cache.stopped_count;
        let matched = cache.matched;
        let checked = cache.checked;
        let deciding = cache.deciding;
        let deciding_all = cache.deciding_all;
        let withdrawn_count = cache.withdrawn_count;
        let unfinished_len = cache.unfinished_indices.len();
        let qualified_len = cache.qualified_indices.len();
        let requests_len = cache.open_request_indices.len();
        let paused_len = cache.paused_controls.len();
        let complete_unreviewed_len = cache.complete_unreviewed_deliveries;
        let needs_you_len = requests_len + paused_len + complete_unreviewed_len;
        let turn_shares = cache.turn_shares.as_slice();
        let total_turns = cache.total_turns;
        let (mut request, mut choice, mut inspect, mut receipt) = (None, None, None, None);
        let mut source = None;
        let mut open_person: Option<String> = None;
        let mut resume_scope: Option<String> = None;
        let mut resume_all = false;
        let now = ai_personas::neural::now();
        let scroll_rect = ui.available_rect_before_wrap().intersect(ui.clip_rect());
        let scroll_h = scroll_rect.height().max(80.0_f32);
        let p_outer = theme::palette(ui);
        let dark_outer = ui.visuals().dark_mode;
        let nudge_id = ui.id().with(("work-status-nudge", &self.work));
        ui.scope(|ui| {
        ui.visuals_mut().clip_rect_margin = 0.0_f32;
        ui.set_clip_rect(scroll_rect);
        let mut status_scroll = egui::ScrollArea::vertical()
            .id_salt(("work-status", &self.work))
            .max_height(scroll_h)
            .auto_shrink([false, false]);
        if let Some(off) = ui.ctx().data_mut(|d| d.remove_temp::<f32>(nudge_id)) {
            status_scroll = status_scroll.vertical_scroll_offset(off);
        }
        let scroll_out = status_scroll.show(ui, |ui| {
            let content_inner_w = (ui.available_width() - 10.0_f32).max(160.0_f32);
            egui::Frame::new()
                .inner_margin(egui::Margin {
                    left: 0,
                    right: 10,
                    top: 0,
                    bottom: 8,
                })
                .show(ui, |ui| {
            ui.set_width(content_inner_w);
            ui.set_max_width(content_inner_w);
            let p = theme::palette(ui);
            let has_canceled = cache.paused_controls.iter().any(|(_, _, _, c)| *c);
            let headline: String = if !open {
                "Activity ended".into()
            } else if paused_len > 0 && waits_len == 0 {
                if has_canceled {
                    counted(
                        paused_len as u64,
                        "scheduling hold canceled",
                        "scheduling holds active",
                    )
                } else {
                    counted(
                        paused_len as u64,
                        "scheduling hold paused",
                        "scheduling holds paused",
                    )
                }
            } else if waits_len > 0 && stopped_len > 0 {
                format!("{waits_len} waiting · {stopped_len} stopped")
            } else if waits_len == 1 {
                "One persona chose to wait".into()
            } else if waits_len > 0 {
                format!("{waits_len} personas chose to wait")
            } else if stopped_len == 1 {
                "One persona stopped on this activity".into()
            } else if stopped_len > 0 {
                format!("{stopped_len} personas stopped on this activity")
            } else {
                "No current waits or stops".into()
            };
            ui.label(design::semibold(headline, 22.0_f32).color(p.text));
            ui.small(format!(
                "Choices through workspace event #{} · Waiting is not completion.",
                self.cursor
            ));
            ui.add_space(8.0_f32);
            let any_active_kpi = waits_len > 0
                || matched > 0
                || deciding_all > 0
                || unfinished_len > 0
                || qualified_len > 0
                || needs_you_len > 0;
            if !any_active_kpi {
                egui::Frame::new()
                    .fill(p.field)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(14, 9))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            ui.label(
                                design::semibold(
                                    if !open {
                                        "Activity ended"
                                    } else {
                                        "All clear"
                                    },
                                    12.5_f32,
                                )
                                .color(if !open { p.muted } else { p.ink(theme::GREEN) }),
                            );
                            ui.label(
                                RichText::new(
                                    "0 waiting · 0 deciding · 0 open outcomes · 0 needs you",
                                )
                                .monospace()
                                .size(11.5_f32)
                                .color(p.muted),
                            );
                        });
                    })
                    .response
                    .interact(egui::Sense::hover())
                    .on_hover_text(
                        "No current waits, in-flight decisions, unfinished outcomes, or open outside steps.",
                    );
                ui.add_space(6.0_f32);
            } else {
                let kpis: [(&str, String, String, Color32, bool, &str); 5] = [
                    (
                        "WAITING",
                        waits_len.to_string(),
                        if !open {
                            "Activity ended".into()
                        } else {
                            format!("of {parts_len} in activity")
                        },
                        theme::ACCENT,
                        waits_len > 0,
                        "Current participations whose chosen continuation is wait. Waiting is not completion.",
                    ),
                    (
                        "MATCHED WAKES",
                        matched.to_string(),
                        if waits_len == 0 {
                            "No current waits".into()
                        } else if checked == waits_len {
                            format!("of {checked} checked")
                        } else {
                            format!("{checked} of {waits_len} checked")
                        },
                        TEAL,
                        matched > 0,
                        "Waiting participations with a recorded matching arrival. Permits reconsideration; does not start a runner.",
                    ),
                    (
                        "DECIDING",
                        deciding_all.to_string(),
                        if deciding_all == 0 {
                            "None in flight".into()
                        } else if deciding > 0 {
                            format!("{deciding} from wait")
                        } else {
                            "Ordinary in flight".into()
                        },
                        TEAL,
                        deciding_all > 0,
                        "Ordinary decisions recorded as prepared, dispatched or returned, not yet accepted. This is not a worker count.",
                    ),
                    (
                        "OPEN OUTCOMES",
                        unfinished_len.to_string(),
                        if qualified_len > 0 {
                            if withdrawn_count > 0 {
                                format!(
                                    "+{qualified_len} with remaining · {withdrawn_count} withdrawn"
                                )
                            } else {
                                format!("+{qualified_len} with remaining notes")
                            }
                        } else if unfinished_len == 0 {
                            if withdrawn_count > 0 {
                                format!("None unfinished · {withdrawn_count} withdrawn")
                            } else {
                                "None unfinished".into()
                            }
                        } else if withdrawn_count > 0 {
                            format!("In progress · {withdrawn_count} withdrawn")
                        } else {
                            "In progress".into()
                        },
                        PURPLE,
                        unfinished_len > 0 || qualified_len > 0,
                        "Individual commitments still in progress with their owners (excluding withdrawn).",
                    ),
                    (
                        "NEEDS YOU",
                        needs_you_len.to_string(),
                        if needs_you_len == 0 {
                            "None open".into()
                        } else {
                            let mut parts: Vec<String> = Vec::new();
                            if paused_len > 0 {
                                parts.push(format!("{paused_len} paused"));
                            }
                            if requests_len > 0 {
                                parts.push(counted(requests_len as u64, "request", "requests"));
                            }
                            if complete_unreviewed_len > 0 {
                                parts.push(format!("{complete_unreviewed_len} to review"));
                            }
                            parts.join(" · ")
                        },
                        if paused_len > 0 {
                            PEER_CONCERN_COLOR
                        } else {
                            theme::ACCENT
                        },
                        needs_you_len > 0,
                        "Paused scheduling holds, open human requests, and complete deliveries awaiting review in this activity.",
                    ),
                ];
                let content_w = ui.available_width().floor().max(160.0_f32);
                let cols = if content_w >= 760.0_f32 {
                    5
                } else if content_w >= 450.0_f32 {
                    3
                } else if content_w >= 260.0_f32 {
                    2
                } else {
                    1
                };
                let gap = 8.0_f32;
                let usable = (content_w - gap * (cols - 1) as f32).max(0.0_f32);
                let base_tile_w = (usable / cols as f32).floor().max(80.0_f32);
                let remainder = if base_tile_w * cols as f32 <= usable {
                    (usable - base_tile_w * cols as f32).floor() as usize
                } else {
                    0
                };
                let pad_x = 10_i8;
                let base_spacing_x = ui.spacing().item_spacing.x;
                for row in kpis.chunks(cols) {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for (col_idx, (label, value, sub, tint, active, tip)) in
                            row.iter().enumerate()
                        {
                            let tile_w = base_tile_w
                                + if col_idx < remainder { 1.0_f32 } else { 0.0_f32 };
                            let inner_w = (tile_w - 2.0_f32 * f32::from(pad_x)).max(60.0_f32);
                            let ink = if *active { p.ink(*tint) } else { p.muted };
                            let tile_fill = if *active { p.panel } else { p.field };
                            let tile_stroke = if *active { p.border } else { p.hairline };
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.x = base_spacing_x;
                                ui.set_width(tile_w);
                                ui.set_max_width(tile_w);
                                let resp = egui::Frame::new()
                                    .fill(tile_fill)
                                    .stroke(Stroke::new(1.0_f32, tile_stroke))
                                    .corner_radius(8)
                                    .inner_margin(egui::Margin::symmetric(pad_x, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(inner_w);
                                        ui.set_max_width(inner_w);
                                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(*label)
                                                    .monospace()
                                                    .size(10.0_f32)
                                                    .color(p.muted)
                                                    .extra_letter_spacing(0.5_f32),
                                            )
                                            .truncate(),
                                        );
                                        ui.add_space(2.0_f32);
                                        let val_rt = if *active {
                                            design::semibold(value, 20.0_f32).color(ink)
                                        } else {
                                            RichText::new(value).size(20.0_f32).color(ink)
                                        };
                                        ui.add(egui::Label::new(val_rt).truncate());
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(sub).size(11.5_f32).color(p.muted),
                                            )
                                            .truncate(),
                                        );
                                    })
                                    .response;
                                let r = resp.rect;
                                if *active && r.width() > 16.0_f32 {
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(r.left() + 8.0_f32, r.top() + 1.0_f32),
                                            egui::pos2(r.right() - 8.0_f32, r.top() + 1.0_f32),
                                        ],
                                        Stroke::new(2.0_f32, ink),
                                    );
                                }
                                resp.interact(egui::Sense::hover()).on_hover_text(*tip);
                            });
                        }
                    });
                    ui.add_space(6.0_f32);
                }
            }
            ui.add_space(4.0_f32);
            egui::Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(14, 11))
                .show(ui, |ui| {
                    let w = ui.available_width();
                    ui.set_width(w);
                    ui.set_max_width(w);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(design::semibold("Execution", theme::BODY_TEXT).color(p.text));
                        match &self.runner_observation {
                            RunnerObservation::Observed { workers, .. } => {
                                let here = workers.values().filter(|w| **w == self.work).count();
                                theme::badge(
                                    ui,
                                    &format!(
                                        "{} here",
                                        counted(
                                            here as u64,
                                            "observed worker",
                                            "observed workers",
                                        )
                                    ),
                                    if here > 0 { TEAL } else { p.muted },
                                );
                                ui.label(self.runner_status_text());
                            }
                            RunnerObservation::Unobserved if !self.running => {
                                theme::badge(ui, "No runner observed", p.muted);
                            }
                            _ => {
                                ui.label(self.runner_status_text());
                            }
                        }
                        if self.has_resumable_participants() && self.resume_all_button(ui) {
                            resume_all = true;
                        }
                    });
                    if waits_len > 0 {
                        if checked < waits_len {
                            ui.weak(format!(
                                "Could not check {} of {waits_len}.",
                                counted((waits_len - checked) as u64, "wait", "waits"),
                            ));
                        }
                        ui.small("A matching arrival or due timer queues this participant for reconsideration on the next run.");
                    }
                    if !turn_shares.is_empty() {
                        ui.add_space(7.0_f32);
                        let div = ui.available_rect_before_wrap();
                        ui.painter().hline(
                            div.left()..=div.right(),
                            div.top(),
                            Stroke::new(0.75_f32, p.hairline),
                        );
                        ui.add_space(6.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                            ui.label(
                                design::mono_bold("ENSEMBLE TURN SHARE", 10.0_f32)
                                    .extra_letter_spacing(0.9_f32)
                                    .color(p.muted),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "· {}",
                                    counted(
                                        total_turns as u64,
                                        "accepted turn",
                                        "accepted turns",
                                    )
                                ))
                                .monospace()
                                .size(11.0_f32)
                                .color(p.text),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "· {}",
                                    counted(
                                        turn_shares.len() as u64,
                                        "participant",
                                        "participants",
                                    )
                                ))
                                .size(11.0_f32)
                                .color(p.muted),
                            );
                        });
                        ui.add_space(4.0_f32);
                        let bar_w = ui.available_width().max(120.0_f32);
                        let (bar_rect, bar_resp) = ui.allocate_exact_size(
                            egui::vec2(bar_w, 11.0_f32),
                            if total_turns > 0 {
                                egui::Sense::click()
                            } else {
                                egui::Sense::hover()
                            },
                        );
                        let dark = ui.visuals().dark_mode;
                        let painter = ui.painter();
                        painter.rect(
                            bar_rect,
                            4,
                            p.plinth,
                            Stroke::new(0.85_f32, p.border),
                            egui::StrokeKind::Inside,
                        );
                        let inner = bar_rect.shrink(1.0_f32);
                        let active_shares: Vec<&TurnShare> =
                            turn_shares.iter().filter(|t| t.turns > 0).collect();
                        let mut seg_rects: Vec<(&TurnShare, egui::Rect)> =
                            Vec::with_capacity(active_shares.len());
                        if total_turns > 0 && inner.width() > 4.0_f32 && !active_shares.is_empty() {
                            let gap = if active_shares.len() > 1 && inner.width() > 36.0_f32 {
                                1.5_f32
                            } else {
                                0.0_f32
                            };
                            let usable = (inner.width()
                                - gap * (active_shares.len().saturating_sub(1) as f32))
                                .max(0.0_f32);
                            let mut x = inner.left();
                            for (idx, share) in active_shares.iter().enumerate() {
                                let last = idx + 1 == active_shares.len();
                                let seg_w = if last {
                                    (inner.right() - x).max(0.0_f32)
                                } else {
                                    (usable * (share.turns as f32 / total_turns as f32))
                                        .max(3.0_f32)
                                };
                                if seg_w > 0.0_f32 {
                                    let x_end = (x + seg_w).min(inner.right());
                                    let seg = egui::Rect::from_min_max(
                                        egui::pos2(x, inner.top()),
                                        egui::pos2(x_end, inner.bottom()),
                                    );
                                    seg_rects.push((*share, seg));
                                }
                                x += seg_w + gap;
                            }
                        }
                        let hovered_seg = bar_resp.hover_pos().and_then(|pos| {
                            seg_rects
                                .iter()
                                .position(|(_, r)| pos.x >= r.left() && pos.x <= r.right())
                        });
                        for (idx, (share, seg)) in seg_rects.iter().enumerate() {
                            let first = idx == 0;
                            let last = idx + 1 == seg_rects.len();
                            let mut col = p.ink(share.hue);
                            if hovered_seg.is_some() && hovered_seg != Some(idx) {
                                col = col.gamma_multiply(0.48_f32);
                            }
                            let corners = egui::CornerRadius {
                                nw: if first { 3 } else { 1 },
                                sw: if first { 3 } else { 1 },
                                ne: if last { 3 } else { 1 },
                                se: if last { 3 } else { 1 },
                            };
                            painter.rect_filled(*seg, corners, col);
                            if seg.width() > 5.0_f32 {
                                painter.hline(
                                    (seg.left() + 1.5_f32)..=(seg.right() - 1.5_f32),
                                    seg.top() + 0.6_f32,
                                    Stroke::new(0.8_f32, p.specular),
                                );
                            }
                            if hovered_seg == Some(idx) {
                                painter.rect_stroke(
                                    *seg,
                                    corners,
                                    Stroke::new(1.1_f32, p.text.gamma_multiply(0.65_f32)),
                                    egui::StrokeKind::Inside,
                                );
                            }
                        }
                        if total_turns > 0 && inner.width() > 60.0_f32 {
                            let tick_col = if dark {
                                p.canvas.gamma_multiply(0.45_f32)
                            } else {
                                p.text.gamma_multiply(0.22_f32)
                            };
                            for q in [0.25_f32, 0.5_f32, 0.75_f32] {
                                let tx = inner.left() + inner.width() * q;
                                painter.vline(
                                    tx,
                                    (inner.bottom() - 3.0_f32)..=inner.bottom(),
                                    Stroke::new(0.8_f32, tick_col),
                                );
                            }
                        }
                        let bar_resp = if hovered_seg.is_some() {
                            bar_resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                        } else {
                            bar_resp
                        };
                        if let Some(idx) = hovered_seg {
                            let (share, _) = seg_rects[idx];
                            let pct = (share.turns as f64 / total_turns as f64) * 100.0_f64;
                            if bar_resp.clicked() {
                                open_person = Some(share.person.clone());
                            }
                            bar_resp.on_hover_text(format!(
                                "{} · {} ({pct:.1}%) · {}\nClick to open profile",
                                share.name,
                                counted(share.turns as u64, "turn", "turns"),
                                share.state,
                            ));
                        } else if total_turns > 0 {
                            let summary = turn_shares
                                .iter()
                                .map(|s| {
                                    let pct = (s.turns as f64 / total_turns as f64) * 100.0_f64;
                                    format!("{} {} ({pct:.0}%)", s.name, s.turns)
                                })
                                .collect::<Vec<_>>()
                                .join(" · ");
                            bar_resp.on_hover_text(format!(
                                "Accepted decision share across ensemble:\n{summary}"
                            ));
                        } else {
                            bar_resp.on_hover_text("No accepted turns recorded in this activity yet.");
                        }
                        ui.add_space(5.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                            for share in turn_shares {
                                let ink = p.ink(share.hue);
                                let share_stat = if total_turns > 0 {
                                    let pct = ((share.turns as f64 / total_turns as f64)
                                        * 100.0_f64)
                                        .round() as u64;
                                    format!("{} ({pct}%)", share.turns)
                                } else {
                                    "0".to_owned()
                                };
                                let pill = egui::Frame::new()
                                    .fill(p.field)
                                    .stroke(Stroke::new(0.75_f32, p.border))
                                    .corner_radius(5)
                                    .inner_margin(egui::Margin::symmetric(6, 2))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            let (sig_r, _) = ui.allocate_exact_size(
                                                egui::Vec2::splat(16.0_f32),
                                                egui::Sense::hover(),
                                            );
                                            self.paint_persona_sigil(
                                                ui,
                                                sig_r,
                                                &share.person,
                                                Some(self.work.as_str()),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    design::semibold(&share.name, 11.5_f32)
                                                        .color(ink),
                                                )
                                                .selectable(false),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&share_stat)
                                                        .monospace()
                                                        .size(10.5_f32)
                                                        .color(p.muted),
                                                )
                                                .selectable(false),
                                            );
                                        });
                                    })
                                    .response
                                    .interact(egui::Sense::click())
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(format!(
                                        "{} · {} · {}\nClick to open profile",
                                        share.name,
                                        counted(share.turns as u64, "accepted turn", "accepted turns"),
                                        share.state,
                                    ));
                                if pill.clicked() {
                                    open_person = Some(share.person.clone());
                                }
                            }
                        });
                    }
                });
            ui.add_space(9.0_f32);
            let outcome_records = self.records("outcomes");
            for (label, note, outcome_indices, show_empty) in [
                (
                    "Unfinished outcomes",
                    "Individual commitments currently in progress with their owners.",
                    cache.unfinished_indices.as_slice(),
                    true,
                ),
                (
                    "Completed with follow-up notes",
                    "Marked complete by the owner with follow-up notes or open qualifications recorded alongside.",
                    cache.qualified_indices.as_slice(),
                    false,
                ),
            ] {
                if outcome_indices.is_empty() && !show_empty {
                    continue;
                }
                egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        let w = ui.available_width();
                        ui.set_width(w);
                        ui.set_max_width(w);
                        egui::CollapsingHeader::new(format!("{label} · {}", outcome_indices.len()))
                            .id_salt(("work-status-outcomes", &self.work, label))
                            .show(ui, |ui| {
                                ui.small(note);
                                if outcome_indices.is_empty() {
                                    ui.add_space(3.0_f32);
                                    ui.weak("None currently unfinished.");
                                }
                                for &rec_idx in outcome_indices {
                                    let Some(r) = outcome_records.get(rec_idx) else {
                                        continue;
                                    };
                                    let b = &r["body"];
                                    let reference = inbox::handle(r);
                                    ui.add_space(4.0_f32);
                                    design::divider_h(ui);
                                    ui.add_space(4.0_f32);
                                    ui.horizontal_wrapped(|ui| {
                                        if let Some(owner) = b["owner"].as_str() {
                                            let (sig_rect, sig_resp) = ui.allocate_exact_size(
                                                egui::Vec2::splat(18.0_f32),
                                                egui::Sense::click(),
                                            );
                                            self.paint_persona_sigil(
                                                ui,
                                                sig_rect,
                                                owner,
                                                Some(self.work.as_str()),
                                            );
                                            let sig_clicked = sig_resp
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(format!("Open {}", self.label(owner)))
                                                .clicked();
                                            let name_clicked = ui
                                                .link(
                                                    design::semibold(
                                                        self.label(owner),
                                                        theme::BODY_TEXT,
                                                    )
                                                    .color(p.ink(self.color(owner))),
                                                )
                                                .on_hover_text(format!("Open {}", self.label(owner)))
                                                .clicked();
                                            if sig_clicked || name_clicked {
                                                open_person = Some(owner.to_owned());
                                            }
                                        } else {
                                            ui.label(
                                                design::semibold(
                                                    "No current owner",
                                                    theme::BODY_TEXT,
                                                )
                                                .color(p.text),
                                            );
                                        }
                                        theme::badge(
                                            ui,
                                            &s(b, "state").replace('_', " "),
                                            p.muted,
                                        );
                                        if ui
                                            .link("Open outcome")
                                            .on_hover_text(&reference)
                                            .clicked()
                                        {
                                            inspect = Some(reference);
                                        }
                                    });
                                    let description = s(b, "description");
                                    if !description.trim().is_empty() {
                                        document::message_markdown(ui, description);
                                    }
                                    for note in b["remaining"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .filter_map(Value::as_str)
                                        .filter(|note| !note.trim().is_empty())
                                    {
                                        ui.horizontal_top(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                                            ui.label(RichText::new("•").color(p.muted));
                                            ui.vertical(|ui| {
                                                ui.set_width(ui.available_width().max(1.0_f32));
                                                document::message_markdown(ui, note);
                                            });
                                        });
                                    }
                                }
                            });
                    });
                ui.add_space(7.0_f32);
            }
            if !cache.paused_controls.is_empty() {
                egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(
                        1.0_f32,
                        p.border.lerp_to_gamma(p.ink(PEER_CONCERN_COLOR), 0.35_f32),
                    ))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        let w = ui.available_width();
                        ui.set_width(w);
                        ui.set_max_width(w);
                        let hold_heading = if has_canceled {
                            format!("Held scheduling (paused / canceled) · {paused_len}")
                        } else {
                            format!("Paused scheduling · {paused_len}")
                        };
                        egui::CollapsingHeader::new(hold_heading)
                            .id_salt(("work-status-paused", &self.work))
                            .default_open(true)
                            .show(ui, |ui| {
                                ui.small(
                                    "Held scopes (paused or canceled) prevent new turns until you resume scheduling.",
                                );
                                for (idx, (scope, label, reason, _is_canceled)) in
                                    cache.paused_controls.iter().enumerate()
                                {
                                    if idx > 0 {
                                        ui.add_space(3.0_f32);
                                        design::divider_h(ui);
                                        ui.add_space(3.0_f32);
                                    } else {
                                        ui.add_space(4.0_f32);
                                    }
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                                        ui.label(
                                            design::semibold(label, theme::BODY_TEXT)
                                                .color(p.ink(PEER_CONCERN_COLOR)),
                                        );
                                        if ui
                                            .add_enabled(
                                                !self.busy,
                                                egui::Button::new("Resume").small(),
                                            )
                                            .on_hover_text(format!(
                                                "Re-enable scheduling for {scope}"
                                            ))
                                            .clicked()
                                        {
                                            resume_scope = Some(scope.clone());
                                        }
                                    });
                                    if !reason.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(excerpt(reason, 180))
                                                    .size(12.0_f32)
                                                    .color(p.muted),
                                            )
                                            .wrap(),
                                        )
                                        .on_hover_text(reason);
                                    }
                                }
                            });
                    });
                ui.add_space(7.0_f32);
            }
            if !cache.open_request_indices.is_empty() {
                let request_records = self.records("human_requests");
                egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        let w = ui.available_width();
                        ui.set_width(w);
                        ui.set_max_width(w);
                        egui::CollapsingHeader::new(format!("Outside steps · {requests_len}"))
                            .id_salt(("work-status-requests", &self.work))
                            .show(ui, |ui| {
                                ui.small("An open request does not suspend unrelated work.");
                                for (idx, &rec_idx) in cache.open_request_indices.iter().enumerate()
                                {
                                    let Some(r) = request_records.get(rec_idx) else {
                                        continue;
                                    };
                                    if idx > 0 {
                                        ui.add_space(3.0_f32);
                                        design::divider_h(ui);
                                        ui.add_space(3.0_f32);
                                    } else {
                                        ui.add_space(4.0_f32);
                                    }
                                    let b = &r["body"];
                                    let requester = s(b, "requester");
                                    ui.horizontal_wrapped(|ui| {
                                        let (sig_rect, sig_resp) = ui.allocate_exact_size(
                                            egui::Vec2::splat(18.0_f32),
                                            egui::Sense::click(),
                                        );
                                        self.paint_persona_sigil(
                                            ui,
                                            sig_rect,
                                            requester,
                                            Some(self.work.as_str()),
                                        );
                                        let sig_clicked = sig_resp
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(format!("Open {}", self.label(requester)))
                                            .clicked();
                                        let name_clicked = ui
                                            .link(
                                                design::semibold(
                                                    self.label(requester),
                                                    theme::BODY_TEXT,
                                                )
                                                .color(p.ink(self.color(requester))),
                                            )
                                            .on_hover_text(format!("Open {}", self.label(requester)))
                                            .clicked();
                                        if sig_clicked || name_clicked {
                                            open_person = Some(requester.to_owned());
                                        }
                                        if ui
                                            .link(s(b, "title"))
                                            .on_hover_text(s(b, "action"))
                                            .clicked()
                                        {
                                            request = Some(s(&r["reference"], "id").to_owned());
                                        }
                                        if let Some(who) = b["claimed_by"].as_str() {
                                            ui.weak(format!("Taken by {who}"));
                                        }
                                    });
                                }
                            });
                    });
                ui.add_space(7.0_f32);
            }
            let history = self.home_index.decision_requests(&self.work);
            if !history.is_empty() {
                egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        let w = ui.available_width();
                        ui.set_width(w);
                        ui.set_max_width(w);
                        egui::CollapsingHeader::new(format!("Decision requests · {}", history.len()))
                            .id_salt(("status-resumes", &self.work))
                            .show(ui, |ui| {
                                ui.small("Follow a request to the decisions made on it. Opening a receipt does not resume anyone.");
                                let key = ui.id().with("limit");
                                let limit = ui.data(|d| d.get_temp::<usize>(key)).unwrap_or(PAGE);
                                for seq in history.iter().rev().take(limit) {
                                    if let Ok(i) = self.events.binary_search_by_key(seq, |e| {
                                        e["event"].as_i64().unwrap_or_default()
                                    }) {
                                        let e = &self.events[i];
                                        ui.horizontal_wrapped(|ui| {
                                            if ui
                                                .link(format!(
                                                    "#{seq} · {}",
                                                    self.label(s(e, "target"))
                                                ))
                                                .on_hover_text(s(&e["body"], "reason"))
                                                .clicked()
                                            {
                                                receipt = Some(*seq);
                                            }
                                            ui.small(format!(
                                                "from {} · {}",
                                                s(e, "actor"),
                                                time_label(e["created"].as_i64().unwrap_or_default())
                                            ));
                                        });
                                    }
                                }
                                if limit < history.len()
                                    && ui.small_button("Show earlier requests").clicked()
                                {
                                    ui.data_mut(|d| d.insert_temp(key, limit.saturating_add(PAGE)));
                                }
                            });
                    });
                ui.add_space(7.0_f32);
            }
            ui.add_space(3.0_f32);
            eyebrow(ui, "Individual choices");
            ui.add_space(5.0_f32);
            let part_records = self.records("participation");
            for &rec_idx in &cache.part_indices {
                let Some(r) = part_records.get(rec_idx) else {
                    continue;
                };
                let b = &r["body"];
                let person = s(b, "persona");
                let c = &b["continuation"];
                let hue = self.color(person);
                let ink = p.ink(hue);
                let name = self.label(person);
                let state_text = self.persona_state_in(person, &self.work);
                let state_color = if self.runner_observation.has_worker(&self.work, person) {
                    TEAL
                } else if !open
                    || b["closed_by_activity"].is_string()
                    || b["departure"].is_string()
                    || b["declined"] == true
                {
                    p.muted
                } else if b["pending_resume"].is_object() {
                    PURPLE
                } else {
                    match s(c, "kind") {
                        "ready" => TEAL,
                        "wait" | "waiting" => theme::ACCENT,
                        "stop" | "stopped" => p.muted,
                        _ => p.muted,
                    }
                };
                ui.push_id(inbox::handle(r), |ui| {
                    let frame = egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(8)
                        .inner_margin(egui::Margin {
                            left: 16,
                            right: 12,
                            top: 11,
                            bottom: 11,
                        })
                        .show(ui, |ui| {
                            let w = ui.available_width();
                            ui.set_width(w);
                            ui.set_max_width(w);
                            ui.horizontal_wrapped(|ui| {
                                let (sig_rect, sig_resp) = ui.allocate_exact_size(
                                    egui::Vec2::splat(32.0_f32),
                                    egui::Sense::click(),
                                );
                                self.paint_persona_sigil(
                                    ui,
                                    sig_rect,
                                    person,
                                    Some(self.work.as_str()),
                                );
                                if sig_resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(format!("Open {name}"))
                                    .clicked()
                                {
                                    open_person = Some(person.to_owned());
                                }
                                if ui
                                    .link(design::semibold(name, 15.0_f32).color(ink))
                                    .on_hover_text(format!("Open {name}’s profile"))
                                    .clicked()
                                {
                                    open_person = Some(person.to_owned());
                                }
                                theme::badge(ui, &state_text, state_color);
                            });
                            if let Some(reason) = c["reason"]
                                .as_str()
                                .filter(|reason| !reason.trim().is_empty())
                                .or_else(|| {
                                    c["purpose"]
                                        .as_str()
                                        .filter(|purpose| !purpose.trim().is_empty())
                                })
                            {
                                ui.add_space(3.0_f32);
                                document::message_markdown(ui, reason);
                            }
                            if open && current_wait(b) {
                                let triggers = wake_labels(c, |id| self.label(id));
                                let (signal_label, signal_tint) =
                                    match r["wake_check"]["matched"].as_bool() {
                                        Some(true) => ("Matching arrival recorded", TEAL),
                                        Some(false) => ("No matching arrival", p.muted),
                                        None => ("Arrival check unavailable", theme::ACCENT),
                                    };
                                let (timer_label, timer_tint) = match c["wake_at_unix"].as_i64() {
                                    Some(t) if t <= now => (
                                        format!("Time reached · {}", time_label(t)),
                                        theme::ACCENT,
                                    ),
                                    Some(t) => (format!("Wake at {}", time_label(t)), PURPLE),
                                    None => ("No timer set".into(), p.muted),
                                };
                                ui.add_space(4.0_f32);
                                ui.horizontal_wrapped(|ui| {
                                    theme::badge(ui, signal_label, signal_tint);
                                    theme::badge(ui, &timer_label, timer_tint);
                                })
                                .response
                                .interact(egui::Sense::hover())
                                .on_hover_text(
                                    r["wake_check"]["error"].as_str().unwrap_or(
                                        "Checked against this participation’s inbox cursor and selected conditions.",
                                    ),
                                );
                                ui.small(format!(
                                    "Wake on: {}",
                                    if triggers.is_empty() {
                                        "any new arrival".into()
                                    } else {
                                        triggers.join(" or ")
                                    }
                                ));
                                if r["wake_check"]["matched"] == true {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.small("One matching source:");
                                        if let Some(link) = match_source(ui, self, r) {
                                            source = Some(link);
                                        }
                                    });
                                }
                            }
                            if let Some(state) = dialogs::RecipientState::read(r, open) {
                                if let Some(selected) =
                                    state.show(ui, self.dialog.is_none() && !self.busy)
                                {
                                    choice = Some(selected);
                                }
                            }
                        });
                    let r = frame.response.rect;
                    if r.height() > 16.0_f32 {
                        let bar = egui::Rect::from_min_max(
                            egui::pos2(r.left() + 3.0_f32, r.top() + 7.0_f32),
                            egui::pos2(r.left() + 6.5_f32, r.bottom() - 7.0_f32),
                        );
                        ui.painter().rect_filled(bar, 2, ink);
                    }
                });
                ui.add_space(6.0_f32);
            }
            ui.add_space(16.0_f32);
            });
        });
        let max_offset = (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0_f32);
        if max_offset > 4.0_f32 && scroll_out.state.offset.y < max_offset - 4.0_f32 {
            let vp = scroll_out.inner_rect.intersect(scroll_rect);
            if vp.width() >= 96.0_f32 && vp.height() >= 64.0_f32 {
                let fade_h = 22.0_f32.min(vp.height() * 0.25_f32);
                let fade_rect = egui::Rect::from_min_max(
                    egui::pos2(vp.left(), (vp.bottom() - fade_h).max(vp.top())),
                    vp.max,
                );
                let solid = Color32::from_rgb(
                    p_outer.canvas.r(),
                    p_outer.canvas.g(),
                    p_outer.canvas.b(),
                );
                let mut mesh = egui::Mesh::default();
                mesh.colored_vertex(fade_rect.left_top(), Color32::TRANSPARENT);
                mesh.colored_vertex(fade_rect.right_top(), Color32::TRANSPARENT);
                mesh.colored_vertex(fade_rect.right_bottom(), solid);
                mesh.colored_vertex(fade_rect.left_bottom(), solid);
                mesh.add_triangle(0, 1, 2);
                mesh.add_triangle(0, 2, 3);
                let painter = ui.painter().with_clip_rect(vp);
                painter.add(egui::Shape::mesh(mesh));

                let galley = egui::WidgetText::from(design::mono_bold("▾ Scroll for more", 9.5_f32))
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Extend),
                        f32::INFINITY,
                        egui::TextStyle::Small,
                    );
                let gsz = galley.size();
                let pill_w = (gsz.x + 14.0_f32).ceil();
                let pill_h = 18.0_f32;
                let pill_rect = egui::Rect::from_min_size(
                    egui::pos2(vp.center().x - pill_w * 0.5_f32, vp.bottom() - pill_h - 3.0_f32),
                    egui::vec2(pill_w, pill_h),
                );
                let resp = ui
                    .interact(pill_rect, nudge_id.with("more-btn"), egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Scroll down to see more work status details");
                let hovered = resp.hovered();
                let fill = if hovered {
                    p_outer.panel.lerp_to_gamma(
                        p_outer.accent,
                        if dark_outer { 0.22_f32 } else { 0.14_f32 },
                    )
                } else {
                    p_outer.panel
                };
                let fill = Color32::from_rgb(fill.r(), fill.g(), fill.b());
                let ink = if hovered {
                    p_outer.ink_on(p_outer.accent, fill)
                } else {
                    p_outer.ink_on(p_outer.muted, fill)
                };
                let border = if hovered {
                    p_outer.border_for(p_outer.accent)
                } else {
                    p_outer.border
                };
                painter.rect(
                    pill_rect,
                    egui::CornerRadius::same(9),
                    fill,
                    Stroke::new(0.85_f32, border),
                    egui::StrokeKind::Inside,
                );
                painter.galley(
                    egui::pos2(
                        pill_rect.center().x - gsz.x * 0.5_f32,
                        pill_rect.center().y - gsz.y * 0.5_f32,
                    ),
                    galley,
                    ink,
                );
                if resp.clicked() {
                    let step = (vp.height() * 0.65_f32).max(120.0_f32);
                    let raw = scroll_out.state.offset.y + step;
                    let next = if max_offset - raw < 24.0_f32 {
                        max_offset
                    } else {
                        raw.min(max_offset)
                    };
                    ui.ctx().data_mut(|d| d.insert_temp(nudge_id, next));
                    ui.ctx().request_repaint();
                }
            }
        }
        });
        if let Some(scope) = resume_scope {
            self.command(
                ui.ctx(),
                Command::Control {
                    scope: scope.clone(),
                    state: "running".into(),
                    reason: format!("Operator resumed scheduling for {scope} in Work status"),
                },
            );
        }
        if resume_all {
            self.review_resume_all();
        }
        if let Some(person) = open_person {
            self.show_person(&person);
        }
        if let Some(id) = request {
            self.show_human_request(&id);
        }
        if let Some(reference) = inspect {
            self.open_resource(ui.ctx(), reference);
        }
        match source {
            Some(Source::Event(seq)) => self.live_board.show_event(&self.work, seq, self.cursor),
            Some(Source::Edition(r)) => self.open_resource(ui.ctx(), r),
            None => (),
        }
        if let Some(seq) = receipt {
            self.open_message_receipt(ui.ctx(), seq);
        }
        if let Some(selected) = choice {
            self.review_continuation(selected);
        }
    }
}
