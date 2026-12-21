use super::{design, number, size, theme, Icon};
use crate::desktop::{file_picker::AsyncMultiFilePicker, renderers::probe_path};
use ai_personas::neural::input_files::CapturedFile;
use eframe::egui::{self, RichText, Stroke, Ui};
use std::{path::PathBuf, sync::mpsc};

const ROW_HEIGHT: f32 = 28.0_f32;
const ROW_SPACING_Y: f32 = 2.0_f32;

/// Each draft owns its picker. A slow read can finish after the user switches
/// activities, recipients or dialogs without attaching files to another draft.
#[derive(Default)]
pub(super) struct Picker {
    dialog: AsyncMultiFilePicker,
    dialog_ctx: Option<egui::Context>,
    pending: Option<mpsc::Receiver<Result<Vec<CapturedFile>, String>>>,
    entering_path: bool,
    focus_path: bool,
    path: String,
    issue: Option<String>,
}

impl Picker {
    fn visible_rows(ui: &Ui) -> usize {
        let window = ui.ctx().content_rect();
        if window.width() < 830.0_f32 && window.height() < 730.0_f32 {
            2
        } else {
            3
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.dialog.is_busy() || self.pending.is_some() || self.entering_path
    }

    pub(super) fn show(&mut self, ui: &mut Ui, files: &mut Vec<CapturedFile>) {
        self.poll(files);
        ui.horizontal_wrapped(|ui| self.button(ui, files.len()));
        self.details(ui, files);
    }

    pub(super) fn button(&mut self, ui: &mut Ui, file_count: usize) {
        let p = theme::palette(ui);
        if self.dialog.is_busy() || self.pending.is_some() {
            design::inline_calm_spinner(ui, 13.0_f32, p.accent);
            ui.small("Adding files…");
            return;
        }
        let label = if file_count > Self::visible_rows(ui) {
            format!("Attach files… ({file_count})")
        } else {
            "Attach files…".to_owned()
        };
        if ui
            .add_enabled(
                !self.entering_path,
                egui::Button::new(label).wrap_mode(egui::TextWrapMode::Extend),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Choose local files to attach")
            .clicked()
        {
            self.issue = None;
            if self
                .dialog
                .pick_files((), ui.ctx(), |d| d.set_title("Attach files"))
            {
                self.dialog_ctx = Some(ui.ctx().clone());
            } else {
                self.issue = Some("Could not start file selection.".into());
            }
        }

        let path_label = if self.entering_path {
            "Hide path"
        } else {
            "Paste path…"
        };
        let path_fill = if self.entering_path {
            p.wash(p.accent)
        } else {
            egui::Color32::TRANSPARENT
        };
        let path_ink = if self.entering_path {
            p.ink_on(p.accent, path_fill)
        } else {
            p.muted
        };
        let mut path_btn = egui::Button::new(
            RichText::new(path_label)
                .size(theme::SMALL_TEXT)
                .color(path_ink),
        )
        .small()
        .wrap_mode(egui::TextWrapMode::Extend);
        if self.entering_path {
            path_btn = path_btn
                .fill(path_fill)
                .stroke(Stroke::new(0.85_f32, p.border_for(p.accent)));
        } else {
            path_btn = path_btn.frame_when_inactive(false);
        }
        if ui
            .add(path_btn)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Paste or enter a local file path directly")
            .clicked()
        {
            self.entering_path = !self.entering_path;
            if self.entering_path {
                self.focus_path = true;
            } else {
                self.path.clear();
            }
        }
    }

    pub(super) fn poll(&mut self, files: &mut Vec<CapturedFile>) {
        if let Some(((), paths)) = self.dialog.poll() {
            let ctx = self.dialog_ctx.take();
            if !paths.is_empty() {
                self.read_paths(ctx, paths);
            }
        }
        let Some(pending) = &self.pending else {
            return;
        };
        let result = match pending.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("File selection closed before the files could be added.".into())
            }
        };
        self.pending = None;
        match result {
            Ok(batch) => {
                if !batch.is_empty() {
                    self.path.clear();
                }
                for file in batch {
                    if !files.iter().any(|existing| {
                        existing.name() == file.name() && existing.sha256() == file.sha256()
                    }) {
                        files.push(file);
                    }
                }
            }
            Err(reason) => self.issue = Some(reason),
        }
    }

