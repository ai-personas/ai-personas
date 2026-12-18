//! In-place reading of a verified Markdown file. Never resolve a document
//! path against a filesystem or against a different edition of the package.
use super::preview::hairline_action_btn;
use crate::desktop::{design, document, theme};
use eframe::egui::{self, RichText, Ui};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::{
    collections::BTreeMap,
    ops::Range,
    path::{Path, PathBuf},
};

pub(super) const LIMIT: usize = 64 * 1024;
type Paths = BTreeMap<PathBuf, String>;
struct Section {
    start: usize,
    title: String,
}
pub(super) struct Document {
    text: String,
    bom: usize, // offset in the original UTF-8 source; never dropped from Copy
    sections: Vec<Section>,
    named: Vec<(String, String)>, // logical path and exact reference, in mention order
    mentions: BTreeMap<usize, usize>, // parser offset (without BOM) -> index into named
}

// For ordinary Markdown links use the containing document's directory. An
// inline code span can also spell a full package path. Never guess between two
// such readings, match by basename, or search a different package or a ZIP.
fn target<'a>(
    paths: &'a Paths,
    document: &str,
    token: &str,
    code: bool,
) -> Option<(&'a PathBuf, &'a String)> {
    if token.is_empty()
        || token.len() > 4096
        || token.contains([':', '\\', '?', '#'])
        || token.chars().any(char::is_control)
        || (!code && token.contains('%'))
    {
        return None;
    }
    if token.ends_with("/.") || token.ends_with("/..") || token == "." || token == ".." {
        return None;
    }
    let literal = code && !token.split('/').any(|s| matches!(s, "." | ".."));
    let root = literal
        .then(|| paths.get_key_value(Path::new(token)))
        .flatten();
    let mut dir = document.split('/').collect::<Vec<_>>();
    dir.pop();
    for part in token.split('/') {
        match part {
            "" => return None,
            "." => (),
            ".." => {
                dir.pop()?;
            }
            _ => dir.push(part),
        }
    }
    let relative = paths.get_key_value(Path::new(&dir.join("/")));
    match (root, relative) {
        (Some(a), Some(b)) if a.0 != b.0 => None,
        (Some(a), _) | (_, Some(a)) if a.0 != Path::new(document) => Some(a),
        _ => None,
    }
}

