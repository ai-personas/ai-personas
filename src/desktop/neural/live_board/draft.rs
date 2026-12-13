//! Display only the public reply text attached to the current admitted call.
use super::*;

struct Draft<'a> {
    id: &'a str,
    actor: &'a str,
    text: &'a str,
    truncated: bool,
}

impl<'a> Draft<'a> {
    fn observed(call: &'a Value, worker: bool) -> Option<Self> {
        if !worker || call["state"] != "dispatched" || call["stage"] != "ordinary" {
            return None;
        }
        let reply = &call["reply_draft"];
        Some(Self {
            id: call["id"].as_str().filter(|id| !id.is_empty())?,
            actor: call["actor"].as_str().filter(|id| !id.is_empty())?,
            text: reply["text"]
                .as_str()
                .filter(|text| !text.trim().is_empty())?,
            truncated: reply["truncated"].as_bool()?,
        })
    }

    fn heading(&self, ui: &mut Ui) {
        let p = theme::palette(ui);
        let bg = draft_fill(p);
        let ink = p.ink_on(p.accent, bg);
        theme::glyph(ui, Icon::Conversation, ink);
        ui.label(design::semibold("Draft reply", 13.0_f32).color(ink))
            .on_hover_text("Reply text received during this call.");
        if self.truncated {
            let caret_col = phosphor_caret_color(ui, p, bg);
            ui.add(
                egui::Label::new(
                    RichText::new("▍")
                        .monospace()
                        .size(12.5_f32)
                        .color(caret_col),
                )
                .selectable(false),
            );
        }
    }

    fn excerpt_label(&self, ui: &mut Ui, truncate: bool) {
        if !self.truncated || (truncate && ui.available_width() <= 16.0_f32) {
            return;
        }
        let mut label = egui::Label::new(
            RichText::new("Beginning only")
                .small()
                .color(theme::palette(ui).muted),
        );
        if truncate {
            label = label.truncate();
        }
        ui.add(label)
            .on_hover_text("The preview shows the beginning of this reply.");
    }

    fn body(&self, ui: &mut Ui, height: f32) {
        let font = egui::FontId::proportional(14.0_f32);
        let line_height = ui.fonts_mut(|fonts| fonts.row_height(&font));
        let visible_height = (height / line_height).floor().max(1.0_f32) * line_height;
        let pane = ui.make_persistent_id(("draft-reading", self.id));
        let selection = egui::Id::new("selected-public-reply-text");
        let owns_selection = ui.data(|d| d.get_temp::<egui::Id>(selection)) == Some(pane);
        let reading = owns_selection
            && ui
                .ctx()
                .plugin::<egui::text_selection::LabelSelectionState>()
                .lock()
                .has_selection();
        let output = egui::ScrollArea::vertical()
            .id_salt(("draft-text", self.id))
            .min_scrolled_height(0.0_f32)
            .max_height(height.min(visible_height))
            .auto_shrink([false, false])
            .stick_to_bottom(!reading)
            .show(ui, |ui| {
                let p = theme::palette(ui);
                let bg = draft_fill(p);
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    document::message_markdown(ui, self.text);
                    if !self.truncated {
                        let caret_col = phosphor_caret_color(ui, p, bg);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                            ui.add(
                                egui::Label::new(
                                    RichText::new("▍")
                                        .monospace()
                                        .size(13.0_f32)
                                        .color(caret_col),
                                )
                                .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new("streaming")
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(p.ink_on(TEAL, bg)),
                                )
                                .selectable(false),
                            );
                        });
                    }
                })
                .response
            });
        // Egui releases the bottom anchor on manual scroll. Hold it during text
        // selection too, so the reader can finish selecting and copying a passage.
        let interacting_in_draft = output.inner.is_pointer_button_down_on()
            || output.inner.clicked()
            || (ui.rect_contains_pointer(output.inner_rect)
                && ui.input(|i| i.pointer.primary_down()));
        if interacting_in_draft {
            ui.data_mut(|d| d.insert_temp(selection, pane));
        } else if owns_selection
            && (!reading
                || ui.input(|i| i.pointer.any_pressed())
                || (ui.rect_contains_pointer(output.inner_rect)
                    && ui.input(|i| i.raw_scroll_delta.y != 0.0_f32)))
        {
            ui.data_mut(|d| d.remove::<egui::Id>(selection));
        }
    }
}

fn draft_fill(p: theme::Palette) -> Color32 {
    p.field.lerp_to_gamma(p.header, 0.45_f32)
}

