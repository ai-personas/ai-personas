//! A reading view for Office containers. Spreadsheet values come from the
//! workbook's stored cells; opening one never recalculates formulas.
use crate::desktop::renderers::{
    chrome_kit::{
        compact_seg_button, copy_button_with_feedback, neutral_pill, neutral_pill_colored,
        tinted_pill,
    },
    search_kit::count_ci,
};
use crate::desktop::{data_view, design, document, theme};
use calamine::{open_workbook_auto_from_rs, Reader, Sheets};
#[path = "office_view/formulas.rs"]
mod formulas;
#[path = "office_view/values.rs"]
mod values;
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Rect, RichText, Stroke, Ui,
};
use scraper::{ElementRef, Html, Node};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};

const DOC_PLATE_MAX_W: f32 = 780.0;
const SLIDE_CARD_MAX_W: f32 = 860.0;
const FIND_HUD_RIGHT_RESERVE: f32 = 390.0;
const MAX_EPUB_CHAPTERS: usize = 64;
const MAX_EPUB_TEXT_BYTES: usize = 8 * 1024 * 1024;
const MAX_WORKBOOK_ZIP_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_WORKBOOK_ZIP_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
const MAX_WORKBOOK_ZIP_ENTRIES: usize = 65_536;
const WORKBOOK_ZIP_RATIO_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
const WORKBOOK_ZIP_MAX_RATIO: u64 = 200;
const MAX_NON_XLSX_SHEET_ROWS: usize = 50_000;
const MAX_NON_XLSX_SHEET_COLS: usize = 256;
const MAX_NON_XLSX_CELLS: usize = 2_000_000;
const MAX_NON_XLSX_TEXT_BYTES: usize = 16 * 1024 * 1024;

fn is_serif_safe(text: &str) -> bool {
    text.chars().all(|c| {
        c.is_ascii()
            || ('\u{00A0}'..='\u{00FF}').contains(&c)
            || matches!(
                c,
                '\u{2018}' | '\u{2019}' | '\u{201C}' | '\u{201D}' | '•' | '…' | '—' | '–'
            )
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DocRun {
    text: String,
    bold: bool,
    italic: bool,
    code: bool,
}

#[derive(Clone, Debug)]
enum DocBlock {
    /// Refined book/document eyebrow printed above an opening chapter H1 (e.g. EPUB
    /// OPF title + author) so two 28pt underlined H1s are never stacked back-to-back.
    Eyebrow {
        title: String,
        byline: Option<String>,
    },
    Heading {
        level: u8,
        text: String,
    },
    Paragraph {
        text: String,
        runs: Vec<DocRun>,
        list_depth: Option<usize>,
    },
    Code {
        text: String,
    },
    Table {
        rows: Vec<Vec<String>>,
        has_header: bool,
    },
}

impl DocBlock {
    fn plain_text(&self, out: &mut String) {
        match self {
            Self::Eyebrow { title, byline } => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(title);
                if let Some(author) = byline {
                    out.push_str(" — ");
                    out.push_str(author);
                }
            }
            Self::Heading { text, .. } => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(text);
            }
            Self::Paragraph {
                text, list_depth, ..
            } => {
                if !out.is_empty() {
                    out.push_str(if list_depth.is_some() { "\n" } else { "\n\n" });
                }
                if let Some(depth) = list_depth {
                    for _ in 0..*depth {
                        out.push_str("  ");
                    }
                    out.push_str("• ");
                }
                out.push_str(text);
            }
            Self::Code { text } => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(text);
            }
            Self::Table { rows, .. } => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                for (r_idx, row) in rows.iter().enumerate() {
                    if r_idx > 0 {
                        out.push('\n');
                    }
                    for (c_idx, cell) in row.iter().enumerate() {
                        if c_idx > 0 {
                            out.push('\t');
                        }
                        out.push_str(cell);
                    }
                }
            }
        }
    }

    fn count_matches(&self, needle_lower: &str) -> usize {
        if needle_lower.is_empty() {
            return 0;
        }
        match self {
            Self::Eyebrow { title, byline } => {
                count_ci(title, needle_lower)
                    + byline
                        .as_deref()
                        .map_or(0, |b| count_ci(b, needle_lower))
            }
            Self::Heading { text, .. } | Self::Paragraph { text, .. } | Self::Code { text } => {
                count_ci(text, needle_lower)
            }
            Self::Table { rows, .. } => rows
                .iter()
                .flat_map(|r| r.iter())
                .map(|c| count_ci(c, needle_lower))
                .sum(),
        }
    }

    fn word_count(&self) -> usize {
        match self {
            Self::Eyebrow { title, byline } => {
                title.split_whitespace().count()
                    + byline
                        .as_deref()
                        .map_or(0, |b| b.split_whitespace().count())
            }
            Self::Heading { text, .. } | Self::Paragraph { text, .. } | Self::Code { text } => {
                text.split_whitespace().count()
            }
            Self::Table { rows, .. } => rows
                .iter()
                .flat_map(|r| r.iter())
                .map(|c| c.split_whitespace().count())
                .sum(),
        }
    }
}

pub(super) struct Book {
    pages: Vec<Page>,
    pub kind: &'static str,
    format_badge: &'static str,
    is_deck: bool,
    truncated: bool,
    truncation_reason: Option<String>,
    skipped_chapters: usize,
}

pub(super) struct Page {
    name: String,
    subtitle: Option<String>,
    notes: Option<String>,
    body: PageBody,
}

enum PageBody {
    Sheet {
        values: Result<values::Table, String>,
        formulas: Option<Result<Vec<formulas::Cell>, String>>,
    },
    Document(Vec<DocBlock>),
    Unavailable(String),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum FormulaFilter {
    #[default]
    All,
    Errors,
    Special,
}

#[derive(Default)]
struct OfficeSearchCache {
    page: usize,
    query_lower: String,
    formula_query_raw: String,
    expressions: bool,
    formula_filter: FormulaFilter,
    formula_cell_count: usize,
    filtered_formula_indices: Vec<usize>,
    total_matches: usize,
    /// For document pages: `(block_idx, block_matches, cum_matches_before)`
    matching_blocks: Vec<(usize, usize, usize)>,
    /// For slide decks: indices of matching slides
    matching_slides: Vec<usize>,
    valid: bool,
}

#[derive(Default)]
struct OfficeDocLayoutCache {
    page: usize,
    query_lower: String,
    width_bucket: u32,
    heights: Vec<f32>,
    prefix: Vec<f32>,
    prefix_dirty: bool,
}

impl OfficeDocLayoutCache {
    fn ensure_for(
        &mut self,
        page: usize,
        query_lower: &str,
        width_bucket: u32,
        count: usize,
        estimate: impl Fn(usize) -> f32,
    ) {
        let reset = self.heights.len() != count
            || self.page != page
            || self.query_lower != query_lower
            || self.width_bucket != width_bucket;
        if reset {
            self.page = page;
            self.query_lower.clear();
            self.query_lower.push_str(query_lower);
            self.width_bucket = width_bucket;
            self.heights.clear();
            self.heights.reserve(count);
            for i in 0..count {
                self.heights.push(estimate(i).max(16.0_f32));
            }
            self.rebuild_prefix();
        } else if self.prefix_dirty {
            self.rebuild_prefix();
        }
    }

    fn rebuild_prefix(&mut self) {
        self.prefix.clear();
        self.prefix.reserve(self.heights.len() + 1);
        let mut acc = 0.0_f32;
        self.prefix.push(0.0_f32);
        for &h in &self.heights {
            acc += h;
            self.prefix.push(acc);
        }
        self.prefix_dirty = false;
    }

    fn visible_range(&self, vis_min_y: f32, vis_max_y: f32) -> (usize, usize) {
        let n = self.heights.len();
        if n == 0 {
            return (0, 0);
        }
        let first = self.prefix[1..=n].partition_point(|&end_y| end_y < vis_min_y);
        let last = self.prefix[..n].partition_point(|&start_y| start_y <= vis_max_y);
        (first.min(n), last.min(n))
    }

    fn record_height(&mut self, idx: usize, measured: f32) {
        if let Some(slot) = self.heights.get_mut(idx) {
            let clamped = measured.max(4.0_f32);
            if (*slot - clamped).abs() > 0.5_f32 {
                *slot = clamped;
                self.prefix_dirty = true;
            }
        }
    }
}

pub(super) struct View {
    page: usize,
    expressions: bool,
    formula_query: String,
    formula_filter: FormulaFilter,
    sheet_formula_idx: HashMap<usize, usize>,
    sheet_tables: HashMap<usize, data_view::TableView>,
    sheet_has_header: HashMap<usize, bool>,
    active_table_page: Option<usize>,
    synced_table_filter: Option<(usize, String)>,
    pending_table_filter_sync: bool,
    doc_search: String,
    pub active_match: usize,
    last_match_total: usize,
    scroll_to_active_match: bool,
    show_outline: Option<bool>,
    show_notes: bool,
    hosted_chrome: bool,
    jump_to_heading: Option<usize>,
    cached_headings_page: Option<usize>,
    cached_headings: Vec<(usize, u8)>,
    search_cache: OfficeSearchCache,
    doc_layout_cache: OfficeDocLayoutCache,
    table_col_widths: HashMap<(usize, usize, u32), Vec<f32>>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            page: 0,
            expressions: false,
            formula_query: String::new(),
            formula_filter: FormulaFilter::All,
            sheet_formula_idx: HashMap::new(),
            sheet_tables: HashMap::new(),
            sheet_has_header: HashMap::new(),
            active_table_page: None,
            synced_table_filter: None,
            pending_table_filter_sync: false,
            doc_search: String::new(),
            active_match: 0,
            last_match_total: 0,
            scroll_to_active_match: false,
            show_outline: None,
            show_notes: false,
            hosted_chrome: false,
            jump_to_heading: None,
            cached_headings_page: None,
            cached_headings: Vec::new(),
            search_cache: OfficeSearchCache::default(),
            doc_layout_cache: OfficeDocLayoutCache::default(),
            table_col_widths: HashMap::new(),
        }
    }
}

impl View {
    pub(super) fn set_search(&mut self, query: String) {
        if self.doc_search != query {
            self.active_match = 0;
            self.scroll_to_active_match = true;
            self.search_cache.valid = false;
        }
        self.doc_search = query.clone();
        self.formula_query = query.clone();
        self.synced_table_filter = None;
        self.pending_table_filter_sync = true;
        for tbl in self.sheet_tables.values_mut() {
            tbl.set_filter(query.clone());
        }
    }

    pub(super) fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
        for tbl in self.sheet_tables.values_mut() {
            tbl.set_hosted_chrome(hosted);
        }
    }

    pub fn find_next(&mut self) {
        if self.last_match_total > 0 {
            self.active_match = (self.active_match + 1) % self.last_match_total;
        } else {
            self.active_match = self.active_match.saturating_add(1);
        }
        self.scroll_to_active_match = true;
    }

    pub fn find_prev(&mut self) {
        if self.last_match_total > 0 {
            self.active_match = if self.active_match == 0 {
                self.last_match_total - 1
            } else {
                self.active_match - 1
            };
        } else {
            self.active_match = self.active_match.saturating_sub(1);
        }
        self.scroll_to_active_match = true;
    }
}

fn guard_zip_workbook(bytes: &[u8]) -> Result<(), String> {
    if !bytes.starts_with(b"PK\x03\x04") {
        return Ok(());
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    if archive.len() > MAX_WORKBOOK_ZIP_ENTRIES {
        return Err("Office archive contains too many entries for preview.".into());
    }
    let mut total_uncompressed: u64 = 0;
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i).map_err(|e| e.to_string())?;
        let size = entry.size();
        if size > MAX_WORKBOOK_ZIP_ENTRY_BYTES {
            return Err(format!(
                "Office archive member `{}` exceeds the {} MiB safety limit.",
                entry.name(),
                MAX_WORKBOOK_ZIP_ENTRY_BYTES / (1024 * 1024)
            ));
        }
        let compressed_size = entry.compressed_size();
        if compressed_size > 0
            && size > WORKBOOK_ZIP_RATIO_THRESHOLD_BYTES
            && size > compressed_size.saturating_mul(WORKBOOK_ZIP_MAX_RATIO)
        {
            return Err(format!(
                "Office archive member `{}` exceeds the safe compression ratio limit.",
                entry.name()
            ));
        }
        total_uncompressed = total_uncompressed.saturating_add(size);
        if total_uncompressed > MAX_WORKBOOK_ZIP_TOTAL_BYTES {
            return Err(format!(
                "Office archive uncompressed size exceeds the {} MiB safety limit.",
                MAX_WORKBOOK_ZIP_TOTAL_BYTES / (1024 * 1024)
            ));
        }
    }
    Ok(())
}

fn bounded_range_values(
    range: &calamine::Range<calamine::Data>,
    remaining_cells: &mut usize,
    remaining_text: &mut usize,
    truncated_out: &mut bool,
) -> Result<values::Table, String> {
    let total_rows = range.height();
    let total_cols = range.width();
    if total_rows == 0 || total_cols == 0 {
        return Ok((Vec::new(), values::caption(0, 0, (0, 0))));
    }
    let take_cols = total_cols.min(MAX_NON_XLSX_SHEET_COLS);
    let row_slots = take_cols.saturating_add(1);
    let max_rows_by_cells = *remaining_cells / row_slots;
    let take_rows = total_rows.min(MAX_NON_XLSX_SHEET_ROWS).min(max_rows_by_cells);
    if take_rows == 0 {
        return Err("The stored values span too large a table for this preview.".into());
    }

    let mut rows: Vec<Vec<String>> = Vec::with_capacity(take_rows.min(1024));
    let mut truncated = total_rows > take_rows || total_cols > take_cols;
    let mut text_left = *remaining_text;
    let mut cells_used: usize = 0;

    for row in range.rows().take(take_rows) {
        let mut out_row = Vec::with_capacity(take_cols);
        let mut row_text_left = text_left;
        let mut hit_text_limit = false;
        for cell in row.iter().take(take_cols) {
            let s = match cell {
                calamine::Data::Empty => String::new(),
                calamine::Data::String(s) => {
                    if s.len() > row_text_left {
                        hit_text_limit = true;
                        break;
                    }
                    s.clone()
                }
                other => {
                    let s = other.to_string();
                    if s.len() > row_text_left {
                        hit_text_limit = true;
                        break;
                    }
                    s
                }
            };
            row_text_left -= s.len();
            out_row.push(s);
        }
        if hit_text_limit {
            if rows.is_empty() {
                return Err("Stored text exceeds the values preview limit.".into());
            }
            truncated = true;
            break;
        }
        text_left = row_text_left;
        cells_used = cells_used.saturating_add(row_slots);
        rows.push(out_row);
    }

    *remaining_cells = remaining_cells.saturating_sub(cells_used);
    *remaining_text = text_left;
    let mut caption = values::caption(rows.len(), take_cols, range.start().unwrap_or((0, 0)));
    if truncated {
        *truncated_out = true;
        caption = format!("{caption} (truncated from {total_rows} × {total_cols})");
    }
    Ok((rows, caption))
}

impl Book {
    pub fn workbook(bytes: &[u8]) -> Result<Self, String> {
        guard_zip_workbook(bytes)?;
        let mut workbook =
            open_workbook_auto_from_rs(Cursor::new(bytes)).map_err(|e| e.to_string())?;
        let format_badge = match &workbook {
            Sheets::Xlsx(_) => "XLSX",
            Sheets::Xls(_) => "XLS",
            Sheets::Xlsb(_) => "XLSB",
            Sheets::Ods(_) => "ODS",
        };
        let mut pages = Vec::new();
        let mut truncated = false;
        let mut truncated_sheets: Vec<String> = Vec::new();
        if let Sheets::Xlsx(book) = &mut workbook {
            let mut source = formulas::Source::open(bytes);
            let mut budget = values::Budget::default();
            for name in book.sheet_names() {
                let body = match &mut source {
                    Ok(source) => match source.member(&name) {
                        Ok(member) => PageBody::Sheet {
                            values: values::xlsx(book, &name, &mut budget),
                            formulas: Some(source.sheet(member)),
                        },
                        Err(reason) => PageBody::Unavailable(reason),
                    },
                    Err(reason) => PageBody::Unavailable(reason.clone()),
                };
                pages.push(Page {
                    name,
                    subtitle: None,
                    notes: None,
                    body,
                });
            }
        } else {
            let mut remaining_cells = MAX_NON_XLSX_CELLS;
            let mut remaining_text = MAX_NON_XLSX_TEXT_BYTES;
            for name in workbook.sheet_names() {
                let mut sheet_truncated = false;
                let values = workbook
                    .worksheet_range(&name)
                    .map_err(|e| e.to_string())
                    .and_then(|range| {
                        bounded_range_values(
                            &range,
                            &mut remaining_cells,
                            &mut remaining_text,
                            &mut sheet_truncated,
                        )
                    });
                if sheet_truncated {
                    truncated = true;
                    truncated_sheets.push(name.clone());
                }
                pages.push(Page {
                    name,
                    subtitle: None,
                    notes: None,
                    body: PageBody::Sheet {
                        values,
                        formulas: None,
                    },
                });
            }
        }
        let truncation_reason = if truncated {
            Some(if truncated_sheets.len() == 1 {
                format!(
                    "{format_badge} sheet \"{}\" truncated at the 50k-row / 256-col / 16 MiB preview limit — trailing cells are omitted",
                    truncated_sheets[0]
                )
            } else {
                format!(
                    "{format_badge} workbook truncated ({} sheets) at the 50k-row / 256-col / 16 MiB preview limit — trailing cells are omitted",
                    truncated_sheets.len()
                )
            })
        } else {
            None
        };
        Ok(Self {
            pages,
            kind: "Spreadsheet",
            format_badge,
            is_deck: false,
            truncated,
            truncation_reason,
            skipped_chapters: 0,
        })
    }

    pub fn document(bytes: &[u8], ext: &str) -> Result<Self, String> {
        guard_zip_workbook(bytes)?;
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
        let ext_lower = ext.to_ascii_lowercase();
        if ext_lower == "epub" {
            return Self::epub(&mut zip);
        }
        let format_badge = match ext_lower.as_str() {
            "docx" => "DOCX",
            "pptx" => "PPTX",
            "odt" => "ODT",
            "odp" => "ODP",
            _ => "OFFICE",
        };
        let is_deck = matches!(ext_lower.as_str(), "pptx" | "odp");
        let mut pages = Vec::new();
        let mut xml_budget = MAX_OFFICE_ARCHIVE_XML_BYTES;
        let files = match ext_lower.as_str() {
            "docx" => vec![("Document".to_owned(), "word/document.xml".to_owned())],
            "pptx" => {
                // Relationship order in the presentation is the visible slide order.
                let xml = xml_member(&mut zip, "ppt/presentation.xml", &mut xml_budget)?;
                let rels =
                    xml_member(&mut zip, "ppt/_rels/presentation.xml.rels", &mut xml_budget)?;
                let doc = parse_office_xml(&xml)?;
                let links = parse_office_xml(&rels)?;
                let mut slides = Vec::new();
                for node in doc.descendants().filter(|n| n.tag_name().name() == "sldId") {
                    let rid = node
                        .attributes()
                        .find(|a| a.name() == "id" && a.namespace().is_some())
                        .map(|a| a.value());
                    let target = links
                        .descendants()
                        .find(|n| n.has_tag_name("Relationship") && n.attribute("Id") == rid)
                        .and_then(|n| n.attribute("Target"))
                        .ok_or("Slide relationship is missing.")?;
                    let name = resolve_zip_path("ppt/", target);
                    slides.push((format!("Slide {}", slides.len() + 1), name));
                }
                slides
            }
            _ => vec![("Document".into(), "content.xml".into())],
        };
        for (name, path) in files {
            let xml = xml_member(&mut zip, &path, &mut xml_budget)?;
            let doc = parse_office_xml(&xml)?;
            match ext_lower.as_str() {
                "odp" => {
                    let styles = odf_text_styles(doc.root());
                    for (i, slide) in doc
                        .descendants()
                        .filter(|n| n.tag_name().name() == "page")
                        .enumerate()
                    {
                        let blocks = odf_blocks(slide, &styles);
                        let notes = odp_slide_notes(slide);
                        let subtitle = first_slide_title(&blocks).or_else(|| {
                            slide
                                .attributes()
                                .find(|a| a.name() == "name")
                                .map(|a| a.value().trim().to_owned())
                                .filter(|s| !s.is_empty())
                        });
                        pages.push(Page {
                            name: format!("Slide {}", i + 1),
                            subtitle,
                            notes,
                            body: PageBody::Document(blocks),
                        });
                    }
                }
                "pptx" => {
                    let blocks = pptx_blocks(doc.root());
                    let subtitle = first_slide_title(&blocks);
                    let notes = pptx_slide_notes(&mut zip, &path, &mut xml_budget);
                    pages.push(Page {
                        name,
                        subtitle,
                        notes,
                        body: PageBody::Document(blocks),
                    });
                }
                "docx" => {
                    let blocks = docx_blocks(doc.root());
                    pages.push(Page {
                        name,
                        subtitle: None,
                        notes: None,
                        body: PageBody::Document(blocks),
                    });
                }
                _ => {
                    let styles = odf_text_styles(doc.root());
                    let blocks = odf_blocks(doc.root(), &styles);
                    pages.push(Page {
                        name,
                        subtitle: None,
                        notes: None,
                        body: PageBody::Document(blocks),
                    });
                }
            }
        }
        Ok(Self {
            pages,
            kind: if is_deck { "Slide deck" } else { "Document" },
            format_badge,
            is_deck,
            truncated: false,
            truncation_reason: None,
            skipped_chapters: 0,
        })
    }

