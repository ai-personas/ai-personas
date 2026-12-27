pub mod ledger;
pub mod engines;
pub mod service;
pub mod ui;

use crate::desktop::renderers::probe::FileProbe;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

/// Inline byte caps for `PreviewPayload` stored inside `Arc<DeltaResult>`.
/// Larger revisions fall back to `PreviewBytes::Deferred` and are fetched on
/// demand via `DeltaService::get_or_request_blob_state`.
pub const PREVIEW_INLINE_AFTER_MAX_BYTES: usize = 256 * 1024;
pub const PREVIEW_INLINE_BEFORE_MAX_BYTES: usize = 128 * 1024;

#[inline]
pub fn revision_id_for_asset(version_rowid: i64) -> u64 {
    (version_rowid as u64) & !(1u64 << 63)
}

#[inline]
pub fn revision_id_for_workspace(event_seq: i64) -> u64 {
    (event_seq as u64) | (1u64 << 63)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevisionSource {
    Asset {
        asset_id: String,
        revision: i64,
        tool: String,
    },
    Workspace {
        tool: String,
        path_rev: u32,
        replacements: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Modified,
    MetadataOnly,
    PathRecreated,
    Retired,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSnapshotRef {
    pub path: String,
    pub blob_digest: String,
    pub bytes: Option<u64>,
    pub media: String,
    pub reference: String,
}

#[derive(Clone, Debug)]
pub struct FileRevision {
    pub id: u64,
    pub created: i64,
    pub sort_order: i64,
    pub persona_id: String,
    pub content_author: String,
    pub work_id: String,
    pub source: RevisionSource,
    pub change_kind: ChangeKind,
    pub previous: Option<FileSnapshotRef>,
    pub current: FileSnapshotRef,
    pub description: String,
    pub delivery_refs: Vec<String>,
}

impl FileRevision {
    pub fn short_name(&self) -> &str {
        let trimmed = self.current.path.trim_end_matches(['/', '\\']);
        trimmed
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(self.current.path.as_str())
    }

    pub fn ext(&self) -> String {
        Path::new(self.short_name())
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default()
    }

    pub fn rev_badge(&self) -> String {
        match &self.source {
            RevisionSource::Asset {
                asset_id, revision, ..
            } => {
                if *revision <= 1 {
                    format!("v{revision}")
                } else {
                    let prev_rev = self
                        .previous
                        .as_ref()
                        .and_then(|p| p.reference.strip_prefix("asset:"))
                        .and_then(|rest| rest.rsplit_once('@'))
                        .filter(|(id, _)| *id == asset_id.as_str())
                        .and_then(|(_, rev_str)| rev_str.parse::<i64>().ok())
                        .unwrap_or(revision - 1);
                    format!("v{prev_rev}\u{2192}v{revision}")
                }
            }
            RevisionSource::Workspace { tool, path_rev, .. } => {
                if *path_rev <= 1 && self.previous.is_none() {
                    "new".to_owned()
                } else if tool == "workspace.edit" {
                    format!("edit #{path_rev}")
                } else {
                    format!("write #{path_rev}")
                }
            }
        }
    }

    pub fn byte_delta(&self) -> Option<i64> {
        let curr = i64::try_from(self.current.bytes?).ok()?;
        let prev = match &self.previous {
            Some(p) => i64::try_from(p.bytes?).ok()?,
            None => 0,
        };
        curr.checked_sub(prev)
    }

    pub fn delta_key(&self) -> DeltaKey {
        DeltaKey {
            path: self.current.path.clone(),
            prev_digest: self.previous.as_ref().map(|p| p.blob_digest.clone()),
            curr_digest: self.current.blob_digest.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct FileRevisionLedger {
    pub generation: u64,
    pub revisions: Arc<Vec<FileRevision>>,
    pub by_persona: BTreeMap<String, Vec<usize>>,
    pub by_path: BTreeMap<String, Vec<usize>>,
    pub by_work: BTreeMap<String, Vec<usize>>,
    pub by_asset_handle: BTreeMap<String, usize>,
    pub by_delivery_ref: BTreeMap<String, Vec<usize>>,
    pub persona_counts: Vec<(String, usize)>,
    pub(crate) by_id: Arc<HashMap<u64, usize>>,
}

impl Default for FileRevisionLedger {
    fn default() -> Self {
        Self {
            generation: 0,
            revisions: Arc::new(Vec::new()),
            by_persona: BTreeMap::new(),
            by_path: BTreeMap::new(),
            by_work: BTreeMap::new(),
            by_asset_handle: BTreeMap::new(),
            by_delivery_ref: BTreeMap::new(),
            persona_counts: Vec::new(),
            by_id: Arc::new(HashMap::new()),
        }
    }
}

impl FileRevisionLedger {
    pub fn latest_revisions(&self, limit: usize) -> Vec<&FileRevision> {
        self.revisions.iter().rev().take(limit).collect()
    }

    pub fn latest_for_persona(&self, persona_id: &str) -> Option<&FileRevision> {
        self.by_persona
            .get(persona_id)
            .and_then(|idxs| idxs.last().copied())
            .and_then(|idx| self.revisions.get(idx))
    }

    pub fn path_revisions(&self, path: &str) -> Vec<&FileRevision> {
        self.by_path
            .get(path)
            .map(|idxs| {
                idxs.iter()
                    .filter_map(|&idx| self.revisions.get(idx))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn persona_revision_count(&self, persona_id: &str) -> usize {
        self.by_persona.get(persona_id).map_or(0, Vec::len)
    }

    pub fn work_revision_indices(&self, work_id: &str) -> &[usize] {
        self.by_work.get(work_id).map_or(&[], Vec::as_slice)
    }

    pub fn work_revision_count(&self, work_id: &str) -> usize {
        self.by_work.get(work_id).map_or(0, Vec::len)
    }

    pub fn latest_for_work(&self, work_id: &str, max: usize) -> Vec<&FileRevision> {
        self.work_revision_indices(work_id)
            .iter()
            .rev()
            .take(max)
            .filter_map(|&idx| self.revisions.get(idx))
            .collect()
    }

    pub fn latest_indices_for_work(&self, work_id: &str, max: usize) -> &[usize] {
        match self.by_work.get(work_id) {
            Some(idxs) => {
                let start = idxs.len().saturating_sub(max);
                &idxs[start..]
            }
            None => &[],
        }
    }

    pub fn revision_by_id(&self, id: u64) -> Option<&FileRevision> {
        self.by_id
            .get(&id)
            .copied()
            .and_then(|idx| self.revisions.get(idx))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeltaKey {
    pub path: String,
    pub prev_digest: Option<String>,
    pub curr_digest: String,
}

impl DeltaKey {
    /// Zero-allocation check verifying this key corresponds to `rev`.
    #[inline]
    pub fn matches_rev(&self, rev: &FileRevision) -> bool {
        self.curr_digest == rev.current.blob_digest
            && self.prev_digest.as_deref()
                == rev.previous.as_ref().map(|p| p.blob_digest.as_str())
            && self.path == rev.current.path
    }
}

#[derive(Clone, Debug)]
pub struct MetricDeltaRow {
    pub key: String,
    pub before: String,
    pub after: String,
    pub numeric_before: Option<f64>,
    pub numeric_after: Option<f64>,
    pub numeric_delta: Option<f64>,
    pub pct_delta: Option<f64>,
    pub kind: ChangeKind,
}

#[derive(Clone, Debug)]
pub struct CodeHunkLine {
    pub kind: i8, // -1 del, 0 ctx, 1 add
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct CodeDeltaData {
    pub added_lines: usize,
    pub removed_lines: usize,
    pub changed_symbols: Vec<String>,
    pub hunks: Vec<CodeHunkLine>,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DefaultInspectMode {
    #[default]
    PreviewFirst,
    DiffFirst,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PreviewSide {
    #[default]
    After,
    Before,
}

#[derive(Clone, Debug)]
pub enum PreviewBytes {
    Inline(Arc<[u8]>),
    Deferred { digest: String, byte_len: u64 },
}

impl PreviewBytes {
    pub fn from_bounded(bytes: &Arc<[u8]>, digest: &str, inline_cap: usize) -> Self {
        if bytes.len() <= inline_cap {
            Self::Inline(Arc::clone(bytes))
        } else {
            Self::Deferred {
                digest: digest.to_owned(),
                byte_len: bytes.len() as u64,
            }
        }
    }

    pub fn approx_bytes(&self) -> usize {
        match self {
            Self::Inline(b) => b.len() + 32,
            Self::Deferred { digest, .. } => digest.len() + 32,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PreviewPayload {
    pub probe: FileProbe,
    pub default_mode: DefaultInspectMode,
    pub after: PreviewBytes,
    pub before: Option<PreviewBytes>,
    pub preferred_renderer: Option<String>,
    pub thumb_rgba: Option<Arc<eframe::egui::ColorImage>>,
}

impl PreviewPayload {
    pub fn approx_bytes(&self) -> usize {
        let probe_bytes = self.probe.filename.len()
            + self.probe.ext.len()
            + self.probe.compound_ext.len()
            + self.probe.declared_mime.len()
            + self.probe.format_id.len()
            + 96;
        let thumb_bytes = self
            .thumb_rgba
            .as_ref()
            .map_or(0, |ci| ci.pixels.len().saturating_mul(4) + 64);
        probe_bytes
            + self.after.approx_bytes()
            + self.before.as_ref().map_or(0, PreviewBytes::approx_bytes)
            + self.preferred_renderer.as_ref().map_or(0, String::len)
            + thumb_bytes
            + 64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionChangeKind {
    Added,
    Modified,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionChangeMarker {
    pub ordinal: usize,
    pub title: String,
    pub kind: SectionChangeKind,
}

#[derive(Clone, Debug)]
pub struct MetricsDeltaData {
    pub format_label: String,
    pub added_keys: usize,
    pub removed_keys: usize,
    pub modified_keys: usize,
    pub row_delta: Option<(usize, usize)>,
    pub rows: Vec<MetricDeltaRow>,
    pub preview: Option<PreviewPayload>,
}

#[derive(Clone, Debug)]
pub struct ImageDeltaData {
    pub before_size: Option<[usize; 2]>,
    pub after_size: [usize; 2],
    pub before_rgba: Option<Arc<eframe::egui::ColorImage>>,
    pub after_rgba: Arc<eframe::egui::ColorImage>,
    pub heatmap_rgba: Option<Arc<eframe::egui::ColorImage>>,
    pub heatmap_light_rgba: Option<Arc<eframe::egui::ColorImage>>,
    pub changed_pct: Option<f32>,
    pub changed_bbox_norm: Option<[f32; 4]>,
    pub preview: Option<PreviewPayload>,
}

#[derive(Clone, Debug)]
pub struct DocumentDeltaData {
    pub format_label: String,
    pub added_sections: Vec<String>,
    pub removed_sections: Vec<String>,
    pub modified_sections: Vec<String>,
    pub section_markers: Vec<SectionChangeMarker>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub hunks: Vec<CodeHunkLine>,
    pub truncated: bool,
    pub preview: PreviewPayload,
}

#[derive(Clone, Debug)]
pub struct ArchiveDeltaData {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub modified: Vec<String>,
    pub unchanged: usize,
}

#[derive(Clone, Debug)]
pub struct RichPreviewDeltaData {
    pub format_label: String,
    pub detail: String,
    pub preview: PreviewPayload,
    pub secondary_hunks: Option<CodeDeltaData>,
    pub secondary_archive: Option<ArchiveDeltaData>,
}

#[derive(Clone, Debug)]
pub enum DeltaVisual {
    Kicad(Arc<crate::desktop::renderers::kicad::diff::KicadDiff>),
    Metrics(MetricsDeltaData),
    Image(ImageDeltaData),
    Code(CodeDeltaData),
    Document(DocumentDeltaData),
    Archive(ArchiveDeltaData),
    RichPreview(RichPreviewDeltaData),
    SummaryOnly { detail: String },
}

impl DeltaVisual {
    pub fn preview(&self) -> Option<&PreviewPayload> {
        match self {
            DeltaVisual::Metrics(m) => m.preview.as_ref(),
            DeltaVisual::Image(img) => img.preview.as_ref(),
            DeltaVisual::Document(doc) => Some(&doc.preview),
            DeltaVisual::RichPreview(r) => Some(&r.preview),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeltaResult {
    pub key: DeltaKey,
    pub headline: String,
    pub chips: Vec<(String, eframe::egui::Color32)>,
    pub visual: DeltaVisual,
    pub heap_bytes: usize,
}

impl DeltaResult {
    /// Returns `true` when this delta carries genuine visual media (raster/SVG image,
    /// KiCad vector diff, or an embedded raster preview such as PDF page 1).
    #[inline]
    pub fn is_visual(&self) -> bool {
        match &self.visual {
            DeltaVisual::Image(_) | DeltaVisual::Kicad(_) => true,
            visual => visual.preview().is_some_and(|p| p.thumb_rgba.is_some()),
        }
    }
}
