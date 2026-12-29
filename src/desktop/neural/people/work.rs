use super::*;
use ai_personas::neural::live::RunnerObservation;
use std::collections::VecDeque;

const PERSONA_WORK_COUNTS_CACHE_MAX: usize = 16;

fn persona_work_counts_cache_id() -> egui::Id {
    egui::Id::new("profile-work-persona-counts-cache")
}

fn asset_paths_cache_id() -> egui::Id {
    egui::Id::new("profile-work-asset-paths-cache")
}

#[derive(Clone)]
pub(super) enum ProfileWorkAction {
    Timeline(String),
    Message(String),
    EarlierWork(String),
    Resource(String, String),
    OpenDelivery(String, String),
    ProfileTab(ProfileView),
    CharacterLab,
}

pub(super) struct ProfileWorkSnapshot<'a> {
    pub projects: BTreeMap<&'a str, Vec<home_live::Observation<'a>>>,
    pub owned_delivery_indices: Vec<usize>,
}

fn path_basename(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(path)
}

fn membership_status_tint(state: &str, muted: Color32) -> Color32 {
    match state {
        "Ready to continue" | "Participating" => TEAL,
        "Chose to wait" => theme::ACCENT,
        "Resume requested" => PURPLE,
        "Invited" => theme::BLUE,
        _ => muted,
    }
}

fn unified_paused_badge(m_state: &str, control_note: &str) -> (&'static str, bool) {
    let canceled = control_note.to_ascii_lowercase().contains("cancel");
    if canceled {
        match m_state {
            "Ready to continue" => ("Canceled · ready on resume", true),
            "Chose to wait" => ("Canceled · waiting", true),
            "Resume requested" => ("Canceled · resume requested", true),
            "Invited" => ("Canceled · invited", true),
            _ => ("Scheduling canceled", true),
        }
    } else {
        match m_state {
            "Ready to continue" => ("Paused · ready on resume", false),
            "Chose to wait" => ("Paused · waiting", false),
            "Resume requested" => ("Paused · resume requested", false),
            "Invited" => ("Paused · invited", false),
            "Participating" => ("Paused · participating", false),
            _ => ("Scheduling paused", false),
        }
    }
}

fn activity_kind_label(kind: &str) -> Option<&'static str> {
    match kind {
        "task" => Some("Task"),
        "social" => Some("Conversation"),
        _ => None,
    }
}

fn status_pill(ui: &mut Ui, text: &str, color: Color32, with_dot: bool, hover: &str) {
    let resp = design::pill_tag(ui, text, color, false, with_dot);
    if !hover.is_empty() {
        resp.on_hover_text(hover);
    }
}

fn mono_format_pill(ui: &mut Ui, text: &str, color: Color32) {
    let _ = design::pill_tag(ui, text, color, true, false);
}

#[derive(Clone)]
struct PersonaWorkCountsCache {
    generation: u64,
    delta_generation: u64,
    assets_len: usize,
    decisions_generation: u64,
    development_len: usize,
    events_len: usize,
    last_event_seq: Option<i64>,
    active_library_files: usize,
    workspace_files: usize,
    workspace_edits: usize,
    disciplines: Arc<Vec<(&'static str, usize, Color32)>>,
    checked_packages: usize,
    passed_packages: usize,
    issue_packages: usize,
    package_files: usize,
    total_questions: usize,
    open_questions: usize,
    trials_count: usize,
    decisions_count: usize,
}

#[derive(Clone, Default)]
struct PersonaWorkCountsStore {
    root: PathBuf,
    entries: VecDeque<(String, PersonaWorkCountsCache)>,
}

#[derive(Clone)]
struct AssetMetaCache {
    root: PathBuf,
    generation: u64,
    assets_len: usize,
    meta: Arc<BTreeMap<String, (String, Option<u64>)>>,
}

#[derive(Clone, Default)]
struct AssetMetaCacheSlot(Option<AssetMetaCache>);

impl App {
    pub(super) fn prepare_profile_work_snapshot(&self, id: &str) -> ProfileWorkSnapshot<'_> {
        let projects = self.observed_projects(id);
        let packages = self.records("deliveries");
        let owned_delivery_indices = self
            .home_index
            .deliveries
            .iter()
            .copied()
            .filter(|&i| packages.get(i).is_some_and(|d| d["body"]["owner"] == id))
            .collect();
        ProfileWorkSnapshot {
            projects,
            owned_delivery_indices,
        }
    }