    pub(super) fn format_badge(&self) -> &'static str {
        self.format_badge
    }

    pub(super) fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub(super) fn skipped_chapters(&self) -> usize {
        self.skipped_chapters
    }

    pub(super) fn truncation_notice(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if let Some(reason) = &self.truncation_reason {
            parts.push(reason.clone());
        } else if self.truncated {
            parts.push(format!(
                "{} preview truncated at the reading-view limit — trailing content is omitted",
                self.format_badge
            ));
        }
        if self.skipped_chapters > 0 {
            let noun = if self.skipped_chapters == 1 {
                "chapter"
            } else {
                "chapters"
            };
            parts.push(format!(
                "{} unreadable or missing spine {noun} skipped",
                self.skipped_chapters
            ));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" · "))
        }
    }

    pub(super) fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub(super) fn active_plain_text(&self, view: &View) -> Option<String> {
        let page = self.pages.get(view.page.min(self.pages.len().saturating_sub(1)))?;
        match &page.body {
            PageBody::Document(blocks) => Some(blocks_plain_text(blocks)),
            PageBody::Sheet { values, .. } => {
                let (rows, _) = values.as_ref().ok()?;
                let mut out = String::new();
                for (r_idx, row) in rows.iter().enumerate() {
                    if r_idx > 0 {
                        out.push('\n');
                    }
                    for (c_idx, cell) in row.iter().enumerate() {
                        if c_idx > 0 {
                            out.push('\t');
                        }
                        out.push_str(cell);
                    }
                }
                Some(out)
            }
            PageBody::Unavailable(_) => None,
        }
    }

    pub(super) fn active_caption(&self, view: &View) -> Option<String> {
        let page = self
            .pages
            .get(view.page.min(self.pages.len().saturating_sub(1)))?;
        match &page.body {
            PageBody::Sheet { values, .. } => values.as_ref().ok().map(|(_, cap)| cap.clone()),
            _ => None,
        }
    }

    pub(super) fn document_stats(&self, view: &View) -> Option<(usize, usize)> {
        if self.kind == "Spreadsheet" || self.is_deck {
            return None;
        }
        let page = self
            .pages
            .get(view.page.min(self.pages.len().saturating_sub(1)))?;
        let PageBody::Document(blocks) = &page.body else {
            return None;
        };
        let words: usize = blocks.iter().map(DocBlock::word_count).sum();
        let tables = blocks
            .iter()
            .filter(|b| matches!(b, DocBlock::Table { .. }))
            .count();
        Some((words, tables))
    }

    pub(super) fn find_match_count(&self, view: &View) -> Option<usize> {
        let needle = view.doc_search.trim().to_lowercase();
        if needle.is_empty() {
            return None;
        }
        if view.search_cache.valid
            && view.search_cache.query_lower == needle
            && (self.is_deck
                || (view.search_cache.page == view.page
                    && view.search_cache.expressions == view.expressions
                    && view.search_cache.formula_filter == view.formula_filter))
        {
            return Some(view.search_cache.total_matches);
        }
        if self.is_deck {
            let matching = self
                .pages
                .iter()
                .filter(|pg| page_matches_query(pg, &needle))
                .count();
            return Some(matching);
        }
        let page = self
            .pages
            .get(view.page.min(self.pages.len().saturating_sub(1)))?;
        match &page.body {
            PageBody::Document(blocks) => {
                Some(blocks.iter().map(|b| b.count_matches(&needle)).sum())
            }
            PageBody::Sheet { values, formulas } => {
                if view.expressions {
                    let count = formulas
                        .as_ref()
                        .and_then(|r| r.as_ref().ok())
                        .map(|cells| {
                            cells
                                .iter()
                                .filter(|c| {
                                    let kind_ok = match view.formula_filter {
                                        FormulaFilter::All => true,
                                        FormulaFilter::Errors => c.is_error,
                                        FormulaFilter::Special => c.kind_label != "Normal",
                                    };
                                    kind_ok
                                        && (c.address.to_lowercase().contains(&needle)
                                            || c.expression.to_lowercase().contains(&needle)
                                            || c.cached
                                                .as_deref()
                                                .is_some_and(|v| v.to_lowercase().contains(&needle))
                                            || c.metadata.to_lowercase().contains(&needle))
                                })
                                .count()
                        })
                        .unwrap_or(0);
                    Some(count)
                } else {
                    let count = values
                        .as_ref()
                        .ok()
                        .map(|(rows, _)| {
                            let has_header = view
                                .sheet_has_header
                                .get(&view.page)
                                .copied()
                                .or_else(|| view.sheet_tables.get(&view.page).map(|t| t.has_header()))
                                .unwrap_or_else(|| {
                                    rows.first().is_some_and(|r| {
                                        r.iter().any(|v| {
                                            v.trim()
                                                .parse::<f64>()
                                                .ok()
                                                .filter(|n| n.is_finite())
                                                .is_none()
                                        })
                                    })
                                });
                            let header_offset = usize::from(has_header).min(rows.len());
                            rows[header_offset..]
                                .iter()
                                .filter(|row| {
                                    row.iter().any(|cell| cell.to_lowercase().contains(&needle))
                                })
                                .count()
                        })
                        .unwrap_or(0);
                    Some(count)
                }
            }
            PageBody::Unavailable(_) => Some(0),
        }
    }

    pub fn ui(&self, ui: &mut Ui, view: &mut View, table: &mut data_view::TableView) {
        if let Some(notice) = self.truncation_notice() {
            if !super::renderers::shell::shell_truncation_banner_active(ui.ctx()) {
                super::renderers::chrome_kit::amber_notice_banner(ui, &notice);
            }
        }
        if self.pages.is_empty() {
            render_status_plate(
                ui,
                self.format_badge,
                theme::palette(ui).muted,
                "Empty Office file",
                "This file contains no visible worksheets, pages, or slides.",
            );
            return;
        }
        view.page = view.page.min(self.pages.len().saturating_sub(1));

        let is_spreadsheet = self.kind == "Spreadsheet";
        if is_spreadsheet {
            self.ui_spreadsheet(ui, view, table);
        } else if self.is_deck {
            self.ui_presentation(ui, view);
        } else {
            self.ui_document(ui, view);
        }
    }

    fn ui_spreadsheet(&self, ui: &mut Ui, view: &mut View, table: &mut data_view::TableView) {
        let p = theme::palette(ui);

        // Preserve TableView state per sheet instead of wiping `*table` on sheet switches.
        if view.active_table_page != Some(view.page) {
            if let Some(prev) = view.active_table_page {
                let saved = std::mem::take(table);
                view.sheet_tables.insert(prev, saved);
            }
            *table = view.sheet_tables.remove(&view.page).unwrap_or_else(|| {
                let mut t = data_view::TableView::default();
                t.set_hosted_chrome(view.hosted_chrome);
                t
            });
            view.active_table_page = Some(view.page);
        }
        table.set_hosted_chrome(view.hosted_chrome);
        sync_active_table_filter(view, table);

        let before = view.page;
        let current_page = &self.pages[view.page];
        let (has_formulas, formula_counts, values_caption) = match &current_page.body {
            PageBody::Sheet { values, formulas } => {
                let f_counts = formulas.as_ref().and_then(|r| r.as_ref().ok()).map(|cells| {
                    let errs = cells.iter().filter(|c| c.is_error).count();
                    let special = cells.iter().filter(|c| c.kind_label != "Normal").count();
                    (cells.len(), errs, special)
                });
                let cap = values.as_ref().ok().map(|(_, c)| c.as_str());
                (formulas.is_some(), f_counts, cap)
            }
            _ => (false, None, None),
        };
        let formula_count = formula_counts.map(|(n, _, _)| n);
        if !has_formulas {
            view.expressions = false;
        }
        if let Some((_, errs, special)) = formula_counts {
            if view.formula_filter == FormulaFilter::Errors && errs == 0 {
                view.formula_filter = FormulaFilter::All;
            }
            if view.formula_filter == FormulaFilter::Special && special == 0 {
                view.formula_filter = FormulaFilter::All;
            }
        }

        // Hide the sheet strip entirely on single-sheet value-only hosted workbooks (0px wasted chrome).
        let show_sheet_strip = !(self.pages.len() <= 1 && !has_formulas && view.hosted_chrome);
        let avail_w = ui.available_width().max(1.0_f32);
        let use_tabs =
            self.pages.len() <= 8 && (self.pages.len() <= 4 || avail_w >= 520.0_f32);
        let safe = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx());
        let find_open = safe.top_right_inset > 0.0_f32;
        let effective_strip_w = if find_open && avail_w >= FIND_HUD_RIGHT_RESERVE + 220.0_f32 {
            (avail_w - FIND_HUD_RIGHT_RESERVE).max(160.0_f32)
        } else {
            avail_w
        };
        let can_merge_formula_filters = show_sheet_strip
            && view.hosted_chrome
            && view.expressions
            && formula_counts.is_some_and(|(_, errs, special)| errs > 0 || special > 0)
            && ((self.pages.len() <= 1 && effective_strip_w >= 360.0_f32)
                || (!use_tabs && effective_strip_w >= 520.0_f32)
                || (use_tabs && self.pages.len() <= 3 && effective_strip_w >= 580.0_f32));

        // ONE crisp 28px frameless hairline strip: sheet selector (+ merged formula filter pills) + [Values | Formulas].
        if show_sheet_strip {
            slim_hairline_strip(
                ui,
                |ui| {
                    if self.pages.len() > 1 || !view.hosted_chrome || !can_merge_formula_filters {
                        if use_tabs {
                            for (index, page) in self.pages.iter().enumerate() {
                                let active = view.page == index;
                                let short = document::truncate_words(&page.name, 22);
                                let resp = compact_seg_button(ui, &short, active, p);
                                if resp.clicked() {
                                    view.page = index;
                                }
                                if short != page.name {
                                    resp.on_hover_text(&page.name);
                                }
                            }
                        } else {
                            egui::ComboBox::from_id_salt("office-page")
                                .width(190.0_f32.min(ui.available_width().max(110.0_f32)))
                                .truncate()
                                .selected_text(&self.pages[view.page].name)
                                .show_ui(ui, |ui| {
                                    for (index, page) in self.pages.iter().enumerate() {
                                        ui.selectable_value(&mut view.page, index, &page.name);
                                    }
                                });
                            ui.label(
                                design::mono_bold(
                                    format!("{} / {}", view.page + 1, self.pages.len()),
                                    11.0_f32,
                                )
                                .color(p.muted),
                            );
                        }
                    }
                    if can_merge_formula_filters {
                        if let Some((total_f, err_f, special_f)) = formula_counts {
                            if self.pages.len() > 1 || !view.hosted_chrome {
                                ui.separator();
                            }
                            render_formula_filter_pills(
                                ui,
                                total_f,
                                err_f,
                                special_f,
                                &mut view.formula_filter,
                                p,
                                true,
                            );
                        }
                    }
                },
                |ui| {
                    if has_formulas {
                        let f_label = match formula_count {
                            Some(n) => format!("Formulas ({n})"),
                            None => "Formulas".to_owned(),
                        };
                        if compact_seg_button(ui, &f_label, view.expressions, p)
                            .on_hover_text(
                                "Inspect stored worksheet formula records without recalculation",
                            )
                            .clicked()
                        {
                            view.expressions = true;
                        }
                        if compact_seg_button(ui, "Values", !view.expressions, p)
                            .on_hover_text("Browse stored cell values")
                            .clicked()
                        {
                            view.expressions = false;
                        }
                    } else if !view.hosted_chrome {
                        if let Some(cap) = values_caption {
                            ui.label(
                                RichText::new(cap)
                                    .monospace()
                                    .size(11.0_f32)
                                    .color(p.muted),
                            )
                            .on_hover_text(
                                "Stored cell values · no display formatting or formula recalculation",
                            );
                        }
                    }
                },
            );
        }

        // Swap TableView immediately if user switched sheet in the strip above.
        if view.page != before {
            let saved = std::mem::take(table);
            view.sheet_tables.insert(before, saved);
            *table = view.sheet_tables.remove(&view.page).unwrap_or_else(|| {
                let mut t = data_view::TableView::default();
                t.set_hosted_chrome(view.hosted_chrome);
                t
            });
            table.set_hosted_chrome(view.hosted_chrome);
            view.active_table_page = Some(view.page);
            sync_active_table_filter(view, table);
        }

        let page = &self.pages[view.page];
        match &page.body {
            PageBody::Sheet { values, formulas } => {
                if let Some(formulas) = formulas.as_ref().filter(|_| view.expressions) {
                    match formulas {
                        Ok(cells) => formula_explorer_ui(
                            ui,
                            &page.name,
                            view.page,
                            cells,
                            view,
                            can_merge_formula_filters && view.page == before,
                        ),
                        Err(error) => render_status_plate(
                            ui,
                            "FORMULAS",
                            theme::CORAL,
                            "Formula inspection unavailable",
                            error,
                        ),
                    }
                } else {
                    match values {
                        Ok((rows, _)) => {
                            if rows.is_empty() {
                                view.last_match_total = 0;
                                render_status_plate(
                                    ui,
                                    "EMPTY SHEET",
                                    p.muted,
                                    &format!("{} has no stored values", page.name),
                                    "No populated cells were found in this worksheet.",
                                );
                            } else {
                                ui.push_id(("office-sheet-table", view.page), |ui| {
                                    table.ui(ui, rows);
                                });
                                view.sheet_has_header.insert(view.page, table.has_header());
                                let total_matches = table
                                    .filter_match_count(rows)
                                    .map_or(0, |(_, total)| total);
                                view.last_match_total = total_matches;
                                view.search_cache.page = view.page;
                                view.search_cache.query_lower =
                                    view.doc_search.trim().to_lowercase();
                                view.search_cache.expressions = false;
                                view.search_cache.formula_filter = view.formula_filter;
                                view.search_cache.total_matches = total_matches;
                                view.search_cache.valid = true;
                                view.scroll_to_active_match = false;
                            }
                        }
                        Err(error) => render_status_plate(
                            ui,
                            "VALUES",
                            theme::CORAL,
                            "Stored values unavailable",
                            error,
                        ),
                    }
                }
            }
            PageBody::Unavailable(reason) => render_status_plate(
                ui,
                "UNAVAILABLE",
                theme::CORAL,
                "Worksheet unavailable",
                reason,
            ),
            PageBody::Document(_) => {}
        }
    }

    fn ensure_doc_headings(&self, view: &mut View) {
        if view.cached_headings_page == Some(view.page) {
            return;
        }
        view.cached_headings.clear();
        if let Some(PageBody::Document(blocks)) = self.pages.get(view.page).map(|p| &p.body) {
            for (idx, b) in blocks.iter().enumerate() {
                if let DocBlock::Heading { level, text } = b {
                    if !text.trim().is_empty() {
                        view.cached_headings.push((idx, *level));
                    }
                }
            }
        }
        view.cached_headings_page = Some(view.page);
    }

    fn ensure_doc_search_cache(&self, view: &mut View, needle_lower: &str) {
        let cache = &mut view.search_cache;
        if cache.valid
            && cache.page == view.page
            && cache.query_lower == needle_lower
            && !cache.expressions
        {
            return;
        }
        cache.matching_blocks.clear();
        cache.total_matches = 0;
        if !needle_lower.is_empty() {
            if let Some(PageBody::Document(blocks)) = self.pages.get(view.page).map(|p| &p.body) {
                let mut acc = 0_usize;
                for (idx, b) in blocks.iter().enumerate() {
                    let count = b.count_matches(needle_lower);
                    if count > 0 {
                        cache.matching_blocks.push((idx, count, acc));
                        acc += count;
                    }
                }
                cache.total_matches = acc;
            }
        }
        cache.page = view.page;
        cache.query_lower.clear();
        cache.query_lower.push_str(needle_lower);
        cache.expressions = false;
        cache.formula_filter = view.formula_filter;
        cache.valid = true;
    }

    fn ui_document(&self, ui: &mut Ui, view: &mut View) {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let total = self.pages.len();
        let needle_lower = view.doc_search.trim().to_lowercase();

        if !matches!(
            self.pages.get(view.page).map(|pg| &pg.body),
            Some(PageBody::Document(_))
        ) {
            return;
        }

        self.ensure_doc_headings(view);
        self.ensure_doc_search_cache(view, &needle_lower);

        let has_sections = total > 1;
        let mut has_outline = view.cached_headings.len() >= 2;
        let outer_avail_w = ui.available_width().max(180.0_f32);
        let wide_rail_pre = outer_avail_w >= 980.0_f32;
        let doc_outline_open_pre =
            has_outline && outer_avail_w >= 430.0_f32 && view.show_outline.unwrap_or(wide_rail_pre);
        // Only burn a 28px sub-bar on hosted documents when multi-chapter/section
        // navigation is genuinely needed; single-page hosted DOCX/ODT exposes a
        // docked left Outline rail on wide panes (>= 980px) or a floating pill.
        let show_bar = !view.hosted_chrome || has_sections;

        let cur_page = view.page;
        let mut toggled_outline_in_bar = false;
        let search_before = view.doc_search.clone();
        if show_bar {
            let match_count_bar = view.search_cache.total_matches;
            let heading_count_bar = view.cached_headings.len();
            let blocks_for_copy = match &self.pages[cur_page].body {
                PageBody::Document(b) => b.as_slice(),
                _ => &[],
            };
            slim_hairline_strip(
                ui,
                |ui| {
                    if has_sections {
                        let is_epub = self.format_badge == "EPUB";
                        if ui
                            .add_enabled(
                                view.page > 0,
                                egui::Button::new(RichText::new("‹").size(13.0_f32))
                                    .small()
                                    .frame_when_inactive(false),
                            )
                            .on_hover_text(if is_epub {
                                "Previous chapter"
                            } else {
                                "Previous section"
                            })
                            .clicked()
                        {
                            view.page = view.page.saturating_sub(1);
                            view.jump_to_heading = None;
                        }
                        if is_epub {
                            egui::ComboBox::from_id_salt("office-epub-chapter")
                                .width(190.0_f32.min(ui.available_width().max(110.0_f32)))
                                .truncate()
                                .selected_text(&self.pages[view.page].name)
                                .show_ui(ui, |ui| {
                                    for (index, page) in self.pages.iter().enumerate() {
                                        let label = format!("{}. {}", index + 1, page.name);
                                        ui.selectable_value(&mut view.page, index, label);
                                    }
                                });
                            ui.label(
                                design::mono_bold(
                                    format!("{} / {total}", view.page + 1),
                                    11.5_f32,
                                )
                                .color(p.muted),
                            );
                        } else {
                            ui.label(
                                design::mono_bold(
                                    format!("Section {} / {total}", view.page + 1),
                                    11.5_f32,
                                )
                                .color(p.text),
                            );
                        }
                        if ui
                            .add_enabled(
                                view.page + 1 < total,
                                egui::Button::new(RichText::new("›").size(13.0_f32))
                                    .small()
                                    .frame_when_inactive(false),
                            )
                            .on_hover_text(if is_epub {
                                "Next chapter"
                            } else {
                                "Next section"
                            })
                            .clicked()
                        {
                            view.page += 1;
                            view.jump_to_heading = None;
                        }
                    }
                    if has_outline {
                        let outline_lbl = format!("Outline ({heading_count_bar})");
                        if compact_seg_button(ui, &outline_lbl, doc_outline_open_pre, p)
                            .on_hover_text("Toggle document heading outline")
                            .clicked()
                        {
                            view.show_outline = Some(!doc_outline_open_pre);
                            toggled_outline_in_bar = true;
                        }
                    }
                    if !view.hosted_chrome {
                        ui.add(
                            egui::TextEdit::singleline(&mut view.doc_search)
                                .desired_width(160.0_f32)
                                .hint_text("Find in document…"),
                        );
                        if !needle_lower.is_empty() {
                            let match_label = format!(
                                "{match_count_bar} {}",
                                if match_count_bar == 1 {
                                    "match"
                                } else {
                                    "matches"
                                }
                            );
                            if match_count_bar > 0 {
                                tinted_pill(ui, &match_label, p.amber, p);
                            } else {
                                neutral_pill(ui, &match_label, p);
                            }
                            if ui.small_button("×").on_hover_text("Clear search").clicked() {
                                view.doc_search.clear();
                            }
                        }
                    }
                },
                |ui| {
                    if !view.hosted_chrome {
                        let copy_id = ui.id().with(("office-doc-copy", cur_page));
                        copy_button_with_feedback(
                            ui,
                            copy_id,
                            "Copy document",
                            &blocks_plain_text(blocks_for_copy),
                            p,
                        )
                        .on_hover_text("Copy extracted document text");
                    }
                },
            );
        }

        // Refresh caches immediately if page or standalone search changed in the strip above.
        let needle_lower = if view.doc_search != search_before {
            view.active_match = 0;
            view.scroll_to_active_match = !view.doc_search.trim().is_empty();
            view.doc_search.trim().to_lowercase()
        } else {
            needle_lower
        };
        if view.page != cur_page {
            view.jump_to_heading = None;
            view.active_match = 0;
            self.ensure_doc_headings(view);
        }
        self.ensure_doc_search_cache(view, &needle_lower);

        let Some(PageBody::Document(blocks)) = self.pages.get(view.page).map(|pg| &pg.body) else {
            return;
        };
        let blocks = blocks.as_slice();
        has_outline = view.cached_headings.len() >= 2;
        let match_count = view.search_cache.total_matches;
        view.last_match_total = match_count;
        if match_count > 0 {
            view.active_match %= match_count;
        } else {
            view.active_match = 0;
        }

        if blocks.is_empty() {
            render_status_plate(
                ui,
                self.format_badge,
                p.muted,
                "No readable text",
                "This document contains no extractable paragraphs, headings, or tables.",
            );
            return;
        }

        let searching = !needle_lower.is_empty();
        let display_count = if searching {
            view.search_cache.matching_blocks.len()
        } else {
            blocks.len()
        };

        if searching && display_count == 0 {
            render_status_plate(
                ui,
                "FIND",
                p.muted,
                "No matching passages",
                "No heading, paragraph, list item, or table cell matches the current filter.",
            );
            return;
        }

        let avail_w = ui.available_width().max(180.0_f32);
        let avail_h = ui.available_height().max(120.0_f32);
        let wide_rail = avail_w >= 980.0_f32;
        let allow_outline = avail_w >= 430.0_f32;
        let can_show_outline = has_outline && allow_outline;
        let doc_outline_open = can_show_outline && view.show_outline.unwrap_or(wide_rail);
        let rail_open = doc_outline_open && wide_rail;
        let show_floating_outline_pill = !show_bar && can_show_outline && !rail_open;

        let active_doc_match =
            (searching && match_count > 0).then(|| view.active_match % match_count);
        let active_page = view.page;

        let render_paper = |ui: &mut Ui, view: &mut View, floating_pill_visible: bool| -> Rect {
            let outer_w = ui.available_width().max(180.0_f32);
            let plate_w_est = outer_w.min(DOC_PLATE_MAX_W);
            let pad_x_est = ((outer_w - plate_w_est) * 0.5_f32).max(0.0_f32);
            let content_w_est = (plate_w_est - 52.0_f32).max(140.0_f32);
            let top_margin: i8 = if floating_pill_visible && pad_x_est < 128.0_f32 {
                36
            } else {
                22
            };

            let width_bucket = (content_w_est.round() as u32) / 16;
            let matching_ref = &view.search_cache.matching_blocks;
            view.doc_layout_cache.ensure_for(
                active_page,
                &needle_lower,
                width_bucket,
                display_count,
                |vis_idx| {
                    let b_idx = if searching {
                        matching_ref[vis_idx].0
                    } else {
                        vis_idx
                    };
                    estimate_doc_block_height(&blocks[b_idx], content_w_est)
                },
            );

            let mut initial_scroll_y: Option<f32> = None;
            let mut refine_jump_orig: Option<usize> = view.jump_to_heading.take();
            if let Some(target_orig) = refine_jump_orig {
                let target_vis = if searching {
                    view.search_cache
                        .matching_blocks
                        .binary_search_by_key(&target_orig, |&(b_idx, _, _)| b_idx)
                        .ok()
                } else {
                    (target_orig < display_count).then_some(target_orig)
                };
                if let Some(vis_i) = target_vis {
                    let y = view
                        .doc_layout_cache
                        .prefix
                        .get(vis_i)
                        .copied()
                        .unwrap_or(0.0_f32);
                    initial_scroll_y = Some((y + top_margin as f32 - 8.0_f32).max(0.0_f32));
                }
            } else if view.scroll_to_active_match {
                if let Some(am) = active_doc_match {
                    let vis_i = view
                        .search_cache
                        .matching_blocks
                        .partition_point(|&(_, cnt, cum)| cum + cnt <= am);
                    if vis_i < display_count {
                        let y = view
                            .doc_layout_cache
                            .prefix
                            .get(vis_i)
                            .copied()
                            .unwrap_or(0.0_f32);
                        initial_scroll_y = Some((y + top_margin as f32 - 80.0_f32).max(0.0_f32));
                    }
                }
            }

            let mut scroll_area = egui::ScrollArea::vertical()
                .id_salt(("office-paper", active_page, &needle_lower))
                .auto_shrink([false, false]);
            if let Some(offset_y) = initial_scroll_y {
                scroll_area = scroll_area.vertical_scroll_offset(offset_y);
            }

            let overscan = 420.0_f32;
            let y_header_offset = top_margin as f32 + 1.0_f32;
            let scroll_out = scroll_area.show_viewport(ui, |ui, viewport| {
                let avail = ui.available_width().max(1.0_f32);
                let plate_w = avail.min(DOC_PLATE_MAX_W);
                let pad_x = ((avail - plate_w) * 0.5_f32).max(0.0_f32);
                let inner_w = (plate_w - 52.0_f32).max(140.0_f32);
                let orig_spacing_x = ui.spacing().item_spacing.x;

                let vis_min_y = (viewport.min.y - y_header_offset - overscan).max(0.0_f32);
                let vis_max_y = (viewport.max.y - y_header_offset + overscan).max(0.0_f32);
                let (first_vis, last_vis) = view.doc_layout_cache.visible_range(vis_min_y, vis_max_y);
                let top_skip_h = view
                    .doc_layout_cache
                    .prefix
                    .get(first_vis)
                    .copied()
                    .unwrap_or(0.0_f32);
                let total_h = view
                    .doc_layout_cache
                    .prefix
                    .last()
                    .copied()
                    .unwrap_or(0.0_f32);
                let end_vis_y = view
                    .doc_layout_cache
                    .prefix
                    .get(last_vis)
                    .copied()
                    .unwrap_or(total_h);
                let bottom_skip_h = (total_h - end_vis_y).max(0.0_f32);

                let block_at = |vi: usize| -> usize {
                    if searching {
                        view.search_cache.matching_blocks[vi].0
                    } else {
                        vi
                    }
                };
                let mut prev_was_eyebrow = first_vis > 0
                    && matches!(blocks[block_at(first_vis - 1)], DocBlock::Eyebrow { .. });
                let mut last_underlined_h1_idx: Option<usize> = None;
                for prev_vi in first_vis.saturating_sub(2)..first_vis {
                    if matches!(blocks[block_at(prev_vi)], DocBlock::Heading { level: 1, .. }) {
                        last_underlined_h1_idx = Some(prev_vi);
                    }
                }

                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0_f32;
                    if pad_x > 1.0_f32 {
                        ui.add_space(pad_x);
                    }
                    let frame = egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(8)
                        .shadow(card_shadow(dark))
                        .inner_margin(egui::Margin {
                            left: 26,
                            right: 26,
                            top: top_margin,
                            bottom: 22,
                        })
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.x = orig_spacing_x;
                                ui.set_width(inner_w);
                                if top_skip_h > 0.5_f32 {
                                    ui.allocate_space(egui::vec2(inner_w, top_skip_h));
                                }
                                for vis_idx in first_vis..last_vis {
                                    let (orig_idx, block_matches, cum_before) = if searching {
                                        view.search_cache.matching_blocks[vis_idx]
                                    } else {
                                        (vis_idx, 0, 0)
                                    };
                                    let is_active_block = active_doc_match.is_some_and(|am| {
                                        block_matches > 0
                                            && am >= cum_before
                                            && am < cum_before + block_matches
                                    });
                                    let y_before = ui.cursor().top();
                                    let block_resp = render_single_doc_block(
                                        ui,
                                        vis_idx,
                                        orig_idx,
                                        &blocks[orig_idx],
                                        &needle_lower,
                                        false,
                                        active_page,
                                        &mut refine_jump_orig,
                                        &mut last_underlined_h1_idx,
                                        prev_was_eyebrow,
                                        &mut view.table_col_widths,
                                        p,
                                        dark,
                                    );
                                    let measured_h = ui.cursor().top() - y_before;
                                    view.doc_layout_cache.record_height(vis_idx, measured_h);
                                    prev_was_eyebrow =
                                        matches!(blocks[orig_idx], DocBlock::Eyebrow { .. });

                                    if is_active_block && view.scroll_to_active_match {
                                        block_resp.scroll_to_me(Some(Align::Center));
                                        view.scroll_to_active_match = false;
                                    }
                                }
                                if bottom_skip_h > 0.5_f32 {
                                    ui.allocate_space(egui::vec2(inner_w, bottom_skip_h));
                                }
                            });
                        });
                    design::specimen_card_chrome(
                        ui.painter(),
                        frame.response.rect,
                        8.0_f32,
                        None,
                        p,
                        dark,
                    );
                });
                ui.add_space(12.0_f32);
            });
            scroll_out.inner_rect
        };

        let mut close_rail = false;
        let paper_rect = if rail_open {
            let toc_w = 216.0_f32;
            let mut inner_paper_rect = ui.available_rect_before_wrap();
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(toc_w, avail_h),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(toc_w);
                        let card = egui::Frame::new()
                            .fill(p.panel)
                            .stroke(Stroke::new(1.0_f32, p.border))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width((toc_w - 22.0_f32).max(60.0_f32));
                                egui::Sides::new().height(20.0_f32).show(
                                    ui,
                                    |ui| {
                                        ui.label(design::caption("Outline", p.muted));
                                    },
                                    |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    design::semibold("×", 12.5_f32).color(p.muted),
                                                )
                                                .frame(false)
                                                .min_size(egui::vec2(18.0_f32, 18.0_f32)),
                                            )
                                            .on_hover_text("Hide outline rail")
                                            .clicked()
                                        {
                                            close_rail = true;
                                        }
                                    },
                                );
                                ui.add_space(4.0_f32);
                                egui::ScrollArea::vertical()
                                    .id_salt(("office-doc-outline-rail", active_page))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        if let Some(target_idx) = render_office_outline_entries(
                                            ui,
                                            blocks,
                                            &view.cached_headings,
                                            p,
                                        ) {
                                            view.jump_to_heading = Some(target_idx);
                                        }
                                    });
                            });
                        design::specimen_card_chrome(
                            ui.painter(),
                            card.response.rect,
                            6.0_f32,
                            None,
                            p,
                            dark,
                        );
                    },
                );
                ui.add_space(6.0_f32);
                let body_w = ui.available_width().max(200.0_f32);
                ui.allocate_ui_with_layout(
                    egui::vec2(body_w, avail_h),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(body_w);
                        inner_paper_rect = render_paper(ui, view, false);
                    },
                );
            });
            inner_paper_rect
        } else {
            render_paper(ui, view, show_floating_outline_pill)
        };

        if close_rail {
            view.show_outline = Some(false);
            ui.ctx().request_repaint();
        }

        let mut pill_rect: Option<Rect> = None;
        if show_floating_outline_pill {
            let (clicked, p_rect) = render_floating_doc_outline_pill(
                ui,
                paper_rect,
                view.cached_headings.len(),
                doc_outline_open,
                active_page,
                p,
                dark,
            );
            pill_rect = p_rect;
            if clicked {
                view.show_outline = Some(!doc_outline_open);
                ui.ctx().request_repaint();
            }
        }
        if doc_outline_open && !wide_rail && !toggled_outline_in_bar {
            render_office_outline_overlay_card(
                ui,
                paper_rect,
                pill_rect,
                blocks,
                view,
                active_page,
                p,
                dark,
            );
        }
    }

    fn ui_presentation(&self, ui: &mut Ui, view: &mut View) {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let total = self.pages.len();

        // Keyboard Left / Right navigation when no text box owns keyboard focus.
        if !ui.ctx().wants_keyboard_input() && total > 1 {
            let prev_key = ui.input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft)
                    || i.consume_key(egui::Modifiers::NONE, egui::Key::PageUp)
            });
            let next_key = ui.input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight)
                    || i.consume_key(egui::Modifiers::NONE, egui::Key::PageDown)
            });
            let home_key = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Home));
            let end_key = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::End));
            if prev_key && view.page > 0 {
                view.page = view.page.saturating_sub(1);
            } else if next_key && view.page + 1 < total {
                view.page += 1;
            } else if home_key {
                view.page = 0;
            } else if end_key {
                view.page = total.saturating_sub(1);
            }
        }

        let avail_w = ui.available_width().max(1.0_f32);
        let outline_open = view
            .show_outline
            .unwrap_or(total > 1 && avail_w >= 760.0_f32);
        let needle_lower = view.doc_search.trim().to_lowercase();

        if !view.search_cache.valid || view.search_cache.query_lower != needle_lower {
            view.search_cache.matching_slides.clear();
            if !needle_lower.is_empty() {
                for (i, pg) in self.pages.iter().enumerate() {
                    if page_matches_query(pg, &needle_lower) {
                        view.search_cache.matching_slides.push(i);
                    }
                }
            }
            view.search_cache.total_matches = view.search_cache.matching_slides.len();
            view.search_cache.query_lower.clear();
            view.search_cache.query_lower.push_str(&needle_lower);
            view.search_cache.page = view.page;
            view.search_cache.valid = true;
        }
        let matching_slide_count = view.search_cache.matching_slides.len();
        view.last_match_total = matching_slide_count;
        if matching_slide_count > 0 {
            view.active_match %= matching_slide_count;
            if view.scroll_to_active_match {
                view.page = view.search_cache.matching_slides[view.active_match];
                view.scroll_to_active_match = false;
            }
        } else {
            view.active_match = 0;
            view.scroll_to_active_match = false;
        }

        let has_slide_notes = self.pages[view.page]
            .notes
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());

        // ONE crisp 28px frameless hairline strip: ‹ Slide N / M › + Outline + speaker notes toggle.
        let cur_page = view.page;
        slim_hairline_strip(
            ui,
            |ui| {
                if ui
                    .add_enabled(
                        view.page > 0,
                        egui::Button::new(RichText::new("‹").size(13.0_f32))
                            .small()
                            .frame_when_inactive(false),
                    )
                    .on_hover_text("Previous slide (Left arrow)")
                    .clicked()
                {
                    view.page = view.page.saturating_sub(1);
                }
                ui.label(
                    design::mono_bold(format!("Slide {} / {total}", view.page + 1), 11.5_f32)
                        .color(p.text),
                );
                if ui
                    .add_enabled(
                        view.page + 1 < total,
                        egui::Button::new(RichText::new("›").size(13.0_f32))
                            .small()
                            .frame_when_inactive(false),
                    )
                    .on_hover_text("Next slide (Right arrow)")
                    .clicked()
                {
                    view.page += 1;
                }
                if total > 1
                    && compact_seg_button(ui, "Outline", outline_open, p)
                        .on_hover_text("Toggle slide outline switcher")
                        .clicked()
                {
                    view.show_outline = Some(!outline_open);
                }
                if !view.hosted_chrome {
                    ui.add(
                        egui::TextEdit::singleline(&mut view.doc_search)
                            .desired_width(150.0_f32)
                            .hint_text("Find in slides…"),
                    );
                    if !needle_lower.is_empty() {
                        let slide_label = format!(
                            "{} {}",
                            matching_slide_count,
                            if matching_slide_count == 1 {
                                "slide"
                            } else {
                                "slides"
                            }
                        );
                        if matching_slide_count > 0 {
                            tinted_pill(ui, &slide_label, p.amber, p);
                        } else {
                            neutral_pill(ui, &slide_label, p);
                        }
                        if matching_slide_count > 0
                            && !view.search_cache.matching_slides.contains(&view.page)
                            && ui
                                .small_button("Jump")
                                .on_hover_text("Jump to first matching slide")
                                .clicked()
                        {
                            view.page = view.search_cache.matching_slides[0];
                        }
                        if ui.small_button("×").on_hover_text("Clear search").clicked() {
                            view.doc_search.clear();
                        }
                    }
                }
            },
            |ui| {
                if !view.hosted_chrome {
                    let copy_id = ui.id().with(("office-slide-copy", cur_page));
                    let slide_blocks = match &self.pages[cur_page].body {
                        PageBody::Document(b) => b.as_slice(),
                        _ => &[],
                    };
                    copy_button_with_feedback(
                        ui,
                        copy_id,
                        "Copy slide",
                        &blocks_plain_text(slide_blocks),
                        p,
                    )
                    .on_hover_text("Copy current slide text");
                }
                let notes_label = if has_slide_notes { "Notes •" } else { "Notes" };
                let notes_hover = if has_slide_notes {
                    "Toggle speaker notes for this slide"
                } else {
                    "Toggle speaker notes (no notes on this slide)"
                };
                if compact_seg_button(ui, notes_label, view.show_notes, p)
                    .on_hover_text(notes_hover)
                    .clicked()
                {
                    view.show_notes = !view.show_notes;
                }
            },
        );

        let stage_h = ui.available_height().max(260.0_f32);
        ui.horizontal_top(|ui| {
            // Left collapsible Slide Outline Switcher
            if outline_open && total > 1 {
                let outline_w = (avail_w * 0.24_f32).clamp(185.0_f32, 236.0_f32);
                egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.set_width(outline_w - 14.0_f32);
                            ui.set_min_height((stage_h - 14.0_f32).max(180.0_f32));
                            ui.label(design::caption("SLIDES", p.muted));
                            ui.add_space(4.0_f32);
                            egui::ScrollArea::vertical()
                                .id_salt("office-slide-outline")
                                .auto_shrink([false, false])
                                .max_height((stage_h - 40.0_f32).max(160.0_f32))
                                .show(ui, |ui| {
                                    for (i, slide) in self.pages.iter().enumerate() {
                                        let selected = view.page == i;
                                        let is_match = !needle_lower.is_empty()
                                            && view.search_cache.matching_slides.contains(&i);
                                        let title = slide
                                            .subtitle
                                            .as_deref()
                                            .map(|s| document::truncate_words(s, 36))
                                            .unwrap_or_else(|| slide.name.clone());
                                        let bg_slot = ui.painter().add(egui::Shape::Noop);
                                        let stroke_slot = ui.painter().add(egui::Shape::Noop);
                                        let item = egui::Frame::NONE
                                            .inner_margin(egui::Margin::symmetric(8, 6))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width().max(1.0_f32));
                                                ui.horizontal(|ui| {
                                                    let slide_num_rt = if selected {
                                                        design::mono_bold(
                                                            format!("{:02}", i + 1),
                                                            11.0_f32,
                                                        )
                                                        .color(p.ink_on(p.accent, p.selection))
                                                    } else {
                                                        RichText::new(format!("{:02}", i + 1))
                                                            .monospace()
                                                            .size(11.0_f32)
                                                            .color(p.muted)
                                                    };
                                                    ui.label(slide_num_rt);
                                                    let slide_title_rt = if selected {
                                                        design::semibold(&title, theme::SMALL_TEXT)
                                                            .color(p.ink_on(p.text, p.selection))
                                                    } else {
                                                        design::medium(&title, theme::SMALL_TEXT)
                                                            .color(p.text)
                                                    };
                                                    ui.add(
                                                        egui::Label::new(slide_title_rt)
                                                            .truncate()
                                                            .selectable(false),
                                                    );
                                                });
                                            });
                                        let resp = ui.interact(
                                            item.response.rect,
                                            ui.id().with(("slide-outline-btn", i)),
                                            egui::Sense::click(),
                                        );
                                        let hovered = resp.hovered();
                                        let bg = if selected {
                                            p.selection
                                        } else if hovered {
                                            p.hover
                                        } else if is_match {
                                            p.amber.gamma_multiply(if dark { 0.14 } else { 0.12 })
                                        } else {
                                            Color32::TRANSPARENT
                                        };
                                        let stroke = if selected {
                                            Stroke::new(1.0_f32, p.accent)
                                        } else if hovered {
                                            Stroke::new(0.75_f32, p.border)
                                        } else if is_match {
                                            Stroke::new(0.75_f32, p.amber.gamma_multiply(0.55))
                                        } else {
                                            Stroke::new(0.75_f32, p.hairline)
                                        };
                                        if bg != Color32::TRANSPARENT {
                                            ui.painter().set(
                                                bg_slot,
                                                egui::epaint::RectShape::filled(
                                                    item.response.rect,
                                                    CornerRadius::same(5),
                                                    bg,
                                                ),
                                            );
                                        }
                                        ui.painter().set(
                                            stroke_slot,
                                            egui::epaint::RectShape::stroke(
                                                item.response.rect,
                                                CornerRadius::same(5),
                                                stroke,
                                                egui::StrokeKind::Inside,
                                            ),
                                        );
                                        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                            view.page = i;
                                        }
                                        ui.add_space(3.0_f32);
                                    }
                                });
                        });
                    });
                ui.add_space(6.0_f32);
            }

            // Main aspect-framed 16:9 Slide Stage
            ui.vertical(|ui| {
                let rem_w = ui.available_width().max(220.0_f32);
                let card_w = rem_w.min(SLIDE_CARD_MAX_W);
                let pad_x = ((rem_w - card_w) * 0.5_f32).max(0.0_f32);
                let aspect_h = (card_w * 9.0_f32 / 16.0_f32).clamp(260.0_f32, 540.0_f32);

                egui::ScrollArea::vertical()
                    .id_salt(("office-slide-stage", view.page))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let orig_spacing_x = ui.spacing().item_spacing.x;
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0_f32;
                            if pad_x > 1.0_f32 {
                                ui.add_space(pad_x);
                            }
                            let slide = &self.pages[view.page];
                            let card = egui::Frame::new()
                                .fill(p.panel)
                                .stroke(Stroke::new(1.0_f32, p.border))
                                .corner_radius(10)
                                .shadow(card_shadow(dark))
                                .inner_margin(egui::Margin::symmetric(30, 24))
                                .show(ui, |ui| {
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.x = orig_spacing_x;
                                        ui.set_width((card_w - 60.0_f32).max(160.0_f32));
                                        ui.set_min_height((aspect_h - 48.0_f32).max(200.0_f32));

                                        match &slide.body {
                                            PageBody::Document(blocks) if !blocks.is_empty() => {
                                                render_slide_blocks(
                                                    ui,
                                                    blocks,
                                                    &needle_lower,
                                                    view.page + 500,
                                                    &mut view.table_col_widths,
                                                    p,
                                                    dark,
                                                );
                                            }
                                            _ => {
                                                ui.add_space(40.0_f32);
                                                ui.vertical_centered(|ui| {
                                                    neutral_pill(
                                                        ui,
                                                        &format!("SLIDE {}", view.page + 1),
                                                        p,
                                                    );
                                                    ui.add_space(6.0_f32);
                                                    ui.label(
                                                        design::medium(
                                                            "No extractable text on this slide",
                                                            15.0_f32,
                                                        )
                                                        .color(p.muted),
                                                    );
                                                    ui.label(
                                                        RichText::new("This slide may contain only images, shapes, or vector artwork.")
                                                            .size(theme::SMALL_TEXT)
                                                            .color(p.muted),
                                                    );
                                                });
                                            }
                                        }
                                    });
                                });
                            design::specimen_card_chrome(
                                ui.painter(),
                                card.response.rect,
                                10.0_f32,
                                Some(theme::ACCENT),
                                p,
                                dark,
                            );
                        });
                        if view.show_notes {
                            ui.add_space(8.0_f32);
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0_f32;
                                if pad_x > 1.0_f32 {
                                    ui.add_space(pad_x);
                                }
                                let notes_text = self.pages[view.page]
                                    .notes
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty());
                                egui::Frame::new()
                                    .fill(p.field)
                                    .stroke(Stroke::new(1.0_f32, p.hairline))
                                    .corner_radius(8)
                                    .inner_margin(egui::Margin::symmetric(20, 12))
                                    .show(ui, |ui| {
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.x = orig_spacing_x;
                                            ui.set_width((card_w - 40.0_f32).max(160.0_f32));
                                            ui.label(design::caption("SPEAKER NOTES", p.muted));
                                            ui.add_space(4.0_f32);
                                            if let Some(notes) = notes_text {
                                                let fmt = egui::TextFormat {
                                                    font_id: FontId::proportional(theme::SMALL_TEXT),
                                                    line_height: Some(theme::SMALL_TEXT * 1.45_f32),
                                                    color: p.text,
                                                    ..Default::default()
                                                };
                                                let mut job = egui::text::LayoutJob::default();
                                                append_highlighted(
                                                    &mut job,
                                                    notes,
                                                    &fmt,
                                                    &needle_lower,
                                                    p,
                                                    dark,
                                                );
                                                ui.add(egui::Label::new(job).wrap().selectable(true));
                                            } else {
                                                ui.label(
                                                    design::italic(
                                                        "No speaker notes on this slide.",
                                                        theme::SMALL_TEXT,
                                                    )
                                                    .color(p.muted),
                                                );
                                            }
                                        });
                                    });
                            });
                        }
                        ui.add_space(12.0_f32);
                    });
            });
        });
    }
}

