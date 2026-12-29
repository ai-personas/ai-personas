//! Tabular and plot view renderer for JSON arrays of objects and structured datasets.

use super::common::{
    counted, format_count, hairline_bar_26, json_scalar_cell, rows_to_tsv, MAX_STRUCTURED_BYTES,
};
use crate::desktop::renderers::{
    chrome_kit, shell, FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile,
    RenderedView, RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{data_view, theme};
use eframe::egui::{self, RichText, Ui};
use std::collections::BTreeSet;

const MAX_GEOJSON_COLS: usize = 256;
const MAX_GEOJSON_CELLS: usize = 500_000;

pub struct JsonTableRenderer {
    descriptor: RendererDescriptor,
}

impl JsonTableRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.json_table",
                "Table",
                RendererGroup::Structured,
                84,
                Some(24 * 1024 * 1024),
                true,
                "Tabular and plot view for JSON arrays of objects and structured datasets",
            ),
        }
    }
}

impl Default for JsonTableRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for JsonTableRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        if !probe.is_text {
            return None;
        }
        let ext = probe.ext.as_str();
        let fmt = probe.format_id.as_str();
        if matches!(ext, "ipynb" | "jsonl" | "ndjson")
            || matches!(fmt, "ipynb" | "jupyter_notebook" | "jsonl" | "ndjson")
        {
            return None;
        }
        if matches!(ext, "json" | "geojson" | "gbrjob" | "kicad_pro")
            || matches!(fmt, "json" | "geojson" | "gbrjob" | "kicad_pro")
            || probe.declared_mime == "application/json"
            || probe.declared_mime == "application/geo+json"
        {
            return Some(84);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (text, truncated) = input.read_text_capped(MAX_STRUCTURED_BYTES)?;
        if truncated {
            return Err("JSON file exceeds the table projection size limit.".into());
        }
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("Invalid JSON: {e}"))?;

        let mut datasets: Vec<data_view::Dataset> = Vec::new();
        // Bonus: unpack GeoJSON FeatureCollection properties cleanly into columns.
        if let Some(features) = value.get("features").and_then(|v| v.as_array()) {
            if !features.is_empty()
                && features.iter().all(|f| {
                    f.get("type").and_then(|t| t.as_str()) == Some("Feature")
                        && f.get("properties").is_some()
                })
            {
                let max_prop_cols = MAX_GEOJSON_COLS.saturating_sub(2);
                let mut prop_keys: BTreeSet<String> = BTreeSet::new();
                let mut cols_truncated = false;
                for f in features {
                    if let Some(props) = f.get("properties").and_then(|v| v.as_object()) {
                        for k in props.keys() {
                            if prop_keys.contains(k) {
                                continue;
                            }
                            if prop_keys.len() < max_prop_cols {
                                prop_keys.insert(k.clone());
                            } else {
                                cols_truncated = true;
                            }
                        }
                    }
                }
                let shown_cols = 2 + prop_keys.len();
                let max_rows = (MAX_GEOJSON_CELLS / shown_cols.max(1))
                    .max(1)
                    .min(features.len());
                let rows_truncated = max_rows < features.len();
                let mut header = vec!["id".to_owned(), "geometry".to_owned()];
                header.extend(prop_keys.iter().cloned());
                let mut rows = Vec::with_capacity(max_rows + 1);
                rows.push(header);
                for (idx, f) in features.iter().take(max_rows).enumerate() {
                    let id_str = f
                        .get("id")
                        .map(json_scalar_cell)
                        .unwrap_or_else(|| (idx + 1).to_string());
                    let geom_str = f
                        .get("geometry")
                        .and_then(|g| g.get("type"))
                        .and_then(|t| t.as_str())
                        .unwrap_or("—")
                        .to_owned();
                    let props = f.get("properties").and_then(|v| v.as_object());
                    let mut row = Vec::with_capacity(shown_cols);
                    row.push(id_str);
                    row.push(geom_str);
                    for k in &prop_keys {
                        let cell = props
                            .and_then(|m| m.get(k))
                            .map(json_scalar_cell)
                            .unwrap_or_default();
                        row.push(cell);
                    }
                    rows.push(row);
                }
                let truncation = (cols_truncated || rows_truncated).then_some(
                    data_view::DatasetTruncation {
                        cols_truncated,
                        rows_truncated,
                        shown_rows: max_rows,
                        total_rows: features.len(),
                        shown_cols,
                        total_cols: None,
                    },
                );
                datasets.push(data_view::Dataset {
                    pointer: "/features (properties)".to_owned(),
                    rows,
                    header: Some(true),
                    truncation,
                });
            }
        }

        let discovered = data_view::json_datasets(&value);
        // Prioritize root array of objects and top-level array-of-objects fields first,
        // moving datasets without deep-cloning their row matrices.
        let is_top_level_ptr = |ptr: &str| ptr.is_empty() || ptr.matches('/').count() == 1;
        let (top_level, nested): (Vec<_>, Vec<_>) = discovered
            .into_iter()
            .partition(|d| is_top_level_ptr(&d.pointer));
        datasets.extend(top_level);
        datasets.extend(nested);

        if datasets.is_empty() {
            return Err("JSON document contains no array of objects or tabular dataset.".into());
        }
        let dataset_count = datasets.len();
        let mut dataset_chips: Vec<Vec<MetadataChip>> = Vec::with_capacity(dataset_count);
        let mut dataset_combo_labels: Vec<String> = Vec::with_capacity(dataset_count);
        for ds in &datasets {
            let hdr = usize::from(ds.header.unwrap_or(true)).min(ds.rows.len());
            let data_rows = ds.rows.len().saturating_sub(hdr);
            let cols = ds.rows.iter().map(Vec::len).max().unwrap_or(0);
            let mut chips = vec![
                MetadataChip::plain(counted(data_rows, "row", "rows")),
                MetadataChip::plain(counted(cols, "col", "cols")),
            ];
            if dataset_count > 1 {
                chips.push(MetadataChip::plain(counted(
                    dataset_count,
                    "dataset",
                    "datasets",
                )));
            }
            if let Some(trunc) = &ds.truncation {
                let lbl = trunc.chip_label();
                if !lbl.is_empty() {
                    chips.push(MetadataChip::tinted(lbl, chrome_kit::AMBER_TONE));
                }
            }
            dataset_chips.push(chips);
            let name = if ds.pointer.is_empty() {
                "Root"
            } else {
                ds.pointer.as_str()
            };
            dataset_combo_labels.push(format!("{name} ({})", format_count(data_rows)));
        }
        let table = data_view::TableView::with_header(datasets[0].header);
        Ok(Box::new(JsonTableView {
            datasets,
            dataset_chips,
            dataset_combo_labels,
            active: 0,
            table,
            search: String::new(),
            hosted_chrome: false,
        }))
    }
}

