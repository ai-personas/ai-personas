//! Navigate actual retained paths. The UI never moves files or assigns categories.
use super::*;
use crate::desktop::renderers::{probe, probe_path, FormatPresentation};
use ai_personas::library_folders::{self, Entry};

const GERBER_COLOR: Color32 = Color32::from_rgb(94, 214, 178);
const CAM_COLOR: Color32 = Color32::from_rgb(82, 206, 152);
const EDA_COLOR: Color32 = Color32::from_rgb(238, 178, 88);
const MEDIA_COLOR: Color32 = Color32::from_rgb(219, 134, 158);
const ARCHIVE_COLOR: Color32 = Color32::from_rgb(230, 180, 96);
const OTHER_COLOR: Color32 = Color32::from_rgb(160, 166, 172);
const CARD_PADDING_V: i8 = 6;
const CARD_GAP: f32 = 5.0_f32;
const ASSETS_INDEX_CACHE_ID: &str = "artifact-library-assets-index";
const SCOPE_SUMMARY_CACHE_ID: &str = "artifact-library-scope-summary";
const VIEW_ROWS_CACHE_ID: &str = "artifact-library-view-rows";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Discipline {
    CadPcb,
    Schematics,
    Data,
    Media,
    Docs,
    Code,
    Packages,
    Other,
}

impl Discipline {
    const ALL: [Self; 8] = [
        Self::CadPcb,
        Self::Schematics,
        Self::Data,
        Self::Media,
        Self::Docs,
        Self::Code,
        Self::Packages,
        Self::Other,
    ];

    fn from_probe(probed: &FormatPresentation, ext: &str) -> Self {
        Self::from_discipline(probed.discipline, ext)
    }

    fn from_discipline(discipline: &str, ext: &str) -> Self {
        match discipline {
            "CAD/3D" | "CAM/Gerber" => Self::CadPcb,
            "EDA/PCB" => {
                if is_schematic_ext(ext) {
                    Self::Schematics
                } else {
                    Self::CadPcb
                }
            }
            "Data" | "Databases" => Self::Data,
            "Media" | "Diagrams" => Self::Media,
            "Docs" | "Logs" => Self::Docs,
            "Code" | "Notebooks" | "Diffs" => Self::Code,
            "Archives" => Self::Packages,
            _ => Self::from_ext(ext),
        }
    }

    fn from_ext(ext: &str) -> Self {
        if is_gerber_ext(ext) || is_pcb_cam_ext(ext) || is_3d_cad_ext(ext) {
            Self::CadPcb
        } else if is_schematic_ext(ext) {
            Self::Schematics
        } else if is_data_ext(ext) {
            Self::Data
        } else if is_media_ext(ext) {
            Self::Media
        } else if is_doc_ext(ext) {
            Self::Docs
        } else if is_code_ext(ext) {
            Self::Code
        } else if is_archive_ext(ext) {
            Self::Packages
        } else {
            Self::Other
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::CadPcb => "cad-pcb",
            Self::Schematics => "schematics",
            Self::Data => "data",
            Self::Media => "media",
            Self::Docs => "docs",
            Self::Code => "code",
            Self::Packages => "archives",
            Self::Other => "other",
        }
    }