fn sync_active_table_filter(view: &mut View, table: &mut data_view::TableView) {
    if view.hosted_chrome || view.pending_table_filter_sync {
        let needs_sync = view.pending_table_filter_sync
            || view
                .synced_table_filter
                .as_ref()
                .is_none_or(|(pg, q)| *pg != view.page || q != &view.doc_search);
        if needs_sync {
            table.set_filter(view.doc_search.clone());
            view.synced_table_filter = Some((view.page, view.doc_search.clone()));
            view.pending_table_filter_sync = false;
        }
    }
}

fn contains_ci_fast(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_lower.is_ascii() {
        let hb = haystack.as_bytes();
        let nb = needle_lower.as_bytes();
        if nb.len() > hb.len() {
            return false;
        }
        return hb
            .windows(nb.len())
            .any(|w| w.iter().zip(nb).all(|(&a, &b)| a.to_ascii_lowercase() == b));
    }
    haystack.to_lowercase().contains(needle_lower)
}

// ---------------------------------------------------------------------------
// Split-pane Formula Explorer
// ---------------------------------------------------------------------------

fn render_formula_filter_pills(
    ui: &mut Ui,
    total_count: usize,
    error_count: usize,
    special_count: usize,
    active_filter: &mut FormulaFilter,
    p: theme::Palette,
    compact_labels: bool,
) {
    let mut filters: Vec<(FormulaFilter, String, Option<Color32>, &'static str)> = vec![(
        FormulaFilter::All,
        format!("All ({total_count})"),
        None,
        "Show all formula cells on this worksheet",
    )];
    if error_count > 0 {
        filters.push((
            FormulaFilter::Errors,
            format!("Errors ({error_count})"),
            Some(theme::CORAL),
            "Show only formula cells with stored error values",
        ));
    }
    if special_count > 0 {
        filters.push((
            FormulaFilter::Special,
            if compact_labels {
                format!("Shared ({special_count})")
            } else {
                format!("Shared/Array ({special_count})")
            },
            Some(p.amber),
            "Show shared, array, and data-table formula cells",
        ));
    }
    for (kind, label, tone, tip) in filters {
        let active = *active_filter == kind;
        let fill = if active { p.selection } else { Color32::TRANSPARENT };
        let color = if active {
            p.ink_on(tone.unwrap_or(p.accent), fill)
        } else if let Some(t) = tone {
            p.ink(t)
        } else {
            p.muted
        };
        let pill_rt = if active {
            design::semibold(label, 11.5_f32).color(color)
        } else {
            design::medium(label, 11.5_f32).color(color)
        };
        let mut btn = egui::Button::new(pill_rt)
            .small()
            .corner_radius(4)
            .wrap_mode(egui::TextWrapMode::Extend);
        if active {
            btn = btn.fill(fill).stroke(Stroke::new(
                0.75_f32,
                tone.unwrap_or(p.accent).gamma_multiply(0.45_f32),
            ));
        } else {
            btn = btn.frame_when_inactive(false);
        }
        if ui.add(btn).on_hover_text(tip).clicked() {
            *active_filter = kind;
        }
    }
}

