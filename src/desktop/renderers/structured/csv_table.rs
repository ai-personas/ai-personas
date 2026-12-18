//! Interactive table, record inspector, and pan/zoom plot for CSV, TSV, and columnar `.dat` files.

use super::common::{counted, rows_to_tsv, MAX_STRUCTURED_BYTES};
use crate::desktop::renderers::{
    chrome_kit, shell, FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile,
    RenderedView, RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::data_view;
use eframe::egui::{self, Ui};

pub struct CsvTableRenderer {
    descriptor: RendererDescriptor,
}

impl CsvTableRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.csv_table",
                "Table",
                RendererGroup::Primary,
                92,
                Some(24 * 1024 * 1024),
                true,
                "Interactive table, record inspector, and pan/zoom plot for delimited and columnar data",
            ),
        }
    }
}

impl Default for CsvTableRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for CsvTableRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        if !probe.is_text {
            return None;
        }
        let ext = probe.ext.as_str();
        let fmt = probe.format_id.as_str();
        if matches!(ext, "csv" | "tsv" | "dat")
            || matches!(fmt, "csv" | "tsv" | "dat")
            || matches!(
                probe.declared_mime.as_str(),
                "text/csv" | "text/tab-separated-values"
            )
        {
            return Some(92);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (text, truncated) = input.read_text_capped(MAX_STRUCTURED_BYTES)?;
        let ext = input.probe.ext.as_str();
        let fmt = input.probe.format_id.as_str();
        let (rows, delimiter_label) = if ext == "tsv" || fmt == "tsv" {
            let r = data_view::delimited_rows(&text, true).map_err(|e| e.to_string())?;
            (r, "TSV")
        } else if ext == "dat" || fmt == "dat" {
            parse_dat_table(&text)?
        } else {
            let mut r = data_view::delimited_rows(&text, false).map_err(|e| e.to_string())?;
            let mut kind = "CSV";
            let max_cols = r.iter().map(Vec::len).max().unwrap_or(0);
            if max_cols == 1 && text.lines().take(20).any(|l| l.contains(';')) {
                if let Ok(semi) = csv::ReaderBuilder::new()
                    .has_headers(false)
                    .flexible(true)
                    .delimiter(b';')
                    .from_reader(text.strip_prefix('\u{feff}').unwrap_or(&text).as_bytes())
                    .records()
                    .map(|rec| rec.map(|rec| rec.iter().map(str::to_owned).collect::<Vec<_>>()))
                    .collect::<Result<Vec<_>, _>>()
                {
                    let semi_cols = semi.iter().map(Vec::len).max().unwrap_or(0);
                    if semi_cols > 1 {
                        r = semi;
                        kind = "CSV (;)";
                    }
                }
            }
            (r, kind)
        };

        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut cached_chips = vec![
            MetadataChip::plain(delimiter_label),
            MetadataChip::plain(counted(rows.len(), "row", "rows")),
            MetadataChip::plain(counted(cols, "col", "cols")),
        ];
        if truncated {
            cached_chips.push(MetadataChip::tinted(
                "Truncated at 24 MiB",
                chrome_kit::AMBER_TONE,
            ));
        }
        Ok(Box::new(CsvTableView {
            rows,
            cached_chips,
            hosted_chrome: false,
            truncated,
            table: data_view::TableView::default(),
        }))
    }
}

fn parse_dat_table(text: &str) -> Result<(Vec<Vec<String>>, &'static str), String> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let data_lines: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('%'))
        .collect();
    if data_lines.len() < 2 {
        return Err("`.dat` file does not contain enough rows for a table.".into());
    }
    let cleaned = data_lines.join("\n");
    if cleaned.contains('\t') {
        if let Ok(rows) = data_view::delimited_rows(&cleaned, true) {
            if is_consistent_table(&rows) {
                return Ok((rows, "TSV (.dat)"));
            }
        }
    }
    if cleaned.contains(',') {
        if let Ok(rows) = data_view::delimited_rows(&cleaned, false) {
            if is_consistent_table(&rows) {
                return Ok((rows, "CSV (.dat)"));
            }
        }
    }
    let ws_rows: Vec<Vec<String>> = data_lines
        .iter()
        .map(|l| l.split_ascii_whitespace().map(str::to_owned).collect())
        .collect();
    if is_consistent_table(&ws_rows) {
        return Ok((ws_rows, "Columnar (.dat)"));
    }
    Err("`.dat` file is not a consistent whitespace- or comma-delimited table.".into())
}

fn is_consistent_table(rows: &[Vec<String>]) -> bool {
    if rows.len() < 2 {
        return false;
    }
    let target_cols = rows[0].len();
    if target_cols < 2 {
        return false;
    }
    let matching = rows
        .iter()
        .take(64)
        .filter(|r| r.len() == target_cols)
        .count();
    let sample_n = rows.len().min(64);
    matching * 5 >= sample_n * 4
}

struct CsvTableView {
    rows: Vec<Vec<String>>,
    cached_chips: Vec<MetadataChip>,
    hosted_chrome: bool,
    truncated: bool,
    table: data_view::TableView,
}

impl RenderedView for CsvTableView {
    fn renderer_id(&self) -> &str {
        "builtin.csv_table"
    }

    fn label(&self) -> &str {
        "Table"
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: true,
            copyable: true,
            zoomable: false,
            wrappable: false,
        }
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::Find(q) => {
                self.table.set_filter(q);
            }
            ViewCommand::Copy => {
                ctx.copy_text(rows_to_tsv(&self.rows));
            }
            ViewCommand::ResetZoom | ViewCommand::ToggleWrap => {}
        }
    }

    fn find_next(&mut self) {
        self.table.find_next(&self.rows);
    }

    fn find_prev(&mut self) {
        self.table.find_prev(&self.rows);
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        self.table.filter_match_count(&self.rows)
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
        self.table.set_hosted_chrome(hosted);
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        self.cached_chips.clone()
    }

    fn truncation_notice(&self) -> Option<String> {
        if self.truncated {
            Some(
                "Showing first 24 MiB of delimited file — row counts, filtering, and plots reflect only the loaded prefix."
                    .to_owned(),
            )
        } else {
            None
        }
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        if self.truncated && !shell::shell_truncation_banner_active(ui.ctx()) {
            if let Some(msg) = self.truncation_notice() {
                chrome_kit::amber_notice_banner(ui, &msg);
            }
        }
        self.table.ui(ui, &self.rows);
    }
}
