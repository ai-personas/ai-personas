use super::*;
use crate::desktop::renderers::probe_path;
use ai_personas::neural::{
    self,
    discovery::{self, Catalog, FindText},
};
use serde_json::json;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};

enum Reply {
    Page(Value),
    Excerpt(Value, [usize; 2]),
}

#[derive(Default)]
pub(super) struct Window {
    open: bool,
    document: Option<String>,
    same_content: Option<String>,
    term: String,
    regex: bool,
    history: bool,
    pegboard_only: bool,
    nearby: usize,
    offset: usize,
    pending: Option<Receiver<Result<Reply, String>>>,
    report: Option<Value>,
    excerpt: Option<(Value, [usize; 2])>,
    error: Option<String>,
}

impl Window {
    pub(super) fn catalogue(&mut self, term: String) {
        *self = Self {
            open: true,
            term,
            ..Default::default()
        };
    }

    pub(super) fn registrations(&mut self, ctx: &egui::Context, root: &Path, reference: String) {
        *self = Self {
            open: true,
            history: true,
            same_content: Some(reference),
            ..Default::default()
        };
        self.search(ctx, root);
    }

    pub(super) fn document(&mut self, reference: String) {
        *self = Self {
            open: true,
            document: Some(reference),
            ..Default::default()
        };
    }

    fn clear(&mut self) {
        self.offset = 0;
        self.report = None;
        self.excerpt = None;
        self.error = None;
        self.pending = None;
    }