    fn from_canonical_key(key: &str) -> Option<Self> {
        match key.trim().to_ascii_lowercase().as_str() {
            "cad-pcb" => Some(Self::CadPcb),
            "schematics" => Some(Self::Schematics),
            "data" => Some(Self::Data),
            "media" => Some(Self::Media),
            "docs" => Some(Self::Docs),
            "code" => Some(Self::Code),
            "archives" => Some(Self::Packages),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        match key.trim().to_ascii_lowercase().as_str() {
            "cad-pcb" | "cad" | "pcb" | "cam" => Some(Self::CadPcb),
            "schematics" | "schematic" | "sch" | "eda" => Some(Self::Schematics),
            "data" | "tables" => Some(Self::Data),
            "media" | "plots" | "images" => Some(Self::Media),
            "docs" | "doc" | "documents" => Some(Self::Docs),
            "code" | "scripts" => Some(Self::Code),
            "archives" | "packages" | "zip" => Some(Self::Packages),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    fn label(self, has_3d: bool, has_pcb: bool) -> &'static str {
        match self {
            Self::CadPcb => match (has_3d, has_pcb) {
                (true, true) => "CAD/PCB",
                (false, true) => "PCB/CAM",
                (true, false) => "3D/CAD",
                (false, false) => "CAD/PCB",
            },
            Self::Schematics => "Schematics",
            Self::Data => "Data",
            Self::Media => "Media",
            Self::Docs => "Docs",
            Self::Code => "Code",
            Self::Packages => "Archives",
            Self::Other => "Other",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Self::CadPcb => CAM_COLOR,
            Self::Schematics => EDA_COLOR,
            Self::Data => PURPLE,
            Self::Media => MEDIA_COLOR,
            Self::Docs => TEAL,
            Self::Code => theme::BLUE,
            Self::Packages => ARCHIVE_COLOR,
            Self::Other => OTHER_COLOR,
        }
    }

    fn rank(self) -> usize {
        match self {
            Self::CadPcb => 0,
            Self::Schematics => 1,
            Self::Data => 2,
            Self::Media => 3,
            Self::Docs => 4,
            Self::Code => 5,
            Self::Packages => 6,
            Self::Other => 7,
        }
    }
}

struct ParsedFilter {
    disc: Option<Discipline>,
    tag: Option<String>,
    pegboard_only: bool,
    text: String,
}

impl ParsedFilter {
    fn has_any(&self) -> bool {
        self.disc.is_some()
            || self.tag.is_some()
            || self.pegboard_only
            || !self.text.trim().is_empty()
    }
}

fn parse_filter(raw: &str) -> ParsedFilter {
    let mut rest = raw;
    let mut disc = None;
    let mut tag = None;
    let mut pegboard_only = false;
    loop {
        if let Some(after) = rest
            .strip_prefix("pegboard:")
            .or_else(|| rest.strip_prefix("PEGBOARD:"))
        {
            let (tok, tail) = match after.find(' ') {
                Some(idx) => (&after[..idx], &after[idx + 1..]),
                None => (after, ""),
            };
            if tok.eq_ignore_ascii_case("only")
                || tok.eq_ignore_ascii_case("jigs")
                || tok.eq_ignore_ascii_case("true")
            {
                pegboard_only = true;
                rest = tail;
                continue;
            }
        }
        if let Some(after) = rest
            .strip_prefix("disc:")
            .or_else(|| rest.strip_prefix("DISC:"))
        {
            let (tok, tail, has_space) = match after.find(' ') {
                Some(idx) => (&after[..idx], &after[idx + 1..], true),
                None => (after, "", false),
            };
            let parsed_disc = if has_space {
                Discipline::from_key(tok)
            } else {
                Discipline::from_canonical_key(tok)
            };
            if let Some(d) = parsed_disc {
                disc = Some(d);
                rest = tail;
                continue;
            }
        }
        if let Some(after) = rest
            .strip_prefix("type:")
            .or_else(|| rest.strip_prefix("TYPE:"))
        {
            let (tok, tail, has_space) = match after.find(' ') {
                Some(idx) => (&after[..idx], &after[idx + 1..], true),
                None => (after, "", false),
            };
            let is_chip_token = !tok.is_empty()
                && (has_space
                    || (tok.len() >= 2
                        && tok.bytes().all(|b| {
                            b.is_ascii_uppercase()
                                || b.is_ascii_digit()
                                || matches!(b, b'/' | b'-' | b'+')
                        })));
            if is_chip_token {
                tag = Some(tok.to_owned());
                rest = tail;
                continue;
            }
        }
        break;
    }
    ParsedFilter {
        disc,
        tag,
        pegboard_only,
        text: rest.to_owned(),
    }
}

fn compose_filter(
    disc: Option<Discipline>,
    tag: Option<&str>,
    pegboard_only: bool,
    text: &str,
) -> String {
    let mut prefix_parts: Vec<String> = Vec::new();
    if pegboard_only {
        prefix_parts.push("pegboard:only".to_owned());
    }
    if let Some(d) = disc {
        prefix_parts.push(format!("disc:{}", d.key()));
    }
    if let Some(t) = tag.filter(|t| !t.is_empty()) {
        prefix_parts.push(format!("type:{t}"));
    }
    if prefix_parts.is_empty() {
        text.to_owned()
    } else if text.is_empty() {
        prefix_parts.join(" ")
    } else {
        format!("{} {text}", prefix_parts.join(" "))
    }
}

pub(super) struct FilterDisplay {
    pub disc_label: Option<&'static str>,
    pub disc_color: Option<Color32>,
    pub tag_label: Option<String>,
    pub tag_color: Option<Color32>,
    pub pegboard_only: bool,
    pub text: String,
}

pub(super) fn describe_filter(raw: &str) -> FilterDisplay {
    let parsed = parse_filter(raw.trim());
    let text_trimmed = parsed.text.trim();
    let disc = parsed
        .disc
        .or_else(|| parse_discipline_filter(text_trimmed));
    let tag_raw = parsed
        .tag
        .as_deref()
        .or_else(|| parse_format_tag(text_trimmed));
    let (tag_label, tag_color) = match tag_raw {
        Some(t) => {
            let (canonical, col) = format_tag_pill(t);
            (Some(canonical.to_owned()), Some(col))
        }
        None => (None, None),
    };
    let text = if parse_discipline_filter(text_trimmed).is_some()
        || parse_format_tag(text_trimmed).is_some()
    {
        String::new()
    } else {
        text_trimmed.to_owned()
    };
    FilterDisplay {
        disc_label: disc.map(|d| d.label(true, true)),
        disc_color: disc.map(Discipline::color),
        tag_label,
        tag_color,
        pegboard_only: parsed.pegboard_only,
        text,
    }
}

pub(super) struct BreakdownFilter {
    disc: Option<Discipline>,
    tag: Option<String>,
    pegboard_only: bool,
    free_lower: String,
}

impl BreakdownFilter {
    pub(super) fn parse(raw: &str) -> Self {
        let parsed = parse_filter(raw.trim());
        let text_trimmed = parsed.text.trim();
        let disc = parsed
            .disc
            .or_else(|| parse_discipline_filter(text_trimmed));
        let tag = parsed
            .tag
            .or_else(|| parse_format_tag(text_trimmed).map(str::to_owned));
        let free_lower = if parse_discipline_filter(text_trimmed).is_some()
            || parse_format_tag(text_trimmed).is_some()
        {
            String::new()
        } else {
            text_trimmed.to_ascii_lowercase()
        };
        Self {
            disc,
            tag,
            pegboard_only: parsed.pegboard_only,
            free_lower,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn matches(
        &self,
        path: &str,
        media: &str,
        ext_tag: &str,
        ext_discipline: &str,
        ext_display_name: &str,
        cues: Option<&[Value]>,
        pegboard: Option<&Value>,
    ) -> bool {
        if self.pegboard_only && !pegboard.is_some_and(Value::is_object) {
            return false;
        }
        let ext = std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if let Some(d) = self.disc {
            if Discipline::from_discipline(ext_discipline, &ext) != d {
                return false;
            }
        }
        if let Some(wanted) = self.tag.as_deref() {
            let tag_ok = if wanted.eq_ignore_ascii_case("gerber")
                || wanted.eq_ignore_ascii_case("gbr")
            {
                is_gerber_ext(&ext) || ext_tag.eq_ignore_ascii_case(wanted)
            } else {
                ext_tag.eq_ignore_ascii_case(wanted)
                    || ext_discipline.eq_ignore_ascii_case(wanted)
            };
            if !tag_ok {
                return false;
            }
        }
        if !self.free_lower.is_empty() {
            let needle = self.free_lower.as_str();
            let path_hit = path.to_ascii_lowercase().contains(needle);
            let cue_hit = !path_hit
                && cues.is_some_and(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .any(|c| c.to_ascii_lowercase().contains(needle))
                });
            let peg_hit = !path_hit
                && !cue_hit
                && pegboard
                    .filter(|v| v.is_object())
                    .is_some_and(|v| v.to_string().to_ascii_lowercase().contains(needle));
            let media_hit =
                !path_hit && !cue_hit && !peg_hit && media.to_ascii_lowercase().contains(needle);
            let tag_hit = !path_hit
                && !cue_hit
                && !peg_hit
                && !media_hit
                && (ext_tag.eq_ignore_ascii_case(needle)
                    || ext_display_name.to_ascii_lowercase().contains(needle));
            if !path_hit && !cue_hit && !peg_hit && !media_hit && !tag_hit {
                return false;
            }
        }
        true
    }
}

enum RowAction {
    Open(String),
    History(String),
    Save {
        reference: String,
        path: String,
        blob: String,
        bytes: Option<u64>,
    },
    Feedback {
        reference: String,
        work: String,
    },
}

#[derive(Clone, PartialEq, Eq)]
struct AssetsGen {
    root: PathBuf,
    assets_version: u64,
    assets_len: usize,
}

impl AssetsGen {
    fn from_app(app: &App) -> Self {
        Self {
            root: app.root.clone(),
            assets_version: app.snapshot.assets_version,
            assets_len: app.snapshot.assets.len(),
        }
    }

    fn matches(&self, app: &App) -> bool {
        self.assets_version == app.snapshot.assets_version
            && self.assets_len == app.snapshot.assets.len()
            && self.root == app.root
    }
}

struct IndexedAsset {
    index: usize,
    is_retired: bool,
    is_current: bool,
    has_pegboard: bool,
    pegboard_lower: String,
    pegboard_purpose: String,
    pegboard_deps: String,
    pegboard_tests: String,
    pegboard_limits: String,
    adapted_from: Option<String>,
    active_warnings: Vec<Value>,
    owner: String,
    work: String,
    path: String,
    path_lower: String,
    cues_lower: String,
    display_name_lower: String,
    is_3d_cad: bool,
    is_pcb_cam: bool,
    is_gerber: bool,
    discipline: Discipline,
    format_tag: &'static str,
    format_col: Color32,
    ext_code: String,
    ext_col: Color32,
    ext_desc: &'static str,
    size_bytes: u64,
}

impl IndexedAsset {
    fn matches_format_tag(&self, tag: &str) -> bool {
        if tag.eq_ignore_ascii_case("gerber") {
            self.is_gerber
        } else {
            self.format_tag.eq_ignore_ascii_case(tag)
        }
    }
}

struct AssetsIndexCache {
    assets_gen: AssetsGen,
    items: Vec<IndexedAsset>,
}

struct CachedScopeSummary {
    assets_gen: AssetsGen,
    retired: bool,
    owner: String,
    work: String,
    active_disc: Option<Discipline>,
    active_tag: Option<String>,
    summary: ScopeSummary,
}

impl CachedScopeSummary {
    fn matches(
        &self,
        app: &App,
        active_disc: Option<Discipline>,
        active_tag: Option<&str>,
    ) -> bool {
        self.assets_gen.matches(app)
            && self.retired == app.retired_assets
            && self.owner == app.asset_owner
            && self.work == app.asset_work
            && self.active_disc == active_disc
            && self.active_tag.as_deref() == active_tag
    }
}

struct CachedLibraryView {
    assets_gen: AssetsGen,
    retired: bool,
    owner: String,
    work: String,
    directory: String,
    raw_filter: String,
    total: usize,
    rows: Vec<Entry>,
    folder_discs: BTreeMap<String, Vec<Discipline>>,
    ext_hover: String,
    browse_count_text: String,
}

impl CachedLibraryView {
    fn matches(&self, app: &App) -> bool {
        self.assets_gen.matches(app)
            && self.retired == app.retired_assets
            && self.owner == app.asset_owner
            && self.work == app.asset_work
            && self.directory == app.artifact_folders.directory
            && self.raw_filter == app.asset_filter
    }
}

struct ScopeSummary {
    current_count: usize,
    retired_count: usize,
    pegboard_count: usize,
    total_in_scope: usize,
    has_3d_cad: bool,
    has_pcb_cam: bool,
    disciplines: Vec<(Discipline, usize, &'static str, Color32)>,
    format_tags: Vec<(&'static str, usize, Color32)>,
    discipline_formats: BTreeMap<Discipline, Vec<(&'static str, usize, Color32)>>,
}

fn join_pegboard_list(peg: &Value, key: &str) -> String {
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

fn build_assets_index(app: &App) -> AssetsIndexCache {
    let mut items = Vec::with_capacity(app.snapshot.assets.len());

    for (index, asset) in app.snapshot.assets.iter().enumerate() {
        let b = &asset["body"];
        let is_retired = b["retired"] == true;
        let is_current = !is_retired && asset["current"] != false;
        let peg = &b["pegboard"];
        let has_pegboard = peg.is_object();
        let pegboard_lower = if has_pegboard {
            peg.to_string().to_lowercase()
        } else {
            String::new()
        };
        let pegboard_purpose = peg["purpose"].as_str().unwrap_or("").trim().to_owned();
        let pegboard_deps = join_pegboard_list(peg, "dependencies");
        let pegboard_tests = join_pegboard_list(peg, "test_evidence");
        let pegboard_limits = join_pegboard_list(peg, "failure_limits");
        let adapted_from = peg["adapted_from"]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let active_warnings = asset["active_warnings"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let path = s(b, "path");
        let media = s(asset, "media");
        let ext = path_ext_lower(path);
        let probed = probe_path(path, (!media.is_empty()).then_some(media));
        let is_gerber = probed.tag == "GBR" || is_gerber_ext(&ext);
        let is_3d_cad = probed.discipline == "CAD/3D" || is_3d_cad_ext(&ext);
        let is_pcb_cam = is_gerber
            || probed.discipline == "CAM/Gerber"
            || (probed.discipline == "EDA/PCB" && !is_schematic_ext(&ext))
            || is_pcb_cam_ext(&ext);
        let discipline = Discipline::from_probe(&probed, &ext);
        let format_tag = probed.tag;
        let format_col = probed.color;
        let ext_code = probed.tag.to_owned();
        let ext_col = probed.color;
        let ext_desc = probed.display_name;
        let cues_lower = match &b["cues"] {
            Value::Array(arr) if !arr.is_empty() => {
                let cap: usize = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|cue| cue.len() + 1)
                    .sum();
                let mut buf = String::with_capacity(cap);
                for cue in arr.iter().filter_map(Value::as_str) {
                    if !buf.is_empty() {
                        buf.push(' ');
                    }
                    for ch in cue.chars() {
                        if ch.is_ascii() {
                            buf.push(ch.to_ascii_lowercase());
                        } else {
                            for lc in ch.to_lowercase() {
                                buf.push(lc);
                            }
                        }
                    }
                }
                buf
            }
            Value::String(text) if !text.is_empty() => text.to_lowercase(),
            _ => String::new(),
        };
        items.push(IndexedAsset {
            index,
            is_retired,
            is_current,
            has_pegboard,
            pegboard_lower,
            pegboard_purpose,
            pegboard_deps,
            pegboard_tests,
            pegboard_limits,
            adapted_from,
            active_warnings,
            owner: s(b, "owner").to_owned(),
            work: s(b, "work").to_owned(),
            path: path.to_owned(),
            path_lower: path.to_lowercase(),
            cues_lower,
            display_name_lower: ext_desc.to_ascii_lowercase(),
            is_3d_cad,
            is_pcb_cam,
            is_gerber,
            discipline,
            format_tag,
            format_col,
            ext_code,
            ext_col,
            ext_desc,
            size_bytes: asset["size"].as_u64().unwrap_or(0),
        });
    }
    AssetsIndexCache {
        assets_gen: AssetsGen::from_app(app),
        items,
    }
}

fn build_scope_summary(
    app: &App,
    assets_idx: &AssetsIndexCache,
    active_disc: Option<Discipline>,
    active_tag: Option<&str>,
) -> CachedScopeSummary {
    let mut current_count = 0usize;
    let mut retired_count = 0usize;
    let mut pegboard_count = 0usize;
    let mut total_in_scope = 0usize;
    let mut has_3d_cad = false;
    let mut has_pcb_cam = false;
    let mut disc_counts: BTreeMap<Discipline, usize> = BTreeMap::new();
    let mut tag_counts: BTreeMap<&'static str, (usize, Color32)> = BTreeMap::new();
    let mut disc_tag_counts: BTreeMap<Discipline, BTreeMap<&'static str, (usize, Color32)>> =
        BTreeMap::new();
    let mut gerber_count = 0usize;

    for item in &assets_idx.items {
        if (!app.asset_owner.is_empty() && item.owner != app.asset_owner)
            || (!app.asset_work.is_empty() && item.work != app.asset_work)
        {
            continue;
        }
        if item.is_retired {
            retired_count += 1;
        } else if item.is_current {
            current_count += 1;
        }
        let in_scope = if app.retired_assets {
            item.is_retired
        } else {
            item.is_current
        };
        if !in_scope {
            continue;
        }
        total_in_scope += 1;
        if item.has_pegboard {
            pegboard_count += 1;
        }
        if item.is_3d_cad {
            has_3d_cad = true;
        }
        if item.is_pcb_cam {
            has_pcb_cam = true;
        }
        *disc_counts.entry(item.discipline).or_insert(0) += 1;
        tag_counts
            .entry(item.format_tag)
            .or_insert((0, item.format_col))
            .0 += 1;
        disc_tag_counts
            .entry(item.discipline)
            .or_default()
            .entry(item.format_tag)
            .or_insert((0, item.format_col))
            .0 += 1;
        if item.is_gerber && item.format_tag != "GBR" {
            gerber_count += 1;
            disc_tag_counts
                .entry(item.discipline)
                .or_default()
                .entry("GBR")
                .or_insert((0, GERBER_COLOR))
                .0 += 1;
        }
    }

    if let Some(d) = active_disc {
        disc_counts.entry(d).or_insert(0);
    }
    let mut disciplines: Vec<(Discipline, usize, &'static str, Color32)> = disc_counts
        .into_iter()
        .map(|(d, count)| (d, count, d.label(has_3d_cad, has_pcb_cam), d.color()))
        .collect();
    disciplines.sort_by_key(|&(d, count, _, _)| (std::cmp::Reverse(count), d.rank()));

    let mut format_tags: Vec<(&'static str, usize, Color32)> = tag_counts
        .into_iter()
        .map(|(tag, (count, col))| (tag, count, col))
        .collect();
    if gerber_count > 0
        && !format_tags
            .iter()
            .any(|(t, _, _)| t.eq_ignore_ascii_case("GBR"))
    {
        format_tags.push(("GBR", gerber_count, GERBER_COLOR));
    }
    if let Some(tag_query) = active_tag {
        if !format_tags
            .iter()
            .any(|(t, _, _)| t.eq_ignore_ascii_case(tag_query))
        {
            let (canonical, col) = format_tag_pill(tag_query);
            if !format_tags
                .iter()
                .any(|(t, _, _)| t.eq_ignore_ascii_case(canonical))
            {
                format_tags.push((canonical, 0, col));
            }
        }
    }
    format_tags.sort_by_key(|&(tag, count, _)| (std::cmp::Reverse(count), format_tag_rank(tag)));

    let mut discipline_formats: BTreeMap<Discipline, Vec<(&'static str, usize, Color32)>> =
        BTreeMap::new();
    for (disc, map) in disc_tag_counts {
        let mut list: Vec<(&'static str, usize, Color32)> = map
            .into_iter()
            .map(|(tag, (count, col))| (tag, count, col))
            .collect();
        list.sort_by_key(|&(tag, count, _)| (std::cmp::Reverse(count), format_tag_rank(tag)));
        discipline_formats.insert(disc, list);
    }

    let summary = ScopeSummary {
        current_count,
        retired_count,
        pegboard_count,
        total_in_scope,
        has_3d_cad,
        has_pcb_cam,
        disciplines,
        format_tags,
        discipline_formats,
    };
    CachedScopeSummary {
        assets_gen: assets_idx.assets_gen.clone(),
        retired: app.retired_assets,
        owner: app.asset_owner.clone(),
        work: app.asset_work.clone(),
        active_disc,
        active_tag: active_tag.map(str::to_owned),
        summary,
    }
}

fn build_library_view(
    app: &App,
    assets_idx: &AssetsIndexCache,
    summary: &ScopeSummary,
) -> CachedLibraryView {
    let raw_filter = app.asset_filter.clone();
    let parsed = parse_filter(&raw_filter);
    let text_query = parsed.text.trim().to_lowercase();
    let inline_disc = parsed
        .disc
        .or_else(|| parse_discipline_filter(&text_query));
    let inline_tag = parsed
        .tag
        .as_deref()
        .or_else(|| parse_format_tag(&text_query));
    let free_text = if parse_discipline_filter(&text_query).is_some()
        || parse_format_tag(&text_query).is_some()
    {
        ""
    } else {
        text_query.as_str()
    };
    let search = parsed.pegboard_only
        || inline_disc.is_some()
        || inline_tag.is_some()
        || !free_text.is_empty();

    let mut disc_label_match = [false; 8];
    if !free_text.is_empty() {
        for d in Discipline::ALL {
            disc_label_match[d.rank()] = d
                .label(summary.has_3d_cad, summary.has_pcb_cam)
                .to_ascii_lowercase()
                .contains(free_text);
        }
    }

    let mut paths: Vec<(usize, &str)> = Vec::new();
    let mut folder_disc_sets: BTreeMap<String, BTreeSet<Discipline>> = BTreeMap::new();
    let mut ext_counts: BTreeMap<&str, (usize, Color32)> = BTreeMap::new();
    let mut total_bytes: u64 = 0;
    let prefix = if app.artifact_folders.directory.is_empty() {
        String::new()
    } else {
        format!("{}/", app.artifact_folders.directory)
    };

    for item in &assets_idx.items {
        let in_scope = if app.retired_assets {
            item.is_retired
        } else {
            item.is_current
        };
        if !in_scope
            || (!app.asset_owner.is_empty() && item.owner != app.asset_owner)
            || (!app.asset_work.is_empty() && item.work != app.asset_work)
        {
            continue;
        }
        if parsed.pegboard_only && !item.has_pegboard {
            continue;
        }
        if let Some(disc) = inline_disc {
            if item.discipline != disc {
                continue;
            }
        }
        if let Some(tag) = inline_tag {
            if !item.matches_format_tag(tag) {
                continue;
            }
        }
        if !free_text.is_empty() {
            let hit = item.path_lower.contains(free_text)
                || item.cues_lower.contains(free_text)
                || item.pegboard_lower.contains(free_text)
                || item.display_name_lower.contains(free_text)
                || item.matches_format_tag(free_text)
                || disc_label_match[item.discipline.rank()];
            if !hit {
                continue;
            }
        }
        let p = item.path.as_str();
        paths.push((item.index, p));

        let in_dir = search || prefix.is_empty() || p.starts_with(&prefix);
        if in_dir {
            ext_counts
                .entry(item.ext_code.as_str())
                .or_insert((0, item.ext_col))
                .0 += 1;
            total_bytes = total_bytes.saturating_add(item.size_bytes);
        }
        if !search {
            let rel = if prefix.is_empty() {
                Some(p)
            } else {
                p.strip_prefix(&prefix)
            };
            if let Some(rest) = rel {
                if let Some((first_folder, _)) = rest.split_once('/') {
                    folder_disc_sets
                        .entry(first_folder.to_owned())
                        .or_default()
                        .insert(item.discipline);
                }
            }
        }
    }

    let folder_discs: BTreeMap<String, Vec<Discipline>> = folder_disc_sets
        .into_iter()
        .map(|(name, set)| {
            let mut list: Vec<Discipline> = set.into_iter().collect();
            list.sort_by_key(|d| d.rank());
            (name, list)
        })
        .collect();

    let mut ext_summary: Vec<(String, usize, Color32)> = ext_counts
        .into_iter()
        .map(|(code, (n, col))| (code.to_owned(), n, col))
        .collect();
    ext_summary.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let total = paths.len();
    let rows = library_folders::entries(
        (!search).then_some(app.artifact_folders.directory.as_str()),
        paths,
    );
    let folders = rows
        .iter()
        .filter(|r| matches!(r, Entry::Folder { .. }))
        .count();
    let files_here = rows.len() - folders;
    let browse_count_text = match (folders, files_here) {
        (0, f) => counted(f as u64, "file", "files"),
        (d, 0) => counted(d as u64, "folder", "folders"),
        (d, f) => format!(
            "{} · {}",
            counted(d as u64, "folder", "folders"),
            counted(f as u64, "file", "files")
        ),
    };
    let ext_hover = if ext_summary.is_empty() {
        String::new()
    } else {
        let scope_heading = if search {
            "Matching file kinds"
        } else if !app.artifact_folders.directory.is_empty() {
            "File kinds in this folder"
        } else {
            "Retained file kinds"
        };
        let breakdown = ext_summary
            .iter()
            .map(|(code, n, _)| format!("{code} × {n}"))
            .collect::<Vec<_>>()
            .join(" · ");
        if total_bytes > 0 {
            format!(
                "{scope_heading}:\n{breakdown}\nTotal retained size: {}",
                size(total_bytes)
            )
        } else {
            format!("{scope_heading}:\n{breakdown}")
        }
    };

    CachedLibraryView {
        assets_gen: assets_idx.assets_gen.clone(),
        retired: app.retired_assets,
        owner: app.asset_owner.clone(),
        work: app.asset_work.clone(),
        directory: app.artifact_folders.directory.clone(),
        raw_filter,
        total,
        rows,
        folder_discs,
        ext_hover,
        browse_count_text,
    }
}

impl App {
    pub(super) fn clear_file_preview(&mut self) {
        self.preview_generation += 1;
        self.preview_pending = false;
        self.preview_package = None;
        self.preview_member = None;
        self.selected_reference.clear();
        self.preview_metadata = Value::Null;
        self.viewer.clear_selection();
    }

    fn cached_assets_index(&self, ctx: &egui::Context) -> Arc<AssetsIndexCache> {
        let id = egui::Id::new(ASSETS_INDEX_CACHE_ID);
        if let Some(cached) = ctx.data(|d| d.get_temp::<Arc<AssetsIndexCache>>(id)) {
            if cached.assets_gen.matches(self) {
                return cached;
            }
        }
        let built = Arc::new(build_assets_index(self));
        ctx.data_mut(|d| d.insert_temp(id, Arc::clone(&built)));
        built
    }

    fn cached_scope_summary(
        &self,
        ctx: &egui::Context,
        assets_idx: &AssetsIndexCache,
    ) -> Arc<CachedScopeSummary> {
        let id = egui::Id::new(SCOPE_SUMMARY_CACHE_ID);
        let parsed = parse_filter(&self.asset_filter);
        let active_disc = parsed
            .disc
            .or_else(|| parse_discipline_filter(&parsed.text));
        let active_tag = parsed
            .tag
            .as_deref()
            .or_else(|| parse_format_tag(&parsed.text));
        if let Some(cached) = ctx.data(|d| d.get_temp::<Arc<CachedScopeSummary>>(id)) {
            if cached.matches(self, active_disc, active_tag) {
                return cached;
            }
        }
        let built = Arc::new(build_scope_summary(self, assets_idx, active_disc, active_tag));
        ctx.data_mut(|d| d.insert_temp(id, Arc::clone(&built)));
        built
    }

    fn cached_library_view(
        &self,
        ctx: &egui::Context,
        assets_idx: &AssetsIndexCache,
        summary: &ScopeSummary,
    ) -> Arc<CachedLibraryView> {
        let id = egui::Id::new(VIEW_ROWS_CACHE_ID);
        if let Some(cached) = ctx.data(|d| d.get_temp::<Arc<CachedLibraryView>>(id)) {
            if cached.matches(self) {
                return cached;
            }
        }
        let built = Arc::new(build_library_view(self, assets_idx, summary));
        ctx.data_mut(|d| d.insert_temp(id, Arc::clone(&built)));
        built
    }

    fn library_filters(&mut self, ui: &mut Ui, current_count: usize, retired_count: usize) {
        let palette = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let width = ui.available_width();

        // Compact Current / Retired segmented toggle with WCAG-AA contrast on active fill
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0_f32;
            let half = ((width - 4.0_f32) * 0.5_f32).max(60.0_f32);
            for (is_retired, label, count) in [
                (false, "Current", current_count),
                (true, "Retired", retired_count),
            ] {
                let active = self.retired_assets == is_retired;
                let fill = if active {
                    palette.panel.lerp_to_gamma(
                        palette.accent,
                        if dark { 0.16_f32 } else { 0.12_f32 },
                    )
                } else {
                    palette.field
                };
                let label_col = if active {
                    palette.ink_on(palette.text, fill)
                } else {
                    palette.ink_on(palette.muted, fill)
                };
                let count_col = if active {
                    palette.ink_on(palette.accent, fill)
                } else {
                    palette.ink_on(palette.muted, fill)
                };
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    label,
                    0.0_f32,
                    egui::TextFormat::simple(
                        FontId::new(
                            11.5_f32,
                            if active {
                                theme::font_semibold()
                            } else {
                                theme::font_medium()
                            },
                        ),
                        label_col,
                    ),
                );
                job.append(
                    &format!(" {count}"),
                    0.0_f32,
                    egui::TextFormat::simple(
                        if active {
                            FontId::new(10.0_f32, theme::font_mono_bold())
                        } else {
                            FontId::monospace(10.0_f32)
                        },
                        count_col,
                    ),
                );
                let stroke = Stroke::new(
                    if active { 1.1_f32 } else { 0.75_f32 },
                    if active {
                        palette.border_for(palette.accent)
                    } else {
                        palette.hairline
                    },
                );
                let btn = egui::Button::new(job)
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(5)
                    .min_size(egui::vec2(half, 24.0_f32));
                if ui
                    .add(btn)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(if is_retired {
                        format!("Show retired artifacts ({retired_count})")
                    } else {
                        format!("Show active current artifacts ({current_count})")
                    })
                    .clicked()
                {
                    self.retired_assets = is_retired;
                }
            }
        });

        let has_multi_work = self.home_index.activities.len() > 1;
        let owner_label = if self.asset_owner.is_empty() {
            "All personas".to_owned()
        } else {
            self.label(&self.asset_owner).to_owned()
        };
        let personas: Vec<(String, String)> = self
            .records("personas")
            .iter()
            .map(|p| (s(&p["body"], "id").to_owned(), s(&p["body"], "label").to_owned()))
            .collect();

        ui.add_space(4.0_f32);
        if has_multi_work {
            let work_label = if self.asset_work.is_empty() {
                "All activities".to_owned()
            } else {
                widgets::short_text(&self.work_name(&self.asset_work), 28)
            };
            let works: Vec<(String, String)> = self
                .home_index
                .activities
                .iter()
                .map(|a| (a.id.clone(), a.title.clone()))
                .collect();
            ui.label(design::caption("Activity", palette.muted));
            egui::ComboBox::from_id_salt("artifact-work")
                .selected_text(work_label)
                .width(width)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.asset_work, String::new(), "All activities");
                    for (id, title) in works {
                        ui.selectable_value(
                            &mut self.asset_work,
                            id,
                            widgets::short_text(&title, 40),
                        )
                        .on_hover_text(title);
                    }
                });
            ui.add_space(4.0_f32);
        }
        ui.label(design::caption("Persona", palette.muted));
        egui::ComboBox::from_id_salt("artifact-owner")
            .selected_text(owner_label)
            .width(width)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.asset_owner, String::new(), "All personas");
                for (id, label) in personas {
                    ui.selectable_value(&mut self.asset_owner, id, label);
                }
            });
    }

    fn format_sub_tags(
        &self,
        ui: &mut Ui,
        tags: &[(&'static str, usize, Color32)],
        active_tag: Option<&str>,
    ) -> Option<&'static str> {
        let palette = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let mut toggled_tag: Option<&'static str> = None;
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 4.0_f32);
            ui.spacing_mut().button_padding = egui::vec2(6.0_f32, 2.0_f32);
            ui.horizontal_wrapped(|ui| {
                for &(tag, count, color) in tags {
                    let active = active_tag.is_some_and(|t| t.eq_ignore_ascii_case(tag));
                    let fill = if active {
                        palette
                            .panel
                            .lerp_to_gamma(color, if dark { 0.22_f32 } else { 0.14_f32 })
                    } else {
                        palette.plinth
                    };
                    let tag_ink = palette.ink_on(color, fill);
                    let count_col = if active {
                        palette.ink_on(palette.text, fill)
                    } else {
                        palette.ink_on(palette.muted, fill)
                    };
                    let mut job = egui::text::LayoutJob::default();
                    job.append(
                        tag,
                        0.0_f32,
                        egui::TextFormat::simple(
                            FontId::new(9.5_f32, theme::font_mono_bold()),
                            tag_ink,
                        ),
                    );
                    job.append(
                        &format!(" {count}"),
                        0.0_f32,
                        egui::TextFormat::simple(
                            if active {
                                FontId::new(9.5_f32, theme::font_mono_bold())
                            } else {
                                FontId::monospace(9.5_f32)
                            },
                            count_col,
                        ),
                    );
                    let stroke = Stroke::new(
                        if active { 1.1_f32 } else { 0.7_f32 },
                        if active {
                            tag_ink
                        } else {
                            tag_ink.gamma_multiply(0.32_f32)
                        },
                    );
                    let chip = egui::Button::new(job)
                        .fill(fill)
                        .stroke(stroke)
                        .corner_radius(4)
                        .small();
                    if ui
                        .add(chip)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(format_tag_hint(tag, count, active))
                        .clicked()
                    {
                        toggled_tag = Some(tag);
                    }
                }
            });
        });
        toggled_tag
    }