impl Document {
    pub(super) fn read(bytes: &[u8], path: &str, paths: Option<&Paths>) -> Option<Self> {
        if bytes.len() > LIMIT || bytes.contains(&0) {
            return None;
        }
        let text = std::str::from_utf8(bytes).ok()?;
        let markdown = text.strip_prefix('\u{feff}').unwrap_or(text);
        let bom = text.len() - markdown.len();
        let mut sections = vec![Section {
            start: 0,
            title: "Opening text".into(),
        }];
        let mut depth = 0;
        let mut heading: Option<(usize, String)> = None;
        let mut section_has_heading = false;
        let mut section_has_body = false;
        let mut inside_link = 0;
        let mut named = Vec::new();
        let mut seen = BTreeMap::new();
        let mut mentions = BTreeMap::new();
        let mut mention = |offset, word: &str, code| {
            if let Some((p, r)) = paths.and_then(|m| target(m, path, word, code)) {
                let index = *seen.entry(r).or_insert_with(|| {
                    named.push((p.to_string_lossy().into_owned(), r.clone()));
                    named.len() - 1
                });
                mentions.insert(offset, index);
            }
        };
        for (i, (event, span)) in Parser::new_ext(
            markdown,
            Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
        )
        .into_offset_iter()
        .enumerate()
        {
            if i >= 16_384 {
                return None;
            }
            match event {
                Event::Start(tag) => {
                    match tag {
                        Tag::Heading { .. } if depth == 0 => {
                            heading = Some((span.start + bom, String::new()))
                        }
                        Tag::Link { dest_url, .. } => {
                            if heading.is_none() {
                                section_has_body = true;
                            }
                            if inside_link == 0 {
                                mention(span.start, &dest_url, false);
                            }
                            inside_link += 1;
                        }
                        Tag::Image { .. } => {
                            if heading.is_none() {
                                section_has_body = true;
                            }
                            inside_link += 1;
                        }
                        _ => {
                            if heading.is_none() {
                                section_has_body = true;
                            }
                        }
                    }
                    depth += 1;
                }
                Event::End(tag) => {
                    depth -= 1;
                    if matches!(tag, TagEnd::Link | TagEnd::Image) {
                        inside_link -= 1;
                    }
                    if depth == 0 && matches!(tag, TagEnd::Heading(_)) {
                        if let Some((at, title)) = heading.take() {
                            let title = if title.trim().is_empty() {
                                "Untitled section".into()
                            } else {
                                title
                            };
                            if sections.len() == 1
                                && !section_has_heading
                                && !section_has_body
                                && text[..at].trim_start_matches('\u{feff}').trim().is_empty()
                            {
                                sections[0].title = title;
                                section_has_heading = true;
                            } else if section_has_heading && !section_has_body {
                                // Merge heading-only sections (e.g. an H1 cover title followed
                                // immediately by an H2) into the first body section so `By section`
                                // never displays a bare heading over an empty dark void.
                                if let Some(last) = sections.last_mut() {
                                    if last.title == "Untitled section" {
                                        last.title = title;
                                    } else if title != "Untitled section"
                                        && !last.title.contains(" — ")
                                        && last.title.chars().count() + title.chars().count() <= 80
                                    {
                                        last.title.push_str(" — ");
                                        last.title.push_str(&title);
                                    }
                                }
                            } else if sections.len() == 1
                                && !section_has_heading
                                && !section_has_body
                            {
                                sections[0].title = title;
                                section_has_heading = true;
                            } else {
                                if sections.len() == 256 {
                                    return None;
                                }
                                sections.push(Section { start: at, title });
                                section_has_heading = true;
                                section_has_body = false;
                            }
                        }
                    }
                }
                Event::Code(word) => {
                    if inside_link == 0 {
                        mention(span.start, &word, true);
                    }
                    if let Some((_, name)) = &mut heading {
                        name.push_str(&word);
                    } else {
                        section_has_body = true;
                    }
                }
                Event::Text(word) => {
                    if let Some((_, name)) = &mut heading {
                        name.push_str(&word);
                    } else if !word.trim().is_empty() {
                        section_has_body = true;
                    }
                }
                Event::Html(raw) | Event::InlineHtml(raw) => {
                    if heading.is_none() && !raw.trim().is_empty() {
                        section_has_body = true;
                    }
                }
                Event::SoftBreak | Event::HardBreak => {
                    if let Some((_, name)) = &mut heading {
                        name.push(' ');
                    }
                }
                _ => (),
            }
        }
        Some(Self {
            text: text.into(),
            bom,
            sections,
            named,
            mentions,
        })
    }
    fn range(&self, n: usize) -> Range<usize> {
        self.sections[n].start
            ..self
                .sections
                .get(n + 1)
                .map_or(self.text.len(), |s| s.start)
    }

    fn state_id(ui: &Ui, key: (&str, &str, &str)) -> egui::Id {
        // Remember the reading position on this exact file, including when
        // another revision has the same path. It is not a permission to read.
        egui::Id::new(("issued-markdown", ui.ctx().viewport_id(), key))
    }

