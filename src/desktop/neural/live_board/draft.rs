//! Display live streaming reply drafts, reasoning, and peer messages attached to active calls.
use super::*;

struct Draft<'a> {
    id: &'a str,
    actor: &'a str,
    reply_text: Option<&'a str>,
    truncated: bool,
    reasoning: Option<&'a str>,
    peer_text: Option<&'a str>,
    peer_target: Option<&'a str>,
}

impl<'a> Draft<'a> {
    fn observed(call: &'a Value, worker: bool) -> Option<Self> {
        if !worker || !matches!(call["state"].as_str(), Some("dispatched" | "probe_dispatched")) {
            return None;
        }
        let id = call["id"].as_str().filter(|id| !id.is_empty())?;
        let actor = call["actor"].as_str().filter(|id| !id.is_empty())?;
        let (reply_text, truncated) = if call["state"] == "dispatched"
            && matches!(call["stage"].as_str(), Some("ordinary" | "context_recovery"))
        {
            let reply = &call["reply_draft"];
            match reply["text"].as_str().filter(|text| !text.trim().is_empty()) {
                Some(text) => (Some(text), reply["truncated"].as_bool().unwrap_or(false)),
                None => (None, false),
            }
        } else {
            (None, false)
        };
        let reasoning = call["live_reasoning"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let peer_text = call["live_peer_text"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let peer_target = call["live_peer_target"]
            .as_str()
            .map(str::trim)
            .filter(|target| !target.is_empty() && *target != "*");
        if reply_text.is_none() && peer_text.is_none() && reasoning.is_none() {
            return None;
        }
        Some(Self {
            id,
            actor,
            reply_text,
            truncated,
            reasoning,
            peer_text,
            peer_target,
        })
    }

    fn peer_target_fallback_label(&self) -> Option<&'a str> {
        self.peer_target.map(|t| {
            if t.eq_ignore_ascii_case("user") {
                "You"
            } else {
                t
            }
        })
    }

    fn peer_heading_label(&self, peer_target_label: Option<&str>) -> String {
        if let Some(target) = peer_target_label.filter(|t| !t.trim().is_empty()) {
            format!("To {target}")
        } else if self
            .peer_text
            .is_some_and(|t| t.starts_with("Accepting") || t.starts_with("Declining"))
        {
            "Invitation response".to_owned()
        } else {
            "Peer message".to_owned()
        }
    }

    fn heading(&self, ui: &mut Ui, peer_target_label: Option<&str>) {
        let p = theme::palette(ui);
        let bg = draft_fill(p);
        if self.reply_text.is_some() {
            let ink = p.ink_on(p.accent, bg);
            theme::glyph(ui, Icon::Conversation, ink);
            ui.label(design::semibold("Draft reply", 13.0_f32).color(ink))
                .on_hover_text("Reply text received during this call.");
        } else if self.peer_text.is_some() {
            let ink = p.ink_on(p.blue, bg);
            theme::glyph(ui, Icon::Conversation, ink);
            let title = self.peer_heading_label(peer_target_label);
            ui.label(design::semibold(title, 13.0_f32).color(ink))
                .on_hover_text("Peer message received during this call.");
        } else {
            let ink = p.ink_on(p.purple, bg);
            theme::glyph(ui, Icon::Activity, ink);
            ui.label(design::italic("Thinking", 13.0_f32).color(ink))
                .on_hover_text("Live reasoning received during this call.");
        }
    }

    fn excerpt_label(&self, ui: &mut Ui, truncate: bool) {
        if !self.truncated || (truncate && ui.available_width() <= 16.0_f32) {
            return;
        }
        let mut label = egui::Label::new(
            RichText::new("Latest tail")
                .small()
                .color(theme::palette(ui).muted),
        );
        if truncate {
            label = label.truncate();
        }
        ui.add(label)
            .on_hover_text("Showing the latest 4 KB tail of this live reply.");
    }

    fn body(&self, ui: &mut Ui, height: f32, peer_target_label: Option<&str>, shrink_y: bool) {
        let font = egui::FontId::proportional(14.0_f32);
        let line_height = ui.fonts_mut(|fonts| fonts.row_height(&font)).max(1.0_f32);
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
            .auto_shrink([false, shrink_y])
            .stick_to_bottom(!reading)
            .show(ui, |ui| {
                let p = theme::palette(ui);
                let bg = draft_fill(p);
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    let has_reply = self.reply_text.is_some();
                    let show_peer = self
                        .peer_text
                        .filter(|peer| self.reply_text.is_none_or(|reply| reply.trim() != *peer));
                    let has_message = has_reply || show_peer.is_some();

                    if let Some(reasoning) = self.reasoning {
                        let think_hdr_col = p.ink_on(p.purple, bg);
                        let think_text_col = p
                            .text
                            .lerp_to_gamma(p.muted, if p.dark { 0.18_f32 } else { 0.14_f32 });
                        if has_message {
                            ui.add(
                                egui::Label::new(
                                    design::italic("Thinking", theme::SMALL_TEXT)
                                        .color(think_hdr_col),
                                )
                                .selectable(false),
                            );
                        }
                        ui.add(
                            egui::Label::new(
                                design::italic(reasoning, theme::BODY_TEXT).color(think_text_col),
                            )
                            .wrap(),
                        );
                        if has_message {
                            ui.add_space(4.0_f32);
                            ui.separator();
                            ui.add_space(2.0_f32);
                        }
                    }

                    if let Some(peer_text) = show_peer {
                        if self.reasoning.is_some() || has_reply {
                            let peer_hdr = self.peer_heading_label(peer_target_label);
                            ui.add(
                                egui::Label::new(
                                    design::semibold(peer_hdr, theme::SMALL_TEXT)
                                        .color(p.ink_on(p.blue, bg)),
                                )
                                .selectable(false),
                            );
                        }
                        document::message_markdown(ui, peer_text);
                        if has_reply {
                            ui.add_space(4.0_f32);
                            ui.separator();
                            ui.add_space(2.0_f32);
                        }
                    }

                    if let Some(reply_text) = self.reply_text {
                        if self.reasoning.is_some() || show_peer.is_some() {
                            ui.add(
                                egui::Label::new(
                                    design::semibold("Reply", theme::SMALL_TEXT)
                                        .color(p.ink_on(p.accent, bg)),
                                )
                                .selectable(false),
                            );
                        }
                        document::message_markdown(ui, reply_text);
                    }

                    let caret_tone = if has_reply {
                        TEAL
                    } else if show_peer.is_some() {
                        p.blue
                    } else {
                        p.purple
                    };
                    let caret_col = phosphor_caret_color(ui, p, bg, caret_tone);
                    let status_label = if has_message { "streaming" } else { "thinking" };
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
                                RichText::new(status_label)
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(p.ink_on(caret_tone, bg)),
                            )
                            .selectable(false),
                        );
                    });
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

fn phosphor_caret_color(ui: &Ui, p: theme::Palette, bg: Color32, tone: Color32) -> Color32 {
    let t = ui.input(|i| i.time);
    let pulse = ((t * 2.8_f64).sin() as f32) * 0.5_f32 + 0.5_f32;
    ui.ctx()
        .request_repaint_after(design::calm_animation_interval(65));
    let alpha = 0.28_f32 + 0.68_f32 * pulse;
    p.ink_on(tone, bg).gamma_multiply(alpha)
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
        let peer_target_label = draft.peer_target_fallback_label();
        draft_frame(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                draft.heading(ui, peer_target_label);
                draft.excerpt_label(ui, false);
            });
            draft.body(ui, 140.0_f32, peer_target_label, true);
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
        // Keep the saved timeline rows and composer generous while a stream runs.
        let visible_slots = drafts.len().min(4);
        let cols = if visible_slots >= 2 && ui.available_width() >= 540.0_f32 {
            2_usize
        } else {
            1_usize
        };
        let rows = visible_slots.div_ceil(cols);
        let available = ui.available_height().max(0.0_f32);
        let base_h = if rows > 1 { 280.0_f32 } else { 260.0_f32 };
        let max_frac = if rows > 1 { 0.48_f32 } else { 0.42_f32 };
        let height = (available * max_frac)
            .clamp(160.0_f32, base_h)
            .min((available * 0.52_f32).max(56.0_f32))
            .min(available);
        egui::TopBottomPanel::bottom(egui::Id::new(("current-public-reply", &self.work)))
            .exact_height(height)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .show_inside(ui, |ui| {
                ui.add_space(4.0_f32);
                if drafts.len() == 1 {
                    let peer_target_label = drafts[0].peer_target.map(|t| {
                        if t.eq_ignore_ascii_case("user") {
                            "You"
                        } else {
                            self.label(t)
                        }
                    });
                    draft_frame(ui).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            drafts[0].heading(ui, peer_target_label);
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
                        drafts[0].body(ui, remaining, peer_target_label, false);
                    });
                } else {
                    // Render all concurrently streaming personas side-by-side in real time!
                    let card_body_h = if rows > 1 {
                        (height * 0.52_f32).clamp(120.0_f32, 168.0_f32)
                    } else {
                        (height - 46.0_f32).clamp(120.0_f32, 220.0_f32)
                    };
                    egui::ScrollArea::vertical()
                        .id_salt(("concurrent-drafts-deck", &self.work))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for chunk_start in (0..drafts.len()).step_by(cols) {
                                let chunk_end = (chunk_start + cols).min(drafts.len());
                                ui.columns(cols, |columns| {
                                    for (offset, idx) in (chunk_start..chunk_end).enumerate() {
                                        let col_ui = &mut columns[offset];
                                        let peer_target_label = drafts[idx].peer_target.map(|t| {
                                            if t.eq_ignore_ascii_case("user") {
                                                "You"
                                            } else {
                                                self.label(t)
                                            }
                                        });
                                        col_ui.push_id(drafts[idx].id, |ui| {
                                            let resp = draft_frame(ui).show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.horizontal(|ui| {
                                                    drafts[idx].heading(ui, peer_target_label);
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
                                                drafts[idx].body(
                                                    ui,
                                                    card_body_h,
                                                    peer_target_label,
                                                    false,
                                                );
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