fn formula_explorer_ui(
    ui: &mut Ui,
    sheet: &str,
    sheet_idx: usize,
    cells: &[formulas::Cell],
    view: &mut View,
    filter_bar_merged: bool,
) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;

    if cells.is_empty() {
        view.last_match_total = 0;
        render_status_plate(
            ui,
            "FORMULAS",
            p.muted,
            &format!("No formula cells on {sheet}"),
            "This worksheet stores only literal values. Switch to Values to browse its grid.",
        );
        return;
    }

    let error_count = cells.iter().filter(|c| c.is_error).count();
    let special_count = cells.iter().filter(|c| c.kind_label != "Normal").count();
    if view.formula_filter == FormulaFilter::Errors && error_count == 0 {
        view.formula_filter = FormulaFilter::All;
    }
    if view.formula_filter == FormulaFilter::Special && special_count == 0 {
        view.formula_filter = FormulaFilter::All;
    }

    // Filter bar (omitted when merged into the sheet hairline strip, or when hosted with no extra filter pills).
    let show_formula_bar =
        !filter_bar_merged && (!view.hosted_chrome || error_count > 0 || special_count > 0);
    if show_formula_bar {
        ui.scope(|ui| {
            ui.spacing_mut().interact_size.y = 22.0_f32;
            ui.horizontal_wrapped(|ui| {
                if !view.hosted_chrome {
                    ui.add(
                        egui::TextEdit::singleline(&mut view.formula_query)
                            .desired_width(210.0_f32)
                            .hint_text("Filter cell, formula, or value…"),
                    );
                    if !view.formula_query.is_empty()
                        && ui.small_button("×").on_hover_text("Clear filter").clicked()
                    {
                        view.formula_query.clear();
                    }
                    ui.separator();
                }
                render_formula_filter_pills(
                    ui,
                    cells.len(),
                    error_count,
                    special_count,
                    &mut view.formula_filter,
                    p,
                    false,
                );
            });
        });

        ui.add_space(4.0_f32);
    }

    let q_trimmed = view.formula_query.trim();
    let cache_hit = view.search_cache.valid
        && view.search_cache.expressions
        && view.search_cache.page == sheet_idx
        && view.search_cache.formula_filter == view.formula_filter
        && view.search_cache.formula_cell_count == cells.len()
        && view.search_cache.formula_query_raw == q_trimmed;
    if !cache_hit {
        let q_lower = q_trimmed.to_lowercase();
        let exact_addr = formulas::position(q_trimmed);
        view.search_cache.filtered_formula_indices.clear();
        for (i, c) in cells.iter().enumerate() {
            let kind_ok = match view.formula_filter {
                FormulaFilter::All => true,
                FormulaFilter::Errors => c.is_error,
                FormulaFilter::Special => c.kind_label != "Normal",
            };
            if !kind_ok {
                continue;
            }
            let matched = q_lower.is_empty()
                || contains_ci_fast(&c.address, &q_lower)
                || contains_ci_fast(&c.expression, &q_lower)
                || c.cached
                    .as_deref()
                    .is_some_and(|v| contains_ci_fast(v, &q_lower))
                || contains_ci_fast(&c.metadata, &q_lower);
            if matched {
                view.search_cache.filtered_formula_indices.push(i);
            }
        }
        // Prioritize an exact cell-address match at the top of the filtered list.
        if let Some(pos) = exact_addr {
            if let Some(match_pos) = view
                .search_cache
                .filtered_formula_indices
                .iter()
                .position(|&idx| cells[idx].pos == pos)
            {
                if match_pos > 0 {
                    let exact_idx = view.search_cache.filtered_formula_indices.remove(match_pos);
                    view.search_cache
                        .filtered_formula_indices
                        .insert(0, exact_idx);
                }
            }
        }
        view.search_cache.page = sheet_idx;
        view.search_cache.formula_query_raw.clear();
        view.search_cache.formula_query_raw.push_str(q_trimmed);
        view.search_cache.query_lower = q_lower;
        view.search_cache.expressions = true;
        view.search_cache.formula_filter = view.formula_filter;
        view.search_cache.formula_cell_count = cells.len();
        view.search_cache.total_matches = view.search_cache.filtered_formula_indices.len();
        view.search_cache.valid = true;
    }

    let filtered_len = view.search_cache.filtered_formula_indices.len();
    view.last_match_total = filtered_len;
    if filtered_len == 0 {
        view.active_match = 0;
        view.scroll_to_active_match = false;
        render_status_plate(
            ui,
            "NO MATCHES",
            p.muted,
            "No matching formula cells",
            "Clear or broaden the formula filter to inspect stored expressions on this sheet.",
        );
        return;
    }

    // Resolve persisted selection for this sheet (or step via Find next/prev).
    let first_filtered = view.search_cache.filtered_formula_indices[0];
    let current_cell_idx = *view
        .sheet_formula_idx
        .entry(sheet_idx)
        .or_insert(first_filtered);
    let mut selected_in_filtered = if view.scroll_to_active_match {
        view.scroll_to_active_match = false;
        view.active_match %= filtered_len;
        view.active_match
    } else {
        view.search_cache
            .filtered_formula_indices
            .iter()
            .position(|&idx| idx == current_cell_idx)
            .unwrap_or(0)
    };

    // Keyboard Up / Down navigation when not editing text.
    if !ui.ctx().wants_keyboard_input() && filtered_len > 1 {
        let up = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
        let down = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
        if up && selected_in_filtered > 0 {
            selected_in_filtered = selected_in_filtered.saturating_sub(1);
        } else if down && selected_in_filtered + 1 < filtered_len {
            selected_in_filtered += 1;
        }
    }
    let filtered: &[usize] = &view.search_cache.filtered_formula_indices;
    let q_lower: &str = &view.search_cache.query_lower;
    let mut active_idx = filtered[selected_in_filtered];

    let total_w = ui.available_width().max(220.0_f32);
    let total_h = ui.available_height().max(240.0_f32);
    let stacked = total_w < 520.0_f32;
    let formula_filter_tag = view.formula_filter as u8;
    let mut jump_to_idx: Option<usize> = None;

    let render_list_pane = |ui: &mut Ui, pane_w: f32, pane_h: f32, active_idx: &mut usize| {
        ui.vertical(|ui| {
            ui.set_width(pane_w);
            let left_frame = egui::Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(6)
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.set_width((pane_w - 14.0_f32).max(120.0_f32));
                        ui.set_min_height((pane_h - 14.0_f32).max(120.0_f32));
                ui.horizontal(|ui| {
                    ui.label(design::caption("FORMULA CELLS", p.muted));
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{} / {}", filtered.len(), cells.len()))
                                .monospace()
                                .size(11.0_f32)
                                .color(p.muted),
                        );
                    });
                });
                ui.add_space(4.0_f32);

                let row_h = 46.0_f32;
                let scroll_h = (pane_h - 46.0_f32).max(100.0_f32);
                egui::ScrollArea::vertical()
                    .id_salt(("formula-explorer-list", sheet_idx, &q_lower, formula_filter_tag))
                    .auto_shrink([false, false])
                    .max_height(scroll_h)
                    .show_rows(ui, row_h, filtered.len(), |ui, range| {
                        let inner_w = ui.available_width().max(120.0_f32);
                        for vis_pos in range {
                            let cell_idx = filtered[vis_pos];
                            let cell = &cells[cell_idx];
                            let is_sel = cell_idx == *active_idx;
                            let (rect, resp) = ui.allocate_exact_size(
                                egui::vec2(inner_w, row_h - 2.0_f32),
                                egui::Sense::click(),
                            );
                            let bg = if is_sel {
                                p.selection
                            } else if resp.hovered() {
                                p.hover
                            } else if vis_pos % 2 == 1 {
                                p.panel.lerp_to_gamma(p.field, 0.45_f32)
                            } else {
                                Color32::TRANSPARENT
                            };
                            if bg != Color32::TRANSPARENT {
                                ui.painter().rect_filled(rect, 5, bg);
                            }
                            if is_sel {
                                let bar = Rect::from_min_max(
                                    rect.min,
                                    egui::pos2(rect.left() + 3.0_f32, rect.bottom()),
                                );
                                ui.painter().rect_filled(
                                    bar,
                                    CornerRadius::same(2),
                                    if cell.is_error { theme::CORAL } else { p.accent },
                                );
                            }
                            ui.painter().line_segment(
                                [
                                    egui::pos2(rect.left() + 4.0_f32, rect.bottom()),
                                    egui::pos2(rect.right() - 4.0_f32, rect.bottom()),
                                ],
                                Stroke::new(0.5_f32, p.hairline.gamma_multiply(0.75_f32)),
                            );

                            let text_bg = if bg == Color32::TRANSPARENT { p.panel } else { bg };
                            let addr_color = if cell.is_error {
                                p.ink_on(theme::CORAL, text_bg)
                            } else if is_sel {
                                p.ink_on(p.accent, text_bg)
                            } else {
                                p.ink_on(theme::BLUE, text_bg)
                            };
                            // Row top: Cell ref left + clipped cached value right (no overlap on narrow panes).
                            let addr_galley = ui.painter().layout_no_wrap(
                                cell.address.clone(),
                                FontId::new(12.5_f32, theme::font_mono_bold()),
                                addr_color,
                            );
                            let addr_w = addr_galley.size().x;
                            ui.painter().galley(
                                egui::pos2(rect.left() + 9.0_f32, rect.top() + 5.0_f32),
                                addr_galley,
                                addr_color,
                            );
                            let val_left = (rect.left() + 9.0_f32 + addr_w + 8.0_f32)
                                .min(rect.right() - 8.0_f32);
                            let val_right = rect.right() - 8.0_f32;
                            let val_avail_w = val_right - val_left;
                            if val_avail_w >= 18.0_f32 {
                                let val_preview = match cell.cached.as_deref() {
                                    Some("") => "(empty)".to_owned(),
                                    Some(v) => document::truncate_words(v, 18),
                                    None => "no cache".to_owned(),
                                };
                                let val_color = if cell.is_error {
                                    p.ink_on(theme::CORAL, text_bg)
                                } else if cell.cached.is_some() {
                                    p.ink_on(p.text, text_bg)
                                } else {
                                    p.muted
                                };
                                let mut val_job = egui::text::LayoutJob::single_section(
                                    val_preview,
                                    egui::TextFormat {
                                        font_id: FontId::monospace(11.5_f32),
                                        color: val_color,
                                        ..Default::default()
                                    },
                                );
                                val_job.wrap =
                                    egui::text::TextWrapping::truncate_at_width(val_avail_w);
                                let val_galley = ui.painter().layout_job(val_job);
                                let val_clip = ui.painter().clip_rect().intersect(
                                    Rect::from_min_max(
                                        egui::pos2(val_left, rect.top() + 3.0_f32),
                                        egui::pos2(val_right, rect.top() + 22.0_f32),
                                    ),
                                );
                                let val_x = (val_right - val_galley.size().x).max(val_left);
                                ui.painter().with_clip_rect(val_clip).galley(
                                    egui::pos2(val_x, rect.top() + 6.0_f32),
                                    val_galley,
                                    val_color,
                                );
                            }
                            // Row bottom: truncated formula expression
                            let expr_preview = if cell.expression.is_empty() {
                                "(no stored expression)".to_owned()
                            } else {
                                let one_line: String = cell
                                    .expression
                                    .chars()
                                    .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
                                    .collect();
                                let prefixed = if one_line.starts_with('=') {
                                    one_line
                                } else {
                                    format!("={one_line}")
                                };
                                document::truncate_words(&prefixed, 38)
                            };
                            let expr_clip = ui.painter().clip_rect().intersect(Rect::from_min_max(
                                egui::pos2(rect.left() + 9.0_f32, rect.top() + 22.0_f32),
                                egui::pos2(rect.right() - 8.0_f32, rect.bottom() - 2.0_f32),
                            ));
                            ui.painter().with_clip_rect(expr_clip).text(
                                egui::pos2(rect.left() + 9.0_f32, rect.top() + 24.0_f32),
                                egui::Align2::LEFT_TOP,
                                expr_preview,
                                FontId::monospace(11.5_f32),
                                p.muted,
                            );

                            if resp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                *active_idx = cell_idx;
                            }
                            ui.add_space(2.0_f32);
                        }
                    });
                    });
                });
            design::specimen_card_chrome(
                ui.painter(),
                left_frame.response.rect,
                6.0_f32,
                None,
                p,
                dark,
            );
        });
    };

    let render_detail_pane = |ui: &mut Ui, detail_w: f32, detail_h: f32, active_idx: usize, jump_to_idx: &mut Option<usize>| {
        let c = &cells[active_idx];
        ui.vertical(|ui| {
            ui.set_width(detail_w);
            egui::ScrollArea::vertical()
                .id_salt(("formula-detail-pane", sheet_idx, active_idx))
                .auto_shrink([false, false])
                .max_height(detail_h)
                .show(ui, |ui| {
                    let accent = if c.is_error {
                        Some(theme::CORAL)
                    } else {
                        Some(theme::BLUE)
                    };
                    let card = egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(16, 14))
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.set_width((detail_w - 34.0_f32).max(160.0_f32));
                        // Detail Header
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                design::mono_bold(format!("{sheet} · {}", c.address), 18.0_f32)
                                    .color(p.text),
                            );
                            if c.is_error {
                                tinted_pill(ui, "ERROR", theme::CORAL, p);
                            } else if c.cached.is_some() {
                                tinted_pill(ui, "CACHED", theme::GREEN, p);
                            } else {
                                tinted_pill(ui, "NO CACHE", p.amber, p);
                            }
                            if c.kind_label != "Normal" {
                                tinted_pill(ui, c.kind_label, p.amber, p);
                            }
                            if !c.metadata.is_empty() {
                                neutral_pill(ui, &c.metadata, p);
                            }
                        });

                        ui.add_space(10.0_f32);

                        // Section 1: Syntax-tinted Stored Formula Expression
                        ui.horizontal_wrapped(|ui| {
                            ui.label(design::caption("STORED EXPRESSION", p.muted));
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                if !c.expression.is_empty() {
                                    let copy_id =
                                        ui.id().with(("copy-formula-expr", sheet_idx, active_idx));
                                    let expr_copy: Cow<'_, str> = if c.expression.starts_with('=')
                                    {
                                        Cow::Borrowed(c.expression.as_str())
                                    } else {
                                        Cow::Owned(format!("={}", c.expression))
                                    };
                                    copy_button_with_feedback(
                                        ui,
                                        copy_id,
                                        "Copy formula",
                                        &expr_copy,
                                        p,
                                    )
                                    .on_hover_text("Copy literal formula expression");
                                }
                            });
                        });
                        ui.add_space(4.0_f32);
                        egui::Frame::new()
                            .fill(p.field)
                            .stroke(Stroke::new(1.0_f32, p.hairline))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width().max(1.0_f32));
                                if c.expression.is_empty() {
                                    ui.label(
                                        design::italic(
                                            "No literal expression text stored on this cell record (may inherit from a shared formula group).",
                                            theme::SMALL_TEXT,
                                        )
                                        .color(p.muted),
                                    );
                                } else {
                                    let max_w = ui.available_width().max(120.0_f32);
                                    let job = highlight_formula_job(&c.expression, p, max_w);
                                    ui.add(egui::Label::new(job).selectable(true));
                                }
                            });

                        ui.add_space(12.0_f32);

                        // Section 2: Cached Stored Value
                        ui.horizontal_wrapped(|ui| {
                            ui.label(design::caption("CACHED STORED VALUE", p.muted));
                            neutral_pill_colored(ui, c.value_kind, p.text, p);
                            neutral_pill(ui, "Not recalculated", p);
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                if let Some(val) = c.cached.as_deref().filter(|v| !v.is_empty()) {
                                    let copy_id =
                                        ui.id().with(("copy-formula-val", sheet_idx, active_idx));
                                    copy_button_with_feedback(
                                        ui,
                                        copy_id,
                                        "Copy value",
                                        val,
                                        p,
                                    )
                                    .on_hover_text("Copy cached stored value");
                                }
                            });
                        });
                        ui.add_space(4.0_f32);
                        let val_fill = if c.is_error {
                            p.field.lerp_to_gamma(theme::CORAL, if dark { 0.14 } else { 0.08 })
                        } else {
                            p.plinth
                        };
                        let val_stroke = if c.is_error {
                            theme::CORAL.gamma_multiply(0.55)
                        } else {
                            p.hairline
                        };
                        egui::Frame::new()
                            .fill(val_fill)
                            .stroke(Stroke::new(1.0_f32, val_stroke))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(12, 9))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width().max(1.0_f32));
                                match c.cached.as_deref() {
                                    None => {
                                        ui.label(
                                            design::italic(
                                                "No cached <v> element stored in this cell (absent values are never treated as zero).",
                                                theme::SMALL_TEXT,
                                            )
                                            .color(p.muted),
                                        );
                                    }
                                    Some("") => {
                                        ui.label(
                                            design::italic(
                                                format!("{} · empty value element", c.value_kind),
                                                theme::SMALL_TEXT,
                                            )
                                            .color(p.muted),
                                        );
                                    }
                                    Some(value) => {
                                        let fg = if c.is_error {
                                            p.ink_on(theme::CORAL, val_fill)
                                        } else {
                                            p.ink_on(p.text, val_fill)
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                design::mono_bold(value, 15.0_f32).color(fg),
                                            )
                                            .wrap()
                                            .selectable(true),
                                        );
                                    }
                                }
                            });

                        // Section 3: Dependencies, Functions & Dependents
                        let dependents: Vec<usize> = if cells.len() <= 2500 {
                            cells
                                .iter()
                                .enumerate()
                                .filter(|&(idx, other)| {
                                    idx != active_idx
                                        && other.references.iter().any(|r| {
                                            formulas::local_cell_pos(r) == Some(c.pos)
                                        })
                                })
                                .map(|(idx, _)| idx)
                                .collect()
                        } else {
                            Vec::new()
                        };

                        if !c.references.is_empty()
                            || !c.functions.is_empty()
                            || !dependents.is_empty()
                        {
                            ui.add_space(12.0_f32);
                            ui.separator();
                            ui.add_space(6.0_f32);
                        }

                        if !c.references.is_empty() {
                            let ref_cap = if c.refs_capped { "+" } else { "" };
                            ui.label(design::caption(
                                &format!("REFERENCES ({}{ref_cap})", c.references.len()),
                                p.muted,
                            ));
                            ui.add_space(4.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                                for reference in &c.references {
                                    let target = formulas::local_cell_pos(reference).and_then(|pos| {
                                        cells.binary_search_by_key(&pos, |cell| cell.pos).ok()
                                    });
                                    if let Some(target_idx) = target {
                                        let btn = ui
                                            .add(
                                                egui::Button::new(
                                                    design::mono_bold(
                                                        format!("{reference} →"),
                                                        11.5_f32,
                                                    )
                                                    .color(p.ink(theme::BLUE)),
                                                )
                                                .small(),
                                            )
                                            .on_hover_text(format!(
                                                "Jump to formula cell {} on {sheet}",
                                                cells[target_idx].address
                                            ));
                                        if btn.clicked() {
                                            *jump_to_idx = Some(target_idx);
                                        }
                                    } else {
                                        let resp = neutral_pill_colored(
                                            ui,
                                            reference,
                                            p.ink(theme::BLUE),
                                            p,
                                        );
                                        resp.on_hover_text(if reference.contains('!') {
                                            "Cross-sheet cell or range reference"
                                        } else if reference.contains(':') {
                                            "Worksheet range reference"
                                        } else {
                                            "Data cell reference (switch to Values to inspect)"
                                        });
                                    }
                                }
                                if c.refs_capped {
                                    tinted_pill(
                                        ui,
                                        &format!("Capped at {}", c.references.len()),
                                        p.amber,
                                        p,
                                    );
                                }
                            });
                            ui.add_space(8.0_f32);
                        }

                        if !c.functions.is_empty() {
                            let fn_cap = if c.funcs_capped { "+" } else { "" };
                            ui.label(design::caption(
                                &format!("FUNCTIONS ({}{fn_cap})", c.functions.len()),
                                p.muted,
                            ));
                            ui.add_space(4.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                                for func in &c.functions {
                                    tinted_pill(ui, func, p.accent, p);
                                }
                                if c.funcs_capped {
                                    tinted_pill(
                                        ui,
                                        &format!("Capped at {}", c.functions.len()),
                                        p.amber,
                                        p,
                                    );
                                }
                            });
                            ui.add_space(8.0_f32);
                        }

                        if !dependents.is_empty() {
                            ui.label(design::caption(
                                &format!("REFERENCED BY ({})", dependents.len()),
                                p.muted,
                            ));
                            ui.add_space(4.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                                for &dep_idx in dependents.iter().take(16) {
                                    let dep = &cells[dep_idx];
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                design::mono_bold(
                                                    format!("← {}", dep.address),
                                                    11.5_f32,
                                                )
                                                .color(p.ink(theme::GREEN)),
                                            )
                                            .small(),
                                        )
                                        .on_hover_text(if dep.expression.starts_with('=') {
                                            dep.expression.clone()
                                        } else {
                                            format!("={}", dep.expression)
                                        })
                                        .clicked()
                                    {
                                        *jump_to_idx = Some(dep_idx);
                                    }
                                }
                                if dependents.len() > 16 {
                                    neutral_pill(
                                        ui,
                                        &format!("+{} more", dependents.len().saturating_sub(16)),
                                        p,
                                    );
                                }
                            });
                        }
                            });
                        });
                    design::specimen_card_chrome(
                        ui.painter(),
                        card.response.rect,
                        8.0_f32,
                        accent,
                        p,
                        dark,
                    );
                });
        });
    };

    if stacked {
        let list_h = (total_h * 0.40_f32).clamp(140.0_f32, 240.0_f32);
        let detail_h = (total_h - list_h - 6.0_f32).max(140.0_f32);
        ui.vertical(|ui| {
            render_list_pane(ui, total_w, list_h, &mut active_idx);
            ui.add_space(6.0_f32);
            render_detail_pane(ui, total_w, detail_h, active_idx, &mut jump_to_idx);
        });
    } else {
        let list_w = (total_w * 0.37_f32).clamp(215.0_f32, 360.0_f32);
        ui.horizontal_top(|ui| {
            render_list_pane(ui, list_w, total_h, &mut active_idx);
            ui.add_space(6.0_f32);
            let detail_w = ui.available_width().max(200.0_f32);
            render_detail_pane(ui, detail_w, total_h, active_idx, &mut jump_to_idx);
        });
    }

    if let Some(target_idx) = jump_to_idx {
        view.formula_query.clear();
        view.formula_filter = FormulaFilter::All;
        view.sheet_formula_idx.insert(sheet_idx, target_idx);
    } else {
        view.sheet_formula_idx.insert(sheet_idx, active_idx);
    }
}

fn highlight_formula_job(
    expr: &str,
    p: theme::Palette,
    max_width: f32,
) -> egui::text::LayoutJob {
    let font = FontId::monospace(theme::MONO_TEXT);
    let bold_font = FontId::new(theme::MONO_TEXT, theme::font_mono_bold());
    let make = |font_id: FontId, color: Color32| egui::TextFormat {
        font_id,
        color,
        line_height: Some(theme::MONO_TEXT * 1.42_f32),
        ..Default::default()
    };
    let fmt_plain = make(font.clone(), p.text);
    let fmt_func = make(bold_font.clone(), p.ink_on(p.accent, p.field));
    let fmt_ref = make(font.clone(), p.ink_on(p.blue, p.field));
    let fmt_str = make(font.clone(), p.ink_on(p.green, p.field));
    let fmt_num = make(font.clone(), p.ink_on(p.amber, p.field));
    let fmt_err = make(bold_font, p.ink_on(theme::CORAL, p.field));
    let fmt_op = make(font, p.muted.lerp_to_gamma(p.text, 0.30_f32));

    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = max_width;
    if !expr.starts_with('=') {
        job.append("=", 0.0_f32, fmt_op.clone());
    }

    let bytes = expr.as_bytes();
    let len = bytes.len();
    let mut i = 0_usize;
    while i < len {
        let b = bytes[i];
        if b >= 128 {
            let start = i;
            while i < len && bytes[i] >= 128 {
                i += expr[i..].chars().next().map_or(1, char::len_utf8);
            }
            job.append(&expr[start..i], 0.0_f32, fmt_plain.clone());
            continue;
        }
        // String literal
        if b == b'"' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'"' {
                    i += 1;
                    if bytes.get(i) == Some(&b'"') {
                        i += 1;
                        continue;
                    }
                    break;
                }
                i += if bytes[i] < 128 {
                    1
                } else {
                    expr[i..].chars().next().map_or(1, char::len_utf8)
                };
            }
            job.append(&expr[start..i], 0.0_f32, fmt_str.clone());
            continue;
        }
        // Quoted sheet ref `'Sheet'!A1:B2`
        if b == b'\'' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\'' {
                    i += 1;
                    if bytes.get(i) == Some(&b'\'') {
                        i += 1;
                        continue;
                    }
                    break;
                }
                i += if bytes[i] < 128 {
                    1
                } else {
                    expr[i..].chars().next().map_or(1, char::len_utf8)
                };
            }
            if bytes.get(i) == Some(&b'!') {
                i += 1;
                while i < len
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'$' | b':'))
                {
                    i += 1;
                }
            }
            job.append(&expr[start..i], 0.0_f32, fmt_ref.clone());
            continue;
        }
        // Error literal `#REF!`, `#DIV/0!`, `#N/A`
        if b == b'#' {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric()
                    || matches!(bytes[i], b'/' | b'!' | b'?' | b'_'))
            {
                i += 1;
            }
            job.append(&expr[start..i], 0.0_f32, fmt_err.clone());
            continue;
        }
        // Number literal
        if b.is_ascii_digit()
            || (b == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            let start = i;
            while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            if matches!(bytes.get(i), Some(b'e' | b'E')) {
                let mut e = i + 1;
                if matches!(bytes.get(e), Some(b'+' | b'-')) {
                    e += 1;
                }
                let d0 = e;
                while e < len && bytes[e].is_ascii_digit() {
                    e += 1;
                }
                if e > d0 {
                    i = e;
                }
            }
            if bytes.get(i) == Some(&b'%') {
                i += 1;
            }
            job.append(&expr[start..i], 0.0_f32, fmt_num.clone());
            continue;
        }
        // Identifier / Function / Cell reference
        if b.is_ascii_alphabetic() || b == b'$' || b == b'_' {
            let start = i;
            while i < len
                && (bytes[i].is_ascii_alphanumeric()
                    || matches!(bytes[i], b'_' | b'.' | b'$'))
            {
                i += 1;
            }
            if bytes.get(i) == Some(&b'(') {
                job.append(&expr[start..i], 0.0_f32, fmt_func.clone());
            } else if bytes.get(i) == Some(&b'!') {
                i += 1;
                while i < len
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'$' | b':'))
                {
                    i += 1;
                }
                job.append(&expr[start..i], 0.0_f32, fmt_ref.clone());
            } else {
                let token = &expr[start..i];
                let mut end = i;
                let is_ref = looks_like_cell_ref(token);
                if is_ref && bytes.get(end) == Some(&b':') {
                    let mut k = end + 1;
                    while k < len && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'$') {
                        k += 1;
                    }
                    if looks_like_cell_ref(&expr[end + 1..k]) {
                        end = k;
                        i = end;
                    }
                }
                let fmt = if is_ref {
                    fmt_ref.clone()
                } else if token.eq_ignore_ascii_case("TRUE") || token.eq_ignore_ascii_case("FALSE")
                {
                    fmt_num.clone()
                } else {
                    fmt_plain.clone()
                };
                job.append(&expr[start..end], 0.0_f32, fmt);
            }
            continue;
        }
        // Whitespace
        if b.is_ascii_whitespace() {
            let start = i;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            job.append(&expr[start..i], 0.0_f32, fmt_plain.clone());
            continue;
        }
        // Operators & punctuation
        let start = i;
        i += 1;
        job.append(&expr[start..i], 0.0_f32, fmt_op.clone());
    }
    job
}

fn looks_like_cell_ref(token: &str) -> bool {
    let clean: String = token.chars().filter(|&c| c != '$').collect();
    formulas::position(&clean).is_some()
}

// ---------------------------------------------------------------------------
// Document & Presentation Block Rendering
// ---------------------------------------------------------------------------