    /// Wrapped discipline filter strip with WCAG-AA contrast (`palette.ink_on`).
    /// Keeps discipline selection compatible alongside active free-text search without leaking tokens.
    fn discipline_strip(
        &mut self,
        ui: &mut Ui,
        summary: &ScopeSummary,
        active_disc: Option<Discipline>,
        active_tag: Option<&str>,
        active_pegboard: bool,
    ) -> (bool, Option<Discipline>, bool) {
        if summary.disciplines.is_empty() && !active_pegboard {
            return (false, None, false);
        }
        let palette = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let has_chip = active_disc.is_some() || active_tag.is_some() || active_pegboard;

        let mut clicked_all = false;
        let mut toggled_disc: Option<Discipline> = None;
        let mut toggled_pegboard = false;

        let draw_chips = |ui: &mut Ui,
                          clicked_all: &mut bool,
                          toggled_disc: &mut Option<Discipline>,
                          toggled_pegboard: &mut bool| {
            // ALL chip
            let all_active = !has_chip;
            let all_fill = if all_active {
                palette.panel.lerp_to_gamma(
                    palette.accent,
                    if dark { 0.18_f32 } else { 0.12_f32 },
                )
            } else {
                palette.field
            };
            let all_label_col = if all_active {
                palette.ink_on(palette.text, all_fill)
            } else {
                palette.ink_on(palette.muted, all_fill)
            };
            let all_count_col = if all_active {
                palette.ink_on(palette.accent, all_fill)
            } else {
                palette.ink_on(palette.muted, all_fill)
            };
            let mut all_job = egui::text::LayoutJob::default();
            all_job.append(
                "All",
                0.0_f32,
                egui::TextFormat::simple(
                    FontId::new(
                        11.0_f32,
                        if all_active {
                            theme::font_semibold()
                        } else {
                            theme::font_medium()
                        },
                    ),
                    all_label_col,
                ),
            );
            all_job.append(
                &format!(" {}", summary.total_in_scope),
                0.0_f32,
                egui::TextFormat::simple(
                    if all_active {
                        FontId::new(10.0_f32, theme::font_mono_bold())
                    } else {
                        FontId::monospace(10.0_f32)
                    },
                    all_count_col,
                ),
            );
            let all_stroke = Stroke::new(
                if all_active { 1.15_f32 } else { 0.75_f32 },
                if all_active {
                    palette.border_for(palette.accent)
                } else {
                    palette.border
                },
            );
            let all_chip = egui::Button::new(all_job)
                .fill(all_fill)
                .stroke(all_stroke)
                .corner_radius(4)
                .min_size(egui::vec2(0.0_f32, 20.0_f32))
                .wrap_mode(egui::TextWrapMode::Extend)
                .small();
            if ui
                .add(all_chip)
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_ui(|ui| {
                    if all_active {
                        ui.label(format!(
                            "Showing all {} in scope",
                            counted(summary.total_in_scope as u64, "file", "files")
                        ));
                    } else {
                        ui.label("Clear Pegboard, discipline, and format filters");
                    }
                })
                .clicked()
            {
                *clicked_all = true;
            }

            // Pegboard Jigs chip: hide from primary strip when count == 0 and inactive
            // (remains accessible inside the Scope popover).
            if (summary.pegboard_count > 0 || active_pegboard)
                && paint_calm_filter_chip(
                    ui,
                    "Pegboard Jigs",
                    summary.pegboard_count,
                    TEAL,
                    active_pegboard,
                    palette,
                    dark,
                )
                .on_hover_text(if active_pegboard {
                    "Click to clear Community Pegboard Jigs filter"
                } else {
                    "Filter shared craft tools, scripts, jigs, and notes tagged on the Community Pegboard"
                })
                .clicked()
            {
                *toggled_pegboard = true;
            }

            // Calm discipline chips: neutral field + 5px colored dot when inactive; tinted fill ONLY when active.
            for &(disc, count, label, color) in &summary.disciplines {
                let active = active_disc == Some(disc);
                if paint_calm_filter_chip(ui, label, count, color, active, palette, dark)
                    .on_hover_ui(|ui| {
                        if active {
                            ui.label(format!("Click to clear {label} filter"));
                        } else {
                            let pct = ((count as f32) * 100.0_f32
                                / summary.total_in_scope.max(1) as f32)
                                .round() as u64;
                            ui.label(format!(
                                "Filter {} in {label} ({pct}%)",
                                counted(count as u64, "file", "files")
                            ));
                        }
                    })
                    .clicked()
                {
                    *toggled_disc = Some(disc);
                }
            }
        };

        ui.scope(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(3.0_f32, 3.0_f32);
            ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 1.5_f32);
            ui.horizontal_wrapped(|ui| {
                draw_chips(
                    ui,
                    &mut clicked_all,
                    &mut toggled_disc,
                    &mut toggled_pegboard,
                )
            });
        });

        (clicked_all, toggled_disc, toggled_pegboard)
    }

    fn folder_row(
        &self,
        ui: &mut Ui,
        name: &str,
        files: usize,
        disciplines: &[Discipline],
        card_height: f32,
    ) -> Option<String> {
        let palette = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let path = library_folders::child(&self.artifact_folders.directory, name);
        let file_count = counted(files as u64, "file", "files");
        let width = ui.available_width().max(40.0_f32);
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, card_height), egui::Sense::click());
        let hovered = response.hovered() || response.has_focus();

        let fill = if hovered {
            palette.hover
        } else {
            palette.header
        };
        let folder_ink = palette.ink_on(theme::ACCENT, palette.plinth);
        let text_ink = palette.ink_on(palette.text, fill);
        let muted_ink = palette.ink_on(palette.muted, fill);
        let border = if response.has_focus() {
            palette.accent
        } else if hovered {
            palette.border.lerp_to_gamma(palette.muted, 0.35_f32)
        } else {
            palette.border
        };
        ui.painter().rect_filled(rect, 6, fill);
        ui.painter().rect_stroke(
            rect,
            6,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        design::specimen_card_chrome(
            ui.painter(),
            rect,
            6.0_f32,
            hovered.then_some(theme::ACCENT),
            palette,
            dark,
        );

        let inner = rect.shrink2(egui::vec2(9.0_f32, 6.0_f32));
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.set_clip_rect(inner.intersect(ui.clip_rect()));
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.spacing_mut().interact_size.y = 0.0_f32;

                let (well, _) =
                    ui.allocate_exact_size(egui::vec2(20.0_f32, 18.0_f32), egui::Sense::hover());
                ui.painter().rect_filled(well, 4, palette.plinth);
                ui.painter().rect_stroke(
                    well,
                    4,
                    Stroke::new(0.75_f32, folder_ink.gamma_multiply(0.35_f32)),
                    egui::StrokeKind::Inside,
                );
                theme::paint_icon(
                    ui.painter(),
                    well.shrink2(egui::vec2(3.5_f32, 2.5_f32)),
                    Icon::Folder,
                    folder_ink,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            design::semibold("›", 13.5_f32)
                                .color(if hovered { text_ink } else { muted_ink }),
                        )
                        .selectable(false)
                        .sense(egui::Sense::hover()),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(&file_count)
                                .monospace()
                                .size(10.5_f32)
                                .color(muted_ink),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(false)
                        .sense(egui::Sense::hover()),
                    );
                    if !disciplines.is_empty() {
                        for &d in disciplines.iter().take(4).rev() {
                            let (dot_r, _) = ui.allocate_exact_size(
                                egui::vec2(5.5_f32, 14.0_f32),
                                egui::Sense::hover(),
                            );
                            ui.painter().circle_filled(
                                dot_r.center(),
                                2.3_f32,
                                palette.ink_on(d.color(), fill),
                            );
                        }
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let name_cap = ui.available_width();
                        theme::filename_label(ui, name, name_cap, |s| {
                            design::semibold(s, 13.0_f32).color(text_ink)
                        });
                    });
                });
            },
        );

        let response = response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_ui(|ui| {
                if disciplines.is_empty() {
                    ui.label(format!("{path}/ · {file_count}"));
                } else {
                    let disc_summary = disciplines
                        .iter()
                        .map(|d| d.label(false, false))
                        .collect::<Vec<_>>()
                        .join(" · ");
                    ui.label(format!("{path}/ · {file_count}\n{disc_summary}"));
                }
            });
        response.clicked().then_some(path)
    }

    fn specimen_file_row(
        &self,
        ui: &mut Ui,
        asset: &Value,
        indexed: &IndexedAsset,
        card_height: f32,
        three_lines: bool,
        show_work: bool,
    ) -> Option<RowAction> {
        let palette = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let b = &asset["body"];
        let path = indexed.path.as_str();
        let reference = s(asset, "reference");
        let blob = s(b, "blob");
        let (folder, filename) = ai_personas::library_folders::split(path);
        let ext_badge = indexed.ext_code.as_str();
        let pill_color = indexed.ext_col;
        let ext_desc = indexed.ext_desc;
        let selected = reference == self.selected_reference;

        let owner = s(b, "owner");
        let author = b["last_content_author"]
            .as_str()
            .filter(|a| !a.is_empty())
            .unwrap_or(owner);
        let author_name = if author.is_empty() {
            "Unattributed".to_owned()
        } else {
            self.label(author).to_owned()
        };
        let author_is_persona = self.is_persona(author);
        let work_id = s(b, "work");
        let work_filter_owned: Option<String> = (!work_id.is_empty())
            .then(|| work_id.to_owned())
            .or_else(|| (!self.work.is_empty()).then(|| self.work.clone()));
        let sub_line: Option<String> = three_lines.then(|| {
            if !self.asset_filter.trim().is_empty() {
                if folder.is_empty() {
                    "Library root".to_owned()
                } else {
                    folder.to_owned()
                }
            } else if show_work {
                if work_id.is_empty() {
                    "Shared archive".to_owned()
                } else {
                    widgets::short_text(&self.work_name(work_id), 28)
                }
            } else if folder.is_empty() {
                "Library root".to_owned()
            } else {
                folder.to_owned()
            }
        });
        let version = asset["revision"].as_u64().or_else(|| {
            reference
                .rsplit_once('@')
                .and_then(|(_, n)| n.parse::<u64>().ok())
        });
        let size_bytes = asset["size"].as_u64();
        let size_str = asset_size(asset);
        let mut credit_hover = if author.is_empty() {
            format!("{path}\n{ext_desc}\n{reference}")
        } else if owner.is_empty() || author == owner {
            format!("{path}\n{ext_desc} · By {author_name}\n{reference}")
        } else {
            format!(
                "{path}\n{ext_desc} · By {author_name} (owner {})\n{reference}",
                self.label(owner)
            )
        };
        if indexed.has_pegboard {
            credit_hover.push_str("\nCommunity Pegboard Jig");
            if !indexed.pegboard_purpose.is_empty() {
                credit_hover.push_str(&format!("\nPurpose: {}", indexed.pegboard_purpose));
            }
            if let Some(ancestor) = &indexed.adapted_from {
                credit_hover.push_str(&format!("\nAdapted from: {ancestor}"));
            }
            if !indexed.pegboard_deps.is_empty() {
                credit_hover.push_str(&format!("\nDependencies: {}", indexed.pegboard_deps));
            }
            if !indexed.pegboard_limits.is_empty() {
                credit_hover.push_str(&format!("\nFailure limits: {}", indexed.pegboard_limits));
            }
            if !indexed.pegboard_tests.is_empty() {
                credit_hover.push_str(&format!("\nTest evidence: {}", indexed.pegboard_tests));
            }
        }
        if !indexed.active_warnings.is_empty() {
            credit_hover.push_str(&format!(
                "\nActive warnings ({}): {}",
                indexed.active_warnings.len(),
                indexed
                    .active_warnings
                    .first()
                    .and_then(|w| w["text"].as_str())
                    .unwrap_or("")
            ));
        }

        let width = ui.available_width().max(40.0_f32);
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, card_height), egui::Sense::click());
        let hovered = response.hovered() || response.has_focus();

        // Compute exact row fill FIRST so every ink color guarantees WCAG AA via `palette.ink_on`.
        let fill = if selected {
            palette.panel.lerp_to_gamma(
                palette.accent,
                if dark { 0.16_f32 } else { 0.12_f32 },
            )
        } else if hovered {
            palette.hover
        } else {
            palette.panel
        };
        let text_ink = palette.ink_on(palette.text, fill);
        let muted_ink = palette.ink_on(palette.muted, fill);
        let pill_ink = palette.ink_on(pill_color, fill);
        let author_name_color = if author_is_persona {
            palette.ink_on(self.color(author), fill)
        } else {
            muted_ink
        };
        let border = if selected {
            palette.border_for(palette.accent)
        } else if response.has_focus() {
            palette.accent
        } else if hovered {
            palette.border.lerp_to_gamma(palette.muted, 0.38_f32)
        } else {
            palette.hairline
        };
        ui.painter().rect_filled(rect, 6, fill);
        ui.painter().rect_stroke(
            rect,
            6,
            Stroke::new(if selected { 1.1_f32 } else { 0.85_f32 }, border),
            egui::StrokeKind::Inside,
        );
        design::specimen_card_chrome(
            ui.painter(),
            rect,
            6.0_f32,
            selected.then_some(pill_color),
            palette,
            dark,
        );

        // Clean active selection left accent bar (subtle format tick on hover)
        if selected {
            let bar = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 1.5_f32, rect.top() + 5.0_f32),
                egui::pos2(rect.left() + 4.5_f32, rect.bottom() - 5.0_f32),
            );
            ui.painter().rect_filled(bar, 2, pill_ink);
        } else if hovered {
            let tick = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 1.5_f32, rect.top() + 9.0_f32),
                egui::pos2(rect.left() + 3.5_f32, rect.bottom() - 9.0_f32),
            );
            ui.painter()
                .rect_filled(tick, 1, pill_ink.gamma_multiply(0.45_f32));
        }

        let mut clicked_history_rev = false;
        let inner = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 10.0_f32, rect.top() + f32::from(CARD_PADDING_V)),
            egui::pos2(rect.right() - 8.0_f32, rect.bottom() - f32::from(CARD_PADDING_V)),
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_clip_rect(inner.intersect(ui.clip_rect()));
                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                ui.spacing_mut().interact_size.y = 0.0_f32;

                let title_h = ui
                    .text_style_height(&egui::TextStyle::Body)
                    .max(18.0_f32);
                let small_h = ui
                    .text_style_height(&egui::TextStyle::Small)
                    .max(15.0_f32);

                // Line 1: Unified probe_path format micro-badge + Pegboard / Active warning pills + truncated filename
                ui.horizontal(|ui| {
                    ui.set_height(title_h);
                    let pill_bg =
                        fill.lerp_to_gamma(pill_color, if dark { 0.18_f32 } else { 0.12_f32 });
                    let badge_fg = palette.ink_on(pill_color, pill_bg);
                    paint_micro_pill(
                        ui,
                        ext_badge,
                        badge_fg,
                        pill_bg,
                        badge_fg.gamma_multiply(0.40_f32),
                    );
                    if indexed.has_pegboard {
                        let peg_bg =
                            fill.lerp_to_gamma(TEAL, if dark { 0.22_f32 } else { 0.14_f32 });
                        let peg_fg = palette.ink_on(TEAL, peg_bg);
                        paint_micro_pill(
                            ui,
                            "Pegboard",
                            peg_fg,
                            peg_bg,
                            peg_fg.gamma_multiply(0.42_f32),
                        );
                    }
                    if !indexed.active_warnings.is_empty() {
                        let warn_bg = fill.lerp_to_gamma(
                            theme::CORAL,
                            if dark { 0.24_f32 } else { 0.15_f32 },
                        );
                        let warn_fg = palette.ink_on(theme::CORAL, warn_bg);
                        paint_micro_pill(
                            ui,
                            &format!("Warn {}", indexed.active_warnings.len()),
                            warn_fg,
                            warn_bg,
                            warn_fg.gamma_multiply(0.48_f32),
                        );
                    }
                    let name_cap = ui.available_width();
                    theme::filename_label(ui, filename, name_cap, |s| {
                        design::semibold(s, 13.0_f32).color(text_ink)
                    });
                });

                // Optional Line 2: Folder path (when searching/filtering) or activity title
                if let Some(sub) = &sub_line {
                    ui.horizontal(|ui| {
                        ui.set_height(small_h);
                        let sub_cap = ui.available_width();
                        theme::filename_label(ui, sub, sub_cap, |s| {
                            RichText::new(s).size(11.0_f32).color(muted_ink)
                        });
                    });
                }

                // Line 3: Author 18px Optical Astrolabe sigil + author label | right: vN pill + file size
                ui.horizontal(|ui| {
                    let row_h = 19.0_f32.max(small_h);
                    ui.set_height(row_h);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&size_str)
                                    .monospace()
                                    .size(10.0_f32)
                                    .color(muted_ink),
                            )
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(false)
                            .sense(egui::Sense::hover()),
                        );
                        if let Some(rev) = version {
                            let (v_fg, v_bg, v_stroke) = if rev > 1 {
                                let bg = fill.lerp_to_gamma(
                                    palette.amber,
                                    if dark { 0.20_f32 } else { 0.13_f32 },
                                );
                                let fg = palette.ink_on(palette.amber, bg);
                                (fg, bg, fg.gamma_multiply(0.42_f32))
                            } else {
                                (
                                    palette.ink_on(palette.muted, palette.field),
                                    palette.field,
                                    palette.hairline,
                                )
                            };
                            let v_lbl = format!("v{rev}");
                            if reference.starts_with("asset:") {
                                let v_resp = ui
                                    .add(
                                        egui::Button::new(
                                            design::mono_bold(&v_lbl, 9.5_f32).color(v_fg),
                                        )
                                        .fill(v_bg)
                                        .stroke(Stroke::new(0.75_f32, v_stroke))
                                        .corner_radius(3)
                                        .min_size(egui::vec2(0.0_f32, 16.0_f32))
                                        .small(),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(format!("View file history (v{rev})"));
                                if v_resp.clicked() {
                                    clicked_history_rev = true;
                                }
                            } else {
                                paint_micro_pill(ui, &v_lbl, v_fg, v_bg, v_stroke);
                            }
                        }

                        let left_w = ui.available_width().max(1.0_f32);
                        ui.allocate_ui_with_layout(
                            egui::vec2(left_w, row_h),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_max_width(left_w);
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                if author_is_persona {
                                    let (sigil_rect, _) = ui.allocate_exact_size(
                                        egui::Vec2::splat(18.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    self.paint_persona_sigil(
                                        ui,
                                        sigil_rect,
                                        author,
                                        work_filter_owned.as_deref(),
                                    );
                                } else if !author.is_empty() {
                                    paint_human_crest(ui, 18.0_f32, palette);
                                }
                                let author_rt = if author_is_persona {
                                    design::medium(&author_name, 11.5_f32).color(author_name_color)
                                } else {
                                    RichText::new(&author_name)
                                        .size(11.5_f32)
                                        .color(author_name_color)
                                };
                                ui.add(
                                    egui::Label::new(author_rt)
                                        .truncate()
                                        .selectable(false)
                                        .sense(egui::Sense::hover()),
                                );
                            },
                        );
                    });
                });
            },
        );

        response.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::SelectableLabel,
                ui.is_enabled(),
                selected,
                format!("{filename} · {size_str}"),
            )
        });
        let path_owned = path.to_owned();
        let ref_owned = reference.to_owned();
        let blob_owned = blob.to_owned();
        let feedback_work = if !work_id.is_empty() {
            work_id.to_owned()
        } else {
            self.work.clone()
        };
        let mut ctx_action: Option<RowAction> = None;
        response.context_menu(|ui| {
            ui.label(
                RichText::new(&path_owned)
                    .monospace()
                    .size(11.0_f32)
                    .color(palette.muted),
            );
            ui.separator();
            if ref_owned.starts_with("asset:") && ui.button("File history…").clicked() {
                ctx_action = Some(RowAction::History(ref_owned.clone()));
                ui.close();
            }
            let can_save = (!blob_owned.is_empty() && size_bytes.is_some())
                || (selected && !self.preview_metadata.is_null());
            if ui
                .add_enabled(can_save, egui::Button::new("Save file…"))
                .on_disabled_hover_text("Retained bytes are unavailable for this revision.")
                .clicked()
            {
                ctx_action = Some(RowAction::Save {
                    reference: ref_owned.clone(),
                    path: path_owned.clone(),
                    blob: blob_owned.clone(),
                    bytes: size_bytes,
                });
                ui.close();
            }
            if ref_owned.starts_with("asset:") && ui.button("Send feedback…").clicked() {
                ctx_action = Some(RowAction::Feedback {
                    reference: ref_owned.clone(),
                    work: feedback_work.clone(),
                });
                ui.close();
            }
            ui.separator();
            if ui.button("Copy path").clicked() {
                ui.ctx().copy_text(path_owned.clone());
                ui.close();
            }
            if ui.button("Copy reference").clicked() {
                ui.ctx().copy_text(ref_owned.clone());
                ui.close();
            }
        });
        let response = response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(credit_hover);
        if clicked_history_rev {
            return Some(RowAction::History(ref_owned));
        }
        ctx_action.or_else(|| response.clicked().then_some(RowAction::Open(ref_owned)))
    }

    pub(super) fn retained_library(&mut self, ui: &mut Ui) {
        let palette = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let before = (
            self.retired_assets,
            self.asset_owner.clone(),
            self.asset_work.clone(),
        );
        let assets_idx = self.cached_assets_index(ui.ctx());
        let initial_cached = self.cached_scope_summary(ui.ctx(), &assets_idx);
        let short_height = ui.available_height() < 280.0_f32;

        // Parse structured filter tokens cleanly so discipline/format chips work alongside
        // free-text search without leaking raw `disc:`/`type:` prefixes into the search input.
        let mut parsed = parse_filter(&self.asset_filter);
        let mut filter_mutated = false;
        let mut clear_all_filters = false;
        let mut reset_scope = false;

        let active_scope_count = usize::from(self.retired_assets)
            + usize::from(!self.asset_owner.is_empty())
            + usize::from(!self.asset_work.is_empty())
            + usize::from(parsed.pegboard_only)
            + usize::from(parsed.tag.is_some());

        // Row 1: Studio search_field + compact folded Scope / Format popover button (flush at sidebar top)
        let mut toggled_disc_from_menu: Option<Discipline> = None;
        let mut clicked_all_from_menu = false;
        let mut toggled_pegboard_from_menu = false;
        let mut toggled_tag_from_menu: Option<&'static str> = None;

        // Shared band height for the Scope button + search field: both are
        // `Align::Center`ed inside it, so they stay vertically centered on each other.
        // Uses last frame's measured search-field height (estimate on first frame).
        let search_row_h_id = ui.id().with("artifact-library-search-row-h");
        let search_row_h = ui
            .data(|d| d.get_temp::<f32>(search_row_h_id))
            .unwrap_or_else(|| {
                ui.text_style_height(&egui::TextStyle::Body).max(18.0_f32) + 10.0_f32
            })
            .max(24.0_f32);

        let search_edited = ui
            .horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                ui.set_min_height(search_row_h);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let scope_active = active_scope_count > 0;
                    let scope_label = if scope_active {
                        format!("Scope · {active_scope_count}")
                    } else {
                        "Scope".to_owned()
                    };
                    let scope_fill = if scope_active {
                        palette.panel.lerp_to_gamma(
                            palette.accent,
                            if dark { 0.18_f32 } else { 0.12_f32 },
                        )
                    } else {
                        palette.header
                    };
                    let scope_ink = if scope_active {
                        palette.ink_on(palette.accent, scope_fill)
                    } else {
                        palette.ink_on(palette.muted, scope_fill)
                    };
                    let scope_text = if scope_active {
                        design::semibold(scope_label, 11.5_f32).color(scope_ink)
                    } else {
                        design::medium(scope_label, 11.5_f32).color(scope_ink)
                    };
                    let scope_btn = egui::Button::new(scope_text)
                    .fill(scope_fill)
                    .stroke(Stroke::new(
                        0.85_f32,
                        if scope_active {
                            palette.border_for(palette.accent)
                        } else {
                            palette.border
                        },
                    ))
                    .corner_radius(5)
                    .min_size(egui::vec2(0.0_f32, 24.0_f32))
                    .wrap_mode(egui::TextWrapMode::Extend);

                    egui::containers::menu::MenuButton::from_button(scope_btn)
                        .config(
                            egui::containers::menu::MenuConfig::new()
                                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
                        )
                        .ui(ui, |ui| {
                            ui.set_min_width(228.0_f32);
                            ui.set_max_width(276.0_f32);
                            self.library_filters(
                                ui,
                                initial_cached.summary.current_count,
                                initial_cached.summary.retired_count,
                            );
                            let menu_cached = self.cached_scope_summary(ui.ctx(), &assets_idx);
                            ui.add_space(6.0_f32);
                            design::divider_h(ui);
                            ui.add_space(4.0_f32);
                            let peg_n = menu_cached.summary.pegboard_count;
                            let peg_lbl = if parsed.pegboard_only {
                                format!("✓ Pegboard Jigs ({peg_n})")
                            } else {
                                format!("Pegboard Jigs ({peg_n})")
                            };
                            if ui
                                .selectable_label(parsed.pegboard_only, peg_lbl)
                                .on_hover_text(
                                    "Filter shared craft tools, scripts, jigs, and notes tagged on the Community Pegboard",
                                )
                                .clicked()
                            {
                                toggled_pegboard_from_menu = true;
                            }
                            if short_height && !menu_cached.summary.disciplines.is_empty() {
                                ui.add_space(6.0_f32);
                                design::divider_h(ui);
                                ui.add_space(4.0_f32);
                                ui.label(design::caption("Discipline", palette.muted));
                                let (all_c, d_c, p_c) = self.discipline_strip(
                                    ui,
                                    &menu_cached.summary,
                                    parsed.disc,
                                    parsed.tag.as_deref(),
                                    parsed.pegboard_only,
                                );
                                clicked_all_from_menu |= all_c;
                                toggled_pegboard_from_menu |= p_c;
                                if d_c.is_some() {
                                    toggled_disc_from_menu = d_c;
                                }
                            }
                            let sub_tags: &[(&'static str, usize, Color32)] =
                                if let Some(d) = parsed.disc {
                                    menu_cached
                                        .summary
                                        .discipline_formats
                                        .get(&d)
                                        .map_or(&[][..], Vec::as_slice)
                                } else {
                                    &menu_cached.summary.format_tags
                                };
                            if !sub_tags.is_empty() {
                                ui.add_space(6.0_f32);
                                design::divider_h(ui);
                                ui.add_space(4.0_f32);
                                ui.label(design::caption("Format", palette.muted));
                                if let Some(t) =
                                    self.format_sub_tags(ui, sub_tags, parsed.tag.as_deref())
                                {
                                    toggled_tag_from_menu = Some(t);
                                }
                            }
                            if active_scope_count > 0 || parsed.has_any() {
                                ui.add_space(6.0_f32);
                                design::divider_h(ui);
                                ui.add_space(4.0_f32);
                                if ui
                                    .small_button("Reset all filters")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    reset_scope = true;
                                    ui.close();
                                }
                            }
                        });

                    let search = ui.with_layout(
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            design::search_field(
                                ui,
                                &mut parsed.text,
                                "Search files…",
                                "artifact-library-search",
                            )
                        },
                    );
                    let measured_h = search.response.rect.height();
                    if measured_h.is_finite() && measured_h > 0.0_f32 {
                        let target_h = measured_h.max(24.0_f32);
                        if (target_h - search_row_h).abs() > 1.0_f32 {
                            let _ = design::update_layout_height_bounded(
                                ui.ctx(),
                                search_row_h_id,
                                target_h,
                            );
                        }
                    }
                    search.inner
                })
                .inner
            })
            .inner;

        if search_edited {
            filter_mutated = true;
        }
        if clicked_all_from_menu {
            parsed.disc = None;
            parsed.tag = None;
            parsed.pegboard_only = false;
            filter_mutated = true;
        }
        if toggled_pegboard_from_menu {
            parsed.pegboard_only = !parsed.pegboard_only;
            if parsed.pegboard_only {
                self.artifact_folders.directory.clear();
            }
            filter_mutated = true;
        }
        if let Some(disc) = toggled_disc_from_menu {
            if parsed.disc == Some(disc) {
                parsed.disc = None;
                parsed.tag = None;
            } else {
                parsed.disc = Some(disc);
                parsed.tag = None;
                self.artifact_folders.directory.clear();
            }
            filter_mutated = true;
        }
        if let Some(tag) = toggled_tag_from_menu {
            if parsed.tag.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(tag)) {
                parsed.tag = None;
            } else {
                parsed.tag = Some(tag.to_owned());
                self.artifact_folders.directory.clear();
            }
            filter_mutated = true;
        }
        if filter_mutated {
            self.asset_filter = compose_filter(
                parsed.disc,
                parsed.tag.as_deref(),
                parsed.pegboard_only,
                &parsed.text,
            );
        }

        let scope_changed = before
            != (
                self.retired_assets,
                self.asset_owner.clone(),
                self.asset_work.clone(),
            );
        if scope_changed {
            self.artifact_folders.directory.clear();
        }

        let summary_arc = if scope_changed || filter_mutated {
            self.cached_scope_summary(ui.ctx(), &assets_idx)
        } else {
            Arc::clone(&initial_cached)
        };
        let summary = &summary_arc.summary;

        // Row 2 (normal height): wrapped discipline & Pegboard Jigs filter strip
        if !short_height && (!summary.disciplines.is_empty() || parsed.pegboard_only) {
            ui.add_space(3.0_f32);
            let (all_clicked, toggled_disc, toggled_pegboard) = self.discipline_strip(
                ui,
                summary,
                parsed.disc,
                parsed.tag.as_deref(),
                parsed.pegboard_only,
            );
            if all_clicked
                && (parsed.disc.is_some() || parsed.tag.is_some() || parsed.pegboard_only)
            {
                parsed.disc = None;
                parsed.tag = None;
                parsed.pegboard_only = false;
                self.asset_filter = compose_filter(
                    parsed.disc,
                    parsed.tag.as_deref(),
                    parsed.pegboard_only,
                    &parsed.text,
                );
            } else if toggled_pegboard {
                parsed.pegboard_only = !parsed.pegboard_only;
                if parsed.pegboard_only {
                    self.artifact_folders.directory.clear();
                }
                self.asset_filter = compose_filter(
                    parsed.disc,
                    parsed.tag.as_deref(),
                    parsed.pegboard_only,
                    &parsed.text,
                );
            } else if let Some(disc) = toggled_disc {
                if parsed.disc == Some(disc) {
                    parsed.disc = None;
                    parsed.tag = None;
                } else {
                    parsed.disc = Some(disc);
                    parsed.tag = None;
                    self.artifact_folders.directory.clear();
                }
                self.asset_filter = compose_filter(
                    parsed.disc,
                    parsed.tag.as_deref(),
                    parsed.pegboard_only,
                    &parsed.text,
                );
            }
        }

        // Compact active scope/format pills (only shown when secondary filters are active)
        let mut clear_retired = false;
        let mut clear_owner = false;
        let mut clear_work = false;
        let mut clear_tag = false;
        let mut clear_pegboard = false;
        if self.retired_assets
            || !self.asset_owner.is_empty()
            || !self.asset_work.is_empty()
            || parsed.pegboard_only
            || parsed.tag.is_some()
        {
            ui.add_space(2.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(3.0_f32, 2.0_f32);
                ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 1.0_f32);
                if parsed.pegboard_only
                    && dismissible_chip(ui, "Pegboard Jigs", TEAL, palette, dark)
                {
                    clear_pegboard = true;
                }
                if self.retired_assets
                    && dismissible_chip(ui, "Retired", palette.amber, palette, dark)
                {
                    clear_retired = true;
                }
                if !self.asset_work.is_empty() {
                    let wlabel = widgets::short_text(&self.work_name(&self.asset_work), 18);
                    if dismissible_chip(ui, &wlabel, TEAL, palette, dark) {
                        clear_work = true;
                    }
                }
                if !self.asset_owner.is_empty() {
                    let plabel = widgets::short_text(self.label(&self.asset_owner), 16);
                    let pcol = self.color(&self.asset_owner);
                    if dismissible_chip(ui, &plabel, pcol, palette, dark) {
                        clear_owner = true;
                    }
                }
                if let Some(tag) = parsed.tag.as_deref() {
                    let (canonical, col) = summary
                        .format_tags
                        .iter()
                        .find(|(t, _, _)| t.eq_ignore_ascii_case(tag))
                        .map(|&(t, _, c)| (t, c))
                        .unwrap_or_else(|| format_tag_pill(tag));
                    if dismissible_chip(ui, canonical, col, palette, dark) {
                        clear_tag = true;
                    }
                }
            });
        }

        if clear_retired {
            self.retired_assets = false;
            self.artifact_folders.directory.clear();
        }
        if clear_work {
            self.asset_work.clear();
            self.artifact_folders.directory.clear();
        }
        if clear_owner {
            self.asset_owner.clear();
            self.artifact_folders.directory.clear();
        }
        if clear_pegboard {
            parsed.pegboard_only = false;
            self.asset_filter = compose_filter(
                parsed.disc,
                parsed.tag.as_deref(),
                parsed.pegboard_only,
                &parsed.text,
            );
        }
        if clear_tag {
            parsed.tag = None;
            self.asset_filter = compose_filter(
                parsed.disc,
                parsed.tag.as_deref(),
                parsed.pegboard_only,
                &parsed.text,
            );
        }

        let summary_arc = if clear_retired || clear_work || clear_owner || clear_tag {
            self.cached_scope_summary(ui.ctx(), &assets_idx)
        } else {
            summary_arc
        };
        let summary = &summary_arc.summary;

        let search = !self.asset_filter.trim().is_empty();

        ui.add_space(2.0_f32);
        design::divider_h(ui);
        ui.add_space(2.0_f32);

        // O(1) cached filtered rows, folder discipline dots & extension tallies
        let view = self.cached_library_view(ui.ctx(), &assets_idx, summary);

        // Location breadcrumb + item count row with strict clipping clearance and automatic
        // stacking when inside a subfolder or narrow sidebar so breadcrumbs never collide with counts.
        let avail_w = ui.available_width().max(40.0_f32);
        if search {
            egui::Sides::new()
                .height(24.0_f32)
                .shrink_left()
                .spacing(6.0_f32)
                .show(
                    ui,
                    |ui| {
                        let count_resp = ui.add(
                            egui::Label::new(
                                design::mono_bold(
                                    counted(view.total as u64, "match", "matches"),
                                    11.0_f32,
                                )
                                .color(palette.muted),
                            )
                            .truncate(),
                        );
                        if !view.ext_hover.is_empty() {
                            count_resp.on_hover_text(&view.ext_hover);
                        }
                    },
                    |ui| {
                        if ui
                            .small_button("Clear")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            clear_all_filters = true;
                        }
                    },
                );
        } else {
            let count_galley = egui::WidgetText::from(
                RichText::new(&view.browse_count_text)
                    .monospace()
                    .size(10.5_f32)
                    .color(palette.muted),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            );
            let count_w = count_galley.size().x.ceil();
            let gap = 8.0_f32;
            let in_subfolder = !self.artifact_folders.directory.is_empty();
            let min_crumb_w = if in_subfolder {
                let depth = self
                    .artifact_folders
                    .directory
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .count();
                // Reserve comfortable width for `↑ Up`, `Library ›`, and each subfolder segment.
                112.0_f32 + (depth as f32) * 76.0_f32
            } else {
                76.0_f32
            };
            let row_h = 24.0_f32;

            if avail_w >= min_crumb_w + count_w + gap {
                let (_, row_rect) = ui.allocate_space(egui::vec2(avail_w, row_h));
                let left_w = (avail_w - count_w - gap).max(24.0_f32);
                let left_rect = egui::Rect::from_min_size(row_rect.min, egui::vec2(left_w, row_h));
                let right_rect = egui::Rect::from_min_max(
                    egui::pos2(
                        (row_rect.right() - count_w).max(left_rect.right() + gap),
                        row_rect.top(),
                    ),
                    row_rect.max,
                );
                let mut crumb_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("artifact-library-location")
                        .max_rect(left_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                crumb_ui.set_clip_rect(left_rect.intersect(ui.clip_rect()));
                crumb_ui.spacing_mut().interact_size.y = row_h;
                self.artifact_folders
                    .location(&mut crumb_ui, "Library", false);

                let count_resp = ui.interact(
                    right_rect,
                    ui.id().with("artifact-browse-count"),
                    egui::Sense::hover(),
                );
                let count_sz = count_galley.size();
                ui.painter()
                    .with_clip_rect(right_rect.intersect(ui.clip_rect()))
                    .galley(
                        egui::pos2(
                            right_rect.right() - count_sz.x,
                            right_rect.center().y - count_sz.y * 0.5_f32,
                        ),
                        count_galley,
                        palette.muted,
                    );
                if !view.ext_hover.is_empty() {
                    count_resp.on_hover_text(&view.ext_hover);
                }
            } else {
                let (_, crumb_rect) = ui.allocate_space(egui::vec2(avail_w, row_h));
                let mut crumb_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("artifact-library-location")
                        .max_rect(crumb_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                crumb_ui.set_clip_rect(crumb_rect.intersect(ui.clip_rect()));
                crumb_ui.spacing_mut().interact_size.y = row_h;
                self.artifact_folders
                    .location(&mut crumb_ui, "Library", false);

                ui.add_space(1.0_f32);
                let count_h = count_galley.size().y.ceil().max(14.0_f32);
                let (count_rect, count_resp) =
                    ui.allocate_exact_size(egui::vec2(avail_w, count_h), egui::Sense::hover());
                let trunc_galley = if count_galley.size().x <= avail_w {
                    count_galley
                } else {
                    egui::WidgetText::from(
                        RichText::new(&view.browse_count_text)
                            .monospace()
                            .size(10.5_f32)
                            .color(palette.muted),
                    )
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Truncate),
                        avail_w,
                        egui::FontSelection::Default,
                    )
                };
                let trunc_sz = trunc_galley.size();
                ui.painter()
                    .with_clip_rect(count_rect.intersect(ui.clip_rect()))
                    .galley(
                        egui::pos2(
                            count_rect.left(),
                            count_rect.center().y - trunc_sz.y * 0.5_f32,
                        ),
                        trunc_galley,
                        palette.muted,
                    );
                if !view.ext_hover.is_empty() {
                    count_resp.on_hover_text(&view.ext_hover);
                }
            }
        }

        ui.add_space(2.0_f32);
        let mut open_directory: Option<String> = None;
        let mut row_action: Option<RowAction> = None;
        let mut show_current = false;
        let mut go_root = false;

        if self.snapshot.status.is_null() || (self.polling && self.snapshot.assets.is_empty()) {
            design::state_card(
                ui,
                design::StateKind::Loading,
                "Indexing retained artifacts…",
                "Reading versions, paths, and authorship.",
                |_| {},
            );
        } else if view.rows.is_empty() {
            let has_scope_filter =
                !self.asset_owner.is_empty() || !self.asset_work.is_empty();
            let in_subfolder = !search && !self.artifact_folders.directory.is_empty();
            let (empty_title, empty_detail) = if search {
                (
                    "No matching artifacts",
                    if summary.total_in_scope > 0 {
                        format!(
                            "Clear search or switch discipline to browse {} in scope.",
                            counted(summary.total_in_scope as u64, "file", "files")
                        )
                    } else {
                        "No files match under the selected persona or activity scope.".to_owned()
                    },
                )
            } else if self.retired_assets {
                (
                    "No retired artifacts",
                    "No files have been retired under the current scope.".to_owned(),
                )
            } else if has_scope_filter {
                (
                    "No files in this scope",
                    "Widen the persona or activity scope above to inspect other artifacts."
                        .to_owned(),
                )
            } else if in_subfolder {
                (
                    "Empty folder",
                    "No retained files remain in this folder.".to_owned(),
                )
            } else {
                (
                    "No retained artifacts yet",
                    "Files created, imported, or delivered by personas appear here automatically."
                        .to_owned(),
                )
            };
            design::state_card(
                ui,
                design::StateKind::Empty,
                empty_title,
                &empty_detail,
                |ui| {
                    if search
                        && ui
                            .small_button("Clear search")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        clear_all_filters = true;
                    }
                    if has_scope_filter
                        && ui
                            .small_button("Reset scope")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        reset_scope = true;
                    }
                    if in_subfolder
                        && ui
                            .small_button("Library root")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        go_root = true;
                    }
                    if self.retired_assets
                        && summary.current_count > 0
                        && ui
                            .small_button(format!("Show current ({})", summary.current_count))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        show_current = true;
                    }
                },
            );
        } else {
            let show_work = self.home_index.activities.len() > 1 && self.asset_work.is_empty();
            let three_lines = search || show_work;
            let body_h = ui.text_style_height(&egui::TextStyle::Body).max(18.0_f32);
            let small_h = ui.text_style_height(&egui::TextStyle::Small).max(15.0_f32);
            let sub_h = if three_lines { small_h + 3.0_f32 } else { 0.0_f32 };
            let desired_card_h = 2.0_f32 * f32::from(CARD_PADDING_V)
                + body_h
                + 3.0_f32
                + sub_h
                + 19.0_f32.max(small_h)
                + 2.0_f32;
            let shared_floor = self.compact_artifact_height(ui, three_lines) * 0.72_f32;
            let row_stride = (desired_card_h + CARD_GAP).max(shared_floor);
            let card_height = (row_stride - CARD_GAP).max(46.0_f32);

            let scroll = egui::Id::new((
                "library-folder-rows",
                &self.artifact_folders.directory,
                &view.raw_filter,
                self.retired_assets,
                &self.asset_owner,
                &self.asset_work,
            ));
            let scroll_max_h = (ui.available_height() - 6.0_f32).max(40.0_f32);
            const FOLDER_CARD_H: f32 = 38.0_f32;
            let folder_stride = FOLDER_CARD_H + CARD_GAP;
            let prefix_folders = view
                .rows
                .iter()
                .take_while(|r| matches!(r, Entry::Folder { .. }))
                .count();
            let file_count = view.rows.len().saturating_sub(prefix_folders);
            let folders_total_h = prefix_folders as f32 * folder_stride;
            let files_total_h = file_count as f32 * row_stride;
            let total_h = folders_total_h + files_total_h + 10.0_f32;

            let scroll_out = egui::ScrollArea::vertical()
                .id_salt(scroll)
                .max_height(scroll_max_h)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                .auto_shrink([false, false])
                .show_viewport(ui, |ui, viewport| {
                    ui.spacing_mut().item_spacing.y = 0.0_f32;
                    // 8px right gutter: keep the floating scrollbar off the folder cards.
                    egui::Frame::new()
                        .inner_margin(egui::Margin {
                            left: 0,
                            right: 8,
                            top: 0,
                            bottom: 0,
                        })
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 0.0_f32;
                            let content_w = ui.available_width().max(1.0_f32);
                            let vy0 = viewport.min.y.max(0.0_f32);
                            let vy1 = viewport.max.y.max(vy0);

                            let f1 = if prefix_folders == 0 || vy1 <= 0.0_f32 {
                                0
                            } else {
                                ((vy1 / folder_stride).ceil() as usize).min(prefix_folders)
                            };
                            let f0 = if prefix_folders == 0 || vy0 >= folders_total_h {
                                f1
                            } else {
                                ((vy0 / folder_stride).floor() as usize).min(f1)
                            };

                            let fy0 = (vy0 - folders_total_h).max(0.0_f32);
                            let fy1 = (vy1 - folders_total_h).max(0.0_f32);
                            let m1 = if file_count == 0 || vy1 <= folders_total_h {
                                0
                            } else {
                                ((fy1 / row_stride).ceil() as usize).min(file_count)
                            };
                            let m0 = if file_count == 0 || vy0 >= folders_total_h + files_total_h {
                                m1
                            } else {
                                ((fy0 / row_stride).floor() as usize).min(m1)
                            };

                            let mut cur_y = 0.0_f32;
                            if f0 < f1 {
                                let pad = f0 as f32 * folder_stride;
                                if pad > 0.0_f32 {
                                    ui.allocate_space(egui::vec2(content_w, pad));
                                }
                                for i in f0..f1 {
                                    if let Entry::Folder { name, files } = &view.rows[i] {
                                        let discs = view
                                            .folder_discs
                                            .get(name.as_str())
                                            .map_or(&[][..], Vec::as_slice);
                                        ui.push_id(("folder", name), |ui| {
                                            if let Some(dir) = self.folder_row(
                                                ui,
                                                name,
                                                *files,
                                                discs,
                                                FOLDER_CARD_H,
                                            ) {
                                                open_directory = Some(dir);
                                            }
                                        });
                                        ui.add_space(CARD_GAP);
                                    }
                                }
                                cur_y = f1 as f32 * folder_stride;
                            }

                            if m0 < m1 {
                                let target_y = folders_total_h + m0 as f32 * row_stride;
                                let gap = (target_y - cur_y).max(0.0_f32);
                                if gap > 0.0_f32 {
                                    ui.allocate_space(egui::vec2(content_w, gap));
                                }
                                for rel in m0..m1 {
                                    if let Entry::File(index) = &view.rows[prefix_folders + rel] {
                                        let (Some(asset), Some(indexed)) = (
                                            self.snapshot.assets.get(*index),
                                            assets_idx.items.get(*index),
                                        ) else {
                                            continue;
                                        };
                                        ui.push_id(s(asset, "reference"), |ui| {
                                            if let Some(act) = self.specimen_file_row(
                                                ui,
                                                asset,
                                                indexed,
                                                card_height,
                                                three_lines,
                                                show_work,
                                            ) {
                                                row_action = Some(act);
                                            }
                                        });
                                        ui.add_space(CARD_GAP);
                                    }
                                }
                                cur_y = folders_total_h + m1 as f32 * row_stride;
                            }

                            let trailing = (total_h - cur_y).max(0.0_f32);
                            if trailing > 0.0_f32 {
                                ui.allocate_space(egui::vec2(content_w, trailing));
                            }
                        });
                });
            if scroll_out.content_size.y > scroll_out.inner_rect.height() + 2.0_f32
                && scroll_out.state.offset.y + scroll_out.inner_rect.height()
                    < scroll_out.content_size.y - 2.0_f32
            {
                super::workspace::paint_bottom_scroll_fade(
                    ui,
                    scroll_out.inner_rect,
                    palette.panel,
                );
            }
        }

        if let Some(act) = row_action {
            match act {
                RowAction::Open(reference) => self.open_resource(ui.ctx(), reference),
                RowAction::History(reference) => self.open_file_history(ui.ctx(), &reference),
                RowAction::Save {
                    reference,
                    path,
                    blob,
                    bytes,
                } => {
                    if self.selected_reference == reference && !self.preview_metadata.is_null() {
                        self.save_artifact(None);
                    } else {
                        self.save_listed_artifact(&reference, &path, &blob, bytes);
                    }
                }
                RowAction::Feedback { reference, work } => {
                    self.asset_feedback
                        .open(ui.ctx(), &self.root, &reference, &work);
                }
            }
        }

        if let Some(dir) = open_directory {
            self.artifact_folders.directory = dir;
        }
        if clear_all_filters {
            self.asset_filter.clear();
        }
        if reset_scope {
            self.asset_filter.clear();
            self.asset_owner.clear();
            self.asset_work.clear();
            self.retired_assets = false;
            self.artifact_folders.directory.clear();
        }
        if go_root {
            self.artifact_folders.directory.clear();
        }
        if show_current {
            self.retired_assets = false;
            self.artifact_folders.directory.clear();
        }
        // Keep active file preview alive while searching, filtering, or browsing folders.
    }
}