    fn persona_work_counts(
        &self,
        ui: &Ui,
        id: &str,
        owned_delivery_indices: &[usize],
    ) -> PersonaWorkCountsCache {
        let cache_id = persona_work_counts_cache_id();
        let generation = self.home_index.generation;
        let delta_generation = self.delta_ledger.generation;
        let assets_len = self.snapshot.assets.len();
        let decisions_generation = self.decisions_generation;
        let dev_records = self.records("development");
        let development_len = dev_records.len();
        let events_len = self.events.len();
        let last_event_seq = self.events.last().and_then(|e| e["event"].as_i64());
        let cached = ui.data_mut(|d| {
            let store = d.get_temp_mut_or_default::<PersonaWorkCountsStore>(cache_id);
            if store.root != self.root {
                store.root = self.root.clone();
                store.entries.clear();
                return None;
            }
            let pos = store.entries.iter().position(|(k, _)| k.as_str() == id)?;
            let entry = store.entries[pos].1.clone();
            if pos + 1 != store.entries.len() {
                if let Some(item) = store.entries.remove(pos) {
                    store.entries.push_back(item);
                }
            }
            Some(entry)
        });
        if let Some(cached) = cached.filter(|c| {
            c.generation == generation
                && c.delta_generation == delta_generation
                && c.assets_len == assets_len
                && c.decisions_generation == decisions_generation
                && c.development_len == development_len
                && c.events_len == events_len
                && c.last_event_seq == last_event_seq
        }) {
            return cached;
        }
        let mut discipline_counts: BTreeMap<&'static str, (usize, Color32)> = BTreeMap::new();
        let mut active_library_files = 0usize;
        let mut covered_paths: BTreeSet<String> = BTreeSet::new();
        for asset in self.snapshot.assets.iter().filter(|a| {
            a["current"] != false && a["body"]["retired"] != true && a["body"]["owner"] == id
        }) {
            active_library_files += 1;
            let path = s(&asset["body"], "path");
            covered_paths.insert(super::files::normalize_path_key(path));
            let pres = crate::desktop::renderers::probe_path(path, None);
            discipline_counts
                .entry(pres.discipline)
                .or_insert((0, pres.color))
                .0 += 1;
        }
        let mut workspace_paths: BTreeMap<String, String> = BTreeMap::new();
        let mut workspace_edits = 0usize;
        if let Some(rev_indices) = self.delta_ledger.by_persona.get(id) {
            for &idx in rev_indices {
                let Some(rev) = self.delta_ledger.revisions.get(idx) else {
                    continue;
                };
                if !matches!(rev.source, crate::desktop::delta::RevisionSource::Workspace { .. }) {
                    continue;
                }
                let norm = super::files::normalize_path_key(&rev.current.path);
                if norm.is_empty() || covered_paths.contains(&norm) {
                    continue;
                }
                workspace_edits += 1;
                workspace_paths
                    .entry(norm)
                    .or_insert_with(|| rev.current.path.clone());
            }
        }
        let workspace_files = workspace_paths.len();
        for path in workspace_paths.values() {
            let pres = crate::desktop::renderers::probe_path(path, None);
            discipline_counts
                .entry(pres.discipline)
                .or_insert((0, pres.color))
                .0 += 1;
        }
        let mut disciplines: Vec<(&'static str, usize, Color32)> = discipline_counts
            .into_iter()
            .map(|(disc, (count, col))| (disc, count, col))
            .collect();
        disciplines.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

        let packages = self.records("deliveries");
        let mut checked_packages = 0usize;
        let mut passed_packages = 0usize;
        let mut issue_packages = 0usize;
        let mut package_files = 0usize;
        for &idx in owned_delivery_indices {
            let Some(d) = packages.get(idx) else {
                continue;
            };
            package_files += d["body"]["artifacts"].as_array().map_or(0, Vec::len);
            if let Some(summary) = self.delivery_check_summary(&inbox::handle(d)) {
                if summary.total > 0 {
                    checked_packages += 1;
                    if summary.all_passed() {
                        passed_packages += 1;
                    } else if summary.has_issues() {
                        issue_packages += 1;
                    }
                }
            }
        }

        let mut total_questions = 0usize;
        let mut open_questions = 0usize;
        for q in dev_records {
            if s(&q["body"], "owner") == id {
                total_questions += 1;
                if !matches!(
                    s(&q["body"]["interpretation"], "disposition"),
                    "closed_no_change" | "closed" | "no_change" | "rejected"
                ) {
                    open_questions += 1;
                }
            }
        }
        let mut trials_count = 0usize;
        let mut decisions_count = 0usize;
        for d in &self.character_decisions {
            if d["actor"] == id {
                decisions_count += 1;
                if d["maintenance"]["kind"].as_str() == Some("change") {
                    trials_count += 1;
                }
            }
        }
        let built = PersonaWorkCountsCache {
            generation,
            delta_generation,
            assets_len,
            decisions_generation,
            development_len,
            events_len,
            last_event_seq,
            active_library_files,
            workspace_files,
            workspace_edits,
            disciplines: Arc::new(disciplines),
            checked_packages,
            passed_packages,
            issue_packages,
            package_files,
            total_questions,
            open_questions,
            trials_count,
            decisions_count,
        };
        ui.data_mut(|d| {
            let store = d.get_temp_mut_or_default::<PersonaWorkCountsStore>(cache_id);
            if store.root != self.root {
                store.root = self.root.clone();
                store.entries.clear();
            }
            if let Some(pos) = store.entries.iter().position(|(k, _)| k.as_str() == id) {
                store.entries.remove(pos);
            }
            while store.entries.len() >= PERSONA_WORK_COUNTS_CACHE_MAX {
                store.entries.pop_front();
            }
            store.entries.push_back((id.to_owned(), built.clone()));
        });
        built
    }

    fn cached_asset_meta(&self, ui: &Ui) -> Arc<BTreeMap<String, (String, Option<u64>)>> {
        let cache_id = asset_paths_cache_id();
        let generation = self.home_index.generation;
        let assets_len = self.snapshot.assets.len();
        if let Some(meta) = ui.data_mut(|d| {
            let slot = d.get_temp_mut_or_default::<AssetMetaCacheSlot>(cache_id);
            match slot.0.as_ref() {
                Some(c)
                    if c.root == self.root
                        && c.generation == generation
                        && c.assets_len == assets_len =>
                {
                    Some(Arc::clone(&c.meta))
                }
                Some(c) if c.root != self.root => {
                    slot.0 = None;
                    None
                }
                _ => None,
            }
        }) {
            return meta;
        }
        let meta: Arc<BTreeMap<String, (String, Option<u64>)>> = Arc::new(
            self.snapshot
                .assets
                .iter()
                .map(|a| {
                    (
                        s(a, "reference").to_owned(),
                        (s(&a["body"], "path").to_owned(), a["size"].as_u64()),
                    )
                })
                .collect(),
        );
        ui.data_mut(|d| {
            d.get_temp_mut_or_default::<AssetMetaCacheSlot>(cache_id).0 = Some(AssetMetaCache {
                root: self.root.clone(),
                generation,
                assets_len,
                meta: Arc::clone(&meta),
            });
        });
        meta
    }

    pub(super) fn profile_telemetry_ribbon(
        &self,
        ui: &mut Ui,
        person: &Value,
        snap: &ProfileWorkSnapshot<'_>,
    ) -> Option<ProfileWorkAction> {
        let id = s(person, "id");
        let hue = self.color(id);
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let projects = &snap.projects;
        let records = self.records("participation");
        let participations: Vec<&Value> = self
            .home_index
            .participations
            .get(id)
            .into_iter()
            .flatten()
            .map(|i| &records[*i]["body"])
            .collect();
        let other_count = participations
            .iter()
            .filter(|part| !projects.contains_key(s(part, "work")))
            .count();
        let open_activities = participations
            .iter()
            .filter(|part| {
                part["departure"].is_null()
                    && part["declined"] != true
                    && part["closed_by_activity"].is_null()
                    && self
                        .home_index
                        .activity(s(part, "work"))
                        .is_some_and(|a| a.phase == "open")
            })
            .count();
        let paused_open_activities = participations
            .iter()
            .filter(|part| {
                part["departure"].is_null()
                    && part["declined"] != true
                    && part["closed_by_activity"].is_null()
                    && self
                        .home_index
                        .activity(s(part, "work"))
                        .is_some_and(|a| a.phase == "open")
                    && self.membership_summary(part).contains("  ·  ")
            })
            .count();
        let live_activities = projects.len();
        let total_activities = live_activities + other_count;
        let package_count = snap.owned_delivery_indices.len();

        let work_counts = self.persona_work_counts(ui, id, &snap.owned_delivery_indices);
        let active_library_files = work_counts.active_library_files;
        let workspace_files = work_counts.workspace_files;
        let workspace_edits = work_counts.workspace_edits;
        let disciplines = &work_counts.disciplines;
        let file_summary = self.profile_files.summary();
        let (files_val, files_sub) = match file_summary {
            Some(sum) => {
                if sum.total_files == 0 {
                    ("0".to_owned(), "none yet".to_owned())
                } else if sum.asset_files == 0 && sum.workspace_files > 0 {
                    if sum.workspace_edits > sum.workspace_files {
                        (
                            format!(
                                "{} ({})",
                                counted(sum.workspace_files as u64, "file", "files"),
                                counted(sum.workspace_edits as u64, "edit", "edits"),
                            ),
                            String::new(),
                        )
                    } else {
                        (
                            counted(sum.workspace_files as u64, "file", "files"),
                            "workspace".to_owned(),
                        )
                    }
                } else if sum.workspace_files > 0 {
                    (
                        counted(sum.total_files as u64, "file", "files"),
                        format!(
                            "{} library · {} workspace",
                            number(sum.asset_files as u64),
                            number(sum.workspace_files as u64),
                        ),
                    )
                } else if sum.total_files == active_library_files {
                    (
                        format!("{} current", number(sum.total_files as u64)),
                        String::new(),
                    )
                } else if active_library_files > 0 {
                    (
                        number(sum.total_files as u64),
                        format!("{} current", number(active_library_files as u64)),
                    )
                } else {
                    (number(sum.total_files as u64), "verified".to_owned())
                }
            }
            None => {
                if active_library_files > 0 && workspace_files > 0 {
                    let total = active_library_files + workspace_files;
                    (
                        counted(total as u64, "file", "files"),
                        format!(
                            "{} library · {} workspace",
                            number(active_library_files as u64),
                            number(workspace_files as u64),
                        ),
                    )
                } else if active_library_files > 0 {
                    (
                        format!("{} current", number(active_library_files as u64)),
                        String::new(),
                    )
                } else if workspace_files > 0 {
                    if workspace_edits > workspace_files {
                        (
                            format!(
                                "{} ({})",
                                counted(workspace_files as u64, "file", "files"),
                                counted(workspace_edits as u64, "edit", "edits"),
                            ),
                            String::new(),
                        )
                    } else {
                        (
                            counted(workspace_files as u64, "file", "files"),
                            "workspace".to_owned(),
                        )
                    }
                } else {
                    ("0".to_owned(), "checking…".to_owned())
                }
            }
        };

        let checked_packages = work_counts.checked_packages;
        let passed_packages = work_counts.passed_packages;
        let issue_packages = work_counts.issue_packages;
        let package_files = work_counts.package_files;
        let unchecked_packages = package_count.saturating_sub(checked_packages);
        let (packages_sub, packages_tint) = if issue_packages > 0 {
            let sub = if passed_packages > 0 {
                format!(
                    "{passed_packages} ✓ · {}",
                    counted(issue_packages as u64, "issue", "issues")
                )
            } else {
                counted(issue_packages as u64, "check issue", "check issues")
            };
            (sub, theme::ACCENT)
        } else if checked_packages > 0 && passed_packages == checked_packages {
            let sub = if unchecked_packages > 0 {
                format!("{passed_packages} checked ✓ · {unchecked_packages} unchecked")
            } else {
                format!("{passed_packages} checked ✓")
            };
            (sub, TEAL)
        } else if checked_packages > 0 {
            let sub = if unchecked_packages > 0 {
                format!("{checked_packages} checked · {unchecked_packages} unchecked")
            } else {
                format!("{checked_packages} checked")
            };
            (sub, theme::BLUE)
        } else if package_count > 0 {
            (counted(package_files as u64, "file", "files"), p.muted)
        } else {
            ("none yet".to_owned(), p.muted)
        };

        let (activities_val, activities_sub) = if live_activities > 0 {
            let sub = if open_activities > 0 {
                format!("{open_activities} open")
            } else if total_activities > live_activities {
                format!("{total_activities} total")
            } else {
                String::new()
            };
            (format!("{live_activities} live"), sub)
        } else if open_activities > 0 {
            let sub = if paused_open_activities == open_activities {
                "paused".to_owned()
            } else if paused_open_activities > 0 {
                format!("{paused_open_activities} paused")
            } else {
                "quiet".to_owned()
            };
            (format!("{open_activities} open"), sub)
        } else if total_activities > 0 {
            (number(total_activities as u64), "settled".to_owned())
        } else {
            ("0".to_owned(), "none".to_owned())
        };
        let primary_activity: Option<String> = if !self.work.is_empty()
            && (projects.contains_key(self.work.as_str())
                || participations
                    .iter()
                    .any(|part| s(part, "work") == self.work))
        {
            Some(self.work.clone())
        } else {
            projects
                .keys()
                .next()
                .map(|w| (*w).to_owned())
                .or_else(|| {
                    participations
                        .first()
                        .map(|part| s(part, "work").to_owned())
                        .filter(|w| !w.is_empty())
                })
        };
        let activities_tint = if live_activities > 0 {
            TEAL
        } else if open_activities > 0 && paused_open_activities > 0 {
            p.amber
        } else if open_activities > 0 {
            hue
        } else {
            p.muted
        };

        let total_questions = work_counts.total_questions;
        let open_questions = work_counts.open_questions;
        let trials_count = work_counts.trials_count;
        let decisions_count = work_counts.decisions_count;
        let dev_label = if open_questions > 0 || trials_count > 0 {
            "Decisions & lab"
        } else {
            "Decisions"
        };
        let dev_val = counted(decisions_count as u64, "decision", "decisions");
        let mut dev_sub_parts = Vec::new();
        if open_questions > 0 {
            dev_sub_parts.push(counted(
                open_questions as u64,
                "open question",
                "open questions",
            ));
        }
        if trials_count > 0 {
            dev_sub_parts.push(counted(
                trials_count as u64,
                "character shift",
                "character shifts",
            ));
        }
        let dev_sub = dev_sub_parts.join(" · ");
        let dev_tint = if open_questions > 0 || trials_count > 0 {
            PURPLE
        } else if decisions_count > 0 {
            hue
        } else {
            p.muted
        };

        #[derive(Clone, Copy)]
        enum ChipKind {
            Files,
            Deliveries,
            Activities,
            Decisions,
        }

        type WorkSummaryChip<'a> = (
            ChipKind,
            &'a str,
            String,
            String,
            Color32,
            Option<ProfileWorkAction>,
        );
        let chips: [WorkSummaryChip<'_>; 4] = [
            (
                ChipKind::Files,
                "Authored files",
                files_val,
                files_sub,
                theme::BLUE,
                Some(ProfileWorkAction::ProfileTab(ProfileView::Files)),
            ),
            (
                ChipKind::Deliveries,
                "Deliveries",
                number(package_count as u64),
                packages_sub,
                packages_tint,
                Some(ProfileWorkAction::ProfileTab(ProfileView::Packages)),
            ),
            (
                ChipKind::Activities,
                "Activities",
                activities_val,
                activities_sub,
                activities_tint,
                primary_activity.clone().map(ProfileWorkAction::Timeline),
            ),
            (
                ChipKind::Decisions,
                dev_label,
                dev_val,
                dev_sub,
                dev_tint,
                Some(ProfileWorkAction::CharacterLab),
            ),
        ];

        // Flattened telemetry ribbon sitting cleanly on p.canvas with Shape::Noop zero-lag hover
        let mut action: Option<ProfileWorkAction> = None;
        let ribbon_w = ui.available_width().max(240.0_f32);
        let inline_disciplines = ribbon_w >= 960.0_f32;
        let draw_output_mix = |ui: &mut Ui, action: &mut Option<ProfileWorkAction>| {
            if disciplines.is_empty() {
                return;
            }
            let disc_id = ui.id().with(("profile-output-mix", id));
            let bg_slot = ui.painter().add(egui::Shape::Noop);
            let disc_resp = egui::Frame::new()
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::NONE)
                .corner_radius(5)
                .inner_margin(egui::Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0_f32;
                        ui.add(
                            egui::Label::new(design::caption("Output mix", p.muted))
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(false),
                        );
                        ui.horizontal(|ui| {
                            ui.set_min_height(19.0_f32);
                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                            for &(disc, cnt, col) in disciplines.iter().take(3) {
                                mono_format_pill(ui, &format!("{cnt} {disc}"), col);
                            }
                            if disciplines.len() > 3 {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("+{}", disciplines.len() - 3))
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(p.muted),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Extend)
                                    .selectable(false),
                                );
                            }
                        });
                    });
                })
                .response;
            let hit = ui
                .interact(disc_resp.rect, disc_id, egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let is_hov = hit.hovered() || hit.has_focus();
            if is_hov {
                let fill = p
                    .canvas
                    .lerp_to_gamma(theme::BLUE, if dark { 0.16_f32 } else { 0.10_f32 });
                let stroke = Stroke::new(0.75_f32, p.border_for(theme::BLUE));
                let corner = egui::CornerRadius::same(5);
                ui.painter().set(
                    bg_slot,
                    egui::Shape::Vec(vec![
                        egui::epaint::RectShape::filled(disc_resp.rect, corner, fill).into(),
                        egui::epaint::RectShape::stroke(
                            disc_resp.rect,
                            corner,
                            stroke,
                            egui::StrokeKind::Inside,
                        )
                        .into(),
                    ]),
                );
            }
            let disc_clicked = hit.clicked();
            hit.on_hover_ui(|ui| {
                let mix_total = active_library_files + workspace_files;
                let mix_noun = if workspace_files > 0 && active_library_files == 0 {
                    counted(mix_total as u64, "workspace file", "workspace files")
                } else if workspace_files > 0 {
                    counted(mix_total as u64, "authored file", "authored files")
                } else {
                    counted(
                        active_library_files as u64,
                        "current library file",
                        "current library files",
                    )
                };
                ui.label(format!("Authored output mix ({mix_noun})"));
                let breakdown = disciplines
                    .iter()
                    .map(|(disc, cnt, _)| format!("{cnt} {disc}"))
                    .collect::<Vec<_>>()
                    .join(" · ");
                if !breakdown.is_empty() {
                    ui.weak(breakdown);
                }
                ui.weak("Click to browse Authored files");
            });
            if disc_clicked {
                *action = Some(ProfileWorkAction::ProfileTab(ProfileView::Files));
            }
        };
        ui.allocate_ui_with_layout(
            egui::vec2(ribbon_w, 0.0_f32),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(ribbon_w);
                ui.spacing_mut().item_spacing.y = 5.0_f32;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(10.0_f32, 6.0_f32);
                    for (idx, (kind, label, val, sub, tint, target)) in chips.iter().enumerate() {
                        if idx > 0 {
                            design::divider_v(ui, 28.0_f32);
                        }
                        let clickable = target.is_some();
                        let stat_id = ui.id().with(("profile-ribbon-chip", id, *label));
                        let bg_slot = ui.painter().add(egui::Shape::Noop);
                        let ink = p.ink_on(*tint, p.canvas);
                        let resp = egui::Frame::new()
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .corner_radius(5)
                            .inner_margin(egui::Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 1.0_f32;
                                    ui.add(
                                        egui::Label::new(design::caption(label, p.muted))
                                            .wrap_mode(egui::TextWrapMode::Extend)
                                            .selectable(false),
                                    );
                                    ui.horizontal(|ui| {
                                        ui.set_min_height(19.0_f32);
                                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                                        ui.add(
                                            egui::Label::new(
                                                design::mono_bold(val.as_str(), 13.5_f32)
                                                    .color(ink),
                                            )
                                            .wrap_mode(egui::TextWrapMode::Extend)
                                            .selectable(false),
                                        );
                                        if !sub.is_empty() {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(format!("· {sub}"))
                                                        .size(11.0_f32)
                                                        .color(p.muted),
                                                )
                                                .wrap_mode(egui::TextWrapMode::Extend)
                                                .selectable(false),
                                            );
                                        }
                                    });
                                });
                            })
                            .response;
                        let sense = if clickable {
                            egui::Sense::click()
                        } else {
                            egui::Sense::hover()
                        };
                        let mut hit = ui.interact(resp.rect, stat_id, sense);
                        if clickable {
                            hit = hit.on_hover_cursor(egui::CursorIcon::PointingHand);
                            if hit.hovered() || hit.has_focus() {
                                let (hover_bg, hover_stroke) = if *tint == p.muted {
                                    (p.hover, Stroke::new(0.75_f32, p.border))
                                } else {
                                    (
                                        p.canvas.lerp_to_gamma(
                                            *tint,
                                            if dark { 0.16_f32 } else { 0.10_f32 },
                                        ),
                                        Stroke::new(0.75_f32, p.border_for(*tint)),
                                    )
                                };
                                let corner = egui::CornerRadius::same(5);
                                ui.painter().set(
                                    bg_slot,
                                    egui::Shape::Vec(vec![
                                        egui::epaint::RectShape::filled(resp.rect, corner, hover_bg)
                                            .into(),
                                        egui::epaint::RectShape::stroke(
                                            resp.rect,
                                            corner,
                                            hover_stroke,
                                            egui::StrokeKind::Inside,
                                        )
                                        .into(),
                                    ]),
                                );
                            }
                        }
                        let clicked = hit.clicked();
                        let kind_copy = *kind;
                        let has_primary_act = primary_activity.is_some();
                        hit.on_hover_ui(|ui| match kind_copy {
                            ChipKind::Files => {
                                if let Some(sum) = file_summary {
                                    if sum.asset_files == 0 && sum.workspace_files > 0 {
                                        ui.label(format!(
                                            "{} ({})",
                                            counted(
                                                sum.workspace_files as u64,
                                                "workspace file",
                                                "workspace files",
                                            ),
                                            counted(
                                                sum.workspace_edits as u64,
                                                "recorded write",
                                                "recorded writes",
                                            ),
                                        ));
                                    } else if sum.workspace_files > 0 {
                                        ui.label(format!(
                                            "{} ({} library · {} workspace · {})",
                                            counted(
                                                sum.total_files as u64,
                                                "authored file",
                                                "authored files",
                                            ),
                                            number(sum.asset_files as u64),
                                            number(sum.workspace_files as u64),
                                            counted(sum.total_edits as u64, "edit", "edits"),
                                        ));
                                    } else {
                                        ui.label(format!(
                                            "{} ({} current in library)",
                                            counted(
                                                sum.total_files as u64,
                                                "verified file contribution",
                                                "verified file contributions",
                                            ),
                                            number(active_library_files as u64),
                                        ));
                                    }
                                } else if workspace_files > 0 && active_library_files == 0 {
                                    ui.label(format!(
                                        "{} ({})",
                                        counted(
                                            workspace_files as u64,
                                            "workspace file",
                                            "workspace files",
                                        ),
                                        counted(
                                            workspace_edits as u64,
                                            "recorded write",
                                            "recorded writes",
                                        ),
                                    ));
                                } else {
                                    ui.label(format!(
                                        "{} owned by this persona",
                                        counted(
                                            (active_library_files + workspace_files) as u64,
                                            "authored file",
                                            "authored files",
                                        ),
                                    ));
                                }
                                ui.weak("Click to open Authored files");
                            }
                            ChipKind::Deliveries => {
                                ui.label(format!(
                                    "{} issued ({})",
                                    counted(package_count as u64, "package", "packages"),
                                    counted(
                                        package_files as u64,
                                        "packaged file",
                                        "packaged files",
                                    ),
                                ));
                                if checked_packages > 0 || unchecked_packages > 0 {
                                    let mut bits = Vec::new();
                                    if passed_packages > 0 {
                                        bits.push(format!("{passed_packages} checked ✓"));
                                    }
                                    if issue_packages > 0 {
                                        bits.push(format!("{issue_packages} with issues"));
                                    }
                                    if unchecked_packages > 0 {
                                        bits.push(format!("{unchecked_packages} unchecked"));
                                    }
                                    if !bits.is_empty() {
                                        ui.weak(bits.join(" · "));
                                    }
                                }
                                ui.weak("Click to open Delivered packages");
                            }
                            ChipKind::Activities => {
                                ui.label(format!(
                                    "{live_activities} live observed · {open_activities} open · {}",
                                    counted(
                                        total_activities as u64,
                                        "total activity",
                                        "total activities",
                                    ),
                                ));
                                if has_primary_act {
                                    ui.weak("Click to open activity timeline");
                                }
                            }
                            ChipKind::Decisions => {
                                ui.label(format!(
                                    "{} · {open_questions} open of {} · {}",
                                    counted(
                                        decisions_count as u64,
                                        "accepted decision",
                                        "accepted decisions",
                                    ),
                                    counted(
                                        total_questions as u64,
                                        "development question",
                                        "development questions",
                                    ),
                                    counted(
                                        trials_count as u64,
                                        "character change",
                                        "character changes",
                                    ),
                                ));
                                ui.weak("Click to open Character Lab");
                            }
                        });
                        if clicked {
                            if let Some(t) = target {
                                action = Some(t.clone());
                            }
                        }
                    }

                    // Dynamic Authored Output Mix pills (inline when wide, dedicated row below otherwise)
                    if inline_disciplines && !disciplines.is_empty() {
                        design::divider_v(ui, 28.0_f32);
                        draw_output_mix(ui, &mut action);
                    }
                });
                if !inline_disciplines && !disciplines.is_empty() {
                    ui.horizontal(|ui| {
                        draw_output_mix(ui, &mut action);
                    });
                }
                design::divider_h(ui);
            },
        );

        action
    }

    fn active_control_reason(&self, work: &str, persona: &str) -> Option<&str> {
        let controls = self.records("controls");
        let persona_scope = format!("persona:{persona}");
        let work_scope = format!("work:{work}");
        let find_scope = |target: &str| {
            controls
                .iter()
                .find(|c| c["state"] != "running" && s(c, "scope") == target)
        };
        let found = find_scope(&persona_scope)
            .or_else(|| find_scope(&work_scope))
            .or_else(|| find_scope("admission"))
            .or_else(|| find_scope("global"))?;
        let reason = s(found, "reason").trim();
        (!reason.is_empty()).then_some(reason)
    }

    pub(super) fn profile_work_and_deliveries(
        &self,
        ui: &mut Ui,
        person: &Value,
        snap: &ProfileWorkSnapshot<'_>,
    ) -> Option<ProfileWorkAction> {
        let id = s(person, "id");
        let person_name = self.label(id).to_owned();
        let p = theme::palette(ui);
        let records = self.records("participation");
        let participations: Vec<&Value> = self
            .home_index
            .participations
            .get(id)
            .into_iter()
            .flatten()
            .map(|i| &records[*i]["body"])
            .collect();
        let other: Vec<&Value> = participations
            .iter()
            .copied()
            .filter(|part| !snap.projects.contains_key(s(part, "work")))
            .collect();
        let mut projects: Vec<(&str, &[home_live::Observation<'_>])> = snap
            .projects
            .iter()
            .map(|(&work, obs)| (work, obs.as_slice()))
            .collect();
        projects.sort_by_key(|(work, _)| !self.runner_observation.has_worker(work, id));
        let mut action: Option<ProfileWorkAction> = None;
        let now = ai_personas::neural::now();

        if projects.is_empty() {
            let mut any_paused = false;
            let mut all_canceled = true;
            for part in &other {
                let summary = self.membership_summary(part);
                if let Some((_, note)) = summary.split_once("  ·  ") {
                    any_paused = true;
                    if !note.to_ascii_lowercase().contains("cancel") {
                        all_canceled = false;
                    }
                }
            }
            let scoped_part = (!self.work.is_empty())
                .then(|| other.iter().copied().find(|p| s(p, "work") == self.work))
                .flatten();
            let scoped_cont = scoped_part
                .map(|p| s(&p["continuation"], "kind"))
                .unwrap_or("");
            let any_waiting = other.iter().any(|p| {
                p["departure"].is_null()
                    && p["closed_by_activity"].is_null()
                    && matches!(s(&p["continuation"], "kind"), "wait" | "waiting")
            });
            let any_stopped = other.iter().any(|p| {
                p["departure"].is_null()
                    && p["closed_by_activity"].is_null()
                    && s(&p["continuation"], "kind") == "stop"
            });
            let (badge_label, badge_tint, badge_tip) = if matches!(
                self.runner_observation,
                RunnerObservation::Unavailable { .. }
            ) {
                (
                    "Runner unavailable",
                    theme::ACCENT,
                    "Live runner status is currently unavailable",
                )
            } else if other.is_empty() {
                (
                    "No invitations yet",
                    p.muted,
                    "This persona has not been invited to an activity yet",
                )
            } else if any_paused && all_canceled {
                (
                    "Canceled",
                    theme::ACCENT,
                    "Scheduling is currently canceled on this persona’s active scope",
                )
            } else if any_paused {
                (
                    "Paused",
                    p.amber,
                    "Scheduling is currently paused on this persona’s active scope",
                )
            } else if scoped_cont == "stop" {
                (
                    "☾ Stopped · stays asleep",
                    p.muted,
                    "Stopped on this task · messages alone won't wake a stopped persona",
                )
            } else if matches!(scoped_cont, "wait" | "waiting") {
                (
                    "◔ Waiting on this task",
                    theme::ACCENT,
                    "Waiting on an explicit trigger or human reply in the scoped task",
                )
            } else if any_waiting {
                (
                    "◔ Waiting",
                    theme::ACCENT,
                    "Waiting on a recorded trigger in an open activity",
                )
            } else if any_stopped {
                (
                    "☾ Stopped · stays asleep",
                    p.muted,
                    "Explicitly stopped · stays asleep until woken on a task",
                )
            } else {
                (
                    "Quiet · no active run",
                    p.muted,
                    "No active runner work observed right now",
                )
            };
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.label(design::caption("Live work", p.muted));
                status_pill(ui, badge_label, badge_tint, false, badge_tip);
                if other.len() > 1 && !self.work.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "· 0 active · {}",
                            counted((other.len() - 1) as u64, "other work", "other works")
                        ))
                        .size(11.0_f32)
                        .color(p.muted),
                    );
                }
            });
            ui.add_space(3.0_f32);
        } else {
            design::section_header(ui, "Current work", Some(&projects.len().to_string()));
        }
        for (work, observations) in &projects {
            let live_worker = self.runner_observation.has_worker(work, id);
            let has_unresolved = observations.iter().any(|obs| {
                matches!(obs, home_live::Observation::UnresolvedCall(_))
                    || matches!(obs, home_live::Observation::Tool(tool) if tool["state"] == "uncertain")
            });
            let kind_label = self
                .home_index
                .activity(work)
                .and_then(|a| activity_kind_label(&a.kind));
            let part_opt = participations
                .iter()
                .copied()
                .find(|part| s(part, "work") == *work);
            let part_meta = part_opt.map(|part| {
                let m_state = self.home_membership_state(part);
                let summary = self.membership_summary(part);
                let control_note = summary
                    .split_once("  ·  ")
                    .map(|(_, note)| note.to_owned());
                (m_state, control_note)
            });
            let paused_primary = !live_worker
                && !has_unresolved
                && part_meta
                    .as_ref()
                    .and_then(|(_, note)| note.as_deref())
                    .is_some();
            let (status_label, status_tint, show_dot, status_hover) = if live_worker {
                (
                    "Live now",
                    TEAL,
                    true,
                    "A runner worker is actively executing for this persona on this activity"
                        .to_owned(),
                )
            } else if has_unresolved {
                (
                    "Needs attention",
                    theme::ACCENT,
                    false,
                    "An unresolved call or uncertain tool outcome is recorded on this activity"
                        .to_owned(),
                )
            } else if let Some((m_state, Some(control_note))) = part_meta.as_ref() {
                let (unified_label, is_canceled) = unified_paused_badge(m_state, control_note);
                let badge_tint = if is_canceled { theme::ACCENT } else { p.amber };
                let reason_tip = self
                    .active_control_reason(work, id)
                    .map(|r| format!("{control_note}: {r}"))
                    .unwrap_or_else(|| "Scheduling control is active on this scope".to_owned());
                (unified_label, badge_tint, false, reason_tip)
            } else {
                (
                    "Recorded work",
                    theme::BLUE,
                    false,
                    "Recorded calls or queued tools on this activity without an active worker"
                        .to_owned(),
                )
            };
            let stripe_ink = p.ink_on(status_tint, p.panel);

            ui.push_id(("profile-current", work), |ui| {
                let resp = egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0_f32, p.border_for(status_tint)))
                    .shadow(p.shadow())
                    .corner_radius(8)
                    .inner_margin(egui::Margin {
                        left: 15,
                        right: 11,
                        top: 9,
                        bottom: 9,
                    })
                    .show(ui, |ui| {
                        let w = ui.available_width();
                        ui.set_width(w);
                        ui.set_max_width(w);
                        self.profile_activity_header(ui, work, id, &mut action);
                        ui.add_space(4.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            status_pill(ui, status_label, status_tint, show_dot, &status_hover);
                            if let Some(kind) = kind_label {
                                status_pill(ui, kind, p.muted, false, "Activity type");
                            }
                            if let Some((m_state, control_note)) = part_meta.as_ref() {
                                if !paused_primary {
                                    if let Some(control_note) = control_note.as_deref() {
                                        let reason_tip = self
                                            .active_control_reason(work, id)
                                            .map(|r| format!("{control_note}: {r}"))
                                            .unwrap_or_else(|| {
                                                "Scheduling control is active on this scope"
                                                    .to_owned()
                                            });
                                        if !live_worker {
                                            let (unified_label, is_canceled) =
                                                unified_paused_badge(m_state, control_note);
                                            let badge_tint = if is_canceled {
                                                theme::ACCENT
                                            } else {
                                                p.amber
                                            };
                                            status_pill(
                                                ui,
                                                unified_label,
                                                badge_tint,
                                                false,
                                                &reason_tip,
                                            );
                                        } else {
                                            status_pill(
                                                ui,
                                                control_note,
                                                p.amber,
                                                false,
                                                &reason_tip,
                                            );
                                        }
                                    } else if !live_worker
                                        && matches!(
                                            *m_state,
                                            "Resume requested"
                                                | "Chose to wait"
                                                | "Ready to continue"
                                        )
                                    {
                                        status_pill(
                                            ui,
                                            m_state,
                                            membership_status_tint(m_state, p.muted),
                                            false,
                                            "Current participation state",
                                        );
                                    }
                                }
                            }
                        });
                        ui.add_space(4.0_f32);
                        if let Some(reference) =
                            self.work_observations(ui, id, work, observations, now)
                        {
                            action = Some(ProfileWorkAction::Resource((*work).to_owned(), reference));
                        }
                    })
                    .response;
                let r = resp.rect;
                if r.height() > 16.0_f32 {
                    let bar = egui::Rect::from_min_max(
                        egui::pos2(r.left() + 3.0_f32, r.top() + 7.0_f32),
                        egui::pos2(r.left() + 6.5_f32, r.bottom() - 7.0_f32),
                    );
                    ui.painter().rect_filled(bar, 2, stripe_ink);
                }
                ui.add_space(6.0_f32);
            });
        }

        if !snap.owned_delivery_indices.is_empty() {
            ui.add_space(5.0_f32);
            self.profile_latest_deliveries(
                ui,
                &person_name,
                &snap.owned_delivery_indices,
                &mut action,
            );
        }

        if !other.is_empty() {
            ui.add_space(5.0_f32);
            let title = if projects.is_empty() {
                "Activities"
            } else {
                "Other activities"
            };
            design::section_header(ui, title, Some(&other.len().to_string()));
            let mut participation = |ui: &mut Ui, part: &Value| {
                let work = s(part, "work");
                let state = self.home_membership_state(part);
                let summary = self.membership_summary(part);
                let control_note = summary.split_once("  ·  ").map(|(_, note)| note);
                let (pill_label, state_tint, pill_hover) =
                    if let Some(control_note) = control_note {
                        let (unified_label, is_canceled) =
                            unified_paused_badge(state, control_note);
                        let tint = if is_canceled { theme::ACCENT } else { p.amber };
                        let hover = self
                            .active_control_reason(work, id)
                            .map(|r| format!("{control_note}: {r}"))
                            .unwrap_or_else(|| {
                                "Scheduling control is active on this scope".to_owned()
                            });
                        (unified_label, tint, hover)
                    } else {
                        (
                            state,
                            membership_status_tint(state, p.muted),
                            "Current participation status".to_owned(),
                        )
                    };
                let kind_label = self
                    .home_index
                    .activity(work)
                    .and_then(|a| activity_kind_label(&a.kind));
                let stripe_color = if state_tint == p.muted {
                    p.border
                } else {
                    p.ink_on(state_tint, p.panel)
                };
                ui.push_id(("profile-participation", work), |ui| {
                    let resp = egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .shadow(p.shadow())
                        .corner_radius(8)
                        .inner_margin(egui::Margin {
                            left: 15,
                            right: 11,
                            top: 6,
                            bottom: 6,
                        })
                        .show(ui, |ui| {
                            let w = ui.available_width();
                            ui.set_width(w);
                            ui.set_max_width(w);
                            self.profile_activity_header(ui, work, id, &mut action);
                            ui.add_space(3.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                status_pill(ui, pill_label, state_tint, false, &pill_hover);
                                if let Some(kind) = kind_label {
                                    status_pill(ui, kind, p.muted, false, "Activity type");
                                }
                            });
                            if let Some(reason) = part["continuation"]["reason"]
                                .as_str()
                                .or(part["continuation"]["purpose"].as_str())
                                .filter(|s| !s.is_empty())
                            {
                                ui.add_space(2.0_f32);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(excerpt(reason, 180))
                                            .size(theme::SMALL_TEXT)
                                            .color(p.muted),
                                    )
                                    .wrap(),
                                )
                                .on_hover_text(reason);
                            }
                        })
                        .response;
                    let r = resp.rect;
                    if r.height() > 16.0_f32 {
                        let bar = egui::Rect::from_min_max(
                            egui::pos2(r.left() + 3.0_f32, r.top() + 7.0_f32),
                            egui::pos2(r.left() + 6.5_f32, r.bottom() - 7.0_f32),
                        );
                        ui.painter().rect_filled(bar, 2, stripe_color);
                    }
                    ui.add_space(5.0_f32);
                });
            };
            let shown = other.len().min(5);
            for part in &other[..shown] {
                participation(ui, part);
            }
            if shown < other.len() {
                let more = counted(
                    (other.len() - shown) as u64,
                    "more activity",
                    "more activities",
                );
                ui.collapsing(more, |ui| {
                    for part in &other[shown..] {
                        participation(ui, part);
                    }
                });
            }
        }
        action
    }

    pub(super) fn apply_profile_work_action(
        &mut self,
        ctx: &egui::Context,
        id: &str,
        target: ProfileWorkAction,
    ) {
        match target {
            ProfileWorkAction::Timeline(work) => {
                self.open_home_activity(&work);
                self.live_board.show_person_timeline(&work, id);
            }
            ProfileWorkAction::Message(work) => self.open_home_message(&work, id),
            ProfileWorkAction::EarlierWork(work) => self.open_sources(ctx, &work, Some(id)),
            ProfileWorkAction::Resource(work, reference) => {
                self.open_home_activity(&work);
                self.open_resource(ctx, reference);
            }
            ProfileWorkAction::OpenDelivery(reference, work) => {
                self.open_home_delivery(&reference, &work);
            }
            ProfileWorkAction::ProfileTab(view) => {
                self.profile_view = view;
            }
            ProfileWorkAction::CharacterLab => {
                self.tool = Some(Tool::Character);
            }
        }
    }

    fn profile_latest_deliveries(
        &self,
        ui: &mut Ui,
        person_name: &str,
        owned_delivery_indices: &[usize],
        action: &mut Option<ProfileWorkAction>,
    ) {
        if owned_delivery_indices.is_empty() {
            return;
        }
        let packages = self.records("deliveries");
        let recent: Vec<&Value> = owned_delivery_indices
            .iter()
            .take(2)
            .filter_map(|&idx| packages.get(idx))
            .collect();
        if recent.is_empty() {
            return;
        }
        let p = theme::palette(ui);
        let shows_other_works = !self.work.is_empty()
            && recent.iter().any(|d| s(&d["body"], "work") != self.work);
        let heading = if shows_other_works {
            format!("Latest deliveries by {person_name} · All works")
        } else {
            format!("Latest deliveries by {person_name}")
        };
        let all_label = if ui.available_width() >= 500.0_f32 {
            format!("Delivered packages ({}) →", owned_delivery_indices.len())
        } else {
            format!("All packages ({}) →", owned_delivery_indices.len())
        };
        if ui.available_width() >= 420.0_f32 {
            egui::Sides::new()
                .height(20.0_f32)
                .shrink_left()
                .spacing(8.0_f32)
                .show(
                    ui,
                    |ui| {
                        ui.add(egui::Label::new(design::caption(&heading, p.muted)).truncate())
                            .on_hover_text(&heading);
                    },
                    |ui| {
                        if ui
                            .link(RichText::new(&all_label).size(11.5_f32))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("View all packages delivered by this persona")
                            .clicked()
                        {
                            *action = Some(ProfileWorkAction::ProfileTab(ProfileView::Packages));
                        }
                    },
                );
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::Label::new(design::caption(&heading, p.muted)).truncate())
                    .on_hover_text(&heading);
                if ui
                    .link(RichText::new(&all_label).size(11.5_f32))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("View all packages delivered by this persona")
                    .clicked()
                {
                    *action = Some(ProfileWorkAction::ProfileTab(ProfileView::Packages));
                }
            });
        }
        ui.add_space(2.0_f32);
        design::divider_h(ui);
        ui.add_space(5.0_f32);

        let asset_meta = self.cached_asset_meta(ui);
        let avail = ui.available_width().floor().max(160.0_f32);
        let cols = if recent.len() >= 2 && avail >= 680.0_f32 {
            2
        } else {
            1
        };
        let gap = 8.0_f32;
        let usable = (avail - gap * (cols - 1) as f32).max(0.0_f32);
        let base_card_w = (usable / cols as f32).floor().max(150.0_f32);
        let remainder = if base_card_w * cols as f32 <= usable {
            (usable - base_card_w * cols as f32).floor() as usize
        } else {
            0
        };
        let pad_x = 11_i8;
        let base_spacing_x = ui.spacing().item_spacing.x;

        let draw_delivery = |ui: &mut Ui,
                             delivery: &Value,
                             inner_w: f32,
                             action: &mut Option<ProfileWorkAction>| {
            let b = &delivery["body"];
            let href = inbox::handle(delivery);
            let work = s(b, "work");
            let title_txt = s(b, "title");
            let display_title = if title_txt.trim().is_empty() {
                href.as_str()
            } else {
                title_txt
            };
            let (raw_scope_label, scope_tint) = delivery_desk::scope(b);
            // Unify wording with Inbox ("Claims complete" instead of overclaiming "Complete").
            let scope_label = if s(b, "scope") == "claimed_complete" {
                "Claims complete"
            } else {
                raw_scope_label
            };
            let check_badge = self.delivery_check_summary(&href).and_then(|summary| {
                if summary.has_issues() {
                    Some((
                        format!(
                            "⚠ {}",
                            counted(summary.issues.max(1) as u64, "check issue", "check issues")
                        ),
                        theme::ACCENT,
                        summary.hover_text(),
                    ))
                } else if summary.all_passed() {
                    Some((
                        format!(
                            "✓ {} passed",
                            counted(summary.passed.max(1) as u64, "check", "checks")
                        ),
                        theme::GREEN,
                        summary.hover_text(),
                    ))
                } else if summary.total > 0 {
                    Some((
                        counted(summary.total as u64, "check", "checks"),
                        theme::BLUE,
                        summary.hover_text(),
                    ))
                } else {
                    None
                }
            });
            let files: Vec<&str> = b["artifacts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let mut counts: BTreeMap<&'static str, (usize, Color32)> = BTreeMap::new();
            for f in &files {
                let path = asset_meta
                    .get(*f)
                    .map(|(p, _)| p.as_str())
                    .filter(|p| !p.is_empty())
                    .unwrap_or(f);
                let (tag, col) = widgets::format_pill(path);
                counts.entry(tag).or_insert((0, col)).0 += 1;
            }
            let activity_name = self.work_name(work);

            ui.push_id(("profile-recent-delivery", &href), |ui| {
                let frame_resp = egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .shadow(p.shadow())
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(pad_x, 6))
                    .show(ui, |ui| {
                        ui.set_width(inner_w);
                        ui.set_max_width(inner_w);
                        ui.horizontal_wrapped(|ui| {
                            status_pill(
                                ui,
                                scope_label,
                                scope_tint,
                                false,
                                "Delivery completion scope",
                            );
                            if let Some((_, rev)) = href.rsplit_once('@') {
                                status_pill(ui, &format!("v{rev}"), p.muted, false, &href);
                            }
                            if let Some((ref label, col, ref hover)) = check_badge {
                                status_pill(ui, label, col, false, hover);
                            }
                        });
                        ui.add_space(2.0_f32);
                        let mut job = egui::WidgetText::from(
                            design::semibold(display_title, 13.5_f32).color(p.text),
                        )
                        .into_layout_job(
                            ui.style(),
                            egui::FontSelection::Default,
                            egui::Align::Min,
                        );
                        Arc::make_mut(&mut job).wrap.max_rows = 2;
                        if ui
                            .add(
                                egui::Label::new(job)
                                    .wrap()
                                    .sense(egui::Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_ui(|ui| {
                                ui.label(display_title);
                                ui.weak(&href);
                                ui.weak("Click to open package in Delivery Desk");
                            })
                            .clicked()
                        {
                            *action = Some(ProfileWorkAction::OpenDelivery(
                                href.clone(),
                                work.to_owned(),
                            ));
                        }
                        if !activity_name.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(excerpt(&activity_name, 74))
                                        .size(11.0_f32)
                                        .color(p.muted),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&activity_name);
                        }
                        ui.add_space(3.0_f32);
                        egui::Sides::new()
                            .height(22.0_f32)
                            .shrink_left()
                            .spacing(6.0_f32)
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().interact_size.y = 22.0_f32;
                                    if files.len() == 1 {
                                        let fref = files[0];
                                        let (path, bytes) = asset_meta
                                            .get(fref)
                                            .map(|(p, sz)| {
                                                (
                                                    if p.is_empty() { fref } else { p.as_str() },
                                                    *sz,
                                                )
                                            })
                                            .unwrap_or((fref, None));
                                        let (tag, col) = widgets::format_pill(path);
                                        let base = path_basename(path);
                                        let label = match bytes {
                                            Some(sz) => format!(
                                                "{base} · {}",
                                                crate::desktop::fmt::format_bytes(sz)
                                            ),
                                            None => base.to_owned(),
                                        };
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            mono_format_pill(ui, tag, col);
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&label)
                                                        .size(11.5_f32)
                                                        .color(p.muted),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_ui(|ui| {
                                                ui.label(path);
                                                if let Some(sz) = bytes {
                                                    ui.weak(format!(
                                                        "{} ({})",
                                                        crate::desktop::fmt::format_bytes(sz),
                                                        counted(sz, "byte", "bytes"),
                                                    ));
                                                }
                                            });
                                        });
                                    } else {
                                        let mut sorted_counts: Vec<(&'static str, usize, Color32)> =
                                            counts
                                                .iter()
                                                .map(|(&tag, &(n, col))| (tag, n, col))
                                                .collect();
                                        sorted_counts.sort_by(|a, b| {
                                            b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0))
                                        });
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new(counted(
                                                    files.len() as u64,
                                                    "file",
                                                    "files",
                                                ))
                                                .small()
                                                .color(p.muted),
                                            );
                                            for (tag, n, col) in sorted_counts.iter().take(4) {
                                                mono_format_pill(ui, &format!("{n} {tag}"), *col);
                                            }
                                            if sorted_counts.len() > 4 {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "+{}",
                                                        counted(
                                                            (sorted_counts.len() - 4) as u64,
                                                            "type",
                                                            "types"
                                                        )
                                                    ))
                                                    .small()
                                                    .color(p.muted),
                                                );
                                            }
                                        });
                                    }
                                },
                                |ui| {
                                    if ui
                                        .small_button("Open package →")
                                        .on_hover_ui(|ui| {
                                            ui.label(format!(
                                                "Inspect {display_title} in Delivery Desk"
                                            ));
                                        })
                                        .clicked()
                                    {
                                        *action = Some(ProfileWorkAction::OpenDelivery(
                                            href.clone(),
                                            work.to_owned(),
                                        ));
                                    }
                                },
                            );
                    })
                    .response;
                design::specimen_card_chrome(
                    ui.painter(),
                    frame_resp.rect,
                    8.0_f32,
                    Some(scope_tint),
                    p,
                    p.dark,
                );
            });
        };

        if cols == 2 {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (col_idx, &delivery) in recent.iter().enumerate() {
                    let card_w = base_card_w + if col_idx < remainder { 1.0_f32 } else { 0.0_f32 };
                    let inner_w = (card_w - 2.0_f32 * f32::from(pad_x)).max(120.0_f32);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.x = base_spacing_x;
                        ui.set_width(card_w);
                        ui.set_max_width(card_w);
                        draw_delivery(ui, delivery, inner_w, action);
                    });
                }
            });
        } else {
            let inner_w = (base_card_w - 2.0_f32 * f32::from(pad_x)).max(120.0_f32);
            for (i, &delivery) in recent.iter().enumerate() {
                ui.vertical(|ui| {
                    ui.set_width(base_card_w);
                    ui.set_max_width(base_card_w);
                    draw_delivery(ui, delivery, inner_w, action);
                });
                if i + 1 < recent.len() {
                    ui.add_space(4.0_f32);
                }
            }
        }
    }

    fn profile_activity_header(
        &self,
        ui: &mut Ui,
        work: &str,
        id: &str,
        action: &mut Option<ProfileWorkAction>,
    ) {
        let activity = self.home_index.activity(work);
        let name = activity
            .map(|a| a.title.as_str())
            .filter(|t| !t.is_empty())
            .unwrap_or(work);
        let title = |ui: &mut Ui| {
            // The activity title can be the full original brief. Keep actions and
            // the live reply in reach for activities with a multi-paragraph brief.
            let mut job = egui::WidgetText::from(
                design::semibold(name, 14.0_f32).color(theme::palette(ui).text),
            )
                .into_layout_job(
                    ui.style(),
                    egui::FontSelection::Default,
                    egui::Align::Min,
                );
            Arc::make_mut(&mut job).wrap.max_rows = 2;
            ui.add(egui::Label::new(job).wrap())
                .on_hover_text(format!("{name}\n{work}"));
        };
        let Some(activity) = activity else {
            title(ui);
            return;
        };
        let member = activity.members.iter().any(|person| person == id);
        let person = self.label(id);
        let quiet_action = |ui: &mut Ui, caption: &str, description: String| {
            let response = theme::ghost_btn(ui, caption);
            response.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    ui.is_enabled(),
                    &description,
                )
            });
            response.on_hover_text(description).clicked()
        };
        let message_action = |ui: &mut Ui, description: String| {
            let response = theme::tinted_btn(ui, "Message", TEAL);
            response.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    ui.is_enabled(),
                    &description,
                )
            });
            response.on_hover_text(description).clicked()
        };
        if ui.available_width() >= 540.0_f32 {
            egui::Sides::new()
                .height(24.0_f32)
                .shrink_left()
                .spacing(8.0_f32)
                .show(
                    ui,
                    |ui| {
                        title(ui);
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        if quiet_action(
                            ui,
                            "Earlier work",
                            format!("Files from earlier activities used by {person} in {name}"),
                        ) {
                            *action = Some(ProfileWorkAction::EarlierWork(work.into()));
                        }
                        if member && message_action(ui, format!("Message {person} in {name}")) {
                            *action = Some(ProfileWorkAction::Message(work.into()));
                        }
                        if quiet_action(
                            ui,
                            "Timeline",
                            format!("Open {person}’s timeline in {name}"),
                        ) {
                            *action = Some(ProfileWorkAction::Timeline(work.into()));
                        }
                    },
                );
        } else {
            title(ui);
            ui.add_space(4.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                if quiet_action(
                    ui,
                    "Timeline",
                    format!("Open {person}’s timeline in {name}"),
                ) {
                    *action = Some(ProfileWorkAction::Timeline(work.into()));
                }
                if member && message_action(ui, format!("Message {person} in {name}")) {
                    *action = Some(ProfileWorkAction::Message(work.into()));
                }
                if quiet_action(
                    ui,
                    "Earlier work",
                    format!("Files from earlier activities used by {person} in {name}"),
                ) {
                    *action = Some(ProfileWorkAction::EarlierWork(work.into()));
                }
            });
        }
    }
}