    /// Compact right-side controls rendered inside `preview.rs`'s single `view_bar`
    /// (`egui::Sides` right side lays out right-to-left).
    pub(super) fn show_bar_controls(
        &self,
        ui: &mut Ui,
        key: (&str, &str, &str),
        source: bool,
    ) -> Option<(String, String)> {
        let id = Self::state_id(ui, key);
        let (mut n, mut full_doc, mut wrap) = ui
            .data(|d| d.get_temp::<(usize, bool, bool)>(id))
            .unwrap_or((0, true, true));
        let count = self.sections.len();
        n = n.min(count.saturating_sub(1));
        let continuous = count <= 1 || full_doc;
        let mut follow = None;
        let p = theme::palette(ui);

        // Right-to-left order: Copy (rightmost), Wrap (when source), Files, § switcher, Full, By section.
        let copy_tip = if continuous {
            "Copy full raw Markdown source"
        } else {
            "Copy raw Markdown for the current section"
        };
        if hairline_action_btn(ui, "Copy", false, copy_tip) {
            let section = if continuous {
                0..self.text.len()
            } else {
                self.range(n)
            };
            ui.ctx().copy_text(self.text[section].into());
        }

        if source
            && hairline_action_btn(ui, "Wrap", wrap, "Toggle soft line wrapping")
        {
            wrap = !wrap;
        }

        if !self.named.is_empty() {
            let files_btn = ui.menu_button(
                RichText::new(format!("Files ({}) ▾", self.named.len()))
                    .size(11.5_f32)
                    .color(p.muted),
                |ui| {
                    ui.set_max_width(
                        (ui.ctx().content_rect().width() - 42.0_f32).clamp(180.0_f32, 520.0_f32),
                    );
                    ui.small("Open a listed path in this edition. Its bytes are checked on open.");
                    ui.add_space(2.0_f32);
                    egui::ScrollArea::vertical()
                        .id_salt(id.with("files-menu-scroll"))
                        .max_height(
                            (ui.ctx().content_rect().height() * 0.45_f32).clamp(140.0_f32, 340.0_f32),
                        )
                        .show(ui, |ui| {
                            for (path, file) in &self.named {
                                if ui
                                    .add(egui::Button::selectable(false, path).wrap())
                                    .on_hover_text(file)
                                    .clicked()
                                {
                                    follow = Some((path.clone(), file.clone()));
                                    ui.close();
                                }
                            }
                        });
                },
            );
            files_btn
                .response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Files named in this document");
        }

        if count > 1 {
            if !full_doc {
                let dark = ui.visuals().dark_mode;
                let sec_fill = p
                    .panel
                    .lerp_to_gamma(theme::BLUE, if dark { 0.16_f32 } else { 0.09_f32 });
                let sec_ink = p.ink_on(theme::BLUE, sec_fill);
                let sec_menu = ui.menu_button(
                    design::mono_bold(format!("§ {}/{count} ▾", n + 1), 11.0_f32).color(sec_ink),
                    |ui| {
                        ui.set_max_width(
                            (ui.ctx().content_rect().width() - 42.0_f32)
                                .clamp(200.0_f32, 540.0_f32),
                        );
                        egui::ScrollArea::vertical()
                            .id_salt(id.with("sections-menu-scroll"))
                            .max_height(
                                (ui.ctx().content_rect().height() * 0.48_f32)
                                    .clamp(140.0_f32, 360.0_f32),
                            )
                            .show(ui, |ui| {
                                for (i, section_item) in self.sections.iter().enumerate() {
                                    if ui
                                        .add(
                                            egui::Button::selectable(
                                                n == i,
                                                format!("{} · {}", i + 1, section_item.title),
                                            )
                                            .wrap(),
                                        )
                                        .clicked()
                                    {
                                        n = i;
                                        ui.close();
                                    }
                                }
                            });
                    },
                );
                sec_menu
                    .response
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!(
                        "Section {}/{count} · {}\nClick to jump to another section",
                        n + 1,
                        self.sections[n].title
                    ));
            } else {
                let dark = ui.visuals().dark_mode;
                let sec_fill = p
                    .panel
                    .lerp_to_gamma(theme::BLUE, if dark { 0.16_f32 } else { 0.09_f32 });
                let sec_ink = p.ink_on(theme::BLUE, sec_fill);
                ui.label(
                    RichText::new(format!("§ {count}"))
                        .monospace()
                        .size(10.5_f32)
                        .color(sec_ink),
                )
                .on_hover_text(format!("{count} sections in full document"));
            }

            if hairline_action_btn(ui, "Full", full_doc, "Show full continuous document") {
                full_doc = true;
            }
            if hairline_action_btn(ui, "By section", !full_doc, "Read one section at a time") {
                full_doc = false;
            }
        }

