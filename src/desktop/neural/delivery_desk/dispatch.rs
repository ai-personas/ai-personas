//! Recipient-facing slips. Only selections made by the issuing persona appear
//! here; a preview or a local export is not a human response or an order.
use super::*;

const FILES_PER_PAGE: usize = 6;

impl App {
    pub(super) fn dispatch_slips(&mut self, ui: &mut Ui, p: &Package) {
        let Some(slips) = p.body["dispatches"].as_array().filter(|s| !s.is_empty()) else {
            return;
        };
        let previous_slip = self.delivery_desk.slip;
        let mut index = previous_slip.min(slips.len() - 1);
        let colors = theme::palette(ui);
        let issuer = s(&p.body, "owner");
        let ink = colors.ink(self.color(issuer));
        let slip_checks: Vec<_> = (0..slips.len())
            .map(|i| self.check_summary_badge(&p.reference, Some((i + 1) as u64)))
            .collect();
        let edition_check = self.check_summary_badge(&p.reference, None);
        let mut save_packet = None;
        let mut preview = None;
        let mut page = self.delivery_desk.slip_page;
        ui.add_space(8.0_f32);
        panel(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                eyebrow(ui, "Dispatch slips");
                status_pill(
                    ui,
                    &format!("{} / {}", index + 1, slips.len()),
                    colors.muted,
                    "Selected recipient slip out of all slips issued on this edition",
                );
                if let Some((label, col, hover)) = &slip_checks[index] {
                    status_pill(ui, label, *col, hover);
                } else if let Some((label, col, hover)) = &edition_check {
                    let note = format!(
                        "No receiving check targeted slip #{} specifically.\nEdition-wide status: {label}\n{hover}",
                        index + 1
                    );
                    status_pill(ui, "Edition checked", *col, &note);
                }
                if slips.len() > 5 {
                    let current = s(&slips[index], "recipient");
                    egui::ComboBox::from_id_salt(("dispatch-selector", &p.reference))
                        .selected_text(if current.is_empty() {
                            "Choose recipient"
                        } else {
                            current
                        })
                        .width(210.0_f32)
                        .show_ui(ui, |ui| {
                            ui.set_max_width(
                                (ui.ctx().content_rect().width() - 40.0_f32)
                                    .clamp(160.0_f32, 480.0_f32),
                            );
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                            for (i, item) in slips.iter().enumerate() {
                                ui.selectable_value(
                                    &mut index,
                                    i,
                                    format!("{:02}  {}", i + 1, s(item, "recipient")),
                                );
                            }
                        });
                }
            });
            if slips.len() > 1 && slips.len() <= 5 {
                ui.add_space(5.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 5.0_f32);
                    for (i, item) in slips.iter().enumerate() {
                        let recipient = s(item, "recipient");
                        let display = if recipient.is_empty() {
                            "Recipient".to_owned()
                        } else {
                            widgets::short_text(recipient, 26)
                        };
                        let count = strings(&item["artifacts"]).count();
                        let check_mark = match &slip_checks[i] {
                            Some((lbl, _, _)) if lbl.starts_with('✓') => " · ✓",
                            Some(_) => " · !",
                            None => "",
                        };
                        let chip = format!("{:02}  {display} · {count}{check_mark}", i + 1);
                        let active = i == index;
                        let col = if active {
                            ink
                        } else {
                            slip_checks[i]
                                .as_ref()
                                .map_or(colors.muted, |(_, c, _)| *c)
                        };
                        let mut hover = format!(
                            "Slip #{}: {}\n{}",
                            i + 1,
                            if recipient.is_empty() {
                                "Unnamed recipient"
                            } else {
                                recipient
                            },
                            counted(count as u64, "file", "files")
                        );
                        if let Some((lbl, _, _)) = &slip_checks[i] {
                            hover.push_str(&format!("\nReceiving check: {lbl}"));
                        }
                        if status_pill_button(ui, &chip, col, active, &hover) {
                            index = i;
                        }
                    }
                });
            }
            ui.add_space(4.0_f32);
            ui.separator();
            ui.add_space(4.0_f32);
            let slip = &slips[index];
            let addresses: Vec<_> = strings(&slip["artifacts"]).collect();
            if index != previous_slip {
                page = 0;
            }
            page = page.min(addresses.len().saturating_sub(1) / FILES_PER_PAGE);
            let slip_bytes: u64 = addresses
                .iter()
                .filter_map(|r| p.by_reference.get(*r).and_then(|&i| p.files[i].bytes))
                .sum();
            let has_slip_bytes = addresses
                .iter()
                .any(|r| p.by_reference.get(*r).is_some_and(|&i| p.files[i].bytes.is_some()));
            let direction = |ui: &mut Ui| {
                eyebrow(ui, "Prepared for");
                let recipient = s(slip, "recipient");
                ui.add(
                    egui::Label::new(
                        design::semibold(
                            if recipient.is_empty() {
                                "Unnamed recipient"
                            } else {
                                recipient
                            },
                            19.0_f32,
                        )
                        .color(colors.text),
                    )
                    .wrap(),
                );
                ui.add_space(3.0_f32);
                let instructions = s(slip, "instructions");
                if instructions.is_empty() {
                    ui.weak("No recipient instructions recorded.");
                } else {
                    document::message_markdown(ui, instructions);
                }
                ui.add_space(6.0_f32);
                if ui
                    .add_enabled(
                        !instructions.is_empty(),
                        egui::Button::new("Copy instructions").small(),
                    )
                    .on_hover_text("Copy the issuer’s wording. Nothing is sent.")
                    .clicked()
                {
                    ui.ctx().copy_text(instructions.to_owned());
                }
            };
            let mut contents = |ui: &mut Ui| {
                let ready = !addresses.is_empty()
                    && addresses.iter().all(|r| {
                        p.by_reference
                            .get(*r)
                            .is_some_and(|&i| p.files[i].digest.is_some())
                    });
                ui.horizontal_wrapped(|ui| {
                    eyebrow(ui, "Take unchanged");
                    let count_text = if has_slip_bytes {
                        format!(
                            "{} · {}",
                            counted(addresses.len() as u64, "file", "files"),
                            size(slip_bytes)
                        )
                    } else {
                        counted(addresses.len() as u64, "file", "files")
                    };
                    ui.small(count_text);
                    if !addresses.is_empty() && !ready {
                        status_pill(
                            ui,
                            "! Missing bytes",
                            theme::ACCENT,
                            "One or more files listed on this slip are unavailable in the workspace",
                        );
                    }
                });
                ui.add_space(4.0_f32);
                for &reference in addresses
                    .iter()
                    .skip(page * FILES_PER_PAGE)
                    .take(FILES_PER_PAGE)
                {
                    match p.by_reference.get(reference) {
                        Some(&i) => {
                            let f = &p.files[i];
                            let tag = classify_artifact(&f.path);
                            let (dir, basename) = ai_personas::library_folders::split(&f.path);
                            let mut hover = format!("Preview {}\n{}", f.path, reference);
                            hover.push_str(&format!("\n{}", f.format.label));
                            if let Some(n) = f.bytes {
                                hover.push_str(&format!(" · {}", size(n)));
                            }
                            if f.digest.is_none() {
                                hover.push_str("\nByte reference unavailable in this workspace.");
                            }
                            let is_selected = self.delivery_desk.selected == i;
                            ui.push_id(("dispatch-file-row", i), |ui| {
                                let bg_slot = ui.painter().add(egui::Shape::Noop);
                                let inner_resp = egui::Frame::NONE
                                    .inner_margin(egui::Margin {
                                        left: 10,
                                        right: 8,
                                        top: 5,
                                        bottom: 5,
                                    })
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                                    if f.digest.is_none() {
                                                        file_tag_pill(ui, "MISS", theme::ACCENT, "");
                                                    }
                                                    if let Some(rev) = revision(&f.reference) {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(format!("v{rev}"))
                                                                    .size(11.0_f32)
                                                                    .color(colors.muted),
                                                            )
                                                            .selectable(false),
                                                        );
                                                    }
                                                    if let Some(n) = f.bytes {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(size(n))
                                                                    .size(11.0_f32)
                                                                    .color(colors.muted),
                                                            )
                                                            .selectable(false),
                                                        );
                                                    }
                                                    ui.with_layout(
                                                        egui::Layout::left_to_right(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            ui.spacing_mut().item_spacing.x =
                                                                6.0_f32;
                                                            file_tag_pill(
                                                                ui, tag.label, tag.color, "",
                                                            );
                                                            ui.add(
                                                                egui::Label::new(
                                                                    design::semibold(
                                                                        basename,
                                                                        13.0_f32,
                                                                    )
                                                                    .color(if is_selected {
                                                                        colors.text
                                                                    } else {
                                                                        colors.ink(colors.accent)
                                                                    }),
                                                                )
                                                                .truncate()
                                                                .selectable(false),
                                                            );
                                                        },
                                                    );
                                                },
                                            );
                                        });
                                        if !dir.is_empty() {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(format!("{dir}/"))
                                                        .size(10.5_f32)
                                                        .color(colors.muted),
                                                )
                                                .truncate()
                                                .selectable(false),
                                            );
                                        }
                                    })
                                    .response;
                                let row_rect = inner_resp.rect;
                                let row_resp = ui
                                    .interact(row_rect, ui.id().with("hit"), egui::Sense::click())
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(hover);
                                let hovered = row_resp.hovered() || row_resp.has_focus();
                                let fill = if is_selected {
                                    colors.selection
                                } else if hovered {
                                    colors.hover
                                } else {
                                    colors.field
                                };
                                let stroke = if is_selected {
                                    Stroke::new(1.2_f32, colors.accent)
                                } else if row_resp.has_focus() {
                                    Stroke::new(1.2_f32, colors.accent)
                                } else if hovered {
                                    Stroke::new(
                                        1.0_f32,
                                        colors
                                            .border
                                            .lerp_to_gamma(colors.ink(tag.color), 0.50_f32),
                                    )
                                } else {
                                    Stroke::new(0.75_f32, colors.border)
                                };
                                let corners = egui::CornerRadius::same(5);
                                ui.painter().set(
                                    bg_slot,
                                    egui::Shape::Vec(vec![
                                        egui::epaint::RectShape::filled(row_rect, corners, fill)
                                            .into(),
                                        egui::epaint::RectShape::stroke(
                                            row_rect,
                                            corners,
                                            stroke,
                                            egui::StrokeKind::Inside,
                                        )
                                        .into(),
                                    ]),
                                );
                                if is_selected {
                                    paint_left_stripe(
                                        ui,
                                        row_rect,
                                        2.5_f32,
                                        3.0_f32,
                                        4.0_f32,
                                        colors.accent,
                                    );
                                } else if hovered {
                                    paint_left_stripe(
                                        ui,
                                        row_rect,
                                        2.5_f32,
                                        2.5_f32,
                                        4.0_f32,
                                        colors.ink(tag.color).gamma_multiply(0.80_f32),
                                    );
                                }
                                if row_resp.clicked() {
                                    preview = Some(i);
                                }
                            });
                            ui.add_space(3.0_f32);
                        }
                        None => {
                            egui::Frame::new()
                                .fill(colors.field)
                                .stroke(Stroke::new(
                                    0.75_f32,
                                    colors.ink(theme::ACCENT).gamma_multiply(0.45_f32),
                                ))
                                .corner_radius(5)
                                .inner_margin(egui::Margin::symmetric(8, 5))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                                        file_tag_pill(ui, "MISS", theme::ACCENT, "");
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!(
                                                    "File edition unavailable: {reference}"
                                                ))
                                                .size(12.0_f32)
                                                .color(colors.muted),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(reference);
                                    });
                                });
                            ui.add_space(3.0_f32);
                        }
                    }
                }
                widgets::pager(ui, &mut page, addresses.len(), FILES_PER_PAGE, "slip files");
                ui.add_space(6.0_f32);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            ready,
                            theme::primary(if addresses.len() == 1 {
                                "Save original file…"
                            } else {
                                "Save selected files ZIP…"
                            }),
                        )
                        .on_hover_text(
                            "Save this slip's file selection locally. Nothing is transmitted.",
                        )
                        .clicked()
                    {
                        save_packet = Some(false);
                    }
                    if ui
                        .add_enabled(ready, egui::Button::new("Save recipient packet…").small())
                        .on_hover_text("Pack this recipient’s instructions, the open items at issue and their selected files together.")
                        .clicked()
                    {
                        save_packet = Some(true);
                    }
                });
            };
            if ui.available_width() >= 680.0_f32 {
                let total_w = ui.available_width();
                let col_gap = 16.0_f32;
                let left_w = ((total_w - col_gap) * 0.44_f32).clamp(240.0_f32, 460.0_f32);
                let right_w = (total_w - col_gap - left_w).max(280.0_f32);
                let spacing_x = ui.spacing().item_spacing.x;
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = col_gap;
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.x = spacing_x;
                        ui.set_width(left_w);
                        ui.set_max_width(left_w);
                        direction(ui);
                    });
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.x = spacing_x;
                        ui.set_width(right_w);
                        ui.set_max_width(right_w);
                        contents(ui);
                    });
                });
            } else {
                direction(ui);
                ui.add_space(8.0_f32);
                contents(ui);
            }
        });
        self.delivery_desk.slip = index;
        self.delivery_desk.slip_page = page;
        if let Some(i) = preview {
            self.delivery_desk.selected = i;
            self.delivery_desk.focus_preview = true;
        }
        if let Some(packet) = save_packet {
            let slip = &slips[index];
            let refs: Vec<_> = strings(&slip["artifacts"]).collect();
            let path = (refs.len() == 1)
                .then(|| p.by_reference.get(refs[0]))
                .flatten()
                .map(|&i| p.files[i].path.as_str());
            self.save_dispatch(
                &p.reference,
                index + 1,
                s(slip, "recipient"),
                refs.len(),
                path,
                packet,
            );
        }
    }
}