fn estimate_doc_block_height(block: &DocBlock, content_w: f32) -> f32 {
    let chars_per_line = (content_w / 8.4_f32).max(20.0_f32);
    match block {
        DocBlock::Eyebrow { .. } => 22.0_f32,
        DocBlock::Heading { level, text } => {
            let cw = match *level {
                1 => 13.5_f32,
                2 => 11.0_f32,
                _ => 9.5_f32,
            };
            let lh = match *level {
                1 => 32.0_f32,
                2 => 26.0_f32,
                _ => 22.0_f32,
            };
            let lines = ((text.chars().count() as f32) / (content_w / cw).max(14.0_f32))
                .ceil()
                .max(1.0_f32);
            lines * lh + if *level == 1 { 24.0_f32 } else { 14.0_f32 }
        }
        DocBlock::Paragraph {
            text, list_depth, ..
        } => {
            let newlines = text.bytes().filter(|&b| b == b'\n').count();
            let eff_cpl = if list_depth.is_some() {
                (chars_per_line - 4.0_f32).max(14.0_f32)
            } else {
                chars_per_line
            };
            let lines = ((text.chars().count() as f32) / eff_cpl)
                .ceil()
                .max(1.0_f32)
                + newlines as f32;
            lines * 23.0_f32 + if list_depth.is_some() { 5.0_f32 } else { 8.0_f32 }
        }
        DocBlock::Code { text } => {
            let lines = text.bytes().filter(|&b| b == b'\n').count().saturating_add(1);
            (lines.min(300) as f32) * 19.0_f32 + 28.0_f32
        }
        DocBlock::Table { rows, .. } => (rows.len().max(1) as f32) * 28.0_f32 + 16.0_f32,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_slide_blocks(
    ui: &mut Ui,
    blocks: &[DocBlock],
    needle_lower: &str,
    salt: usize,
    table_widths_cache: &mut HashMap<(usize, usize, u32), Vec<f32>>,
    p: theme::Palette,
    dark: bool,
) {
    let mut no_jump = None;
    let mut last_underlined_h1_idx: Option<usize> = None;
    let mut prev_was_eyebrow = false;
    for (idx, block) in blocks.iter().enumerate() {
        let _ = render_single_doc_block(
            ui,
            idx,
            idx,
            block,
            needle_lower,
            true,
            salt,
            &mut no_jump,
            &mut last_underlined_h1_idx,
            prev_was_eyebrow,
            table_widths_cache,
            p,
            dark,
        );
        prev_was_eyebrow = matches!(block, DocBlock::Eyebrow { .. });
    }
}

#[allow(clippy::too_many_arguments)]
fn render_single_doc_block(
    ui: &mut Ui,
    idx: usize,
    orig_idx: usize,
    block: &DocBlock,
    needle_lower: &str,
    slide_mode: bool,
    salt: usize,
    jump_to: &mut Option<usize>,
    last_underlined_h1_idx: &mut Option<usize>,
    prev_was_eyebrow: bool,
    table_widths_cache: &mut HashMap<(usize, usize, u32), Vec<f32>>,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let body_size = if slide_mode { 16.5_f32 } else { theme::BODY_TEXT };
    match block {
        DocBlock::Eyebrow { title, byline } => {
            let mut job = egui::text::LayoutJob::default();
            let title_fmt = egui::TextFormat {
                font_id: FontId::new(12.0_f32, theme::font_semibold()),
                color: p.ink_on(p.accent, p.panel),
                extra_letter_spacing: 0.4_f32,
                ..Default::default()
            };
            append_highlighted(&mut job, title, &title_fmt, needle_lower, p, dark);
            if let Some(author) = byline {
                let sep_fmt = egui::TextFormat {
                    font_id: FontId::proportional(12.0_f32),
                    color: p.muted.gamma_multiply(0.75_f32),
                    ..Default::default()
                };
                job.append("  ·  ", 0.0_f32, sep_fmt);
                let by_fmt = egui::TextFormat {
                    font_id: FontId::new(12.0_f32, theme::font_italic()),
                    color: p.muted,
                    ..Default::default()
                };
                append_highlighted(&mut job, author, &by_fmt, needle_lower, p, dark);
            }
            let resp = ui.add(egui::Label::new(job).wrap().selectable(true));
            ui.add_space(2.0_f32);
            resp
        }
        DocBlock::Heading { level, text } => {
            if idx > 0 {
                ui.add_space(if prev_was_eyebrow {
                    2.0_f32
                } else {
                    match *level {
                        1 => 12.0_f32,
                        2 => 10.0_f32,
                        _ => 7.0_f32,
                    }
                });
            }
            let (font_id, color) = match *level {
                1 => (
                    if is_serif_safe(text) {
                        FontId::new(
                            if slide_mode { 30.0_f32 } else { 28.0_f32 },
                            theme::font_display(),
                        )
                    } else {
                        FontId::new(
                            if slide_mode { 25.0_f32 } else { 24.5_f32 },
                            theme::font_semibold(),
                        )
                    },
                    p.text,
                ),
                2 => (
                    FontId::new(
                        if slide_mode { 22.0_f32 } else { 21.0_f32 },
                        theme::font_semibold(),
                    ),
                    p.text,
                ),
                3 => (FontId::new(17.5_f32, theme::font_semibold()), p.text),
                _ => (FontId::new(15.5_f32, theme::font_semibold()), p.muted),
            };
            let fmt = egui::TextFormat {
                font_id,
                color,
                ..Default::default()
            };
            let mut job = egui::text::LayoutJob::default();
            append_highlighted(&mut job, text, &fmt, needle_lower, p, dark);
            let resp = ui.add(egui::Label::new(job).wrap().selectable(true));
            if *jump_to == Some(orig_idx) {
                resp.scroll_to_me(Some(Align::TOP));
                *jump_to = None;
            }
            if *level == 1 {
                let suppress_underline =
                    last_underlined_h1_idx.is_some_and(|prev| idx.saturating_sub(prev) <= 2);
                if !suppress_underline {
                    paint_heading_underline(ui, p);
                    *last_underlined_h1_idx = Some(idx);
                }
            }
            ui.add_space(if *level == 1 { 8.0_f32 } else { 4.0_f32 });
            resp
        }
        DocBlock::Paragraph {
            text,
            runs,
            list_depth,
        } => {
            let mut job = egui::text::LayoutJob::default();
            if runs.is_empty() {
                let fmt = egui::TextFormat {
                    font_id: FontId::proportional(body_size),
                    line_height: Some(body_size * 1.44_f32),
                    color: p.text,
                    ..Default::default()
                };
                append_highlighted(&mut job, text, &fmt, needle_lower, p, dark);
            } else {
                let code_bg = if dark { p.plinth } else { p.header };
                let code_size = (body_size - 2.5_f32).max(11.5_f32);
                for run in runs {
                    let (font_id, synthetic_italics, bg, color) = if run.code {
                        let code_font = if run.bold {
                            FontId::new(code_size, theme::font_mono_bold())
                        } else {
                            FontId::monospace(code_size)
                        };
                        (code_font, run.italic, code_bg, p.ink_on(p.accent, code_bg))
                    } else if run.bold {
                        (
                            FontId::new(body_size, theme::font_semibold()),
                            run.italic,
                            Color32::TRANSPARENT,
                            p.text,
                        )
                    } else if run.italic {
                        (
                            FontId::new(body_size, theme::font_italic()),
                            false,
                            Color32::TRANSPARENT,
                            p.text,
                        )
                    } else {
                        (
                            FontId::proportional(body_size),
                            false,
                            Color32::TRANSPARENT,
                            p.text,
                        )
                    };
                    let fmt = egui::TextFormat {
                        font_id,
                        line_height: if run.code {
                            None
                        } else {
                            Some(body_size * 1.44_f32)
                        },
                        valign: if run.code {
                            Align::Center
                        } else {
                            Align::BOTTOM
                        },
                        color,
                        italics: synthetic_italics,
                        background: bg,
                        expand_bg: if run.code { 2.0_f32 } else { 0.0_f32 },
                        ..Default::default()
                    };
                    append_highlighted(&mut job, &run.text, &fmt, needle_lower, p, dark);
                }
            }
            if let Some(depth) = list_depth {
                let indent = ((*depth).min(6) as f32) * 18.0_f32 + 6.0_f32;
                let glyph = match depth % 3 {
                    0 => "•",
                    1 => "◦",
                    _ => "▪",
                };
                let row = ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    ui.add_space(indent);
                    ui.label(
                        RichText::new(glyph)
                            .size(body_size)
                            .color(p.accent.gamma_multiply(0.90_f32)),
                    );
                    ui.add(egui::Label::new(job).wrap().selectable(true));
                });
                ui.add_space(4.0_f32);
                row.response
            } else {
                let resp = ui.add(egui::Label::new(job).wrap().selectable(true));
                ui.add_space(7.0_f32);
                resp
            }
        }
        DocBlock::Code { text } => {
            let code_size = (body_size - 1.5_f32).max(11.5_f32);
            let resp = egui::Frame::new()
                .fill(p.field)
                .stroke(Stroke::new(1.0_f32, p.hairline))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(12, 9))
                .show(ui, |ui| {
                    let code_w = ui.available_width().max(120.0_f32);
                    ui.vertical(|ui| {
                        ui.set_width(code_w);
                        let fmt = egui::TextFormat {
                            font_id: FontId::monospace(code_size),
                            line_height: Some(code_size * 1.42_f32),
                            color: p.ink_on(p.text, p.field),
                            ..Default::default()
                        };
                        let mut job = egui::text::LayoutJob::default();
                        job.wrap.max_width = f32::INFINITY;
                        append_highlighted(&mut job, text, &fmt, needle_lower, p, dark);
                        egui::ScrollArea::horizontal()
                            .id_salt(("office-doc-code", salt, orig_idx))
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(job)
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(true),
                                );
                            });
                    });
                })
                .response;
            ui.add_space(8.0_f32);
            resp
        }
        DocBlock::Table { rows, has_header } => {
            let anchor = ui.scope(|ui| {
                render_office_table(
                    ui,
                    rows,
                    *has_header,
                    salt,
                    orig_idx,
                    table_widths_cache,
                    needle_lower,
                    p,
                    dark,
                );
            });
            ui.add_space(9.0_f32);
            anchor.response
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_office_table(
    ui: &mut Ui,
    rows: &[Vec<String>],
    has_header: bool,
    page_key: usize,
    table_idx: usize,
    width_cache: &mut HashMap<(usize, usize, u32), Vec<f32>>,
    needle_lower: &str,
    p: theme::Palette,
    dark: bool,
) {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    if columns == 0 {
        return;
    }
    let avail = ui.available_width().max(160.0_f32);
    // Account for exact Frame chrome (1px stroke + 1px inner_margin on each side = 4px)
    // so fitting tables never overflow by 2px and trigger a phantom bottom scroll track.
    let plate_inner_w = (avail - 4.0_f32).max(156.0_f32);
    let width_bucket = plate_inner_w.floor().max(1.0_f32) as u32;
    let cache_key = (page_key, table_idx, width_bucket);
    let col_widths: &[f32] = if !width_cache.contains_key(&cache_key) {
        if width_cache.len() >= 256 {
            width_cache.clear();
        }
        let mut weights = vec![10.0_f32; columns];
        for row in rows.iter().take(60) {
            for (c, cell) in row.iter().enumerate() {
                let chars = cell.chars().count().clamp(4, 40) as f32;
                weights[c] = weights[c].max(chars);
            }
        }
        let w_sum: f32 = weights.iter().sum::<f32>().max(1.0_f32);
        let target = plate_inner_w.max((columns as f32) * 84.0_f32);
        let mut computed: Vec<f32> = weights
            .iter()
            .map(|w| ((w / w_sum) * target).clamp(72.0_f32, 290.0_f32))
            .collect();
        let sum_w: f32 = computed.iter().sum();
        if sum_w < plate_inner_w && sum_w > 0.0_f32 {
            let scale = plate_inner_w / sum_w;
            for w in &mut computed {
                *w *= scale;
            }
        }
        width_cache.insert(cache_key, computed);
        width_cache[&cache_key].as_slice()
    } else {
        width_cache[&cache_key].as_slice()
    };

    let total_w: f32 = col_widths.iter().sum();
    let needs_h_scroll = total_w > plate_inner_w + 0.5_f32;
    let zebra = if dark {
        p.panel.lerp_to_gamma(p.field, 0.50_f32)
    } else {
        p.panel.lerp_to_gamma(p.header, 0.36_f32)
    };
    let row_count = rows.len();
    let min_row_h = theme::SMALL_TEXT + 12.0_f32;
    let table_id = page_key.wrapping_mul(997) ^ table_idx;

    let plate = egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(6)
        .inner_margin(1)
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width(plate_inner_w);
                ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                let draw_rows = |ui: &mut Ui| {
                    ui.vertical(|ui| {
                        ui.set_width(total_w);
                        ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                        for (r_idx, row) in rows.iter().enumerate() {
                            let is_hdr = has_header && r_idx == 0;
                            let bg_slot = ui.painter().add(egui::Shape::Noop);
                            let row_resp = ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                                for (c_idx, &col_w) in col_widths.iter().enumerate() {
                                    let text = row.get(c_idx).map(String::as_str).unwrap_or("");
                                    let inner_w = (col_w - 16.0_f32).max(24.0_f32);
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(col_w, min_row_h),
                                        egui::Layout::top_down(Align::Min),
                                        |ui| {
                                            ui.set_width(col_w);
                                            ui.set_min_height(min_row_h);
                                            egui::Frame::NONE
                                                .inner_margin(egui::Margin::symmetric(8, 6))
                                                .show(ui, |ui| {
                                                    ui.vertical(|ui| {
                                                        ui.set_width(inner_w);
                                                        let fmt = egui::TextFormat {
                                                            font_id: if is_hdr {
                                                                FontId::new(
                                                                    theme::SMALL_TEXT,
                                                                    theme::font_semibold(),
                                                                )
                                                            } else {
                                                                FontId::proportional(
                                                                    theme::SMALL_TEXT,
                                                                )
                                                            },
                                                            color: p.text,
                                                            ..Default::default()
                                                        };
                                                        let mut job =
                                                            egui::text::LayoutJob::default();
                                                        job.wrap.max_width = inner_w;
                                                        append_highlighted(
                                                            &mut job,
                                                            text,
                                                            &fmt,
                                                            needle_lower,
                                                            p,
                                                            dark,
                                                        );
                                                        ui.add(
                                                            egui::Label::new(job)
                                                                .wrap()
                                                                .selectable(true),
                                                        );
                                                    });
                                                });
                                        },
                                    );
                                }
                            });
                            let row_h = row_resp.response.rect.height().max(min_row_h);
                            let row_rect = Rect::from_min_max(
                                row_resp.response.rect.min,
                                egui::pos2(
                                    row_resp.response.rect.left() + total_w,
                                    row_resp.response.rect.top() + row_h,
                                ),
                            );
                            let fill = if is_hdr {
                                Some(p.header)
                            } else if r_idx % 2 == 1 {
                                Some(zebra)
                            } else {
                                None
                            };
                            let is_first = r_idx == 0;
                            let is_last = r_idx + 1 == row_count;
                            let row_radius = CornerRadius {
                                nw: if is_first { 5 } else { 0 },
                                ne: if is_first { 5 } else { 0 },
                                sw: if is_last { 5 } else { 0 },
                                se: if is_last { 5 } else { 0 },
                            };
                            if let Some(bg) = fill {
                                ui.painter().set(
                                    bg_slot,
                                    egui::epaint::RectShape::filled(row_rect, row_radius, bg),
                                );
                            }
                            let mut vx = row_rect.left();
                            for &w in col_widths.iter().take(columns.saturating_sub(1)) {
                                vx += w;
                                ui.painter().line_segment(
                                    [
                                        egui::pos2(vx, row_rect.top()),
                                        egui::pos2(vx, row_rect.bottom()),
                                    ],
                                    Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.85_f32)),
                                );
                            }
                            if r_idx + 1 < row_count {
                                let stroke = if is_hdr {
                                    Stroke::new(1.0_f32, p.border)
                                } else {
                                    Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.85_f32))
                                };
                                ui.painter().line_segment(
                                    [
                                        egui::pos2(row_rect.left(), row_rect.bottom()),
                                        egui::pos2(row_rect.right(), row_rect.bottom()),
                                    ],
                                    stroke,
                                );
                            }
                        }
                    });
                };
                if needs_h_scroll {
                    egui::ScrollArea::horizontal()
                        .id_salt(("office-doc-table", table_id, columns, row_count))
                        .auto_shrink([false, true])
                        .show(ui, draw_rows);
                } else {
                    draw_rows(ui);
                }
            });
        });
    design::specimen_card_chrome(ui.painter(), plate.response.rect, 6.0_f32, None, p, dark);
}

// ---------------------------------------------------------------------------
// Shared UI Chrome Helpers
// ---------------------------------------------------------------------------

fn card_shadow(dark: bool) -> egui::Shadow {
    if dark || design::is_software_gl() {
        egui::Shadow::NONE
    } else {
        egui::Shadow {
            offset: [0, 2],
            blur: 10,
            spread: 0,
            color: Color32::from_black_alpha(12),
        }
    }
}

/// Sleek 28px frameless hairline strip (`2px` top + `24px` height-bounded `Sides` + `1px` bottom + `1px` hairline).
/// Respects `ViewerShell`'s top-right Find overlay safe zone so right-aligned controls never collide with Find.
fn slim_hairline_strip(
    ui: &mut Ui,
    add_left: impl FnOnce(&mut Ui),
    add_right: impl FnOnce(&mut Ui),
) {
    let safe = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx());
    let avail_w = ui.available_width().max(1.0_f32);
    let strip_id = ui.id().with("office-slim-strip-widths");
    let (prev_left_w, prev_right_w) = ui
        .ctx()
        .data(|d| d.get_temp::<(f32, f32)>(strip_id))
        .unwrap_or((180.0_f32, 160.0_f32));

    let (top_pad, right_reserve, split_right_row) = if safe.top_right_inset > 0.0_f32 {
        let free_w = avail_w - FIND_HUD_RIGHT_RESERVE;
        let needed_single = if prev_right_w > 1.0_f32 {
            prev_left_w + prev_right_w + 16.0_f32
        } else {
            prev_left_w + 8.0_f32
        };
        if free_w >= needed_single && free_w >= 120.0_f32 {
            (0.0_f32, FIND_HUD_RIGHT_RESERVE, false)
        } else if prev_right_w > 1.0_f32 && free_w >= prev_left_w + 8.0_f32 {
            // Left controls fit clear of the Find HUD; place right controls on a clean row below it.
            (0.0_f32, 0.0_f32, true)
        } else {
            // Drop the full strip cleanly below ViewerShell's floating Find overlay.
            (safe.top_right_inset, 0.0_f32, false)
        }
    } else {
        (0.0_f32, 0.0_f32, false)
    };

    let mut measured_left_w = 0.0_f32;
    let mut measured_right_w = 0.0_f32;

    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0_f32;
        if top_pad > 0.0_f32 {
            ui.add_space(top_pad);
        }
        ui.add_space(2.0_f32);
        if split_right_row {
            ui.scope(|ui| {
                ui.spacing_mut().interact_size.y = 22.0_f32;
                ui.spacing_mut().item_spacing.x = 4.0_f32;
                let left_row = ui.horizontal(|ui| {
                    ui.set_min_height(24.0_f32);
                    let r = ui.scope(add_left);
                    measured_left_w = r.response.rect.width();
                });
                let used_y = left_row.response.rect.height() + 2.0_f32;
                let gap = (safe.top_right_inset - used_y).max(2.0_f32);
                ui.add_space(gap);
                ui.horizontal(|ui| {
                    ui.set_width(avail_w);
                    ui.set_min_height(24.0_f32);
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        let r = ui.scope(add_right);
                        measured_right_w = r.response.rect.width();
                    });
                });
            });
        } else {
            ui.scope(|ui| {
                ui.spacing_mut().interact_size.y = 22.0_f32;
                ui.spacing_mut().item_spacing.x = 4.0_f32;
                egui::Sides::new()
                    .shrink_left()
                    .height(24.0_f32)
                    .spacing(8.0_f32)
                    .show(
                        ui,
                        |ui| {
                            let r = ui.scope(add_left);
                            measured_left_w = r.response.rect.width();
                        },
                        |ui| {
                            if right_reserve > 0.0_f32 {
                                ui.add_space(right_reserve);
                            }
                            let r = ui.scope(add_right);
                            measured_right_w = r.response.rect.width();
                        },
                    );
            });
        }
        ui.add_space(1.0_f32);
        design::divider_h(ui);
    });

    let conv_id = strip_id.with("layout-conv-streak");
    let changed = measured_left_w.is_finite()
        && measured_right_w.is_finite()
        && ((measured_left_w - prev_left_w).abs() > 2.0_f32
            || (measured_right_w - prev_right_w).abs() > 2.0_f32);
    if safe.top_right_inset > 0.0_f32 {
        if changed {
            // Bound layout-convergence repaints to at most 2 consecutive frames per
            // width/inset epoch so `Sides::shrink_left` vs `split_right_row` can never
            // oscillate into an infinite repaint loop while the Find HUD is open.
            let epoch = (
                (avail_w / 16.0_f32).round() as i32,
                safe.top_right_inset.round() as i32,
            );
            let frame = ui.ctx().cumulative_frame_nr();
            let (prev_epoch, prev_frame, prev_streak) = ui
                .ctx()
                .data(|d| d.get_temp::<((i32, i32), u64, u8)>(conv_id))
                .unwrap_or(((i32::MIN, i32::MIN), 0, 0));
            let streak = if prev_epoch != epoch {
                1
            } else if prev_streak > 2 {
                prev_streak
            } else if prev_streak > 0 && frame <= prev_frame.saturating_add(1) {
                prev_streak.saturating_add(1)
            } else {
                1
            };
            if streak <= 2 {
                ui.ctx().data_mut(|d| {
                    d.insert_temp(strip_id, (measured_left_w, measured_right_w));
                    d.insert_temp(conv_id, (epoch, frame, streak));
                });
                ui.ctx().request_repaint();
            } else {
                ui.ctx()
                    .data_mut(|d| d.insert_temp(conv_id, (epoch, frame, streak.min(3))));
            }
        }
    } else {
        let has_conv = ui
            .ctx()
            .data(|d| d.get_temp::<((i32, i32), u64, u8)>(conv_id).is_some());
        if changed || has_conv {
            ui.ctx().data_mut(|d| {
                if changed {
                    d.insert_temp(strip_id, (measured_left_w, measured_right_w));
                }
                if has_conv {
                    d.remove_temp::<((i32, i32), u64, u8)>(conv_id);
                }
            });
        }
    }
}

fn page_matches_query(pg: &Page, needle_lower: &str) -> bool {
    let body_hit = match &pg.body {
        PageBody::Document(blocks) => blocks.iter().any(|b| b.count_matches(needle_lower) > 0),
        _ => false,
    };
    body_hit
        || pg
            .notes
            .as_deref()
            .is_some_and(|notes| count_ci(notes, needle_lower) > 0)
}

fn render_office_outline_entries(
    ui: &mut Ui,
    blocks: &[DocBlock],
    headings: &[(usize, u8)],
    p: theme::Palette,
) -> Option<usize> {
    let mut clicked = None;
    let row_h = 22.0_f32;
    ui.spacing_mut().item_spacing.y = 2.0_f32;
    for &(block_idx, level) in headings {
        let Some(DocBlock::Heading { text, .. }) = blocks.get(block_idx) else {
            continue;
        };
        let indent = match level {
            1 => 0.0_f32,
            2 => 10.0_f32,
            _ => 20.0_f32,
        };
        let avail_w = ui.available_width();
        let row_w = if avail_w.is_finite() {
            avail_w.max(24.0_f32)
        } else {
            194.0_f32
        };
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(row_w, row_h), egui::Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, text.clone())
        });
        let hovered = resp.hovered() || resp.has_focus();
        if ui.is_rect_visible(rect) {
            if hovered {
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(4), p.hover);
            }
            if resp.has_focus() {
                ui.painter().rect_stroke(
                    rect,
                    CornerRadius::same(4),
                    Stroke::new(1.0_f32, p.accent),
                    egui::StrokeKind::Inside,
                );
            }
            let text_col = if hovered {
                p.ink_on(p.text, p.hover)
            } else if level <= 2 {
                p.text
            } else {
                p.muted
            };
            let rt = match level {
                1 => design::semibold(text, 13.0_f32).color(text_col),
                2 => design::medium(text, 12.5_f32).color(text_col),
                _ => RichText::new(text).size(12.0_f32).color(text_col),
            };
            let pad_l = 4.0_f32 + indent;
            let pad_r = 4.0_f32;
            let text_max_w = (rect.width() - pad_l - pad_r).max(16.0_f32);
            let galley = egui::WidgetText::from(rt).into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                text_max_w,
                egui::FontSelection::Default,
            );
            let text_pos = egui::pos2(
                rect.left() + pad_l,
                rect.center().y - galley.size().y * 0.5_f32,
            );
            ui.painter().galley(text_pos, galley, text_col);
        }
        if resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(text)
            .clicked()
        {
            clicked = Some(block_idx);
        }
    }
    clicked
}

