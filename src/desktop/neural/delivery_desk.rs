//! The issued package, its exact file revisions and the operator's review.
use super::*;

mod cam;
mod compare;
mod dispatch;
mod issued_document;
mod origins;
mod preview;
mod receiving;
mod requests;
mod updates;
use preview::{Format, Inline};
pub(super) use preview::ZipFile;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum DetailTab {
    #[default]
    ChecksAndReviews,
    UseAndLimits,
    Provenance,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum DrawerPane {
    #[default]
    Files,
    ChecksAndReviews,
    UseAndLimits,
    Provenance,
}

#[derive(Default)]
struct CitedReviewCache {
    populated: bool,
    generation: u64,
    cursor: i64,
    events_len: usize,
    work: String,
    /// Maps each cited `package_review` `body["reference"]` to its highest-priority index in `App::events`.
    index_by_ref: BTreeMap<String, usize>,
}

#[derive(Default)]
struct AssetPathIndex {
    populated: bool,
    generation: u64,
    cursor: i64,
    assets_len: usize,
    index_by_ref: std::collections::HashMap<String, usize>,
}

impl AssetPathIndex {
    fn is_fresh(&self, generation: u64, cursor: i64, assets_len: usize) -> bool {
        self.populated
            && self.generation == generation
            && self.cursor == cursor
            && self.assets_len == assets_len
    }
}

#[derive(Default)]
struct ExplorerListCache {
    populated: bool,
    package: String,
    file_count: usize,
    directory: String,
    query: String,
    category: Option<ArtifactGroup>,
    rows: Vec<ai_personas::library_folders::Entry>,
}

#[derive(Clone, PartialEq, Eq)]
struct DeliveryModelStamp {
    delivery_ref: String,
    delivery_rev: Option<i64>,
    deliveries_count: usize,
    assets_len: usize,
    receiving_checks_len: usize,
    human_requests_len: usize,
    active_requests_len: usize,
    work_count: usize,
    issued_seq: Option<i64>,
}

#[derive(Default)]
struct CheckTallyCache {
    delivery: String,
    checks_len: usize,
    last_check_seq: Option<i64>,
    events_len: usize,
    tally: Option<ReceivingCheckTally>,
    badge: Option<(String, Color32, String)>,
}

#[derive(Default)]
struct RetiredPeerPassesCache {
    populated: bool,
    delivery: String,
    events_len: usize,
    last_seq: Option<i64>,
    snapshot_generation: u64,
    assets_len: usize,
    count: usize,
    details: Arc<Vec<String>>,
}

impl RetiredPeerPassesCache {
    fn is_fresh(
        &self,
        delivery: &str,
        events_len: usize,
        last_seq: Option<i64>,
        snapshot_generation: u64,
        assets_len: usize,
    ) -> bool {
        self.populated
            && self.delivery == delivery
            && self.events_len == events_len
            && self.last_seq == last_seq
            && self.snapshot_generation == snapshot_generation
            && self.assets_len == assets_len
    }
}

pub(super) struct Desk {
    package: String,
    model_stamp: Option<DeliveryModelStamp>,
    model: Option<Arc<Package>>,
    check_tally_cache: CheckTallyCache,
    retired_peer_passes: RetiredPeerPassesCache,
    selected: usize,
    explorer_scrolled_selection: Option<(String, usize)>,
    pending_file: Option<String>,
    detail_tab: DetailTab,
    folio_drawer_open: bool,
    drawer_pane: DrawerPane,
    inline: Inline,
    focus_preview: bool,
    document_trail: Vec<(String, String)>, // bounded path through this edition's documents
    slip: usize,
    slip_page: usize,
    show_references: bool,
    file_page: usize,
    file_folders: crate::desktop::folder_nav::Folders,
    explorer_folders: crate::desktop::folder_nav::Folders,
    request_page: usize,
    brief_page: usize,
    check_page: usize,
    updates: updates::Updates,
    cited_reviews: CitedReviewCache,
    asset_index: AssetPathIndex,
    explorer_cache: ExplorerListCache,
    origins: Option<origins::Window>,
    compare: Option<compare::Window>,
    lookup_return: Option<compare::Return>,
    cam: Option<cam::Window>,
    explorer_search: String,
    explorer_category: Option<ArtifactGroup>,
    file_search: String,
    origin: Option<(String, ReturnTo)>,
}

impl Default for Desk {
    fn default() -> Self {
        Self {
            package: String::new(),
            model_stamp: None,
            model: None,
            check_tally_cache: CheckTallyCache::default(),
            retired_peer_passes: RetiredPeerPassesCache::default(),
            selected: 0,
            explorer_scrolled_selection: None,
            pending_file: None,
            detail_tab: DetailTab::default(),
            folio_drawer_open: true,
            drawer_pane: DrawerPane::default(),
            inline: Inline::default(),
            focus_preview: false,
            document_trail: Vec::new(),
            slip: 0,
            slip_page: 0,
            show_references: false,
            file_page: 0,
            file_folders: Default::default(),
            explorer_folders: Default::default(),
            request_page: 0,
            brief_page: 0,
            check_page: 0,
            updates: updates::Updates::default(),
            cited_reviews: CitedReviewCache::default(),
            asset_index: AssetPathIndex::default(),
            explorer_cache: ExplorerListCache::default(),
            origins: None,
            compare: None,
            lookup_return: None,
            cam: None,
            explorer_search: String::new(),
            explorer_category: None,
            file_search: String::new(),
            origin: None,
        }
    }
}

#[derive(Clone)]
pub(super) struct ReturnTo {
    pub package: String,
    pub work: String,
    pub file: String,
}

impl Desk {
    pub(super) fn new(gl: Option<&Arc<eframe::glow::Context>>) -> Self {
        Self { inline: Inline::new(gl), ..Self::default() }
    }
    pub(super) fn close_overlay(&mut self) { self.cam = None; }
    pub(super) fn find_is_open(&self) -> bool { self.inline.find_is_open() }
    pub(super) fn release(&mut self) {
        self.close_overlay();
        self.inline.release();
        self.model_stamp = None;
        self.check_tally_cache = CheckTallyCache::default();
        self.retired_peer_passes = RetiredPeerPassesCache::default();
        self.asset_index = AssetPathIndex::default();
        self.explorer_cache = ExplorerListCache::default();
        self.updates = updates::Updates::default();
    }

    pub(super) fn selected_file(&self) -> Option<&str> {
        self.model.as_ref()?.files.get(self.selected).map(|f| f.reference.as_str())
    }

    pub(super) fn record_origin(
        &mut self,
        from_delivery: bool,
        package: &str,
        work: &str,
        file: &str,
    ) {
        self.set_return(
            file,
            from_delivery.then(|| ReturnTo {
                package: package.into(),
                work: work.into(),
                file: file.into(),
            }),
        );
    }

    pub(super) fn return_for(&self, inspected: &str) -> Option<ReturnTo> {
        self.origin
            .as_ref()
            .filter(|(file, _)| file == inspected)
            .map(|(_, target)| target.clone())
    }

    pub(super) fn set_return(&mut self, inspected: &str, target: Option<ReturnTo>) {
        self.lookup_return = None;
        self.origin = target.map(|target| (inspected.into(), target));
    }
}

struct File {
    reference: String,
    path: String,
    lower_path: String,
    lower_reference: String,
    media: String,
    digest: Option<String>,
    bytes: Option<u64>,
    author: Option<String>,
    qualifications: Vec<String>,
    format: Format,
    tag: FileTag,
}

struct Package {
    body: Value,
    reference: String,
    digest: Option<String>,
    files: Vec<File>,
    by_reference: BTreeMap<String, usize>,
    paths: Arc<BTreeMap<PathBuf, String>>,
    group_counts: Vec<(ArtifactGroup, usize)>,
    issued: Option<String>,
    requests: Vec<usize>,
    briefs: Vec<usize>,
}

impl Package {
    fn load(app: &App, record: &Value) -> Self {
        let reference = inbox::handle(record);
        let body = &record["body"];
        let assets: std::collections::HashMap<&str, &Value> = app
            .snapshot
            .assets
            .iter()
            .map(|a| (s(a, "reference"), a))
            .collect();
        let files: Vec<_> = strings(&body["artifacts"])
            .map(|reference| {
                let asset = assets.get(reference).copied().unwrap_or(&Value::Null);
                let metadata = &asset["body"];
                let path = metadata["path"]
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .unwrap_or(reference);
                let media = s(asset, "media");
                let tag = classify_artifact(path);
                File {
                    reference: reference.into(),
                    path: path.into(),
                    lower_path: path.to_lowercase(),
                    lower_reference: reference.to_lowercase(),
                    media: media.into(),
                    digest: metadata["blob"].as_str().map(str::to_owned),
                    bytes: asset["size"].as_u64(),
                    author: metadata["last_content_author"]
                        .as_str()
                        .or_else(|| metadata["owner"].as_str())
                        .map(str::to_owned),
                    qualifications: strings(&metadata["qualifications"])
                        .map(str::to_owned)
                        .collect(),
                    format: Format::identify(path, media),
                    tag,
                }
            })
            .collect();
        let paths: Arc<BTreeMap<PathBuf, String>> = Arc::new(
            files
                .iter()
                .filter(|f| !f.path.is_empty() && f.path != f.reference)
                .map(|f| (PathBuf::from(&f.path), f.reference.clone()))
                .collect(),
        );
        let group_counts = package_group_counts(&files);
        let issue_event = app.indexed_issue(&reference, body);
        let issued = issue_event
            .and_then(|e| e["created_utc"].as_str())
            .map(str::to_owned);
        let digest = issue_event
            .and_then(|e| e["digest"].as_str())
            .filter(|d| !d.is_empty())
            .map(str::to_owned)
            .or_else(|| files.first().and_then(|f| f.digest.clone()));
        Self {
            body: body.clone(),
            digest,
            requests: requests::using_edition(app, &reference),
            briefs: app.records("work").iter().enumerate()
                .filter_map(|(i, w)| (w["body"]["from_edition"] == reference).then_some(i)).collect(),
            reference,
            by_reference: files.iter().enumerate().map(|(i, f)| (f.reference.clone(), i)).collect(),
            paths,
            group_counts,
            files,
            issued,
        }
    }

    fn default_file(&self) -> usize {
        self.files
            .iter()
            .position(|f| f.format.visual() && f.bytes.is_some_and(|n| n <= preview::SOURCE_LIMIT))
            .or_else(|| self.files.iter().position(|f| f.format.archive() && f.bytes.is_some_and(|n| n <= preview::SOURCE_LIMIT)))
            .or_else(|| {
                self.files.iter().position(|f| {
                    f.format.inline() && f.bytes.is_some_and(|n| n <= preview::SOURCE_LIMIT)
                })
            })
            .unwrap_or(0)
    }
}

fn auto_descend_single_folder(directory: &mut String, files: &[File]) {
    use ai_personas::library_folders::{self, Entry};
    loop {
        let rows = library_folders::entries(
            Some(directory.as_str()),
            files.iter().enumerate().map(|(i, f)| (i, f.path.as_str())),
        );
        match rows.as_slice() {
            [Entry::Folder { name, .. }] => {
                let next = library_folders::child(directory, name);
                if next == *directory {
                    break;
                }
                *directory = next;
            }
            _ => break,
        }
    }
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn cited_reviews(body: &Value) -> Vec<&str> {
    let value = &body["reviews"];
    value
        .as_str()
        .into_iter()
        .chain(strings(value))
        .filter(|r| !r.trim().is_empty())
        .collect()
}

pub(super) fn scope(body: &Value) -> (&str, egui::Color32) {
    match s(body, "scope") {
        "partial" => ("Partial delivery", theme::ACCENT),
        "claimed_complete" => ("Claimed complete", TEAL),
        other if !other.is_empty() => (other, TEAL),
        _ => ("Scope not recorded", theme::ACCENT),
    }
}

fn heading(ui: &mut Ui, title: &str) {
    let p = theme::palette(ui);
    ui.label(design::semibold(title, 16.0_f32).color(p.text));
}

fn panel(ui: &Ui) -> egui::Frame {
    let p = theme::palette(ui);
    egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .inner_margin(13)
        .corner_radius(8)
}

/// Padded, horizontally centered state card for the delivery page.
fn centered_state_card(
    ui: &mut Ui,
    kind: design::StateKind,
    title: &str,
    detail: &str,
    add_actions: impl FnOnce(&mut Ui),
) {
    let avail = ui.available_size();
    let pad_x = 24.0_f32;
    let card_w = (avail.x - pad_x * 2.0_f32)
        .max(160.0_f32)
        .min(480.0_f32)
        .min(avail.x.max(1.0_f32));
    ui.add_space((avail.y * 0.16_f32).clamp(24.0_f32, 120.0_f32));
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0_f32;
        let left_gap = ((avail.x - card_w) * 0.5_f32).max(0.0_f32);
        if left_gap > 0.0_f32 {
            ui.add_space(left_gap);
        }
        ui.vertical(|ui| {
            ui.set_width(card_w);
            design::state_card(ui, kind, title, detail, add_actions);
        });
    });
}

#[derive(PartialEq)]
enum Jump {
    UseAndLimits,
    Files,
    Updates,
}

fn revision(reference: &str) -> Option<&str> {
    reference.rsplit_once('@').map(|(_, n)| n)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArtifactGroup {
    Schematic,
    Pcb,
    Cam,
    Bom,
    Visual,
    Cad,
    Docs,
    Archive,
    DataCode,
}

impl ArtifactGroup {
    const ALL: &'static [Self] = &[
        Self::Schematic,
        Self::Pcb,
        Self::Cam,
        Self::Bom,
        Self::Visual,
        Self::Cad,
        Self::Docs,
        Self::Archive,
        Self::DataCode,
    ];

    fn short_label(self) -> &'static str {
        match self {
            Self::Schematic => "SCH",
            Self::Pcb => "PCB",
            Self::Cam => "CAM",
            Self::Bom => "BOM",
            Self::Visual => "IMG",
            Self::Cad => "CAD",
            Self::Docs => "DOC",
            Self::Archive => "ZIP",
            Self::DataCode => "DATA",
        }
    }

    fn full_label(self) -> &'static str {
        match self {
            Self::Schematic => "Schematics & simulation",
            Self::Pcb => "PCB layout",
            Self::Cam => "Gerber & drill CAM",
            Self::Bom => "BOM & assembly",
            Self::Visual => "Plots & visuals",
            Self::Cad => "3D CAD & mechanical",
            Self::Docs => "Reports & docs",
            Self::Archive => "Archives",
            Self::DataCode => "Data & code",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Self::Schematic => Color32::from_rgb(238, 178, 88),
            Self::Pcb => theme::ACCENT,
            Self::Cam => Color32::from_rgb(82, 206, 152),
            Self::Bom => PURPLE,
            Self::Visual => Color32::from_rgb(219, 134, 158),
            Self::Cad => theme::GREEN,
            Self::Docs => TEAL,
            Self::Archive => Color32::from_rgb(230, 180, 96),
            Self::DataCode => Color32::from_rgb(121, 166, 230),
        }
    }
}

#[derive(Clone, Copy)]
struct FileTag {
    label: &'static str,
    color: Color32,
    group: ArtifactGroup,
}

fn is_bom_basename(basename: &str) -> bool {
    let lower = basename.to_ascii_lowercase();
    if lower.contains("bill_of_materials")
        || lower.contains("bill-of-materials")
        || lower.contains("pick_and_place")
        || lower.contains("pick-and-place")
    {
        return true;
    }
    let stem = lower.rsplit_once('.').map_or(lower.as_str(), |(s, _)| s);
    stem.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| matches!(tok, "bom" | "cpl" | "pnp" | "picknplace"))
}

fn classify_artifact(path: &str) -> FileTag {
    let basename = ai_personas::library_folders::split(path).1;
    let ext = basename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "csv" | "tsv" | "xlsx" | "ods" | "json") && is_bom_basename(basename) {
        return FileTag {
            label: "BOM",
            color: PURPLE,
            group: ArtifactGroup::Bom,
        };
    }
    let pres = crate::desktop::renderers::probe_path(path, None);
    let group = match ext.as_str() {
        "kicad_sch" | "kicad_sym" | "sch" | "cir" | "spice" | "sp" | "ckt" | "net" | "vcd" => {
            ArtifactGroup::Schematic
        }
        "kicad_pcb" | "kicad_mod" | "pcb" | "kicad_pro" | "kicad_prl" => ArtifactGroup::Pcb,
        "drl" | "xln" | "exc" | "gbr" | "ger" | "gerber" | "gtl" | "gbl" | "gts" | "gbs"
        | "gto" | "gbo" | "gtp" | "gbp" | "gko" | "gml" | "gm1" => ArtifactGroup::Cam,
        other if widgets::is_numbered_gerber_ext(other) => ArtifactGroup::Cam,
        _ => match pres.discipline {
            "EDA/PCB" => ArtifactGroup::Pcb,
            "CAM" => ArtifactGroup::Cam,
            "CAD/3D" => ArtifactGroup::Cad,
            "Media" | "Diagrams" => ArtifactGroup::Visual,
            "Docs" => ArtifactGroup::Docs,
            "Archives" => ArtifactGroup::Archive,
            _ => ArtifactGroup::DataCode,
        },
    };
    FileTag {
        label: pres.tag,
        color: pres.color,
        group,
    }
}

fn package_group_counts(files: &[File]) -> Vec<(ArtifactGroup, usize)> {
    let mut counts = [0usize; 9];
    for f in files {
        let idx = match f.tag.group {
            ArtifactGroup::Schematic => 0,
            ArtifactGroup::Pcb => 1,
            ArtifactGroup::Cam => 2,
            ArtifactGroup::Bom => 3,
            ArtifactGroup::Visual => 4,
            ArtifactGroup::Cad => 5,
            ArtifactGroup::Docs => 6,
            ArtifactGroup::Archive => 7,
            ArtifactGroup::DataCode => 8,
        };
        counts[idx] += 1;
    }
    ArtifactGroup::ALL
        .iter()
        .copied()
        .zip(counts)
        .filter(|&(_, n)| n > 0)
        .collect()
}

fn short_utc(utc: &str) -> String {
    let split = utc.split_once('T').or_else(|| utc.split_once(' '));
    if let Some((date, rest)) = split {
        if date.len() == 10 {
            if let Some(hm) = rest.get(..5) {
                if hm.as_bytes().get(2) == Some(&b':') {
                    return format!("{date} {hm} UTC");
                }
            }
        }
    }
    utc.to_owned()
}

fn paint_left_stripe(
    ui: &Ui,
    rect: egui::Rect,
    inset_x: f32,
    width: f32,
    inset_y: f32,
    color: Color32,
) {
    let clamped_y = inset_y.min((rect.height() - 4.0_f32).max(0.0_f32) * 0.5_f32);
    if rect.height() > 6.0_f32 {
        let stripe = egui::Rect::from_min_max(
            egui::pos2(rect.left() + inset_x, rect.top() + clamped_y),
            egui::pos2(rect.left() + inset_x + width, rect.bottom() - clamped_y),
        );
        ui.painter().rect_filled(stripe, 2_u8, color);
    }
}

/// Atomic status pill that measures text before allocation so `horizontal_wrapped`
/// wraps cleanly onto the next row with zero right-edge overflow.
fn status_pill(ui: &mut Ui, text: &str, color: Color32, hover: &str) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let fill = widgets::dual_wash(p, dark, color);
    let ink = p.ink_on(color, fill);
    let border = widgets::dual_border(p, dark, color);
    let max_text_w = (ui.max_rect().width() - 16.0_f32).max(40.0_f32);
    let galley = egui::WidgetText::from(RichText::new(text).size(11.5_f32)).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_text_w,
        egui::TextStyle::Small,
    );
    let pad = egui::vec2(6.5_f32, 2.5_f32);
    let size = egui::vec2(
        (galley.size().x + pad.x * 2.0_f32).min(ui.max_rect().width().max(40.0_f32)),
        galley.size().y + pad.y * 2.0_f32,
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect(
        rect,
        5,
        fill,
        Stroke::new(0.8_f32, border),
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
    if !hover.is_empty() {
        resp.on_hover_text(hover);
    }
}

/// Clickable atomic status / filter pill with crisp hover and active states.
fn status_pill_button(ui: &mut Ui, text: &str, color: Color32, active: bool, hover: &str) -> bool {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let pad = egui::vec2(6.5_f32, 2.5_f32);
    let avail_w = ui.available_width().max(40.0_f32);
    let max_text_w = (avail_w - pad.x * 2.0_f32).max(24.0_f32);
    let rich = if active {
        design::semibold(text, 11.5_f32)
    } else {
        design::medium(text, 11.5_f32)
    };
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_text_w,
        egui::TextStyle::Small,
    );
    let size = egui::vec2(
        (galley.size().x + pad.x * 2.0_f32).min(avail_w),
        galley.size().y + pad.y * 2.0_f32,
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            active,
            text,
        )
    });
    let hovered = resp.hovered() || resp.has_focus();
    let fill = if active {
        p.panel
            .lerp_to_gamma(color, if dark { 0.24_f32 } else { 0.15_f32 })
    } else if hovered {
        p.hover
            .lerp_to_gamma(color, if dark { 0.16_f32 } else { 0.10_f32 })
    } else {
        widgets::dual_wash(p, dark, color)
    };
    let ink = p.ink_on(color, fill);
    let stroke = if active || hovered {
        Stroke::new(1.3_f32, ink)
    } else {
        Stroke::new(0.8_f32, widgets::dual_border(p, dark, color))
    };
    ui.painter()
        .rect(rect, 5, fill, stroke, egui::StrokeKind::Inside);
    ui.painter().galley(
        egui::pos2(
            rect.left() + pad.x,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let resp = if !hover.is_empty() {
        resp.on_hover_text(hover)
    } else {
        resp
    };
    resp.clicked()
}

/// Compact fixed-height engineering file-type micro-pill (`SCH`, `PCB`, `GBR`, `BOM`, etc.).
fn file_tag_pill(ui: &mut Ui, tag: &str, color: Color32, hover: &str) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let fill = widgets::dual_wash(p, dark, color);
    let ink = p.ink_on(color, fill);
    let border = widgets::dual_border(p, dark, color);
    let galley = egui::WidgetText::from(design::mono_bold(tag, 10.0_f32))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Small,
        );
    let pad = egui::vec2(4.5_f32, 1.5_f32);
    let size = egui::vec2(
        (galley.size().x + pad.x * 2.0_f32).max(28.0_f32),
        galley.size().y + pad.y * 2.0_f32,
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect(
        rect,
        4,
        fill,
        Stroke::new(0.75_f32, border),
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

fn detail_tab_button(
    ui: &mut Ui,
    current: &mut DetailTab,
    target: DetailTab,
    label: &str,
    badge: Option<(&str, Color32)>,
    compact: bool,
) {
    let p = theme::palette(ui);
    let selected = *current == target;
    let text_col = if selected { p.text } else { p.muted };
    let font_size = if compact {
        11.5_f32
    } else {
        theme::BUTTON_TEXT
    };
    let galley = egui::WidgetText::from(if selected {
        design::semibold(label, font_size)
    } else {
        design::medium(label, font_size)
    })
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Button,
    );
    let dark = ui.visuals().dark_mode;
    let badge_galley = badge.map(|(text, col)| {
        let g = egui::WidgetText::from(
            RichText::new(text).size(if compact { 10.0_f32 } else { 11.0_f32 }),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Small,
        );
        (g, col)
    });
    let pad_x = if compact { 6.0_f32 } else { 10.0_f32 };
    let gap = if compact { 4.0_f32 } else { 6.0_f32 };
    let badge_pad_x = if compact { 3.5_f32 } else { 5.5_f32 };
    let badge_w = badge_galley
        .as_ref()
        .map_or(0.0_f32, |(g, _)| gap + g.size().x + badge_pad_x * 2.0_f32);
    let width = (pad_x * 2.0_f32 + galley.size().x + badge_w)
        .min(ui.max_rect().width().max(56.0_f32));
    let height = if compact { 25.0_f32 } else { 31.0_f32 };
    let (r, resp) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            label,
        )
    });
    let hovered = resp.hovered() || resp.has_focus();
    if selected {
        let fill = p.panel.lerp_to_gamma(p.selection, 0.65_f32);
        ui.painter().rect_filled(r, 7, fill);
        ui.painter().rect_stroke(
            r,
            7,
            Stroke::new(1.0_f32, p.border.lerp_to_gamma(p.accent, 0.55_f32)),
            egui::StrokeKind::Inside,
        );
        let bar = egui::Rect::from_min_max(
            egui::pos2(r.left() + 9.0_f32, r.bottom() - 2.5_f32),
            egui::pos2(r.right() - 9.0_f32, r.bottom() - 0.5_f32),
        );
        ui.painter().rect_filled(bar, 1, p.accent);
    } else if hovered {
        ui.painter().rect_filled(r, 7, p.hover);
        ui.painter().rect_stroke(
            r,
            7,
            Stroke::new(1.0_f32, p.border.lerp_to_gamma(p.muted, 0.45_f32)),
            egui::StrokeKind::Inside,
        );
    }
    let label_x = r.left() + pad_x;
    let label_w = galley.size().x;
    ui.painter().galley(
        egui::pos2(label_x, r.center().y - galley.size().y * 0.5_f32),
        galley,
        if hovered { p.text } else { text_col },
    );
    if let Some((bg, col)) = badge_galley {
        let bx = label_x + label_w + gap;
        let bw = bg.size().x + badge_pad_x * 2.0_f32;
        let bh = bg.size().y + 3.0_f32;
        if bx + bw <= r.right() - 4.0_f32 {
            let br = egui::Rect::from_center_size(
                egui::pos2(bx + bw * 0.5_f32, r.center().y),
                egui::vec2(bw, bh),
            );
            let badge_fill = widgets::dual_wash(p, dark, col);
            let badge_ink = p.ink_on(col, badge_fill);
            let badge_border = widgets::dual_border(p, dark, col);
            ui.painter().rect(
                br,
                4,
                badge_fill,
                Stroke::new(0.75_f32, badge_border),
                egui::StrokeKind::Inside,
            );
            ui.painter().galley(
                egui::pos2(
                    br.left() + badge_pad_x,
                    br.center().y - bg.size().y * 0.5_f32,
                ),
                bg,
                badge_ink,
            );
        }
    }
    if resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
    {
        *current = target;
    }
}

#[derive(Clone)]
pub(super) struct ReceivingCheckTally {
    pub(super) total: usize,
    pub(super) passed: usize,
    pub(super) issues: usize,
    pub(super) unresolved: usize,
    pub(super) latest_detail: Option<String>,
    pub(super) latest_status: Option<String>,
}

impl ReceivingCheckTally {
    pub(super) fn all_passed(&self) -> bool {
        self.total > 0 && self.passed == self.total && self.issues == 0
    }
}

