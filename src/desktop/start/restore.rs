use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestoreField {
    Archive,
    Destination,
    Project,
}

#[derive(Default)]
struct VerifyCache {
    archive_key: String,
    dest_key: String,
    archive_found: bool,
    archive_bytes: Option<u64>,
    dest_exists: bool,
}

#[derive(Default)]
pub(super) struct Form {
    archive: String,
    destination: String,
    select_project: bool,
    project: String,
    picker: AsyncFilePicker<RestoreField>,
    verify: VerifyCache,
}

impl Form {
    fn destination(&self) -> Option<PathBuf> {
        let parent = self.destination.trim();
        let archive = std::path::Path::new(self.archive.trim());
        Some(PathBuf::from(parent).join(format!(
            "{}-restored",
            archive
                .file_stem()
                .filter(|_| !parent.is_empty())?
                .to_string_lossy()
        )))
    }

    fn drain_picker(&mut self) -> bool {
        let Some((field, chosen)) = self.picker.poll() else {
            return false;
        };
        if let Some(path) = chosen {
            let s = path.display().to_string();
            match field {
                RestoreField::Archive => self.archive = s,
                RestoreField::Destination => self.destination = s,
                RestoreField::Project => self.project = s,
            }
            return true;
        }
        false
    }

    fn refresh_verify_cache(&mut self) {
        let archive_trimmed = self.archive.trim();
        if self.verify.archive_key != archive_trimmed {
            self.verify.archive_key.clear();
            self.verify.archive_key.push_str(archive_trimmed);
            if archive_trimmed.is_empty() {
                self.verify.archive_found = false;
                self.verify.archive_bytes = None;
            } else {
                let expanded = helpers::expand(&PathBuf::from(archive_trimmed));
                match std::fs::metadata(&expanded) {
                    Ok(meta) if meta.is_file() => {
                        self.verify.archive_found = true;
                        self.verify.archive_bytes = Some(meta.len());
                    }
                    _ => {
                        self.verify.archive_found = false;
                        self.verify.archive_bytes = None;
                    }
                }
            }
        }
        let dest_path = self.destination();
        let dest_str = dest_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        if self.verify.dest_key != dest_str {
            self.verify.dest_key = dest_str;
            self.verify.dest_exists = dest_path
                .as_ref()
                .is_some_and(|p| helpers::expand(p).exists());
        }
    }
}

fn format_archive_size(bytes: u64) -> String {
    crate::desktop::fmt::format_bytes(bytes)
}

fn location(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    title: &str,
    path: &mut String,
    folder: bool,
    field: RestoreField,
    picker: &mut AsyncFilePicker<RestoreField>,
) -> bool {
    let p = theme::palette(ui);
    let picking_this = picker.pending_tag() == Some(&field);
    let label = ui.label(design::semibold(title, 12.5_f32).color(p.text));
    ui.add_space(4.0_f32);
    let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if ui
            .add_enabled(
                !picker.is_busy(),
                egui::Button::new(if picking_this { "Choosing…" } else { "Browse…" }),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            if folder {
                picker.pick_folder(field, ctx, |d| d.set_title(title));
            } else {
                picker.pick_file(field, ctx, |d| d.set_title(title));
            }
        }
        let size = egui::vec2(ui.available_width().max(1.0_f32), ui.spacing().interact_size.y);
        let hint = if folder {
            "Choose destination folder…"
        } else {
            "Choose workspace archive…"
        };
        ui.add_sized(
            size,
            egui::TextEdit::singleline(path)
                .font(egui::FontId::proportional(14.0_f32))
                .margin(egui::Margin::symmetric(8, 4))
                .hint_text(egui::RichText::new(hint).color(p.muted_subtle())),
        )
        .labelled_by(label.id)
        .changed()
    })
    .inner
}