#[allow(clippy::too_many_arguments)]
fn render_floating_doc_outline_pill(
    ui: &mut Ui,
    plate_rect: Rect,
    heading_count: usize,
    show_toc: bool,
    active_page: usize,
    p: theme::Palette,
    dark: bool,
) -> (bool, Option<Rect>) {
    let vis = plate_rect.intersect(ui.clip_rect());
    let top_inset = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx()).top_right_inset;
    if !vis.is_positive()
        || vis.width() < 200.0_f32
        || vis.height() < 40.0_f32 + top_inset
    {
        return (false, None);
    }
    let parent_layer = ui.layer_id();
    if !ui.ctx().memory(|m| m.is_above_modal_layer(parent_layer)) {
        return (false, None);
    }

    let pill_h = 24.0_f32;
    let top = vis.top() + 8.0_f32 + top_inset;
    let pill_anchor = egui::pos2((vis.right() - 16.0_f32).max(vis.left() + 80.0_f32), top);

    let base_bg = if show_toc {
        p.panel
            .lerp_to_gamma(p.accent, if dark { 0.24_f32 } else { 0.14_f32 })
    } else {
        p.panel
    };
    let fill = Color32::from_rgba_unmultiplied(
        base_bg.r(),
        base_bg.g(),
        base_bg.b(),
        if dark { 228 } else { 238 },
    );
    let stroke = if show_toc {
        Stroke::new(0.9_f32, p.accent.gamma_multiply(0.55_f32))
    } else {
        Stroke::new(0.85_f32, p.border)
    };
    let ink = if show_toc {
        p.ink_on(p.accent, fill)
    } else {
        p.ink_on(p.text, fill)
    };

    let draw_pill = |ui: &mut Ui, sense: egui::Sense| {
        ui.spacing_mut().interact_size.y = pill_h;
        ui.spacing_mut().button_padding = egui::vec2(9.0_f32, 2.0_f32);
        let pill_text = format!("Outline ({heading_count})");
        let label = if show_toc {
            design::semibold(pill_text, 11.5_f32).color(ink)
        } else {
            design::medium(pill_text, 11.5_f32).color(ink)
        };
        ui.add(
            egui::Button::new(label)
                .fill(fill)
                .stroke(stroke)
                .corner_radius(CornerRadius::same(12))
                .min_size(egui::vec2(0.0_f32, pill_h))
                .wrap_mode(egui::TextWrapMode::Extend)
                .sense(sense),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(if show_toc {
            "Hide document heading outline"
        } else {
            "Show document heading outline"
        })
    };

    let parent_is_sublayer = ui
        .ctx()
        .memory(|m| m.areas().parent_layer(parent_layer).is_some());
    if parent_is_sublayer {
        let pill_rect = Rect::from_min_max(
            egui::pos2(vis.left() + 8.0_f32, top),
            egui::pos2(pill_anchor.x, (top + pill_h).min(vis.bottom())),
        );
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(("office-doc-outline-pill-inline", active_page))
                .max_rect(pill_rect)
                .layout(egui::Layout::right_to_left(Align::Center)),
        );
        let resp = draw_pill(&mut child, egui::Sense::click_and_drag());
        (resp.clicked(), Some(resp.rect))
    } else {
        let pill_id = ui.id().with(("office-doc-outline-pill", active_page));
        let area_resp = egui::Area::new(pill_id)
            .order(parent_layer.order)
            .pivot(egui::Align2::RIGHT_TOP)
            .fixed_pos(pill_anchor)
            .default_size(egui::vec2(104.0_f32, pill_h))
            .movable(false)
            .interactable(true)
            .fade_in(false)
            .constrain_to(vis)
            .show(ui.ctx(), |ui| draw_pill(ui, egui::Sense::click()));
        ui.ctx()
            .set_sublayer(parent_layer, area_resp.response.layer_id);
        (area_resp.inner.clicked(), Some(area_resp.response.rect))
    }
}

#[allow(clippy::too_many_arguments)]
fn render_office_outline_overlay_card(
    ui: &mut Ui,
    plate_rect: Rect,
    pill_rect: Option<Rect>,
    blocks: &[DocBlock],
    view: &mut View,
    active_page: usize,
    p: theme::Palette,
    dark: bool,
) {
    let vis = plate_rect.intersect(ui.clip_rect());
    let top_inset = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx()).top_right_inset;
    if !vis.is_positive()
        || vis.width() < 200.0_f32
        || vis.height() < 80.0_f32 + top_inset
    {
        return;
    }
    let parent_layer = ui.layer_id();
    if !ui.ctx().memory(|m| m.is_above_modal_layer(parent_layer)) {
        return;
    }

    let card_w = 248.0_f32.min((vis.width() - 24.0_f32).max(140.0_f32));
    let card_top = pill_rect
        .map(|r| r.bottom() + 4.0_f32)
        .unwrap_or(vis.top() + 8.0_f32 + top_inset);
    let card_scroll_h = (vis.bottom() - card_top - 48.0_f32).clamp(40.0_f32, 320.0_f32);
    let card_pos = egui::pos2(
        (vis.right() - 16.0_f32 - card_w).max(vis.left() + 8.0_f32),
        card_top,
    );
    let card_bg = Color32::from_rgba_unmultiplied(
        p.panel.r(),
        p.panel.g(),
        p.panel.b(),
        if dark { 246 } else { 250 },
    );

    let mut close_overlay = false;
    let mut clicked_heading: Option<usize> = None;
    let card_id = ui.id().with(("office-doc-outline-overlay", active_page));
    let area_resp = egui::Area::new(card_id)
        .order(parent_layer.order)
        .fixed_pos(card_pos)
        .movable(false)
        .interactable(true)
        .fade_in(false)
        .constrain_to(vis)
        .show(ui.ctx(), |ui| {
            let card = egui::Frame::new()
                .fill(card_bg)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .shadow(p.elevated_shadow())
                .show(ui, |ui| {
                    ui.set_width((card_w - 22.0_f32).max(120.0_f32));
                    egui::Sides::new().height(20.0_f32).show(
                        ui,
                        |ui| {
                            ui.label(design::caption("Outline", p.muted));
                        },
                        |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        design::semibold("×", 12.5_f32).color(p.muted),
                                    )
                                    .frame(false)
                                    .min_size(egui::vec2(18.0_f32, 18.0_f32)),
                                )
                                .on_hover_text("Close outline")
                                .clicked()
                            {
                                close_overlay = true;
                            }
                        },
                    );
                    ui.add_space(4.0_f32);
                    egui::ScrollArea::vertical()
                        .id_salt(("office-doc-outline-overlay-scroll", active_page))
                        .max_height(card_scroll_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            clicked_heading = render_office_outline_entries(
                                ui,
                                blocks,
                                &view.cached_headings,
                                p,
                            );
                        });
                });
            design::specimen_card_chrome(
                ui.painter(),
                card.response.rect,
                8.0_f32,
                None,
                p,
                dark,
            );
            card.response.rect
        });
    if ui
        .ctx()
        .memory(|m| m.areas().parent_layer(parent_layer).is_none())
    {
        ui.ctx()
            .set_sublayer(parent_layer, area_resp.response.layer_id);
    }

    let card_rect = area_resp.inner;
    if let Some(block_idx) = clicked_heading {
        view.jump_to_heading = Some(block_idx);
    }
    let has_higher_overlay = ui.ctx().memory(|m| {
        m.areas()
            .visible_layer_ids()
            .iter()
            .any(|l| l.order > parent_layer.order && l.order <= egui::Order::Foreground)
    });
    let pressed_escape = !has_higher_overlay
        && ui
            .ctx()
            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let clicked_outside = ui.input(|i| {
        if !i.pointer.primary_pressed() {
            return false;
        }
        let Some(pos) = i.pointer.interact_pos() else {
            return false;
        };
        !card_rect.contains(pos) && !pill_rect.is_some_and(|r| r.contains(pos))
    });

    if close_overlay || clicked_heading.is_some() || pressed_escape || clicked_outside {
        view.show_outline = Some(false);
        ui.ctx().request_repaint();
    }
}

fn render_status_plate(
    ui: &mut Ui,
    badge: &str,
    color: Color32,
    headline: &str,
    detail: &str,
) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let plate = egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(20, 16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().clamp(1.0_f32, DOC_PLATE_MAX_W));
            ui.horizontal_wrapped(|ui| {
                tinted_pill(ui, badge, color, p);
                ui.label(design::semibold(headline, 15.5_f32).color(p.text));
            });
            ui.add_space(4.0_f32);
            ui.add(
                egui::Label::new(
                    RichText::new(detail)
                        .size(theme::SMALL_TEXT)
                        .color(p.muted),
                )
                .wrap(),
            );
        });
    design::specimen_card_chrome(
        ui.painter(),
        plate.response.rect,
        8.0_f32,
        Some(color),
        p,
        dark,
    );
}

fn paint_heading_underline(ui: &mut Ui, p: theme::Palette) {
    let avail = ui.available_width().max(16.0_f32);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(avail, 4.0_f32), egui::Sense::hover());
    let y = rect.center().y;
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
        Stroke::new(1.0_f32, p.hairline),
    );
    let cap_end = (rect.left() + 44.0_f32).min(rect.right());
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(cap_end, y)],
        Stroke::new(1.75_f32, p.accent.gamma_multiply(0.75_f32)),
    );
}

fn find_highlight_ranges(text: &str, needle_lower: &str) -> Vec<(usize, usize)> {
    if needle_lower.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    if text.is_ascii() && needle_lower.is_ascii() {
        let lower = text.to_ascii_lowercase();
        let mut search = 0_usize;
        while let Some(rel) = lower[search..].find(needle_lower) {
            let start = search + rel;
            let end = start + needle_lower.len();
            ranges.push((start, end));
            search = end;
            if search >= lower.len() {
                break;
            }
        }
        return ranges;
    }
    // Unicode-safe offset mapping: map every byte in the lowercased string back
    // to the exact UTF-8 char-boundary span `(orig_start, orig_end)` in `text`.
    let mut lower = String::with_capacity(text.len());
    let mut orig_start: Vec<usize> = Vec::with_capacity(text.len());
    let mut orig_end: Vec<usize> = Vec::with_capacity(text.len());
    for (byte_idx, ch) in text.char_indices() {
        let ch_end = byte_idx + ch.len_utf8();
        for lc in ch.to_lowercase() {
            let prev_len = lower.len();
            lower.push(lc);
            let added = lower.len() - prev_len;
            for _ in 0..added {
                orig_start.push(byte_idx);
                orig_end.push(ch_end);
            }
        }
    }
    let mut search = 0_usize;
    let mut last_orig_end = 0_usize;
    while search < lower.len() {
        let Some(rel) = lower[search..].find(needle_lower) else {
            break;
        };
        let m_start = search + rel;
        let m_end = m_start + needle_lower.len();
        if m_end > m_start && m_end <= orig_end.len() {
            let s = orig_start[m_start];
            let e = orig_end[m_end - 1];
            if s >= last_orig_end && e <= text.len() && text.is_char_boundary(s) && text.is_char_boundary(e) {
                ranges.push((s, e));
                last_orig_end = e;
            }
        }
        search = m_end;
    }
    ranges
}

fn append_highlighted(
    job: &mut egui::text::LayoutJob,
    text: &str,
    base_fmt: &egui::TextFormat,
    needle_lower: &str,
    p: theme::Palette,
    dark: bool,
) {
    let ranges = find_highlight_ranges(text, needle_lower);
    if ranges.is_empty() {
        job.append(text, 0.0_f32, base_fmt.clone());
        return;
    }
    let hl_bg = p.amber.gamma_multiply(if dark { 0.36_f32 } else { 0.30_f32 });
    let mut hl_fmt = base_fmt.clone();
    hl_fmt.background = hl_bg;
    hl_fmt.color = p.ink_on(p.text, hl_bg);
    hl_fmt.expand_bg = 1.5_f32;

    let mut cursor = 0_usize;
    for (start, end) in ranges {
        if start > cursor {
            job.append(&text[cursor..start], 0.0_f32, base_fmt.clone());
        }
        job.append(&text[start..end], 0.0_f32, hl_fmt.clone());
        cursor = end;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0_f32, base_fmt.clone());
    }
}

// ---------------------------------------------------------------------------
// XML Extraction: DOCX, PPTX, ODT, ODP
// ---------------------------------------------------------------------------

const MAX_OFFICE_XML_MEMBER_BYTES: u64 = 32 * 1024 * 1024;
const MAX_OFFICE_ARCHIVE_XML_BYTES: u64 = 64 * 1024 * 1024;

fn parse_office_xml(xml: &str) -> Result<roxmltree::Document<'_>, String> {
    roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: 500_000,
        },
    )
    .map_err(|e| e.to_string())
}

fn xml_member(
    zip: &mut zip::ZipArchive<Cursor<&[u8]>>,
    name: &str,
    remaining_budget: &mut u64,
) -> Result<String, String> {
    let mut entry = zip.by_name(name).map_err(|e| e.to_string())?;
    let cap = MAX_OFFICE_XML_MEMBER_BYTES.min(*remaining_budget);
    let mut raw = Vec::new();
    entry
        .by_ref()
        .take(cap.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    let read_len = raw.len() as u64;
    if read_len > MAX_OFFICE_XML_MEMBER_BYTES {
        return Err("This XML part is too large for the reading view.".into());
    }
    if read_len > *remaining_budget {
        return Err("Archive XML content exceeds the 64 MiB reading-view budget.".into());
    }
    *remaining_budget = remaining_budget.saturating_sub(read_len);
    String::from_utf8(raw).map_err(|e| format!("Invalid UTF-8 in XML part: {e}"))
}

fn blocks_plain_text(blocks: &[DocBlock]) -> String {
    let mut out = String::new();
    for b in blocks {
        b.plain_text(&mut out);
    }
    out
}

fn first_slide_title(blocks: &[DocBlock]) -> Option<String> {
    for b in blocks {
        if let DocBlock::Heading { text, .. } = b {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    for b in blocks {
        if let DocBlock::Paragraph { text, .. } = b {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn push_styled_run(runs: &mut Vec<DocRun>, piece: &str, bold: bool, italic: bool, code: bool) {
    if piece.is_empty() {
        return;
    }
    if let Some(last) = runs.last_mut() {
        if last.bold == bold && last.italic == italic && last.code == code {
            last.text.push_str(piece);
            return;
        }
    }
    runs.push(DocRun {
        text: piece.to_owned(),
        bold,
        italic,
        code,
    });
}

fn push_doc_run(runs: &mut Vec<DocRun>, piece: &str, bold: bool, italic: bool) {
    push_styled_run(runs, piece, bold, italic, false);
}

fn finalize_doc_runs(raw: Vec<DocRun>) -> (String, Vec<DocRun>) {
    let mut cleaned: Vec<DocRun> = Vec::with_capacity(raw.len());
    for mut run in raw {
        if cleaned.is_empty() {
            let trimmed = run.text.trim_start();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() != run.text.len() {
                run.text = trimmed.to_owned();
            }
        }
        cleaned.push(run);
    }
    while let Some(last) = cleaned.last_mut() {
        let trimmed = last.text.trim_end();
        if trimmed.is_empty() {
            cleaned.pop();
        } else {
            if trimmed.len() != last.text.len() {
                last.text = trimmed.to_owned();
            }
            break;
        }
    }
    let text: String = cleaned.iter().map(|r| r.text.as_str()).collect();
    if !cleaned.iter().any(|r| r.bold || r.italic || r.code) {
        cleaned.clear();
    }
    (text, cleaned)
}

fn ooxml_flag_enabled(rpr: roxmltree::Node<'_, '_>, tag: &str, attr: &str) -> bool {
    if let Some(val) = rpr.attribute(attr) {
        return matches!(val.to_ascii_lowercase().as_str(), "1" | "true");
    }
    rpr.children().any(|c| {
        c.is_element()
            && c.tag_name().name() == tag
            && !c.attributes().any(|a| {
                a.name() == "val"
                    && matches!(
                        a.value().to_ascii_lowercase().as_str(),
                        "0" | "false" | "none"
                    )
            })
    })
}

fn collect_ooxml_runs(
    node: roxmltree::Node<'_, '_>,
    bold: bool,
    italic: bool,
    out: &mut Vec<DocRun>,
) {
    for child in node.children() {
        if !child.is_element() {
            continue;
        }
        match child.tag_name().name() {
            "pPr" | "rPr" | "endParaRPr" => {}
            "r" | "fld" => {
                let (run_bold, run_italic) = if let Some(rpr) = child
                    .children()
                    .find(|n| n.is_element() && n.tag_name().name() == "rPr")
                {
                    (
                        bold || ooxml_flag_enabled(rpr, "b", "b"),
                        italic || ooxml_flag_enabled(rpr, "i", "i"),
                    )
                } else {
                    (bold, italic)
                };
                collect_ooxml_runs(child, run_bold, run_italic, out);
            }
            "t" => {
                for txt in child.children().filter(|n| n.is_text()) {
                    push_doc_run(out, txt.text().unwrap_or_default(), bold, italic);
                }
            }
            "tab" => push_doc_run(out, "\t", bold, italic),
            "br" | "cr" => push_doc_run(out, "\n", bold, italic),
            _ => collect_ooxml_runs(child, bold, italic, out),
        }
    }
}

fn ooxml_paragraph_runs(p: roxmltree::Node<'_, '_>) -> (String, Vec<DocRun>) {
    let mut runs = Vec::new();
    collect_ooxml_runs(p, false, false, &mut runs);
    finalize_doc_runs(runs)
}

fn ooxml_paragraph_text(p: roxmltree::Node<'_, '_>) -> String {
    let mut text = String::new();
    for node in p.descendants() {
        if node.is_text() {
            if node.parent_element().map(|n| n.tag_name().name()) == Some("t") {
                text.push_str(node.text().unwrap_or_default());
            }
        } else {
            match node.tag_name().name() {
                "tab" => text.push('\t'),
                "br" | "cr" => text.push('\n'),
                _ => {}
            }
        }
    }
    text
}

fn docx_heading_level(p: roxmltree::Node<'_, '_>) -> Option<u8> {
    let ppr = p.children().find(|n| n.tag_name().name() == "pPr")?;
    for child in ppr.children().filter(|n| n.is_element()) {
        if child.tag_name().name() == "pStyle" {
            if let Some(val) = child.attributes().find(|a| a.name() == "val").map(|a| a.value()) {
                let lower = val.to_ascii_lowercase();
                if lower == "title" || lower == "heading1" || lower == "heading 1" {
                    return Some(1);
                }
                if lower == "subtitle" || lower == "heading2" || lower == "heading 2" {
                    return Some(2);
                }
                if lower == "heading3" || lower == "heading 3" {
                    return Some(3);
                }
                if lower.starts_with("heading") {
                    let digits: String = lower.chars().filter(char::is_ascii_digit).collect();
                    let lvl = digits.parse::<u8>().unwrap_or(4).clamp(1, 4);
                    return Some(lvl);
                }
            }
        }
        if child.tag_name().name() == "outlineLvl" {
            if let Some(val) = child
                .attributes()
                .find(|a| a.name() == "val")
                .and_then(|a| a.value().parse::<u8>().ok())
            {
                if val <= 5 {
                    return Some((val + 1).clamp(1, 4));
                }
            }
        }
    }
    None
}

fn docx_list_depth(p: roxmltree::Node<'_, '_>) -> Option<usize> {
    let ppr = p.children().find(|n| n.tag_name().name() == "pPr")?;
    if let Some(num_pr) = ppr.children().find(|n| n.tag_name().name() == "numPr") {
        let ilvl = num_pr
            .children()
            .find(|n| n.tag_name().name() == "ilvl")
            .and_then(|n| n.attributes().find(|a| a.name() == "val"))
            .and_then(|a| a.value().parse::<usize>().ok())
            .unwrap_or(0);
        return Some(ilvl.min(6));
    }
    if let Some(style) = ppr
        .children()
        .find(|n| n.tag_name().name() == "pStyle")
        .and_then(|n| n.attributes().find(|a| a.name() == "val"))
        .map(|a| a.value().to_ascii_lowercase())
    {
        if style.contains("listbullet") || style.contains("listparagraph") || style.contains("listnumber") {
            return Some(0);
        }
    }
    None
}

fn docx_table(tbl: roxmltree::Node<'_, '_>) -> Option<DocBlock> {
    let mut rows = Vec::new();
    let mut explicit_header = false;
    for tr in tbl.children().filter(|n| n.tag_name().name() == "tr") {
        if rows.is_empty()
            && tr
                .children()
                .find(|n| n.tag_name().name() == "trPr")
                .is_some_and(|pr| pr.children().any(|n| n.tag_name().name() == "tblHeader"))
        {
            explicit_header = true;
        }
        let mut cells = Vec::new();
        for tc in tr.children().filter(|n| n.tag_name().name() == "tc") {
            let mut parts = Vec::new();
            for p in tc.children().filter(|n| n.tag_name().name() == "p") {
                let text = ooxml_paragraph_text(p);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                }
            }
            cells.push(parts.join("\n"));
        }
        if cells.iter().any(|c| !c.is_empty()) {
            rows.push(cells);
        }
    }
    if rows.is_empty() {
        return None;
    }
    let has_header = explicit_header || rows.len() > 1;
    Some(DocBlock::Table { rows, has_header })
}

fn collect_docx_container(container: roxmltree::Node<'_, '_>, out: &mut Vec<DocBlock>) {
    for child in container.children().filter(|n| n.is_element()) {
        match child.tag_name().name() {
            "p" => {
                let (text, runs) = ooxml_paragraph_runs(child);
                if text.is_empty() {
                    continue;
                }
                if let Some(level) = docx_heading_level(child) {
                    out.push(DocBlock::Heading { level, text });
                } else {
                    out.push(DocBlock::Paragraph {
                        text,
                        runs,
                        list_depth: docx_list_depth(child),
                    });
                }
            }
            "tbl" => {
                if let Some(tbl) = docx_table(child) {
                    out.push(tbl);
                }
            }
            "sdt" => {
                if let Some(content) = child.children().find(|n| n.tag_name().name() == "sdtContent") {
                    collect_docx_container(content, out);
                }
            }
            _ => {}
        }
    }
}

fn docx_blocks(root: roxmltree::Node<'_, '_>) -> Vec<DocBlock> {
    let mut out = Vec::new();
    if let Some(body) = root.descendants().find(|n| n.tag_name().name() == "body") {
        collect_docx_container(body, &mut out);
    } else {
        collect_docx_container(root, &mut out);
    }
    out
}

fn pptx_table(tbl: roxmltree::Node<'_, '_>) -> Option<DocBlock> {
    let mut rows = Vec::new();
    for tr in tbl.children().filter(|n| n.tag_name().name() == "tr") {
        let mut cells = Vec::new();
        for tc in tr.children().filter(|n| n.tag_name().name() == "tc") {
            let mut parts = Vec::new();
            for p in tc.descendants().filter(|n| n.tag_name().name() == "p") {
                let text = ooxml_paragraph_text(p);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                }
            }
            cells.push(parts.join("\n"));
        }
        if cells.iter().any(|c| !c.is_empty()) {
            rows.push(cells);
        }
    }
    if rows.is_empty() {
        return None;
    }
    let has_header = rows.len() > 1;
    Some(DocBlock::Table { rows, has_header })
}

fn collect_pptx_tree(container: roxmltree::Node<'_, '_>, out: &mut Vec<DocBlock>) {
    for child in container.children().filter(|n| n.is_element()) {
        match child.tag_name().name() {
            "sp" => {
                let ph_type = child
                    .descendants()
                    .find(|n| n.tag_name().name() == "ph")
                    .and_then(|n| n.attribute("type"))
                    .unwrap_or("");
                let is_title = matches!(ph_type, "title" | "ctrTitle");
                let is_subtitle = ph_type == "subTitle";
                let is_footer = matches!(ph_type, "ftr" | "dt" | "sldNum");
                if is_footer {
                    continue;
                }
                let Some(tx_body) = child.children().find(|n| n.tag_name().name() == "txBody")
                else {
                    continue;
                };
                for p in tx_body.children().filter(|n| n.tag_name().name() == "p") {
                    let (text, runs) = ooxml_paragraph_runs(p);
                    if text.is_empty() {
                        continue;
                    }
                    if is_title {
                        out.push(DocBlock::Heading { level: 1, text });
                    } else if is_subtitle {
                        out.push(DocBlock::Heading { level: 2, text });
                    } else {
                        let ppr = p.children().find(|n| n.tag_name().name() == "pPr");
                        let lvl = ppr
                            .and_then(|n| n.attribute("lvl"))
                            .and_then(|v| v.parse::<usize>().ok());
                        let has_bu_none = ppr
                            .is_some_and(|n| n.children().any(|c| c.tag_name().name() == "buNone"));
                        let has_explicit_bullet = ppr.is_some_and(|n| {
                            n.children().any(|c| {
                                matches!(c.tag_name().name(), "buChar" | "buAutoNum" | "buBlip")
                            })
                        });
                        // Check if body shape paragraph is visually styled as a large heading (>= 24pt)
                        let max_sz = p
                            .descendants()
                            .filter(|n| n.tag_name().name() == "rPr")
                            .filter_map(|n| n.attribute("sz").and_then(|s| s.parse::<u32>().ok()))
                            .max()
                            .unwrap_or(0);
                        if max_sz >= 2600 && text.len() <= 140 && lvl.is_none() {
                            out.push(DocBlock::Heading {
                                level: if out.is_empty() { 1 } else { 2 },
                                text,
                            });
                        } else {
                            let list_depth = if has_bu_none {
                                None
                            } else if let Some(l) = lvl {
                                Some(l.min(6))
                            } else if has_explicit_bullet || ph_type == "body" {
                                Some(0)
                            } else {
                                None
                            };
                            out.push(DocBlock::Paragraph {
                                text,
                                runs,
                                list_depth,
                            });
                        }
                    }
                }
            }
            "graphicFrame" => {
                for tbl in child.descendants().filter(|n| n.tag_name().name() == "tbl") {
                    if let Some(block) = pptx_table(tbl) {
                        out.push(block);
                    }
                }
            }
            "grpSp" => collect_pptx_tree(child, out),
            _ => {}
        }
    }
}

fn pptx_blocks(root: roxmltree::Node<'_, '_>) -> Vec<DocBlock> {
    let mut out = Vec::new();
    if let Some(sp_tree) = root.descendants().find(|n| n.tag_name().name() == "spTree") {
        collect_pptx_tree(sp_tree, &mut out);
    } else {
        collect_pptx_tree(root, &mut out);
    }
    out
}

fn resolve_zip_path(base_dir: &str, target: &str) -> String {
    let target_norm = target.trim().replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    let rel = if let Some(abs) = target_norm.strip_prefix('/') {
        abs
    } else {
        for seg in base_dir.split(['/', '\\']) {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                s => parts.push(s),
            }
        }
        target_norm.as_str()
    };
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn pptx_slide_notes(
    zip: &mut zip::ZipArchive<Cursor<&[u8]>>,
    slide_path: &str,
    remaining_budget: &mut u64,
) -> Option<String> {
    let (dir, file) = match slide_path.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => ("", slide_path),
    };
    let rels_path = if dir.is_empty() {
        format!("_rels/{file}.rels")
    } else {
        format!("{dir}/_rels/{file}.rels")
    };
    let rels_xml = xml_member(zip, &rels_path, remaining_budget).ok()?;
    let rels_doc = parse_office_xml(&rels_xml).ok()?;
    let target = rels_doc
        .descendants()
        .find(|n| {
            n.has_tag_name("Relationship")
                && n.attribute("Type")
                    .is_some_and(|t| t.to_ascii_lowercase().ends_with("/notesslide"))
        })
        .and_then(|n| n.attribute("Target"))?;
    let notes_path = resolve_zip_path(dir, target);
    let notes_xml = xml_member(zip, &notes_path, remaining_budget).ok()?;
    let notes_doc = parse_office_xml(&notes_xml).ok()?;

    let mut paragraphs = Vec::new();
    for sp in notes_doc
        .descendants()
        .filter(|n| n.tag_name().name() == "sp")
    {
        let ph_type = sp
            .descendants()
            .find(|n| n.tag_name().name() == "ph")
            .and_then(|n| n.attribute("type"))
            .unwrap_or("");
        if matches!(ph_type, "sldImg" | "sldNum" | "hdr" | "ftr" | "dt") {
            continue;
        }
        let Some(tx_body) = sp.children().find(|n| n.tag_name().name() == "txBody") else {
            continue;
        };
        for p in tx_body.children().filter(|n| n.tag_name().name() == "p") {
            let text = ooxml_paragraph_text(p);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                paragraphs.push(trimmed.to_owned());
            }
        }
    }
    if paragraphs.is_empty() {
        None
    } else {
        Some(paragraphs.join("\n\n"))
    }
}

fn odp_slide_notes(slide: roxmltree::Node<'_, '_>) -> Option<String> {
    let notes_node = slide
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "notes")?;
    let mut paragraphs = Vec::new();
    for frame in notes_node
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "frame")
    {
        let class = frame
            .attributes()
            .find(|a| a.name() == "class")
            .map(|a| a.value());
        if matches!(
            class,
            Some("page" | "page-thumbnail" | "header" | "footer" | "date-time" | "page-number")
        ) {
            continue;
        }
        for p in frame
            .descendants()
            .filter(|n| n.is_element() && matches!(n.tag_name().name(), "p" | "h"))
        {
            let text = odf_text_content(p);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                paragraphs.push(trimmed.to_owned());
            }
        }
    }
    if paragraphs.is_empty() {
        None
    } else {
        Some(paragraphs.join("\n\n"))
    }
}