fn format_receiving_check_summary_badge(
    tally: &ReceivingCheckTally,
    dispatch_filter: Option<u64>,
    include_click_hint: bool,
) -> Option<(String, Color32, String)> {
    if tally.total == 0 {
        return None;
    }
    let noun = if dispatch_filter.is_some() {
        "slip check"
    } else {
        "check"
    };
    let plural = if dispatch_filter.is_some() {
        "slip checks"
    } else {
        "checks"
    };
    let (label, color) = if tally.all_passed() {
        (
            if tally.total == 1 {
                if dispatch_filter.is_some() {
                    "✓ Slip check passed".to_owned()
                } else {
                    "✓ Check passed".to_owned()
                }
            } else {
                format!("✓ {} {plural} passed", tally.total)
            },
            theme::GREEN,
        )
    } else if tally.issues > 0 && tally.passed > 0 {
        (
            format!("! {}/{} {plural} passed", tally.passed, tally.total),
            theme::ACCENT,
        )
    } else if tally.issues > 0 {
        let text = if tally.total == 1 {
            match &tally.latest_status {
                Some(st) => {
                    if dispatch_filter.is_some() {
                        format!("! Slip check · {st}")
                    } else {
                        format!("! Check · {st}")
                    }
                }
                None => format!("! {noun} issue"),
            }
        } else {
            format!("! {}/{} {noun} issues", tally.issues, tally.total)
        };
        (text, theme::ACCENT)
    } else if tally.passed > 0 {
        (
            format!("{}/{} {plural} passed", tally.passed, tally.total),
            theme::ACCENT,
        )
    } else {
        (
            format!("{} recorded", counted(tally.total as u64, noun, plural)),
            Color32::from_rgb(142, 148, 154),
        )
    };
    let mut hover = if let Some(slip_num) = dispatch_filter {
        format!(
            "Receiving verification for dispatch #{slip_num}: {}",
            counted(tally.total as u64, "run", "runs")
        )
    } else {
        format!(
            "Receiving verification: {}",
            counted(tally.total as u64, "run", "runs")
        )
    };
    if tally.passed > 0 || tally.issues > 0 || tally.unresolved > 0 {
        let mut summary = Vec::new();
        if tally.passed > 0 {
            summary.push(format!("{} passed", tally.passed));
        }
        if tally.issues > 0 {
            summary.push(format!("{} with issues", tally.issues));
        }
        if tally.unresolved > 0 {
            summary.push(format!("{} unresolved", tally.unresolved));
        }
        hover.push_str(&format!(" ({})", summary.join(", ")));
    }
    if let Some(detail) = &tally.latest_detail {
        hover.push_str(&format!("\nLatest: {detail}"));
    }
    if include_click_hint {
        hover.push_str("\nClick to open Checks & reviews.");
    }
    Some((label, color, hover))
}

struct DeliveryHeaderSignals {
    operator_accepted: Option<bool>,
    checks_badge: (String, Color32, String),
    peer_badge: (String, Color32, String),
    human_badge: (String, Color32, String),
    brief_drift: Option<String>,
    retired_prior_passes: usize,
    retired_prior_details: Arc<Vec<String>>,
    updates_stamp: updates::UpdatesStamp,
}

impl App {
    fn ensure_active_check_tally(&mut self, delivery: &str) {
        let seqs = self.home_index.receiving_checks(delivery);
        let checks_len = seqs.len();
        let last_check_seq = seqs.last().copied();
        let events_len = self.events.len();
        let cache = &self.delivery_desk.check_tally_cache;
        if cache.tally.is_some()
            && cache.delivery == delivery
            && cache.checks_len == checks_len
            && cache.last_check_seq == last_check_seq
            && cache.events_len == events_len
        {
            return;
        }
        let tally = self.receiving_check_tally(delivery, None);
        let badge = format_receiving_check_summary_badge(&tally, None, true);
        self.delivery_desk.check_tally_cache = CheckTallyCache {
            delivery: delivery.to_owned(),
            checks_len,
            last_check_seq,
            events_len,
            tally: Some(tally),
            badge,
        };
    }