        ui.data_mut(|d| d.insert_temp(id, (n, full_doc, wrap)));
        follow
    }

    pub(super) fn show(
        &self,
        ui: &mut Ui,
        key: (&str, &str, &str),
        source: bool,
        stage_height: Option<f32>,
    ) -> Option<(String, String)> {
        let id = Self::state_id(ui, key);
        let (mut n, full_doc, wrap) = ui
            .data(|d| d.get_temp::<(usize, bool, bool)>(id))
            .unwrap_or((0, true, true));
        let count = self.sections.len();
        n = n.min(count.saturating_sub(1));
        let continuous = count <= 1 || full_doc;
        let mut follow = None;
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;

        let section = if continuous {
            0..self.text.len()
        } else {
            self.range(n)
        };
        let start_line = if section.start == 0 {
            1
        } else {
            self.text[..section.start]
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                + 1
        };
        ui.add_space(4.0_f32);
        let chrome_deduct = if !continuous { 36.0_f32 } else { 10.0_f32 };
        let height = stage_height
            .map(|h| (h - chrome_deduct).clamp(200.0_f32, 920.0_f32))
            .unwrap_or_else(|| {
                (ui.ctx().content_rect().height() * 0.48_f32).clamp(180.0_f32, 520.0_f32)
            });
        let plate_resp = egui::Frame::new()
            .fill(if source { p.field } else { p.canvas })
            .stroke(egui::Stroke::new(1.0_f32, p.border))
            .inner_margin(if source { 0 } else { 10 })
            .corner_radius(6)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if source {
                    let scroll = if wrap {
                        egui::ScrollArea::vertical()
                    } else {
                        egui::ScrollArea::both()
                    };
                    scroll
                        .id_salt(id.with(("src", continuous, n, wrap)))
                        .min_scrolled_height(height)
                        .max_height(height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            if self.text.is_empty() {
                                egui::Frame::NONE.inner_margin(10).show(ui, |ui| {
                                    ui.weak("Empty document");
                                });
                            } else {
                                document::code_view(
                                    ui,
                                    &self.text[section.clone()],
                                    "md",
                                    wrap,
                                    start_line,
                                );
                            }
                        });
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt(id.with(("body", continuous, n)))
                        .min_scrolled_height(height)
                        .max_height(height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            if self.text.is_empty() {
                                ui.weak("Empty document");
                            } else {
                                let picked = document::issued_section(
                                    ui,
                                    &self.text[self.bom..],
                                    section.start.saturating_sub(self.bom)..section.end - self.bom,
                                    document::Files {
                                        names: &self.named,
                                        at: &self.mentions,
                                    },
                                );
                                if let Some(file) = picked.and_then(|i| self.named.get(i)) {
                                    follow = Some(file.clone());
                                }
                            }
                        });
                }
            })
            .response;
        design::specimen_card_chrome(
            ui.painter(),
            plate_resp.rect,
            6.0_f32,
            Some(p.accent),
            p,
            dark,
        );
        if !continuous {
            ui.add_space(3.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                if ui
                    .add_enabled(n > 0, egui::Button::new("← Previous section").small())
                    .clicked()
                {
                    n -= 1;
                }
                if ui
                    .add_enabled(n + 1 < count, egui::Button::new("Next section →").small())
                    .clicked()
                {
                    n += 1;
                }
            });
        }
        ui.data_mut(|d| d.insert_temp(id, (n, full_doc, wrap)));
        follow
    }
}