fn odf_text_content(node: roxmltree::Node<'_, '_>) -> String {
    let mut text = String::new();
    for n in node.descendants() {
        if n.is_text() {
            text.push_str(n.text().unwrap_or_default());
        } else {
            match n.tag_name().name() {
                "tab" => text.push('\t'),
                "line-break" => text.push('\n'),
                "s" => {
                    let count = n
                        .attributes()
                        .find(|a| a.name() == "c")
                        .and_then(|a| a.value().parse::<usize>().ok())
                        .unwrap_or(1)
                        .min(32);
                    for _ in 0..count {
                        text.push(' ');
                    }
                }
                _ => {}
            }
        }
    }
    text
}

fn odf_table(tbl: roxmltree::Node<'_, '_>) -> Option<DocBlock> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut explicit_header = false;
    let mut collect_row = |tr: roxmltree::Node<'_, '_>| {
        let mut cells: Vec<String> = Vec::new();
        for cell in tr
            .children()
            .filter(|n| matches!(n.tag_name().name(), "table-cell" | "covered-table-cell"))
        {
            let repeated = cell
                .attributes()
                .find(|a| a.name() == "number-columns-repeated")
                .and_then(|a| a.value().parse::<usize>().ok())
                .unwrap_or(1);
            let mut parts = Vec::new();
            for p in cell
                .children()
                .filter(|n| matches!(n.tag_name().name(), "p" | "h"))
            {
                let t = odf_text_content(p);
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                }
            }
            let joined = parts.join("\n");
            // Cap trailing/blank repeated columns to avoid bloating sparse ODF tables.
            let repeat_cap = if joined.is_empty() {
                repeated.min(4)
            } else {
                repeated.min(32)
            };
            for _ in 0..repeat_cap {
                if cells.len() >= 64 {
                    break;
                }
                cells.push(joined.clone());
            }
        }
        while cells.last().is_some_and(String::is_empty) {
            cells.pop();
        }
        if !cells.is_empty() {
            rows.push(cells);
        }
    };

    for child in tbl.children().filter(|n| n.is_element()) {
        match child.tag_name().name() {
            "table-header-rows" => {
                explicit_header = true;
                for tr in child.children().filter(|n| n.tag_name().name() == "table-row") {
                    collect_row(tr);
                }
            }
            "table-row" => collect_row(child),
            _ => {}
        }
    }
    if rows.is_empty() {
        return None;
    }
    let has_header = explicit_header || rows.len() > 1;
    Some(DocBlock::Table { rows, has_header })
}

fn odf_text_styles(root: roxmltree::Node<'_, '_>) -> HashMap<String, (bool, bool)> {
    let mut map = HashMap::new();
    for node in root.descendants() {
        if !node.is_element() || node.tag_name().name() != "style" {
            continue;
        }
        let Some(name) = node
            .attributes()
            .find(|a| a.name() == "name")
            .map(|a| a.value())
        else {
            continue;
        };
        let mut bold = false;
        let mut italic = false;
        for child in node.children().filter(|n| n.is_element()) {
            if child.tag_name().name() == "text-properties" {
                for attr in child.attributes() {
                    match attr.name() {
                        "font-weight" => {
                            let v = attr.value().to_ascii_lowercase();
                            if v == "bold" || v.parse::<u16>().is_ok_and(|w| w >= 600) {
                                bold = true;
                            }
                        }
                        "font-style" => {
                            let v = attr.value().to_ascii_lowercase();
                            if matches!(v.as_str(), "italic" | "oblique") {
                                italic = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if bold || italic {
            map.insert(name.to_owned(), (bold, italic));
        }
    }
    map
}

fn collect_odf_runs(
    node: roxmltree::Node<'_, '_>,
    styles: &HashMap<String, (bool, bool)>,
    bold: bool,
    italic: bool,
    out: &mut Vec<DocRun>,
) {
    for child in node.children() {
        if child.is_text() {
            push_doc_run(out, child.text().unwrap_or_default(), bold, italic);
        } else if child.is_element() {
            match child.tag_name().name() {
                "tab" => push_doc_run(out, "\t", bold, italic),
                "line-break" => push_doc_run(out, "\n", bold, italic),
                "s" => {
                    let count = child
                        .attributes()
                        .find(|a| a.name() == "c")
                        .and_then(|a| a.value().parse::<usize>().ok())
                        .unwrap_or(1)
                        .min(32);
                    for _ in 0..count {
                        push_doc_run(out, " ", bold, italic);
                    }
                }
                "span" => {
                    let (sb, si) = child
                        .attributes()
                        .find(|a| a.name() == "style-name")
                        .and_then(|a| styles.get(a.value()))
                        .copied()
                        .unwrap_or((false, false));
                    collect_odf_runs(child, styles, bold || sb, italic || si, out);
                }
                _ => collect_odf_runs(child, styles, bold, italic, out),
            }
        }
    }
}

fn odf_paragraph_runs(
    p: roxmltree::Node<'_, '_>,
    styles: &HashMap<String, (bool, bool)>,
) -> (String, Vec<DocRun>) {
    let (base_b, base_i) = p
        .attributes()
        .find(|a| a.name() == "style-name")
        .and_then(|a| styles.get(a.value()))
        .copied()
        .unwrap_or((false, false));
    let mut runs = Vec::new();
    collect_odf_runs(p, styles, base_b, base_i, &mut runs);
    finalize_doc_runs(runs)
}

fn collect_odf_nodes(
    container: roxmltree::Node<'_, '_>,
    styles: &HashMap<String, (bool, bool)>,
    list_depth: Option<usize>,
    pres_class: Option<&str>,
    out: &mut Vec<DocBlock>,
) {
    for child in container.children().filter(|n| n.is_element()) {
        match child.tag_name().name() {
            "h" => {
                let text = odf_text_content(child);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let level = child
                        .attributes()
                        .find(|a| a.name() == "outline-level")
                        .and_then(|a| a.value().parse::<u8>().ok())
                        .unwrap_or(1)
                        .clamp(1, 4);
                    out.push(DocBlock::Heading {
                        level,
                        text: trimmed.to_owned(),
                    });
                }
            }
            "p" => {
                let (text, runs) = odf_paragraph_runs(child, styles);
                if !text.is_empty() {
                    if pres_class == Some("title") {
                        out.push(DocBlock::Heading { level: 1, text });
                    } else if pres_class == Some("subtitle") {
                        out.push(DocBlock::Heading { level: 2, text });
                    } else {
                        out.push(DocBlock::Paragraph {
                            text,
                            runs,
                            list_depth,
                        });
                    }
                }
            }
            "list" => {
                let next_depth = Some(list_depth.map_or(0, |d| (d + 1).min(6)));
                for item in child
                    .children()
                    .filter(|n| matches!(n.tag_name().name(), "list-item" | "list-header"))
                {
                    collect_odf_nodes(item, styles, next_depth, pres_class, out);
                }
            }
            "table" => {
                if let Some(tbl) = odf_table(child) {
                    out.push(tbl);
                }
            }
            "frame" => {
                let frame_class = child
                    .attributes()
                    .find(|a| a.name() == "class")
                    .map(|a| a.value());
                if matches!(frame_class, Some("footer" | "date-time" | "page-number")) {
                    continue;
                }
                collect_odf_nodes(child, styles, list_depth, frame_class.or(pres_class), out);
            }
            "text-box" | "section" | "g" | "body" | "text" | "presentation" | "custom-shape" => {
                collect_odf_nodes(child, styles, list_depth, pres_class, out);
            }
            _ => {}
        }
    }
}

fn odf_blocks(
    root: roxmltree::Node<'_, '_>,
    styles: &HashMap<String, (bool, bool)>,
) -> Vec<DocBlock> {
    let mut out = Vec::new();
    if root.tag_name().name() == "page" {
        collect_odf_nodes(root, styles, None, None, &mut out);
    } else if let Some(text_root) = root.descendants().find(|n| {
        n.tag_name().name() == "text"
            && n.parent_element()
                .is_some_and(|p| p.tag_name().name() == "body")
    }) {
        collect_odf_nodes(text_root, styles, None, None, &mut out);
    } else if let Some(text_root) = root.descendants().find(|n| n.tag_name().name() == "text") {
        collect_odf_nodes(text_root, styles, None, None, &mut out);
    } else {
        collect_odf_nodes(root, styles, None, None, &mut out);
    }
    out
}

fn cell_name((row, column): (u32, u32)) -> String {
    let mut n = column + 1;
    let mut chars = Vec::new();
    while n > 0 {
        n -= 1;
        chars.push((b'A' + (n % 26) as u8) as char);
        n /= 26;
    }
    format!("{}{}", chars.into_iter().rev().collect::<String>(), row + 1)
}

// ---------------------------------------------------------------------------
// Native EPUB 2/3 Book Parser
// ---------------------------------------------------------------------------

struct EpubManifestItem {
    href: String,
    media_type: String,
    is_nav: bool,
}

struct EpubPackage {
    title: Option<String>,
    creator: Option<String>,
    spine_items: Vec<(String, bool)>,
}

struct EpubChapterParsed {
    title: Option<String>,
    blocks: Vec<DocBlock>,
    text_bytes: usize,
    truncated: bool,
}

impl Book {
    fn epub(zip: &mut zip::ZipArchive<Cursor<&[u8]>>) -> Result<Self, String> {
        let mut xml_budget = MAX_OFFICE_ARCHIVE_XML_BYTES;
        let opf_path = epub_locate_opf(zip, &mut xml_budget)?;
        let opf_xml = epub_read_member(zip, &opf_path, &mut xml_budget)?;
        let pkg = epub_parse_opf(&opf_xml, &opf_path)?;

        let mut pages: Vec<Page> = Vec::new();
        let mut total_text_bytes = 0_usize;
        let mut truncated = false;
        let mut skipped_chapters = 0_usize;
        let mut skipped_nav_paths: Vec<String> = Vec::new();

        for (chapter_path, is_nav) in &pkg.spine_items {
            if pages.len() >= MAX_EPUB_CHAPTERS || total_text_bytes >= MAX_EPUB_TEXT_BYTES {
                truncated = true;
                break;
            }
            let Ok(html) = epub_read_member(zip, chapter_path, &mut xml_budget) else {
                skipped_chapters = skipped_chapters.saturating_add(1);
                continue;
            };
            let remaining = MAX_EPUB_TEXT_BYTES.saturating_sub(total_text_bytes);
            let parsed = parse_epub_chapter_html(&html, *is_nav, remaining);
            truncated |= parsed.truncated;
            if parsed.blocks.is_empty() {
                if *is_nav {
                    skipped_nav_paths.push(chapter_path.clone());
                }
                continue;
            }
            total_text_bytes = total_text_bytes.saturating_add(parsed.text_bytes);
            let name = epub_chapter_title(&parsed.blocks, parsed.title.as_deref(), pages.len() + 1);
            pages.push(Page {
                name,
                subtitle: pkg.title.clone(),
                notes: None,
                body: PageBody::Document(parsed.blocks),
            });
        }

        // If every non-nav chapter was empty, render skipped nav documents so the book is still readable.
        if pages.is_empty() {
            if skipped_nav_paths.len() > MAX_EPUB_CHAPTERS {
                truncated = true;
            }
            for chapter_path in skipped_nav_paths.into_iter().take(MAX_EPUB_CHAPTERS) {
                let remaining = MAX_EPUB_TEXT_BYTES.saturating_sub(total_text_bytes);
                if remaining == 0 {
                    truncated = true;
                    break;
                }
                let Ok(html) = epub_read_member(zip, &chapter_path, &mut xml_budget) else {
                    skipped_chapters = skipped_chapters.saturating_add(1);
                    continue;
                };
                let parsed = parse_epub_chapter_html(&html, false, remaining);
                truncated |= parsed.truncated;
                if parsed.blocks.is_empty() {
                    continue;
                }
                total_text_bytes = total_text_bytes.saturating_add(parsed.text_bytes);
                let name =
                    epub_chapter_title(&parsed.blocks, parsed.title.as_deref(), pages.len() + 1);
                pages.push(Page {
                    name,
                    subtitle: pkg.title.clone(),
                    notes: None,
                    body: PageBody::Document(parsed.blocks),
                });
            }
        }

        // Prepend OPF metadata title / author cleanly on the opening page if not already present.
        if let Some(first_page) = pages.first_mut() {
            if let PageBody::Document(blocks) = &mut first_page.body {
                if let Some(title) = &pkg.title {
                    let title_lower = title.to_lowercase();
                    let title_present = blocks.iter().take(2).any(|b| match b {
                        DocBlock::Heading { text, .. } => {
                            let h_lower = text.to_lowercase();
                            !h_lower.is_empty()
                                && (h_lower.contains(&title_lower)
                                    || (h_lower.len() >= 3 && title_lower.contains(&h_lower)))
                        }
                        _ => false,
                    });
                    let chapter_has_h1 = blocks
                        .iter()
                        .take(3)
                        .any(|b| matches!(b, DocBlock::Heading { level: 1, .. }));
                    let creator_present = pkg.creator.as_deref().is_some_and(|creator| {
                        let c_lower = creator.to_lowercase();
                        blocks.iter().take(4).any(|b| match b {
                            DocBlock::Heading { text, .. } | DocBlock::Paragraph { text, .. } => {
                                text.to_lowercase().contains(&c_lower)
                            }
                            _ => false,
                        })
                    });
                    if !title_present {
                        if chapter_has_h1 {
                            // Chapter 1 already opens with its own H1: render the book title
                            // + author as a refined eyebrow above it so two 28pt underlined
                            // H1s are never stacked one line apart.
                            let byline = pkg
                                .creator
                                .as_deref()
                                .filter(|_| !creator_present)
                                .map(|creator| format!("By {creator}"));
                            blocks.insert(
                                0,
                                DocBlock::Eyebrow {
                                    title: title.clone(),
                                    byline,
                                },
                            );
                        } else {
                            blocks.insert(
                                0,
                                DocBlock::Heading {
                                    level: 1,
                                    text: title.clone(),
                                },
                            );
                            if let Some(creator) = &pkg.creator {
                                if !creator_present {
                                    let byline = format!("By {creator}");
                                    blocks.insert(
                                        1,
                                        DocBlock::Paragraph {
                                            text: byline.clone(),
                                            runs: vec![DocRun {
                                                text: byline,
                                                bold: false,
                                                italic: true,
                                                code: false,
                                            }],
                                            list_depth: None,
                                        },
                                    );
                                }
                            }
                        }
                    } else if let Some(creator) = &pkg.creator {
                        if !creator_present {
                            let insert_at = usize::from(!blocks.is_empty());
                            let byline = format!("By {creator}");
                            blocks.insert(
                                insert_at,
                                DocBlock::Paragraph {
                                    text: byline.clone(),
                                    runs: vec![DocRun {
                                        text: byline,
                                        bold: false,
                                        italic: true,
                                        code: false,
                                    }],
                                    list_depth: None,
                                },
                            );
                        }
                    }
                }
            }
        } else if pkg.title.is_some() || pkg.creator.is_some() {
            let mut blocks = Vec::new();
            if let Some(title) = &pkg.title {
                blocks.push(DocBlock::Heading {
                    level: 1,
                    text: title.clone(),
                });
            }
            if let Some(creator) = &pkg.creator {
                let byline = format!("By {creator}");
                blocks.push(DocBlock::Paragraph {
                    text: byline.clone(),
                    runs: vec![DocRun {
                        text: byline,
                        bold: false,
                        italic: true,
                        code: false,
                    }],
                    list_depth: None,
                });
            }
            pages.push(Page {
                name: pkg.title.clone().unwrap_or_else(|| "Book".to_owned()),
                subtitle: pkg.title,
                notes: None,
                body: PageBody::Document(blocks),
            });
        }

        if truncated {
            if let Some(last_page) = pages.last_mut() {
                if let PageBody::Document(blocks) = &mut last_page.body {
                    let note =
                        "Additional chapters omitted (64-chapter / 8 MiB reading-view limit)."
                            .to_owned();
                    blocks.push(DocBlock::Paragraph {
                        text: note.clone(),
                        runs: vec![DocRun {
                            text: note,
                            bold: false,
                            italic: true,
                            code: false,
                        }],
                        list_depth: None,
                    });
                }
            }
        }

        Ok(Self {
            pages,
            kind: "Book",
            format_badge: "EPUB",
            is_deck: false,
            truncated,
            truncation_reason: truncated.then(|| {
                "EPUB truncated at the 64-chapter / 8 MiB reading-view limit — trailing chapters or text are omitted"
                    .to_owned()
            }),
            skipped_chapters,
        })
    }
}

fn epub_chapter_title(blocks: &[DocBlock], head_title: Option<&str>, chapter_num: usize) -> String {
    for b in blocks {
        if let DocBlock::Heading { text, .. } = b {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return document::truncate_words(trimmed, 48);
            }
        }
    }
    if let Some(t) = head_title {
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            return document::truncate_words(trimmed, 48);
        }
    }
    format!("Chapter {chapter_num}")
}

fn epub_find_index(zip: &mut zip::ZipArchive<Cursor<&[u8]>>, target: &str) -> Option<usize> {
    let clean = target.trim_start_matches('/').trim_start_matches("./");
    if let Some(idx) = zip.index_for_name(clean) {
        return Some(idx);
    }
    if clean != target {
        if let Some(idx) = zip.index_for_name(target) {
            return Some(idx);
        }
    }
    let limit = zip.len().min(4096);
    for i in 0..limit {
        let Ok(entry) = zip.by_index_raw(i) else {
            continue;
        };
        let name = entry.name().trim_start_matches('/').trim_start_matches("./");
        if name.eq_ignore_ascii_case(clean) {
            return Some(i);
        }
    }
    None
}

fn epub_read_member(
    zip: &mut zip::ZipArchive<Cursor<&[u8]>>,
    path: &str,
    remaining_budget: &mut u64,
) -> Result<String, String> {
    let idx = epub_find_index(zip, path)
        .ok_or_else(|| format!("Missing EPUB archive member `{path}`."))?;
    let mut entry = zip.by_index(idx).map_err(|e| e.to_string())?;
    let cap = MAX_OFFICE_XML_MEMBER_BYTES.min(*remaining_budget);
    let mut raw = Vec::new();
    entry
        .by_ref()
        .take(cap.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    let read_len = raw.len() as u64;
    if read_len > MAX_OFFICE_XML_MEMBER_BYTES {
        return Err("This EPUB part is too large for the reading view.".into());
    }
    if read_len > *remaining_budget {
        return Err("EPUB archive content exceeds the 64 MiB reading-view budget.".into());
    }
    *remaining_budget = remaining_budget.saturating_sub(read_len);
    Ok(match String::from_utf8(raw) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

fn strip_safe_external_doctype(xml: &str) -> Cow<'_, str> {
    let s = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let bytes = s.as_bytes();
    let needle = b"<!doctype";
    if bytes.len() < needle.len() {
        return Cow::Borrowed(s);
    }
    let scan_end = bytes.len().min(4096);
    let mut i = 0_usize;
    while i + needle.len() <= scan_end {
        if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let mut j = i + needle.len();
            let mut has_subset = false;
            let mut in_quote: Option<u8> = None;
            while j < bytes.len() {
                let b = bytes[j];
                if let Some(q) = in_quote {
                    if b == q {
                        in_quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    in_quote = Some(b);
                } else if b == b'[' {
                    has_subset = true;
                    break;
                } else if b == b'>' {
                    let mut out = String::with_capacity(s.len());
                    out.push_str(&s[..i]);
                    out.push_str(&s[j + 1..]);
                    return Cow::Owned(out);
                }
                j += 1;
            }
            if has_subset {
                return Cow::Borrowed(s);
            }
            break;
        }
        i += 1;
    }
    Cow::Borrowed(s)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_epub_href(raw: &str) -> String {
    let stripped = raw
        .split('#')
        .next()
        .unwrap_or(raw)
        .split('?')
        .next()
        .unwrap_or(raw)
        .trim();
    let bytes = stripped.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0_usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).replace('\\', "/")
}

fn collapse_ws(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn xml_node_text(node: roxmltree::Node<'_, '_>) -> String {
    let mut raw = String::new();
    for d in node.descendants() {
        if d.is_text() {
            raw.push_str(d.text().unwrap_or_default());
        }
    }
    collapse_ws(&raw)
}

fn epub_locate_opf(
    zip: &mut zip::ZipArchive<Cursor<&[u8]>>,
    remaining_budget: &mut u64,
) -> Result<String, String> {
    if let Ok(container_xml) = epub_read_member(zip, "META-INF/container.xml", remaining_budget) {
        let cleaned = strip_safe_external_doctype(&container_xml);
        if let Ok(doc) = parse_office_xml(&cleaned) {
            let mut fallback: Option<String> = None;
            for node in doc
                .descendants()
                .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("rootfile"))
            {
                let Some(full_path) = node
                    .attribute("full-path")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let decoded = percent_decode_epub_href(full_path);
                let is_opf = node.attribute("media-type").is_some_and(|mt| {
                    mt.trim().eq_ignore_ascii_case("application/oebps-package+xml")
                });
                if is_opf {
                    return Ok(decoded);
                }
                if fallback.is_none() {
                    fallback = Some(decoded);
                }
            }
            if let Some(path) = fallback {
                return Ok(path);
            }
        }
    }

    // Fallback: locate the first `.opf` package file directly in the archive.
    let limit = zip.len().min(4096);
    for i in 0..limit {
        let Ok(entry) = zip.by_index_raw(i) else {
            continue;
        };
        let name = entry.name();
        let nb = name.as_bytes();
        if nb.len() >= 4 && nb[nb.len() - 4..].eq_ignore_ascii_case(b".opf") {
            return Ok(name.to_owned());
        }
    }

    Err("EPUB container is missing META-INF/container.xml and OPF package.".into())
}

fn is_epub_html_item(media_type: &str, href: &str) -> bool {
    if media_type.contains("html") {
        return true;
    }
    if media_type == "application/x-dtbncx+xml"
        || media_type.starts_with("image/")
        || media_type.starts_with("audio/")
        || media_type.starts_with("video/")
        || media_type.starts_with("font/")
        || media_type == "text/css"
        || media_type == "application/javascript"
        || media_type == "text/javascript"
    {
        return false;
    }
    if media_type == "application/xml" || media_type == "text/xml" || media_type.is_empty() {
        let lower = percent_decode_epub_href(href).to_ascii_lowercase();
        return lower.ends_with(".xhtml")
            || lower.ends_with(".html")
            || lower.ends_with(".htm")
            || lower.ends_with(".xml");
    }
    false
}

fn epub_parse_opf(opf_xml: &str, opf_path: &str) -> Result<EpubPackage, String> {
    let cleaned = strip_safe_external_doctype(opf_xml);
    let doc = parse_office_xml(&cleaned)?;
    let opf_dir = opf_path.rsplit_once('/').map_or("", |(d, _)| d);

    let meta_root = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("metadata"))
        .unwrap_or_else(|| doc.root());

    let mut title: Option<String> = None;
    let mut creators: Vec<String> = Vec::new();
    for node in meta_root.descendants().filter(|n| n.is_element()) {
        let name = node.tag_name().name();
        if title.is_none() && name.eq_ignore_ascii_case("title") {
            let text = xml_node_text(node);
            if !text.is_empty() {
                title = Some(text);
            }
        } else if name.eq_ignore_ascii_case("creator") && creators.len() < 4 {
            let text = xml_node_text(node);
            if !text.is_empty() && !creators.iter().any(|c| c.eq_ignore_ascii_case(&text)) {
                creators.push(text);
            }
        }
    }
    let creator = if creators.is_empty() {
        None
    } else {
        Some(creators.join(", "))
    };

    let manifest_root = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("manifest"))
        .unwrap_or_else(|| doc.root());
    let mut manifest: HashMap<String, EpubManifestItem> = HashMap::new();
    let mut manifest_order: Vec<String> = Vec::new();
    for item in manifest_root
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("item"))
    {
        let Some(id) = item.attribute("id").map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(href) = item
            .attribute("href")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let media_type = item
            .attribute("media-type")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let is_nav = item
            .attribute("properties")
            .is_some_and(|p| p.split_whitespace().any(|t| t.eq_ignore_ascii_case("nav")));
        manifest_order.push(id.to_owned());
        manifest.insert(
            id.to_owned(),
            EpubManifestItem {
                href: href.to_owned(),
                media_type,
                is_nav,
            },
        );
    }

    let mut spine_items: Vec<(String, bool)> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();

    if let Some(spine) = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("spine"))
    {
        for itemref in spine
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("itemref"))
        {
            let Some(idref) = itemref.attribute("idref").map(str::trim) else {
                continue;
            };
            let Some(item) = manifest.get(idref) else {
                continue;
            };
            if !is_epub_html_item(&item.media_type, &item.href) {
                continue;
            }
            if item.is_nav
                && itemref
                    .attribute("linear")
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("no"))
            {
                continue;
            }
            let decoded_href = percent_decode_epub_href(&item.href);
            if decoded_href.is_empty() {
                continue;
            }
            let resolved = resolve_zip_path(opf_dir, &decoded_href);
            if !resolved.is_empty() && seen_paths.insert(resolved.clone()) {
                spine_items.push((resolved, item.is_nav));
            }
        }
    }

    // Fallback if spine was absent or yielded no HTML items: use manifest XHTML/HTML items in order.
    if spine_items.is_empty() {
        for id in &manifest_order {
            let Some(item) = manifest.get(id) else {
                continue;
            };
            if !is_epub_html_item(&item.media_type, &item.href) {
                continue;
            }
            let decoded_href = percent_decode_epub_href(&item.href);
            if decoded_href.is_empty() {
                continue;
            }
            let resolved = resolve_zip_path(opf_dir, &decoded_href);
            if !resolved.is_empty() && seen_paths.insert(resolved.clone()) {
                spine_items.push((resolved, item.is_nav));
            }
        }
    }

    Ok(EpubPackage {
        title,
        creator,
        spine_items,
    })
}