    fn cached_active_check_tally(
        &self,
        delivery: &str,
    ) -> std::borrow::Cow<'_, ReceivingCheckTally> {
        let seqs = self.home_index.receiving_checks(delivery);
        let cache = &self.delivery_desk.check_tally_cache;
        if cache.delivery == delivery
            && cache.checks_len == seqs.len()
            && cache.last_check_seq == seqs.last().copied()
            && cache.events_len == self.events.len()
        {
            if let Some(tally) = &cache.tally {
                return std::borrow::Cow::Borrowed(tally);
            }
        }
        std::borrow::Cow::Owned(self.receiving_check_tally(delivery, None))
    }

    fn cached_active_check_badge(&self, delivery: &str) -> Option<&(String, Color32, String)> {
        let seqs = self.home_index.receiving_checks(delivery);
        let cache = &self.delivery_desk.check_tally_cache;
        if cache.delivery == delivery
            && cache.checks_len == seqs.len()
            && cache.last_check_seq == seqs.last().copied()
            && cache.events_len == self.events.len()
        {
            return cache.badge.as_ref();
        }
        None
    }

    fn updates_stamp(&self) -> updates::UpdatesStamp {
        let deliveries = self.records("deliveries");
        let deliveries_count = deliveries.len();
        let deliveries_rev_sum: u64 = deliveries
            .iter()
            .map(|d| d["reference"]["revision"].as_u64().unwrap_or(0))
            .sum();
        let mut package_reviews_count = 0u64;
        let mut supported = 0u64;
        let mut concern = 0u64;
        let mut inconclusive = 0u64;
        if let Some(map) = self.snapshot.status["delivery_package_reviews"].as_object() {
            for v in map.values() {
                package_reviews_count += v["total"].as_u64().unwrap_or(0);
                supported += v["supported"].as_u64().unwrap_or(0);
                concern += v["concern"].as_u64().unwrap_or(0);
                inconclusive += v["inconclusive"].as_u64().unwrap_or(0);
            }
        }
        updates::UpdatesStamp {
            deliveries_count,
            deliveries_rev_sum,
            package_reviews_count,
            package_reviews_verdicts: (supported, concern, inconclusive),
        }
    }

    pub(super) fn receiving_check_tally(
        &self,
        delivery: &str,
        dispatch_filter: Option<u64>,
    ) -> ReceivingCheckTally {
        let seqs = self.home_index.receiving_checks(delivery);
        let mut tally = ReceivingCheckTally {
            total: 0,
            passed: 0,
            issues: 0,
            unresolved: 0,
            latest_detail: None,
            latest_status: None,
        };
        for &seq in seqs {
            let Ok(idx) = self
                .events
                .binary_search_by_key(&seq, |e| e["event"].as_i64().unwrap_or(0))
            else {
                if dispatch_filter.is_none() {
                    tally.total += 1;
                    tally.unresolved += 1;
                }
                continue;
            };
            let ev = &self.events[idx];
            let check = &ev["body"];
            if let Some(target_slip) = dispatch_filter {
                if check["dispatch"].as_u64() != Some(target_slip) {
                    continue;
                }
            }
            tally.total += 1;
            let (status_txt, ok) = receiving::classify_receiving_check(check);
            if ok {
                tally.passed += 1;
            } else {
                tally.issues += 1;
            }
            let checker = self.label(s(ev, "actor"));
            let program = s(check, "program");
            let mut parts = Vec::new();
            if !checker.is_empty() {
                parts.push(checker.to_owned());
            }
            if !program.is_empty() {
                parts.push(program.to_owned());
            }
            parts.push(status_txt.clone());
            tally.latest_detail = Some(parts.join(" · "));
            tally.latest_status = Some(status_txt);
        }
        tally
    }

    pub(super) fn receiving_check_summary_badge(
        &self,
        delivery: &str,
        dispatch_filter: Option<u64>,
        include_click_hint: bool,
    ) -> Option<(String, Color32, String)> {
        if dispatch_filter.is_none() {
            let seqs = self.home_index.receiving_checks(delivery);
            let cache = &self.delivery_desk.check_tally_cache;
            if cache.delivery == delivery
                && cache.checks_len == seqs.len()
                && cache.last_check_seq == seqs.last().copied()
                && cache.events_len == self.events.len()
            {
                if include_click_hint {
                    return cache.badge.clone();
                }
                if let Some(tally) = &cache.tally {
                    return format_receiving_check_summary_badge(tally, None, false);
                }
            }
        }
        let tally = self.receiving_check_tally(delivery, dispatch_filter);
        format_receiving_check_summary_badge(&tally, dispatch_filter, include_click_hint)
    }

    pub(super) fn check_summary_badge(
        &self,
        delivery: &str,
        dispatch_filter: Option<u64>,
    ) -> Option<(String, Color32, String)> {
        self.receiving_check_summary_badge(delivery, dispatch_filter, dispatch_filter.is_none())
    }

    pub(super) fn brief_drift_warning(&self, delivery: &str) -> Option<String> {
        let mandate = &self.snapshot.status["delivery_mandates"][delivery];
        let delivered_under = mandate["delivered_under"].as_str().unwrap_or("");
        let current_brief = mandate["current_brief"].as_str().unwrap_or("");
        if mandate["same_revision"] == false
            || (!delivered_under.is_empty()
                && !current_brief.is_empty()
                && delivered_under != current_brief)
        {
            return Some(format!(
                "Brief drifted: issued under {} · current {}",
                brief_terms::revision(delivered_under),
                brief_terms::revision(current_brief),
            ));
        }
        let review = &self.snapshot.status["delivery_reviews"][delivery];
        let reviewed_brief = review["reviewed_brief"].as_str().unwrap_or("");
        if !reviewed_brief.is_empty()
            && !current_brief.is_empty()
            && reviewed_brief != current_brief
        {
            return Some(format!(
                "Brief drifted: reviewed under {} · current {}",
                brief_terms::revision(reviewed_brief),
                brief_terms::revision(current_brief),
            ));
        }
        None
    }

    pub(super) fn peer_review_tally(
        &self,
        delivery: &str,
        body: &Value,
    ) -> (u64, u64, u64, u64) {
        let pr = &self.snapshot.status["delivery_package_reviews"][delivery];
        let mut total = pr["total"].as_u64().unwrap_or(0);
        let mut supported = pr["supported"].as_u64().unwrap_or(0);
        let mut concerns = pr["concern"].as_u64().unwrap_or(0);
        let mut inconclusive = pr["inconclusive"].as_u64().unwrap_or(0);

        let refs = cited_reviews(body);
        if !refs.is_empty() {
            let mut c_sup = 0u64;
            let mut c_con = 0u64;
            let mut c_inc = 0u64;
            for &r in &refs {
                if let Some(ev) = self.find_cited_review_event(r) {
                    match s(&ev["body"], "verdict") {
                        "supported" => c_sup += 1,
                        "concern" => c_con += 1,
                        "inconclusive" => c_inc += 1,
                        _ => {}
                    }
                }
            }
            supported = supported.max(c_sup);
            concerns = concerns.max(c_con);
            inconclusive = inconclusive.max(c_inc);
            total = total.max(refs.len() as u64);
        }
        (total, supported, concerns, inconclusive)
    }

    pub(super) fn delivery_checks_badge(
        &self,
        delivery: &str,
        muted: Color32,
    ) -> (String, Color32, String) {
        let tally = self.cached_active_check_tally(delivery);
        let check_badge = self.cached_active_check_badge(delivery);
        if tally.issues > 0 {
            let col = if tally.passed > 0 {
                theme::ACCENT
            } else {
                widgets::PEER_CONCERN_COLOR
            };
            let lbl = if tally.total > 1 {
                format!("! Check issue · {}/{}", tally.issues, tally.total)
            } else {
                "! Check issue".to_owned()
            };
            let hover = check_badge
                .map(|(_, _, h)| h.clone())
                .unwrap_or_else(|| {
                    "Automated/receiving check recorded an issue.\nClick to inspect Checks & reviews."
                        .to_owned()
                });
            (lbl, col, hover)
        } else if tally.all_passed() {
            let lbl = if tally.total > 1 {
                format!("✓ Checks passed · {}", tally.total)
            } else {
                "✓ Checks passed".to_owned()
            };
            let hover = check_badge
                .map(|(_, _, h)| h.clone())
                .unwrap_or_else(|| {
                    "All recorded receiving checks passed (separate from peer review and human acceptance)."
                        .to_owned()
                });
            (lbl, theme::GREEN, hover)
        } else if tally.total > 0 {
            (
                format!("Checks · {}", tally.total),
                TEAL,
                "Receiving checks recorded on this edition.\nClick to inspect Checks & reviews."
                    .to_owned(),
            )
        } else {
            (
                "No checks".to_owned(),
                muted,
                "No automated or receiving checks recorded for this edition yet.".to_owned(),
            )
        }
    }

    pub(super) fn peer_review_badge(
        &self,
        delivery: &str,
        body: &Value,
        muted: Color32,
    ) -> (String, Color32, String) {
        let (total, supported, concerns, inconclusive) = self.peer_review_tally(delivery, body);
        if concerns > 0 {
            let lbl = format!(
                "! Peer {}",
                counted(concerns, "concern", "concerns")
            );
            let mut hover = format!(
                "Peer review flagged {} on this edition",
                counted(concerns, "open concern", "open concerns")
            );
            if supported > 0 {
                hover.push_str(&format!(" ({supported} supported)"));
            }
            if inconclusive > 0 {
                hover.push_str(&format!(" ({inconclusive} inconclusive)"));
            }
            hover.push_str(".\nPeer concerns are never masked by passing checks.");
            (lbl, widgets::PEER_CONCERN_COLOR, hover)
        } else if supported > 0 {
            let lbl = if inconclusive > 0 {
                format!("Peer supported ({supported}) · ?{inconclusive}")
            } else {
                format!("Peer supported ({supported})")
            };
            let hover = format!(
                "{} recorded on this edition (distinct from human acceptance).",
                counted(supported, "supported peer review", "supported peer reviews")
            );
            (lbl, TEAL, hover)
        } else if inconclusive > 0 {
            (
                format!("? Peer inconclusive ({inconclusive})"),
                theme::ACCENT,
                format!(
                    "{} marked inconclusive on this edition.",
                    counted(inconclusive, "peer review", "peer reviews")
                ),
            )
        } else if total > 0 {
            (
                format!("Peer reviews ({total})"),
                TEAL,
                format!(
                    "{} recorded on this edition.",
                    counted(total, "peer review", "peer reviews")
                ),
            )
        } else {
            (
                "No peer review".to_owned(),
                muted,
                "No peer package review verdict recorded for this edition yet.".to_owned(),
            )
        }
    }

    pub(super) fn human_acceptance_badge(
        &self,
        delivery: &str,
        muted: Color32,
    ) -> (String, Color32, String) {
        let review = &self.snapshot.status["delivery_reviews"][delivery];
        let drift = self.brief_drift_warning(delivery);
        if let Some(accepted) = review["accepted"].as_bool() {
            let decisions = review["decision_count"].as_u64().unwrap_or(1);
            let reviewer = s(review, "reviewer");
            let brief_rev = review["reviewed_brief"].as_str().map(brief_terms::revision);
            let reference = s(review, "reference");
            let (label, color, verdict_word) = if accepted {
                ("✓ Accepted".to_owned(), theme::GREEN, "Accepted")
            } else {
                (
                    "! Changes requested".to_owned(),
                    widgets::PEER_CONCERN_COLOR,
                    "Changes requested",
                )
            };
            let mut hover = if decisions > 1 {
                format!("Human acceptance: {verdict_word} (latest of {decisions} decisions)")
            } else {
                format!("Human acceptance: {verdict_word}")
            };
            if !reviewer.is_empty() {
                hover.push_str(&format!("\nReviewer: {reviewer}"));
            }
            if let Some(rev) = brief_rev {
                hover.push_str(&format!("\nReviewed against brief {rev}"));
            }
            if let Some(d) = drift {
                hover.push_str(&format!("\n⚠ {d}"));
            }
            if !reference.is_empty() {
                hover.push_str(&format!("\n{reference}"));
            }
            hover.push_str("\nClick to open Operator review.");
            return (label, color, hover);
        }
        let decisions = review["decision_count"].as_u64().unwrap_or(0);
        if decisions > 0 {
            let label = format!("Pending human acceptance · {decisions}");
            let hover = format!(
                "{} recorded without final acceptance.\nClick to open Operator review.",
                counted(decisions, "review decision", "review decisions")
            );
            return (label, PURPLE, hover);
        }
        (
            "Pending human acceptance".to_owned(),
            muted,
            "No human operator acceptance verdict recorded for this edition yet.\nClick to open Operator review."
                .to_owned(),
        )
    }

    fn compute_retired_prior_peer_passes(&self, p: &Package) -> (usize, Vec<String>) {
        fn parse_handle<'a>(handle: &'a str, prefix: &str) -> Option<(&'a str, i64)> {
            let rest = handle.strip_prefix(prefix)?;
            let (id, rev_s) = rest.rsplit_once('@')?;
            let rev = rev_s.parse::<i64>().ok()?;
            Some((id, rev))
        }
        let cur_delivery = parse_handle(&p.reference, "delivery:");
        let mut cur_file_revs: std::collections::HashMap<&str, i64> =
            std::collections::HashMap::new();
        for f in &p.files {
            if let Some((aid, arev)) = parse_handle(&f.reference, "asset:") {
                cur_file_revs.insert(aid, arev);
            }
        }
        let cur_cited: std::collections::HashSet<&str> =
            cited_reviews(&p.body).into_iter().collect();

        let mut seen_refs: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut details: Vec<String> = Vec::new();
        let mut retired_count = 0usize;

        // 1. Prior delivery editions in the same delivery family with retired `supported` peer verdicts.
        if let Some((deliv_id, cur_rev)) = cur_delivery {
            if cur_rev > 1 {
                if let Some(map) = self.snapshot.status["delivery_package_reviews"].as_object() {
                    let prefix = format!("delivery:{deliv_id}@");
                    for (k, v) in map {
                        if let Some(rev_s) = k.strip_prefix(&prefix) {
                            if let Ok(old_rev) = rev_s.parse::<i64>() {
                                if old_rev < cur_rev {
                                    let sup = v["supported"].as_u64().unwrap_or(0) as usize;
                                    if sup > 0 {
                                        retired_count += sup;
                                        details.push(format!(
                                            "Edition v{old_rev}: {} prior peer pass{} retired",
                                            sup,
                                            if sup == 1 { "" } else { "es" }
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2. Prior `package_review` events with `verdict == "supported"` targeting an older
        //    revision of a file now edited in this edition.
        for ev in &self.events {
            if ev["kind"] != "package_review" {
                continue;
            }
            let body = &ev["body"];
            if s(body, "verdict") != "supported" {
                continue;
            }
            let r = s(body, "reference");
            if r.is_empty() || cur_cited.contains(r) {
                continue;
            }
            if body["subject"]["delivery"].as_str() == Some(p.reference.as_str()) {
                continue;
            }
            let mut matched_older_file: Option<(String, i64, i64)> = None;
            let arts = body["subject"]["artifacts"]
                .as_array()
                .or_else(|| body["artifacts"].as_array());
            for a in arts.into_iter().flatten().filter_map(Value::as_str) {
                if let Some((aid, old_arev)) = parse_handle(a, "asset:") {
                    if let Some(&cur_arev) = cur_file_revs.get(aid) {
                        if old_arev < cur_arev {
                            matched_older_file = Some((aid.to_owned(), old_arev, cur_arev));
                            break;
                        }
                    }
                }
            }
            if let Some((aid, old_arev, cur_arev)) = matched_older_file {
                if seen_refs.insert(r.to_owned()) {
                    // Avoid double-counting if already counted via prior delivery edition summary.
                    let already_counted_via_prior_edition =
                        body["subject"]["delivery"].as_str().is_some_and(|d| {
                            cur_delivery.is_some_and(|(did, crev)| {
                                parse_handle(d, "delivery:")
                                    .is_some_and(|(odid, orev)| odid == did && orev < crev)
                            })
                        });
                    if !already_counted_via_prior_edition {
                        retired_count += 1;
                    }
                    let actor = s(ev, "actor");
                    let who = actor
                        .strip_prefix("operator:")
                        .unwrap_or_else(|| self.label(actor));
                    let path_hint = self
                        .asset_path_by_ref(&format!("asset:{aid}@{cur_arev}"))
                        .unwrap_or(&aid);
                    details.push(format!(
                        "{who} supported {path_hint} at v{old_arev} (edited to v{cur_arev})"
                    ));
                }
            }
        }

        (retired_count, details)
    }

    fn ensure_retired_prior_peer_passes(&mut self, p: &Package) {
        let events_len = self.events.len();
        let last_seq = self.events.last().and_then(|e| e["event"].as_i64());
        let snapshot_generation = self.snapshot_generation;
        let assets_len = self.snapshot.assets.len();
        if self.delivery_desk.retired_peer_passes.is_fresh(
            &p.reference,
            events_len,
            last_seq,
            snapshot_generation,
            assets_len,
        ) {
            return;
        }
        let (count, details) = self.compute_retired_prior_peer_passes(p);
        self.delivery_desk.retired_peer_passes = RetiredPeerPassesCache {
            populated: true,
            delivery: p.reference.clone(),
            events_len,
            last_seq,
            snapshot_generation,
            assets_len,
            count,
            details: Arc::new(details),
        };
    }

    fn retired_prior_peer_passes(&mut self, p: &Package) -> (usize, Arc<Vec<String>>) {
        self.ensure_retired_prior_peer_passes(p);
        let cache = &self.delivery_desk.retired_peer_passes;
        (cache.count, Arc::clone(&cache.details))
    }

    fn ensure_asset_index(&mut self) {
        let generation = self.home_index.generation;
        let cursor = self.cursor;
        let assets_len = self.snapshot.assets.len();
        let cache = &mut self.delivery_desk.asset_index;
        if cache.is_fresh(generation, cursor, assets_len) {
            return;
        }
        cache.populated = true;
        cache.generation = generation;
        cache.cursor = cursor;
        cache.assets_len = assets_len;
        cache.index_by_ref.clear();
        cache.index_by_ref.reserve(assets_len);
        for (idx, asset) in self.snapshot.assets.iter().enumerate() {
            let reference = s(asset, "reference");
            if !reference.is_empty() {
                cache.index_by_ref.insert(reference.to_owned(), idx);
            }
        }
    }

    fn asset_path_by_ref<'a>(&'a self, reference: &str) -> Option<&'a str> {
        let cache = &self.delivery_desk.asset_index;
        if cache.is_fresh(
            self.home_index.generation,
            self.cursor,
            self.snapshot.assets.len(),
        ) {
            cache
                .index_by_ref
                .get(reference)
                .and_then(|&idx| self.snapshot.assets.get(idx))
                .and_then(|a| a["body"]["path"].as_str())
        } else {
            self.snapshot
                .assets
                .iter()
                .find(|a| a["reference"] == reference)
                .and_then(|a| a["body"]["path"].as_str())
        }
    }

    pub(super) fn issued_selection(&self, edition: String, file: &str) -> (String, String) {
        let path = self.asset_path_by_ref(file).unwrap_or_default();
        (edition, path.into())
    }

    pub(super) fn open_package_file(&mut self, ctx: &egui::Context, edition: &str, file: &str) {
        if !file.starts_with("asset:") {
            self.error = Some(format!("Not a registered file revision of {edition}: {file}"));
            return;
        }
        let selection = self.issued_selection(edition.into(), file);
        self.open_named_resource(ctx, file.into(), Some(selection));
    }

    pub(super) fn delivery_return_link(&mut self, ui: &mut Ui) {
        let Some(target) = self.delivery_desk.return_for(&self.selected_reference) else {
            return;
        };
        ui.horizontal_wrapped(|ui| {
            let from_lookup = self.delivery_desk.lookup_return.is_some();
            if from_lookup && ui.link("← Back to member lookup")
                .on_hover_text("Check both issued ZIPs again and return to the same lookup").clicked() {
                if let Some(saved) = self.delivery_desk.lookup_return.take() {
                    saved.reopen(self, ui.ctx());
                }
            }
            let label = if from_lookup { "This member’s delivery ↗" } else { "← Back to delivery" };
            if ui.link(label).on_hover_text(&target.package).clicked() {
                self.delivery_desk.lookup_return = None;
                self.return_to_issued_file(&target);
            }
        });
    }

    pub(super) fn return_to_issued_file(&mut self, target: &ReturnTo) {
        self.open_home_delivery(&target.package, &target.work);
        self.refresh_delivery_model();
        let desk = &mut self.delivery_desk;
        if let Some(index) = desk
            .model
            .as_ref()
            .and_then(|p| p.files.iter().position(|f| f.reference == target.file))
        {
            desk.focus_preview |= desk.selected != index;
            desk.selected = index;
        }
    }

    fn refresh_delivery_model(&mut self) {
        let delivery_rev = self
            .selected_home_package()
            .and_then(|d| d["reference"]["revision"].as_i64());
        let stamp = DeliveryModelStamp {
            delivery_ref: self.layout.delivery.clone(),
            delivery_rev,
            deliveries_count: self.records("deliveries").len(),
            assets_len: self.snapshot.assets.len(),
            receiving_checks_len: self.home_index.receiving_checks(&self.layout.delivery).len(),
            human_requests_len: self.records("human_requests").len(),
            active_requests_len: self.home_index.requests.len(),
            work_count: self.records("work").len(),
            issued_seq: self.home_index.delivery_issue(&self.layout.delivery),
        };
        if self.delivery_desk.package != self.layout.delivery
            || self.delivery_desk.model_stamp.as_ref() != Some(&stamp)
        {
            let model = self
                .selected_home_package()
                .map(|p| Arc::new(Package::load(self, p)));
            let desk = &mut self.delivery_desk;
            if desk.package != self.layout.delivery || desk.model.is_none() {
                desk.selected = model.as_ref().map_or(0, |p| p.default_file());
                desk.detail_tab = DetailTab::ChecksAndReviews;
                desk.drawer_pane = DrawerPane::Files;
                desk.file_page = 0;
                desk.request_page = 0;
                desk.brief_page = 0;
                desk.check_page = 0;
                desk.updates = updates::Updates::default();
                desk.slip = 0;
                desk.slip_page = 0;
                desk.origins = None;
                desk.compare = None;
                desk.cam = None;
                desk.explorer_search.clear();
                desk.explorer_category = None;
                desk.explorer_folders.directory.clear();
                if let Some(pkg) = model.as_deref() {
                    auto_descend_single_folder(&mut desk.explorer_folders.directory, &pkg.files);
                }
                desk.file_search.clear();
                desk.file_folders.directory.clear();
                desk.focus_preview = false;
                desk.document_trail.clear();
                desk.inline.clear();
            }
            if let Some(wanted) = desk.pending_file.take() {
                if let Some(idx) = model.as_ref().and_then(|p| p.by_reference.get(&wanted).copied()) {
                    desk.selected = idx;
                    desk.focus_preview = true;
                }
            }
            desk.package.clone_from(&self.layout.delivery);
            desk.model_stamp = Some(stamp);
            desk.model = model;
        } else if let Some(wanted) = self.delivery_desk.pending_file.take() {
            if let Some(idx) = self
                .delivery_desk
                .model
                .as_ref()
                .and_then(|p| p.by_reference.get(&wanted).copied())
            {
                self.delivery_desk.selected = idx;
                self.delivery_desk.focus_preview = true;
            }
        }
    }

    fn delivery_breadcrumb(&mut self, ui: &mut Ui, package: Option<&Package>, compact: bool) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .link("Issued editions")
                .on_hover_text("Browse issued editions for this activity")
                .clicked()
            {
                self.browse_editions();
            }
            if let Some(p) = package {
                let work = s(&p.body, "work");
                let title = self.work_name(work);
                ui.weak("/");
                let label = if compact {
                    "Activity".to_owned()
                } else {
                    widgets::short_text(
                        &title,
                        (ui.available_width() / 9.0_f32).clamp(14.0_f32, 72.0_f32) as usize,
                    )
                };
                if ui
                    .link(label)
                    .on_hover_text(format!("{title}\n{work}"))
                    .clicked()
                {
                    self.open_home_activity(work);
                }
            }
        });
    }

    fn workbench_command_bar(
        &mut self,
        ui: &mut Ui,
        p: &Package,
        header: &DeliveryHeaderSignals,
    ) {
        let colors = theme::palette(ui);
        let b = &p.body;
        let title = s(b, "title");
        let owner = s(b, "owner");
        let owner_label = self.label(owner).to_owned();
        let work = s(b, "work");
        let act_title = (!work.is_empty()).then(|| self.work_name(work));
        let single = match p.files.as_slice() {
            [file] => Some(file),
            _ => None,
        };
        let has_md = p.files.iter().any(|f| f.format.markdown());
        let has_zip = p.files.iter().any(|f| f.format.archive());

        let operator_accepted = header.operator_accepted;
        let (checks_label, checks_col, checks_hover) = &header.checks_badge;
        let (peer_label, peer_col, peer_hover) = &header.peer_badge;
        let (human_label, human_col, human_hover) = &header.human_badge;
        let brief_drift = header.brief_drift.as_deref();
        let retired_prior_passes = header.retired_prior_passes;
        let retired_prior_details = &header.retired_prior_details;
        let (scope_label, scope_tint) = scope(b);
        let open_n = strings(&p.body["remaining"]).count();

        enum CmdAction {
            BrowseEditions,
            OpenActivity(String),
            SwitchEdition(String),
            OpenChecks,
            OpenUseAndLimits,
            AcceptReview,
            ReturnFeedback,
            OpenFindings,
            SaveHandoff,
            SaveSingle(String, String, String),
            SaveFilesZip,
            NewBrief,
            Origins,
            CompareZips,
            SelectFile(usize),
        }
        let mut left_action: Option<CmdAction> = None;
        let mut right_action: Option<CmdAction> = None;

        let single_row_bar = ui.available_width() >= 1240.0_f32
            && brief_drift.is_none()
            && retired_prior_passes == 0;
        let picker_title = {
            let frac = if single_row_bar { 0.22_f32 } else { 0.28_f32 };
            let max_chars = ((ui.available_width() * frac / 7.2_f32) as usize).clamp(14, 38);
            let short = widgets::short_text(if title.is_empty() { &p.reference } else { title }, max_chars);
            if let Some(rev) = revision(&p.reference) {
                format!("{short} · Rev {rev} ▾")
            } else {
                format!("{short} ▾")
            }
        };
        let mut picker_hover = format!("{title}\nIssued by {owner_label}\n{}", p.reference);
        if let Some(act) = &act_title {
            picker_hover.push_str(&format!("\nActivity: {act}"));
        }

        egui::Frame::new()
            .fill(colors.header)
            .stroke(Stroke::new(1.0_f32, colors.border))
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().interact_size.y = 22.0_f32;
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                egui::Sides::new().height(24.0_f32).shrink_left().show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        let picker = ui.menu_button(
                            design::semibold(&picker_title, 12.5_f32).color(colors.text),
                            |ui| {
                                ui.set_min_width(240.0_f32);
                                let activity_editions: Vec<(String, String, Option<String>)> = self
                                    .home_index
                                    .activity(work)
                                    .map(|act| {
                                        act.deliveries
                                            .iter()
                                            .filter_map(|&idx| {
                                                let d = self.records("deliveries").get(idx)?;
                                                let handle = inbox::handle(d);
                                                let d_title = s(&d["body"], "title").to_owned();
                                                let rev = revision(&handle).map(str::to_owned);
                                                Some((handle, d_title, rev))
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                if !activity_editions.is_empty() {
                                    ui.small("Editions in this activity");
                                    egui::ScrollArea::vertical()
                                        .id_salt(("delivery-cmd-picker", &p.reference))
                                        .max_height(240.0_f32)
                                        .show(ui, |ui| {
                                            for (handle, d_title, rev) in &activity_editions {
                                                let current = handle == &p.reference;
                                                let lbl = match rev {
                                                    Some(r) => format!("Rev {r} · {d_title}"),
                                                    None => d_title.clone(),
                                                };
                                                if ui
                                                    .add(
                                                        egui::Button::selectable(current, lbl)
                                                            .wrap(),
                                                    )
                                                    .on_hover_text(handle)
                                                    .clicked()
                                                {
                                                    if !current {
                                                        left_action = Some(
                                                            CmdAction::SwitchEdition(handle.clone()),
                                                        );
                                                    }
                                                    ui.close();
                                                }
                                            }
                                        });
                                    ui.separator();
                                }
                                if ui
                                    .button("Browse issued editions…")
                                    .on_hover_text("Browse all issued editions for this activity")
                                    .clicked()
                                {
                                    left_action = Some(CmdAction::BrowseEditions);
                                    ui.close();
                                }
                                if let Some(act) = &act_title {
                                    if ui
                                        .button(format!(
                                            "Open activity: {} ↗",
                                            widgets::short_text(act, 36)
                                        ))
                                        .on_hover_text(format!("{act}\n{work}"))
                                        .clicked()
                                    {
                                        left_action = Some(CmdAction::OpenActivity(work.to_owned()));
                                        ui.close();
                                    }
                                }
                            },
                        );
                        picker.response.on_hover_text(&picker_hover);

                        if status_pill_button(
                            ui,
                            scope_label,
                            scope_tint,
                            false,
                            "Issuer-declared scope at release (distinct from peer review and human acceptance)",
                        ) {
                            left_action = Some(CmdAction::OpenUseAndLimits);
                        }
                        if single_row_bar {
                            design::divider_v(ui, 16.0_f32);
                            if status_pill_button(
                                ui,
                                checks_label,
                                *checks_col,
                                false,
                                checks_hover,
                            ) {
                                left_action = Some(CmdAction::OpenChecks);
                            }
                            if status_pill_button(ui, peer_label, *peer_col, false, peer_hover) {
                                left_action = Some(CmdAction::OpenChecks);
                            }
                            if status_pill_button(ui, human_label, *human_col, false, human_hover) {
                                left_action = Some(CmdAction::OpenChecks);
                            }
                        }
                        if !self.delivery_desk.folio_drawer_open && open_n > 0 {
                            let open_lbl = format!("! {open_n} open");
                            let open_hover = format!(
                                "{} recorded by the issuer at release.\nClick to inspect Use & limits.",
                                counted(open_n as u64, "open item", "open items"),
                            );
                            if status_pill_button(ui, &open_lbl, theme::ACCENT, false, &open_hover)
                            {
                                left_action = Some(CmdAction::OpenUseAndLimits);
                            }
                        }
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        // Right side of egui::Sides is RTL: add rightmost item first.
                        ui.menu_button(
                            RichText::new("Package ▾")
                                .size(11.5_f32)
                                .color(colors.text),
                            |ui| {
                                ui.set_min_width(196.0_f32);
                                if let Some(file) = single {
                                    let save_lbl = if file.format.archive() {
                                        "Save original ZIP…"
                                    } else {
                                        "Save original file…"
                                    };
                                    if ui
                                        .add_enabled(
                                            file.digest.is_some(),
                                            egui::Button::new(save_lbl),
                                        )
                                        .on_hover_text(format!("Save {} exactly as issued.", file.path))
                                        .on_disabled_hover_text(
                                            "This edition’s byte reference is unavailable.",
                                        )
                                        .clicked()
                                    {
                                        if let Some(digest) = &file.digest {
                                            right_action = Some(CmdAction::SaveSingle(
                                                file.reference.clone(),
                                                file.path.clone(),
                                                digest.clone(),
                                            ));
                                        }
                                        ui.close();
                                    }
                                }
                                if ui
                                    .button("Save handoff…")
                                    .on_hover_text(
                                        "Save the printable delivery sheet and its files together.",
                                    )
                                    .clicked()
                                {
                                    right_action = Some(CmdAction::SaveHandoff);
                                    ui.close();
                                }
                                if p.files.len() > 1
                                    && ui
                                        .button("Save files ZIP…")
                                        .on_hover_text("Collect all the issued files into a ZIP.")
                                        .clicked()
                                {
                                    right_action = Some(CmdAction::SaveFilesZip);
                                    ui.close();
                                }
                                ui.separator();
                                if ui
                                    .button("Decisions & findings…")
                                    .on_hover_text("Inspect package findings and review decisions")
                                    .clicked()
                                {
                                    right_action = Some(CmdAction::OpenFindings);
                                    ui.close();
                                }
                                if ui
                                    .button("New brief from edition…")
                                    .on_hover_text(
                                        "Start a separate activity with this exact edition as its source.",
                                    )
                                    .clicked()
                                {
                                    right_action = Some(CmdAction::NewBrief);
                                    ui.close();
                                }
                                if !p.files.is_empty()
                                    && ui
                                        .button("File origins…")
                                        .on_hover_text(
                                            "See where files came from and which earlier deliveries share them",
                                        )
                                        .clicked()
                                {
                                    right_action = Some(CmdAction::Origins);
                                    ui.close();
                                }
                                if has_zip
                                    && ui
                                        .button("Compare ZIPs…")
                                        .on_hover_text(
                                            "Compare the file bytes inside two ZIPs from issued editions",
                                        )
                                        .clicked()
                                {
                                    right_action = Some(CmdAction::CompareZips);
                                    ui.close();
                                }
                                if has_md {
                                    ui.separator();
                                    ui.small("Markdown documents");
                                    for (i, f) in p
                                        .files
                                        .iter()
                                        .enumerate()
                                        .filter(|(_, f)| f.format.markdown())
                                    {
                                        if ui
                                            .add(egui::Button::selectable(false, &f.path).wrap())
                                            .on_hover_text(&f.reference)
                                            .clicked()
                                        {
                                            right_action = Some(CmdAction::SelectFile(i));
                                            ui.close();
                                        }
                                    }
                                }
                            },
                        );

                        let feedback_lbl = if operator_accepted == Some(true) {
                            "↩ Feedback"
                        } else {
                            "↩ Request revision"
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(feedback_lbl)
                                        .size(11.5_f32)
                                        .color(colors.text),
                                )
                                .fill(colors.panel)
                                .stroke(Stroke::new(0.9_f32, colors.border))
                                .corner_radius(egui::CornerRadius::same(5))
                                .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                .small(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!(
                                "Send feedback or return notes to {owner_label} about this delivery revision."
                            ))
                            .clicked()
                        {
                            right_action = Some(CmdAction::ReturnFeedback);
                        }

                        if operator_accepted == Some(true) {
                            // Already accepted: crisp outlined neutral button so it never washes out in Light mode
                            if ui
                                .add(
                                    egui::Button::new(
                                        design::semibold("Review", 11.5_f32).color(colors.text),
                                    )
                                    .fill(colors.panel)
                                    .stroke(Stroke::new(1.0_f32, colors.border))
                                    .corner_radius(egui::CornerRadius::same(5))
                                    .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                    .small(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(
                                    "Update or revisit your recorded acceptance verdict for this edition.",
                                )
                                .clicked()
                            {
                                right_action = Some(CmdAction::AcceptReview);
                            }
                        } else {
                            let (fill, hover, active, ink) = if colors.dark {
                                (
                                    Color32::from_rgb(232, 180, 104),
                                    Color32::from_rgb(242, 194, 122),
                                    Color32::from_rgb(214, 162, 86),
                                    Color32::from_rgb(22, 18, 14),
                                )
                            } else {
                                (
                                    Color32::from_rgb(158, 66, 36),
                                    Color32::from_rgb(142, 56, 28),
                                    Color32::from_rgb(124, 46, 22),
                                    Color32::from_rgb(252, 250, 245),
                                )
                            };
                            let clicked = ui
                                .scope(|ui| {
                                    let w = &mut ui.visuals_mut().widgets;
                                    w.inactive.weak_bg_fill = fill;
                                    w.inactive.bg_fill = fill;
                                    w.inactive.bg_stroke = Stroke::new(1.0_f32, fill);
                                    w.inactive.fg_stroke = Stroke::new(1.0_f32, ink);
                                    w.hovered.weak_bg_fill = hover;
                                    w.hovered.bg_fill = hover;
                                    w.hovered.bg_stroke = Stroke::new(1.0_f32, colors.text);
                                    w.hovered.fg_stroke = Stroke::new(1.0_f32, ink);
                                    w.active.weak_bg_fill = active;
                                    w.active.bg_fill = active;
                                    w.active.bg_stroke = Stroke::new(1.5_f32, colors.text);
                                    w.active.fg_stroke = Stroke::new(1.0_f32, ink);
                                    ui.add(
                                        egui::Button::new(
                                            design::semibold("Accept", 11.5_f32).color(ink),
                                        )
                                        .corner_radius(egui::CornerRadius::same(5))
                                        .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .small(),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(
                                        "Record operator acceptance or request changes for this edition.",
                                    )
                                    .clicked()
                                })
                                .inner;
                            if clicked {
                                right_action = Some(CmdAction::AcceptReview);
                            }
                        }
                    },
                );
                if !single_row_bar {
                    ui.add_space(4.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                        if status_pill_button(
                            ui,
                            checks_label,
                            *checks_col,
                            false,
                            checks_hover,
                        ) {
                            left_action = Some(CmdAction::OpenChecks);
                        }
                        if status_pill_button(ui, peer_label, *peer_col, false, peer_hover) {
                            left_action = Some(CmdAction::OpenChecks);
                        }
                        if status_pill_button(ui, human_label, *human_col, false, human_hover) {
                            left_action = Some(CmdAction::OpenChecks);
                        }
                        if let Some(drift_msg) = brief_drift {
                            status_pill(
                                ui,
                                &format!("! {drift_msg}"),
                                theme::ACCENT,
                                "The activity brief was amended after this edition was issued or reviewed",
                            );
                        }
                        if retired_prior_passes > 0 {
                            let tip = if retired_prior_details.is_empty() {
                                "Peer passes from earlier editions or file revisions were retired after files changed."
                                    .to_owned()
                            } else {
                                retired_prior_details.join("\n")
                            };
                            if status_pill_button(
                                ui,
                                &format!(
                                    "! {} prior peer {} retired",
                                    retired_prior_passes,
                                    if retired_prior_passes == 1 {
                                        "pass"
                                    } else {
                                        "passes"
                                    }
                                ),
                                theme::ACCENT,
                                false,
                                &tip,
                            ) {
                                left_action = Some(CmdAction::OpenChecks);
                            }
                        }
                    });
                }
            });

        let cmd_action = left_action.or(right_action);

        if let Some(act) = cmd_action {
            match act {
                CmdAction::BrowseEditions => self.browse_editions(),
                CmdAction::OpenActivity(w) => self.open_home_activity(&w),
                CmdAction::SwitchEdition(handle) => self.open_home_delivery(&handle, work),
                CmdAction::OpenChecks => {
                    self.delivery_desk.folio_drawer_open = true;
                    self.delivery_desk.drawer_pane = DrawerPane::ChecksAndReviews;
                    self.delivery_desk.detail_tab = DetailTab::ChecksAndReviews;
                }
                CmdAction::OpenUseAndLimits => {
                    self.delivery_desk.folio_drawer_open = true;
                    self.delivery_desk.drawer_pane = DrawerPane::UseAndLimits;
                    self.delivery_desk.detail_tab = DetailTab::UseAndLimits;
                }
                CmdAction::AcceptReview => {
                    if let Some(form) = edition_review::Form::open(self, &p.reference, title) {
                        self.error = None;
                        self.dialog = Some(Dialog::Review(form));
                    } else {
                        self.error = Some(
                            "The issuing or current brief is unavailable for this edition.".into(),
                        );
                    }
                }
                CmdAction::ReturnFeedback => {
                    self.open_delivery_feedback(&p.reference, work, owner, title);
                }
                CmdAction::OpenFindings => {
                    self.package_reviews
                        .open(ui.ctx(), &self.root, &self.work, Some(&p.reference));
                }
                CmdAction::SaveHandoff => {
                    self.save_delivery_handoff(&p.reference, title, p.files.len());
                }
                CmdAction::SaveSingle(reference, path, digest) => {
                    self.save_package_member(&p.reference, &reference, &path, &digest, None);
                }
                CmdAction::SaveFilesZip => self.export_package(&p.reference, title),
                CmdAction::NewBrief => {
                    self.dialog = Some(Dialog::from_edition(&p.reference, title, owner));
                }
                CmdAction::Origins => {
                    self.delivery_desk.origins = Some(origins::Window::default());
                }
                CmdAction::CompareZips => {
                    self.delivery_desk.compare = Some(compare::Window::new(self, p));
                }
                CmdAction::SelectFile(i) => {
                    self.delivery_desk.selected = i;
                    self.delivery_desk.focus_preview = true;
                    self.delivery_desk.document_trail.clear();
                }
            }
        }
    }

    fn folio_status_strip(
        &self,
        ui: &mut Ui,
        p: &Package,
        compact_pane: bool,
        jump: &mut Option<Jump>,
    ) {
        let b = &p.body;
        let colors = theme::palette(ui);
        let (scope_label, scope_tint) = scope(b);
        let check_tally = self.cached_active_check_tally(&p.reference);
        let check_badge = self.cached_active_check_badge(&p.reference);
        let (peer_label, peer_col, peer_hover) =
            self.peer_review_badge(&p.reference, &p.body, colors.muted);
        let (human_label, human_col, human_hover) =
            self.human_acceptance_badge(&p.reference, colors.muted);
        let cited = cited_reviews(&p.body);
        let cited_concerns = cited
            .iter()
            .filter(|r| {
                self.find_cited_review_event(r)
                    .is_some_and(|e| s(&e["body"], "verdict") == "concern")
            })
            .count();
        let updates_summary = self
            .delivery_desk
            .updates
            .summary(&p.reference, self.updates_stamp());
        let open_items: Vec<&str> = strings(&p.body["remaining"]).collect();

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
            if !compact_pane && ui.available_width() >= 760.0_f32 {
                eyebrow(ui, "Delivery record");
            }
            status_pill(
                ui,
                scope_label,
                scope_tint,
                "Issuer-declared completeness scope for this edition",
            );

            if !open_items.is_empty() {
                let label = format!("! {} open", open_items.len());
                let mut hover = "Open items recorded by the issuer at release:".to_owned();
                for item in open_items.iter().take(4) {
                    hover.push_str("\n• ");
                    hover.push_str(item);
                }
                if open_items.len() > 4 {
                    hover.push_str(&format!("\n… +{} more", open_items.len() - 4));
                }
                if status_pill_button(ui, &label, theme::ACCENT, false, &hover) {
                    *jump = Some(Jump::UseAndLimits);
                }
            }

            // 1. Receiving / automated checks — always distinct, never masked by Human Acceptance.
            if check_tally.issues > 0 {
                let issue_col = if check_tally.passed > 0 {
                    theme::ACCENT
                } else {
                    widgets::PEER_CONCERN_COLOR
                };
                let stamp_lbl = if check_tally.total > 1 {
                    format!("! CHECK ISSUE · {}/{}", check_tally.issues, check_tally.total)
                } else {
                    "! CHECK ISSUE".to_owned()
                };
                let hover = check_badge
                    .map(|(_, _, h)| h.as_str())
                    .unwrap_or("Receiving check recorded an issue");
                widgets::verification_seal_stamp(ui, &stamp_lbl, issue_col, true, hover);
            } else if check_tally.all_passed() {
                let mut hover = check_badge
                    .map(|(_, _, h)| h.clone())
                    .unwrap_or_else(|| "All recorded receiving checks passed".to_owned());
                if s(b, "scope") == "partial" || !open_items.is_empty() {
                    hover.push_str(
                        "\nNote: issuer declared this edition partial or with open items — see Use & limits.",
                    );
                }
                let seal_label = if check_tally.total > 1 {
                    format!("CHECKS PASSED · {}", check_tally.total)
                } else {
                    "CHECKS PASSED".to_owned()
                };
                widgets::verification_seal_stamp(ui, &seal_label, theme::GREEN, false, &hover);
            } else if let Some((label, col, hover)) = check_badge {
                if status_pill_button(ui, label, *col, false, hover) {
                    *jump = Some(Jump::Updates);
                }
            } else if status_pill_button(
                ui,
                "No checks recorded",
                colors.muted,
                false,
                "No receiving checks recorded for this edition yet.\nClick to inspect Checks & reviews.",
            ) {
                *jump = Some(Jump::Updates);
            }

            // 2. Peer review — always shown (including "No peer review"), never masked.
            if updates_summary.concerns > 0 && !peer_label.starts_with('!') {
                let label = format!(
                    "! {}",
                    counted(
                        updates_summary.concerns as u64,
                        "later concern",
                        "later concerns"
                    )
                );
                if status_pill_button(
                    ui,
                    &label,
                    widgets::PEER_CONCERN_COLOR,
                    false,
                    "Published review findings after issue flagging a concern.\nClick to inspect.",
                ) {
                    *jump = Some(Jump::Updates);
                }
            } else if peer_label == "No peer review" && updates_summary.supported > 0 {
                let label = format!("Peer supported ({})", updates_summary.supported);
                if status_pill_button(
                    ui,
                    &label,
                    TEAL,
                    false,
                    "Supported review findings after issue.\nClick to inspect.",
                ) {
                    *jump = Some(Jump::Updates);
                }
            } else if status_pill_button(
                ui,
                &peer_label,
                peer_col,
                false,
                &format!("{peer_hover}\nClick to inspect Checks & reviews."),
            ) {
                *jump = Some(Jump::Updates);
            }

            // 3. Human acceptance — always shown independently of Checks and Peer Review.
            if status_pill_button(ui, &human_label, human_col, false, &human_hover) {
                *jump = Some(Jump::Updates);
            }

            if let Some(drift_msg) = self.brief_drift_warning(&p.reference) {
                status_pill(
                    ui,
                    &format!("! {drift_msg}"),
                    theme::ACCENT,
                    "The activity brief was amended after this edition was issued or reviewed",
                );
            }

            if updates_summary.total > 0
                && updates_summary.concerns == 0
                && updates_summary.supported == 0
            {
                let label = format!("After issue · {}", updates_summary.total);
                if status_pill_button(
                    ui,
                    &label,
                    PURPLE,
                    false,
                    "Inspect published findings and later editions citing this issue",
                ) {
                    *jump = Some(Jump::Updates);
                }
            }

            if !cited.is_empty() {
                let (label, tint) = if cited_concerns > 0 {
                    (
                        format!("! {} cited", counted(cited.len() as u64, "review", "reviews")),
                        widgets::PEER_CONCERN_COLOR,
                    )
                } else {
                    (
                        format!("{} cited", counted(cited.len() as u64, "review", "reviews")),
                        TEAL,
                    )
                };
                if status_pill_button(
                    ui,
                    &label,
                    tint,
                    false,
                    "Independent pre-issue reviews cited by the issuer at delivery time.\nClick to inspect.",
                ) {
                    *jump = Some(Jump::Updates);
                }
            }
        });
    }

    fn folio_header(&mut self, ui: &mut Ui, p: &Package) -> Option<Jump> {
        let b = &p.body;
        let mut jump = None;
        let mut open_issuer = None;
        let mut toggle_category = None;
        let colors = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let compact = ui.available_width() < 760.0_f32;
        let owner = s(b, "owner");
        let work = s(b, "work");
        let owner_label = self.label(owner).to_owned();
        let owner_hue = self.color(owner);
        let owner_ink = colors.ink(owner_hue);
        let title = s(b, "title");
        let slips_count = p.body["dispatches"].as_array().map_or(0, Vec::len);
        let total_bytes: u64 = p.files.iter().filter_map(|f| f.bytes).sum();
        let has_any_bytes = p.files.iter().any(|f| f.bytes.is_some());
        let group_counts = &p.group_counts;
        let active_category = self.delivery_desk.explorer_category;

        let margin = if compact {
            egui::Margin {
                left: 11,
                right: 8,
                top: 7,
                bottom: 7,
            }
        } else {
            egui::Margin {
                left: 18,
                right: 15,
                top: 13,
                bottom: 13,
            }
        };

        let hero_resp = egui::Frame::new()
            .fill(colors.header)
            .stroke(Stroke::new(1.0_f32, colors.border))
            .corner_radius(9)
            .inner_margin(margin)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                // Stacked narrow/single-column folio header: Status Strip + Title + Provenance + Export Actions
                self.folio_status_strip(ui, p, false, &mut jump);
                ui.add_space(3.0_f32);
                ui.add(
                    egui::Label::new(
                        design::semibold(
                            title,
                            if compact {
                                16.0_f32
                            } else if ui.available_width() < 460.0_f32 {
                                18.0_f32
                            } else {
                                20.0_f32
                            },
                        )
                        .color(colors.text),
                    )
                    .wrap(),
                );
                    ui.add_space(3.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        let (av, _) = ui.allocate_exact_size(
                            egui::vec2(22.0_f32, 22.0_f32),
                            egui::Sense::hover(),
                        );
                        if owner.starts_with("operator:") {
                            theme::paint_icon(
                                ui.painter(),
                                av.shrink(2.0_f32),
                                Icon::People,
                                colors.muted,
                            );
                        } else {
                            self.paint_persona_sigil(
                                ui,
                                av,
                                owner,
                                (!work.is_empty()).then_some(work),
                            );
                        }
                        if ui
                            .link(design::semibold(&owner_label, theme::BODY_TEXT).color(owner_ink))
                            .on_hover_text(format!("Open {owner_label}'s profile ({owner})"))
                            .clicked()
                        {
                            open_issuer = Some(owner.to_owned());
                        }
                        if let Some(rev) = revision(&p.reference) {
                            ui.weak(format!("·  Rev {rev}")).on_hover_text(&p.reference);
                        }
                        if let Some(utc) = &p.issued {
                            ui.weak(format!("·  {}", short_utc(utc)))
                                .on_hover_text(utc);
                        } else {
                            ui.colored_label(
                                colors.ink(theme::ACCENT),
                                "·  No matching public notice indexed",
                            );
                        }
                        let files_label = if has_any_bytes {
                            format!(
                                "{} ({})",
                                counted(p.files.len() as u64, "file", "files"),
                                size(total_bytes)
                            )
                        } else {
                            counted(p.files.len() as u64, "file", "files")
                        };
                        if ui
                            .link(files_label)
                            .on_hover_text("Jump to full package manifest and provenance")
                            .clicked()
                        {
                            jump = Some(Jump::Files);
                        }
                        if slips_count > 0
                            && ui
                                .link(counted(slips_count as u64, "dispatch slip", "dispatch slips"))
                                .on_hover_text("Jump to recipient dispatch slips")
                                .clicked()
                        {
                            jump = Some(Jump::UseAndLimits);
                        }
                        if !compact && group_counts.len() >= 2 {
                            ui.weak("·");
                            for &(group, count) in group_counts {
                                let active = active_category == Some(group);
                                let tip = format!(
                                    "{}: {}\nClick to filter package files below",
                                    group.full_label(),
                                    counted(count as u64, "file", "files")
                                );
                                if status_pill_button(
                                    ui,
                                    &format!("{} {count}", group.short_label()),
                                    group.color(),
                                    active,
                                    &tip,
                                ) {
                                    toggle_category = Some(group);
                                }
                            }
                        }
                    });
                    ui.add_space(6.0_f32);
                    // Consolidated 3-control tactile hero strip: [Export ▾] · [Feedback] · [···]
                    enum HeroAction {
                        SaveHandoff,
                        SaveFilesZip,
                        SaveMember(String, String, String),
                        Feedback,
                        NewBrief,
                        SelectFile(usize),
                        FileOrigins,
                        CompareZips,
                    }
                    let mut hero_action: Option<HeroAction> = None;
                    let single = match p.files.as_slice() {
                        [file] => Some(file),
                        _ => None,
                    };
                    let export_target = single.or_else(|| p.files.get(self.delivery_desk.selected));
                    let has_md = p.files.iter().any(|f| f.format.markdown());
                    let has_zip = p.files.iter().any(|f| f.format.archive());

                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);

                        // 1. Primary split-menu [Export ▾]
                        let export_btn = theme::primary_btn(ui, "Export ▾")
                            .on_hover_text("Save handoff sheet, files ZIP, or individual issued file");
                        egui::Popup::from_toggle_button_response(&export_btn)
                            .id(ui.make_persistent_id(("delivery-hero-export", &p.reference)))
                            .gap(4.0_f32)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .width(216.0_f32)
                            .show(|ui| {
                                ui.spacing_mut().item_spacing.y = 2.0_f32;
                                if ui
                                    .add(
                                        egui::Button::new("Save handoff…")
                                            .frame(false)
                                            .min_size(egui::vec2(ui.available_width(), 24.0_f32)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(
                                        "Save the printable delivery sheet and its files together.",
                                    )
                                    .clicked()
                                {
                                    hero_action = Some(HeroAction::SaveHandoff);
                                    ui.close();
                                }
                                if p.files.len() > 1
                                    && ui
                                        .add(
                                            egui::Button::new("Save files ZIP…")
                                                .frame(false)
                                                .min_size(egui::vec2(
                                                    ui.available_width(),
                                                    24.0_f32,
                                                )),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Collect all the issued files into a ZIP.")
                                        .clicked()
                                {
                                    hero_action = Some(HeroAction::SaveFilesZip);
                                    ui.close();
                                }
                                if let Some(file) = export_target {
                                    let file_label = if single.is_some() {
                                        if file.format.archive() {
                                            "Save original ZIP…"
                                        } else {
                                            "Save file…"
                                        }
                                    } else {
                                        "Save selected file…"
                                    };
                                    if ui
                                        .add_enabled(
                                            file.digest.is_some(),
                                            egui::Button::new(file_label)
                                                .frame(false)
                                                .min_size(egui::vec2(
                                                    ui.available_width(),
                                                    24.0_f32,
                                                )),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(format!("Save {} exactly as issued.", file.path))
                                        .on_disabled_hover_text(
                                            "This edition’s byte reference is unavailable.",
                                        )
                                        .clicked()
                                    {
                                        if let Some(digest) = &file.digest {
                                            hero_action = Some(HeroAction::SaveMember(
                                                file.reference.clone(),
                                                file.path.clone(),
                                                digest.clone(),
                                            ));
                                        }
                                        ui.close();
                                    }
                                }
                            });

                        // 2. Secondary tactile [Feedback]
                        if theme::ghost_btn(ui, "Feedback")
                            .on_hover_text(format!(
                                "Write to {owner_label} about this delivery revision."
                            ))
                            .clicked()
                        {
                            hero_action = Some(HeroAction::Feedback);
                        }

                        // 3. Quiet overflow [···]
                        let more_btn =
                            theme::ghost_btn(ui, "···").on_hover_text("More edition actions");
                        egui::Popup::from_toggle_button_response(&more_btn)
                            .id(ui.make_persistent_id(("delivery-hero-more", &p.reference)))
                            .gap(4.0_f32)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .width(230.0_f32)
                            .show(|ui| {
                                ui.spacing_mut().item_spacing.y = 2.0_f32;
                                if ui
                                    .add(
                                        egui::Button::new("New brief from edition…")
                                            .frame(false)
                                            .min_size(egui::vec2(ui.available_width(), 24.0_f32)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(
                                        "Start a separate activity with this exact edition as its source.",
                                    )
                                    .clicked()
                                {
                                    hero_action = Some(HeroAction::NewBrief);
                                    ui.close();
                                }
                                if !p.files.is_empty()
                                    && ui
                                        .add(
                                            egui::Button::new("File origins…")
                                                .frame(false)
                                                .min_size(egui::vec2(
                                                    ui.available_width(),
                                                    24.0_f32,
                                                )),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(
                                            "See where the files came from and which earlier deliveries contain the same revisions",
                                        )
                                        .clicked()
                                {
                                    hero_action = Some(HeroAction::FileOrigins);
                                    ui.close();
                                }
                                if has_zip
                                    && ui
                                        .add(
                                            egui::Button::new("Compare ZIPs…")
                                                .frame(false)
                                                .min_size(egui::vec2(
                                                    ui.available_width(),
                                                    24.0_f32,
                                                )),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(
                                            "Compare the file bytes inside two ZIPs from issued editions",
                                        )
                                        .clicked()
                                {
                                    hero_action = Some(HeroAction::CompareZips);
                                    ui.close();
                                }
                                if has_md {
                                    ui.separator();
                                    ui.label(
                                        RichText::new("Read document…")
                                            .small()
                                            .color(colors.muted),
                                    );
                                    egui::ScrollArea::vertical()
                                        .id_salt(("delivery-hero-read-doc", &p.reference))
                                        .max_height(210.0_f32)
                                        .show(ui, |ui| {
                                            for (i, f) in p
                                                .files
                                                .iter()
                                                .enumerate()
                                                .filter(|(_, f)| f.format.markdown())
                                            {
                                                if ui
                                                    .add(
                                                        egui::Button::selectable(false, &f.path)
                                                            .wrap(),
                                                    )
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                    .on_hover_text(&f.reference)
                                                    .clicked()
                                                {
                                                    hero_action = Some(HeroAction::SelectFile(i));
                                                    ui.close();
                                                }
                                            }
                                        });
                                }
                            });
                    });

                    match hero_action {
                        Some(HeroAction::SaveHandoff) => {
                            self.save_delivery_handoff(&p.reference, title, p.files.len());
                        }
                        Some(HeroAction::SaveFilesZip) => {
                            self.export_package(&p.reference, title);
                        }
                        Some(HeroAction::SaveMember(ref_id, path, digest)) => {
                            self.save_package_member(&p.reference, &ref_id, &path, &digest, None);
                        }
                        Some(HeroAction::Feedback) => {
                            self.open_delivery_feedback(&p.reference, work, owner, title);
                        }
                        Some(HeroAction::NewBrief) => {
                            self.dialog = Some(Dialog::from_edition(&p.reference, title, owner));
                        }
                        Some(HeroAction::SelectFile(i)) => {
                            self.delivery_desk.selected = i;
                            self.delivery_desk.focus_preview = true;
                            self.delivery_desk.document_trail.clear();
                        }
                        Some(HeroAction::FileOrigins) => {
                            self.delivery_desk.origins = Some(origins::Window::default());
                        }
                        Some(HeroAction::CompareZips) => {
                            self.delivery_desk.compare = Some(compare::Window::new(self, p));
                        }
                        None => {}
                    }
            })
            .response;

        design::specimen_card_chrome(
            ui.painter(),
            hero_resp.rect,
            9.0_f32,
            Some(owner_hue),
            colors,
            dark,
        );
        paint_left_stripe(
            ui,
            hero_resp.rect,
            if compact { 3.5_f32 } else { 5.0_f32 },
            if compact { 3.0_f32 } else { 3.5_f32 },
            if compact { 6.0_f32 } else { 10.0_f32 },
            owner_ink,
        );

        if let Some(group) = toggle_category {
            self.delivery_desk.explorer_category =
                if self.delivery_desk.explorer_category == Some(group) {
                    None
                } else {
                    Some(group)
                };
        }
        if let Some(person) = open_issuer {
            self.show_person(&person);
        }
        jump
    }

    /// Calm, clickable single-strip Provenance Trail Ribbon directly beneath the Delivery Folio header:
    /// `[● Persona] ──▶ [Work Rev] ──▶ [✓ Checks / Review] ──▶ [Edition #e · sha256:…]`
    fn provenance_trail_ribbon(
        &mut self,
        ui: &mut Ui,
        p: &Package,
        compact_pane: bool,
    ) -> Option<Jump> {
        let colors = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let owner = s(&p.body, "owner");
        let work = s(&p.body, "work");
        let owner_label = self.label(owner).to_owned();
        let owner_hue = if owner.starts_with("operator:") {
            colors.muted
        } else {
            self.color(owner)
        };
        let work_title = self.work_name(work);
        let work_rev = self
            .records("work")
            .iter()
            .find(|w| w["reference"]["id"].as_str() == Some(work))
            .and_then(|w| w["reference"]["revision"].as_i64());
        let work_node_label = match work_rev {
            Some(r) if compact_pane => format!("Work r{r}"),
            Some(r) => format!("{} · r{r}", widgets::short_text(&work_title, 18)),
            None => widgets::short_text(&work_title, if compact_pane { 14 } else { 20 }),
        };

        let (checks_label, checks_tone, checks_hover) =
            self.delivery_checks_badge(&p.reference, colors.muted);
        let (peer_label, peer_tone, peer_hover) =
            self.peer_review_badge(&p.reference, &p.body, colors.muted);
        let (human_label, human_tone, human_hover) =
            self.human_acceptance_badge(&p.reference, colors.muted);
        let brief_drift = self.brief_drift_warning(&p.reference);

        let active_digest = p
            .files
            .get(self.delivery_desk.selected)
            .and_then(|f| f.digest.as_deref())
            .or(p.digest.as_deref());
        let ed_rev = revision(&p.reference).unwrap_or("1");
        let edition_label = match active_digest.filter(|d| !d.is_empty()) {
            Some(d) => {
                let short: String = d.chars().take(8).collect();
                if compact_pane {
                    format!("#{ed_rev} · {short}")
                } else {
                    format!("Edition #{ed_rev} · sha256:{short}")
                }
            }
            None => format!("Edition #{ed_rev}"),
        };
        let edition_hover = match active_digest.filter(|d| !d.is_empty()) {
            Some(d) => format!(
                "{}\nsha256:{d}\nClick to inspect file origins & provenance",
                p.reference
            ),
            None => format!("{}\nClick to inspect provenance & manifest", p.reference),
        };

        enum TrailClick {
            Persona,
            Work,
            Checks,
            Origins,
        }
        let mut clicked_node: Option<TrailClick> = None;

        let ribbon_node = |ui: &mut Ui,
                           label: &str,
                           tone: Color32,
                           dot: Option<Color32>,
                           mono: bool,
                           hover: &str|
         -> bool {
            let fill = colors
                .panel
                .lerp_to_gamma(tone, if dark { 0.14_f32 } else { 0.08_f32 });
            let ink = colors.ink_on(tone, fill);
            let border = colors
                .hairline
                .lerp_to_gamma(ink, if dark { 0.32_f32 } else { 0.24_f32 });
            let rich = if mono {
                design::mono_bold(label, 10.0_f32).color(ink)
            } else {
                design::semibold(label, 10.5_f32).color(ink)
            };
            let galley = egui::WidgetText::from(rich).into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Small,
            );
            let pad_l = if dot.is_some() { 14.0_f32 } else { 6.5_f32 };
            let pad_r = 6.5_f32;
            let sz = egui::vec2(
                (galley.size().x + pad_l + pad_r).ceil(),
                (galley.size().y + 5.0_f32).ceil().max(19.0_f32),
            );
            let (rect, resp) = ui.allocate_exact_size(sz, egui::Sense::click());
            let hovered = resp.hovered();
            let bg = if hovered {
                fill.lerp_to_gamma(colors.hover, if dark { 0.35_f32 } else { 0.40_f32 })
            } else {
                fill
            };
            let st = Stroke::new(
                if hovered { 1.0_f32 } else { 0.75_f32 },
                if hovered { ink } else { border },
            );
            let painter = ui.painter();
            painter.rect(rect, 5, bg, st, egui::StrokeKind::Inside);
            if let Some(dc) = dot {
                let d_ink = colors.ink_on(dc, bg);
                let c = egui::pos2(rect.left() + 7.5_f32, rect.center().y);
                painter.circle_filled(c, 3.6_f32, d_ink.gamma_multiply(0.22_f32));
                painter.circle_filled(c, 2.2_f32, d_ink);
            }
            let gh = galley.size().y;
            painter.galley(
                egui::pos2(rect.left() + pad_l, rect.center().y - gh * 0.5_f32),
                galley,
                ink,
            );
            resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(hover)
                .clicked()
        };

        let paint_arrow = |ui: &mut Ui| {
            let (r, _) = ui.allocate_exact_size(egui::vec2(12.0_f32, 16.0_f32), egui::Sense::hover());
            let col = colors.muted.gamma_multiply(if dark { 0.62_f32 } else { 0.58_f32 });
            let cy = r.center().y;
            let x0 = r.left() + 1.0_f32;
            let x1 = r.right() - 2.0_f32;
            let p = ui.painter();
            p.line_segment([egui::pos2(x0, cy), egui::pos2(x1, cy)], Stroke::new(1.0_f32, col));
            p.line_segment(
                [egui::pos2(x1 - 3.0_f32, cy - 2.6_f32), egui::pos2(x1, cy)],
                Stroke::new(1.0_f32, col),
            );
            p.line_segment(
                [egui::pos2(x1 - 3.0_f32, cy + 2.6_f32), egui::pos2(x1, cy)],
                Stroke::new(1.0_f32, col),
            );
        };

        egui::Frame::new()
            .fill(colors.field)
            .stroke(Stroke::new(0.8_f32, colors.hairline))
            .corner_radius(7)
            .inner_margin(egui::Margin::symmetric(7, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(2.5_f32, 4.0_f32);
                    let persona_disp = widgets::short_text(
                        &owner_label,
                        if compact_pane { 13 } else { 20 },
                    );
                    if ribbon_node(
                        ui,
                        &persona_disp,
                        owner_hue,
                        Some(owner_hue),
                        false,
                        &format!("Open {owner_label}'s profile ({owner})"),
                    ) {
                        clicked_node = Some(TrailClick::Persona);
                    }
                    paint_arrow(ui);
                    if ribbon_node(
                        ui,
                        &work_node_label,
                        colors.muted,
                        None,
                        true,
                        &format!("Open activity: {work_title}\n{work}"),
                    ) {
                        clicked_node = Some(TrailClick::Work);
                    }
                    if let Some(drift_msg) = &brief_drift {
                        let short_drift = if compact_pane {
                            "! Brief drifted".to_owned()
                        } else {
                            format!("! {drift_msg}")
                        };
                        if ribbon_node(ui, &short_drift, theme::ACCENT, None, true, drift_msg) {
                            clicked_node = Some(TrailClick::Work);
                        }
                    }
                    paint_arrow(ui);
                    if ribbon_node(ui, &checks_label, checks_tone, None, true, &checks_hover) {
                        clicked_node = Some(TrailClick::Checks);
                    }
                    paint_arrow(ui);
                    if ribbon_node(ui, &peer_label, peer_tone, None, true, &peer_hover) {
                        clicked_node = Some(TrailClick::Checks);
                    }
                    paint_arrow(ui);
                    if ribbon_node(ui, &human_label, human_tone, None, true, &human_hover) {
                        clicked_node = Some(TrailClick::Checks);
                    }
                    paint_arrow(ui);
                    if ribbon_node(
                        ui,
                        &edition_label,
                        TEAL,
                        None,
                        true,
                        &edition_hover,
                    ) {
                        clicked_node = Some(TrailClick::Origins);
                    }
                });
            });

        match clicked_node {
            Some(TrailClick::Persona) => {
                if !owner.is_empty() {
                    self.show_person(owner);
                }
                None
            }
            Some(TrailClick::Work) => {
                if !work.is_empty() {
                    self.open_home_activity(work);
                }
                None
            }
            Some(TrailClick::Checks) => Some(Jump::Updates),
            Some(TrailClick::Origins) => {
                if !p.files.is_empty() {
                    self.delivery_desk.origins = Some(origins::Window::default());
                    None
                } else {
                    Some(Jump::Files)
                }
            }
            None => None,
        }
    }

    fn detail_ledger(&mut self, ui: &mut Ui, p: &Package, compact_tabs: bool) {
        let colors = theme::palette(ui);
        let open_n = strings(&p.body["remaining"]).count();
        let slips_n = p.body["dispatches"].as_array().map_or(0, Vec::len);
        let use_badge = match (open_n, slips_n) {
            (0, 0) => None,
            (o, 0) => Some((
                if compact_tabs {
                    o.to_string()
                } else {
                    format!("{o} open")
                },
                theme::ACCENT,
            )),
            (0, s_n) => Some((
                if compact_tabs {
                    s_n.to_string()
                } else {
                    counted(s_n as u64, "slip", "slips")
                },
                TEAL,
            )),
            (o, s_n) => Some((
                if compact_tabs {
                    o.to_string()
                } else {
                    format!("{o} open · {}", counted(s_n as u64, "slip", "slips"))
                },
                theme::ACCENT,
            )),
        };
        let check_tally = self.cached_active_check_tally(&p.reference);
        let checks_n = check_tally.total;
        let review_n = self.snapshot.status["delivery_reviews"][&p.reference]["decision_count"]
            .as_u64()
            .unwrap_or(0) as usize;
        let cited = cited_reviews(&p.body);
        let cited_n = cited.len();
        let cited_concerns = cited
            .iter()
            .filter(|r| {
                self.find_cited_review_event(r)
                    .is_some_and(|e| s(&e["body"], "verdict") == "concern")
            })
            .count();
        let updates_summary = self
            .delivery_desk
            .updates
            .summary(&p.reference, self.updates_stamp());
        let total_concerns = updates_summary.concerns + cited_concerns;
        let checks_total = checks_n + review_n + cited_n + updates_summary.total;
        let checks_badge = if total_concerns > 0 {
            let text = if compact_tabs {
                format!("! {}", total_concerns + check_tally.issues)
            } else if check_tally.issues > 0 {
                format!(
                    "! {} · {}",
                    counted(total_concerns as u64, "concern", "concerns"),
                    counted(check_tally.issues as u64, "check issue", "check issues")
                )
            } else {
                format!("! {}", counted(total_concerns as u64, "concern", "concerns"))
            };
            Some((text, widgets::PEER_CONCERN_COLOR))
        } else if check_tally.issues > 0 {
            Some((
                if compact_tabs {
                    format!("! {}", check_tally.issues)
                } else {
                    format!(
                        "! {}",
                        counted(check_tally.issues as u64, "check issue", "check issues")
                    )
                },
                theme::ACCENT,
            ))
        } else if checks_total > 0 {
            Some((
                checks_total.to_string(),
                if check_tally.all_passed() || review_n > 0 || cited_n > 0 {
                    TEAL
                } else if updates_summary.total > 0 {
                    PURPLE
                } else {
                    colors.muted
                },
            ))
        } else {
            None
        };
        let prov_n = p.requests.len() + p.briefs.len();
        let prov_badge = if compact_tabs {
            (!p.files.is_empty()).then(|| (p.files.len().to_string(), colors.muted))
        } else if prov_n > 0 {
            Some((
                format!(
                    "{} · {prov_n} linked",
                    counted(p.files.len() as u64, "file", "files")
                ),
                colors.muted,
            ))
        } else if !p.files.is_empty() {
            Some((counted(p.files.len() as u64, "file", "files"), colors.muted))
        } else {
            None
        };

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(if compact_tabs { 3.0_f32 } else { 4.0_f32 }, 4.0_f32);
            detail_tab_button(
                ui,
                &mut self.delivery_desk.detail_tab,
                DetailTab::ChecksAndReviews,
                "Checks & reviews",
                checks_badge.as_ref().map(|(t, c)| (t.as_str(), *c)),
                compact_tabs,
            );
            detail_tab_button(
                ui,
                &mut self.delivery_desk.detail_tab,
                DetailTab::UseAndLimits,
                "Use & limits",
                use_badge.as_ref().map(|(t, c)| (t.as_str(), *c)),
                compact_tabs,
            );
            detail_tab_button(
                ui,
                &mut self.delivery_desk.detail_tab,
                DetailTab::Provenance,
                if compact_tabs {
                    "Provenance"
                } else {
                    "Provenance & manifest"
                },
                prov_badge.as_ref().map(|(t, c)| (t.as_str(), *c)),
                compact_tabs,
            );
        });
        ui.separator();
        ui.add_space(6.0_f32);

        if matches!(
            self.delivery_desk.detail_tab,
            DetailTab::ChecksAndReviews | DetailTab::Provenance
        ) {
            if let Some(jump) = self.provenance_trail_ribbon(ui, p, false) {
                match jump {
                    Jump::UseAndLimits => {
                        self.delivery_desk.detail_tab = DetailTab::UseAndLimits;
                    }
                    Jump::Updates => {
                        self.delivery_desk.detail_tab = DetailTab::ChecksAndReviews;
                    }
                    Jump::Files => {
                        self.delivery_desk.detail_tab = DetailTab::Provenance;
                    }
                }
            }
            ui.add_space(6.0_f32);
        }

        self.detail_ledger_body(ui, p);
    }

    fn detail_ledger_body(&mut self, ui: &mut Ui, p: &Package) {
        match self.delivery_desk.detail_tab {
            DetailTab::UseAndLimits => {
                panel(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    supported_use(ui, p);
                    ui.add_space(10.0_f32);
                    remaining_work(ui, p);
                });
                self.dispatch_slips(ui, p);
            }
            DetailTab::ChecksAndReviews => {
                self.edition_updates(ui, p);
                self.pre_issue_cited_reviews(ui, p);
                self.receiving_checks(ui, p);
                ui.add_space(8.0_f32);
                panel(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    heading(ui, "Operator review");
                    self.review_controls(ui, &p.reference, s(&p.body, "title"));
                });
                ui.add_space(8.0_f32);
                panel(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    heading(ui, "Messages about this edition");
                    self.delivery_followup_summary(ui, &p.reference);
                });
            }
            DetailTab::Provenance => {
                self.package_human_requests(ui, p);
                self.package_briefs(ui, p);
                ui.add_space(8.0_f32);
                self.package_manifest(ui, p);
                ui.add_space(10.0_f32);
                self.package_sources(ui, p);
            }
        }
    }

    fn drawer_tab_signals(
        &self,
        p: &Package,
        updates_stamp: updates::UpdatesStamp,
        operator_accepted: Option<bool>,
    ) -> DrawerTabSignals {
        let check_tally = self.cached_active_check_tally(&p.reference);
        let cited = cited_reviews(&p.body);
        let cited_concerns = cited
            .iter()
            .filter(|r| {
                self.find_cited_review_event(r)
                    .is_some_and(|e| s(&e["body"], "verdict") == "concern")
            })
            .count();
        let updates_summary = self
            .delivery_desk
            .updates
            .summary(&p.reference, updates_stamp);
        let total_concerns = updates_summary.concerns + cited_concerns;
        let check_or_peer_count = check_tally.total + cited.len() + updates_summary.total;
        let checks_has_issue =
            total_concerns > 0 || check_tally.issues > 0 || operator_accepted == Some(false);
        // Never show a checkmark/pass indicator on the `Checks` tab when 0 automated checks ran.
        let checks_dot = if total_concerns > 0
            || (check_tally.issues > 0 && check_tally.passed == 0)
            || operator_accepted == Some(false)
        {
            Some(widgets::PEER_CONCERN_COLOR)
        } else if check_tally.issues > 0 {
            Some(theme::ACCENT)
        } else if check_tally.all_passed() {
            Some(theme::GREEN)
        } else {
            None
        };
        let checks_badge = if total_concerns > 0 {
            Some((
                format!("!{}", total_concerns + check_tally.issues),
                widgets::PEER_CONCERN_COLOR,
            ))
        } else if check_tally.issues > 0 {
            Some((format!("!{}", check_tally.issues), theme::ACCENT))
        } else if check_tally.all_passed() {
            Some((format!("✓{}", check_tally.total), theme::GREEN))
        } else if operator_accepted == Some(false) {
            Some(("!".to_owned(), widgets::PEER_CONCERN_COLOR))
        } else if check_or_peer_count > 0 {
            Some((check_or_peer_count.to_string(), TEAL))
        } else {
            None
        };

        let open_n = strings(&p.body["remaining"]).count();
        let slips_n = p.body["dispatches"].as_array().map_or(0, Vec::len);
        let use_dot = if open_n > 0 {
            Some(theme::ACCENT)
        } else if slips_n > 0 {
            Some(TEAL)
        } else {
            None
        };
        let use_badge = if open_n > 0 {
            Some((format!("!{open_n}"), theme::ACCENT))
        } else if slips_n > 0 {
            Some((slips_n.to_string(), TEAL))
        } else {
            None
        };

        let prov_dot = (p.requests.len() + p.briefs.len() > 0).then_some(TEAL);
        DrawerTabSignals {
            checks_dot,
            checks_badge,
            checks_has_issue,
            use_dot,
            use_badge,
            prov_dot,
        }
    }

    pub(super) fn home_package_page(&mut self, ui: &mut Ui) {
        self.finding_return_link(ui);
        self.refresh_delivery_model();
        let package = self.delivery_desk.model.clone();
        let compact = ui.available_width() < 760.0_f32;
        let Some(p) = package else {
            let mut open_editions = false;
            egui::Frame::new()
                .fill(Color32::TRANSPARENT)
                .inner_margin(egui::Margin::symmetric(20, 14))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width().max(1.0_f32));
                    if self.snapshot.status.is_null() {
                        if self.error.is_none() {
                            centered_state_card(
                                ui,
                                design::StateKind::Loading,
                                "Opening delivery…",
                                "Loading workspace delivery records.",
                                |_| {},
                            );
                        } else {
                            centered_state_card(
                                ui,
                                design::StateKind::Empty,
                                "Workspace data unavailable",
                                "Refresh or reconnect the workspace to inspect deliveries.",
                                |_| {},
                            );
                        }
                    } else if self.records("deliveries").is_empty() {
                        centered_state_card(
                            ui,
                            design::StateKind::Empty,
                            "No issued deliveries yet",
                            "Deliveries appear here once a persona issues a package.",
                            |_| {},
                        );
                    } else {
                        self.delivery_breadcrumb(ui, None, compact);
                        ui.add_space(6.0_f32);
                        let (title, detail) = if self.layout.delivery.is_empty() {
                            (
                                "No delivery selected",
                                "Choose an issued edition to inspect its files, checks, and provenance.",
                            )
                        } else {
                            (
                                "Delivery unavailable",
                                "This delivery revision is unavailable in the workspace.",
                            )
                        };
                        centered_state_card(
                            ui,
                            design::StateKind::Empty,
                            title,
                            detail,
                            |ui| {
                                if theme::ghost_btn(ui, "Browse issued editions").clicked() {
                                    open_editions = true;
                                }
                            },
                        );
                    }
                });
            if open_editions {
                self.browse_editions();
            }
            return;
        };
        self.ensure_active_check_tally(&p.reference);
        let updates_stamp = self.updates_stamp();
        self.delivery_desk.updates.load(
            ui.ctx(),
            &self.root,
            &p.reference,
            updates_stamp,
        );
        self.ensure_cited_review_index();
        self.ensure_asset_index();
        self.ensure_retired_prior_peer_passes(&p);

        let colors = theme::palette(ui);
        let (retired_prior_passes, retired_prior_details) = self.retired_prior_peer_passes(&p);
        let header_signals = DeliveryHeaderSignals {
            operator_accepted: self.snapshot.status["delivery_reviews"][&p.reference]["accepted"]
                .as_bool(),
            checks_badge: self.delivery_checks_badge(&p.reference, colors.muted),
            peer_badge: self.peer_review_badge(&p.reference, &p.body, colors.muted),
            human_badge: self.human_acceptance_badge(&p.reference, colors.muted),
            brief_drift: self.brief_drift_warning(&p.reference),
            retired_prior_passes,
            retired_prior_details,
            updates_stamp,
        };

        let avail_w = ui.available_width();
        let wide_workbench = !compact && !p.files.is_empty() && avail_w >= 880.0_f32;

        if wide_workbench {
            // Ctrl/Cmd+B toggles the collapsible left folio drawer instantly.
            if !ui.ctx().wants_keyboard_input()
                && ui
                    .ctx()
                    .input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::B))
            {
                self.delivery_desk.folio_drawer_open = !self.delivery_desk.folio_drawer_open;
            }

            // Canvas-First Engineering Workbench:
            // Top single-line command bar + Collapsible Left Folio Drawer (296-356px or 36px icon rail)
            // + Full-Height Edge-to-Edge Preview Viewport (70%+ open, 95%+ collapsed).
            self.workbench_command_bar(ui, &p, &header_signals);
            ui.add_space(4.0_f32);

            let pane_h = (ui.available_height() - 2.0_f32).max(260.0_f32);
            let gap = 6.0_f32;
            let drawer_open = self.delivery_desk.folio_drawer_open;
            let left_w = if drawer_open {
                (avail_w * 0.28_f32).clamp(296.0_f32, 356.0_f32)
            } else {
                36.0_f32
            };
            let right_w = (avail_w - gap - left_w).max(420.0_f32);
            let spacing_x = ui.spacing().item_spacing.x;
            let signals =
                self.drawer_tab_signals(&p, header_signals.updates_stamp, header_signals.operator_accepted);

            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;

                if drawer_open {
                    // Open Left Folio Drawer: compact provenance identity strip + 4-tab switcher.
                    ui.vertical(|ui| {
                        let col_top = ui.cursor().top();
                        ui.spacing_mut().item_spacing.x = spacing_x;
                        ui.set_width(left_w);
                        ui.set_max_width(left_w);
                        ui.set_min_height(pane_h);
                        ui.set_max_height(pane_h);

                        let dark = ui.visuals().dark_mode;
                        let owner = s(&p.body, "owner");
                        let work = s(&p.body, "work");
                        let work_title = (!work.is_empty()).then(|| self.work_name(work));
                        let owner_label = self.label(owner).to_owned();
                        let owner_ink = if owner.starts_with("operator:") {
                            colors.text
                        } else {
                            colors.ink(self.color(owner))
                        };
                        let total_bytes: u64 = p.files.iter().filter_map(|f| f.bytes).sum();
                        let has_any_bytes = p.files.iter().any(|f| f.bytes.is_some());
                        let issued_suffix = match &p.issued {
                            Some(utc) => format!("· Issued {}", short_utc(utc)),
                            None if has_any_bytes => format!("· {}", size(total_bytes)),
                            None => String::new(),
                        };
                        let mut meta_hover = format!(
                            "Issued by {owner_label} ({owner})\n{}",
                            p.reference
                        );
                        if has_any_bytes {
                            meta_hover.push_str(&format!(
                                "\n{} ({})",
                                counted(p.files.len() as u64, "file", "files"),
                                size(total_bytes)
                            ));
                        }
                        if let Some(utc) = &p.issued {
                            meta_hover.push_str(&format!("\nIssued {}", short_utc(utc)));
                        }
                        let brief_rev_tag = p
                            .briefs
                            .last()
                            .and_then(|&idx| self.records("work").get(idx))
                            .and_then(|rec| {
                                let handle = inbox::handle(rec);
                                revision(&handle).map(|r| format!("r{r}"))
                            });
                        let mut open_issuer: Option<String> = None;
                        let mut open_work: Option<String> = None;

                        egui::Frame::new()
                            .fill(colors.panel)
                            .stroke(Stroke::new(0.9_f32, colors.border))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(7, 3))
                            .show(ui, |ui| {
                                ui.set_width((left_w - 16.0_f32).max(180.0_f32));
                                egui::Sides::new().height(18.0_f32).shrink_left().spacing(5.0_f32).show(
                                    ui,
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                                        let (av, _) = ui.allocate_exact_size(
                                            egui::vec2(14.0_f32, 14.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        if owner.starts_with("operator:") {
                                            theme::paint_icon(
                                                ui.painter(),
                                                av.shrink(1.0_f32),
                                                Icon::People,
                                                colors.muted,
                                            );
                                        } else {
                                            self.paint_persona_sigil(
                                                ui,
                                                av,
                                                owner,
                                                (!work.is_empty()).then_some(work),
                                            );
                                        }
                                        let issuer_resp = ui
                                            .add(
                                                egui::Label::new(
                                                    design::semibold(&owner_label, 11.0_f32)
                                                        .color(owner_ink),
                                                )
                                                .truncate()
                                                .sense(egui::Sense::click()),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(format!(
                                                "Open {owner_label}'s profile ({owner})"
                                            ));
                                        if issuer_resp.clicked() {
                                            open_issuer = Some(owner.to_owned());
                                        }
                                        if !issued_suffix.is_empty() {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&issued_suffix)
                                                        .monospace()
                                                        .size(10.0_f32)
                                                        .color(colors.muted),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(&meta_hover);
                                        }
                                    },
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                                        if let Some(act_name) = &work_title {
                                            let chip_lbl = match &brief_rev_tag {
                                                Some(r) => format!("Work {r} ↗"),
                                                None => "Work ↗".to_owned(),
                                            };
                                            let wash = widgets::dual_wash(colors, dark, TEAL);
                                            let ink = colors.ink_on(TEAL, wash);
                                            let border = widgets::dual_border(colors, dark, TEAL);
                                            let galley = egui::WidgetText::from(
                                                design::semibold(&chip_lbl, 10.0_f32),
                                            )
                                            .into_galley(
                                                ui,
                                                Some(egui::TextWrapMode::Extend),
                                                f32::INFINITY,
                                                egui::TextStyle::Small,
                                            );
                                            let pad = egui::vec2(5.0_f32, 1.5_f32);
                                            let sz = galley.size() + pad * 2.0_f32;
                                            let (pill_r, pill_resp) =
                                                ui.allocate_exact_size(sz, egui::Sense::click());
                                            let hovered =
                                                pill_resp.hovered() || pill_resp.has_focus();
                                            ui.painter().rect(
                                                pill_r,
                                                4.0_f32,
                                                wash,
                                                Stroke::new(
                                                    if hovered { 1.1_f32 } else { 0.8_f32 },
                                                    if hovered { ink } else { border },
                                                ),
                                                egui::StrokeKind::Inside,
                                            );
                                            ui.painter().galley(
                                                egui::pos2(
                                                    pill_r.left() + pad.x,
                                                    pill_r.center().y - galley.size().y * 0.5_f32,
                                                ),
                                                galley,
                                                ink,
                                            );
                                            if pill_resp
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(format!(
                                                    "Open linked activity: {act_name}\n{work}"
                                                ))
                                                .clicked()
                                            {
                                                open_work = Some(work.to_owned());
                                            }
                                        }
                                    },
                                );
                            });
                        if let Some(person) = open_issuer {
                            self.show_person(&person);
                        }
                        if let Some(target_work) = open_work {
                            self.open_home_activity(&target_work);
                        }
                        ui.add_space(4.0_f32);

                        let files_count_str = p.files.len().to_string();
                        let files_badge = Some((files_count_str.as_str(), colors.muted));
                        let tab_specs: [(DrawerPane, &str, Option<(&str, Color32)>, String); 4] = [
                            (
                                DrawerPane::Files,
                                "Files",
                                files_badge,
                                format!(
                                    "Files ({})\nClick active tab to collapse to 36px rail (Ctrl+B)",
                                    p.files.len()
                                ),
                            ),
                            (
                                DrawerPane::ChecksAndReviews,
                                "Checks",
                                signals
                                    .checks_badge
                                    .as_ref()
                                    .map(|(t, c)| (t.as_str(), *c)),
                                "Checks & Reviews\nClick active tab to collapse to 36px rail (Ctrl+B)"
                                    .to_owned(),
                            ),
                            (
                                DrawerPane::UseAndLimits,
                                "Use",
                                signals
                                    .use_badge
                                    .as_ref()
                                    .map(|(t, c)| (t.as_str(), *c)),
                                "Use & Limits\nClick active tab to collapse to 36px rail (Ctrl+B)"
                                    .to_owned(),
                            ),
                            (
                                DrawerPane::Provenance,
                                "Provenance",
                                None,
                                "Provenance & Manifest\nClick active tab to collapse to 36px rail (Ctrl+B)"
                                    .to_owned(),
                            ),
                        ];
                        egui::Frame::new()
                            .fill(colors.header)
                            .stroke(Stroke::new(1.0_f32, colors.border))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(3, 3))
                            .show(ui, |ui| {
                                ui.set_width((left_w - 8.0_f32).max(200.0_f32));
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0_f32;
                                    let avail_tabs = (ui.available_width() - 6.0_f32).max(160.0_f32);
                                    let nat_widths: [f32; 4] = std::array::from_fn(|idx| {
                                        let (_, lbl, badge, _) = &tab_specs[idx];
                                        drawer_tab_natural_width(ui, lbl, *badge)
                                    });
                                    let nat_sum: f32 = nat_widths.iter().sum();
                                    let tab_widths: [f32; 4] = if avail_tabs >= nat_sum {
                                        let extra = (avail_tabs - nat_sum) / 4.0_f32;
                                        std::array::from_fn(|i| nat_widths[i] + extra)
                                    } else {
                                        let scale = avail_tabs / nat_sum.max(1.0_f32);
                                        std::array::from_fn(|i| (nat_widths[i] * scale).max(34.0_f32))
                                    };
                                    for (idx, (pane, lbl, badge, tip)) in tab_specs.iter().enumerate() {
                                        let active = self.delivery_desk.drawer_pane == *pane;
                                        if drawer_tab_chip(
                                            ui,
                                            tab_widths[idx],
                                            lbl,
                                            *badge,
                                            active,
                                            tip,
                                        ) {
                                            if active {
                                                self.delivery_desk.folio_drawer_open = false;
                                            } else {
                                                self.delivery_desk.drawer_pane = *pane;
                                                match pane {
                                                    DrawerPane::ChecksAndReviews => {
                                                        self.delivery_desk.detail_tab =
                                                            DetailTab::ChecksAndReviews;
                                                    }
                                                    DrawerPane::UseAndLimits => {
                                                        self.delivery_desk.detail_tab =
                                                            DetailTab::UseAndLimits;
                                                    }
                                                    DrawerPane::Provenance => {
                                                        self.delivery_desk.detail_tab =
                                                            DetailTab::Provenance;
                                                    }
                                                    DrawerPane::Files => {}
                                                }
                                            }
                                        }
                                    }
                                });
                            });
                        ui.add_space(4.0_f32);

                        let body_h = (col_top + pane_h - ui.cursor().top()).max(200.0_f32);
                        if self.delivery_desk.drawer_pane == DrawerPane::Files {
                            ui.allocate_ui_with_layout(
                                egui::vec2(left_w, body_h),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    ui.set_width(left_w);
                                    ui.set_max_width(left_w);
                                    self.package_file_explorer(
                                        ui,
                                        &p,
                                        true,
                                        Some(&header_signals),
                                    );
                                },
                            );
                        } else {
                            egui::ScrollArea::vertical()
                                .id_salt((
                                    "delivery-workbench-left",
                                    &p.reference,
                                    self.delivery_desk.drawer_pane as u8,
                                ))
                                .max_height(body_h)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    let inner_w = (left_w - 6.0_f32).max(240.0_f32);
                                    ui.set_width(inner_w);
                                    ui.set_max_width(inner_w);
                                    if matches!(
                                        self.delivery_desk.drawer_pane,
                                        DrawerPane::ChecksAndReviews | DrawerPane::Provenance
                                    ) {
                                        let jump = self.provenance_trail_ribbon(ui, &p, true);
                                        self.apply_drawer_jump(jump);
                                        ui.add_space(6.0_f32);
                                    }
                                    self.detail_ledger_body(ui, &p);
                                    ui.add_space(8.0_f32);
                                });
                        }
                    });
                } else {
                    // Collapsed 36px Vertical Icon Rail with 4 crisp icon buttons + status dots.
                    egui::Frame::new()
                        .fill(colors.panel)
                        .stroke(Stroke::new(1.0_f32, colors.border))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(3, 6))
                        .show(ui, |ui| {
                            ui.set_width(28.0_f32);
                            ui.set_min_height((pane_h - 14.0_f32).max(200.0_f32));
                            ui.vertical_centered(|ui| {
                                ui.spacing_mut().item_spacing.y = 6.0_f32;
                                let rail_items = [
                                    (
                                        DrawerPane::Files,
                                        RailIndicator::Folder,
                                        Some(p.files.len()),
                                        None,
                                        format!("Files ({})\nClick to open drawer (Ctrl+B)", p.files.len()),
                                    ),
                                    (
                                        DrawerPane::ChecksAndReviews,
                                        RailIndicator::Check {
                                            issue: signals.checks_has_issue,
                                        },
                                        None,
                                        signals.checks_dot,
                                        "Checks & Reviews\nClick to open drawer (Ctrl+B)".to_owned(),
                                    ),
                                    (
                                        DrawerPane::UseAndLimits,
                                        RailIndicator::Scope,
                                        None,
                                        signals.use_dot,
                                        "Use & Limits\nClick to open drawer (Ctrl+B)".to_owned(),
                                    ),
                                    (
                                        DrawerPane::Provenance,
                                        RailIndicator::Provenance,
                                        None,
                                        signals.prov_dot,
                                        "Provenance & Manifest\nClick to open drawer (Ctrl+B)".to_owned(),
                                    ),
                                ];
                                for (pane, indicator, count, dot, tip) in &rail_items {
                                    let last_active = self.delivery_desk.drawer_pane == *pane;
                                    if drawer_rail_button(
                                        ui,
                                        *indicator,
                                        last_active,
                                        *count,
                                        *dot,
                                        tip,
                                    ) {
                                        self.delivery_desk.drawer_pane = *pane;
                                        match pane {
                                            DrawerPane::ChecksAndReviews => {
                                                self.delivery_desk.detail_tab =
                                                    DetailTab::ChecksAndReviews;
                                            }
                                            DrawerPane::UseAndLimits => {
                                                self.delivery_desk.detail_tab =
                                                    DetailTab::UseAndLimits;
                                            }
                                            DrawerPane::Provenance => {
                                                self.delivery_desk.detail_tab =
                                                    DetailTab::Provenance;
                                            }
                                            DrawerPane::Files => {}
                                        }
                                        self.delivery_desk.folio_drawer_open = true;
                                    }
                                }
                            });
                        });
                }

                // Right Pane: Full-Height Edge-to-Edge CAD / Gerber / KiCad / SPICE / Document Viewport.
                // Enforce exact `pane_h` max height so the rounded bottom 1px border aligns flush with the drawer.
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing_x;
                    ui.set_width(right_w);
                    ui.set_max_width(right_w);
                    ui.set_min_height(pane_h);
                    ui.set_max_height(pane_h);
                    if self.delivery_desk.inline.self_scrolls() {
                        ui.allocate_ui_with_layout(
                            egui::vec2(right_w, pane_h),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(right_w);
                                ui.set_max_width(right_w);
                                ui.set_max_height(pane_h);
                                self.package_preview(ui, &p, true, Some(pane_h));
                            },
                        );
                    } else {
                        egui::ScrollArea::vertical()
                            .id_salt(("delivery-workbench-right", &p.reference))
                            .max_height(pane_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_width(right_w);
                                ui.set_max_width(right_w);
                                self.package_preview(ui, &p, true, Some(pane_h));
                            });
                    }
                });
            });
        } else {
            if !compact {
                self.delivery_breadcrumb(ui, Some(&p), false);
                ui.add_space(6.0_f32);
            }
            egui::ScrollArea::vertical()
                .id_salt(("issued-delivery", &p.reference))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let jump = self.folio_header(ui, &p);
                    if compact {
                        self.delivery_breadcrumb(ui, Some(&p), true);
                        ui.add_space(4.0_f32);
                    }
                    match jump {
                        Some(Jump::UseAndLimits) => {
                            self.delivery_desk.detail_tab = DetailTab::UseAndLimits;
                        }
                        Some(Jump::Updates) => {
                            self.delivery_desk.detail_tab = DetailTab::ChecksAndReviews;
                        }
                        Some(Jump::Files) => {
                            self.delivery_desk.detail_tab = DetailTab::Provenance;
                        }
                        None => {}
                    }
                    ui.add_space(10.0_f32);
                    if !p.files.is_empty() {
                        self.package_preview(ui, &p, false, None);
                        ui.add_space(10.0_f32);
                        self.package_file_explorer(ui, &p, false, Some(&header_signals));
                        ui.add_space(12.0_f32);
                    }
                    if jump.is_some() {
                        ui.scroll_to_cursor(Some(egui::Align::TOP));
                    }
                    self.detail_ledger(ui, &p, false);
                    ui.add_space(12.0_f32);
                });
        }

        self.delivery_origins_window(ui.ctx(), &p);
        self.zip_comparison_window(ui.ctx(), &p);
        self.cam_overlay_window(ui.ctx(), &p);
    }

    fn package_file_explorer(
        &mut self,
        ui: &mut Ui,
        p: &Package,
        compact_pane: bool,
        header: Option<&DeliveryHeaderSignals>,
    ) {
        let colors = theme::palette(ui);
        if p.files.is_empty() {
            return;
        }
        // Smart compact single-file strip: avoids wasting 160px on a 1-folder root tree
        // when the entire delivery is a single archive or file (e.g. integrated-rotating-field-study.zip).
        if compact_pane && p.files.len() == 1 {
            let file = &p.files[0];
            let (_, basename) = ai_personas::library_folders::split(&file.path);
            let tag = file.tag;
            let mut hover = format!("{}\n{}\n{}", file.path, file.reference, file.format.label);
            if let Some(n) = file.bytes {
                hover.push_str(&format!(" · {}", size(n)));
            }
            if !file.qualifications.is_empty() {
                hover.push_str(&format!(
                    "\nQualifications ({}): {}",
                    file.qualifications.len(),
                    file.qualifications.join("; ")
                ));
            }
            let resp = egui::Frame::new()
                .fill(colors.panel)
                .stroke(Stroke::new(1.0_f32, colors.border.lerp_to_gamma(colors.accent, 0.45_f32)))
                .corner_radius(7)
                .inner_margin(egui::Margin {
                    left: 11,
                    right: 9,
                    top: 6,
                    bottom: 6,
                })
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let meta_str = match (revision(&file.reference), file.bytes) {
                                (Some(rev), Some(n)) => format!("v{rev} · {}", size(n)),
                                (Some(rev), None) => format!("v{rev}"),
                                (None, Some(n)) => size(n),
                                (None, None) => String::new(),
                            };
                            if !meta_str.is_empty() {
                                ui.label(
                                    RichText::new(meta_str)
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(colors.muted),
                                );
                            }
                            if !file.qualifications.is_empty() {
                                let q_tip = format!(
                                    "{}",
                                    counted(
                                        file.qualifications.len() as u64,
                                        "file qualification",
                                        "file qualifications"
                                    )
                                );
                                status_pill(
                                    ui,
                                    &format!("! {}", file.qualifications.len()),
                                    theme::ACCENT,
                                    &q_tip,
                                );
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                file_tag_pill(ui, tag.label, tag.color, &file.format.label);
                                let name_cap = ui.available_width();
                                theme::filename_label(ui, basename, name_cap, |s| {
                                    design::semibold(s, 12.5_f32).color(colors.text)
                                });
                            });
                        });
                    });
                })
                .response
                .interact(egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(hover);
            paint_left_stripe(ui, resp.rect, 2.5_f32, 3.0_f32, 4.0_f32, colors.accent);
            if resp.clicked() {
                self.delivery_desk.selected = 0;
                self.delivery_desk.document_trail.clear();
            }

            // Compact inline Package Snapshot beneath the lone file row instead of empty void.
            ui.add_space(2.0_f32);
            self.render_package_snapshot(
                ui,
                p,
                header,
                Some(file),
                "single-archive-snapshot",
                false,
            );
            return;
        }

        let group_counts = &p.group_counts;
        let explorer_frame = if compact_pane {
            egui::Frame::new()
                .fill(colors.panel)
                .stroke(Stroke::new(1.0_f32, colors.border))
                .corner_radius(7)
                .inner_margin(egui::Margin::symmetric(10, 8))
        } else {
            panel(ui)
        };
        explorer_frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            if compact_pane {
                ui.spacing_mut().interact_size.y = 18.0_f32;
                ui.spacing_mut().item_spacing.y = 3.0_f32;
            }
            ui.horizontal(|ui| {
                eyebrow(ui, "PACKAGE FILES");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.small(counted(p.files.len() as u64, "file", "files"));
                });
            });
            if group_counts.len() >= 2 {
                ui.add_space(if compact_pane { 1.0_f32 } else { 4.0_f32 });
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 3.0_f32);
                    let all_active = self.delivery_desk.explorer_category.is_none();
                    if status_pill_button(
                        ui,
                        &format!("All {}", p.files.len()),
                        colors.muted,
                        all_active,
                        "Show all package files and folders",
                    ) {
                        self.delivery_desk.explorer_category = None;
                    }
                    for &(group, count) in group_counts {
                        let active = self.delivery_desk.explorer_category == Some(group);
                        let tip = format!(
                            "{}: {} (click to filter)",
                            group.full_label(),
                            counted(count as u64, "file", "files")
                        );
                        if status_pill_button(
                            ui,
                            &format!("{} {count}", group.short_label()),
                            group.color(),
                            active,
                            &tip,
                        ) {
                            self.delivery_desk.explorer_category =
                                if active { None } else { Some(group) };
                        }
                    }
                });
            }
            ui.add_space(if compact_pane { 1.0_f32 } else { 4.0_f32 });
            let search_h = if compact_pane {
                24.0_f32
            } else {
                ui.spacing().interact_size.y
            };
            let row = egui::vec2(ui.available_width(), search_h);
            ui.allocate_ui_with_layout(
                row,
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().interact_size.y = search_h;
                    let has_query = !self.delivery_desk.explorer_search.is_empty();
                    let clear_w = 24.0_f32;
                    let gap = 4.0_f32;
                    ui.spacing_mut().item_spacing.x = gap;
                    if has_query {
                        let clicked = ui
                            .scope(|ui| {
                                ui.spacing_mut().button_padding = egui::vec2(4.0_f32, 1.0_f32);
                                ui.add_sized(
                                    egui::vec2(clear_w, 24.0_f32),
                                    egui::Button::new(RichText::new("×").size(14.0_f32)),
                                )
                                .on_hover_text("Clear filter")
                                .clicked()
                            })
                            .inner;
                        if clicked {
                            self.delivery_desk.explorer_search.clear();
                        }
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.delivery_desk.explorer_search)
                            .id_salt("explorer-search")
                            .hint_text("Filter files…")
                            .desired_width(f32::INFINITY),
                    );
                },
            );
            ui.add_space(if compact_pane { 1.0_f32 } else { 4.0_f32 });
            let query = self.delivery_desk.explorer_search.trim().to_lowercase();
            let active_cat = self.delivery_desk.explorer_category;
            let flattened = !query.is_empty() || active_cat.is_some();
            use ai_personas::library_folders::{self, Entry};
            if let Some(cat) = active_cat {
                ui.horizontal_wrapped(|ui| {
                    ui.small(format!("{} · all folders", cat.full_label()));
                    if ui.link(RichText::new("Reset").small()).clicked() {
                        self.delivery_desk.explorer_category = None;
                    }
                });
            } else {
                let folders = &mut self.delivery_desk.explorer_folders;
                folders.location(ui, "Root", !query.is_empty());
            }
            let cur_dir = self.delivery_desk.explorer_folders.directory.clone();
            let explorer_dirty = !self.delivery_desk.explorer_cache.populated
                || self.delivery_desk.explorer_cache.package != p.reference
                || self.delivery_desk.explorer_cache.file_count != p.files.len()
                || self.delivery_desk.explorer_cache.directory != cur_dir
                || self.delivery_desk.explorer_cache.query != query
                || self.delivery_desk.explorer_cache.category != active_cat;
            if explorer_dirty {
                let matching = library_folders::entries(
                    (!flattened).then_some(cur_dir.as_str()),
                    p.files
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| {
                            let matches_cat = active_cat.is_none_or(|c| f.tag.group == c);
                            let matches_query = query.is_empty()
                                || f.lower_path.contains(&query)
                                || f.lower_reference.contains(&query)
                                || f.tag.label.to_ascii_lowercase().contains(&query);
                            matches_cat && matches_query
                        })
                        .map(|(i, f)| (i, f.path.as_str())),
                );
                let cache = &mut self.delivery_desk.explorer_cache;
                cache.populated = true;
                cache.package.clone_from(&p.reference);
                cache.file_count = p.files.len();
                cache.directory = cur_dir;
                cache.query = query;
                cache.category = active_cat;
                cache.rows = matching;
            }
            ui.add_space(if compact_pane { 1.0_f32 } else { 4.0_f32 });
            let row_count = self.delivery_desk.explorer_cache.rows.len();
            if row_count == 0 {
                ui.weak("No matching files.");
            } else {
                let pkg_owner = s(&p.body, "owner");
                let row_gap = 3.0_f32;
                let card_h = if compact_pane {
                    if flattened { 50.0_f32 } else { 37.0_f32 }
                } else if flattened {
                    62.0_f32
                } else {
                    48.0_f32
                };
                let row_stride = card_h + row_gap;
                let explorer_h = if compact_pane {
                    let avail_list = (ui.available_height() - 6.0_f32).max(166.0_f32);
                    if row_count <= 6 {
                        let natural_h = (row_count as f32) * row_stride + 6.0_f32;
                        let snapshot_reserve = 250.0_f32;
                        let min_four_rows = (4.0_f32 * row_stride + 6.0_f32).min(natural_h);
                        if avail_list >= snapshot_reserve + min_four_rows {
                            natural_h.min((avail_list - snapshot_reserve).max(min_four_rows))
                        } else {
                            natural_h.min(avail_list)
                        }
                    } else {
                        avail_list
                    }
                } else {
                    420.0_f32
                };
                let selection_changed = self
                    .delivery_desk
                    .explorer_scrolled_selection
                    .as_ref()
                    .is_none_or(|(pkg, idx)| {
                        pkg != &p.reference || *idx != self.delivery_desk.selected
                    });
                let scroll_selected_into_view = selection_changed && row_count > 4;
                let mut open_folder_name: Option<String> = None;
                let mut select_index: Option<usize> = None;
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.y = row_gap;
                    ui.spacing_mut().interact_size.y = 18.0_f32;
                    let mut explorer_scroll = egui::ScrollArea::vertical()
                        .id_salt(("delivery-explorer", &p.reference))
                        .max_height(explorer_h)
                        .auto_shrink([false, true]);
                    if scroll_selected_into_view {
                        if let Some(target_row) = self
                            .delivery_desk
                            .explorer_cache
                            .rows
                            .iter()
                            .position(|entry| {
                                matches!(entry, Entry::File(i) if *i == self.delivery_desk.selected)
                            })
                        {
                            let center_offset = ((target_row as f32 + 0.5_f32) * row_stride
                                - explorer_h * 0.5_f32)
                                .max(0.0_f32);
                            explorer_scroll =
                                explorer_scroll.vertical_scroll_offset(center_offset);
                        }
                    }
                    explorer_scroll.show_rows(ui, card_h, row_count, |ui, row_range| {
                        ui.spacing_mut().item_spacing.y = row_gap;
                        ui.spacing_mut().interact_size.y = 18.0_f32;
                        let avail_w = ui.available_width().max(1.0_f32);
                        let end = row_range.end.min(self.delivery_desk.explorer_cache.rows.len());
                        let start = row_range.start.min(end);
                        for row_idx in start..end {
                            let row = &self.delivery_desk.explorer_cache.rows[row_idx];
                            match row {
                                Entry::Folder { name, files } => {
                                    let folder_name = name.clone();
                                    let folder_files = *files;
                                    let (slot_rect, _) = ui.allocate_exact_size(
                                        egui::vec2(avail_w, card_h),
                                        egui::Sense::hover(),
                                    );
                                    let rect = egui::Rect::from_center_size(
                                        slot_rect.center(),
                                        egui::vec2(avail_w, 30.0_f32.min(card_h)),
                                    );
                                    let next_dir = library_folders::child(
                                        &self.delivery_desk.explorer_folders.directory,
                                        &folder_name,
                                    );
                                    let resp = ui.interact(
                                        rect,
                                        ui.id().with(("explorer-folder", row_idx)),
                                        egui::Sense::click(),
                                    );
                                    let hovered = resp.hovered() || resp.has_focus();
                                    let fill = if hovered {
                                        colors.hover
                                    } else {
                                        colors.field
                                    };
                                    ui.painter().rect(
                                        rect,
                                        6,
                                        fill,
                                        Stroke::new(0.75_f32, colors.border),
                                        egui::StrokeKind::Inside,
                                    );
                                    let icon_r = egui::Rect::from_center_size(
                                        egui::pos2(rect.left() + 16.0_f32, rect.center().y),
                                        egui::Vec2::splat(13.0_f32),
                                    );
                                    theme::paint_icon(
                                        ui.painter(),
                                        icon_r,
                                        Icon::Folder,
                                        colors.ink_on(theme::ACCENT, fill),
                                    );
                                    let count_txt =
                                        counted(folder_files as u64, "file", "files");
                                    let count_g = egui::WidgetText::from(
                                        RichText::new(format!("{count_txt} ›"))
                                            .monospace()
                                            .size(10.5_f32),
                                    )
                                    .into_galley(
                                        ui,
                                        Some(egui::TextWrapMode::Extend),
                                        f32::INFINITY,
                                        egui::TextStyle::Small,
                                    );
                                    let name_max_w =
                                        (rect.width() - 36.0_f32 - count_g.size().x - 14.0_f32)
                                            .max(24.0_f32);
                                    let fitted_folder = theme::elide_filename_to_width(
                                        ui,
                                        &folder_name,
                                        name_max_w,
                                        |s| design::semibold(s, 12.5_f32),
                                    );
                                    let name_g = egui::WidgetText::from(
                                        design::semibold(fitted_folder.as_ref(), 12.5_f32),
                                    )
                                    .into_galley(
                                        ui,
                                        Some(egui::TextWrapMode::Extend),
                                        f32::INFINITY,
                                        egui::TextStyle::Body,
                                    );
                                    ui.painter().galley(
                                        egui::pos2(
                                            rect.left() + 28.0_f32,
                                            rect.center().y - name_g.size().y * 0.5_f32,
                                        ),
                                        name_g,
                                        colors.text,
                                    );
                                    ui.painter().galley(
                                        egui::pos2(
                                            rect.right() - 8.0_f32 - count_g.size().x,
                                            rect.center().y - count_g.size().y * 0.5_f32,
                                        ),
                                        count_g,
                                        colors.muted,
                                    );
                                    let resp = resp
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_ui(|ui| {
                                            ui.label(format!("{next_dir}/ · {count_txt}"));
                                        });
                                    if resp.clicked() {
                                        open_folder_name = Some(next_dir);
                                    }
                                }
                                Entry::File(i) => {
                                    let index = *i;
                                    let file = &p.files[index];
                                    let selected = self.delivery_desk.selected == index;
                                    let (dir, basename) = library_folders::split(&file.path);
                                    let tag = file.tag;
                                    let distinct_author = file
                                        .author
                                        .as_deref()
                                        .filter(|a| !a.is_empty() && *a != pkg_owner);
                                    let resp = ui
                                        .allocate_ui_with_layout(
                                            egui::vec2(avail_w, card_h),
                                            egui::Layout::top_down(egui::Align::Min),
                                            |ui| {
                                                ui.spacing_mut().interact_size.y = 18.0_f32;
                                                let fill = if selected {
                                                    colors.selection
                                                } else {
                                                    colors.field
                                                };
                                                let stroke_w =
                                                    if selected { 1.25_f32 } else { 0.75_f32 };
                                                let margin = if compact_pane {
                                                    egui::Margin::symmetric(8, 5)
                                                } else {
                                                    egui::Margin {
                                                        left: 10,
                                                        right: 8,
                                                        top: 5,
                                                        bottom: 5,
                                                    }
                                                };
                                                let horiz_margin =
                                                    (margin.left + margin.right) as f32;
                                                let vert_margin =
                                                    (margin.top + margin.bottom) as f32;
                                                let inner_target_w = (avail_w
                                                    - horiz_margin
                                                    - 2.0_f32 * stroke_w)
                                                    .max(1.0_f32);
                                                let inner_target_h = (card_h
                                                    - vert_margin
                                                    - 2.0_f32 * stroke_w)
                                                    .max(1.0_f32);
                                                egui::Frame::new()
                                                    .fill(fill)
                                                    .stroke(Stroke::new(
                                                        stroke_w,
                                                        if selected {
                                                            colors.accent
                                                        } else {
                                                            colors.border
                                                        },
                                                    ))
                                                    .corner_radius(6)
                                                    .inner_margin(margin)
                                                    .show(ui, |ui| {
                                                        ui.set_width(inner_target_w);
                                                        ui.set_min_height(inner_target_h);
                                                        ui.set_max_height(inner_target_h);
                                                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                                                        if compact_pane {
                                                            let row_h = if flattened {
                                                                22.0_f32
                                                            } else {
                                                                inner_target_h
                                                            };
                                                            let name_col = if selected {
                                                                colors.ink_on(colors.accent, fill)
                                                            } else {
                                                                colors.text
                                                            };
                                                            let name_rich = if selected {
                                                                design::semibold(
                                                                    basename, 12.0_f32,
                                                                )
                                                                .color(name_col)
                                                            } else {
                                                                design::medium(basename, 12.0_f32)
                                                                    .color(name_col)
                                                            };
                                                            egui::Sides::new()
                                                                .height(row_h)
                                                                .shrink_left()
                                                                .spacing(5.0_f32)
                                                                .show(
                                                                    ui,
                                                                    |ui| {
                                                                        ui.spacing_mut()
                                                                            .item_spacing
                                                                            .x = 5.0_f32;
                                                                        file_tag_pill(
                                                                            ui, tag.label,
                                                                            tag.color, "",
                                                                        );
                                                                        ui.add(
                                                                            egui::Label::new(
                                                                                name_rich,
                                                                            )
                                                                            .truncate()
                                                                            .selectable(false),
                                                                        );
                                                                    },
                                                                    |ui| {
                                                                        ui.spacing_mut()
                                                                            .item_spacing
                                                                            .x = 4.0_f32;
                                                                        // Right side of egui::Sides is RTL: add rightmost item first.
                                                                        if let Some(n) = file.bytes
                                                                        {
                                                                            ui.add(
                                                                                egui::Label::new(
                                                                                    RichText::new(
                                                                                        size(n),
                                                                                    )
                                                                                    .monospace()
                                                                                    .size(10.5_f32)
                                                                                    .color(
                                                                                        colors
                                                                                            .muted,
                                                                                    ),
                                                                                )
                                                                                .selectable(false),
                                                                            );
                                                                        }
                                                                        if !file
                                                                            .qualifications
                                                                            .is_empty()
                                                                        {
                                                                            file_tag_pill(
                                                                                ui,
                                                                                "QUAL",
                                                                                theme::ACCENT,
                                                                                "",
                                                                            );
                                                                        }
                                                                        if let Some(author) =
                                                                            distinct_author
                                                                        {
                                                                            let short_author =
                                                                                widgets::short_text(
                                                                                    self.label(
                                                                                        author,
                                                                                    ),
                                                                                    12,
                                                                                );
                                                                            ui.add(
                                                                                egui::Label::new(
                                                                                    RichText::new(
                                                                                        short_author,
                                                                                    )
                                                                                    .size(10.5_f32)
                                                                                    .color(
                                                                                        colors
                                                                                            .ink_on(
                                                                                                self.color(
                                                                                                    author,
                                                                                                ),
                                                                                                fill,
                                                                                            ),
                                                                                    ),
                                                                                )
                                                                                .selectable(false),
                                                                            );
                                                                        }
                                                                    },
                                                                );
                                                            if flattened && !dir.is_empty() {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(format!(
                                                                            "{dir}/"
                                                                        ))
                                                                        .size(10.5_f32)
                                                                        .color(colors.muted),
                                                                    )
                                                                    .truncate()
                                                                    .selectable(false),
                                                                );
                                                            }
                                                        } else {
                                                            ui.horizontal(|ui| {
                                                                ui.spacing_mut().item_spacing.x =
                                                                    6.0_f32;
                                                                file_tag_pill(
                                                                    ui, tag.label, tag.color, "",
                                                                );
                                                                let name_cap =
                                                                    ui.available_width();
                                                                theme::filename_label(
                                                                    ui,
                                                                    basename,
                                                                    name_cap,
                                                                    |s| {
                                                                        design::semibold(
                                                                            s, 12.5_f32,
                                                                        )
                                                                        .color(colors.text)
                                                                    },
                                                                );
                                                            });
                                                            if flattened && !dir.is_empty() {
                                                                let dir_label = format!("{dir}/");
                                                                let dir_cap = ui.available_width();
                                                                theme::filename_label(
                                                                    ui,
                                                                    &dir_label,
                                                                    dir_cap,
                                                                    |s| {
                                                                        RichText::new(s)
                                                                            .size(10.5_f32)
                                                                            .color(colors.muted)
                                                                    },
                                                                );
                                                            }
                                                            ui.horizontal(|ui| {
                                                                ui.spacing_mut().item_spacing.x =
                                                                    5.0_f32;
                                                                if let Some(n) = file.bytes {
                                                                    ui.label(
                                                                        RichText::new(size(n))
                                                                            .size(11.0_f32)
                                                                            .color(colors.muted),
                                                                    );
                                                                }
                                                                if let Some(rev) =
                                                                    revision(&file.reference)
                                                                {
                                                                    ui.label(
                                                                        RichText::new(format!(
                                                                            "v{rev}"
                                                                        ))
                                                                        .size(11.0_f32)
                                                                        .color(colors.muted),
                                                                    );
                                                                }
                                                                if !file.qualifications.is_empty() {
                                                                    file_tag_pill(
                                                                        ui,
                                                                        "QUAL",
                                                                        theme::ACCENT,
                                                                        "",
                                                                    );
                                                                }
                                                                if let Some(author) = &file.author {
                                                                    if ui.available_width()
                                                                        >= 34.0_f32
                                                                    {
                                                                        ui.with_layout(
                                                                            egui::Layout::right_to_left(
                                                                                egui::Align::Center,
                                                                            ),
                                                                            |ui| {
                                                                                ui.add(
                                                                                    egui::Label::new(
                                                                                        RichText::new(
                                                                                            self.label(
                                                                                                author,
                                                                                            ),
                                                                                        )
                                                                                        .size(
                                                                                            11.0_f32,
                                                                                        )
                                                                                        .color(
                                                                                            colors
                                                                                                .ink(
                                                                                                    self.color(
                                                                                                        author,
                                                                                                    ),
                                                                                                ),
                                                                                        ),
                                                                                    )
                                                                                    .truncate(),
                                                                                );
                                                                            },
                                                                        );
                                                                    }
                                                                }
                                                            });
                                                        }
                                                    })
                                                    .response
                                            },
                                        )
                                        .inner
                                        .interact(egui::Sense::click())
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_ui(|ui| {
                                            let mut hover =
                                                format!("{}\n{}", file.path, file.reference);
                                            hover.push_str(&format!("\n{}", file.format.label));
                                            if let Some(n) = file.bytes {
                                                hover.push_str(&format!(" · {}", size(n)));
                                            }
                                            if let Some(author) = &file.author {
                                                hover.push_str(&format!(
                                                    "\nAuthor: {}",
                                                    self.label(author)
                                                ));
                                            }
                                            if !file.qualifications.is_empty() {
                                                hover.push_str(if file.qualifications.len() == 1 {
                                                    "\n\nQualification:"
                                                } else {
                                                    "\n\nQualifications:"
                                                });
                                                for q in &file.qualifications {
                                                    hover.push_str("\n• ");
                                                    hover.push_str(q);
                                                }
                                            }
                                            ui.label(hover);
                                        });
                                    if selected {
                                        paint_left_stripe(
                                            ui,
                                            resp.rect,
                                            2.0_f32,
                                            2.5_f32,
                                            4.0_f32,
                                            colors.accent,
                                        );
                                        if scroll_selected_into_view {
                                            resp.scroll_to_me(Some(egui::Align::Center));
                                        }
                                    }
                                    if resp.clicked() {
                                        select_index = Some(index);
                                    }
                                }
                            }
                        }
                    });
                });
                if selection_changed {
                    self.delivery_desk.explorer_scrolled_selection =
                        Some((p.reference.clone(), self.delivery_desk.selected));
                }
                if let Some(dir) = open_folder_name {
                    self.delivery_desk.explorer_folders.directory = dir;
                }
                if let Some(index) = select_index {
                    self.delivery_desk.selected = index;
                    self.delivery_desk.document_trail.clear();
                }
            }
        });
        if compact_pane && ui.available_height() >= 170.0_f32 {
            ui.add_space(2.0_f32);
            let focus_file = p.files.get(self.delivery_desk.selected);
            self.render_package_snapshot(
                ui,
                p,
                header,
                focus_file,
                "explorer-package-snapshot",
                true,
            );
        }
    }

    fn render_package_snapshot(
        &mut self,
        ui: &mut Ui,
        p: &Package,
        header: Option<&DeliveryHeaderSignals>,
        focus_file: Option<&File>,
        id_tag: &str,
        below_explorer: bool,
    ) {
        let colors = theme::palette(ui);
        let mut snapshot_jump: Option<DrawerPane> = None;
        let use_text = s(&p.body, "supported_use").trim();
        let open_items: Vec<&str> = strings(&p.body["remaining"]).collect();
        let latest_detail = self
            .cached_active_check_tally(&p.reference)
            .latest_detail
            .clone();
        let brief_drift_owned;
        let brief_drift = match header {
            Some(h) => h.brief_drift.as_deref(),
            None => {
                brief_drift_owned = self.brief_drift_warning(&p.reference);
                brief_drift_owned.as_deref()
            }
        };
        let (retired_prior, retired_details) = match header {
            Some(h) => (h.retired_prior_passes, Arc::clone(&h.retired_prior_details)),
            None => self.retired_prior_peer_passes(p),
        };
        let brief_rev = p
            .briefs
            .last()
            .and_then(|&idx| self.records("work").get(idx))
            .and_then(|rec| {
                let handle = inbox::handle(rec);
                revision(&handle).map(str::to_owned)
            });
        let file_qualifications: Vec<(Option<&str>, &str)> = if p.files.len() == 1 {
            focus_file
                .into_iter()
                .flat_map(|f| f.qualifications.iter().map(|q| (None, q.as_str())))
                .collect()
        } else {
            p.files
                .iter()
                .flat_map(|f| {
                    let (_, base) = ai_personas::library_folders::split(&f.path);
                    f.qualifications
                        .iter()
                        .map(move |q| (Some(base), q.as_str()))
                })
                .collect()
        };
        let qualified_file_count = p
            .files
            .iter()
            .filter(|f| !f.qualifications.is_empty())
            .count();
        let primary_qual: Option<(Option<&str>, &str)> = focus_file
            .and_then(|f| {
                f.qualifications.first().map(|q| {
                    let name = (p.files.len() > 1)
                        .then(|| ai_personas::library_folders::split(&f.path).1);
                    (name, q.as_str())
                })
            })
            .or_else(|| file_qualifications.first().copied());
        let snap_body_col = if ui.visuals().dark_mode {
            Color32::from_rgb(0xD6, 0xDA, 0xE0)
        } else {
            colors.text
        };
        let digest_opt = focus_file
            .and_then(|f| f.digest.as_deref())
            .or(p.digest.as_deref());
        let has_digest_row = digest_opt.is_some() || brief_rev.is_some();
        let outer_h = ui.available_height().max(120.0_f32);
        let compact_budget = below_explorer || outer_h < 380.0_f32;
        let pad_y: i8 = 8;
        // Deduct frame vertical inner_margin (2 * pad_y) and 1px top/bottom border (2px)
        // so the closed rounded bottom border aligns flush with the right preview pane.
        let inner_h = (outer_h - (pad_y as f32) * 2.0_f32 - 2.0_f32).max(80.0_f32);
        let footer_h = if has_digest_row { 46.0_f32 } else { 27.0_f32 };

        egui::Frame::new()
            .fill(colors.panel)
            .stroke(Stroke::new(1.0_f32, colors.border))
            .corner_radius(7)
            .inner_margin(egui::Margin::symmetric(10, pad_y))
            .show(ui, |ui| {
                let inner_top = ui.cursor().top();
                let inner_w = ui.available_width().max(1.0_f32);
                ui.set_width(inner_w);
                ui.set_min_height(inner_h);
                ui.set_max_height(inner_h);
                ui.spacing_mut().item_spacing.y = 3.0_f32;
                ui.spacing_mut().interact_size.y = 16.0_f32;

                eyebrow(ui, "PACKAGE SNAPSHOT");
                ui.add_space(2.0_f32);

                let scroll_max_h =
                    (inner_top + inner_h - ui.cursor().top() - footer_h).max(48.0_f32);
                let prev_clip_margin = ui.visuals().clip_rect_margin;
                ui.visuals_mut().clip_rect_margin = 0.0_f32;
                let scroll_out = egui::ScrollArea::vertical()
                    .id_salt((id_tag, &p.reference))
                    .max_height(scroll_max_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width().max(1.0_f32));
                        ui.spacing_mut().item_spacing.y = 3.0_f32;
                        ui.spacing_mut().interact_size.y = 18.0_f32;

                        if let Some(drift_msg) = brief_drift {
                            let wash = colors.wash(theme::ACCENT);
                            let ink = colors.ink_on(theme::ACCENT, wash);
                            egui::Frame::new()
                                .fill(wash)
                                .stroke(Stroke::new(0.85_f32, colors.border_for(theme::ACCENT)))
                                .corner_radius(5)
                                .inner_margin(egui::Margin::symmetric(8, 4))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(format!("! {drift_msg}"), 11.0_f32)
                                                .color(ink),
                                        )
                                        .wrap(),
                                    );
                                });
                            ui.add_space(3.0_f32);
                        }

                        if retired_prior > 0 {
                            let wash = colors.wash(theme::ACCENT);
                            let ink = colors.ink_on(theme::ACCENT, wash);
                            egui::Frame::new()
                                .fill(wash)
                                .stroke(Stroke::new(0.85_f32, colors.border_for(theme::ACCENT)))
                                .corner_radius(5)
                                .inner_margin(egui::Margin::symmetric(8, 4))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(
                                                format!(
                                                    "! {} prior-edition peer {} retired after file edit",
                                                    retired_prior,
                                                    if retired_prior == 1 { "pass" } else { "passes" }
                                                ),
                                                11.0_f32,
                                            )
                                            .color(ink),
                                        )
                                        .wrap(),
                                    );
                                    if let Some(first) = retired_details.first() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(first)
                                                    .size(10.5_f32)
                                                    .color(colors.text),
                                            )
                                            .wrap(),
                                        );
                                    }
                                });
                            ui.add_space(3.0_f32);
                        }

                        // Supported Use (compact 3-line / ~165-char summary below explorer; full text in tooltip & Use tab)
                        ui.label(
                            design::semibold(
                                "Supported use",
                                if compact_budget { 11.0_f32 } else { 11.5_f32 },
                            )
                            .color(colors.muted),
                        );
                        if use_text.is_empty() {
                            ui.label(
                                RichText::new("No supported use recorded.")
                                    .size(if compact_budget { 11.5_f32 } else { 12.0_f32 })
                                    .color(colors.muted),
                            );
                        } else {
                            let max_chars = if compact_budget { 165 } else { 480 };
                            let use_clipped = use_text.chars().count() > max_chars;
                            let excerpt = if compact_budget || use_clipped {
                                widgets::short_text(use_text, max_chars)
                            } else {
                                use_text.to_owned()
                            };
                            let use_resp = ui.add(
                                egui::Label::new(
                                    RichText::new(excerpt)
                                        .size(if compact_budget { 11.5_f32 } else { 12.0_f32 })
                                        .color(snap_body_col),
                                )
                                .wrap(),
                            );
                            if use_clipped {
                                use_resp.on_hover_text(use_text);
                                if !compact_budget
                                    && ui
                                        .link(
                                            RichText::new("Read full use & limits →")
                                                .size(11.0_f32),
                                        )
                                        .clicked()
                                {
                                    snapshot_jump = Some(DrawerPane::UseAndLimits);
                                }
                            }
                        }

                        // Per-file qualifications (compact 1-line header + [N qualified] pill + 1-line summary below explorer)
                        if !file_qualifications.is_empty() {
                            ui.add_space(if compact_budget { 4.0_f32 } else { 7.0_f32 });
                            design::divider_h(ui);
                            ui.add_space(if compact_budget { 3.0_f32 } else { 5.0_f32 });
                            if compact_budget {
                                let qual_pill = format!(
                                    "{} qualified",
                                    if p.files.len() > 1 {
                                        qualified_file_count
                                    } else {
                                        file_qualifications.len()
                                    }
                                );
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    ui.label(
                                        design::semibold("File qualifications", 11.0_f32)
                                            .color(colors.muted),
                                    );
                                    status_pill(
                                        ui,
                                        &qual_pill,
                                        theme::ACCENT,
                                        "Recorded limitations or scope notes attached to issued file revisions",
                                    );
                                });
                                if let Some((lead_name, lead_q)) = primary_qual {
                                    let lead_text = match lead_name {
                                        Some(name) => format!("{name}: {lead_q}"),
                                        None => lead_q.to_owned(),
                                    };
                                    let other_count = file_qualifications.len().saturating_sub(1);
                                    let format_qual_hover = || {
                                        let mut out = String::from("File qualifications:");
                                        for (basename, q) in &file_qualifications {
                                            out.push_str("\n• ");
                                            if let Some(name) = basename {
                                                out.push_str(name);
                                                out.push_str(": ");
                                            }
                                            out.push_str(q);
                                        }
                                        out
                                    };
                                    let (lead_resp, more_resp) = egui::Sides::new()
                                        .height(16.0_f32)
                                        .shrink_left()
                                        .spacing(4.0_f32)
                                        .show(
                                            ui,
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&lead_text)
                                                            .size(11.0_f32)
                                                            .color(snap_body_col),
                                                    )
                                                    .truncate()
                                                    .selectable(false),
                                                )
                                            },
                                            |ui| {
                                                if other_count > 0 {
                                                    Some(ui.add(
                                                        egui::Label::new(
                                                            RichText::new(format!(
                                                                "· +{other_count} more"
                                                            ))
                                                            .size(10.5_f32)
                                                            .color(colors.muted),
                                                        )
                                                        .selectable(false),
                                                    ))
                                                } else {
                                                    None
                                                }
                                            },
                                        );
                                    lead_resp.on_hover_ui(|ui| {
                                        ui.label(format_qual_hover());
                                    });
                                    if let Some(mr) = more_resp {
                                        mr.on_hover_ui(|ui| {
                                            ui.label(format_qual_hover());
                                        });
                                    }
                                }
                            } else {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    ui.label(
                                        design::semibold("File qualifications", 11.5_f32)
                                            .color(colors.muted),
                                    );
                                    status_pill(
                                        ui,
                                        &counted(
                                            file_qualifications.len() as u64,
                                            "qualification",
                                            "qualifications",
                                        ),
                                        theme::ACCENT,
                                        if p.files.len() == 1 {
                                            "Recorded limitations or scope notes attached to this file revision"
                                        } else {
                                            "Recorded limitations or scope notes attached to issued file revisions"
                                        },
                                    );
                                });
                                ui.add_space(2.0_f32);
                                for (basename, q) in &file_qualifications {
                                    let line = match basename {
                                        Some(name) => format!("• {name}: {q}"),
                                        None => format!("• {q}"),
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(line)
                                                .size(11.5_f32)
                                                .color(snap_body_col),
                                        )
                                        .wrap(),
                                    );
                                }
                            }
                        }

                        ui.add_space(if compact_budget { 4.0_f32 } else { 7.0_f32 });
                        design::divider_h(ui);
                        ui.add_space(if compact_budget { 3.0_f32 } else { 5.0_f32 });

                        // Open caveats: compact amber strip above the fold below explorer; full bullets when spacious
                        if compact_budget {
                            if open_items.is_empty() {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    ui.label(
                                        design::semibold("Open caveats", 11.0_f32)
                                            .color(colors.muted),
                                    );
                                    status_pill(
                                        ui,
                                        "None recorded",
                                        TEAL,
                                        "No open caveats declared by the issuer at release",
                                    );
                                });
                            } else {
                                let dark = ui.visuals().dark_mode;
                                let wash = widgets::dual_wash(colors, dark, theme::ACCENT);
                                let ink = colors.ink_on(theme::ACCENT, wash);
                                let border = widgets::dual_border(colors, dark, theme::ACCENT);
                                let count_lbl =
                                    counted(open_items.len() as u64, "caveat", "caveats");
                                let excerpt_limit = if open_items.len() > 1 { 54 } else { 68 };
                                let first_excerpt =
                                    widgets::short_text(open_items[0], excerpt_limit);
                                let strip_text = if open_items.len() > 1 {
                                    format!(
                                        "! {count_lbl} · {first_excerpt} (+{} more)",
                                        open_items.len() - 1
                                    )
                                } else {
                                    format!("! {count_lbl} · {first_excerpt}")
                                };
                                let caveat_resp = egui::Frame::new()
                                    .fill(wash)
                                    .stroke(Stroke::new(0.85_f32, border))
                                    .corner_radius(5)
                                    .inner_margin(egui::Margin::symmetric(7, 4))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.add(
                                            egui::Label::new(
                                                design::semibold(strip_text, 11.0_f32).color(ink),
                                            )
                                            .wrap()
                                            .selectable(false),
                                        );
                                    })
                                    .response
                                    .interact(egui::Sense::click())
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_ui(|ui| {
                                        let mut tip = String::from(
                                            "Open caveats (click to inspect in Use & limits):",
                                        );
                                        for item in &open_items {
                                            tip.push_str("\n• ");
                                            tip.push_str(item);
                                        }
                                        ui.label(tip);
                                    });
                                if caveat_resp.clicked() {
                                    snapshot_jump = Some(DrawerPane::UseAndLimits);
                                }
                            }
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                ui.label(
                                    design::semibold("Open caveats", 11.5_f32).color(colors.muted),
                                );
                                if open_items.is_empty() {
                                    status_pill(
                                        ui,
                                        "None recorded at issue",
                                        TEAL,
                                        "No open caveats declared by the issuer at release",
                                    );
                                } else if status_pill_button(
                                    ui,
                                    &format!("! {} open", open_items.len()),
                                    theme::ACCENT,
                                    false,
                                    "Inspect all open items in Use & limits",
                                ) {
                                    snapshot_jump = Some(DrawerPane::UseAndLimits);
                                }
                            });
                            if !open_items.is_empty() {
                                ui.add_space(2.0_f32);
                                for item in open_items.iter().take(3) {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("• {item}"))
                                                .size(11.5_f32)
                                                .color(snap_body_col),
                                        )
                                        .wrap(),
                                    );
                                }
                                if open_items.len() > 3
                                    && ui
                                        .link(
                                            RichText::new(format!(
                                                "+{} more in Use & limits →",
                                                open_items.len() - 3
                                            ))
                                            .size(11.0_f32),
                                        )
                                        .clicked()
                                {
                                    snapshot_jump = Some(DrawerPane::UseAndLimits);
                                }
                            }
                        }

                        if let Some(detail) = &latest_detail {
                            if !detail.is_empty() {
                                ui.add_space(4.0_f32);
                                if compact_budget {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(widgets::short_text(detail, 80))
                                                .size(10.5_f32)
                                                .color(colors.muted),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(detail);
                                } else {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(widgets::short_text(detail, 140))
                                                .size(11.5_f32)
                                                .color(colors.text),
                                        )
                                        .wrap(),
                                    );
                                }
                            }
                        }
                    });
                ui.visuals_mut().clip_rect_margin = prev_clip_margin;

                // Guarded 24px 2-stop bottom fade when content overflows inside ScrollArea
                let overflows_bottom =
                    scroll_out.content_size.y > scroll_out.inner_rect.height() + 2.0_f32
                        && scroll_out.state.offset.y + scroll_out.inner_rect.height()
                            < scroll_out.content_size.y - 2.0_f32;
                let vp = scroll_out.inner_rect;
                if overflows_bottom && vp.is_finite() && vp.is_positive() {
                    let clip = ui.clip_rect().intersect(vp);
                    if clip.is_finite() && clip.is_positive() {
                        let fade_h = 24.0_f32.min(vp.height() * 0.4_f32);
                        let fade_rect = egui::Rect::from_min_max(
                            egui::pos2(vp.left(), vp.bottom() - fade_h),
                            vp.right_bottom(),
                        );
                        if fade_rect.is_finite() && fade_rect.is_positive() {
                            let bg = colors.panel;
                            let top_c =
                                Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), 0);
                            let bot_c =
                                Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), 255);
                            let mut mesh = egui::Mesh::default();
                            mesh.colored_vertex(fade_rect.left_top(), top_c);
                            mesh.colored_vertex(fade_rect.right_top(), top_c);
                            mesh.colored_vertex(fade_rect.right_bottom(), bot_c);
                            mesh.colored_vertex(fade_rect.left_bottom(), bot_c);
                            mesh.add_triangle(0, 1, 2);
                            mesh.add_triangle(0, 2, 3);
                            ui.painter().with_clip_rect(clip).add(mesh);
                        }
                    }
                }

                // Pinned Integrity (SHA-256) & Quick Drawer Links visibly above the closed bottom border
                design::divider_h(ui);
                if has_digest_row {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        if let Some(digest) = digest_opt {
                            let short_hash = digest.strip_prefix("sha256:").unwrap_or(digest);
                            let preview = if short_hash.len() > 12 {
                                format!("sha256:{}…", &short_hash[..12])
                            } else {
                                format!("sha256:{short_hash}")
                            };
                            if ui
                                .add(
                                    egui::Label::new(
                                        RichText::new(preview)
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(colors.ink(TEAL)),
                                    )
                                    .sense(egui::Sense::click()),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!("Click to copy full digest:\n{digest}"))
                                .clicked()
                            {
                                ui.ctx().copy_text(digest.to_owned());
                            }
                        }
                        if let Some(rev) = &brief_rev {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("· Brief r{rev}"))
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(colors.muted),
                                )
                                .truncate(),
                            );
                        }
                    });
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0_f32;
                    if ui
                        .link(RichText::new("Checks →").size(10.5_f32))
                        .clicked()
                    {
                        snapshot_jump = Some(DrawerPane::ChecksAndReviews);
                    }
                    if ui
                        .link(RichText::new("Use & limits →").size(10.5_f32))
                        .clicked()
                    {
                        snapshot_jump = Some(DrawerPane::UseAndLimits);
                    }
                    if ui
                        .link(RichText::new("Provenance →").size(10.5_f32))
                        .clicked()
                    {
                        snapshot_jump = Some(DrawerPane::Provenance);
                    }
                });
            });
        if let Some(pane) = snapshot_jump {
            self.delivery_desk.drawer_pane = pane;
            match pane {
                DrawerPane::ChecksAndReviews => {
                    self.delivery_desk.detail_tab = DetailTab::ChecksAndReviews;
                }
                DrawerPane::UseAndLimits => {
                    self.delivery_desk.detail_tab = DetailTab::UseAndLimits;
                }
                DrawerPane::Provenance => {
                    self.delivery_desk.detail_tab = DetailTab::Provenance;
                }
                DrawerPane::Files => {}
            }
        }
    }

    fn apply_drawer_jump(&mut self, jump: Option<Jump>) {
        match jump {
            Some(Jump::UseAndLimits) => {
                self.delivery_desk.folio_drawer_open = true;
                self.delivery_desk.drawer_pane = DrawerPane::UseAndLimits;
                self.delivery_desk.detail_tab = DetailTab::UseAndLimits;
            }
            Some(Jump::Updates) => {
                self.delivery_desk.folio_drawer_open = true;
                self.delivery_desk.drawer_pane = DrawerPane::ChecksAndReviews;
                self.delivery_desk.detail_tab = DetailTab::ChecksAndReviews;
            }
            Some(Jump::Files) => {
                self.delivery_desk.folio_drawer_open = true;
                self.delivery_desk.drawer_pane = DrawerPane::Provenance;
                self.delivery_desk.detail_tab = DetailTab::Provenance;
            }
            None => {}
        }
    }

    fn package_preview(
        &mut self,
        ui: &mut Ui,
        p: &Package,
        wide_split: bool,
        pane_height: Option<f32>,
    ) {
        enum Action {
            Open,
            History,
            Print(egui::Id),
            Save,
            SaveEntry(ZipFile),
            SaveViewed(artifacts::ViewedMember),
            InspectEntry(artifacts::MemberTarget),
            FollowDocumentPath(String, String),
            BackToDocument(usize),
            Measure(Option<String>),
            Overlay,
            Origins,
            CompareZips,
        }
        let desk = &mut self.delivery_desk;
        let status = &self.snapshot.status;
        let colors = theme::palette(ui);
        let has_any_zip = p.files.iter().any(|f| f.format.archive());
        let mut action = None;

        let response = egui::Frame::new()
            .fill(colors.panel)
            .stroke(Stroke::new(1.0_f32, colors.border))
            .inner_margin(egui::Margin::ZERO)
            .corner_radius(if wide_split { 6 } else { 8 })
            .show(ui, |ui| {
                let inner_top = ui.cursor().top();
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0_f32;
                let frame_inner_h = pane_height.map(|h| (h - 2.0_f32).max(200.0_f32));
                if let Some(h) = frame_inner_h {
                    ui.set_min_height(h);
                    ui.set_max_height(h);
                }
                desk.selected = desk.selected.min(p.files.len().saturating_sub(1));
                // Sync preview worker before drawing header so verified provenance, PDF detection & CAM probe are live.
                desk.inline.sync_and_poll(
                    ui,
                    &self.root,
                    &p.reference,
                    &p.files[desk.selected],
                    Some(Arc::clone(&p.paths)),
                );
                let has_cam = desk.inline.archive_has_cam(&p.files[desk.selected]);

                let back_index = match desk.document_trail.last() {
                    Some((from, to)) if *to == p.files[desk.selected].reference => {
                        p.by_reference.get(from).copied()
                    }
                    _ => {
                        desk.document_trail.clear();
                        None
                    }
                };
                let back_hover = back_index.map(|i| format!("Back to {}", p.files[i].path));

                // Unified 32px File Bar:
                // [☰] [TAG] path · ‹ 1/N › | [✓ Verified] [Save…] [···]
                let mut prev_clicked = false;
                let mut next_clicked = false;
                let mut picked_file: Option<usize> = None;
                let mut back_clicked: Option<usize> = None;
                let mut toggle_drawer = false;
                let drawer_open_now = desk.folio_drawer_open;
                let selected_idx = desk.selected;
                let file_count = p.files.len();
                let cur = &p.files[selected_idx];
                let tag = cur.tag;
                let detected_pdf = desk.inline.detected_pdf(&cur.reference);
                let format_label = if detected_pdf {
                    "PDF document"
                } else {
                    cur.format.label.as_str()
                };
                let author_label = cur.author.as_deref().map(|a| persona_label(status, a));
                let mut path_hover = format!("{}\n{}", cur.path, format_label);
                if let Some(rev) = revision(&cur.reference) {
                    path_hover.push_str(&format!(" · Rev {rev}"));
                }
                if let Some(n) = cur.bytes {
                    path_hover.push_str(&format!(" · {}", size(n)));
                }
                if let Some(author) = &author_label {
                    path_hover.push_str(&format!("\nAuthor: {author}"));
                }
                path_hover.push_str(&format!("\n{}", cur.reference));

                let viewed_member = desk.inline.viewed_member();
                let selected_zip = desk.inline.selected_member().cloned();
                let inside_archive = !matches!(&viewed_member, Ok(None));
                let counter = format!("{}/{}", selected_idx + 1, file_count);

                let bar_resp = egui::Frame::new()
                    .fill(colors.header)
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().interact_size.y = 22.0_f32;
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        egui::Sides::new().height(24.0_f32).shrink_left().show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                if wide_split
                                    && paint_drawer_toggle_button(
                                        ui,
                                        drawer_open_now,
                                        if drawer_open_now {
                                            "Hide folio drawer (Ctrl+B)"
                                        } else {
                                            "Show folio drawer (Ctrl+B)"
                                        },
                                    )
                                {
                                    toggle_drawer = true;
                                }
                                if let (Some(idx), Some(tip)) = (back_index, &back_hover) {
                                    if ui
                                        .small_button("←")
                                        .on_hover_text(tip)
                                        .clicked()
                                    {
                                        back_clicked = Some(idx);
                                    }
                                }
                                file_tag_pill(ui, tag.label, tag.color, format_label);
                                let counter_reserve = if file_count > 1 {
                                    let counter_w = egui::WidgetText::from(
                                        RichText::new(&counter).monospace().size(11.0_f32),
                                    )
                                    .into_galley(
                                        ui,
                                        Some(egui::TextWrapMode::Extend),
                                        f32::INFINITY,
                                        egui::TextStyle::Small,
                                    )
                                    .size()
                                    .x;
                                    // `·` + `‹` (18px) + counter + `›` (18px) + inter-item gaps
                                    counter_w + 68.0_f32
                                } else {
                                    0.0_f32
                                };
                                if !wide_split && file_count > 1 {
                                    let btn_cap =
                                        (ui.available_width() - counter_reserve - 26.0_f32)
                                            .max(48.0_f32);
                                    let fitted = theme::elide_filename_to_width(
                                        ui,
                                        &cur.path,
                                        btn_cap,
                                        |s| design::semibold(s, 12.0_f32).color(colors.text),
                                    );
                                    let picker = ui.menu_button(
                                        design::semibold(format!("{fitted} ▾"), 12.0_f32)
                                            .color(colors.text),
                                        |ui| {
                                            ui.set_min_width(240.0_f32);
                                            egui::ScrollArea::vertical()
                                                .id_salt(("issued-file-menu", &p.reference))
                                                .max_height(260.0_f32)
                                                .show(ui, |ui| {
                                                    for (i, f) in p.files.iter().enumerate() {
                                                        if ui
                                                            .selectable_label(
                                                                i == selected_idx,
                                                                &f.path,
                                                            )
                                                            .on_hover_text(&f.reference)
                                                            .clicked()
                                                        {
                                                            picked_file = Some(i);
                                                            ui.close();
                                                        }
                                                    }
                                                });
                                        },
                                    );
                                    picker.response.on_hover_text(&path_hover);
                                } else {
                                    let name_cap =
                                        (ui.available_width() - counter_reserve).max(48.0_f32);
                                    theme::filename_label(ui, &cur.path, name_cap, |s| {
                                        design::semibold(s, 12.5_f32).color(colors.text)
                                    })
                                    .on_hover_text(&path_hover);
                                }
                                if file_count > 1 {
                                    ui.label(
                                        RichText::new("·").small().color(colors.muted),
                                    );
                                    if ui
                                        .add_enabled(
                                            selected_idx > 0,
                                            egui::Button::new("‹")
                                                .min_size(egui::vec2(18.0_f32, 20.0_f32))
                                                .small(),
                                        )
                                        .on_hover_text("Previous file")
                                        .clicked()
                                    {
                                        prev_clicked = true;
                                    }
                                    ui.label(
                                        RichText::new(&counter)
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(colors.muted),
                                    );
                                    if ui
                                        .add_enabled(
                                            selected_idx + 1 < file_count,
                                            egui::Button::new("›")
                                                .min_size(egui::vec2(18.0_f32, 20.0_f32))
                                                .small(),
                                        )
                                        .on_hover_text("Next file")
                                        .clicked()
                                    {
                                        next_clicked = true;
                                    }
                                }
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                // Right side of egui::Sides is RTL: add rightmost item first.
                                let more_resp = ui.menu_button(
                                    design::semibold("···", 12.0_f32).color(colors.text),
                                    |ui| {
                                        ui.set_min_width(216.0_f32);
                                        // File metadata summary inside menu
                                        let mut meta_parts = vec![format_label.to_owned()];
                                        if let Some(rev) = revision(&cur.reference) {
                                            meta_parts.push(format!("Rev {rev}"));
                                        }
                                        if let Some(n) = cur.bytes {
                                            meta_parts.push(size(n));
                                        }
                                        ui.label(
                                            RichText::new(meta_parts.join(" · "))
                                                .small()
                                                .color(colors.muted),
                                        );
                                        if let Some(author) = &author_label {
                                            ui.label(
                                                RichText::new(format!("Author: {author}"))
                                                    .small()
                                                    .color(colors.muted),
                                            );
                                        }
                                        ui.separator();

                                        // Context-aware archive/member actions
                                        if let Ok(Some(entry)) = &viewed_member {
                                            if ui
                                                .button("Inspect member ↗")
                                                .on_hover_text(entry.name())
                                                .clicked()
                                            {
                                                action = Some(Action::InspectEntry(
                                                    artifacts::MemberTarget::Viewed(entry.clone()),
                                                ));
                                                ui.close();
                                            }
                                            if ui
                                                .button("Save member…")
                                                .on_hover_text(entry.name())
                                                .clicked()
                                            {
                                                action = Some(Action::SaveViewed(entry.clone()));
                                                ui.close();
                                            }
                                            ui.separator();
                                        } else if let Some(entry) = &selected_zip {
                                            if entry.path.to_ascii_lowercase().ends_with(".stl")
                                                && ui
                                                    .button("Measure mesh…")
                                                    .on_hover_text(
                                                        "Measure this STL at its original path in the issued ZIP",
                                                    )
                                                    .clicked()
                                            {
                                                action =
                                                    Some(Action::Measure(Some(entry.path.clone())));
                                                ui.close();
                                            }
                                            if ui.button("Inspect selected file ↗").clicked() {
                                                action = Some(Action::InspectEntry(
                                                    artifacts::MemberTarget::Zip(
                                                        entry.index,
                                                        entry.path.clone(),
                                                    ),
                                                ));
                                                ui.close();
                                            }
                                            if ui
                                                .add_enabled(
                                                    cur.digest.is_some(),
                                                    egui::Button::new("Save selected file…"),
                                                )
                                                .on_hover_text(format!(
                                                    "Save {} from the issued ZIP",
                                                    entry.path
                                                ))
                                                .clicked()
                                            {
                                                action = Some(Action::SaveEntry(entry.clone()));
                                                ui.close();
                                            }
                                            ui.separator();
                                        } else if cur.path.to_ascii_lowercase().ends_with(".stl")
                                            && ui.button("Measure mesh…").clicked()
                                        {
                                            action = Some(Action::Measure(None));
                                            ui.close();
                                        }

                                        let open_lbl = if inside_archive {
                                            "Open original archive ↗"
                                        } else if selected_zip.is_some() {
                                            "Open full ZIP ↗"
                                        } else {
                                            "Open full file ↗"
                                        };
                                        if ui
                                            .button(open_lbl)
                                            .on_hover_text(format!("{}\n{}", cur.path, cur.reference))
                                            .clicked()
                                        {
                                            action = Some(Action::Open);
                                            ui.close();
                                        }
                                        if ui
                                            .button("File history…")
                                            .on_hover_text(&cur.reference)
                                            .clicked()
                                        {
                                            action = Some(Action::History);
                                            ui.close();
                                        }
                                        if has_cam
                                            && ui
                                                .button("Overlay CAM layers…")
                                                .on_hover_text(
                                                    "Overlay Gerber and Excellon drill layers from this issued ZIP. Nothing is uploaded.",
                                                )
                                                .clicked()
                                        {
                                            action = Some(Action::Overlay);
                                            ui.close();
                                        }
                                        if cur.format.html() && !detected_pdf {
                                            let print = ui
                                                .add_enabled(
                                                    cur.digest.is_some(),
                                                    egui::Button::new("Print preview…"),
                                                )
                                                .on_hover_text(
                                                    "Lay out this issued HTML and its package files for printing",
                                                );
                                            if print.clicked() {
                                                action = Some(Action::Print(print.id));
                                                ui.close();
                                            }
                                        }
                                        if cur.digest.is_some() && (inside_archive || selected_zip.is_some()) {
                                            let archive_save_lbl = if cur.format.archive() {
                                                "Save this ZIP unchanged…"
                                            } else {
                                                "Save original archive…"
                                            };
                                            if ui
                                                .button(archive_save_lbl)
                                                .on_hover_text(format!(
                                                    "Save {} from this delivery",
                                                    cur.path
                                                ))
                                                .clicked()
                                            {
                                                action = Some(Action::Save);
                                                ui.close();
                                            }
                                        }
                                        if has_any_zip || !p.files.is_empty() {
                                            ui.separator();
                                        }
                                        if has_any_zip
                                            && ui
                                                .button("Compare ZIPs…")
                                                .on_hover_text(
                                                    "Compare the file bytes inside two ZIPs from issued editions",
                                                )
                                                .clicked()
                                        {
                                            action = Some(Action::CompareZips);
                                            ui.close();
                                        }
                                        if !p.files.is_empty()
                                            && ui
                                                .button("File origins…")
                                                .on_hover_text(
                                                    "See where files came from and which earlier deliveries share them",
                                                )
                                                .clicked()
                                        {
                                            action = Some(Action::Origins);
                                            ui.close();
                                        }
                                    },
                                );
                                more_resp.response.on_hover_text("File actions & metadata");

                                // Primary inline [Save…] button (context-aware for archive member vs issued file).
                                if let Ok(Some(entry)) = &viewed_member {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("Save…")
                                                    .size(11.5_f32)
                                                    .color(colors.text),
                                            )
                                            .fill(colors.panel)
                                            .stroke(Stroke::new(0.85_f32, colors.border))
                                            .corner_radius(egui::CornerRadius::same(5))
                                            .min_size(egui::vec2(0.0_f32, 20.0_f32))
                                            .small(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(format!("Save member {}", entry.name()))
                                        .clicked()
                                    {
                                        action = Some(Action::SaveViewed(entry.clone()));
                                    }
                                } else if let Some(entry) = &selected_zip {
                                    if ui
                                        .add_enabled(
                                            cur.digest.is_some(),
                                            egui::Button::new(
                                                RichText::new("Save…")
                                                    .size(11.5_f32)
                                                    .color(colors.text),
                                            )
                                            .fill(colors.panel)
                                            .stroke(Stroke::new(0.85_f32, colors.border))
                                            .corner_radius(egui::CornerRadius::same(5))
                                            .min_size(egui::vec2(0.0_f32, 20.0_f32))
                                            .small(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(format!(
                                            "Save {} from the issued ZIP",
                                            entry.path
                                        ))
                                        .clicked()
                                    {
                                        action = Some(Action::SaveEntry(entry.clone()));
                                    }
                                } else {
                                    let save_hover = if cur.format.archive() {
                                        format!("Save {} unchanged from this delivery", cur.path)
                                    } else {
                                        format!("Save {} from this delivery", cur.path)
                                    };
                                    if ui
                                        .add_enabled(
                                            cur.digest.is_some(),
                                            egui::Button::new(
                                                RichText::new("Save…")
                                                    .size(11.5_f32)
                                                    .color(colors.text),
                                            )
                                            .fill(colors.panel)
                                            .stroke(Stroke::new(0.85_f32, colors.border))
                                            .corner_radius(egui::CornerRadius::same(5))
                                            .min_size(egui::vec2(0.0_f32, 20.0_f32))
                                            .small(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(save_hover)
                                        .on_disabled_hover_text(
                                            "This edition’s byte reference is unavailable.",
                                        )
                                        .clicked()
                                    {
                                        action = Some(Action::Save);
                                    }
                                }

                                // Compact clickable [✓ Verified] provenance & qualifications popover.
                                desk.inline.verified_popover_pill(
                                    ui,
                                    cur,
                                    author_label.as_deref(),
                                );

                                if let Err(reason) = &viewed_member {
                                    ui.label(
                                        design::semibold("!", theme::BODY_TEXT)
                                            .color(colors.ink(theme::CORAL)),
                                    )
                                    .on_hover_text(reason.as_str());
                                }
                            },
                        );
                    })
                    .response;
                let line_y = bar_resp.rect.bottom() - 0.5_f32;
                ui.painter().line_segment(
                    [
                        egui::pos2(bar_resp.rect.left(), line_y),
                        egui::pos2(bar_resp.rect.right(), line_y),
                    ],
                    Stroke::new(1.0_f32, colors.hairline),
                );

                if toggle_drawer {
                    desk.folio_drawer_open = !desk.folio_drawer_open;
                }
                if let Some(idx) = back_clicked {
                    action = Some(Action::BackToDocument(idx));
                }
                if let Some(i) = picked_file {
                    desk.selected = i.min(p.files.len().saturating_sub(1));
                    desk.document_trail.clear();
                } else if prev_clicked {
                    desk.selected = desk.selected.saturating_sub(1);
                    desk.document_trail.clear();
                } else if next_clicked {
                    desk.selected = (desk.selected + 1).min(p.files.len().saturating_sub(1));
                    desk.document_trail.clear();
                }

                let file = &p.files[desk.selected];
                let stage_height = frame_inner_h.map(|h| {
                    let frame_bottom = inner_top + h;
                    (frame_bottom - ui.cursor().top() - 2.0_f32).max(180.0_f32)
                });
                if let Some((path, reference)) = desk.inline.show(
                    ui,
                    &self.root,
                    &p.reference,
                    file,
                    stage_height,
                    Some(Arc::clone(&p.paths)),
                ) {
                    action = Some(Action::FollowDocumentPath(path, reference));
                }
            })
            .response;
        if std::mem::take(&mut desk.focus_preview) {
            response.scroll_to_me(Some(egui::Align::Min));
        }
        let file = &p.files[desk.selected];
        match action {
            Some(Action::BackToDocument(index)) => {
                desk.document_trail.pop();
                desk.selected = index;
                desk.focus_preview = true;
                ui.ctx().request_repaint();
            }
            Some(Action::FollowDocumentPath(path, target)) => {
                // Both the path and revision have to match the verified list.
                // The preview worker verifies the target itself before display.
                if let Some(&i) = p
                    .by_reference
                    .get(&target)
                    .filter(|&&i| p.files[i].path == path)
                {
                    if desk.document_trail.len() == 32 {
                        desk.document_trail.remove(0);
                    }
                    desk.document_trail.push((file.reference.clone(), target));
                    desk.selected = i;
                    desk.focus_preview = true;
                    ui.ctx().request_repaint();
                } else {
                    self.error = Some(
                        "This file no longer matches the selected edition. Reopen the delivery."
                            .into(),
                    );
                }
            }
            Some(Action::Overlay) => {
                desk.cam = Some(cam::Window::new(ui.ctx(), &self.root, p, file));
            }
            Some(Action::Origins) => {
                desk.origins = Some(origins::Window::default());
            }
            Some(Action::CompareZips) => {
                self.delivery_desk.compare = Some(compare::Window::new(self, p));
            }
            Some(Action::Measure(member)) => self.mesh_profile.open(
                ui.ctx(), &self.root, &self.operator, &file.reference, s(&p.body, "work"), member, Some(p.reference.clone()),
            ),
            Some(Action::InspectEntry(entry)) => {
                self.open_package_file(ui.ctx(), &p.reference, &file.reference);
                self.preview_member = Some(entry);
            }
            Some(Action::Open) => self.open_package_file(ui.ctx(), &p.reference, &file.reference),
            Some(Action::History) => self.open_file_history(ui.ctx(), &file.reference),
            Some(Action::Print(id)) => self.open_print_preview(
                ui.ctx(), &file.reference, &file.path, Some(p.reference.clone()), Some(id),
            ),
            Some(Action::Save) => {
                if let Some(digest) = &file.digest {
                    self.save_package_member(&p.reference, &file.reference, &file.path, digest, None);
                }
            }
            Some(Action::SaveViewed(entry)) => {
                if let Some(digest) = &file.digest {
                    self.save_viewed_member(file.reference.clone(), Some((p.reference.clone(), file.path.clone())), digest.clone(), entry);
                }
            }
            Some(Action::SaveEntry(entry)) => {
                if let Some(digest) = &file.digest {
                    self.save_package_member(&p.reference, &file.reference, &file.path, digest, Some(entry));
                }
            }
            None => {}
        }
    }

    fn package_manifest(&mut self, ui: &mut Ui, p: &Package) {
        const PAGE: usize = 8;
        let mut open = None;
        let mut print = None;
        panel(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                heading(ui, "Package files");
                ui.weak(number(p.files.len() as u64));
            });
            if p.files.is_empty() {
                ui.weak("No files are listed in this delivery.");
                return;
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                        .add(
                            egui::TextEdit::singleline(&mut self.delivery_desk.file_search)
                                .hint_text("Find a file in this package…")
                                .desired_width(ui.available_width().min(220.0_f32)),
                        )
                        .changed()
                {
                    self.delivery_desk.file_page = 0;
                }
                ui.checkbox(
                    &mut self.delivery_desk.show_references,
                    "Show exact references",
                );
            });
            let query = self.delivery_desk.file_search.trim().to_lowercase();
            use ai_personas::library_folders::{self, Entry};
            let folders = &mut self.delivery_desk.file_folders;
            if folders.location(ui, "Issued folders", !query.is_empty()) {
                self.delivery_desk.file_page = 0;
            }
            let matching = library_folders::entries(query.is_empty().then_some(&folders.directory),
                p.files.iter().enumerate().filter(|(_, f)| query.is_empty()
                    || f.lower_path.contains(&query) || f.lower_reference.contains(&query))
                    .map(|(i, f)| (i, f.path.as_str())));
            let last = matching.len().saturating_sub(1) / PAGE;
            self.delivery_desk.file_page = self.delivery_desk.file_page.min(last);
            let start = self.delivery_desk.file_page * PAGE;
            let end = (start + PAGE).min(matching.len());
            for row in &matching[start..end] {
                let index = match row {
                    Entry::Folder { name, files } => {
                        if self.delivery_desk.file_folders.open_button(ui, name, *files) {
                            self.delivery_desk.file_page = 0;
                        }
                        continue;
                    }
                    Entry::File(i) => *i,
                };
                let file = &p.files[index];
                let tag = file.tag;
                let name = if query.is_empty() { library_folders::split(&file.path).1 } else { &file.path };
                ui.add_space(4.0_f32);
                ui.separator();
                ui.add_space(3.0_f32);
                ui.push_id(("package-file", &file.reference), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        file_tag_pill(ui, tag.label, tag.color, &file.format.label);
                        let pal = theme::palette(ui);
                        let link_cap = ui.available_width().max(60.0_f32);
                        let fitted = theme::elide_filename_to_width(ui, name, link_cap, |s| {
                            design::semibold(s, theme::BODY_TEXT).color(pal.ink(pal.accent))
                        });
                        if ui
                            .link(
                                design::semibold(fitted.as_ref(), theme::BODY_TEXT)
                                    .color(pal.ink(pal.accent)),
                            )
                            .on_hover_text(format!("{}\n{}", file.path, file.reference))
                            .clicked()
                        {
                            open = Some(file.reference.clone());
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        if let Some(n) = file.bytes {
                            ui.small(size(n))
                                .on_hover_text(counted(n, "byte", "bytes"));
                        } else {
                            ui.small("Size unavailable");
                        }
                        if let Some(rev) = revision(&file.reference) {
                            ui.small(format!("·  Revision {rev}"));
                        }
                        if let Some(author) = &file.author {
                            ui.small(format!("·  Content by {}", self.label(author)))
                                .on_hover_text(author);
                        } else {
                            ui.small("·  Content author unrecorded");
                        }
                        if file.bytes.is_some_and(|n| n <= preview::HEX_READ_LIMIT)
                            && ui.small_button("Preview here").clicked()
                        {
                            self.delivery_desk.selected = index;
                            self.delivery_desk.focus_preview = true;
                            ui.ctx().request_repaint();
                        }
                        if file.format.html() && file.digest.is_some() {
                            let button = ui.small_button("Print preview").on_hover_text(&file.path);
                            if button.clicked() {
                                self.delivery_desk.selected = index;
                                self.delivery_desk.focus_preview = true;
                                print = Some((file, button.id));
                            }
                        }
                    });
                    if file.qualifications.is_empty() {
                        ui.weak("No qualifications recorded.");
                    } else {
                        ui.small(if file.qualifications.len() == 1 {
                            "Qualification"
                        } else {
                            "Qualifications"
                        });
                        for item in &file.qualifications {
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                ui.label(RichText::new("•").color(theme::palette(ui).muted));
                                ui.vertical(|ui| {
                                    ui.set_width(ui.available_width());
                                    document::message_markdown(ui, item);
                                });
                            });
                        }
                    }
                    if self.delivery_desk.show_references {
                        exact_ref(ui, &file.reference);
                    }
                });
            }
            if matching.is_empty() {
                ui.weak("No files match this search.");
            }
            if last > 0 {
                ui.add_space(7.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.small(format!("{}–{} of {}", start + 1, end, matching.len()));
                    if ui
                        .add_enabled(
                            self.delivery_desk.file_page > 0,
                            egui::Button::new("Previous").small(),
                        )
                        .clicked()
                    {
                        self.delivery_desk.file_page -= 1;
                    }
                    if ui
                        .add_enabled(
                            self.delivery_desk.file_page < last,
                            egui::Button::new("Next").small(),
                        )
                        .clicked()
                    {
                        self.delivery_desk.file_page += 1;
                    }
                });
            }
        });
        if let Some(r) = open {
            self.open_package_file(ui.ctx(), &p.reference, &r);
        } else if let Some((file, id)) = print {
            self.open_print_preview(ui.ctx(), &file.reference, &file.path, Some(p.reference.clone()), Some(id));
        }
    }

    fn ensure_cited_review_index(&mut self) {
        let generation = self.home_index.generation;
        let cursor = self.cursor;
        let events_len = self.events.len();
        let cache = &mut self.delivery_desk.cited_reviews;
        if cache.populated
            && cache.generation == generation
            && cache.cursor == cursor
            && cache.events_len == events_len
            && cache.work == self.work
        {
            return;
        }
        cache.populated = true;
        cache.generation = generation;
        cache.cursor = cursor;
        cache.events_len = events_len;
        cache.work.clone_from(&self.work);
        cache.index_by_ref.clear();

        let active_work = self.work.as_str();
        let mut best_rank: BTreeMap<&str, u8> = BTreeMap::new();
        for (idx, ev) in self.events.iter().enumerate() {
            if ev["kind"] != "package_review" {
                continue;
            }
            let Some(reference) = ev["body"]["reference"].as_str() else {
                continue;
            };
            if reference.is_empty() {
                continue;
            }
            let in_work = ev["work"].as_str() == Some(active_work);
            let is_broadcast = ev["target"] == "*";
            let rank = match (in_work, is_broadcast) {
                (true, true) => 0_u8,
                (true, false) => 1_u8,
                (false, true) => 2_u8,
                (false, false) => 3_u8,
            };
            let replace = match best_rank.get(reference) {
                None => true,
                Some(&prev) => rank < prev,
            };
            if replace {
                best_rank.insert(reference, rank);
                cache.index_by_ref.insert(reference.to_owned(), idx);
            }
        }
    }

    fn find_cited_review_event<'a>(&'a self, reference: &str) -> Option<&'a Value> {
        let idx = *self
            .delivery_desk
            .cited_reviews
            .index_by_ref
            .get(reference)?;
        let ev = self.events.get(idx)?;
        (ev["kind"] == "package_review" && ev["body"]["reference"].as_str() == Some(reference))
            .then_some(ev)
    }

    fn pre_issue_cited_reviews(&mut self, ui: &mut Ui, p: &Package) {
        let refs = cited_reviews(&p.body);
        let (retired_prior, retired_details) = self.retired_prior_peer_passes(p);
        if refs.is_empty() && retired_prior == 0 {
            return;
        }
        let colors = theme::palette(ui);
        let mut concerns = 0usize;
        let mut supported = 0usize;
        let mut inconclusive = 0usize;
        for &r in &refs {
            if let Some(ev) = self.find_cited_review_event(r) {
                match s(&ev["body"], "verdict") {
                    "concern" => concerns += 1,
                    "supported" => supported += 1,
                    "inconclusive" => inconclusive += 1,
                    _ => {}
                }
            }
        }
        let mut open_record: Option<String> = None;
        let mut open_finding: Option<(i64, String)> = None;
        let mut open_compare = false;
        ui.add_space(8.0_f32);
        panel(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if retired_prior > 0 {
                let wash = colors.wash(theme::ACCENT);
                let ink = colors.ink_on(theme::ACCENT, wash);
                egui::Frame::new()
                    .fill(wash)
                    .stroke(Stroke::new(0.9_f32, colors.border_for(theme::ACCENT)))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            status_pill(
                                ui,
                                &format!(
                                    "! {} prior peer {} retired",
                                    retired_prior,
                                    if retired_prior == 1 { "pass" } else { "passes" }
                                ),
                                theme::ACCENT,
                                "Prior peer passes do not carry forward after file edits",
                            );
                            ui.label(
                                design::semibold(
                                    "Prior-edition peer passes retired after file edit",
                                    12.5_f32,
                                )
                                .color(ink),
                            );
                        });
                        ui.add_space(2.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Earlier peer 'supported' verdicts targeted prior edition(s) or pre-edit file revision(s) and were retired when files changed. Re-review is required for this edition.",
                                )
                                .size(theme::SMALL_TEXT)
                                .color(colors.text),
                            )
                            .wrap(),
                        );
                        for detail in retired_details.iter().take(4) {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("• {detail}"))
                                        .size(11.0_f32)
                                        .color(colors.muted),
                                )
                                .wrap(),
                            );
                        }
                    });
                if refs.is_empty() {
                    ui.add_space(4.0_f32);
                    if ui
                        .small_button("Compare reviews…")
                        .on_hover_text(
                            "Open Package reviews to inspect retired prior-edition verdicts alongside this edition",
                        )
                        .clicked()
                    {
                        open_compare = true;
                    }
                    return;
                }
                ui.add_space(6.0_f32);
            }
            ui.horizontal_wrapped(|ui| {
                heading(ui, "Pre-issue cited reviews");
                status_pill(
                    ui,
                    &counted(refs.len() as u64, "cited review", "cited reviews"),
                    TEAL,
                    "Independent package reviews cited by the issuer at delivery time",
                );
                if concerns > 0 {
                    status_pill(
                        ui,
                        &format!("! {}", counted(concerns as u64, "concern", "concerns")),
                        widgets::PEER_CONCERN_COLOR,
                        "Pre-issue cited reviews flagging a concern",
                    );
                }
                if supported > 0 {
                    status_pill(
                        ui,
                        &format!("✓ {supported} supported"),
                        theme::GREEN,
                        "Pre-issue cited reviews supporting a criterion",
                    );
                }
                if inconclusive > 0 {
                    status_pill(
                        ui,
                        &format!("? {inconclusive} inconclusive"),
                        colors.muted,
                        "Pre-issue cited reviews marked inconclusive",
                    );
                }
            });
            ui.add_space(3.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.weak("Independent reviews relied on at release for this exact file set, declared inputs, and brief.");
                if ui
                    .small_button("Compare reviews…")
                    .on_hover_text(
                        "Open Package reviews to compare full findings and file revisions for this edition",
                    )
                    .clicked()
                {
                    open_compare = true;
                }
            });
            ui.add_space(6.0_f32);
            for (i, &r) in refs.iter().enumerate() {
                ui.push_id(("pre-issue-cited-review", i, r), |ui| {
                    let ev = self.find_cited_review_event(r);
                    let verdict = ev.map_or("", |e| s(&e["body"], "verdict"));
                    let criterion = ev.map_or("", |e| s(&e["body"], "criterion"));
                    let actor = ev.map_or("", |e| s(e, "actor"));
                    let created_utc = ev.map_or("", |e| s(e, "created_utc"));
                    let finding_target = ev.and_then(|e| {
                        if e["work"].as_str() != Some(self.work.as_str()) {
                            return None;
                        }
                        let seq = e["event"].as_i64()?;
                        let digest = e["digest"].as_str().filter(|d| !d.is_empty())?;
                        Some((seq, digest))
                    });
                    let (verdict_label, verdict_tint) = match verdict {
                        "concern" => ("! Concern", widgets::PEER_CONCERN_COLOR),
                        "supported" => ("✓ Supported", theme::GREEN),
                        "inconclusive" => ("? Inconclusive", colors.muted),
                        _ => ("Cited review", TEAL),
                    };
                    let stripe_col = colors.ink(verdict_tint);
                    let card_resp = egui::Frame::new()
                        .fill(colors.field)
                        .stroke(Stroke::new(0.8_f32, colors.border))
                        .corner_radius(6)
                        .inner_margin(egui::Margin {
                            left: 13,
                            right: 10,
                            top: 7,
                            bottom: 7,
                        })
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                status_pill(
                                    ui,
                                    verdict_label,
                                    verdict_tint,
                                    "Independent review cited by the issuer at release",
                                );
                                if let Some(operator) = actor.strip_prefix("operator:") {
                                    status_pill(
                                        ui,
                                        "Operator",
                                        colors.muted,
                                        "Operator review finding",
                                    );
                                    ui.label(
                                        design::semibold(operator, theme::BODY_TEXT)
                                            .color(colors.text),
                                    );
                                } else if !actor.is_empty() {
                                    let display_name = self.label(actor);
                                    let (av, _) = ui.allocate_exact_size(
                                        egui::vec2(20.0_f32, 20.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    let work_id = s(&p.body, "work");
                                    self.paint_persona_sigil(
                                        ui,
                                        av,
                                        actor,
                                        (!work_id.is_empty()).then_some(work_id),
                                    );
                                    ui.label(
                                        design::semibold(display_name, theme::BODY_TEXT)
                                            .color(colors.text),
                                    )
                                    .on_hover_text(actor);
                                } else {
                                    let display = self.asset_path_by_ref(r).unwrap_or(r);
                                    if ui
                                        .link(design::semibold(display, theme::BODY_TEXT))
                                        .on_hover_text(r)
                                        .clicked()
                                    {
                                        open_record = Some(r.to_owned());
                                    }
                                }
                                if !created_utc.is_empty() {
                                    ui.weak(RichText::new(short_utc(created_utc)).small())
                                        .on_hover_text(created_utc);
                                }
                                if let Some((seq, digest)) = finding_target {
                                    if ui
                                        .small_button("Read finding")
                                        .on_hover_text(format!(
                                            "Read published finding #{seq}\n{r}"
                                        ))
                                        .clicked()
                                    {
                                        open_finding = Some((seq, digest.to_owned()));
                                    }
                                }
                                if ui
                                    .small_button("Open record ↗")
                                    .on_hover_text(r)
                                    .clicked()
                                {
                                    open_record = Some(r.to_owned());
                                }
                            });
                            if !criterion.is_empty() {
                                ui.add_space(2.0_f32);
                                ui.add(
                                    egui::Label::new(
                                        design::semibold(criterion, theme::BODY_TEXT)
                                            .color(colors.text),
                                    )
                                    .wrap(),
                                );
                            }
                            if !actor.is_empty() {
                                ui.add_space(2.0_f32);
                                if ui
                                    .link(RichText::new(r).monospace().small())
                                    .on_hover_text(format!("Open cited review record\n{r}"))
                                    .clicked()
                                {
                                    open_record = Some(r.to_owned());
                                }
                            }
                        })
                        .response;
                    paint_left_stripe(
                        ui,
                        card_resp.rect,
                        3.0_f32,
                        3.0_f32,
                        5.0_f32,
                        stripe_col,
                    );
                });
                if i + 1 < refs.len() {
                    ui.add_space(6.0_f32);
                }
            }
        });
        if let Some((seq, digest)) = open_finding {
            self.open_finding_notice(ui.ctx(), seq, &digest);
        } else if let Some(r) = open_record {
            self.open_resource(ui.ctx(), r);
        } else if open_compare {
            self.package_reviews.open(
                ui.ctx(),
                &self.root,
                &self.work,
                Some(p.reference.as_str()),
            );
        }
    }

    fn package_sources(&mut self, ui: &mut Ui, p: &Package) {
        let mut open = None;
        egui::CollapsingHeader::new("Evidence and package record")
            .id_salt(("delivery-sources", &p.reference))
            .show(ui, |ui| {
                let colors = theme::palette(ui);
                ui.label(design::semibold("Issued package", theme::BODY_TEXT).color(colors.text));
                exact_ref(ui, &p.reference);
                if ui.link("Open package record ↗").clicked() {
                    open = Some(p.reference.clone());
                }
                for (field, label) in [
                    ("mandate", "Brief at issue"),
                    ("evidence", "Declared evidence"),
                    ("review_inputs", "Review inputs"),
                    ("reviews", "Cited reviews"),
                ] {
                    let value = &p.body[field];
                    let refs: Vec<_> = value.as_str().into_iter().chain(strings(value)).collect();
                    if refs.is_empty() {
                        continue;
                    }
                    ui.add_space(4.0_f32);
                    ui.label(design::semibold(label, theme::BODY_TEXT).color(colors.text));
                    for r in refs {
                        let text = self.asset_path_by_ref(r).unwrap_or(r);
                        if ui.link(text).on_hover_text(r).clicked() {
                            open = Some(r.to_owned());
                        }
                    }
                }
            });
        if let Some(r) = open {
            self.open_resource(ui.ctx(), r);
        }
    }
}