fn dismissible_chip(
    ui: &mut Ui,
    label: &str,
    tone: Color32,
    palette: theme::Palette,
    dark: bool,
) -> bool {
    let fill = palette
        .panel
        .lerp_to_gamma(tone, if dark { 0.18_f32 } else { 0.12_f32 });
    let ink = palette.ink_on(tone, fill);
    let mut job = egui::text::LayoutJob::default();
    job.append(
        label,
        0.0_f32,
        egui::TextFormat::simple(FontId::new(10.5_f32, theme::font_semibold()), ink),
    );
    job.append(
        " ×",
        0.0_f32,
        egui::TextFormat::simple(
            FontId::new(10.0_f32, theme::font_mono_bold()),
            palette.ink_on(palette.muted, fill),
        ),
    );
    ui.add(
        egui::Button::new(job)
            .fill(fill)
            .stroke(Stroke::new(0.8_f32, palette.border_for(tone)))
            .corner_radius(4)
            .min_size(egui::vec2(0.0_f32, 19.0_f32))
            .small(),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .on_hover_text(format!("Clear {label} filter"))
    .clicked()
}

fn paint_calm_filter_chip(
    ui: &mut Ui,
    label: &str,
    count: usize,
    color: Color32,
    active: bool,
    palette: theme::Palette,
    dark: bool,
) -> egui::Response {
    let fill = if active {
        palette
            .panel
            .lerp_to_gamma(color, if dark { 0.22_f32 } else { 0.14_f32 })
    } else {
        palette.field
    };
    let dot_ink = palette.ink_on(color, fill);
    let label_col = if active {
        palette.ink_on(palette.text, fill)
    } else {
        palette.ink_on(palette.muted, fill)
    };
    let count_col = if active {
        dot_ink
    } else {
        palette.ink_on(palette.muted_subtle(), fill)
    };
    let mut job = egui::text::LayoutJob::default();
    job.append(
        label,
        0.0_f32,
        egui::TextFormat::simple(
            FontId::new(
                11.0_f32,
                if active {
                    theme::font_semibold()
                } else {
                    theme::font_medium()
                },
            ),
            label_col,
        ),
    );
    job.append(
        &format!(" {count}"),
        0.0_f32,
        egui::TextFormat::simple(
            if active {
                FontId::new(10.0_f32, theme::font_mono_bold())
            } else {
                FontId::monospace(10.0_f32)
            },
            count_col,
        ),
    );
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    let dot_d = 5.0_f32;
    let dot_gap = 5.0_f32;
    let pad_x = 6.0_f32;
    let sz = egui::vec2(
        (pad_x * 2.0_f32 + dot_d + dot_gap + galley.size().x).ceil(),
        (galley.size().y + 5.0_f32).max(20.0_f32).ceil(),
    );
    let (rect, resp) = ui.allocate_exact_size(sz, egui::Sense::click());
    let hovered = resp.hovered() || resp.has_focus();
    let paint_fill = if !active && hovered {
        palette.hover
    } else {
        fill
    };
    let stroke = if active {
        Stroke::new(1.1_f32, dot_ink)
    } else if hovered {
        Stroke::new(0.85_f32, palette.border)
    } else {
        Stroke::new(0.75_f32, palette.hairline)
    };
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(rect, 4.0_f32, paint_fill, stroke, egui::StrokeKind::Inside);
        let dot_c = egui::pos2(rect.left() + pad_x + dot_d * 0.5_f32, rect.center().y);
        painter.circle_filled(dot_c, dot_d * 0.5_f32, dot_ink);
        let text_x = rect.left() + pad_x + dot_d + dot_gap;
        painter.galley(
            egui::pos2(text_x, rect.center().y - galley.size().y * 0.5_f32),
            galley,
            label_col,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn paint_micro_pill(
    ui: &mut Ui,
    text: &str,
    fg: Color32,
    bg: Color32,
    border: Color32,
) {
    let galley = egui::WidgetText::from(design::mono_bold(text, 9.5_f32)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let pad = egui::vec2(4.5_f32, 1.5_f32);
    let size = egui::vec2(
        galley.size().x + pad.x * 2.0_f32,
        galley.size().y + pad.y * 2.0_f32,
    );
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter()
        .rect(rect, 4, bg, Stroke::new(0.75_f32, border), egui::StrokeKind::Inside);
    ui.painter().galley(
        egui::pos2(
            rect.left() + pad.x,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        fg,
    );
}

fn paint_human_crest(ui: &mut Ui, size: f32, palette: theme::Palette) {
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    ui.painter().rect_filled(rect, 5, palette.plinth);
    ui.painter().rect_stroke(
        rect,
        5,
        Stroke::new(0.75_f32, palette.border),
        egui::StrokeKind::Inside,
    );
    theme::paint_icon(
        ui.painter(),
        rect.shrink(3.5_f32),
        Icon::People,
        palette.ink_on(palette.muted, palette.plinth),
    );
}

fn path_ext_lower(path: &str) -> String {
    let filename = path.rsplit('/').next().unwrap_or(path);
    filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_gerber_ext(ext: &str) -> bool {
    matches!(
        ext,
        "gbr"
            | "ger"
            | "gerber"
            | "gbrjob"
            | "gtl"
            | "gbl"
            | "gts"
            | "gbs"
            | "gto"
            | "gbo"
            | "gtp"
            | "gbp"
            | "gko"
            | "gml"
            | "gm1"
            | "exc"
    ) || probe::is_numbered_gerber_ext(ext)
}

fn is_pcb_cam_ext(ext: &str) -> bool {
    matches!(
        ext,
        "kicad_pcb"
            | "kicad_mod"
            | "kicad_pro"
            | "kicad_prl"
            | "pcb"
            | "brd"
            | "dsn"
            | "ses"
            | "drl"
            | "xln"
            | "pos"
            | "cpl"
            | "ipc"
            | "gcode"
            | "nc"
            | "tap"
    )
}

fn is_3d_cad_ext(ext: &str) -> bool {
    matches!(
        ext,
        "stl" | "scad" | "obj" | "step" | "stp" | "dxf" | "iges" | "igs" | "glb" | "gltf"
            | "blend" | "fcstd" | "3mf"
    )
}

fn is_schematic_ext(ext: &str) -> bool {
    matches!(
        ext,
        "kicad_sch" | "kicad_sym" | "kicad_wks" | "sch" | "cir" | "spice" | "sp" | "net" | "asc"
            | "vcd"
    )
}

fn is_data_ext(ext: &str) -> bool {
    matches!(
        ext,
        "csv"
            | "tsv"
            | "json"
            | "jsonl"
            | "ndjson"
            | "yaml"
            | "yml"
            | "toml"
            | "xml"
            | "xlsx"
            | "xls"
            | "xlsm"
            | "xlsb"
            | "ods"
            | "sqlite"
            | "sqlite3"
            | "db"
            | "h5"
            | "hdf5"
            | "hdf"
            | "parquet"
    )
}

fn is_media_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png"
            | "jpg"
            | "jpeg"
            | "svg"
            | "webp"
            | "gif"
            | "bmp"
            | "tiff"
            | "tif"
            | "ico"
            | "qoi"
            | "tga"
            | "hdr"
            | "avif"
            | "exr"
            | "psd"
            | "wav"
            | "mp3"
            | "ogg"
            | "flac"
            | "m4a"
            | "aac"
            | "mp4"
            | "mov"
            | "webm"
            | "avi"
            | "mkv"
            | "mid"
            | "midi"
    )
}

fn is_doc_ext(ext: &str) -> bool {
    matches!(
        ext,
        "md" | "markdown" | "txt" | "rst" | "pdf" | "html" | "htm" | "rtf" | "doc" | "docx"
            | "odt" | "epub" | "tex" | "log"
    )
}

fn is_code_ext(ext: &str) -> bool {
    matches!(
        ext,
        "py" | "rs"
            | "js"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "jsx"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "c"
            | "cc"
            | "cpp"
            | "cxx"
            | "h"
            | "hh"
            | "hpp"
            | "go"
            | "java"
            | "kt"
            | "rb"
            | "lua"
            | "pl"
            | "awk"
            | "sql"
            | "cmake"
            | "mk"
            | "s"
            | "asm"
            | "ld"
            | "wasm"
            | "wat"
            | "v"
            | "sv"
            | "vhd"
            | "vhdl"
            | "css"
            | "scss"
            | "ini"
            | "cfg"
            | "conf"
    )
}

fn is_archive_ext(ext: &str) -> bool {
    matches!(
        ext,
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "zst"
    )
}

fn parse_discipline_filter(filter: &str) -> Option<Discipline> {
    let trimmed = filter.trim();
    let prefix = trimmed.get(..5)?;
    if !prefix.eq_ignore_ascii_case("disc:") {
        return None;
    }
    Discipline::from_key(&trimmed[5..])
}

fn parse_format_tag(filter: &str) -> Option<&str> {
    let trimmed = filter.trim();
    let prefix = trimmed.get(..5)?;
    if !prefix.eq_ignore_ascii_case("type:") {
        return None;
    }
    let tag = trimmed[5..].trim();
    (!tag.is_empty() && !tag.contains(' ')).then_some(tag)
}

fn format_tag_rank(tag: &str) -> usize {
    match tag {
        "GBR" | "CAM" | "DRL" => 0,
        "PCB" | "SCH" | "EDA" => 1,
        "STL" | "STEP" | "CAD" | "OBJ" | "GLB" => 2,
        "RS" | "PY" | "TS" | "JS" | "CODE" => 3,
        "MD" | "PDF" | "HTML" | "DOC" => 4,
        "JSON" | "CSV" | "YAML" | "TOML" | "DATA" => 5,
        "PNG" | "SVG" | "JPG" | "IMG" => 6,
        "ZIP" | "TAR" => 7,
        _ => 10,
    }
}

fn format_tag_hint(tag: &str, count: usize, active: bool) -> String {
    if active {
        return format!("Click to clear {tag} filter");
    }
    let files = counted(count as u64, "file", "files");
    match tag {
        "GBR" | "GERBER" => {
            format!("Show {files} · Gerber PCB artwork layers (.gbr, .gtl, .gbl, .gko…)")
        }
        "CAM" | "DRL" => format!("Show {files} · CAM manufacturing (Gerber & drill)"),
        "PCB" | "SCH" | "EDA" => format!("Show {files} · EDA schematics, PCB layouts & netlists"),
        "STL" | "STEP" | "CAD" => format!("Show {files} · CAD / 3D geometry"),
        _ => format!("Show {files} tagged {tag}"),
    }
}

fn format_tag_pill(tag: &str) -> (&'static str, Color32) {
    if tag.eq_ignore_ascii_case("gerber") || tag.eq_ignore_ascii_case("gbr") {
        return ("GBR", GERBER_COLOR);
    }
    let sample = match tag.to_ascii_uppercase().as_str() {
        "MD" => "a.md",
        "RS" => "a.rs",
        "PY" => "a.py",
        "JS" => "a.js",
        "TS" => "a.ts",
        "CODE" => "a.rs",
        "JSON" => "a.json",
        "CSV" => "a.csv",
        "DATA" => "a.json",
        "PDF" => "a.pdf",
        "HTML" => "a.html",
        "DOC" => "a.pdf",
        "STL" | "CAD" => "a.stl",
        "CAM" => "a.gbrjob",
        "DRL" => "a.drl",
        "PCB" | "EDA" => "a.kicad_pcb",
        "SCH" => "a.kicad_sch",
        "PNG" | "IMG" => "a.png",
        "SVG" => "a.svg",
        "ZIP" => "a.zip",
        _ => "a.bin",
    };
    let probed = probe_path(sample, None);
    (probed.tag, probed.color)
}