fn epub_utf8_prefix(s: &str, limit: usize) -> &str {
    let mut end = s.len().min(limit);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn should_omit_epub_element(tag: &scraper::node::Element, is_nav_doc: bool) -> bool {
    if tag.attr("hidden").is_some() {
        return true;
    }
    let name = tag.name();
    if name.eq_ignore_ascii_case("nav") {
        if is_nav_doc {
            return true;
        }
        let is_nav_boilerplate = tag
            .attr("epub:type")
            .into_iter()
            .chain(tag.attr("role"))
            .flat_map(str::split_whitespace)
            .any(|tok| {
                tok.eq_ignore_ascii_case("toc")
                    || tok.eq_ignore_ascii_case("landmarks")
                    || tok.eq_ignore_ascii_case("page-list")
                    || tok.eq_ignore_ascii_case("doc-toc")
                    || tok.eq_ignore_ascii_case("doc-pagelist")
            });
        return is_nav_boilerplate;
    }
    matches!(
        name.to_ascii_lowercase().as_str(),
        "head"
            | "script"
            | "style"
            | "noscript"
            | "template"
            | "svg"
            | "iframe"
            | "object"
            | "embed"
            | "audio"
            | "video"
            | "canvas"
            | "form"
            | "input"
            | "button"
            | "select"
            | "textarea"
            | "link"
            | "meta"
    )
}

fn extract_epub_cell_text(cell_el: ElementRef<'_>, cap: usize) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    let mut pending_nl = false;
    let mut pending = vec![(*cell_el, false)];
    while let Some((node, closing)) = pending.pop() {
        if out.len() >= cap {
            break;
        }
        match node.value() {
            Node::Text(text) => {
                for ch in text.chars() {
                    if ch.is_whitespace() {
                        if !out.is_empty() && !out.ends_with('\n') {
                            pending_space = true;
                        }
                    } else {
                        if out.len() >= cap {
                            break;
                        }
                        if pending_nl {
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                            pending_nl = false;
                            pending_space = false;
                        } else if pending_space {
                            out.push(' ');
                            pending_space = false;
                        }
                        out.push(ch);
                    }
                }
            }
            Node::Element(tag) if closing => {
                let n = tag.name();
                if matches!(n.to_ascii_lowercase().as_str(), "p" | "div" | "li") && !out.is_empty()
                {
                    pending_nl = true;
                }
            }
            Node::Element(tag) => {
                let n = tag.name();
                if matches!(
                    n.to_ascii_lowercase().as_str(),
                    "script" | "style" | "head" | "noscript" | "template" | "svg"
                ) {
                    continue;
                }
                if n.eq_ignore_ascii_case("br") {
                    if !out.is_empty() {
                        pending_nl = true;
                    }
                    continue;
                }
                pending.push((node, true));
                pending.extend(node.children().rev().map(|c| (c, false)));
            }
            _ => {}
        }
    }
    out.trim().to_owned()
}

fn extract_epub_html_table<'a>(
    table_el: ElementRef<'a>,
    remaining_bytes: &mut usize,
) -> Option<DocBlock> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut explicit_header = false;

    let mut collect_tr = |tr_el: ElementRef<'a>, in_thead: bool| {
        if rows.len() >= 500 || *remaining_bytes == 0 {
            return;
        }
        let mut cells: Vec<String> = Vec::new();
        let mut th_count = 0_usize;
        let mut td_count = 0_usize;
        for cell in tr_el.child_elements() {
            if cells.len() >= 64 {
                break;
            }
            let cname = cell.value().name();
            let is_th = cname.eq_ignore_ascii_case("th");
            let is_td = cname.eq_ignore_ascii_case("td");
            if !is_th && !is_td {
                continue;
            }
            if is_th {
                th_count += 1;
            } else {
                td_count += 1;
            }
            let cap = (*remaining_bytes).min(4096);
            let txt = extract_epub_cell_text(cell, cap);
            *remaining_bytes = remaining_bytes.saturating_sub(txt.len());
            cells.push(txt);
        }
        if cells.iter().any(|c| !c.is_empty()) {
            if rows.is_empty() && (in_thead || (th_count > 0 && td_count == 0)) {
                explicit_header = true;
            }
            rows.push(cells);
        }
    };

    for child in table_el.child_elements() {
        let name = child.value().name();
        if name.eq_ignore_ascii_case("thead") {
            for tr in child
                .child_elements()
                .filter(|e| e.value().name().eq_ignore_ascii_case("tr"))
            {
                collect_tr(tr, true);
            }
        } else if name.eq_ignore_ascii_case("tbody") || name.eq_ignore_ascii_case("tfoot") {
            for tr in child
                .child_elements()
                .filter(|e| e.value().name().eq_ignore_ascii_case("tr"))
            {
                collect_tr(tr, false);
            }
        } else if name.eq_ignore_ascii_case("tr") {
            collect_tr(child, false);
        }
    }

    if rows.is_empty() {
        return None;
    }
    let has_header = explicit_header || rows.len() > 1;
    Some(DocBlock::Table { rows, has_header })
}

struct EpubHtmlWalker {
    blocks: Vec<DocBlock>,
    text_bytes: usize,
    max_text_bytes: usize,
    truncated: bool,
    runs: Vec<DocRun>,
    run_bytes: usize,
    pending_space: bool,
    code_boundary: bool,
    bold_depth: usize,
    italic_depth: usize,
    code_depth: usize,
    heading_level: Option<u8>,
    heading_buf: String,
    pre_depth: usize,
    pre_buf: String,
    list_depth: usize,
    in_li_depth: usize,
}

impl EpubHtmlWalker {
    fn new(max_text_bytes: usize) -> Self {
        Self {
            blocks: Vec::new(),
            text_bytes: 0,
            max_text_bytes,
            truncated: false,
            runs: Vec::new(),
            run_bytes: 0,
            pending_space: false,
            code_boundary: false,
            bold_depth: 0,
            italic_depth: 0,
            code_depth: 0,
            heading_level: None,
            heading_buf: String::new(),
            pre_depth: 0,
            pre_buf: String::new(),
            list_depth: 0,
            in_li_depth: 0,
        }
    }

    fn push_run_char(&mut self, ch: char, bold: bool, italic: bool, code: bool) {
        self.run_bytes = self.run_bytes.saturating_add(ch.len_utf8());
        if let Some(last) = self.runs.last_mut() {
            if last.bold == bold && last.italic == italic && last.code == code {
                last.text.push(ch);
                return;
            }
        }
        let mut text = String::new();
        text.push(ch);
        self.runs.push(DocRun {
            text,
            bold,
            italic,
            code,
        });
    }

    fn flush_heading(&mut self) {
        self.pending_space = false;
        let Some(level) = self.heading_level.take() else {
            return;
        };
        let raw = std::mem::take(&mut self.heading_buf);
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let text = trimmed.to_owned();
        self.text_bytes = self.text_bytes.saturating_add(text.len());
        self.blocks.push(DocBlock::Heading { level, text });
    }

    fn flush_pre(&mut self) {
        let raw = std::mem::take(&mut self.pre_buf);
        let trimmed = raw.trim_matches(|c| c == '\n' || c == '\r');
        if trimmed.trim().is_empty() {
            return;
        }
        let text = trimmed.to_owned();
        self.text_bytes = self.text_bytes.saturating_add(text.len());
        self.blocks.push(DocBlock::Code { text });
    }

    fn flush_inline(&mut self) {
        if self.heading_level.is_some() {
            self.flush_heading();
            return;
        }
        self.pending_space = false;
        self.code_boundary = false;
        self.run_bytes = 0;
        if self.runs.is_empty() {
            return;
        }
        let raw = std::mem::take(&mut self.runs);
        let (text, runs) = finalize_doc_runs(raw);
        if text.is_empty() {
            return;
        }
        self.text_bytes = self.text_bytes.saturating_add(text.len());
        let list_depth = if self.in_li_depth > 0 && self.list_depth > 0 {
            Some(self.list_depth.saturating_sub(1).min(6))
        } else {
            None
        };
        self.blocks.push(DocBlock::Paragraph {
            text,
            runs,
            list_depth,
        });
    }

    fn handle_table(&mut self, el: ElementRef<'_>) {
        if self.truncated {
            return;
        }
        let mut remaining = self.max_text_bytes.saturating_sub(self.text_bytes);
        let before = remaining;
        if let Some(tbl) = extract_epub_html_table(el, &mut remaining) {
            self.text_bytes = self.text_bytes.saturating_add(before.saturating_sub(remaining));
            self.blocks.push(tbl);
        }
        if remaining == 0 {
            self.truncated = true;
        }
    }

    fn text(&mut self, s: &str) {
        if self.truncated || s.is_empty() {
            return;
        }
        if self.pre_depth > 0 {
            let rem = self
                .max_text_bytes
                .saturating_sub(self.text_bytes)
                .saturating_sub(self.pre_buf.len());
            if rem == 0 {
                self.truncated = true;
                return;
            }
            let part = epub_utf8_prefix(s, rem);
            self.pre_buf.push_str(part);
            if part.len() < s.len() {
                self.truncated = true;
            }
            return;
        }
        if self.heading_level.is_some() {
            for ch in s.chars() {
                if ch.is_whitespace() {
                    if !self.heading_buf.is_empty() {
                        self.pending_space = true;
                    }
                } else {
                    if self.text_bytes.saturating_add(self.heading_buf.len()) >= self.max_text_bytes
                    {
                        self.truncated = true;
                        break;
                    }
                    if self.pending_space {
                        self.heading_buf.push(' ');
                        self.pending_space = false;
                    }
                    self.heading_buf.push(ch);
                }
            }
            return;
        }
        let bold = self.bold_depth > 0;
        let italic = self.italic_depth > 0;
        let code = self.code_depth > 0;
        for ch in s.chars() {
            if ch.is_whitespace() {
                if !self.runs.is_empty() {
                    self.pending_space = true;
                }
            } else {
                if self.text_bytes.saturating_add(self.run_bytes) >= self.max_text_bytes {
                    self.truncated = true;
                    break;
                }
                if self.pending_space {
                    let (sb, si, sc) = self.runs.last().map_or((false, false, false), |r| {
                        (
                            r.bold && bold,
                            r.italic && italic,
                            !self.code_boundary && r.code && code,
                        )
                    });
                    self.push_run_char(' ', sb, si, sc);
                    self.pending_space = false;
                }
                self.code_boundary = false;
                self.push_run_char(ch, bold, italic, code);
            }
        }
    }

    fn start(&mut self, name: &str) {
        let lower_owned;
        let key = if name.bytes().any(|b| b.is_ascii_uppercase()) {
            lower_owned = name.to_ascii_lowercase();
            lower_owned.as_str()
        } else {
            name
        };
        match key {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if self.pre_depth == 0 => {
                self.flush_inline();
                let lvl = match key {
                    "h1" => 1,
                    "h2" => 2,
                    "h3" => 3,
                    _ => 4,
                };
                self.heading_level = Some(lvl);
                self.heading_buf.clear();
                self.pending_space = false;
            }
            "pre" => {
                if self.pre_depth == 0 {
                    self.flush_inline();
                }
                self.pre_depth += 1;
            }
            "ul" | "ol" if self.pre_depth == 0 => {
                self.flush_inline();
                self.list_depth += 1;
            }
            "li" if self.pre_depth == 0 => {
                self.flush_inline();
                self.in_li_depth += 1;
            }
            "dt" => {
                if self.pre_depth == 0 {
                    self.flush_inline();
                }
                self.bold_depth += 1;
            }
            "p" | "div" | "section" | "article" | "aside" | "main" | "header" | "footer"
            | "blockquote" | "figure" | "figcaption" | "dl" | "dd" | "address" | "hr"
                if self.pre_depth == 0 =>
            {
                self.flush_inline();
            }
            "br" => {
                if self.pre_depth > 0 {
                    if self.text_bytes.saturating_add(self.pre_buf.len()) < self.max_text_bytes {
                        self.pre_buf.push('\n');
                    }
                } else if self.heading_level.is_some() {
                    if !self.heading_buf.is_empty() {
                        self.pending_space = true;
                    }
                } else if !self.runs.is_empty() {
                    self.pending_space = false;
                    push_styled_run(&mut self.runs, "\n", false, false, false);
                    self.run_bytes = self.run_bytes.saturating_add(1);
                }
            }
            "b" | "strong" => self.bold_depth += 1,
            "i" | "em" | "cite" | "dfn" | "var" => self.italic_depth += 1,
            "code" | "kbd" | "samp" | "tt" => self.code_depth += 1,
            _ => {}
        }
    }

    fn end(&mut self, name: &str) {
        let lower_owned;
        let key = if name.bytes().any(|b| b.is_ascii_uppercase()) {
            lower_owned = name.to_ascii_lowercase();
            lower_owned.as_str()
        } else {
            name
        };
        match key {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if self.pre_depth == 0 => {
                self.flush_heading();
            }
            "pre" => {
                self.pre_depth = self.pre_depth.saturating_sub(1);
                if self.pre_depth == 0 {
                    self.flush_pre();
                }
            }
            "ul" | "ol" if self.pre_depth == 0 => {
                self.flush_inline();
                self.list_depth = self.list_depth.saturating_sub(1);
            }
            "li" if self.pre_depth == 0 => {
                self.flush_inline();
                self.in_li_depth = self.in_li_depth.saturating_sub(1);
            }
            "dt" => {
                self.bold_depth = self.bold_depth.saturating_sub(1);
                if self.pre_depth == 0 {
                    self.flush_inline();
                }
            }
            "p" | "div" | "section" | "article" | "aside" | "main" | "header" | "footer"
            | "blockquote" | "figure" | "figcaption" | "dl" | "dd" | "address"
                if self.pre_depth == 0 =>
            {
                self.flush_inline();
            }
            "b" | "strong" => self.bold_depth = self.bold_depth.saturating_sub(1),
            "i" | "em" | "cite" | "dfn" | "var" => {
                self.italic_depth = self.italic_depth.saturating_sub(1)
            }
            "code" | "kbd" | "samp" | "tt" => {
                self.code_depth = self.code_depth.saturating_sub(1);
                self.code_boundary = true;
            }
            _ => {}
        }
    }
}

fn parse_epub_chapter_html(html: &str, is_nav_doc: bool, max_text_bytes: usize) -> EpubChapterParsed {
    let dom = Html::parse_document(html.strip_prefix('\u{feff}').unwrap_or(html));
    let root = dom.root_element();

    let head_title = root
        .child_elements()
        .find(|e| e.value().name().eq_ignore_ascii_case("head"))
        .and_then(|head| {
            head.child_elements()
                .find(|e| e.value().name().eq_ignore_ascii_case("title"))
        })
        .map(|title_el| {
            let mut raw = String::new();
            for t in title_el.text() {
                raw.push_str(t);
            }
            collapse_ws(&raw)
        })
        .filter(|s| !s.is_empty());

    let body = root
        .child_elements()
        .find(|e| e.value().name().eq_ignore_ascii_case("body"))
        .unwrap_or(root);

    let mut walker = EpubHtmlWalker::new(max_text_bytes);
    let mut pending = vec![(*body, false)];
    while let Some((node, closing)) = pending.pop() {
        if walker.truncated {
            break;
        }
        match node.value() {
            Node::Text(text) => walker.text(text),
            Node::Element(tag) if closing => walker.end(tag.name()),
            Node::Element(tag) if !should_omit_epub_element(tag, is_nav_doc) => {
                let name = tag.name();
                if name.eq_ignore_ascii_case("table") && walker.pre_depth == 0 {
                    walker.flush_inline();
                    if let Some(el) = ElementRef::wrap(node) {
                        walker.handle_table(el);
                    }
                } else {
                    walker.start(name);
                    pending.push((node, true));
                    pending.extend(node.children().rev().map(|child| (child, false)));
                }
            }
            _ => {}
        }
    }
    if walker.pre_depth > 0 {
        walker.flush_pre();
    }
    walker.flush_inline();

    EpubChapterParsed {
        title: head_title,
        blocks: walker.blocks,
        text_bytes: walker.text_bytes,
        truncated: walker.truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_zip_path_normalizes_relative_traversal_backslashes_and_absolute() {
        assert_eq!(
            resolve_zip_path("ppt/", "slides/slide1.xml"),
            "ppt/slides/slide1.xml"
        );
        assert_eq!(
            resolve_zip_path("ppt/", "slides\\slide2.xml"),
            "ppt/slides/slide2.xml"
        );
        assert_eq!(
            resolve_zip_path("ppt/slides", "../notesSlides/notesSlide1.xml"),
            "ppt/notesSlides/notesSlide1.xml"
        );
        assert_eq!(
            resolve_zip_path("ppt/slides", "..\\notesSlides\\notesSlide2.xml"),
            "ppt/notesSlides/notesSlide2.xml"
        );
        assert_eq!(
            resolve_zip_path("ppt/", "/ppt/slides/../slides/slide3.xml"),
            "ppt/slides/slide3.xml"
        );
        // Never emits leading `..` or `/` even on aggressive traversal attempts.
        assert_eq!(resolve_zip_path("ppt/", "../../../etc/passwd"), "etc/passwd");
        assert_eq!(resolve_zip_path("ppt/", "/../../../etc/passwd"), "etc/passwd");
    }

    #[test]
    fn find_highlight_ranges_handles_multibyte_and_length_changing_unicode() {
        // Turkish capital dotted I (`İ` = 2 bytes) lowercases to `i\u{0307}` (3 bytes).
        let text = "İstanbul notes: alpha and ALPHA!";
        let ranges = find_highlight_ranges(text, "alpha");
        assert_eq!(ranges.len(), 2);
        assert_eq!(&text[ranges[0].0..ranges[0].1], "alpha");
        assert_eq!(&text[ranges[1].0..ranges[1].1], "ALPHA");

        // Matching the expanding Unicode character itself stays on valid char boundaries.
        let dotted = "AİB";
        let r = find_highlight_ranges(dotted, "i\u{0307}");
        assert_eq!(r.len(), 1);
        assert_eq!(&dotted[r[0].0..r[0].1], "İ");

        // CJK + emoji surrounding ASCII match never panics or misaligns.
        let mixed = "🚀設計図 Target 完了";
        let rm = find_highlight_ranges(mixed, "target");
        assert_eq!(rm.len(), 1);
        assert_eq!(&mixed[rm[0].0..rm[0].1], "Target");
    }
}