fn supported_use(ui: &mut Ui, p: &Package) {
    heading(ui, "Supported use");
    let use_text = s(&p.body, "supported_use");
    if use_text.is_empty() {
        ui.weak("No supported use was recorded.");
    } else {
        document::message_markdown(ui, use_text);
    }
}

fn remaining_work(ui: &mut Ui, p: &Package) {
    let items = strings(&p.body["remaining"]).collect::<Vec<_>>();
    ui.horizontal_wrapped(|ui| {
        heading(ui, "Open at issue");
        if items.is_empty() {
            status_pill(
                ui,
                "✓ None listed",
                theme::GREEN,
                "The issuer listed no open items at release",
            );
        } else {
            status_pill(
                ui,
                &format!("! {}", counted(items.len() as u64, "open item", "open items")),
                theme::ACCENT,
                "Items the issuer explicitly flagged as open at release",
            );
        }
    });
    if items.is_empty() {
        ui.weak("The issuer listed no open items.");
    }
    for item in items {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            ui.label(RichText::new("•").color(theme::palette(ui).muted));
            ui.vertical(|ui| {
                ui.set_width(ui.available_width());
                document::message_markdown(ui, item);
            });
        });
    }
}

fn exact_ref(ui: &mut Ui, reference: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.add(egui::Label::new(RichText::new(reference).monospace().small()).wrap());
        if ui.small_button("Copy reference").clicked() {
            ui.ctx().copy_text(reference.into());
        }
    });
}

