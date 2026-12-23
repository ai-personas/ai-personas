use super::*;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

const COMPACT_ARTIFACT_PADDING: i8 = 7;
const ARTIFACT_ROW_GAP: f32 = 4.0_f32;
const STUDIO_OVERVIEW_CACHE_ID: &str = "workspace-studio-overview-cache";
const COLLAB_MAP_CACHE_ID: &str = "workspace-collab-map-cache";
const ASSET_PROBES_CACHE_ID: &str = "workspace-asset-probes-cache";
const BREAKDOWN_CACHE_ID: &str = "workspace-artifact-breakdown-cache";
const ARTIFACTS_TAB_SESSION_ID: &str = "workspace-artifacts-tab-session";
const ARTIFACTS_SHOW_ALL_ID: &str = "workspace-artifacts-show-all";

pub(super) fn paint_bottom_scroll_fade(ui: &Ui, rect: egui::Rect, bg: Color32) {
    let h = 18.0_f32.min(rect.height() * 0.4_f32);
    if h <= 1.0_f32 || rect.width() <= 1.0_f32 {
        return;
    }
    let fade_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left(), rect.bottom() - h),
        rect.right_bottom(),
    );
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(fade_rect.left_top(), Color32::TRANSPARENT);
    mesh.colored_vertex(fade_rect.right_top(), Color32::TRANSPARENT);
    mesh.colored_vertex(fade_rect.right_bottom(), bg);
    mesh.colored_vertex(fade_rect.left_bottom(), bg);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    ui.painter().with_clip_rect(rect).add(mesh);
}

fn paint_sidebar_toggle_btn(ui: &mut Ui, open: bool, p: theme::Palette) -> bool {
    let (fill, ink, stroke) = if open {
        (
            p.hover,
            p.ink_on(p.text, p.hover),
            Stroke::new(0.85_f32, p.border),
        )
    } else {
        (
            p.field,
            p.ink_on(p.muted, p.field),
            Stroke::new(0.75_f32, p.hairline),
        )
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(26.0_f32, 22.0_f32), egui::Sense::click());
    let hovered = resp.hovered() || resp.has_focus();
    let paint_fill = if hovered && !open { p.hover } else { fill };
    let paint_stroke = if hovered {
        Stroke::new(0.95_f32, p.border)
    } else {
        stroke
    };
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(rect, 5.0_f32, paint_fill, paint_stroke, egui::StrokeKind::Inside);
        // Crisp 12x10 sidebar pane glyph: outer frame + vertical divider + shaded left rail when open
        let glyph = egui::Rect::from_center_size(rect.center(), egui::vec2(13.0_f32, 10.0_f32));
        let div_x = glyph.left() + 4.5_f32;
        if open {
            let rail = egui::Rect::from_min_max(glyph.min, egui::pos2(div_x, glyph.bottom()));
            painter.rect_filled(rail, 1.0_f32, ink.gamma_multiply(0.32_f32));
        }
        painter.rect_stroke(
            glyph,
            1.5_f32,
            Stroke::new(1.1_f32, ink),
            egui::StrokeKind::Inside,
        );
        painter.line_segment(
            [egui::pos2(div_x, glyph.top() + 0.5_f32), egui::pos2(div_x, glyph.bottom() - 0.5_f32)],
            Stroke::new(1.0_f32, ink),
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(if open {
            "Hide file tree drawer (Ctrl+B)"
        } else {
            "Show file tree drawer (Ctrl+B)"
        })
        .clicked()
}

fn asset_id_from_ref(reference: &str) -> &str {
    let stripped = reference.strip_prefix("asset:").unwrap_or(reference);
    stripped.rsplit_once('@').map_or(stripped, |(id, _)| id)
}

fn join_pegboard_field(peg: &Value, key: &str) -> String {
    peg[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Clone, Default)]
struct ArtifactsTabSession {
    root: PathBuf,
    last_frame: u64,
    user_selected_project: bool,
    auto_selected_workspace: bool,
}

fn probe_badge(path: &str, media: Option<&str>) -> crate::desktop::renderers::FormatPresentation {
    crate::desktop::renderers::probe_path(path, media)
}

fn lazy_hover_text(resp: egui::Response, text: impl FnOnce() -> String) -> egui::Response {
    resp.on_hover_ui(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.add(egui::Label::new(text()));
    })
}