struct JsonTableView {
    datasets: Vec<data_view::Dataset>,
    dataset_chips: Vec<Vec<MetadataChip>>,
    dataset_combo_labels: Vec<String>,
    active: usize,
    table: data_view::TableView,
    search: String,
    hosted_chrome: bool,
}

impl RenderedView for JsonTableView {
    fn renderer_id(&self) -> &str {
        "builtin.json_table"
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
                self.search = q.clone();
                self.table.set_filter(q);
            }
            ViewCommand::Copy => {
                if let Some(ds) = self.datasets.get(self.active) {
                    ctx.copy_text(rows_to_tsv(&ds.rows));
                }
            }
            ViewCommand::ResetZoom | ViewCommand::ToggleWrap => {}
        }
    }

    fn find_next(&mut self) {
        if let Some(ds) = self.datasets.get(self.active) {
            self.table.find_next(&ds.rows);
        }
    }

    fn find_prev(&mut self) {
        if let Some(ds) = self.datasets.get(self.active) {
            self.table.find_prev(&ds.rows);
        }
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        self.datasets
            .get(self.active)
            .and_then(|ds| self.table.filter_match_count(&ds.rows))
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
        self.table.set_hosted_chrome(hosted);
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        self.dataset_chips[self.active].clone()
    }

    fn truncation_notice(&self) -> Option<String> {
        self.datasets
            .get(self.active)
            .and_then(|ds| ds.truncation.as_ref())
            .map(data_view::DatasetTruncation::summary)
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        let p = theme::palette(ui);
        if !shell::shell_truncation_banner_active(ui.ctx()) {
            if let Some(msg) = self.truncation_notice() {
                chrome_kit::amber_notice_banner(ui, &msg);
            }
        }
        if self.datasets.len() > 1 {
            let safe = shell::hud_safe_zones(ui.ctx());
            let bar_w = ui.available_width().max(1.0_f32);
            let combo_w = 240.0_f32.min((bar_w - 150.0_f32).max(96.0_f32));
            let mut next = self.active;
            hairline_bar_26(
                ui,
                |ui| {
                    ui.label(
                        RichText::new("Dataset")
                            .size(11.5_f32)
                            .color(p.muted),
                    );
                    egui::ComboBox::from_id_salt("json-table-dataset")
                        .width(combo_w)
                        .truncate()
                        .selected_text(
                            RichText::new(&self.dataset_combo_labels[self.active]).size(11.5_f32),
                        )
                        .show_ui(ui, |ui| {
                            for (i, label) in self.dataset_combo_labels.iter().enumerate() {
                                ui.selectable_value(&mut next, i, label.as_str());
                            }
                        });
                },
                |ui| {
                    if !self.hosted_chrome && safe.top_right_inset <= 0.0_f32 {
                        ui.label(
                            RichText::new(format!(
                                "{} / {}",
                                format_count(self.active + 1),
                                counted(self.datasets.len(), "dataset", "datasets")
                            ))
                            .monospace()
                            .size(11.0_f32)
                            .color(p.muted),
                        );
                    }
                },
            );
            if next != self.active {
                self.active = next;
                self.table = data_view::TableView::with_header(self.datasets[next].header);
                self.table.set_hosted_chrome(self.hosted_chrome);
                if !self.search.is_empty() {
                    self.table.set_filter(self.search.clone());
                }
            }
        }
        self.table.ui(ui, &self.datasets[self.active].rows);
    }
}