/// Vector-painted `[☰]` folio drawer toggle button (zero glyph-fallback risk).
fn paint_drawer_toggle_button(ui: &mut Ui, open: bool, hover: &str) -> bool {
    let p = theme::palette(ui);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(22.0_f32, 20.0_f32), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Button,
            ui.is_enabled(),
            open,
            "Toggle folio drawer",
        )
    });
    let hovered = resp.hovered() || resp.has_focus();
    let (fill, stroke, fg) = if hovered {
        (p.hover, Stroke::new(0.8_f32, p.border), p.text)
    } else if open {
        (
            p.selection,
            Stroke::new(0.8_f32, p.border.lerp_to_gamma(p.accent, 0.45_f32)),
            p.ink_on(p.accent, p.selection),
        )
    } else {
        (Color32::TRANSPARENT, Stroke::NONE, p.muted)
    };
    if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
        ui.painter().rect(
            rect,
            egui::CornerRadius::same(4),
            fill,
            stroke,
            egui::StrokeKind::Inside,
        );
    }
    let cx = rect.center().x;
    let cy = rect.center().y;
    let half_w = 5.5_f32;
    let line_stroke = Stroke::new(1.4_f32, fg);
    for dy in [-3.5_f32, 0.0_f32, 3.5_f32] {
        ui.painter().line_segment(
            [egui::pos2(cx - half_w, cy + dy), egui::pos2(cx + half_w, cy + dy)],
            line_stroke,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(hover)
        .clicked()
}

struct DrawerTabSignals {
    checks_dot: Option<Color32>,
    checks_badge: Option<(String, Color32)>,
    checks_has_issue: bool,
    use_dot: Option<Color32>,
    use_badge: Option<(String, Color32)>,
    prov_dot: Option<Color32>,
}

#[derive(Clone, Copy)]
enum RailIndicator {
    Folder,
    Check { issue: bool },
    Scope,
    Provenance,
}

/// Crisp `28×28` line-free indicator button with optional status dot & file count for the collapsed `36px` rail.
fn drawer_rail_button(
    ui: &mut Ui,
    indicator: RailIndicator,
    selected: bool,
    count: Option<usize>,
    dot: Option<Color32>,
    hover: &str,
) -> bool {
    let p = theme::palette(ui);
    let btn_h = if count.is_some() { 32.0_f32 } else { 28.0_f32 };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(28.0_f32, btn_h), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, ui.is_enabled(), selected, hover)
    });
    let hovered = resp.hovered() || resp.has_focus();
    let (fill, stroke, fg) = if hovered {
        (p.hover, Stroke::new(0.85_f32, p.border), p.text)
    } else if selected {
        (
            p.panel.lerp_to_gamma(p.selection, 0.55_f32),
            Stroke::new(0.85_f32, p.border.lerp_to_gamma(p.accent, 0.45_f32)),
            p.accent,
        )
    } else {
        (Color32::TRANSPARENT, Stroke::NONE, p.muted)
    };
    if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
        ui.painter().rect(
            rect,
            egui::CornerRadius::same(5),
            fill,
            stroke,
            egui::StrokeKind::Inside,
        );
    }
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(
            rect.center().x,
            if count.is_some() {
                rect.top() + 9.0_f32
            } else {
                rect.center().y
            },
        ),
        egui::vec2(13.0_f32, 13.0_f32),
    );
    let painter = ui.painter();
    match indicator {
        RailIndicator::Folder => {
            theme::paint_icon(painter, icon_rect, Icon::Folder, fg);
        }
        RailIndicator::Check { issue } => {
            theme::paint_icon(
                painter,
                icon_rect,
                if issue { Icon::Alert } else { Icon::Check },
                fg,
            );
        }
        RailIndicator::Scope => {
            let c = icon_rect.center();
            painter.circle_stroke(c, 5.2_f32, Stroke::new(1.3_f32, fg));
            painter.circle_filled(c, 1.9_f32, fg);
        }
        RailIndicator::Provenance => {
            let a = egui::pos2(icon_rect.left() + 3.2_f32, icon_rect.top() + 3.2_f32);
            let b = egui::pos2(icon_rect.right() - 3.2_f32, icon_rect.bottom() - 3.2_f32);
            painter.line_segment(
                [
                    egui::pos2(a.x + 1.6_f32, a.y + 1.6_f32),
                    egui::pos2(b.x - 1.6_f32, b.y - 1.6_f32),
                ],
                Stroke::new(1.3_f32, fg),
            );
            painter.circle_stroke(a, 2.3_f32, Stroke::new(1.3_f32, fg));
            painter.circle_stroke(b, 2.3_f32, Stroke::new(1.3_f32, fg));
        }
    }
    if let Some(n) = count {
        let lbl = if n > 99 { "99+".to_owned() } else { n.to_string() };
        let galley = egui::WidgetText::from(design::mono_bold(lbl, 10.5_f32))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Small,
            );
        painter.galley(
            egui::pos2(
                rect.center().x - galley.size().x * 0.5_f32,
                rect.bottom() - galley.size().y - 1.0_f32,
            ),
            galley,
            if selected || hovered { p.text } else { p.muted },
        );
    }
    if let Some(dot_col) = dot {
        let center = egui::pos2(rect.right() - 5.0_f32, rect.top() + 5.0_f32);
        painter.circle_filled(center, 3.6_f32, p.panel);
        painter.circle_filled(center, 2.6_f32, p.ink(dot_col));
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(hover)
        .clicked()
}