fn ends_with_ascii_ci(text: &str, suffix: &str) -> bool {
    text.len() >= suffix.len()
        && text.as_bytes()[text.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

struct CachedStudioMessage {
    event: Value,
    excerpt: String,
}

struct CachedOutcome {
    heading: String,
    description: String,
    unowned: bool,
    gap: bool,
    accepted_handoff: Option<String>,
    remaining: Vec<String>,
}

struct CachedHandoff {
    route: String,
    badge: String,
    reference: String,
    reason: String,
}

struct StudioOverviewCache {
    root: PathBuf,
    work: String,
    home_gen: u64,
    events_len: usize,
    cursor: i64,
    assets_version: u64,
    assets_len: usize,
    messages: Vec<CachedStudioMessage>,
    assets: Vec<Value>,
    outcomes: Vec<CachedOutcome>,
    handoffs_count: String,
    handoffs: Vec<CachedHandoff>,
}

impl StudioOverviewCache {
    fn matches(&self, app: &App) -> bool {
        self.home_gen == app.home_index.generation
            && self.events_len == app.events.len()
            && self.cursor == app.cursor
            && self.assets_version == app.snapshot.assets_version
            && self.assets_len == app.snapshot.assets.len()
            && self.work == app.work
            && self.root == app.root
    }
}

struct CollabPerson {
    id: String,
    label: String,
    color: Color32,
}

struct CollabMapCache {
    root: PathBuf,
    work: String,
    home_gen: u64,
    events_len: usize,
    cursor: i64,
    people: Vec<CollabPerson>,
    links: Vec<((usize, usize), usize)>,
}

impl CollabMapCache {
    fn matches(&self, app: &App) -> bool {
        self.home_gen == app.home_index.generation
            && self.events_len == app.events.len()
            && self.cursor == app.cursor
            && self.work == app.work
            && self.root == app.root
    }
}

#[derive(Clone, Copy)]
struct CachedAssetProbe {
    is_retired: bool,
    is_current: bool,
    ext_tag: &'static str,
    ext_col: Color32,
    ext_discipline: &'static str,
    ext_display_name: &'static str,
}

struct WorkspaceAssetProbes {
    root: PathBuf,
    assets_version: u64,
    assets_len: usize,
    active_count: usize,
    probes: Vec<CachedAssetProbe>,
}

impl WorkspaceAssetProbes {
    fn matches(&self, app: &App) -> bool {
        self.assets_version == app.snapshot.assets_version
            && self.assets_len == app.snapshot.assets.len()
            && self.root == app.root
    }
}

struct SpecimenCard {
    reference: String,
    path: String,
    filename: String,
    ext_tag: &'static str,
    ext_col: Color32,
    ext_hover: String,
    has_pegboard: bool,
    pegboard_purpose: String,
    pegboard_deps: String,
    pegboard_tests: String,
    pegboard_limits: String,
    adapted_from: Option<String>,
    active_warnings: Vec<Value>,
    author_id: String,
    author_color_base: Color32,
    author_is_persona: bool,
    credit: String,
    work_id: String,
    rev: Option<u64>,
    size_label: String,
    sub_line: String,
    meta_line: String,
    stamp_utc: String,
}

struct BreakdownCache {
    root: PathBuf,
    assets_version: u64,
    assets_len: usize,
    home_gen: u64,
    asset_owner: String,
    asset_work: String,
    retired_assets: bool,
    raw_filter: String,
    active_dir: String,
    show_all: bool,
    in_scope_total: usize,
    scope_note: Option<String>,
    summary_text: String,
    specimens: Vec<SpecimenCard>,
}

impl BreakdownCache {
    fn matches(&self, app: &App, raw_filter: &str, active_dir: &str, show_all: bool) -> bool {
        self.assets_version == app.snapshot.assets_version
            && self.assets_len == app.snapshot.assets.len()
            && self.home_gen == app.home_index.generation
            && self.retired_assets == app.retired_assets
            && self.asset_owner == app.asset_owner
            && self.asset_work == app.asset_work
            && self.raw_filter == raw_filter
            && self.active_dir == active_dir
            && self.show_all == show_all
            && self.root == app.root
    }
}

fn compact_artifact_badge_paint(ui: &mut Ui, tag: &str, color: Color32) -> egui::Response {
    let p = theme::palette(ui);
    let tint = p.ink(color);
    let fill = tint.gamma_multiply(0.14_f32);
    let ink = p.ink_on(color, fill);
    let galley = egui::WidgetText::from(design::mono_bold(tag, 9.5_f32)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let pad = egui::vec2(5.0_f32, 1.5_f32);
    let size = egui::vec2(
        galley.size().x + pad.x * 2.0_f32,
        galley.size().y + pad.y * 2.0_f32,
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect(
        rect,
        4,
        fill,
        Stroke::new(0.75_f32, tint.gamma_multiply(0.42_f32)),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        egui::pos2(
            rect.left() + pad.x,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
    resp
}

fn compact_artifact_badge_fixed_w(
    ui: &mut Ui,
    tag: &str,
    color: Color32,
    min_w: f32,
    hover: &str,
) {
    let p = theme::palette(ui);
    let tint = p.ink(color);
    let fill = tint.gamma_multiply(0.14_f32);
    let ink = p.ink_on(color, fill);
    let galley = egui::WidgetText::from(design::mono_bold(tag, 9.5_f32)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let pad = egui::vec2(5.0_f32, 1.5_f32);
    let size = egui::vec2(
        (galley.size().x + pad.x * 2.0_f32).max(min_w),
        galley.size().y + pad.y * 2.0_f32,
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect(
        rect,
        4,
        fill,
        Stroke::new(0.75_f32, tint.gamma_multiply(0.42_f32)),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        egui::pos2(
            rect.center().x - galley.size().x * 0.5_f32,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
    if !hover.is_empty() {
        resp.on_hover_text(hover);
    }
}

fn compact_artifact_badge(ui: &mut Ui, tag: &str, color: Color32, hover: &str) {
    let resp = compact_artifact_badge_paint(ui, tag, color);
    if !hover.is_empty() {
        resp.on_hover_text(hover);
    }
}

fn compact_artifact_badge_lazy(
    ui: &mut Ui,
    tag: &str,
    color: Color32,
    hover: impl FnOnce() -> String,
) {
    let resp = compact_artifact_badge_paint(ui, tag, color);
    lazy_hover_text(resp, hover);
}

fn ribbon_divider(ui: &mut Ui, p: theme::Palette) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(5.0_f32, 18.0_f32), egui::Sense::hover());
    ui.painter().line_segment(
        [
            egui::pos2(r.center().x, r.top() + 2.0_f32),
            egui::pos2(r.center().x, r.bottom() - 2.0_f32),
        ],
        Stroke::new(1.0_f32, p.hairline),
    );
}

impl App {
    fn is_persona_fast(&self, id: &str) -> bool {
        !id.is_empty() && self.home_index.persona_labels.contains_key(id)
    }

    fn work_title_str<'a>(&'a self, work: &'a str) -> &'a str {
        self.home_index
            .activity(work)
            .map(|a| a.title.as_str())
            .unwrap_or(work)
    }

    fn cached_studio_overview(&self, ctx: &egui::Context) -> Arc<StudioOverviewCache> {
        let id = egui::Id::new(STUDIO_OVERVIEW_CACHE_ID);
        if let Some(cached) = ctx.data(|d| d.get_temp::<Arc<StudioOverviewCache>>(id)) {
            if cached.matches(self) {
                return cached;
            }
        }
        let messages: Vec<CachedStudioMessage> = self
            .events
            .iter()
            .rev()
            .filter(|e| {
                e["work"] == self.work
                    && matches!(
                        s(e, "kind"),
                        "message"
                            | "reply"
                            | "request_reply"
                            | "requester_message"
                            | "requester_review"
                    )
            })
            .take(3)
            .map(|e| CachedStudioMessage {
                excerpt: document::excerpt(s(&e["body"], "text"), 230),
                event: e.clone(),
            })
            .collect();
        let assets: Vec<Value> = self
            .snapshot
            .assets
            .iter()
            .filter(|a| {
                a["body"]["work"] == self.work
                    && a["body"]["retired"] != true
                    && a["current"] != false
            })
            .take(6)
            .cloned()
            .collect();
        let outcomes: Vec<CachedOutcome> = self
            .records("outcomes")
            .iter()
            .filter(|o| o["body"]["work"] == self.work)
            .map(|outcome| {
                let b = &outcome["body"];
                let reference = format!(
                    "outcome:{}@{}",
                    s(&outcome["reference"], "id"),
                    outcome["reference"]["revision"]
                );
                let ownership = &self.snapshot.status["outcome_ownership"][&reference];
                let withdrawn = ownership["state"] == "withdrawn" || s(b, "state") == "withdrawn";
                let unowned = !withdrawn && ownership["state"] == "unowned";
                let gap = !withdrawn
                    && matches!(
                        ownership["state"].as_str(),
                        Some("follow_through_gap" | "unowned")
                    );
                let description = s(b, "description");
                let prefix = if withdrawn {
                    "Withdrawn · "
                } else if gap {
                    "Follow-through gap · "
                } else {
                    ""
                };
                let heading = format!(
                    "{prefix}{} · {}",
                    if unowned {
                        "Unowned"
                    } else {
                        self.label(s(b, "owner"))
                    },
                    excerpt(description, 55)
                );
                let remaining = b["remaining"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|item| !item.trim().is_empty())
                    .map(str::to_owned)
                    .collect();
                CachedOutcome {
                    heading,
                    description: description.to_owned(),
                    unowned,
                    gap,
                    accepted_handoff: ownership["accepted_handoff"].as_str().map(str::to_owned),
                    remaining,
                }
            })
            .collect();
        let handoffs: Vec<CachedHandoff> = self
            .records("handoffs")
            .iter()
            .filter(|h| h["work"] == self.work)
            .map(|h| CachedHandoff {
                route: format!("{} → {}", self.label(s(h, "from")), self.label(s(h, "to"))),
                badge: if h["basis_current"] == false {
                    "Original scope changed".to_owned()
                } else {
                    s(h, "state").to_owned()
                },
                reference: s(h, "reference").to_owned(),
                reason: h["answer"]["reason"]
                    .as_str()
                    .unwrap_or(s(h, "reason"))
                    .to_owned(),
            })
            .collect();
        let built = Arc::new(StudioOverviewCache {
            root: self.root.clone(),
            work: self.work.clone(),
            home_gen: self.home_index.generation,
            events_len: self.events.len(),
            cursor: self.cursor,
            assets_version: self.snapshot.assets_version,
            assets_len: self.snapshot.assets.len(),
            messages,
            assets,
            outcomes,
            handoffs_count: handoffs.len().to_string(),
            handoffs,
        });
        ctx.data_mut(|d| d.insert_temp(id, Arc::clone(&built)));
        built
    }

    fn cached_collab_map(&self, ctx: &egui::Context) -> Arc<CollabMapCache> {
        let id = egui::Id::new(COLLAB_MAP_CACHE_ID);
        if let Some(cached) = ctx.data(|d| d.get_temp::<Arc<CollabMapCache>>(id)) {
            if cached.matches(self) {
                return cached;
            }
        }
        let member_set: HashSet<&str> = if self.work.is_empty() {
            HashSet::new()
        } else {
            self.records("participation")
                .iter()
                .filter(|r| r["body"]["work"] == self.work)
                .map(|r| s(&r["body"], "persona"))
                .collect()
        };
        let people: Vec<CollabPerson> = self
            .records("personas")
            .iter()
            .filter_map(|p| {
                let b = &p["body"];
                let pid = s(b, "id");
                if !self.work.is_empty() && !member_set.contains(pid) {
                    return None;
                }
                Some(CollabPerson {
                    id: pid.to_owned(),
                    label: s(b, "label").to_owned(),
                    color: self.color(pid),
                })
            })
            .collect();
        let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(people.len());
        for (idx, person) in people.iter().enumerate() {
            by_id.entry(person.id.as_str()).or_insert(idx);
        }
        let mut links_map = BTreeMap::<(usize, usize), usize>::new();
        for e in self
            .events
            .iter()
            .filter(|e| e["work"] == self.work && e["kind"] == "message")
        {
            if let (Some(&a), Some(&b)) = (by_id.get(s(e, "actor")), by_id.get(s(e, "target"))) {
                if a != b {
                    *links_map.entry((a, b)).or_default() += 1;
                }
            }
        }
        let built = Arc::new(CollabMapCache {
            root: self.root.clone(),
            work: self.work.clone(),
            home_gen: self.home_index.generation,
            events_len: self.events.len(),
            cursor: self.cursor,
            people,
            links: links_map.into_iter().collect(),
        });
        ctx.data_mut(|d| d.insert_temp(id, Arc::clone(&built)));
        built
    }

    fn cached_asset_probes(&self, ctx: &egui::Context) -> Arc<WorkspaceAssetProbes> {
        let id = egui::Id::new(ASSET_PROBES_CACHE_ID);
        if let Some(cached) = ctx.data(|d| d.get_temp::<Arc<WorkspaceAssetProbes>>(id)) {
            if cached.matches(self) {
                return cached;
            }
        }
        let mut probes = Vec::with_capacity(self.snapshot.assets.len());
        let mut active_count = 0usize;
        for asset in self.snapshot.assets.iter() {
            let b = &asset["body"];
            let path = s(b, "path");
            let media = s(asset, "media");
            let fmt = probe_badge(path, (!media.is_empty()).then_some(media));
            let is_retired = b["retired"] == true;
            let is_current = asset["current"] != false;
            if !is_retired && is_current {
                active_count += 1;
            }
            probes.push(CachedAssetProbe {
                is_retired,
                is_current,
                ext_tag: fmt.tag,
                ext_col: fmt.color,
                ext_discipline: fmt.discipline,
                ext_display_name: fmt.display_name,
            });
        }
        let built = Arc::new(WorkspaceAssetProbes {
            root: self.root.clone(),
            assets_version: self.snapshot.assets_version,
            assets_len: self.snapshot.assets.len(),
            active_count,
            probes,
        });
        ctx.data_mut(|d| d.insert_temp(id, Arc::clone(&built)));
        built
    }

    fn cached_artifact_breakdown(
        &self,
        ctx: &egui::Context,
        raw_filter: &str,
        active_dir: &str,
        show_all: bool,
    ) -> Arc<BreakdownCache> {
        let id = egui::Id::new(BREAKDOWN_CACHE_ID);
        if let Some(cached) = ctx.data(|d| d.get_temp::<Arc<BreakdownCache>>(id)) {
            if cached.matches(self, raw_filter, active_dir, show_all) {
                return cached;
            }
        }
        let probe_cache = self.cached_asset_probes(ctx);
        let specimen_cap = if show_all { 400usize } else { 12usize };

        let mut active_files = 0usize;
        let mut retired_files = 0usize;
        let mut in_scope_total = 0usize;
        let mut top_folders: HashSet<&str> = HashSet::new();
        let mut formats_seen: HashSet<&'static str> = HashSet::new();
        let mut specimens: Vec<SpecimenCard> = Vec::with_capacity(if show_all { 64 } else { 12 });

        let breakdown_filter = (!raw_filter.is_empty())
            .then(|| artifact_library::BreakdownFilter::parse(raw_filter));
        let show_work = self.home_index.activities.len() > 1 && self.asset_work.is_empty();

        for (asset, probe) in self.snapshot.assets.iter().zip(probe_cache.probes.iter()) {
            let b = &asset["body"];
            if (!self.asset_owner.is_empty() && b["owner"] != self.asset_owner)
                || (!self.asset_work.is_empty() && b["work"] != self.asset_work)
            {
                continue;
            }
            let path = s(b, "path");
            let mut split_cached: Option<(&str, &str)> = None;
            if probe.is_retired {
                retired_files += 1;
                if !self.retired_assets {
                    continue;
                }
            } else {
                if !probe.is_current {
                    continue;
                }
                active_files += 1;
                let (folder, filename) = ai_personas::library_folders::split(path);
                split_cached = Some((folder, filename));
                if let Some(root_folder) = folder.split('/').next().filter(|seg| !seg.is_empty()) {
                    top_folders.insert(root_folder);
                }
                formats_seen.insert(probe.ext_tag);
                if self.retired_assets {
                    continue;
                }
            }

            let (folder, filename) =
                split_cached.unwrap_or_else(|| ai_personas::library_folders::split(path));
            if !active_dir.is_empty() {
                let in_dir = folder == active_dir
                    || folder
                        .strip_prefix(active_dir)
                        .is_some_and(|rest| rest.starts_with('/'));
                if !in_dir {
                    continue;
                }
            }

            if let Some(filter) = &breakdown_filter {
                if !filter.matches(
                    path,
                    s(asset, "media"),
                    probe.ext_tag,
                    probe.ext_discipline,
                    probe.ext_display_name,
                    b["cues"].as_array().map(Vec::as_slice),
                    b.get("pegboard"),
                ) {
                    continue;
                }
            }

            in_scope_total += 1;
            if specimens.len() >= specimen_cap {
                continue;
            }

            let owner = s(b, "owner");
            let author = b["last_content_author"]
                .as_str()
                .filter(|a| !a.is_empty())
                .unwrap_or(owner);
            let author_is_persona = self.is_persona_fast(author);
            let author_name = if author.is_empty() {
                "Unattributed"
            } else {
                self.label(author)
            };
            let credit = if owner.is_empty() || owner == author {
                author_name.to_owned()
            } else {
                format!("{author_name} · owner {}", self.label(owner))
            };
            let work_id = s(b, "work");
            let work_label = if show_work && !work_id.is_empty() {
                self.work_title_str(work_id).to_owned()
            } else {
                String::new()
            };
            let cue_summary = b["cues"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .take(2)
                .collect::<Vec<_>>()
                .join(" · ");
            let media = s(asset, "media");
            let meta_line = if !cue_summary.is_empty() {
                excerpt(&cue_summary, 96)
            } else if !media.is_empty() {
                media.to_owned()
            } else {
                String::new()
            };
            let ext_hover = match std::path::Path::new(path)
                .extension()
                .and_then(|e| e.to_str())
                .filter(|e| !e.is_empty())
            {
                Some(ext) => format!(".{} · {}", ext.to_ascii_lowercase(), probe.ext_display_name),
                None => probe.ext_display_name.to_owned(),
            };
            let size_label = asset_size(asset);
            let rev = asset["revision"].as_u64().or_else(|| {
                s(asset, "reference")
                    .rsplit_once('@')
                    .and_then(|(_, n)| n.parse::<u64>().ok())
            });
            let sub_line = if !work_label.is_empty() {
                if folder.is_empty() {
                    format!("Library root  ·  {work_label}")
                } else {
                    format!("{folder}/  ·  {work_label}")
                }
            } else if folder.is_empty() {
                "Library root".to_owned()
            } else {
                format!("{folder}/")
            };
            let created = asset["created"].as_i64().unwrap_or(0);
            let stamp_utc = if created > 0 {
                let hh = created.rem_euclid(86400) / 3600;
                let mm = created.rem_euclid(3600) / 60;
                format!("{hh:02}:{mm:02} UTC")
            } else {
                String::new()
            };

            let peg = &b["pegboard"];
            let has_pegboard = peg.is_object();
            let pegboard_purpose = peg["purpose"].as_str().unwrap_or("").trim().to_owned();
            let pegboard_deps = join_pegboard_field(peg, "dependencies");
            let pegboard_tests = join_pegboard_field(peg, "test_evidence");
            let pegboard_limits = join_pegboard_field(peg, "failure_limits");
            let adapted_from = peg["adapted_from"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            let active_warnings = asset["active_warnings"]
                .as_array()
                .cloned()
                .unwrap_or_default();

            specimens.push(SpecimenCard {
                reference: s(asset, "reference").to_owned(),
                path: path.to_owned(),
                filename: filename.to_owned(),
                ext_tag: probe.ext_tag,
                ext_col: probe.ext_col,
                ext_hover,
                has_pegboard,
                pegboard_purpose,
                pegboard_deps,
                pegboard_tests,
                pegboard_limits,
                adapted_from,
                active_warnings,
                author_id: author.to_owned(),
                author_color_base: self.color(author),
                author_is_persona,
                credit,
                work_id: work_id.to_owned(),
                rev,
                size_label,
                sub_line,
                meta_line,
                stamp_utc,
            });
        }

        let scope_note = match (!self.asset_work.is_empty(), !self.asset_owner.is_empty()) {
            (true, true) => Some(format!(
                "{} · {}",
                widgets::short_text(self.work_title_str(&self.asset_work), 32),
                self.label(&self.asset_owner)
            )),
            (true, false) => Some(widgets::short_text(
                self.work_title_str(&self.asset_work),
                40,
            )),
            (false, true) => Some(self.label(&self.asset_owner).to_owned()),
            (false, false) => None,
        };

        let mut summary_parts = vec![counted(active_files as u64, "active file", "active files")];
        if !top_folders.is_empty() {
            summary_parts.push(counted(top_folders.len() as u64, "folder", "folders"));
        }
        if !formats_seen.is_empty() {
            summary_parts.push(counted(formats_seen.len() as u64, "format", "formats"));
        }
        if retired_files > 0 {
            summary_parts.push(format!("{} retired", number(retired_files as u64)));
        }
        let summary_text = format!(
            "{} — open any specimen below to inspect exact bytes, version history, and provenance.",
            summary_parts.join(" · ")
        );

        let built = Arc::new(BreakdownCache {
            root: self.root.clone(),
            assets_version: self.snapshot.assets_version,
            assets_len: self.snapshot.assets.len(),
            home_gen: self.home_index.generation,
            asset_owner: self.asset_owner.clone(),
            asset_work: self.asset_work.clone(),
            retired_assets: self.retired_assets,
            raw_filter: raw_filter.to_owned(),
            active_dir: active_dir.to_owned(),
            show_all,
            in_scope_total,
            scope_note,
            summary_text,
            specimens,
        });
        ctx.data_mut(|d| d.insert_temp(id, Arc::clone(&built)));
        built
    }

    pub(super) fn constrained_sheet_layout(ui: &Ui) -> bool {
        ui.available_width() < 700.0_f32
    }

    pub(super) fn persona_state(&self, id: &str) -> String {
        self.persona_state_in(id, &self.work)
    }

    pub(super) fn persona_state_in(&self, id: &str, work: &str) -> String {
        if let Some(active) = self.snapshot.active.iter().find(|a| a["actor"] == id && a["work"] == work) {
            return live_board::call_stage(active, ai_personas::neural::now(), self.runner_observation.has_worker(work,id)).into();
        }
        if let Some(effect) = self
            .snapshot
            .active_effects
            .iter()
            .filter(|e| e["actor"] == id && e["work"] == work)
            .min_by_key(|e| match s(e, "state") { "dispatched" => 0, "uncertain" => 1, _ => 2 })
        {
            return live_board::effect_stage(effect,self.runner_observation.has_worker(work,id)).into();
        }
        let parts = self.records("participation");
        let participation = self
            .home_index
            .participations
            .get(id)
            .and_then(|indices| {
                indices
                    .iter()
                    .filter_map(|&idx| parts.get(idx).map(|r| &r["body"]))
                    .find(|p| p["work"] == work)
            });
        if let Some(p) = participation {
            if p["closed_by_activity"].is_string()
                || self
                    .home_index
                    .activity(work)
                    .is_some_and(|a| a.phase == "dissolved")
            {
                return "Activity ended".into();
            }
            if p["departure"].is_string() { return "Left this activity".into(); }
            if p["declined"] == true { return "Declined invitation".into(); }
        }
        if self.snapshot.active.iter().any(|a| a["actor"] == id && self.runner_observation.has_worker(s(a,"work"),id)) {
            return "Model call on another activity".into();
        }
        if self.snapshot.active_effects.iter().any(|e| e["actor"] == id && e["state"] == "dispatched" && self.runner_observation.has_worker(s(e,"work"),id)) {
            return "Running a tool on another activity".into();
        }
        let Some(p) = participation else { return "No task participation".into(); };
        let resuming = p["pending_resume"].is_object();
        let invited = !resuming && p["accepted"] != true;
        if resuming || !matches!(s(&p["continuation"], "kind"), "stop" | "stopped") {
            if let Some(control) = self.records("controls").iter().find(|c| {
                let scope = s(c, "scope");
                c["state"] != "running" && (matches!(scope, "global" | "admission")
                    || scope.strip_prefix("persona:") == Some(id)
                    || scope.strip_prefix("work:") == Some(work))
            }) {
                return if invited { format!("Invited · scheduling {}", s(control, "state")) }
                    else { format!("Scheduling {}", s(control, "state")) };
            }
            if let Some(recovery) = self.snapshot.inference_recovery.get(id).filter(|_| !invited) {
                let seconds = recovery["not_before_unix"].as_i64().unwrap_or(0)
                    .saturating_sub(ai_personas::neural::now());
                if recovery["cause"] == "provider_overload" && seconds > 0 {
                    return format!("Provider busy · retry in {seconds}s");
                }
                return if seconds > 0 { format!("Inference recovery · {seconds}s") }
                    else { "Inference recovery eligible".into() };
            }
        }
        if invited { return "Invited".into(); }
        if resuming { return "Resume requested".into(); }
        match s(&p["continuation"], "kind") {
            "ready" => "Ready to continue",
            "wait" | "waiting" => "Chose to wait",
            "stop" | "stopped" => "Stopped on this task",
            _ => "Participating",
        }
        .into()
    }
    fn message_recipient(event: &Value) -> &str {
        if matches!(
            s(event, "kind"),
            "request_message_sent" | "request_review_sent"
        ) {
            s(&event["body"], "to")
        } else {
            s(event, "target")
        }
    }

    pub(super) fn studio(&mut self, ui: &mut Ui) {
        if self.show_activity_view(ui) {
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt(("studio-overview", self.work.as_str()))
            .show(ui, |ui| {
                self.activity_overview(ui);
                if self.work.is_empty() { return; }
                ui.add_space(12.0_f32);
                ui.collapsing("Collaboration map",|ui| self.collaboration_map(ui));
                ui.add_space(14.0_f32);
                let overview = self.cached_studio_overview(ui.ctx());
                if ui.available_width() >= 680.0_f32 {
                    let column_gap = ui.spacing().item_spacing.x;
                    ui.spacing_mut().item_spacing.x = 18.0_f32;
                    ui.columns(2, |cols| {
                        cols[0].spacing_mut().item_spacing.x = column_gap;
                        cols[1].spacing_mut().item_spacing.x = column_gap;
                        self.studio_recent_conversations(&mut cols[0], &overview.messages);
                        self.studio_created_here(&mut cols[1], &overview.assets);
                    });
                    ui.spacing_mut().item_spacing.x = column_gap;
                } else {
                    self.studio_recent_conversations(ui, &overview.messages);
                    ui.add_space(14.0_f32);
                    self.studio_created_here(ui, &overview.assets);
                }
                ui.add_space(16.0_f32);
                section(ui, "Intended outcomes", "Authored by the personas");
                for outcome in &overview.outcomes {
                    ui.collapsing(&outcome.heading, |ui| {
                        if !outcome.description.trim().is_empty() {
                            document::message_markdown(ui, &outcome.description);
                        }
                        if outcome.unowned {
                            ui.label("Follow-through gap: the former participant released this duty. A volunteer can explicitly accept it.");
                        } else if outcome.gap {
                            ui.label("Follow-through gap: the named owner stopped or has no accepted participation. This outcome remains unfinished.");
                        }
                        if let Some(accepted) = outcome.accepted_handoff.as_deref() {
                            if ui.small_button("Accepted handoff ↗").clicked() {
                                self.open_resource(ui.ctx(), accepted.into());
                            }
                        }
                        for item in &outcome.remaining {
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                ui.label(RichText::new("•").color(theme::palette(ui).muted));
                                ui.vertical(|ui| {
                                    ui.set_width(ui.available_width().max(1.0_f32));
                                    document::message_markdown(ui, item);
                                });
                            });
                        }
                    });
                }
                if !overview.handoffs.is_empty() {
                    ui.add_space(12.0_f32);
                    section(ui, "Responsibility handoffs", &overview.handoffs_count);
                    for h in &overview.handoffs {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                design::semibold(&h.route, theme::BODY_TEXT)
                                    .color(theme::palette(ui).text),
                            );
                            theme::badge(ui, &h.badge, PURPLE);
                            if ui.small_button("Inspect handoff ↗").clicked() {
                                self.open_resource(ui.ctx(), h.reference.clone());
                            }
                        });
                        if !h.reason.trim().is_empty() {
                            document::message_markdown(ui, &h.reason);
                        }
                    }
                }
            });
    }
    fn studio_recent_conversations(&mut self, ui: &mut Ui, messages: &[CachedStudioMessage]) {
        section(ui, "Recent conversations", "");
        for entry in messages {
            let message = &entry.event;
            card(ui).show(ui, |ui| {
                self.message_heading(ui, message);
                ui.add_space(6.0_f32);
                let text = s(&message["body"], "text");
                ui.add(egui::Label::new(entry.excerpt.as_str()).wrap());
                if let Some(reference) = self.message_editions(ui, text) {
                    self.open_message_edition(ui.ctx(), reference);
                }
                if ui.small_button("Open conversation →").clicked() {
                    if let Some(seq) = message["event"].as_i64() {
                        self.open_home_event(&self.work.clone(), seq);
                    } else {
                        self.live_board.show_activity(&self.work);
                    }
                }
            });
            ui.add_space(8.0_f32);
        }
        if messages.is_empty() {
            ui.weak("Messages will appear as personas exchange ideas and results.");
        }
    }
    fn studio_created_here(&mut self, ui: &mut Ui, assets: &[Value]) {
        section(ui, "Created here", "Recent files");
        if assets.is_empty() {
            ui.weak("Files created in this activity will appear here.");
        }
        for asset in assets {
            self.artifact_row(ui, asset, false);
            ui.add_space(5.0_f32);
        }
        if ui.button("Browse all artifacts →").clicked() {
            self.tool = Some(Tool::Artifacts);
            self.artifact_mode = ArtifactView::Retained;
            self.stage.artifacts_sidebar_open = true;
            self.stage.artifacts_sidebar_init = true;
        }
    }
    fn collaboration_map(&mut self, ui: &mut Ui) {
        let map_cache = self.cached_collab_map(ui.ctx());
        let people = &map_cache.people;
        let n = people.len();
        if n == 0 {
            ui.weak("Personas appear here after the workspace loads.");
            return;
        }
        let height = if n <= 6 {
            230.0_f32
        } else {
            (n as f32 * 35.0_f32).max(230.0_f32)
        };
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), height),
            egui::Sense::hover(),
        );
        let p = ui.painter_at(rect);
        let colors = theme::palette(ui);
        p.rect_filled(rect, 6, colors.field);
        p.rect_stroke(
            rect,
            6,
            Stroke::new(1.0_f32, colors.border),
            egui::StrokeKind::Inside,
        );
        let sw_gl = design::is_software_gl();
        let inner = rect.shrink(1.0_f32);
        let clip_inner = inner.intersect(p.clip_rect());
        if clip_inner.is_positive() {
            // 1) Subtle single-mesh radial ambient vignette centered on the collaboration ring (1 shape).
            let glow_center = rect.center();
            let glow_rx = (inner.width() * 0.46_f32).max(24.0_f32);
            let glow_ry = (inner.height() * 0.48_f32).max(24.0_f32);
            let center_col = colors
                .accent
                .gamma_multiply(if colors.dark { 0.055_f32 } else { 0.045_f32 });
            let segs: u32 = if sw_gl { 12 } else { 18 };
            let mut mesh = egui::Mesh::default();
            mesh.colored_vertex(glow_center, center_col);
            for i in 0..segs {
                let a = std::f32::consts::TAU * (i as f32) / (segs as f32);
                mesh.colored_vertex(
                    glow_center + egui::vec2(a.cos() * glow_rx, a.sin() * glow_ry),
                    Color32::TRANSPARENT,
                );
            }
            for i in 0..segs {
                mesh.add_triangle(0, 1 + i, 1 + ((i + 1) % segs));
            }
            p.add(mesh);

            // 2) Crisp lightweight clipped coordinate hairlines (strictly <= 22 line segments).
            let max_v: f32 = if sw_gl { 7.0 } else { 14.0 };
            let max_h: f32 = if sw_gl { 5.0 } else { 8.0 };
            let step_x = (inner.width() / max_v).max(if sw_gl { 96.0_f32 } else { 56.0_f32 });
            let step_y = (inner.height() / max_h).max(if sw_gl { 72.0_f32 } else { 44.0_f32 });
            let grid_stroke = Stroke::new(
                0.6_f32,
                colors
                    .hairline
                    .gamma_multiply(if colors.dark { 0.45_f32 } else { 0.55_f32 }),
            );
            let mut gx = inner.left() + step_x;
            while gx < inner.right() - 4.0_f32 {
                if gx >= clip_inner.left() && gx <= clip_inner.right() {
                    p.line_segment(
                        [
                            egui::pos2(gx, clip_inner.top()),
                            egui::pos2(gx, clip_inner.bottom()),
                        ],
                        grid_stroke,
                    );
                }
                gx += step_x;
            }
            let mut gy = inner.top() + step_y;
            while gy < inner.bottom() - 4.0_f32 {
                if gy >= clip_inner.top() && gy <= clip_inner.bottom() {
                    p.line_segment(
                        [
                            egui::pos2(clip_inner.left(), gy),
                            egui::pos2(clip_inner.right(), gy),
                        ],
                        grid_stroke,
                    );
                }
                gy += step_y;
            }
        }
        let radius_x = (rect.width() / 2.0_f32 - 80.0_f32).max(10.0_f32);
        let center = rect.center() - egui::vec2(0.0_f32, 3.0_f32);
        let positions: Vec<_> = (0..n)
            .map(|i| {
                let angle =
                    std::f32::consts::TAU * i as f32 / n as f32 - std::f32::consts::FRAC_PI_2;
                center
                    + egui::vec2(
                        angle.cos() * radius_x,
                        angle.sin() * (height / 2.0_f32 - 42.0_f32),
                    )
            })
            .collect();
        for &((a, b), count) in &map_cache.links {
            let direction = (positions[b] - positions[a]).normalized();
            let start = positions[a] + direction * 38.0_f32;
            let end = positions[b] - direction * 43.0_f32;
            let selected = people[a].id == self.persona || people[b].id == self.persona;
            let color = if selected {
                colors.ink(TEAL).gamma_multiply(0.42_f32)
            } else {
                colors.muted.gamma_multiply(0.17_f32)
            };
            p.line_segment(
                [start, end],
                Stroke::new(0.8_f32 + (count as f32).ln_1p() / 4.0_f32, color),
            );
            let normal = egui::vec2(-direction.y, direction.x);
            p.add(egui::Shape::convex_polygon(
                vec![
                    end,
                    end - direction * 7.0_f32 + normal * 3.0_f32,
                    end - direction * 7.0_f32 - normal * 3.0_f32,
                ],
                color,
                Stroke::NONE,
            ));
        }
        let mut clicked_id: Option<&str> = None;
        let mut open_character = false;
        let work_filter = (!self.work.is_empty()).then_some(self.work.as_str());
        for (i, person) in people.iter().enumerate() {
            let id = person.id.as_str();
            let label = person.label.as_str();
            let color = colors.ink(person.color);
            let box_rect =
                egui::Rect::from_center_size(positions[i], egui::vec2(138.0_f32, 50.0_f32));
            let response = ui.interact(
                box_rect,
                ui.id().with(("persona-node", id)),
                egui::Sense::click(),
            );
            let node_fill = if response.hovered() {
                colors.hover
            } else {
                colors.panel
            };
            p.rect_filled(box_rect, 6, node_fill);
            p.rect_stroke(
                box_rect,
                6,
                Stroke::new(
                    if self.persona == id { 2.0_f32 } else { 1.0_f32 },
                    if self.persona == id {
                        color
                    } else {
                        colors.border
                    },
                ),
                egui::StrokeKind::Inside,
            );
            let sigil_rect = egui::Rect::from_center_size(
                box_rect.left_center() + egui::vec2(21.0_f32, 0.0_f32),
                egui::Vec2::splat(28.0_f32),
            );
            self.paint_persona_sigil(ui, sigil_rect, id, work_filter);
            let stage_person = self
                .stage
                .model
                .persona_in_work(id, &self.work)
                .or_else(|| self.stage.model.persona(id));
            let label_max_w = (box_rect.width() - 48.0_f32).max(24.0_f32);
            let label_ink = colors.ink_on(colors.text, node_fill);
            let label_galley = egui::WidgetText::from(
                design::semibold(label, 14.0_f32).color(label_ink),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                label_max_w,
                egui::FontSelection::Default,
            );
            p.with_clip_rect(
                egui::Rect::from_min_max(
                    box_rect.min + egui::vec2(42.0_f32, 8.0_f32),
                    egui::pos2(box_rect.right() - 6.0_f32, box_rect.top() + 28.0_f32),
                )
                .intersect(p.clip_rect()),
            )
            .galley(
                box_rect.min + egui::vec2(42.0_f32, 10.0_f32),
                label_galley,
                label_ink,
            );
            let is_active_inf = self
                .snapshot
                .active
                .iter()
                .any(|a| a["actor"] == id && a["work"] == self.work);
            let is_active_wc = stage_person.is_some_and(|sp| sp.active_workcell.is_some());
            let is_active_tool = !is_active_inf
                && !is_active_wc
                && self
                    .snapshot
                    .active_effects
                    .iter()
                    .any(|a| a["actor"] == id && a["work"] == self.work);
            let (role_tag, role_col) = if is_active_wc {
                ("ACP WORKCELL", colors.ink_on(TEAL, node_fill))
            } else if is_active_inf {
                ("INFERENCE", colors.ink_on(TEAL, node_fill))
            } else if is_active_tool {
                ("TOOL", colors.ink_on(colors.amber, node_fill))
            } else {
                ("PERSONA", colors.ink_on(colors.muted_subtle(), node_fill))
            };
            p.text(
                box_rect.min + egui::vec2(42.0_f32, 30.0_f32),
                egui::Align2::LEFT_TOP,
                role_tag,
                FontId::new(9.5_f32, theme::font_mono_bold()),
                role_col,
            );
            if response.clicked() {
                clicked_id = Some(id);
            }
            if response.double_clicked() {
                open_character = true;
            }
            lazy_hover_text(response, || {
                let mut tip = format!(
                    "{}\n{}\nArrows show actual saved peer messages.",
                    label,
                    self.persona_state(id)
                );
                if let Some(sp) = stage_person {
                    let m = sp
                        .active_call_model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| (!sp.model.trim().is_empty()).then_some(sp.model.trim()));
                    if let Some(m) = m {
                        tip.push_str(&format!("\nModel: {m}"));
                    }
                    if let Some(wc) = sp.active_workcell.as_ref().or(sp.recent_workcell.as_ref()) {
                        tip.push_str(&format!("\nWorkcell: {}", wc.badge_label()));
                    }
                }
                tip
            });
        }
        if let Some(id) = clicked_id {
            self.persona = id.into();
        }
        if open_character {
            self.tool = Some(Tool::Character);
        }
    }
    pub(super) fn message_heading(&mut self, ui: &mut Ui, event: &Value) {
        let palette = theme::palette(ui);
        let actor = s(event, "actor");
        let target = Self::message_recipient(event);
        let published = event["kind"] == "asset_feedback";
        let published_to_operator = published && event["body"]["recipient_kind"] == "operator";
        let operator = operator_desk::author(event);
        let from: Cow<'_, str> = match operator {
            None => Cow::Borrowed(self.label(actor)),
            Some(name) => Cow::Owned(format!("Operator · {name}")),
        };
        let broadcast_user_message = event["kind"] == "user_message" && target == "*";
        let to: Cow<'_, str> = if published_to_operator {
            let recipient = s(&event["body"], "recipient");
            if recipient.is_empty() {
                Cow::Borrowed("Operator")
            } else {
                Cow::Owned(format!("Operator · {recipient}"))
            }
        } else if broadcast_user_message {
            Cow::Borrowed("Everyone")
        } else if target.is_empty() || target == "*" {
            Cow::Borrowed("")
        } else if target == "user" {
            Cow::Borrowed("Workspace inbox")
        } else {
            Cow::Borrowed(self.label(target))
        };
        let actor_color = self.color(actor);
        let target_color = (!published_to_operator
            && target != "user"
            && !target.is_empty()
            && target != "*")
        .then(|| palette.ink(self.color(target)));
        let mut select_actor = false;
        let work_filter = (!self.work.is_empty()).then_some(self.work.as_str());
        let actor_is_persona = operator.is_none() && self.is_persona_fast(actor);
        let target_is_persona = !published_to_operator
            && target != "user"
            && target != "*"
            && self.is_persona_fast(target);
        ui.horizontal_wrapped(|ui| {
            let ink = if operator.is_some() {
                let ink = palette.ink(theme::ACCENT);
                theme::glyph(ui, Icon::People, ink);
                ink
            } else if actor_is_persona {
                let (av_rect, av_resp) =
                    ui.allocate_exact_size(egui::Vec2::splat(30.0_f32), egui::Sense::click());
                self.paint_persona_sigil(ui, av_rect, actor, work_filter);
                let av_resp = lazy_hover_text(
                    av_resp.on_hover_cursor(egui::CursorIcon::PointingHand),
                    || format!("{from} · {}", self.persona_state(actor)),
                );
                if av_resp.clicked() {
                    select_actor = true;
                }
                palette.ink(actor_color)
            } else {
                let (av_rect, av_resp) =
                    ui.allocate_exact_size(egui::Vec2::splat(26.0_f32), egui::Sense::click());
                design::persona_mark(ui, av_rect, &from, actor_color);
                if av_resp.clicked() {
                    select_actor = true;
                }
                palette.ink(actor_color)
            };
            if operator.is_some() {
                ui.label(design::semibold(from.as_ref(), 15.5_f32).color(ink));
            } else {
                ui.label(design::semibold(from.as_ref(), theme::SUBHEADING_TEXT).color(ink));
            }
            if !to.is_empty() {
                ui.label(RichText::new("→").color(palette.muted_subtle()));
                if target == "user" || published_to_operator || broadcast_user_message {
                    ui.label(
                        design::semibold(to.as_ref(), theme::BODY_TEXT)
                            .color(palette.ink(theme::ACCENT)),
                    );
                } else if target_is_persona {
                    let (t_rect, _) =
                        ui.allocate_exact_size(egui::Vec2::splat(18.0_f32), egui::Sense::hover());
                    self.paint_persona_sigil(ui, t_rect, target, work_filter);
                    ui.label(
                        design::semibold(to.as_ref(), theme::BODY_TEXT)
                            .color(target_color.unwrap_or(palette.text)),
                    );
                } else if let Some(color) = target_color {
                    ui.label(design::semibold(to.as_ref(), theme::BODY_TEXT).color(color));
                } else {
                    ui.label(design::semibold(to.as_ref(), theme::BODY_TEXT).color(palette.text));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let seq = event["event"].as_i64().unwrap_or(0);
                let created = event["created"].as_i64().unwrap_or(0);
                let hh = created.rem_euclid(86400) / 3600;
                let mm = created.rem_euclid(3600) / 60;
                let ss = created.rem_euclid(60);
                let meta = if seq > 0 {
                    format!("{hh:02}:{mm:02}:{ss:02}  ·  #{seq}")
                } else {
                    format!("{hh:02}:{mm:02}:{ss:02}")
                };
                let resp = ui.label(
                    RichText::new(meta)
                        .monospace()
                        .size(11.0_f32)
                        .color(palette.muted),
                );
                lazy_hover_text(resp, || {
                    let created_utc = s(event, "created_utc");
                    if seq > 0 && !created_utc.is_empty() {
                        format!("Event #{seq} · {created_utc}")
                    } else if seq > 0 {
                        format!("Event #{seq} · {hh:02}:{mm:02}:{ss:02} UTC")
                    } else {
                        format!("{hh:02}:{mm:02}:{ss:02} UTC")
                    }
                });
            });
        });
        if select_actor {
            self.persona = actor.into();
        }
    }
    fn artifact_line_height(ui: &Ui) -> f32 {
        ui.spacing()
            .interact_size
            .y
            .max(ui.text_style_height(&egui::TextStyle::Body))
            .max(ui.text_style_height(&egui::TextStyle::Small))
            .max(16.0_f32)
    }
    pub(super) fn compact_artifact_height(&self, ui: &Ui, show_path: bool) -> f32 {
        let lines = if show_path { 3.0_f32 } else { 2.0_f32 };
        lines * Self::artifact_line_height(ui) + (lines - 1.0_f32) * ui.spacing().item_spacing.y
            + 2.0_f32 * f32::from(COMPACT_ARTIFACT_PADDING) + ARTIFACT_ROW_GAP
    }
    pub(super) fn artifact_row(&mut self, ui: &mut Ui, asset: &Value, compact: bool) {
        let line_height = Self::artifact_line_height(ui);
        let b = &asset["body"];
        let path = s(b, "path");
        let (folder, filename) = ai_personas::library_folders::split(path);
        let media = s(asset, "media");
        let fmt = probe_badge(path, (!media.is_empty()).then_some(media));
        let (pill_tag, pill_color) = (fmt.tag, fmt.color);
        let palette = theme::palette(ui);
        let show_work = compact && self.home_index.activities.len() > 1 && self.asset_work.is_empty();
        let selected = asset["reference"] == self.selected_reference;
        let row_fill = if selected {
            palette.selection.gamma_multiply(0.7_f32)
        } else {
            palette.header
        };
        let text_ink = palette.ink_on(palette.text, row_fill);
        let muted_ink = palette.ink_on(palette.muted, row_fill);
        let owner = s(b, "owner");
        let author = b["last_content_author"].as_str().unwrap_or(owner);
        let credit: Cow<'_, str> = if author == owner {
            Cow::Borrowed(self.label(author))
        } else {
            Cow::Owned(format!("By {} · owner {}", self.label(author), self.label(owner)))
        };
        let response = egui::Frame::new()
            .fill(row_fill)
            .inner_margin(if compact { COMPACT_ARTIFACT_PADDING } else { 10 })
            .corner_radius(4)
            .show(ui, |ui| {
                let row_w = ui
                    .available_width()
                    .min(ui.clip_rect().width())
                    .max(80.0_f32);
                ui.set_width(row_w);
                ui.set_max_width(row_w);
                ui.horizontal(|ui| {
                    ui.set_height(line_height);
                    let font_size = if compact { 13.5_f32 } else { 14.5_f32 };
                    let shown = theme::elide_filename_to_width(
                        ui,
                        filename,
                        (ui.available_width() - 1.0_f32).max(24.0_f32),
                        |s| design::semibold(s, font_size).color(text_ink),
                    );
                    ui.add(
                        egui::Label::new(
                            design::semibold(shown.as_ref(), font_size).color(text_ink),
                        )
                        .truncate(),
                    );
                });
                if compact && (!self.asset_filter.trim().is_empty() || show_work) {
                    ui.horizontal(|ui| {
                        ui.set_height(line_height);
                        let sub: Cow<'_, str> = if !self.asset_filter.trim().is_empty() {
                            if folder.is_empty() {
                                Cow::Borrowed("Library root")
                            } else {
                                Cow::Borrowed(folder)
                            }
                        } else {
                            let work_id = s(b, "work");
                            if work_id.is_empty() {
                                Cow::Borrowed("Workspace")
                            } else {
                                Cow::Owned(widgets::short_text(self.work_title_str(work_id), 28))
                            }
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(sub.as_ref())
                                    .size(theme::SMALL_TEXT)
                                    .color(muted_ink),
                            )
                            .truncate(),
                        )
                        .on_hover_text(path);
                    });
                }
                ui.horizontal(|ui| {
                    ui.set_height(line_height);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(asset_size(asset))
                                    .monospace()
                                    .size(11.0_f32)
                                    .color(muted_ink),
                            )
                            .wrap_mode(egui::TextWrapMode::Extend),
                        );
                        if let Some(version) = asset["revision"].as_u64() {
                            ui.add(
                                egui::Label::new(
                                    design::mono_bold(format!("v{version}"), 10.0_f32)
                                        .color(muted_ink),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend),
                            );
                        }
                        let left_width = ui.available_width().max(1.0_f32);
                        ui.allocate_ui_with_layout(
                            egui::vec2(left_width, line_height),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_max_width(left_width);
                                compact_artifact_badge_lazy(ui, pill_tag, pill_color, || {
                                    match std::path::Path::new(path)
                                        .extension()
                                        .and_then(|e| e.to_str())
                                        .filter(|e| !e.is_empty())
                                    {
                                        Some(ext) => format!(
                                            ".{} · {}",
                                            ext.to_ascii_lowercase(),
                                            fmt.display_name
                                        ),
                                        None => fmt.display_name.to_owned(),
                                    }
                                });
                                if b["pegboard"].is_object() {
                                    compact_artifact_badge(
                                        ui,
                                        "Pegboard",
                                        TEAL,
                                        "Community Pegboard shared craft tool / jig",
                                    );
                                }
                                if let Some(warns) =
                                    asset["active_warnings"].as_array().filter(|w| !w.is_empty())
                                {
                                    compact_artifact_badge(
                                        ui,
                                        &format!("Warn {}", warns.len()),
                                        theme::CORAL,
                                        warns
                                            .first()
                                            .and_then(|w| w["text"].as_str())
                                            .unwrap_or("Active warning on this asset"),
                                    );
                                }
                                if !compact && self.is_persona_fast(author) {
                                    let (a_rect, _) = ui.allocate_exact_size(
                                        egui::Vec2::splat(16.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    let wf = (!self.work.is_empty()).then_some(self.work.as_str());
                                    self.paint_persona_sigil(ui, a_rect, author, wf);
                                }
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(credit.as_ref())
                                            .size(theme::SMALL_TEXT)
                                            .color(text_ink),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(credit.as_ref());
                            },
                        );
                    });
                });
            })
            .response
            .interact(egui::Sense::click());
        let response = lazy_hover_text(response, || {
            format!("{}\n{}", path, s(asset, "reference"))
        });
        if response.clicked() {
            self.open_resource(ui.ctx(), s(asset, "reference").into());
        }
    }
    pub(super) fn artifacts(&mut self, ui: &mut Ui) {
        self.viewer.set_host_owns_actions(true);
        self.files.set_host_owns_actions(true);

        let ws_dir = self.snapshot.directory.clone();
        let ws_context = format!("editable-workspace-files:{}", ws_dir.display());
        if !ws_dir.as_os_str().is_empty() {
            self.files
                .sync_workspace_catalog(ui.ctx(), &ws_dir, &ws_context);
        }
        let project_count = self.cached_asset_probes(ui.ctx()).active_count;
        let editions_count = self.records("deliveries").len();
        let workspace_count = self.files.workspace_file_count();
        let workspace_has_entries = workspace_count > 0 || self.files.workspace_dir_count() > 0;

        let tab_session_id = egui::Id::new(ARTIFACTS_TAB_SESSION_ID);
        let frame = ui.ctx().cumulative_frame_nr();
        let mut tab_session = ui
            .ctx()
            .data(|d| d.get_temp::<ArtifactsTabSession>(tab_session_id))
            .unwrap_or_default();
        if tab_session.root != self.root || frame > tab_session.last_frame.saturating_add(4) {
            tab_session = ArtifactsTabSession {
                root: self.root.clone(),
                last_frame: frame,
                user_selected_project: false,
                auto_selected_workspace: false,
            };
        } else {
            tab_session.last_frame = frame;
        }
        if self.artifact_mode == ArtifactView::Retained
            && self.selected_reference.is_empty()
            && !self.preview_pending
            && project_count == 0
            && workspace_has_entries
            && !tab_session.user_selected_project
            && !tab_session.auto_selected_workspace
        {
            self.artifact_mode = ArtifactView::Workspace;
            self.files.workspace_mode();
            if !self.files.has_selection() {
                self.stage.artifacts_sidebar_open = true;
            }
            tab_session.auto_selected_workspace = true;
        }

        if !self.stage.artifacts_sidebar_init {
            let has_file = match self.artifact_mode {
                ArtifactView::Retained => !self.selected_reference.is_empty(),
                ArtifactView::Workspace => self.files.has_selection(),
                ArtifactView::Editions => false,
            };
            self.stage.artifacts_sidebar_open = !has_file;
            self.stage.artifacts_sidebar_init = true;
        }
        if self.artifact_mode != ArtifactView::Editions
            && !self.file_history.is_open()
            && !self.command_bench.open
            && self.dialog.is_none()
            && ui.ctx().memory(|m| m.top_modal_layer().is_none())
            && !ui.ctx().data(|d| {
                d.get_temp::<bool>(egui::Id::new("studio_tool_sheet_occluded"))
                    .unwrap_or(false)
            })
            && !ui.ctx().wants_keyboard_input()
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::B))
        {
            self.stage.artifacts_sidebar_open = !self.stage.artifacts_sidebar_open;
        }

        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        if self.artifact_mode == ArtifactView::Retained {
            let prev_gap = ui.spacing().item_spacing.y;
            ui.spacing_mut().item_spacing.y = 0.0_f32;
            let mut any_ret = false;
            any_ret |= stage::paint_return_pill(ui, p, dark, |ui| self.delivery_return_link(ui));
            any_ret |= stage::paint_return_pill(ui, p, dark, |ui| self.packet_return_link(ui));
            any_ret |= stage::paint_return_pill(ui, p, dark, |ui| self.finding_return_link(ui));
            ui.spacing_mut().item_spacing.y = prev_gap;
            if any_ret {
                ui.add_space(4.0_f32);
            }
        }

        let compact = ui.available_width() < 620.0_f32 || ui.available_height() < 500.0_f32;
        let has_active_retained = self.artifact_mode == ArtifactView::Retained
            && !self.selected_reference.is_empty()
            && !self.preview_pending;
        let has_active_workspace =
            self.artifact_mode == ArtifactView::Workspace && self.files.has_selection();

        // Pre-resolve active file metadata for the single 32px hairline bar.
        let member = if has_active_retained {
            self.viewer.viewed_member()
        } else {
            None
        };
        let enclosing = member.is_some();
        let projected =
            has_active_retained && self.preview_metadata["view"] == "provider_receipt_metadata";
        let meta_path = if has_active_retained {
            s(&self.preview_metadata, "path").to_owned()
        } else {
            String::new()
        };
        let meta_media = if has_active_retained {
            s(&self.preview_metadata, "media").to_owned()
        } else {
            String::new()
        };
        let active_in_archive = (has_active_retained && self.viewer.inside_archive())
            || (has_active_workspace && self.files.inside_archive());
        let can_external = if has_active_retained {
            self.viewer.can_open_external()
        } else if has_active_workspace {
            self.files.can_open_external()
        } else {
            false
        };
        let edition_note = if has_active_retained {
            self.preview_metadata["package_edition"]
                .as_str()
                .map(str::to_owned)
        } else {
            None
        };
        let active_is_asset =
            has_active_retained && self.selected_reference.starts_with("asset:");
        let selected_ref_copy = self.selected_reference.clone();
        let active_asset_rev: Option<String> = active_is_asset.then(|| {
            self.selected_reference
                .rsplit_once('@')
                .map(|(_, r)| r.to_owned())
                .or_else(|| self.preview_metadata["revision"].as_u64().map(|n| n.to_string()))
                .unwrap_or_else(|| "1".to_owned())
        });
        let (active_author_id, active_author_work) = if active_is_asset {
            let meta_author = self.preview_metadata["last_content_author"]
                .as_str()
                .filter(|a| !a.is_empty())
                .or_else(|| {
                    self.preview_metadata["owner"]
                        .as_str()
                        .filter(|a| !a.is_empty())
                });
            let meta_work = self.preview_metadata["work"]
                .as_str()
                .filter(|w| !w.is_empty());
            if let Some(a) = meta_author {
                (a.to_owned(), meta_work.map(str::to_owned))
            } else if let Some(asset) = self
                .snapshot
                .assets
                .iter()
                .find(|a| a["reference"].as_str() == Some(self.selected_reference.as_str()))
            {
                let b = &asset["body"];
                let a = b["last_content_author"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| b["owner"].as_str().filter(|s| !s.is_empty()))
                    .unwrap_or("")
                    .to_owned();
                let w = b["work"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                (a, w)
            } else {
                (String::new(), None)
            }
        } else {
            (String::new(), None)
        };
        let active_author_is_persona =
            !active_author_id.is_empty() && self.is_persona_fast(&active_author_id);
        let active_author_name = if active_author_id.is_empty() {
            String::new()
        } else {
            self.label(&active_author_id).to_owned()
        };
        let active_author_color = if active_author_is_persona {
            self.color(&active_author_id)
        } else {
            p.muted
        };

        // Deferred actions from the unified 32px hairline bar.
        let mut do_archive_back = false;
        let mut do_save_member = false;
        let mut do_save_root = false;
        let mut do_external: Option<bool> = None;
        let mut do_reload = false;
        let mut do_bytes = false;
        let mut do_open_local = false;
        let mut do_print: Option<egui::Id> = None;
        let mut do_copy_ref = false;
        let mut do_history = false;
        if active_is_asset
            && !self.file_history.is_open()
            && !self.command_bench.open
            && self.dialog.is_none()
            && ui.ctx().memory(|m| m.top_modal_layer().is_none())
            && !ui.ctx().data(|d| {
                d.get_temp::<bool>(egui::Id::new("studio_tool_sheet_occluded"))
                    .unwrap_or(false)
            })
            && !ui.ctx().wants_keyboard_input()
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::H)
                    || i.consume_key(egui::Modifiers::COMMAND, egui::Key::H)
            })
        {
            do_history = true;
        }
        let mut do_feedback = false;
        let mut do_measure_mesh = false;
        let mut do_render_scad = false;
        let mut do_mount_cmd = false;
        let mut do_find_doc = false;
        let mut do_cmd_receipts = false;
        let mut do_registrations = false;
        let mut do_pop_out = false;
        let mut do_toggle_sidebar = false;
        let mut do_switch_mode: Option<ArtifactView> = None;
        let mut active_sigil_rect: Option<egui::Rect> = None;

        let cur_mode = self.artifact_mode;
        let cur_sidebar_open = self.stage.artifacts_sidebar_open;
        let can_pop_out = has_active_retained || self.artifact_mode == ArtifactView::Workspace;
        let prev_y_gap = ui.spacing().item_spacing.y;
        ui.spacing_mut().item_spacing.y = 0.0_f32;
        let bar_resp = egui::Frame::new()
            .fill(p.panel)
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.spacing_mut().interact_size.y = 22.0_f32;
                egui::Sides::new()
                    .height(24.0_f32)
                    .shrink_left()
                    .spacing(8.0_f32)
                    .show(
                        ui,
                        |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                let open =
                                    cur_mode != ArtifactView::Editions && cur_sidebar_open;
                                if paint_sidebar_toggle_btn(ui, open, p) {
                                    do_toggle_sidebar = true;
                                }

                                ribbon_divider(ui, p);
                                if let Some(next_mode) = Self::artifact_segmented_tabs(
                                    ui,
                                    cur_mode,
                                    project_count,
                                    editions_count,
                                    workspace_count,
                                    p,
                                    dark,
                                ) {
                                    do_switch_mode = Some(next_mode);
                                }
                                if active_in_archive {
                                    ribbon_divider(ui, p);
                                    let back_btn = egui::Button::new(
                                        design::medium("← Archive", 11.5_f32)
                                            .color(p.ink_on(p.text, p.field)),
                                    )
                                    .fill(p.field)
                                    .stroke(Stroke::new(0.75_f32, p.border))
                                    .corner_radius(5)
                                    .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                    .wrap_mode(egui::TextWrapMode::Extend);
                                    if ui
                                        .add(back_btn)
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Return to enclosing archive")
                                        .clicked()
                                    {
                                        do_archive_back = true;
                                    }
                                } else if active_is_asset
                                    && (!active_author_name.is_empty() || !meta_path.is_empty())
                                    && ui.available_width() >= 150.0_f32
                                {
                                    ribbon_divider(ui, p);
                                    if active_author_is_persona {
                                        let (sig_rect, _) = ui.allocate_exact_size(
                                            egui::Vec2::splat(16.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        active_sigil_rect = Some(sig_rect);
                                    }
                                    if !active_author_name.is_empty() {
                                        let col = p.ink_on(active_author_color, p.panel);
                                        ui.label(
                                            design::medium(&active_author_name, 11.0_f32)
                                                .color(col),
                                        );
                                    }
                                    if !meta_path.is_empty() {
                                        if !active_author_name.is_empty() {
                                            ui.label(
                                                RichText::new("·")
                                                    .size(11.0_f32)
                                                    .color(p.muted_subtle()),
                                            );
                                        }
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&meta_path)
                                                    .monospace()
                                                    .size(11.0_f32)
                                                    .color(p.muted),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(format!("{meta_path}\n{selected_ref_copy}"));
                                    }
                                }
                            });
                        },
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            // egui::Sides right closure lays out right-to-left, so emit rightmost first
                            // to render visually left-to-right as: [History · vN] [Save…] [Pop out ↗] [⋯ Tools].
                            ui.menu_button(
                                design::medium("⋯ Tools", 11.5_f32).color(p.muted),
                                |ui| {
                                    ui.set_min_width(205.0_f32);
                                    if has_active_retained {
                                        if ui.button("Copy reference").clicked() {
                                            do_copy_ref = true;
                                            ui.close();
                                        }
                                        if self.selected_reference.starts_with("asset:") {
                                            if ui.button("File history…").clicked() {
                                                do_history = true;
                                                ui.close();
                                            }
                                            if ui.button("Send feedback…").clicked() {
                                                do_feedback = true;
                                                ui.close();
                                            }
                                        }
                                        if !projected
                                            && (self.selected_reference.starts_with("asset:")
                                                || self.selected_reference.starts_with("object:"))
                                            && print_preview::is_html(&meta_path, &meta_media)
                                        {
                                            let print = ui.button("Print preview…");
                                            if print.clicked() {
                                                do_print = Some(print.id);
                                                ui.close();
                                            }
                                        }
                                        if ends_with_ascii_ci(&meta_path, ".stl")
                                            || self.preview_metadata["format"] == "stl"
                                        {
                                            if ui.button("Measure mesh…").clicked() {
                                                do_measure_mesh = true;
                                                ui.close();
                                            }
                                        }
                                        if self.selected_reference.starts_with("asset:")
                                            && ends_with_ascii_ci(&meta_path, ".scad")
                                            && ui.button("Render model…").clicked()
                                        {
                                            do_render_scad = true;
                                            ui.close();
                                        }
                                        if enclosing
                                            && ui
                                                .add_enabled(
                                                    !self.preview_metadata.is_null(),
                                                    egui::Button::new("Save whole archive…"),
                                                )
                                                .clicked()
                                        {
                                            do_save_root = true;
                                            ui.close();
                                        }
                                        if !projected
                                            && (self.selected_reference.starts_with("asset:")
                                                || self.selected_reference.starts_with("object:"))
                                        {
                                            ui.separator();
                                            if ui.button("Use in command bench…").clicked() {
                                                do_mount_cmd = true;
                                                ui.close();
                                            }
                                            if ui.button("Find in this version…").clicked() {
                                                do_find_doc = true;
                                                ui.close();
                                            }
                                            if ui
                                                .add_enabled(
                                                    !self.busy,
                                                    egui::Button::new("Command receipts…"),
                                                )
                                                .clicked()
                                            {
                                                do_cmd_receipts = true;
                                                ui.close();
                                            }
                                            if ui.button("Matching registrations…").clicked() {
                                                do_registrations = true;
                                                ui.close();
                                            }
                                        }
                                        ui.separator();
                                    }
                                    if has_active_retained || has_active_workspace {
                                        if ui.button("Reload preview").clicked() {
                                            do_reload = true;
                                            ui.close();
                                        }
                                        if ui.button("Inspect raw bytes").clicked() {
                                            do_bytes = true;
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(
                                                can_external,
                                                egui::Button::new("Open external"),
                                            )
                                            .clicked()
                                        {
                                            do_external = Some(false);
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(
                                                can_external,
                                                egui::Button::new("Open with…"),
                                            )
                                            .clicked()
                                        {
                                            do_external = Some(true);
                                            ui.close();
                                        }
                                        ui.separator();
                                    }
                                    if ui.button("Open local file…").clicked() {
                                        do_open_local = true;
                                        ui.close();
                                    }
                                    ui.separator();
                                    self.artifact_utility_button(ui, 1);
                                    self.artifact_utility_button(ui, 0);
                                    self.artifact_utility_button(ui, 2);
                                    self.artifact_utility_button(ui, 3);
                                    self.artifact_utility_button(ui, 4);
                                },
                            );
                            if can_pop_out {
                                let pop_btn = egui::Button::new(
                                    design::medium("Pop out ↗", 11.5_f32)
                                        .color(p.ink_on(p.muted, p.field)),
                                )
                                .fill(p.field)
                                .stroke(Stroke::new(0.75_f32, p.hairline))
                                .corner_radius(5)
                                .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                .wrap_mode(egui::TextWrapMode::Extend);
                                if ui
                                    .add(pop_btn)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(if has_active_workspace || has_active_retained {
                                        "Open active file in standalone File viewer window"
                                    } else {
                                        "Open standalone File viewer window"
                                    })
                                    .clicked()
                                {
                                    do_pop_out = true;
                                }
                            }
                            if has_active_retained {
                                let save_label = if enclosing {
                                    "Save member…"
                                } else if projected {
                                    "Save metadata…"
                                } else {
                                    "Save…"
                                };
                                let save_fill = p.field;
                                let save_ink = p.ink_on(p.text, save_fill);
                                let save_btn = egui::Button::new(
                                    design::semibold(save_label, 11.5_f32).color(save_ink),
                                )
                                .fill(save_fill)
                                .stroke(Stroke::new(0.85_f32, p.border))
                                .corner_radius(5)
                                .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                .wrap_mode(egui::TextWrapMode::Extend);
                                if ui
                                    .add_enabled(
                                        enclosing || !self.preview_metadata.is_null(),
                                        save_btn,
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    if enclosing {
                                        do_save_member = true;
                                    } else {
                                        do_save_root = true;
                                    }
                                }
                            }
                            if let Some(rev_str) = &active_asset_rev {
                                let hist_label = format!("History · v{rev_str}");
                                let hist_fill = p.panel.lerp_to_gamma(
                                    TEAL,
                                    if dark { 0.16_f32 } else { 0.10_f32 },
                                );
                                let hist_ink = p.ink_on(TEAL, hist_fill);
                                let hist_btn = egui::Button::new(
                                    design::semibold(&hist_label, 11.5_f32).color(hist_ink),
                                )
                                .fill(hist_fill)
                                .stroke(Stroke::new(
                                    0.85_f32,
                                    hist_ink.gamma_multiply(0.50_f32),
                                ))
                                .corner_radius(5)
                                .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                .wrap_mode(egui::TextWrapMode::Extend);
                                if ui
                                    .add(hist_btn)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(
                                        "Open File History, revision diffs, and byte-bound provenance (H / Ctrl+H)",
                                    )
                                    .clicked()
                                {
                                    do_history = true;
                                }
                            }
                        },
                    );
            });
        ui.spacing_mut().item_spacing.y = prev_y_gap;
        if let Some(sig_rect) = active_sigil_rect {
            let wf = active_author_work
                .as_deref()
                .or_else(|| (!self.work.is_empty()).then_some(self.work.as_str()));
            self.paint_persona_sigil(ui, sig_rect, &active_author_id, wf);
        }
        let bar_r = bar_resp.response.rect;
        ui.painter().line_segment(
            [bar_r.left_bottom(), bar_r.right_bottom()],
            Stroke::new(1.0_f32, p.hairline),
        );

        // Dispatch any header actions cleanly before rendering the viewport body.
        if do_archive_back {
            if has_active_workspace {
                let trail = self.files.breadcrumb_trail();
                if trail.len() >= 2 {
                    self.files.navigate_trail(trail.len() - 2);
                }
            } else {
                let trail = self.viewer.breadcrumb_trail();
                if trail.len() >= 2 {
                    self.viewer.navigate_trail(trail.len() - 2);
                }
            }
        }
        if do_toggle_sidebar {
            if self.artifact_mode == ArtifactView::Editions {
                self.artifact_mode = ArtifactView::Retained;
                self.stage.artifacts_sidebar_open = true;
            } else {
                self.stage.artifacts_sidebar_open = !self.stage.artifacts_sidebar_open;
            }
        }
        if let Some(mode) = do_switch_mode {
            match mode {
                ArtifactView::Retained => {
                    self.artifact_mode = ArtifactView::Retained;
                    tab_session.user_selected_project = true;
                }
                ArtifactView::Editions => {
                    self.browse_editions();
                }
                ArtifactView::Workspace => {
                    self.artifact_mode = ArtifactView::Workspace;
                    tab_session.user_selected_project = false;
                    self.files.workspace_mode();
                    if !self.files.has_selection() {
                        self.stage.artifacts_sidebar_open = true;
                    }
                }
            }
        }
        ui.ctx()
            .data_mut(|d| d.insert_temp(tab_session_id, tab_session));
        if do_pop_out {
            let active_file = if has_active_workspace {
                self.files.current_openable_path()
            } else if has_active_retained {
                self.viewer.current_openable_path()
            } else {
                None
            };
            match active_file {
                Some((path, Some(dir))) => file_desk::open_temp_path(ui.ctx(), path, dir),
                Some((path, None)) => file_desk::open_path(ui.ctx(), path),
                None => file_desk::request(ui.ctx(), false),
            }
        }
        if do_open_local {
            file_desk::request(ui.ctx(), true);
        }
        if do_save_member {
            if let Some(entry) = member {
                self.save_artifact(Some(entry));
            }
        } else if do_save_root {
            self.save_artifact(None);
        }
        if let Some(choose) = do_external {
            if has_active_workspace {
                self.files.open_current_external(ui.ctx(), choose);
            } else {
                self.viewer.open_current_external(ui.ctx(), choose);
            }
        }
        if do_reload {
            if has_active_workspace {
                self.files.reload_current();
            } else {
                self.viewer.reload_current();
            }
        }
        if do_bytes {
            if has_active_workspace {
                self.files.inspect_current_bytes();
            } else {
                self.viewer.inspect_current_bytes();
            }
        }
        if let Some(btn_id) = do_print {
            let path = self.preview_metadata["path"]
                .as_str()
                .unwrap_or("document.html")
                .to_owned();
            let reference = self.selected_reference.clone();
            let package = self.preview_package.clone();
            self.open_print_preview(ui.ctx(), &reference, &path, package, Some(btn_id));
        }
        if do_copy_ref {
            ui.ctx().copy_text(self.selected_reference.clone());
            self.notice = "Reference copied".into();
        }
        if do_history {
            let r = self.selected_reference.clone();
            self.open_file_history(ui.ctx(), &r);
        }
        if do_feedback {
            self.asset_feedback.open(
                ui.ctx(),
                &self.root,
                &self.selected_reference,
                &self.work,
            );
        }
        if do_measure_mesh {
            self.mesh_profile.open(
                ui.ctx(),
                &self.root,
                &self.operator,
                &self.selected_reference,
                &self.work,
                None,
                self.preview_package.clone(),
            );
        }
        if do_render_scad {
            self.dialog = Some(Dialog::Render(super::render::RenderDialog::new(
                &meta_path,
                &self.selected_reference,
            )));
        }
        if do_mount_cmd {
            self.command_bench.mount(&self.selected_reference, &meta_path);
        }
        if do_find_doc {
            self.library_search.document(self.selected_reference.clone());
        }
        if do_cmd_receipts {
            let command = self.command_bench.locate(self.selected_reference.clone());
            self.command(ui.ctx(), command);
        }
        if do_registrations {
            self.library_search.registrations(
                ui.ctx(),
                &self.root,
                self.selected_reference.clone(),
            );
        }

        self.artifact_body(ui, compact, edition_note.as_deref());
    }

    fn artifact_segmented_tabs(
        ui: &mut Ui,
        cur_mode: ArtifactView,
        project_count: usize,
        editions_count: usize,
        workspace_count: usize,
        p: theme::Palette,
        dark: bool,
    ) -> Option<ArtifactView> {
        let mut clicked = None;
        let project_label = format!("Project ({project_count})");
        let deliveries_label = format!("Deliveries ({editions_count})");
        let workspace_label = format!("Workspace ({workspace_count})");
        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(0.75_f32, p.hairline))
            .corner_radius(5)
            .inner_margin(egui::Margin::same(1))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0_f32;
                    ui.spacing_mut().button_padding = egui::vec2(7.0_f32, 1.0_f32);
                    let tabs = [
                        (
                            ArtifactView::Retained,
                            project_label.as_str(),
                            "Retained studio archive files",
                        ),
                        (
                            ArtifactView::Editions,
                            deliveries_label.as_str(),
                            "Issued delivery editions",
                        ),
                        (
                            ArtifactView::Workspace,
                            workspace_label.as_str(),
                            "Editable workspace directory files",
                        ),
                    ];
                    for (mode, label, tip) in tabs {
                        let active = cur_mode == mode;
                        let fill = if active {
                            p.panel.lerp_to_gamma(
                                p.accent,
                                if dark { 0.24_f32 } else { 0.14_f32 },
                            )
                        } else {
                            Color32::TRANSPARENT
                        };
                        let ink = if active {
                            p.ink_on(p.text, fill)
                        } else {
                            p.ink_on(p.muted, p.field)
                        };
                        let stroke = if active {
                            Stroke::new(1.0_f32, p.border_for(p.accent))
                        } else {
                            Stroke::NONE
                        };
                        let text = if active {
                            design::semibold(label, 11.5_f32).color(ink)
                        } else {
                            design::medium(label, 11.5_f32).color(ink)
                        };
                        let btn = egui::Button::new(text)
                            .fill(fill)
                            .stroke(stroke)
                            .corner_radius(4)
                            .min_size(egui::vec2(0.0_f32, 20.0_f32))
                            .wrap_mode(egui::TextWrapMode::Extend);
                        let resp = ui
                            .add(btn)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(tip);
                        if active && ui.is_rect_visible(resp.rect) {
                            let rule = egui::Rect::from_min_max(
                                egui::pos2(resp.rect.left() + 5.0_f32, resp.rect.bottom() - 2.0_f32),
                                egui::pos2(resp.rect.right() - 5.0_f32, resp.rect.bottom()),
                            );
                            ui.painter()
                                .rect_filled(rule, 1.0_f32, p.ink_on(p.accent, fill));
                        }
                        if resp.clicked() && !active {
                            clicked = Some(mode);
                        }
                    }
                });
            });
        clicked
    }

    fn artifact_utility_button(&mut self, ui: &mut Ui, index: usize) {
        match index {
            0 => {
                if ui
                    .add(
                        egui::Button::new("Package reviews…")
                            .wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .clicked()
                {
                    let delivery = self
                        .selected_reference
                        .starts_with("delivery:")
                        .then_some(self.selected_reference.as_str());
                    self.package_reviews
                        .open(ui.ctx(), &self.root, &self.work, delivery);
                    ui.close();
                }
            }
            1 => {
                if ui
                    .add(
                        egui::Button::new("Search library…").wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .clicked()
                {
                    self.library_search.catalogue(self.asset_filter.clone());
                    ui.close();
                }
            }
            2 => {
                egui::containers::menu::MenuButton::new("Open reference")
                    .config(
                        egui::containers::menu::MenuConfig::new()
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
                    )
                    .ui(ui, |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.reference_input)
                                .hint_text("asset:…@revision or object:…")
                                .desired_width(330.0_f32),
                        );
                        if ui.button("Open exact resource").clicked() {
                            let reference = self.reference_input.trim().to_owned();
                            self.open_resource(ui.ctx(), reference);
                            ui.close();
                        }
                    });
            }
            3 => {
                if ui
                    .add(
                        egui::Button::new("Command bench…").wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .clicked()
                {
                    self.command_bench.open = true;
                    ui.close();
                }
            }
            4 => {
                let has_issue = if self.work.is_empty() {
                    !self.home_index.deliveries.is_empty()
                } else if let Some(activity) = self.home_index.activity(&self.work) {
                    !activity.deliveries.is_empty()
                } else {
                    self.records("deliveries")
                        .iter()
                        .any(|d| d["body"]["work"] == self.work)
                };
                if ui
                    .add_enabled(
                        has_issue,
                        egui::Button::new("Export deliveries…")
                            .wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .on_disabled_hover_text("No issued deliveries in this selection.")
                    .clicked()
                {
                    self.export_deliveries();
                    ui.close();
                }
            }
            _ => {}
        }
    }
    fn artifact_body(&mut self, ui: &mut Ui, compact: bool, edition_note: Option<&str>) {
        let vp_p = theme::palette(ui);
        if self.artifact_mode == ArtifactView::Editions {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(vp_p.canvas)
                        .inner_margin(egui::Margin::symmetric(14, 10)),
                )
                .show_inside(ui, |ui| self.edition_library(ui));
            return;
        }

        let workspace_dir = (self.artifact_mode == ArtifactView::Workspace)
            .then(|| self.snapshot.directory.clone());
        let workspace_ctx = workspace_dir
            .as_deref()
            .map(|d| format!("editable-workspace-files:{}", d.display()))
            .unwrap_or_else(|| "editable-workspace-files".to_owned());
        if let Some(dir) = workspace_dir
            .as_deref()
            .filter(|d| !d.as_os_str().is_empty())
        {
            self.files
                .sync_workspace_catalog(ui.ctx(), dir, &workspace_ctx);
        }

        if compact {
            let show_drawer = match self.artifact_mode {
                ArtifactView::Retained => {
                    self.selected_reference.is_empty() || self.stage.artifacts_sidebar_open
                }
                ArtifactView::Workspace => {
                    !self.files.has_selection() || self.stage.artifacts_sidebar_open
                }
                ArtifactView::Editions => false,
            };
            if show_drawer {
                let mut compact_open_workspace = false;
                egui::Frame::new()
                    .fill(vp_p.panel)
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| match self.artifact_mode {
                        ArtifactView::Retained => {
                            let proj_count = self.cached_asset_probes(ui.ctx()).active_count;
                            let ws_count = self.files.workspace_file_count();
                            if proj_count == 0 && ws_count > 0 {
                                let dark = ui.visuals().dark_mode;
                                let fill = vp_p.panel.lerp_to_gamma(
                                    TEAL,
                                    if dark { 0.18_f32 } else { 0.12_f32 },
                                );
                                let fg = vp_p.ink_on(TEAL, fill);
                                let lbl = format!(
                                    "View {} in Workspace →",
                                    counted(ws_count as u64, "file", "files")
                                );
                                if ui
                                    .add(
                                        egui::Button::new(design::semibold(lbl, 12.0_f32).color(fg))
                                            .fill(fill)
                                            .stroke(Stroke::new(
                                                0.85_f32,
                                                fg.gamma_multiply(0.5_f32),
                                            ))
                                            .corner_radius(5),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    compact_open_workspace = true;
                                }
                                ui.add_space(6.0_f32);
                            }
                            let before = self.selected_reference.clone();
                            self.retained_library(ui);
                            if self.selected_reference != before && !self.selected_reference.is_empty()
                            {
                                self.stage.artifacts_sidebar_open = false;
                            }
                        }
                        ArtifactView::Workspace => {
                            let dir = workspace_dir.as_deref().unwrap_or(std::path::Path::new(""));
                            if dir.as_os_str().is_empty() {
                                ui.weak("The workspace location is unavailable.");
                            } else if self.files.workspace_sidebar_ui(
                                ui,
                                dir,
                                &workspace_ctx,
                            ) {
                                self.stage.artifacts_sidebar_open = false;
                            }
                        }
                        ArtifactView::Editions => {}
                    });
                if compact_open_workspace {
                    self.artifact_mode = ArtifactView::Workspace;
                    self.files.workspace_mode();
                    self.stage.artifacts_sidebar_open = true;
                }
                return;
            }
        } else if self.stage.artifacts_sidebar_open {
            let max_sidebar_w = (ui.available_width() * 0.45_f32).clamp(240.0_f32, 380.0_f32);
            let min_sidebar_w = 240.0_f32.min(max_sidebar_w);
            let default_sidebar_w = 288.0_f32.clamp(min_sidebar_w, max_sidebar_w);
            egui::SidePanel::left("retained-artifact-list")
                .resizable(true)
                .show_separator_line(true)
                .default_width(default_sidebar_w)
                .width_range(min_sidebar_w..=max_sidebar_w)
                .frame(
                    egui::Frame::new()
                        .fill(vp_p.panel)
                        .inner_margin(egui::Margin::symmetric(8, 6)),
                )
                .show_inside(ui, |ui| {
                    let panel_rect = ui.max_rect();
                    ui.advance_cursor_after_rect(panel_rect);
                    let mut sidebar_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt("retained-artifact-list-body")
                            .max_rect(panel_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    sidebar_ui.set_clip_rect(panel_rect.intersect(ui.clip_rect()));
                    match self.artifact_mode {
                        ArtifactView::Retained => self.retained_library(&mut sidebar_ui),
                        ArtifactView::Workspace => {
                            let dir = workspace_dir.as_deref().unwrap_or(std::path::Path::new(""));
                            if dir.as_os_str().is_empty() {
                                sidebar_ui.weak("The workspace location is unavailable.");
                            } else {
                                self.files.workspace_sidebar_ui(
                                    &mut sidebar_ui,
                                    dir,
                                    &workspace_ctx,
                                );
                            }
                        }
                        ArtifactView::Editions => {}
                    }
                });
        }

        // Edge-to-edge CentralPanel viewport with ZERO nested card Frame margins (`Margin::ZERO`).
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(vp_p.canvas)
                    .inner_margin(egui::Margin::ZERO),
            )
            .show_inside(ui, |ui| match self.artifact_mode {
                ArtifactView::Workspace => {
                    let dir = workspace_dir.as_deref().unwrap_or(std::path::Path::new(""));
                    if dir.as_os_str().is_empty() {
                        egui::Frame::new()
                            .inner_margin(egui::Margin::symmetric(16, 14))
                            .show(ui, |ui| {
                                ui.weak("The workspace location is unavailable.");
                            });
                    } else if self.files.has_selection() {
                        self.files.embedded_ui_with_header(ui, true);
                    } else if self.files.current_folder_is_empty() {
                        let folder_rel = self.files.current_folder().display().to_string();
                        let mut go_parent = false;
                        egui::Frame::new()
                            .inner_margin(egui::Margin::symmetric(18, 16))
                            .show(ui, |ui| {
                                ui.label(design::caption("WORKSPACE FOLDER", vp_p.muted));
                                ui.add_space(2.0_f32);
                                ui.label(
                                    design::semibold("This folder is empty", theme::HEADING_TEXT)
                                        .color(vp_p.text),
                                );
                                ui.add_space(4.0_f32);
                                ui.label(
                                    RichText::new(format!("{folder_rel}/"))
                                        .monospace()
                                        .size(12.0_f32)
                                        .color(vp_p.muted),
                                );
                                ui.add_space(10.0_f32);
                                if ui.button("↑ Parent folder").clicked() {
                                    go_parent = true;
                                }
                            });
                        if go_parent {
                            self.files.navigate_parent_folder();
                        }
                    } else {
                        let count = self.files.workspace_file_count();
                        egui::Frame::new()
                            .inner_margin(egui::Margin::symmetric(18, 16))
                            .show(ui, |ui| {
                                ui.label(design::caption("WORKSPACE FILES", vp_p.muted));
                                ui.add_space(2.0_f32);
                                ui.label(
                                    design::semibold("Select a workspace file", theme::HEADING_TEXT)
                                        .color(vp_p.text),
                                );
                                ui.add_space(4.0_f32);
                                ui.label(
                                    RichText::new(format!(
                                        "{} in {}",
                                        counted(count as u64, "file", "files"),
                                        dir.display()
                                    ))
                                    .size(12.0_f32)
                                    .color(vp_p.muted),
                                );
                                if !self.stage.artifacts_sidebar_open {
                                    ui.add_space(8.0_f32);
                                    if ui.button("Show files drawer").clicked() {
                                        self.stage.artifacts_sidebar_open = true;
                                    }
                                }
                            });
                    }
                }
                ArtifactView::Retained => {
                    if self.preview_pending {
                        egui::Frame::new()
                            .inner_margin(egui::Margin::symmetric(16, 14))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    artifacts::paint_calm_arc(ui, 16.0_f32, vp_p.accent);
                                    ui.label("Loading exact retained bytes…");
                                    if self.selected_reference.starts_with("asset:")
                                        && ui.small_button("File history…").clicked()
                                    {
                                        self.open_file_history(
                                            ui.ctx(),
                                            &self.selected_reference.clone(),
                                        );
                                    }
                                });
                            });
                    } else if self.selected_reference.is_empty() {
                        egui::Frame::new()
                            .inner_margin(egui::Margin::symmetric(14, 8))
                            .show(ui, |ui| self.artifact_empty_breakdown(ui));
                    } else {
                        if let Some(edition) = edition_note {
                            let revision = self
                                .selected_reference
                                .rsplit_once('@')
                                .map_or("?", |(_, n)| n);
                            egui::Frame::new()
                                .fill(vp_p.panel)
                                .inner_margin(egui::Margin::symmetric(10, 3))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width().max(1.0_f32));
                                    ui.label(
                                        RichText::new(format!(
                                            "Verified attachment · File revision {revision} · {edition}"
                                        ))
                                        .size(11.0_f32)
                                        .color(vp_p.muted),
                                    )
                                    .on_hover_text(&self.selected_reference);
                                });
                        }
                        self.paint_selected_asset_pegboard_and_warnings(ui);
                        self.viewer.embedded_ui_with_header(ui, true);
                    }
                }
                ArtifactView::Editions => {}
            });
    }
    fn artifact_empty_breakdown(&mut self, ui: &mut Ui) {
        let raw_filter = self.asset_filter.trim();
        let active_dir = self.artifact_folders.directory.trim_matches('/');
        let show_all_id = egui::Id::new((
            ARTIFACTS_SHOW_ALL_ID,
            &self.root,
            &self.asset_work,
            &self.asset_owner,
            self.retired_assets,
            active_dir,
            raw_filter,
        ));
        let mut show_all = ui
            .ctx()
            .data(|d| d.get_temp::<bool>(show_all_id))
            .unwrap_or(false);
        let breakdown =
            self.cached_artifact_breakdown(ui.ctx(), raw_filter, active_dir, show_all);

        let palette = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let ws_count = self.files.workspace_file_count();
        let mut clear_filter = false;
        let mut clear_dir = false;
        let mut show_active = false;
        let mut open_workspace = false;
        let mut open_ref: Option<String> = None;
        let mut history_ref: Option<String> = None;
        let mut toggle_show_all = false;

        let scroll_out = egui::ScrollArea::vertical()
            .id_salt("artifact-empty-breakdown")
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(6.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    eyebrow(ui, "IN-SCOPE ARTIFACT SPECIMENS");
                    compact_artifact_badge(
                        ui,
                        "Archive ≠ Private Weights",
                        TEAL,
                        "Studio Archive & Community Pegboard holds shared craft tools, jigs, and notes — strictly separate from each persona's private Character Weights.",
                    );
                    if let Some(scope) = &breakdown.scope_note {
                        ui.label(RichText::new("·").color(palette.muted_subtle()));
                        ui.label(RichText::new(scope).size(11.5_f32).color(palette.muted));
                    }
                    if !active_dir.is_empty() {
                        ui.label(RichText::new("·").color(palette.muted_subtle()));
                        ui.label(
                            design::mono_bold(format!("{active_dir}/"), 11.0_f32)
                                .color(palette.ink(TEAL)),
                        );
                        if ui.small_button("All folders").clicked() {
                            clear_dir = true;
                        }
                    }
                    if self.retired_assets {
                        theme::badge(ui, "Viewing retired", palette.muted);
                        if ui.small_button("Show active").clicked() {
                            show_active = true;
                        }
                    }
                    if !raw_filter.is_empty() {
                        let fd = artifact_library::describe_filter(raw_filter);
                        if fd.pegboard_only {
                            theme::badge(ui, "Pegboard Jigs", TEAL);
                        }
                        if let Some(disc_lbl) = fd.disc_label {
                            theme::badge(
                                ui,
                                disc_lbl,
                                fd.disc_color.unwrap_or(palette.accent),
                            );
                        }
                        if let Some(tag_lbl) = &fd.tag_label {
                            theme::badge(
                                ui,
                                tag_lbl,
                                fd.tag_color.unwrap_or(palette.accent),
                            );
                        }
                        if !fd.text.is_empty() {
                            theme::badge(ui, &fd.text, palette.accent);
                        }
                        if ui.small_button("Clear filter").clicked() {
                            clear_filter = true;
                        }
                    }
                });
                ui.add_space(2.0_f32);
                ui.label(
                    design::semibold("Select an artifact", theme::HEADING_TEXT)
                        .color(palette.text),
                );

                // Quiet borderless factual summary + inline Show all N toggle when >12 in scope.
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0_f32;
                    ui.label(
                        RichText::new(&breakdown.summary_text)
                            .size(12.5_f32)
                            .color(palette.muted),
                    );
                    if breakdown.in_scope_total > 12 {
                        let toggle_lbl = if show_all {
                            "Show recent 12".to_owned()
                        } else {
                            format!("Show all {}", number(breakdown.in_scope_total as u64))
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    design::medium(toggle_lbl, 11.0_f32)
                                        .color(palette.ink_on(TEAL, palette.field)),
                                )
                                .fill(palette.field)
                                .stroke(Stroke::new(0.8_f32, palette.border))
                                .corner_radius(4)
                                .small(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            toggle_show_all = true;
                        }
                    }
                });
                ui.add_space(10.0_f32);

                if breakdown.specimens.is_empty() {
                    egui::Frame::new()
                        .fill(palette.panel)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(7)
                        .inner_margin(14)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width().min(620.0_f32));
                            if !raw_filter.is_empty() || !active_dir.is_empty() || self.retired_assets {
                                ui.label("No artifacts match the active scope or filter.");
                            } else {
                                ui.weak(
                                    "Retained files created or imported in this workspace will appear here.",
                                );
                                if ws_count > 0 {
                                    ui.add_space(10.0_f32);
                                    let btn_label = format!(
                                        "View {} in Workspace →",
                                        counted(ws_count as u64, "file", "files")
                                    );
                                    let fill = palette.panel.lerp_to_gamma(
                                        TEAL,
                                        if dark { 0.18_f32 } else { 0.12_f32 },
                                    );
                                    let fg = palette.ink_on(TEAL, fill);
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                design::semibold(btn_label, 12.0_f32).color(fg),
                                            )
                                            .fill(fill)
                                            .stroke(Stroke::new(
                                                0.85_f32,
                                                fg.gamma_multiply(0.5_f32),
                                            ))
                                            .corner_radius(5)
                                            .min_size(egui::vec2(0.0_f32, 26.0_f32)),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        open_workspace = true;
                                    }
                                }
                            }
                        });
                    return;
                }

                // Fill full available gallery width cleanly (3 cols >= 980px, 2 cols >= 520px, 1 col below).
                let max_grid_w = (ui.available_width() - 6.0_f32).max(220.0_f32);
                let cols = if max_grid_w >= 980.0_f32 {
                    3usize
                } else if max_grid_w >= 520.0_f32 {
                    2usize
                } else {
                    1usize
                };
                let col_gap = 10.0_f32;
                let card_w = ((max_grid_w - col_gap * (cols.saturating_sub(1)) as f32)
                    / cols as f32)
                    .max(220.0_f32)
                    .floor();

                for row in breakdown.specimens.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = col_gap;
                        for card in row {
                            let id = ui.make_persistent_id(("artifact-specimen-card", &card.reference));
                            let hovered = ui
                                .ctx()
                                .read_response(id)
                                .is_some_and(|r| r.hovered() || r.has_focus());
                            let card_fill = if hovered { palette.hover } else { palette.panel };
                            let card_text_ink = palette.ink_on(palette.text, card_fill);
                            let card_muted_ink = palette.ink_on(palette.muted, card_fill);
                            let card_border = if hovered {
                                palette.border.lerp_to_gamma(palette.accent, 0.55_f32)
                            } else {
                                palette.border
                            };
                            let mut card_hist_clicked = false;

                            let frame_resp = egui::Frame::new()
                                .fill(card_fill)
                                .stroke(Stroke::new(if hovered { 1.1_f32 } else { 0.9_f32 }, card_border))
                                .corner_radius(7)
                                .inner_margin(egui::Margin::symmetric(11, 9))
                                .show(ui, |ui| {
                                    let inner_card_w = (card_w - 22.0_f32)
                                        .min(ui.available_width())
                                        .max(160.0_f32);
                                    ui.set_width(inner_card_w);
                                    ui.set_max_width(inner_card_w);
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 5.0_f32;

                                        // Row 1: Extension badge + bold filename | right: clickable vN pill · size
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(&card.size_label)
                                                                .monospace()
                                                                .size(10.0_f32)
                                                                .color(card_muted_ink),
                                                        )
                                                        .wrap_mode(egui::TextWrapMode::Extend)
                                                        .selectable(false),
                                                    );
                                                    if let Some(rev) = card.rev {
                                                        let (v_bg, v_fg, v_stroke) = if rev > 1 {
                                                            let bg = card_fill.lerp_to_gamma(
                                                                palette.amber,
                                                                if dark { 0.22_f32 } else { 0.14_f32 },
                                                            );
                                                            let fg = palette.ink_on(palette.amber, bg);
                                                            (bg, fg, Stroke::new(0.8_f32, fg.gamma_multiply(0.48_f32)))
                                                        } else {
                                                            (
                                                                palette.field,
                                                                palette.ink_on(palette.muted, palette.field),
                                                                Stroke::new(0.75_f32, palette.hairline),
                                                            )
                                                        };
                                                        let v_btn = egui::Button::new(
                                                            design::mono_bold(format!("v{rev}"), 9.5_f32)
                                                                .color(v_fg),
                                                        )
                                                        .fill(v_bg)
                                                        .stroke(v_stroke)
                                                        .corner_radius(4)
                                                        .min_size(egui::vec2(0.0_f32, 16.0_f32))
                                                        .small();
                                                        if card.reference.starts_with("asset:")
                                                            && ui
                                                                .add(v_btn)
                                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                                .on_hover_text(format!(
                                                                    "Open file history (v{rev})"
                                                                ))
                                                                .clicked()
                                                        {
                                                            card_hist_clicked = true;
                                                        }
                                                    }
                                                    let left_w = ui.available_width().max(60.0_f32);
                                                    ui.allocate_ui_with_layout(
                                                        egui::vec2(left_w, 19.0_f32),
                                                        egui::Layout::left_to_right(egui::Align::Center),
                                                        |ui| {
                                                            ui.set_max_width(left_w);
                                                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                                                            compact_artifact_badge_fixed_w(
                                                                ui,
                                                                card.ext_tag,
                                                                card.ext_col,
                                                                34.0_f32,
                                                                &card.ext_hover,
                                                            );
                                                            if card.has_pegboard {
                                                                compact_artifact_badge(
                                                                    ui,
                                                                    "Pegboard",
                                                                    TEAL,
                                                                    "Community Pegboard Jig",
                                                                );
                                                            }
                                                            if !card.active_warnings.is_empty() {
                                                                let w_first = card
                                                                    .active_warnings
                                                                    .first()
                                                                    .and_then(|w| w["text"].as_str())
                                                                    .unwrap_or("Enduring active warning");
                                                                let w_tip = format!(
                                                                    "{}: {w_first}",
                                                                    counted(
                                                                        card.active_warnings.len() as u64,
                                                                        "active warning",
                                                                        "active warnings"
                                                                    )
                                                                );
                                                                compact_artifact_badge(
                                                                    ui,
                                                                    &format!(
                                                                        "! {}",
                                                                        card.active_warnings.len()
                                                                    ),
                                                                    palette.amber,
                                                                    &w_tip,
                                                                );
                                                            }
                                                            let shown =
                                                                theme::elide_filename_to_width(
                                                                    ui,
                                                                    &card.filename,
                                                                    (ui.available_width() - 1.0_f32)
                                                                        .max(24.0_f32),
                                                                    |s| {
                                                                        design::semibold(s, 13.0_f32)
                                                                            .color(card_text_ink)
                                                                    },
                                                                );
                                                            ui.add(
                                                                egui::Label::new(
                                                                    design::semibold(
                                                                        shown.as_ref(),
                                                                        13.0_f32,
                                                                    )
                                                                    .color(card_text_ink),
                                                                )
                                                                .truncate()
                                                                .selectable(false),
                                                            );
                                                        },
                                                    );
                                                },
                                            );
                                        });

                                        // Row 2: Folder / scope path + recorded cue/media detail
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&card.sub_line)
                                                    .monospace()
                                                    .size(10.5_f32)
                                                    .color(card_muted_ink),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        );
                                        if !card.meta_line.is_empty() {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&card.meta_line)
                                                        .size(11.5_f32)
                                                        .color(card_muted_ink),
                                                )
                                                .truncate()
                                                .selectable(false),
                                            );
                                        }
                                        if card.has_pegboard {
                                            if !card.pegboard_purpose.is_empty() {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "Purpose: {}",
                                                            excerpt(&card.pegboard_purpose, 110)
                                                        ))
                                                        .size(11.0_f32)
                                                        .color(card_text_ink),
                                                    )
                                                    .truncate()
                                                    .selectable(false),
                                                );
                                            }
                                            if !card.pegboard_deps.is_empty() {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "Dependencies: {}",
                                                            excerpt(&card.pegboard_deps, 96)
                                                        ))
                                                        .size(10.5_f32)
                                                        .color(card_muted_ink),
                                                    )
                                                    .truncate()
                                                    .selectable(false),
                                                );
                                            }
                                            if !card.pegboard_limits.is_empty() {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "Failure limits: {}",
                                                            excerpt(&card.pegboard_limits, 96)
                                                        ))
                                                        .size(10.5_f32)
                                                        .color(palette.ink_on(palette.amber, card_fill)),
                                                    )
                                                    .truncate()
                                                    .selectable(false),
                                                );
                                            }
                                            if !card.pegboard_tests.is_empty() {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "Test evidence: {}",
                                                            excerpt(&card.pegboard_tests, 96)
                                                        ))
                                                        .size(10.5_f32)
                                                        .color(card_muted_ink),
                                                    )
                                                    .truncate()
                                                    .selectable(false),
                                                );
                                            }
                                            if let Some(ancestor) = &card.adapted_from {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "Adapted from {ancestor}"
                                                        ))
                                                        .monospace()
                                                        .size(10.5_f32)
                                                        .color(palette.ink_on(TEAL, card_fill)),
                                                    )
                                                    .truncate()
                                                    .selectable(false),
                                                );
                                            }
                                        }
                                        if let Some(first_warn) = card.active_warnings.first() {
                                            let w_text = s(first_warn, "text");
                                            if !w_text.is_empty() {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "Active warning: {}",
                                                            excerpt(w_text, 110)
                                                        ))
                                                        .size(11.0_f32)
                                                        .color(palette.ink_on(theme::CORAL, card_fill)),
                                                    )
                                                    .truncate()
                                                    .selectable(false),
                                                );
                                            }
                                        }

                                        // Row 3: 18px author Astrolabe (or operator crest) + attribution | right: timestamp
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if !card.stamp_utc.is_empty() {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(&card.stamp_utc)
                                                                    .monospace()
                                                                    .size(10.0_f32)
                                                                    .color(card_muted_ink),
                                                            )
                                                            .wrap_mode(egui::TextWrapMode::Extend)
                                                            .selectable(false),
                                                        );
                                                    }
                                                    let left_w = ui.available_width().max(60.0_f32);
                                                    ui.allocate_ui_with_layout(
                                                        egui::vec2(left_w, 19.0_f32),
                                                        egui::Layout::left_to_right(egui::Align::Center),
                                                        |ui| {
                                                            ui.set_max_width(left_w);
                                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                                            if card.author_is_persona {
                                                                let (sig_rect, _) = ui.allocate_exact_size(
                                                                    egui::Vec2::splat(18.0_f32),
                                                                    egui::Sense::hover(),
                                                                );
                                                                let wf = (!card.work_id.is_empty())
                                                                    .then_some(card.work_id.as_str())
                                                                    .or_else(|| {
                                                                        (!self.work.is_empty())
                                                                            .then_some(self.work.as_str())
                                                                    });
                                                                self.paint_persona_sigil(
                                                                    ui,
                                                                    sig_rect,
                                                                    &card.author_id,
                                                                    wf,
                                                                );
                                                            } else if !card.author_id.is_empty() {
                                                                theme::glyph(ui, Icon::People, card_muted_ink);
                                                            }
                                                            let author_rt = if card.author_is_persona {
                                                                let author_col = palette.ink_on(
                                                                    card.author_color_base,
                                                                    card_fill,
                                                                );
                                                                design::medium(
                                                                    &card.credit,
                                                                    11.5_f32,
                                                                )
                                                                .color(author_col)
                                                            } else {
                                                                RichText::new(&card.credit)
                                                                    .size(11.5_f32)
                                                                    .color(card_muted_ink)
                                                            };
                                                            ui.add(
                                                                egui::Label::new(author_rt)
                                                                    .truncate()
                                                                    .selectable(false),
                                                            );
                                                        },
                                                    );
                                                },
                                            );
                                        });
                                    });
                                });

                            design::specimen_card_chrome(
                                ui.painter(),
                                frame_resp.response.rect,
                                7.0_f32,
                                None,
                                palette,
                                dark,
                            );
                            let resp = lazy_hover_text(
                                ui.interact(frame_resp.response.rect, id, egui::Sense::click())
                                    .on_hover_cursor(egui::CursorIcon::PointingHand),
                                || {
                                    format!(
                                        "{}\n{}\nClick to inspect exact retained artifact",
                                        card.path, card.reference
                                    )
                                },
                            );
                            if resp.has_focus() {
                                ui.painter().rect_stroke(
                                    frame_resp.response.rect,
                                    7.0_f32,
                                    Stroke::new(1.5_f32, palette.accent),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            if card_hist_clicked {
                                history_ref = Some(card.reference.clone());
                            } else if resp.clicked() {
                                open_ref = Some(card.reference.clone());
                            }
                        }
                    });
                    ui.add_space(8.0_f32);
                }

                if breakdown.in_scope_total > breakdown.specimens.len() {
                    ui.add_space(2.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0_f32;
                        ui.label(
                            RichText::new(format!(
                                "Showing {} of {} in-scope artifacts",
                                breakdown.specimens.len(),
                                number(breakdown.in_scope_total as u64)
                            ))
                            .size(11.5_f32)
                            .color(palette.muted),
                        );
                        if !show_all
                            && ui
                                .small_button(format!(
                                    "Show all {}",
                                    number(breakdown.in_scope_total as u64)
                                ))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                        {
                            toggle_show_all = true;
                        }
                    });
                }
                ui.add_space(16.0_f32);
            });

        if scroll_out.content_size.y > scroll_out.inner_rect.height() + 2.0_f32
            && scroll_out.state.offset.y + scroll_out.inner_rect.height()
                < scroll_out.content_size.y - 2.0_f32
        {
            paint_bottom_scroll_fade(ui, scroll_out.inner_rect, palette.canvas);
        }

        if toggle_show_all {
            show_all = !show_all;
            ui.ctx().data_mut(|d| d.insert_temp(show_all_id, show_all));
            ui.ctx().request_repaint();
        }
        if show_active {
            self.retired_assets = false;
            self.artifact_folders.directory.clear();
        }
        if clear_dir {
            self.artifact_folders.directory.clear();
        }
        if clear_filter {
            self.asset_filter.clear();
        }
        if open_workspace {
            self.artifact_mode = ArtifactView::Workspace;
            self.files.workspace_mode();
            if !self.files.has_selection() {
                self.stage.artifacts_sidebar_open = true;
            }
        }
        if let Some(reference) = history_ref {
            self.open_file_history(ui.ctx(), &reference);
        } else if let Some(reference) = open_ref {
            self.open_resource(ui.ctx(), reference);
        }
    }

    fn paint_selected_asset_pegboard_and_warnings(&mut self, ui: &mut Ui) {
        if !self.selected_reference.starts_with("asset:") {
            return;
        }
        let selected_ref = self.selected_reference.clone();
        let asset_opt = self
            .snapshot
            .assets
            .iter()
            .find(|a| a["reference"].as_str() == Some(selected_ref.as_str()))
            .cloned();
        let pegboard = asset_opt
            .as_ref()
            .and_then(|a| a["body"].get("pegboard"))
            .filter(|v| v.is_object())
            .or_else(|| {
                self.preview_metadata
                    .get("pegboard")
                    .filter(|v| v.is_object())
            })
            .cloned();

        let selected_aid = asset_id_from_ref(&selected_ref);
        let warnings: Vec<Value> = asset_opt
            .as_ref()
            .and_then(|a| a["active_warnings"].as_array())
            .or_else(|| {
                (!selected_aid.is_empty())
                    .then(|| {
                        self.snapshot
                            .assets
                            .iter()
                            .find(|a| asset_id_from_ref(s(a, "reference")) == selected_aid)
                            .and_then(|a| a["active_warnings"].as_array())
                    })
                    .flatten()
            })
            .or_else(|| self.preview_metadata["active_warnings"].as_array())
            .cloned()
            .unwrap_or_default();

        let p = theme::palette(ui);
        let mut open_ancestor: Option<String> = None;
        let mut open_feedback = false;

        if !warnings.is_empty() {
            let wash = p.wash(theme::CORAL);
            let ink = p.ink_on(theme::CORAL, wash);
            egui::Frame::new()
                .fill(wash)
                .stroke(Stroke::new(0.9_f32, p.border_for(theme::CORAL)))
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width().max(1.0_f32));
                    ui.horizontal_wrapped(|ui| {
                        design::pill_tag(
                            ui,
                            &format!("Enduring Active Warnings ({})", warnings.len()),
                            theme::CORAL,
                            false,
                            true,
                        );
                        ui.label(
                            RichText::new("Persists across all revisions until resolved")
                                .size(11.0_f32)
                                .color(ink),
                        );
                        if ui
                            .small_button("Inspect / Resolve…")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            open_feedback = true;
                        }
                    });
                    for w in warnings.iter().take(3) {
                        let w_author = self.label(s(w, "author"));
                        let w_text = s(w, "text");
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "{w_author}: {}",
                                    excerpt(w_text, 180)
                                ))
                                .size(11.5_f32)
                                .color(p.text),
                            )
                            .wrap(),
                        );
                    }
                });
        }

        if let Some(peg) = pegboard {
            let wash = p.wash(TEAL);
            let ink = p.ink_on(TEAL, wash);
            let purpose = peg["purpose"].as_str().unwrap_or("").trim();
            let deps = join_pegboard_field(&peg, "dependencies");
            let tests = join_pegboard_field(&peg, "test_evidence");
            let limits = join_pegboard_field(&peg, "failure_limits");
            let adapted = peg["adapted_from"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            egui::Frame::new()
                .fill(wash)
                .stroke(Stroke::new(0.8_f32, p.border_for(TEAL)))
                .inner_margin(egui::Margin::symmetric(10, 5))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width().max(1.0_f32));
                    ui.horizontal_wrapped(|ui| {
                        design::pill_tag(ui, "Community Pegboard", TEAL, false, true);
                        if !purpose.is_empty() {
                            ui.label(
                                RichText::new(purpose)
                                    .size(11.5_f32)
                                    .color(ink),
                            );
                        }
                        if let Some(ancestor) = adapted {
                            if ui
                                .link(format!("Adapted from {ancestor}"))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!("Open ancestor lineage reference\n{ancestor}"))
                                .clicked()
                            {
                                open_ancestor = Some(ancestor.to_owned());
                            }
                        }
                    });
                    let mut details: Vec<String> = Vec::new();
                    if !deps.is_empty() {
                        details.push(format!("Dependencies: {deps}"));
                    }
                    if !tests.is_empty() {
                        details.push(format!("Test evidence: {tests}"));
                    }
                    if !limits.is_empty() {
                        details.push(format!("Failure limits: {limits}"));
                    }
                    if !details.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(details.join("  ·  "))
                                    .size(11.0_f32)
                                    .color(p.muted),
                            )
                            .wrap(),
                        );
                    }
                });
        }

        if open_feedback {
            let work = asset_opt
                .as_ref()
                .and_then(|a| a["body"]["work"].as_str())
                .filter(|w| !w.is_empty())
                .unwrap_or(self.work.as_str())
                .to_owned();
            self.asset_feedback
                .open(ui.ctx(), &self.root, &selected_ref, &work);
        }
        if let Some(ancestor) = open_ancestor {
            self.open_resource(ui.ctx(), ancestor);
        }
    }
}
