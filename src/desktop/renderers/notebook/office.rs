//! First-class `RendererRegistry` wrapper for Office Containers (`builtin.office`).

use crate::desktop::renderers::{
    FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
    RendererDescriptor, RendererGroup, RendererRegistry, ShellAction, ViewCapabilities,
    ViewCommand,
};
use crate::desktop::{data_view, office_view, theme};
use eframe::egui::{self, Ui};
use std::sync::Arc;

const MAX_OFFICE_BYTES: u64 = 64 * 1024 * 1024;

pub fn register(reg: &mut RendererRegistry) {
    reg.register(Arc::new(OfficeRenderer::new()));
}

pub struct OfficeRenderer {
    descriptor: RendererDescriptor,
}

impl OfficeRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.office",
                "Office",
                RendererGroup::Primary,
                92,
                Some(MAX_OFFICE_BYTES),
                true,
                "Passive Office & EPUB reader for spreadsheets (XLSX/XLS/ODS), documents (DOCX/ODT), slide decks (PPTX/ODP), and EPUB books",
            ),
        }
    }
}

impl Default for OfficeRenderer {
    fn default() -> Self {
        Self::new()
    }
}

fn office_extension(probe: &FileProbe) -> Option<&'static str> {
    let candidates = [probe.format_id.as_str(), probe.ext.as_str()];
    for raw in candidates {
        match raw.to_ascii_lowercase().as_str() {
            "xlsx" => return Some("xlsx"),
            "xls" => return Some("xls"),
            "xlsb" => return Some("xlsb"),
            "xlsm" => return Some("xlsm"),
            "xlam" => return Some("xlam"),
            "ods" => return Some("ods"),
            "docx" => return Some("docx"),
            "pptx" => return Some("pptx"),
            "odt" => return Some("odt"),
            "odp" => return Some("odp"),
            "epub" => return Some("epub"),
            _ => {}
        }
    }
    let mime = probe.declared_mime.to_ascii_lowercase();
    if mime.contains("spreadsheetml") {
        Some("xlsx")
    } else if mime == "application/vnd.ms-excel" {
        Some("xls")
    } else if mime.contains("opendocument.spreadsheet") {
        Some("ods")
    } else if mime.contains("wordprocessingml") {
        Some("docx")
    } else if mime.contains("presentationml") {
        Some("pptx")
    } else if mime.contains("opendocument.text") {
        Some("odt")
    } else if mime.contains("opendocument.presentation") {
        Some("odp")
    } else if mime == "application/epub+zip" || mime.contains("epub") {
        Some("epub")
    } else {
        None
    }
}

impl FileRenderer for OfficeRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        office_extension(probe).map(|_| 92)
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let ext = office_extension(&input.probe)
            .ok_or_else(|| "Unsupported Office container format.".to_owned())?;
        let (bytes, truncated) = input.read_bytes_capped(MAX_OFFICE_BYTES)?;
        if truncated {
            return Err("Office file exceeds the 64 MiB preview limit.".into());
        }
        let book = if matches!(ext, "xlsx" | "xls" | "xlsb" | "xlsm" | "xlam" | "ods") {
            office_view::Book::workbook(&bytes)?
        } else {
            office_view::Book::document(&bytes, ext)?
        };
        let mut view = office_view::View::default();
        view.set_hosted_chrome(true);
        let mut table = data_view::TableView::default();
        table.set_hosted_chrome(true);
        Ok(Box::new(OfficeRenderedView { book, view, table }))
    }
}

struct OfficeRenderedView {
    book: office_view::Book,
    view: office_view::View,
    table: data_view::TableView,
}

impl RenderedView for OfficeRenderedView {
    fn renderer_id(&self) -> &str {
        "builtin.office"
    }

    fn label(&self) -> &str {
        self.book.kind
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: true,
            copyable: true,
            zoomable: false,
            wrappable: false,
        }
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.view.set_hosted_chrome(hosted);
        self.table.set_hosted_chrome(hosted);
    }

    fn find_next(&mut self) {
        self.view.find_next();
    }

    fn find_prev(&mut self) {
        self.view.find_prev();
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        self.book.find_match_count(&self.view).map(|count| {
            (
                if count > 0 {
                    (self.view.active_match % count) + 1
                } else {
                    0
                },
                count,
            )
        })
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::Find(query) => {
                self.view.set_search(query.clone());
                self.table.set_filter(query);
            }
            ViewCommand::Copy => {
                if let Some(text) = self.book.active_plain_text(&self.view) {
                    ctx.copy_text(text);
                }
            }
            ViewCommand::ResetZoom | ViewCommand::ToggleWrap => {}
        }
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let count = self.book.page_count();
        let badge_tone = match self.book.kind {
            "Spreadsheet" => theme::GREEN,
            "Slide deck" => theme::ACCENT,
            _ => theme::BLUE,
        };
        let mut chips = vec![MetadataChip::tinted(self.book.format_badge(), badge_tone)];
        match self.book.kind {
            "Spreadsheet" => {
                chips.push(MetadataChip::plain(format!(
                    "{count} {}",
                    if count == 1 { "sheet" } else { "sheets" }
                )));
                if let Some(cap) = self.book.active_caption(&self.view) {
                    chips.push(MetadataChip::plain(cap));
                }
            }
            "Slide deck" => {
                chips.push(MetadataChip::plain(format!(
                    "{count} {}",
                    if count == 1 { "slide" } else { "slides" }
                )));
            }
            _ => {
                if count > 1 {
                    let unit = if self.book.format_badge() == "EPUB" {
                        "chapters"
                    } else {
                        "sections"
                    };
                    chips.push(MetadataChip::plain(format!("{count} {unit}")));
                }
                if let Some((words, tables)) = self.book.document_stats(&self.view) {
                    chips.push(MetadataChip::plain(format!(
                        "{words} {}",
                        if words == 1 { "word" } else { "words" }
                    )));
                    if tables > 0 {
                        chips.push(MetadataChip::plain(format!(
                            "{tables} {}",
                            if tables == 1 { "table" } else { "tables" }
                        )));
                    }
                }
            }
        }
        if self.book.is_truncated() {
            chips.push(MetadataChip::tinted(
                "Truncated",
                crate::desktop::renderers::chrome_kit::AMBER_TONE,
            ));
        }
        let skipped = self.book.skipped_chapters();
        if skipped > 0 {
            chips.push(MetadataChip::tinted(
                format!(
                    "{skipped} {} skipped",
                    if skipped == 1 { "chapter" } else { "chapters" }
                ),
                crate::desktop::renderers::chrome_kit::AMBER_TONE,
            ));
        }
        chips.push(MetadataChip::plain("Passive"));
        chips
    }

    fn truncation_notice(&self) -> Option<String> {
        self.book.truncation_notice()
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        self.book.ui(ui, &mut self.view, &mut self.table);
    }
}