fn drawer_tab_natural_width(
    ui: &Ui,
    label: &str,
    badge: Option<(&str, Color32)>,
) -> f32 {
    let label_g = egui::WidgetText::from(design::semibold(label, 11.0_f32)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let badge_w = badge.map_or(0.0_f32, |(txt, _)| {
        let bg = egui::WidgetText::from(design::mono_bold(txt, 9.5_f32)).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Small,
        );
        3.5_f32 + bg.size().x + 7.0_f32
    });
    (label_g.size().x + badge_w + 10.0_f32).ceil()
}

/// Compact 4-way drawer tab button for the open left folio drawer.
/// Renders crisp text + optional semantic status pill (no cramped icons, no `"Prov"` truncation).
/// Clicking the active tab collapses the drawer to the `36px` vertical icon rail.
fn drawer_tab_chip(
    ui: &mut Ui,
    width: f32,
    label: &str,
    badge: Option<(&str, Color32)>,
    selected: bool,
    hover: &str,
) -> bool {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 24.0_f32), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            label,
        )
    });
    let hovered = resp.hovered() || resp.has_focus();
    if selected {
        let fill = p.panel.lerp_to_gamma(
            p.accent,
            if dark { 0.18_f32 } else { 0.11_f32 },
        );
        ui.painter().rect_filled(rect, egui::CornerRadius::same(5), fill);
        let underline = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 6.0_f32, rect.bottom() - 2.0_f32),
            egui::pos2(rect.right() - 6.0_f32, rect.bottom()),
        );
        ui.painter().rect_filled(underline, 1, p.ink_on(p.accent, fill));
    } else if hovered {
        ui.painter().rect(
            rect,
            egui::CornerRadius::same(5),
            p.hover,
            Stroke::new(0.75_f32, p.border),
            egui::StrokeKind::Inside,
        );
    }
    let pad_x = 4.0_f32;
    let gap = 3.5_f32;
    let badge_pad_x = 3.5_f32;
    let badge_galley = badge.map(|(txt, col)| {
        let g = egui::WidgetText::from(design::mono_bold(txt, 9.5_f32)).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Small,
        );
        (g, col)
    });
    let badge_total_w = badge_galley
        .as_ref()
        .map_or(0.0_f32, |(g, _)| gap + g.size().x + badge_pad_x * 2.0_f32);
    let usable_w = (rect.width() - pad_x * 2.0_f32).max(16.0_f32);
    let max_lbl_w = (usable_w - badge_total_w).max(18.0_f32);
    let rich = if selected {
        design::semibold(label, 11.0_f32)
    } else {
        design::medium(label, 11.0_f32)
    };
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_lbl_w,
        egui::TextStyle::Small,
    );
    let content_w = galley.size().x + badge_total_w;
    let start_x = (rect.center().x - content_w * 0.5_f32).max(rect.left() + pad_x);
    let text_col = if selected || hovered { p.text } else { p.muted };
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    painter.galley(
        egui::pos2(start_x, rect.center().y - galley.size().y * 0.5_f32),
        galley.clone(),
        text_col,
    );
    if let Some((bg, col)) = badge_galley {
        let bx = start_x + galley.size().x + gap;
        let bw = bg.size().x + badge_pad_x * 2.0_f32;
        let bh = (bg.size().y + 2.5_f32).min(16.0_f32);
        if bx + bw <= rect.right() - 2.0_f32 {
            let br = egui::Rect::from_center_size(
                egui::pos2(bx + bw * 0.5_f32, rect.center().y),
                egui::vec2(bw, bh),
            );
            let badge_fill = widgets::dual_wash(p, dark, col);
            let badge_ink = p.ink_on(col, badge_fill);
            let badge_border = widgets::dual_border(p, dark, col);
            painter.rect(
                br,
                egui::CornerRadius::same(4),
                badge_fill,
                Stroke::new(0.75_f32, badge_border),
                egui::StrokeKind::Inside,
            );
            painter.galley(
                egui::pos2(
                    br.left() + badge_pad_x,
                    br.center().y - bg.size().y * 0.5_f32,
                ),
                bg,
                badge_ink,
            );
        }
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(hover)
        .clicked()
}