    fn worker(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        action: impl FnOnce(&rusqlite::Connection) -> neural::Result<Reply> + Send + 'static,
    ) {
        let (sender, receiver) = mpsc::channel();
        self.pending = Some(receiver);
        self.error = None;
        let root = root.to_path_buf();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let answer = data::open(&root)
                .and_then(|db| action(&db))
                .map_err(|e| e.to_string());
            let _ = sender.send(answer);
            ctx.request_repaint();
        });
    }

    fn search(&mut self, ctx: &egui::Context, root: &Path) {
        let query = self.term.clone();
        let regex = self.regex;
        let offset = self.offset;
        self.nearby = self.nearby.min(10);
        self.excerpt = None;
        self.report = None;
        if let Some(reference) = self.document.clone() {
            let find = FindText {
                reference,
                query,
                regex,
                offset,
                page_size: 20,
                case_sensitive: false,
                excerpts: false,
                before: self.nearby,
                after: self.nearby,
            };
            self.worker(ctx, root, move |db| {
                Ok(Reply::Page(discovery::find(db, None, &find)?))
            });
        } else {
            let catalog = Catalog {
                query,
                regex,
                offset,
                page_size: 20,
                history: self.history,
                author: None,
                same_content: self.same_content.clone(),
                work: None,
                pegboard_only: self.pegboard_only,
            };
            self.worker(ctx, root, move |db| {
                Ok(Reply::Page(discovery::catalog(db, &catalog)?))
            });
        }
    }

    fn poll(&mut self) {
        let Some(receiver) = &self.pending else {
            return;
        };
        let reply = match receiver.try_recv() {
            Ok(answer) => answer,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("Library search worker closed".to_owned()),
        };
        self.pending = None;
        match reply {
            Ok(Reply::Page(report)) => self.report = Some(report),
            Ok(Reply::Excerpt(text, range)) => self.excerpt = Some((text, range)),
            Err(reason) => self.error = Some(reason),
        }
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, root: &Path) -> Option<String> {
        if !self.open {
            return None;
        }
        self.poll();
        let mut open = true;
        let mut open_reference = None;
        let title = if self.document.is_some() {
            "Find in this version"
        } else if self.same_content.is_some() {
            "Registrations with matching content"
        } else {
            "Search retained library"
        };

        design::modal_sheet(
            ctx,
            &mut open,
            design::ModalSheetSpec::new("neural-library-search", title)
                .accent(theme::ACCENT)
                .default_size(egui::vec2(660.0_f32, 540.0_f32))
                .min_size(egui::vec2(300.0_f32, 220.0_f32))
                .escape_while_typing(true),
            |ui| {
                let p = theme::palette(ui);

                if let Some(reference) = self.document.as_ref().or(self.same_content.as_ref()) {
                    ui.label(
                        RichText::new(reference)
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted),
                    );
                    ui.add_space(4.0_f32);
                }

                let has_query = !self.term.trim().is_empty();
                let can_submit = self.document.is_none() || has_query;
                let edit_id = ui.id().with("library-search-query");
                let edit_focused = ui.memory(|m| m.has_focus(edit_id));

                let (edit_changed, submit) = ui
                    .horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        let mut changed = false;
                        let mut enter = false;
                        let field_w = (ui.available_width() - 92.0_f32).max(110.0_f32);
                        egui::Frame::new()
                            .fill(p.field)
                            .stroke(Stroke::new(
                                if edit_focused { 1.2_f32 } else { 1.0_f32 },
                                if edit_focused { p.accent } else { p.border },
                            ))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                ui.set_width((field_w - 18.0_f32).max(80.0_f32));
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    let (icon_rect, _) = ui.allocate_exact_size(
                                        egui::vec2(13.0_f32, 13.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    theme::paint_icon(
                                        ui.painter(),
                                        icon_rect,
                                        Icon::Search,
                                        if edit_focused { p.accent } else { p.muted },
                                    );
                                    let clear_w = if self.term.is_empty() { 0.0_f32 } else { 22.0_f32 };
                                    let text_w = (ui.available_width() - clear_w).max(40.0_f32);
                                    let edit = ui.add(
                                        egui::TextEdit::singleline(&mut self.term)
                                            .id(edit_id)
                                            .frame(false)
                                            .hint_text(if self.document.is_some() {
                                                "Text or pattern…"
                                            } else {
                                                "Name, cue, qualification or pegboard…"
                                            })
                                            .desired_width(text_w),
                                    );
                                    changed = edit.changed();
                                    // Guard Enter on non-empty query.
                                    enter = !self.term.trim().is_empty()
                                        && edit.lost_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                    if !self.term.is_empty() {
                                        let (clear_rect, clear_resp) = ui.allocate_exact_size(
                                            egui::vec2(18.0_f32, 18.0_f32),
                                            egui::Sense::click(),
                                        );
                                        let clear_resp = clear_resp
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text("Clear search");
                                        if clear_resp.hovered() || clear_resp.has_focus() {
                                            ui.painter().rect_filled(clear_rect, 4.0_f32, p.hover);
                                        }
                                        theme::paint_icon(
                                            ui.painter(),
                                            clear_rect.shrink(4.0_f32),
                                            Icon::Close,
                                            if clear_resp.hovered() { p.text } else { p.muted },
                                        );
                                        if clear_resp.clicked() {
                                            self.term.clear();
                                            changed = true;
                                            ui.memory_mut(|m| m.request_focus(edit_id));
                                        }
                                    }
                                });
                            });
                        let submit_clicked = ui
                            .add_enabled(can_submit, theme::primary("Search"))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked();
                        (changed, submit_clicked || enter)
                    })
                    .inner;

                ui.add_space(4.0_f32);
                let options_changed = ui
                    .horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0_f32;
                        let pattern = ui.checkbox(&mut self.regex, "Regular expression").changed();
                        let scope = if self.document.is_some() {
                            ui.label(RichText::new("Surrounding lines").color(p.muted));
                            ui.add(egui::DragValue::new(&mut self.nearby).range(0..=10))
                                .changed()
                        } else {
                            let hist = ui
                                .checkbox(&mut self.history, "Include earlier revisions")
                                .changed();
                            let peg = ui
                                .checkbox(&mut self.pegboard_only, "Community Pegboard only")
                                .changed();
                            hist || peg
                        };
                        pattern || scope
                    })
                    .inner;

                if edit_changed {
                    self.clear();
                }
                let has_query_now = !self.term.trim().is_empty();
                let can_submit_now = self.document.is_none() || has_query_now;
                if submit && can_submit_now {
                    self.offset = 0;
                    self.search(ctx, root);
                } else if options_changed {
                    let should_rerun = can_submit_now
                        && (self.report.is_some()
                            || self.error.is_some()
                            || self.pending.is_some()
                            || self.same_content.is_some()
                            || self.pegboard_only
                            || has_query_now);
                    if should_rerun {
                        self.offset = 0;
                        self.search(ctx, root);
                    } else {
                        self.clear();
                    }
                }

                if self.pending.is_some() {
                    ui.add_space(6.0_f32);
                    ui.horizontal(|ui| {
                        design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                        ui.label(RichText::new("Searching retained library…").color(p.muted));
                    });
                }

                if let Some(reason) = &self.error {
                    ui.add_space(6.0_f32);
                    let err_fill = p.wash(theme::CORAL);
                    let err_ink = p.ink_on(theme::CORAL, err_fill);
                    egui::Frame::new()
                        .fill(err_fill)
                        .stroke(Stroke::new(1.0_f32, p.border_for(theme::CORAL)))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(reason).size(theme::SMALL_TEXT).color(err_ink),
                                )
                                .wrap(),
                            );
                        });
                }

                if let Some((text, range)) = &self.excerpt {
                    let base = text["range"][0].as_u64().unwrap_or(0) as usize;
                    if let Some(raw) = text["text"].as_str() {
                        ui.add_space(6.0_f32);
                        let excerpt_resp = egui::Frame::new()
                            .fill(p.field)
                            .stroke(Stroke::new(1.0_f32, p.border))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    ui.label(
                                        design::mono_bold(
                                            format!("Bytes {}–{}", base, text["range"][1]),
                                            11.5_f32,
                                        )
                                        .color(p.text),
                                    );
                                    if ui
                                        .small_button("Copy selection")
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Copy excerpt text")
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(raw.to_owned());
                                    }
                                    if ui
                                        .small_button("Copy ref")
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Copy exact byte-range citation JSON")
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(
                                            json!({
                                                "reference": text["reference"],
                                                "start": base,
                                                "end": text["range"][1]
                                            })
                                            .to_string(),
                                        );
                                    }
                                });
                                ui.add_space(4.0_f32);
                                let (a, b) = (
                                    range[0].saturating_sub(base),
                                    range[1].saturating_sub(base),
                                );
                                let mut job = egui::text::LayoutJob::default();
                                let format = egui::TextFormat {
                                    font_id: egui::FontId::monospace(13.0_f32),
                                    color: p.ink_on(p.text, p.field),
                                    ..Default::default()
                                };
                                if let (Some(before), Some(hit), Some(after)) =
                                    (raw.get(..a), raw.get(a..b), raw.get(b..))
                                {
                                    job.append(before, 0.0_f32, format.clone());
                                    job.append(
                                        hit,
                                        0.0_f32,
                                        egui::TextFormat {
                                            background: p.selection,
                                            color: p.ink_on(p.text, p.selection),
                                            ..format.clone()
                                        },
                                    );
                                    job.append(after, 0.0_f32, format);
                                } else {
                                    job.append(raw, 0.0_f32, format);
                                }
                                egui::ScrollArea::vertical()
                                    .id_salt("found-text")
                                    .max_height(132.0_f32)
                                    .show(ui, |ui| {
                                        ui.add(egui::Label::new(job).wrap().selectable(true));
                                    });
                            })
                            .response;
                        design::specimen_card_chrome(
                            ui.painter(),
                            excerpt_resp.rect,
                            6.0_f32,
                            None,
                            p,
                            p.dark,
                        );
                    }
                }

                let Some(report) = &self.report else {
                    return;
                };
                if report["searchable"] == false {
                    ui.add_space(6.0_f32);
                    ui.label(RichText::new(s(report, "reason")).color(p.muted));
                    return;
                }
                let total = report["total"].as_u64().unwrap_or(0);
                let items = report["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                ui.add_space(6.0_f32);
                design::divider_h(ui);
                ui.add_space(4.0_f32);
                let matches = counted(total, "match", "matches");
                let range_text = if items.is_empty() {
                    matches
                } else {
                    format!(
                        "{}–{} of {matches}",
                        number((self.offset + 1) as u64),
                        number((self.offset + items.len()) as u64)
                    )
                };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0_f32;
                    ui.label(
                        RichText::new(&range_text)
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted),
                    );
                    if self.document.is_none() {
                        if let Some(scanned) = report["scanned_revisions"].as_u64() {
                            ui.label(
                                RichText::new(format!(
                                    "Scanned {} · metadata leads only (bodies not loaded)",
                                    counted(scanned, "revision", "revisions"),
                                ))
                                .monospace()
                                .size(11.0_f32)
                                .color(p.muted),
                            );
                        }
                    }
                });
                ui.add_space(4.0_f32);

                let mut next = None;
                let mut read = None;
                let mut find = None;
                let list_h = (ui.available_height() - 36.0_f32).clamp(160.0_f32, 340.0_f32);

                if items.is_empty() {
                    design::state_card(
                        ui,
                        design::StateKind::Empty,
                        "No matches found",
                        "Try broadening your search terms or enabling earlier revisions.",
                        |_| {},
                    );
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("search-hits")
                        .max_height(list_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for (i, item) in items.iter().enumerate() {
                                ui.push_id(i, |ui| {
                                    let card_resp = egui::Frame::new()
                                        .fill(p.panel)
                                        .stroke(Stroke::new(0.85_f32, p.border))
                                        .corner_radius(6)
                                        .inner_margin(egui::Margin::symmetric(10, 7))
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width());
                                            if self.document.is_some() {
                                                let line = &item["match_lines"];
                                                let range = &item["match_bytes"];
                                                let selection = &item["selection"];
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 8.0_f32;
                                                    ui.label(
                                                        design::semibold(
                                                            if line[0] == line[1] {
                                                                format!("Line {}", line[0])
                                                            } else {
                                                                format!(
                                                                    "Lines {}–{}",
                                                                    line[0], line[1]
                                                                )
                                                            },
                                                            13.5_f32,
                                                        )
                                                        .color(p.text),
                                                    );
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "bytes {}–{}",
                                                            range[0], range[1]
                                                        ))
                                                        .monospace()
                                                        .size(11.0_f32)
                                                        .color(p.muted),
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            if ui
                                                                .small_button("Read excerpt ↗")
                                                                .on_hover_cursor(
                                                                    egui::CursorIcon::PointingHand,
                                                                )
                                                                .clicked()
                                                            {
                                                                read = Some((
                                                                    selection.clone(),
                                                                    range.clone(),
                                                                ));
                                                            }
                                                        },
                                                    );
                                                });
                                            } else {
                                                let path = s(item, "path");
                                                let media = s(item, "media");
                                                let probed = probe_path(
                                                    path,
                                                    (!media.is_empty()).then_some(media),
                                                );
                                                let reference = s(item, "reference");
                                                let pegboard = item["pegboard"].as_object();
                                                let active_warnings = item["active_warnings"]
                                                    .as_array()
                                                    .map(Vec::as_slice)
                                                    .unwrap_or_default();
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        egui::vec2(6.0_f32, 3.0_f32);
                                                    design::pill_tag(
                                                        ui,
                                                        probed.tag,
                                                        probed.color,
                                                        true,
                                                        false,
                                                    );
                                                    if pegboard.is_some() {
                                                        design::pill_tag(
                                                            ui,
                                                            "Pegboard",
                                                            TEAL,
                                                            false,
                                                            true,
                                                        );
                                                    }
                                                    ui.label(
                                                        design::semibold(path, 13.5_f32)
                                                            .color(p.text),
                                                    );
                                                    if !active_warnings.is_empty() {
                                                        let warn_label = format!(
                                                            "Active warning ({})",
                                                            active_warnings.len()
                                                        );
                                                        design::pill_tag(
                                                            ui,
                                                            &warn_label,
                                                            theme::CORAL,
                                                            false,
                                                            true,
                                                        );
                                                    }
                                                    if item["retired"] == true {
                                                        design::pill_tag(
                                                            ui,
                                                            "Retired",
                                                            p.muted,
                                                            false,
                                                            false,
                                                        );
                                                    }
                                                });
                                                if !active_warnings.is_empty() {
                                                    let preview = active_warnings
                                                        .first()
                                                        .and_then(|w| w["text"].as_str())
                                                        .unwrap_or("");
                                                    if !preview.is_empty() {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(format!(
                                                                    "Active warning: {}",
                                                                    excerpt(preview, 140)
                                                                ))
                                                                .size(11.5_f32)
                                                                .color(p.ink(theme::CORAL)),
                                                            )
                                                            .wrap(),
                                                        );
                                                    }
                                                }
                                                if let Some(peg) = pegboard {
                                                    let join_list = |key: &str| -> Option<String> {
                                                        let vals: Vec<&str> = peg
                                                            .get(key)
                                                            .and_then(Value::as_array)
                                                            .into_iter()
                                                            .flatten()
                                                            .filter_map(Value::as_str)
                                                            .map(str::trim)
                                                            .filter(|v| !v.is_empty())
                                                            .collect();
                                                        (!vals.is_empty()).then(|| vals.join(", "))
                                                    };
                                                    if let Some(purpose) = peg
                                                        .get("purpose")
                                                        .and_then(Value::as_str)
                                                        .map(str::trim)
                                                        .filter(|v| !v.is_empty())
                                                    {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(format!(
                                                                    "Purpose: {purpose}"
                                                                ))
                                                                .size(11.5_f32)
                                                                .color(p.text),
                                                            )
                                                            .wrap(),
                                                        );
                                                    }
                                                    if let Some(deps) = join_list("dependencies") {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(format!(
                                                                    "Dependencies: {deps}"
                                                                ))
                                                                .size(11.0_f32)
                                                                .color(p.muted),
                                                            )
                                                            .wrap(),
                                                        );
                                                    }
                                                    if let Some(limits) = join_list("failure_limits") {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(format!(
                                                                    "Failure limits: {limits}"
                                                                ))
                                                                .size(11.0_f32)
                                                                .color(p.ink(p.amber)),
                                                            )
                                                            .wrap(),
                                                        );
                                                    }
                                                    if let Some(tests) = join_list("test_evidence") {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(format!(
                                                                    "Test evidence: {tests}"
                                                                ))
                                                                .size(11.0_f32)
                                                                .color(p.muted),
                                                            )
                                                            .wrap(),
                                                        );
                                                    }
                                                    if let Some(ancestor) = peg
                                                        .get("adapted_from")
                                                        .and_then(Value::as_str)
                                                        .map(str::trim)
                                                        .filter(|v| !v.is_empty())
                                                    {
                                                        ui.horizontal_wrapped(|ui| {
                                                            if ui
                                                                .link(format!(
                                                                    "Adapted from {ancestor}"
                                                                ))
                                                                .on_hover_cursor(
                                                                    egui::CursorIcon::PointingHand,
                                                                )
                                                                .on_hover_text(format!(
                                                                    "Open ancestor lineage reference\n{ancestor}"
                                                                ))
                                                                .clicked()
                                                            {
                                                                open_reference =
                                                                    Some(ancestor.to_owned());
                                                            }
                                                        });
                                                    }
                                                }
                                                if item["reference"] != item["current_reference"] {
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "Current path · {}",
                                                            s(item, "current_path")
                                                        ))
                                                        .size(11.5_f32)
                                                        .color(p.muted),
                                                    );
                                                }
                                                ui.add_space(4.0_f32);
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                                    if ui
                                                        .small_button("Open version ↗")
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .on_hover_text(reference)
                                                        .clicked()
                                                    {
                                                        open_reference = Some(reference.into());
                                                    }
                                                    if ui
                                                        .small_button("Find in version…")
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                    {
                                                        find = Some(reference.to_owned());
                                                    }
                                                    if item["current_reference"] != reference
                                                        && ui
                                                            .small_button("Open current ↗")
                                                            .on_hover_cursor(
                                                                egui::CursorIcon::PointingHand,
                                                            )
                                                            .on_hover_text(s(item, "current_path"))
                                                            .clicked()
                                                    {
                                                        open_reference =
                                                            Some(s(item, "current_reference").into());
                                                    }
                                                });
                                            }
                                        })
                                        .response;
                                    design::specimen_card_chrome(
                                        ui.painter(),
                                        card_resp.rect,
                                        6.0_f32,
                                        None,
                                        p,
                                        p.dark,
                                    );
                                    ui.add_space(5.0_f32);
                                });
                            }
                        });
                }

                let next_off = report["next_offset"].as_u64();
                if self.offset > 0 || next_off.is_some() {
                    ui.add_space(4.0_f32);
                    let (prev, go_next) = design::editorial_pager(
                        ui,
                        &range_text,
                        self.offset > 0,
                        next_off.is_some(),
                    );
                    if prev {
                        next = Some(self.offset.saturating_sub(20));
                    } else if go_next {
                        if let Some(offset) = next_off {
                            next = Some(offset as usize);
                        }
                    }
                }

                if let Some(offset) = next {
                    self.offset = offset;
                    self.search(ctx, root);
                }
                if let Some(reference) = find {
                    self.document(reference);
                }
                if let Some((selection, range)) = read {
                    self.worker(ctx, root, move |db| {
                        let ref_ = selection["reference"]
                            .as_str()
                            .ok_or_else(|| neural::failure("Missing selected reference"))?;
                        let at = |n: &Value| {
                            n.as_u64()
                                .and_then(|v| usize::try_from(v).ok())
                                .ok_or_else(|| neural::failure("Invalid selected byte offset"))
                        };
                        Ok(Reply::Excerpt(
                            neural::context::read(
                                db,
                                ref_,
                                Some(at(&selection["start"])?),
                                Some(at(&selection["end"])?),
                            )?,
                            [at(&range[0])?, at(&range[1])?],
                        ))
                    });
                }
            },
        );
        // Keep the search window open when opening a result so search results & scroll position persist.
        self.open = open;
        open_reference
    }
}