fn phosphor_caret_color(ui: &Ui, p: theme::Palette, bg: Color32) -> Color32 {
    let t = ui.input(|i| i.time);
    let pulse = ((t * 2.8_f64).sin() as f32) * 0.5_f32 + 0.5_f32;
    ui.ctx()
        .request_repaint_after(design::calm_animation_interval(65));
    let alpha = 0.28_f32 + 0.68_f32 * pulse;
    p.ink_on(TEAL, bg).gamma_multiply(alpha)
}

fn draft_frame(ui: &Ui) -> egui::Frame {
    let p = theme::palette(ui);
    egui::Frame::new()
        .fill(draft_fill(p))
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(9, 6))
}

pub(in super::super) fn home_reply(ui: &mut Ui, call: &Value, worker: bool) {
    if let Some(draft) = Draft::observed(call, worker) {
        draft_frame(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                draft.heading(ui);
                draft.excerpt_label(ui, false);
            });
            draft.body(ui, 52.0_f32);
        });
    }
}

impl App {
    pub(super) fn current_reply_area(&mut self, ui: &mut Ui) {
        if self.live_board.hold.is_some()
            || !matches!(
                self.live_board.filter,
                Filter::Highlights | Filter::All | Filter::Messages
            )
        {
            return;
        }
        let mut drafts: Vec<_> = self
            .snapshot
            .active
            .iter()
            .filter(|call| call["work"] == self.work)
            .filter_map(|call| {
                let actor = s(call, "actor");
                if !self.live_board.person.is_empty() && actor != self.live_board.person {
                    return None;
                }
                Draft::observed(call, self.runner_observation.has_worker(&self.work, actor))
            })
            .collect();
        if drafts.is_empty() {
            return;
        }
        drafts.sort_unstable_by(|a, b| {
            self.label(a.actor)
                .cmp(self.label(b.actor))
                .then(a.id.cmp(b.id))
        });
        let mut selected = drafts
            .iter()
            .position(|d| d.id == self.live_board.draft_call)
            .unwrap_or(0);
        // Keep the saved timeline rows and composer generous while a reply streams.
        let visible_slots = drafts.len().min(4);
        let cols = if visible_slots >= 2 && ui.available_width() >= 540.0_f32 {
            2_usize
        } else {
            1_usize
        };
        let rows = visible_slots.div_ceil(cols);
        let available = ui.available_height().max(0.0_f32);
        let base_h = if rows > 1 { 142.0_f32 } else { 88.0_f32 };
        let max_frac = if rows > 1 { 0.42_f32 } else { 0.28_f32 };
        let height = (available * max_frac)
            .clamp(68.0_f32, base_h)
            .min((available * 0.44_f32).max(56.0_f32))
            .min(available);
        egui::TopBottomPanel::bottom(egui::Id::new(("current-public-reply", &self.work)))
            .exact_height(height)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .show_inside(ui, |ui| {
                ui.add_space(4.0_f32);
                if drafts.len() == 1 {
                    draft_frame(ui).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            drafts[0].heading(ui);
                            drafts[0].excerpt_label(ui, true);
                            if ui.available_width() > 16.0_f32 {
                                let attribution = format!(
                                    "{} · {}",
                                    self.label(drafts[0].actor),
                                    self.task_title()
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&attribution)
                                            .small()
                                            .color(theme::palette(ui).muted),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(attribution);
                            }
                        });
                        let remaining = ui.available_height().max(14.0_f32);
                        drafts[0].body(ui, remaining);
                    });
                } else {
                    // Render all concurrently streaming personas side-by-side in real time!
                    egui::ScrollArea::vertical()
                        .id_salt(("concurrent-drafts-deck", &self.work))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for chunk_start in (0..drafts.len()).step_by(cols) {
                                let chunk_end = (chunk_start + cols).min(drafts.len());
                                ui.columns(cols, |columns| {
                                    for (offset, idx) in (chunk_start..chunk_end).enumerate() {
                                        let col_ui = &mut columns[offset];
                                        col_ui.push_id(drafts[idx].id, |ui| {
                                            let resp = draft_frame(ui).show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.horizontal(|ui| {
                                                    drafts[idx].heading(ui);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(
                                                                self.label(drafts[idx].actor),
                                                            )
                                                            .strong()
                                                            .small(),
                                                        )
                                                        .truncate(),
                                                    );
                                                    drafts[idx].excerpt_label(ui, false);
                                                });
                                                let card_body_h = if rows > 1 { 42.0_f32 } else { 52.0_f32 };
                                                drafts[idx].body(ui, card_body_h);
                                            });
                                            if resp.response.clicked() {
                                                selected = idx;
                                            }
                                        });
                                    }
                                });
                                if chunk_end < drafts.len() {
                                    ui.add_space(4.0_f32);
                                }
                            }
                        });
                }
            });
        if self.live_board.draft_call != drafts[selected].id {
            self.live_board.draft_call = drafts[selected].id.to_owned();
        }
    }
}