impl App {
    pub(super) fn show_restore_desk(&mut self, ctx: &egui::Context) {
        let Some(mut form) = self.restore_desk.take() else {
            return;
        };
        if form.drain_picker() {
            self.error = None;
        }
        form.refresh_verify_cache();
        let mut open = true;
        let mut cancel_clicked = false;
        let mut submit = false;
        let viewport = ctx.content_rect().shrink(14.0_f32);

        let mut missing: Vec<&str> = Vec::new();
        if form.archive.trim().is_empty() {
            missing.push("workspace archive");
        } else if !form.verify.archive_found {
            missing.push("existing archive file");
        }
        if form.destination.trim().is_empty() {
            missing.push("destination parent folder");
        } else if form.destination().is_none() {
            missing.push("valid archive filename");
        } else if form.verify.dest_exists {
            missing.push("unused destination folder");
        }
        if form.select_project && form.project.trim().is_empty() {
            missing.push("project folder");
        }
        let ready = missing.is_empty();
        if !self.busy
            && ready
            && !egui::Popup::is_any_open(ctx)
            && ctx.memory(|m| m.top_modal_layer().is_none())
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter))
        {
            submit = true;
        }

        let spec = design::ModalSheetSpec::new("restore-workspace", "Restore workspace")
            .header_title("Restore a workspace")
            .subtitle(
                "Bring saved personas, decision records, and issued work into a fresh local workspace.",
            )
            .surface(design::ModalSurface::Panel)
            .inner_margin(egui::Margin::same(14))
            .fixed_width(550.0_f32)
            .dismissible(!self.busy)
            .escape_while_typing(true);

        design::modal_sheet(ctx, &mut open, spec, |ui| {
            let p = theme::palette(ui);
            let accent_ink = p.ink(p.accent);
            let sheet_w = ui.available_width();

            let error_reserve = if self.error.is_some() { 64.0_f32 } else { 0.0_f32 };
            let footer_reserve = 56.0_f32 + error_reserve;
            let header_used = (ui.cursor().top() - ui.min_rect().top()).max(60.0_f32);
            let dynamic_scroll_h =
                (viewport.height() - header_used - footer_reserve - 28.0_f32).max(96.0_f32);
            egui::ScrollArea::vertical()
                .id_salt("restore-locations")
                .max_height(dynamic_scroll_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    // Section 01: Archive & destination parent (flat editorial section)
                    let mut edited = false;
                    ui.label(design::caption(
                        "01 · Archive & destination",
                        accent_ink,
                    ));
                    ui.add_space(6.0_f32);
                    edited |= location(
                        ui,
                        ctx,
                        "Workspace archive",
                        &mut form.archive,
                        false,
                        RestoreField::Archive,
                        &mut form.picker,
                    );
                    if !form.archive.trim().is_empty() {
                        ui.add_space(4.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            if form.verify.archive_found {
                                let size_txt = form
                                    .verify
                                    .archive_bytes
                                    .map(format_archive_size)
                                    .unwrap_or_default();
                                let label = if size_txt.is_empty() {
                                    "Archive found".to_owned()
                                } else {
                                    format!("Archive found · {size_txt}")
                                };
                                design::pill_tag(ui, &label, p.green, true, true);
                            } else {
                                design::pill_tag(
                                    ui,
                                    "Archive file not found",
                                    p.coral,
                                    true,
                                    true,
                                );
                            }
                        });
                    }
                    ui.add_space(11.0_f32);
                    edited |= location(
                        ui,
                        ctx,
                        "Destination parent folder",
                        &mut form.destination,
                        true,
                        RestoreField::Destination,
                        &mut form.picker,
                    );

                    ui.add_space(12.0_f32);
                    design::divider_h(ui);
                    ui.add_space(10.0_f32);

                    // Section 02: Project workspace binding (unified warm eyebrow tone)
                    ui.label(design::caption(
                        "02 · Project files for future work",
                        accent_ink,
                    ));
                    ui.add_space(5.0_f32);
                    edited |= ui
                        .radio_value(
                            &mut form.select_project,
                            false,
                            "Use the folder saved in the archive",
                        )
                        .changed();
                    edited |= ui
                        .radio_value(
                            &mut form.select_project,
                            true,
                            "Use a different project folder",
                        )
                        .changed();
                    if form.select_project {
                        ui.add_space(6.0_f32);
                        edited |= location(
                            ui,
                            ctx,
                            "Project folder for this copy",
                            &mut form.project,
                            true,
                            RestoreField::Project,
                            &mut form.picker,
                        );
                        ui.add_space(3.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Choose an existing folder. External project files are not copied during restore.",
                                )
                                .size(11.5_f32)
                                .color(p.muted),
                            )
                            .wrap(),
                        );
                    }

                    if edited {
                        self.error = None;
                    }

                    if let Some(path) = form.destination() {
                        ui.add_space(10.0_f32);
                        let collision = form.verify.dest_exists;
                        let target_fill = if collision {
                            p.wash(p.amber)
                        } else {
                            p.field
                        };
                        let target_border = if collision {
                            p.border_for(p.amber)
                        } else {
                            p.border
                        };
                        let target_ink = if collision {
                            p.ink_on(p.amber, target_fill)
                        } else {
                            p.muted
                        };
                        let target_resp = egui::Frame::new()
                            .fill(target_fill)
                            .stroke(egui::Stroke::new(1.0_f32, target_border))
                            .corner_radius(7)
                            .inner_margin(egui::Margin {
                                left: if collision { 13 } else { 11 },
                                right: 11,
                                top: 8,
                                bottom: 8,
                            })
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                                    ui.label(
                                        design::mono_bold("RESTORE TARGET", 10.5_f32)
                                            .extra_letter_spacing(0.6_f32)
                                            .color(target_ink),
                                    );
                                    if collision {
                                        design::pill_tag(
                                            ui,
                                            "Destination already exists",
                                            p.amber,
                                            true,
                                            true,
                                        );
                                    } else {
                                        ui.label(
                                            RichText::new("· Available")
                                                .monospace()
                                                .size(11.0_f32)
                                                .color(p.ink_on(p.green, target_fill)),
                                        );
                                    }
                                });
                                ui.add_space(3.0_f32);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(path.display().to_string())
                                            .monospace()
                                            .size(11.5_f32)
                                            .color(p.text),
                                    )
                                    .wrap(),
                                );
                            })
                            .response;
                        if collision {
                            let tr = target_resp.rect;
                            if tr.height() > 14.0_f32 {
                                let spine = egui::Rect::from_min_max(
                                    egui::Pos2::new(tr.left() + 2.0_f32, tr.top() + 5.0_f32),
                                    egui::Pos2::new(tr.left() + 4.5_f32, tr.bottom() - 5.0_f32),
                                );
                                ui.painter().rect_filled(spine, 1.5_f32, target_ink);
                            }
                        }
                    }
                    ui.add_space(8.0_f32);
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Preserves compass weights, epochs, open promises & stopped states — no fabricated history.",
                            )
                            .size(11.5_f32)
                            .color(p.muted_subtle()),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0_f32);
                });

            ui.add_space(6.0_f32);
            design::divider_h(ui);
            ui.add_space(6.0_f32);
            if let Some(error) = &self.error {
                let err_fill = p.wash(theme::CORAL);
                let err_ink = p.ink_on(theme::CORAL, err_fill);
                egui::Frame::new()
                    .fill(err_fill)
                    .stroke(egui::Stroke::new(0.85_f32, p.border_for(theme::CORAL)))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(
                                RichText::new(error).size(12.0_f32).color(err_ink),
                            )
                            .wrap(),
                        );
                    });
                ui.add_space(6.0_f32);
            }

            let disabled_tip = if self.busy {
                "Restoring workspace archive…".to_owned()
            } else {
                format!("Still needed: {}.", missing.join(", "))
            };
            let guidance_text = if form.archive.trim().is_empty() && form.destination.trim().is_empty()
            {
                "Select archive & destination folder".to_owned()
            } else {
                format!("Select {}", missing.join(" & "))
            };
            let shortcut_keycap = if cfg!(target_os = "macos") {
                "⌘↵"
            } else {
                "Ctrl+↵"
            };
            let submit_hover = if cfg!(target_os = "macos") {
                "Restore archive and open workspace (⌘↵)"
            } else {
                "Restore archive and open workspace (Ctrl+↵)"
            };
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                    let primary_resp = ui
                        .add_enabled_ui(!self.busy && ready, |ui| {
                            theme::primary_btn(ui, "Restore and open")
                        })
                        .inner
                        .on_hover_text(submit_hover)
                        .on_disabled_hover_text(disabled_tip);
                    if primary_resp.clicked() {
                        submit = true;
                    }
                    if ui
                        .add_enabled_ui(!self.busy, |ui| theme::ghost_btn(ui, "Cancel"))
                        .inner
                        .clicked()
                    {
                        cancel_clicked = true;
                    }
                    if self.busy {
                        design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        if ready {
                            design::pill_tag(ui, "READY", theme::GREEN, true, true);
                            if sheet_w >= 380.0_f32 {
                                ui.add_space(4.0_f32);
                                design::paint_keycap(ui, shortcut_keycap, p);
                            }
                        } else {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&guidance_text)
                                        .size(12.0_f32)
                                        .color(p.muted_subtle()),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&guidance_text);
                        }
                    });
                });
            });
        });

        if cancel_clicked {
            open = false;
        }
        if submit {
            let archive = helpers::expand(&PathBuf::from(form.archive.trim()));
            let Some(destination) = form.destination() else { return };
            let root = helpers::expand(&destination);
            let project = form.select_project.then(|| helpers::expand(&PathBuf::from(form.project.trim())));
            self.restore_desk = Some(form);
            self.restore(ctx, archive, root, project);
        } else if open {
            self.restore_desk = Some(form);
        }
    }
}