    fn read_paths(&mut self, ctx: Option<egui::Context>, paths: Vec<PathBuf>) {
        let (sender, receiver) = mpsc::channel();
        self.issue = None;
        let worker = std::thread::Builder::new()
            .name("studio-input-files".into())
            .spawn(move || {
                let result = paths
                    .iter()
                    .map(|path| {
                        CapturedFile::read(path).map_err(|e| format!("No files added. {e}"))
                    })
                    .collect();
                let _ = sender.send(result);
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            });
        match worker {
            Ok(_) => self.pending = Some(receiver),
            Err(reason) => self.issue = Some(format!("Could not start file selection. {reason}")),
        }
    }

    pub(super) fn details(&mut self, ui: &mut Ui, files: &mut Vec<CapturedFile>) {
        let p = theme::palette(ui);

        if self.entering_path {
            ui.add_space(4.0_f32);
            egui::Frame::new()
                .fill(p.field)
                .stroke(Stroke::new(0.85_f32, p.border))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        let field = ui.add(
                            egui::TextEdit::singleline(&mut self.path)
                                .hint_text("Local file path…")
                                .desired_width(
                                    (ui.available_width() - 116.0_f32).clamp(80.0_f32, 440.0_f32),
                                ),
                        );
                        if std::mem::take(&mut self.focus_path) {
                            field.request_focus();
                        }
                        let trimmed = self.path.trim();
                        let has_path = !trimmed.is_empty();
                        let enter = has_path
                            && field.lost_focus()
                            && ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            });
                        let prev_wants_kb = ui.ctx().data(|d| {
                            d.get_temp::<bool>(egui::Id::new("studio_prev_wants_kb"))
                                .unwrap_or(false)
                        });
                        let focus_allows_esc = field.has_focus()
                            || field.lost_focus()
                            || (!prev_wants_kb && !ui.ctx().wants_keyboard_input());
                        // Consume Escape inside the inline path bar so Esc closes ONLY this
                        // sub-control and never dismisses the parent modal sheet.
                        let esc = ui.is_enabled()
                            && focus_allows_esc
                            && !egui::Popup::is_any_open(ui.ctx())
                            && ui.ctx().memory(|m| m.top_modal_layer().is_none())
                            && !ui.ctx().data(|d| {
                                d.get_temp::<bool>(egui::Id::new("studio_tool_sheet_occluded"))
                                    .unwrap_or(false)
                            })
                            && ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                            });
                        let add = ui
                            .add_enabled(has_path, egui::Button::new("Add").small())
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked();
                        if has_path && (enter || add) {
                            let target = PathBuf::from(trimmed);
                            self.entering_path = false;
                            self.read_paths(Some(ui.ctx().clone()), vec![target]);
                        }
                        if esc
                            || ui
                                .small_button("Cancel")
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                        {
                            self.path.clear();
                            self.entering_path = false;
                        }
                    });
                });
        }

        if let Some(issue) = &self.issue {
            ui.add_space(4.0_f32);
            let err_fill = p.wash(theme::CORAL);
            let err_border = p.border_for(theme::CORAL);
            let err_ink = p.ink_on(theme::CORAL, err_fill);
            let mut dismissed = false;
            egui::Frame::new()
                .fill(err_fill)
                .stroke(Stroke::new(1.0_f32, err_border))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::Sides::new()
                        .height(24.0_f32)
                        .shrink_left()
                        .spacing(8.0_f32)
                        .show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                theme::glyph(ui, Icon::Alert, err_ink);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(issue)
                                            .size(theme::SMALL_TEXT)
                                            .color(err_ink),
                                    )
                                    .wrap(),
                                )
                                .on_hover_text(issue);
                            },
                            |ui| {
                                if ui
                                    .small_button("Dismiss")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    dismissed = true;
                                }
                            },
                        );
                });
            if dismissed {
                self.issue = None;
            }
        }

        if files.is_empty() {
            return;
        }

        ui.add_space(4.0_f32);
        let mut remove = None;
        let visible = files.len().min(Self::visible_rows(ui)) as f32;
        let height = visible * ROW_HEIGHT + (visible - 1.0_f32).max(0.0_f32) * ROW_SPACING_Y;

        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.y = ROW_SPACING_Y;
                    egui::ScrollArea::vertical()
                        .id_salt("attached-files")
                        .max_height(height)
                        .min_scrolled_height(height)
                        .auto_shrink([false, true])
                        .show_rows(ui, ROW_HEIGHT, files.len(), |ui, rows| {
                            let start_idx = rows.start;
                            for index in rows {
                                let file = &files[index];
                                let name = file.name();
                                let bytes = file.len() as u64;
                                let probed = probe_path(name, None);
                                let duplicate_name = files.iter().any(|other| {
                                    other.name() == name && other.sha256() != file.sha256()
                                });
                                ui.push_id((name, file.sha256()), |ui| {
                                    let row_w = ui.available_width().max(80.0_f32);
                                    let row_resp = ui.allocate_ui_with_layout(
                                        egui::vec2(row_w, ROW_HEIGHT),
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0_f32;

                                            // Crisp `×` remove icon button with full accessible label
                                            let (rm_rect, rm_resp) = ui.allocate_exact_size(
                                                egui::vec2(22.0_f32, 22.0_f32),
                                                egui::Sense::click(),
                                            );
                                            let rm_resp = rm_resp
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(format!("Remove {name}"));
                                            rm_resp.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::WidgetType::Button,
                                                    ui.is_enabled(),
                                                    if duplicate_name {
                                                        format!(
                                                            "Remove {name} ({})",
                                                            &file.sha256()[..10]
                                                        )
                                                    } else {
                                                        format!("Remove {name}")
                                                    },
                                                )
                                            });
                                            if rm_resp.hovered() || rm_resp.has_focus() {
                                                ui.painter().rect_filled(rm_rect, 4.0_f32, p.hover);
                                            }
                                            if rm_resp.has_focus() {
                                                ui.painter().rect_stroke(
                                                    rm_rect,
                                                    4.0_f32,
                                                    Stroke::new(1.0_f32, p.accent),
                                                    egui::StrokeKind::Inside,
                                                );
                                            }
                                            theme::paint_icon(
                                                ui.painter(),
                                                rm_rect.shrink(5.5_f32),
                                                Icon::Close,
                                                if rm_resp.hovered() {
                                                    p.ink_on(theme::CORAL, p.hover)
                                                } else {
                                                    p.muted
                                                },
                                            );
                                            if rm_resp.clicked() {
                                                remove = Some(index);
                                            }

                                            ui.label(
                                                RichText::new(size(bytes))
                                                    .monospace()
                                                    .size(11.0_f32)
                                                    .color(p.muted),
                                            )
                                            .on_hover_text(format!("{} bytes", number(bytes)));

                                            if duplicate_name {
                                                ui.label(
                                                    RichText::new(&file.sha256()[..10])
                                                        .monospace()
                                                        .size(10.5_f32)
                                                        .color(p.muted),
                                                )
                                                .on_hover_text(file.sha256());
                                            }

                                            ui.allocate_ui_with_layout(
                                                egui::vec2(
                                                    ui.available_width().max(1.0_f32),
                                                    ROW_HEIGHT,
                                                ),
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                                    if ui.available_width() > 120.0_f32 {
                                                        design::pill_tag(
                                                            ui,
                                                            probed.tag,
                                                            probed.color,
                                                            true,
                                                            false,
                                                        );
                                                    }
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(name)
                                                                .size(13.0_f32)
                                                                .color(p.text),
                                                        )
                                                        .truncate(),
                                                    )
                                                    .on_hover_text(format!(
                                                        "{name}\n{}\nSHA-256 {}",
                                                        probed.display_name,
                                                        file.sha256()
                                                    ));
                                                },
                                            );
                                        },
                                    );
                                    if index > start_idx {
                                        let r = row_resp.response.rect;
                                        ui.painter().line_segment(
                                            [
                                                egui::pos2(r.left(), r.top() - 1.0_f32),
                                                egui::pos2(r.right(), r.top() - 1.0_f32),
                                            ],
                                            Stroke::new(0.75_f32, p.hairline),
                                        );
                                    }
                                });
                            }
                        });
                });
            });

        if let Some(index) = remove {
            files.remove(index);
        }
    }
}
