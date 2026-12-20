//! Orbital Inter-Persona Flow & Bond Observatory.
//! Each connection represents recorded contact & real `FlowLedger` traffic from the selected persona's perspective.
use super::*;
use super::super::geom::{
    cubic_bezier_point, cubic_bezier_tangent, paint_bezier_curve, point_to_bezier_dist_sq,
};
use crate::desktop::flow::{FlowLedger, PairFlowEdge};

const PAGE_SIZE: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccountStatus {
    Current,
    Retired,
    None,
}

impl AccountStatus {
    fn from_row(row: &Value) -> Self {
        match row["note"]["status"].as_str() {
            Some("current") => Self::Current,
            Some("retired") => Self::Retired,
            _ => Self::None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Current => "Saved peer note",
            Self::Retired => "Retired peer note",
            Self::None => "No peer note yet",
        }
    }

    fn short_label(self) -> &'static str {
        match self {
            Self::Current => "Saved note",
            Self::Retired => "Retired note",
            Self::None => "No peer note yet",
        }
    }
}

struct MapContact {
    person: Contact,
    label: String,
    name: String,
    role: &'static str,
    sent: u64,
    received: u64,
    shared: u64,
    activity_count: u64,
    note_status: AccountStatus,
    latest: Option<String>,
}

#[derive(Default)]
pub(super) struct Map {
    filter: String,
    page: usize,
    source: Option<Arc<Vec<Value>>>,
    names_gen: u64,
    matches: Vec<MapContact>,
    pub detail: bool,
}

/// Strip inline markdown syntax cleanly via `document::excerpt` so correspondence
/// previews never leak raw `**`, `#`, backtick, or link markers.
pub(super) fn strip_inline_markdown(raw: &str) -> String {
    document::excerpt(raw, raw.len().max(1))
}

/// True when a contact represents an operator or non-persona actor (`studio-evaluator`, `user`, etc.)
/// that should use calm dark-glass / neutral styling rather than a loud persona hue.
pub(super) fn is_non_persona(contact: &Contact) -> bool {
    contact.kind == Kind::Operator
        || matches!(
            contact.id.to_ascii_lowercase().as_str(),
            "user" | "studio-evaluator" | "operator" | "human" | "requester"
        )
}

/// Calm neutral slate ink for non-persona / operator lanes and pills.
pub(super) fn operator_neutral_ink(p: theme::Palette) -> Color32 {
    if p.dark {
        p.muted.lerp_to_gamma(p.text, 0.34_f32)
    } else {
        p.muted.lerp_to_gamma(p.text, 0.24_f32)
    }
}

/// Opaque calm dark-glass (dark mode) or light-vellum (light mode) fill for operator pills and crests.
pub(super) fn operator_glass_fill(p: theme::Palette, focused: bool) -> Color32 {
    let base = if p.dark {
        p.plinth
            .lerp_to_gamma(p.panel, if focused { 0.74_f32 } else { 0.50_f32 })
    } else {
        p.panel
            .lerp_to_gamma(p.field, if focused { 0.14_f32 } else { 0.36_f32 })
    };
    Color32::from_rgb(base.r(), base.g(), base.b())
}

/// Collapse whitespace and truncate strictly on a whole-word boundary (zero mid-word slicing
/// unless a single unbroken token exceeds `max_chars`), trimming dangling punctuation before `'…'`.
pub(super) fn truncate_words_clean(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 || collapsed.is_empty() {
        return String::new();
    }
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut out = String::with_capacity(collapsed.len().min(max_chars + 4));
    let mut used = 0usize;
    for word in collapsed.split(' ') {
        let wlen = word.chars().count();
        if used == 0 {
            if wlen <= max_chars {
                out.push_str(word);
                used = wlen;
            } else {
                let take_n = max_chars.saturating_sub(1).max(1);
                out.extend(word.chars().take(take_n));
                break;
            }
        } else if used + 1 + wlen <= max_chars {
            out.push(' ');
            out.push_str(word);
            used += 1 + wlen;
        } else {
            break;
        }
    }
    let trimmed = out.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, ',' | ';' | ':' | '—' | '–' | '-' | '(' | '[')
    });
    let mut result = if trimmed.is_empty() {
        out.trim_end().to_owned()
    } else {
        trimmed.to_owned()
    };
    result.push('…');
    result
}

/// Lay out a single line of text truncated strictly on whole-word boundaries to fit `max_width`.
pub(super) fn fit_single_line_words(
    ui: &Ui,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> Arc<egui::Galley> {
    let cleaned: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let layout = |s: String| ui.painter().layout_no_wrap(s, font.clone(), color);
    let full = layout(cleaned.clone());
    if full.size().x <= max_width {
        return full;
    }
    let words: Vec<&str> = cleaned.split(' ').collect();
    if words.len() <= 1 || max_width <= 24.0_f32 {
        return egui::WidgetText::from(RichText::new(cleaned).font(font).color(color))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                max_width,
                egui::FontSelection::Default,
            );
    }
    let build_prefix = |n: usize| -> String {
        let joined = words[..n].join(" ");
        let trimmed = joined.trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, ',' | ';' | ':' | '—' | '–' | '-' | '(' | '[')
        });
        let mut s = if trimmed.is_empty() {
            joined
        } else {
            trimmed.to_owned()
        };
        s.push('…');
        if s.contains('“') && !s.ends_with('”') {
            s.push('”');
        }
        s
    };
    let mut lo = 1usize;
    let mut hi = words.len() - 1;
    let mut best: Option<Arc<egui::Galley>> = None;
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let g = layout(build_prefix(mid));
        if g.size().x <= max_width {
            best = Some(g);
            lo = mid + 1;
        } else {
            if mid == 1 {
                break;
            }
            hi = mid - 1;
        }
    }
    best.unwrap_or_else(|| {
        egui::WidgetText::from(RichText::new(cleaned).font(font).color(color)).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_width,
            egui::FontSelection::Default,
        )
    })
}

/// Format an encounter quote with an explicit speaker prefix (`Mira: “…”`) and pixel-accurate
/// whole-word truncation to at most `max_rows` wrapped lines (zero mid-word slicing).
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_speaker_quote(
    ui: &mut Ui,
    speaker: &str,
    speaker_color: Color32,
    raw_quote: &str,
    max_rows: usize,
    body_size: f32,
    body_color: Color32,
    selectable: bool,
) -> egui::Response {
    let max_width = ui.available_width().max(80.0_f32);
    let clean = strip_inline_markdown(raw_quote);
    let stripped = clean
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '“' | '”'))
        .trim();
    let words: Vec<&str> = stripped.split_whitespace().collect();
    let speaker_font = FontId::new(body_size, theme::font_semibold());
    let body_font = FontId::proportional(body_size);

    let make_job = |body_str: String| -> egui::text::LayoutJob {
        let mut job = egui::text::LayoutJob::default();
        job.wrap.max_width = max_width;
        if !speaker.is_empty() {
            job.append(
                &format!("{speaker}: "),
                0.0_f32,
                egui::TextFormat {
                    font_id: speaker_font.clone(),
                    color: speaker_color,
                    ..Default::default()
                },
            );
        }
        job.append(
            &body_str,
            0.0_f32,
            egui::TextFormat {
                font_id: body_font.clone(),
                color: body_color,
                ..Default::default()
            },
        );
        job
    };
    let format_prefix = |n: usize| -> String {
        let joined = words[..n].join(" ");
        let trimmed = joined.trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, ',' | ';' | ':' | '—' | '–' | '-' | '(' | '[')
        });
        let stem = if trimmed.is_empty() {
            joined.as_str()
        } else {
            trimmed
        };
        format!("“{stem}…”")
    };
    let measure_rows = |job: &egui::text::LayoutJob| -> usize {
        ui.painter().layout_job(job.clone()).rows.len()
    };

    let capped_len = words.len().min(64);
    let chosen_job = if words.is_empty() {
        make_job(String::new())
    } else {
        let initial = if words.len() <= 64 {
            make_job(format!("“{}”", words.join(" ")))
        } else {
            make_job(format_prefix(capped_len))
        };
        if measure_rows(&initial) <= max_rows {
            initial
        } else {
            let mut lo = 1usize;
            let mut hi = capped_len.saturating_sub(1).max(1);
            let mut best = make_job(format_prefix(1));
            while lo <= hi {
                let mid = (lo + hi) / 2;
                let cand = make_job(format_prefix(mid));
                if measure_rows(&cand) <= max_rows {
                    best = cand;
                    lo = mid + 1;
                } else {
                    if mid == 1 {
                        break;
                    }
                    hi = mid - 1;
                }
            }
            best
        }
    };
    ui.add(egui::Label::new(chosen_job).wrap().selectable(selectable))
}

pub(super) fn paint_operator_crest(ui: &Ui, rect: egui::Rect, p: theme::Palette) {
    let painter = ui.painter();
    let center = rect.center();
    let r = (rect.width().min(rect.height()) * 0.5_f32).max(4.0_f32);
    let fill = operator_glass_fill(p, false);
    let rim = p.border.lerp_to_gamma(p.muted, if p.dark { 0.42_f32 } else { 0.34_f32 });
    let icon_col = p.ink_on(p.muted, fill);
    painter.circle_filled(center, r, fill);
    painter.circle_stroke(center, r - 0.75_f32, Stroke::new(1.2_f32, rim));
    let icon_rect = egui::Rect::from_center_size(center, egui::Vec2::splat(r * 1.12_f32));
    theme::paint_icon(painter, icon_rect, theme::Icon::People, icon_col);
}

impl Map {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        names: &NameCache,
        owner: &str,
        work: Option<&str>,
        contacts: &Arc<Vec<Value>>,
        events: &[Value],
        flow: &FlowLedger,
        active_selected: Option<&Contact>,
        docked: bool,
        page_scrolls: bool,
        paint_sigil: &dyn Fn(&Ui, egui::Rect, &str),
        color_for: &dyn Fn(&str) -> Color32,
        state_for: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Action> {
        let viewport_h = (!page_scrolls).then(|| ui.available_height());
        people::scroll_section(ui, ("correspondence-map", owner), page_scrolls, |ui| {
            self.contacts(
                ui,
                names,
                owner,
                work,
                contacts,
                events,
                flow,
                active_selected,
                docked,
                viewport_h,
                paint_sigil,
                color_for,
                state_for,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn contacts(
        &mut self,
        ui: &mut Ui,
        names: &NameCache,
        owner: &str,
        work: Option<&str>,
        contacts: &Arc<Vec<Value>>,
        events: &[Value],
        flow: &FlowLedger,
        active_selected: Option<&Contact>,
        docked: bool,
        viewport_h: Option<f32>,
        paint_sigil: &dyn Fn(&Ui, egui::Rect, &str),
        color_for: &dyn Fn(&str) -> Color32,
        state_for: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Action> {
        if contacts.is_empty() {
            ui.weak("No named contacts have been recorded yet.");
            return None;
        }
        let content_top_y = ui.cursor().top();
        let show_search = contacts.len() > 6 || !self.filter.is_empty();
        let changed = if show_search {
            let search_w = ui.available_width().min(340.0_f32);
            ui.scope(|ui| {
                ui.set_max_width(search_w);
                design::search_field(
                    ui,
                    &mut self.filter,
                    "Find a person or operator…",
                    ("correspondence-map-search", owner),
                )
            })
            .inner
        } else {
            false
        };
        if changed
            || self.names_gen != names.generation
            || !self
                .source
                .as_ref()
                .is_some_and(|prior| Arc::ptr_eq(prior, contacts))
        {
            if changed {
                self.page = 0;
            }
            self.source = Some(Arc::clone(contacts));
            self.names_gen = names.generation;
            let query = self.filter.trim().to_lowercase();
            self.matches = contacts
                .iter()
                .filter_map(|row| {
                    let person: Contact =
                        serde_json::from_value(row["counterpart"].clone()).ok()?;
                    let label = names.contact_label(&person);
                    if !query.is_empty()
                        && !label.to_lowercase().contains(&query)
                        && !person.id.to_lowercase().contains(&query)
                    {
                        return None;
                    }
                    let (display, role_name) = match person.kind {
                        Kind::Persona => (names.persona(&person.id).to_owned(), "Persona"),
                        Kind::Operator => (person.id.clone(), "Operator"),
                    };
                    Some(MapContact {
                        person,
                        label,
                        name: display,
                        role: role_name,
                        sent: row["sent"].as_u64()?,
                        received: row["received"].as_u64()?,
                        shared: row["shared_in_activity"].as_u64()?,
                        activity_count: row["activity_count"].as_u64().unwrap_or(0),
                        note_status: AccountStatus::from_row(row),
                        latest: row["latest_encounter"].as_str().map(str::to_owned),
                    })
                })
                .collect();
        }
        if self.matches.is_empty() {
            ui.weak("No matching contacts.");
            return None;
        }
        let total = self.matches.len();
        self.page = self.page.min((total - 1) / PAGE_SIZE);
        let start = self.page * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(total);
        let visible = &self.matches[start..end];
        if show_search {
            ui.add_space(6.0_f32);
        }
        let used_above_graph = (ui.cursor().top() - content_top_y).max(0.0_f32);
        let fold_room = viewport_h.map(|vh| vh - used_above_graph - 6.0_f32);
        let selected = if ui.available_width() >= 340.0_f32 {
            graph(
                ui,
                visible,
                names,
                owner,
                work,
                names.persona(owner),
                events,
                flow,
                active_selected,
                docked,
                fold_room,
                paint_sigil,
                color_for,
                state_for,
            )
        } else {
            let mut selected = None;
            for contact in visible {
                let (rect, resp) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 56.0_f32),
                    egui::Sense::click(),
                );
                paint_contact_card(ui, rect, contact, resp.hovered(), paint_sigil, color_for);
                if resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_ui(|ui| {
                        ui.label(format!(
                            "Read exchanges with {} · {}",
                            contact.label,
                            contact.note_status.label()
                        ));
                    })
                    .clicked()
                {
                    selected = Some(Action::Select(contact.person.clone()));
                }
                ui.add_space(5.0_f32);
            }
            selected
        };
        ui.add_space(6.0_f32);
        if total > PAGE_SIZE {
            let range = format!("{}–{end} of {total}", start + 1);
            let (prev, next) = design::editorial_pager(ui, &range, start > 0, end < total);
            if prev {
                self.page -= 1;
            } else if next {
                self.page += 1;
            }
        }
        let p = theme::palette(ui);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Sent and received count addressed exchanges. Shared counts contributions visible in a common activity.",
                )
                .size(11.5_f32)
                .color(p.muted_subtle()),
            )
            .wrap(),
        );
        let encounter = if docked {
            None
        } else {
            latest_encounters(ui, visible, events, names, paint_sigil, color_for)
        };
        selected.or(encounter)
    }
}

fn paint_contact_card(
    ui: &Ui,
    rect: egui::Rect,
    contact: &MapContact,
    hovered: bool,
    paint_sigil: &dyn Fn(&Ui, egui::Rect, &str),
    color_for: &dyn Fn(&str) -> Color32,
) {
    let p = theme::palette(ui);
    let painter = ui.painter_at(rect);
    let is_op = is_non_persona(&contact.person);
    let accent = if is_op {
        operator_neutral_ink(p)
    } else {
        p.ink(color_for(&contact.person.id))
    };
    let fill = if is_op {
        operator_glass_fill(p, hovered)
    } else if hovered {
        p.hover
    } else {
        p.panel
    };
    let border = if hovered {
        accent.gamma_multiply(0.75_f32)
    } else {
        p.border
    };
    painter.rect(
        rect,
        8.0_f32,
        fill,
        Stroke::new(if hovered { 1.3_f32 } else { 1.0_f32 }, border),
        egui::StrokeKind::Inside,
    );
    let icon_side = 34.0_f32;
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 10.0_f32 + icon_side * 0.5_f32, rect.center().y),
        egui::Vec2::splat(icon_side),
    );
    if is_op {
        paint_operator_crest(ui, icon_rect, p);
    } else {
        paint_sigil(ui, icon_rect, &contact.person.id);
    }
    paint_account_ring(&painter, icon_rect.center(), 19.5_f32, contact.note_status, p);
    let text_x = icon_rect.right() + 10.0_f32;
    let max_text_w = (rect.right() - text_x - 10.0_f32).max(40.0_f32);
    let name_galley = egui::WidgetText::from(
        RichText::new(format!("{} · {}", contact.name, contact.role))
            .size(14.5_f32)
            .color(p.text),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_text_w,
        egui::FontSelection::Default,
    );
    painter.galley(
        egui::pos2(text_x, rect.top() + 11.0_f32),
        name_galley,
        p.text,
    );
    let counts = format!(
        "{} sent · {} received · {} shared",
        contact.sent, contact.received, contact.shared
    );
    let counts_galley = egui::WidgetText::from(
        RichText::new(counts)
            .monospace()
            .size(11.5_f32)
            .color(p.muted),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_text_w,
        egui::FontSelection::Default,
    );
    painter.galley(
        egui::pos2(text_x, rect.bottom() - 22.0_f32),
        counts_galley,
        p.muted,
    );
}

fn latest_encounters(
    ui: &mut Ui,
    contacts: &[MapContact],
    events: &[Value],
    names: &NameCache,
    paint_sigil: &dyn Fn(&Ui, egui::Rect, &str),
    color_for: &dyn Fn(&str) -> Color32,
) -> Option<Action> {
    let mut entries: Vec<_> = contacts
        .iter()
        .filter_map(|contact| {
            let reference = contact.latest.as_deref()?;
            Some((contact, reference, reader::event(events, reference)))
        })
        .collect();
    if entries.is_empty() {
        return None;
    }
    entries.sort_by_key(|(_, _, event)| std::cmp::Reverse(event.and_then(|e| e["event"].as_i64())));
    let p = theme::palette(ui);
    ui.add_space(14.0_f32);
    eyebrow(ui, "Latest encounter with each contact");
    ui.add_space(4.0_f32);
    let mut action = None;
    for (contact, reference, event) in entries {
        ui.push_id(("latest-encounter", reference), |ui| {
            let card_id = ui.id().with("card-hover");
            let is_op = is_non_persona(&contact.person);
            let accent = if is_op {
                operator_neutral_ink(p)
            } else {
                p.ink(color_for(&contact.person.id))
            };
            let extract_clean = event.and_then(|ev| {
                let body = &ev["body"];
                [
                    "text",
                    "reason",
                    "title",
                    "contribution",
                    "finding",
                    "description",
                ]
                .iter()
                .find_map(|key| body[*key].as_str().filter(|v| !v.trim().is_empty()))
                .map(strip_inline_markdown)
            });
            let bg_slot = ui.painter().add(egui::Shape::Noop);
            let frame_resp = egui::Frame::new()
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::NONE)
                .corner_radius(7)
                .inner_margin(egui::Margin::symmetric(11, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        let (sig_rect, _) = ui.allocate_exact_size(
                            egui::vec2(22.0_f32, 22.0_f32),
                            egui::Sense::hover(),
                        );
                        if is_op {
                            paint_operator_crest(ui, sig_rect, p);
                        } else {
                            paint_sigil(ui, sig_rect, &contact.person.id);
                        }
                        ui.add(
                            egui::Label::new(
                                design::semibold(contact.label.as_str(), 15.0_f32).color(p.text),
                            )
                            .selectable(false),
                        );
                        let (kind, sender_ink) = match event {
                            Some(e) => {
                                let actor_id = s(e, "actor");
                                let actor_is_op = e["invocation"].is_null()
                                    || matches!(
                                        actor_id.to_ascii_lowercase().as_str(),
                                        "user" | "studio-evaluator" | "operator"
                                    );
                                let col = if actor_is_op {
                                    operator_neutral_ink(p)
                                } else {
                                    p.ink(color_for(actor_id))
                                };
                                (
                                    format!(
                                        "{} from {}",
                                        title(s(e, "kind")),
                                        reader::sender(names, e)
                                    ),
                                    col,
                                )
                            }
                            None => ("Open exchange".to_owned(), p.ink(TEAL)),
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(kind)
                                    .size(theme::SMALL_TEXT)
                                    .color(sender_ink),
                            )
                            .selectable(false),
                        );
                        if let Some(ev) = event {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(s(ev, "created_utc"))
                                        .monospace()
                                        .size(11.0_f32)
                                        .color(p.muted),
                                )
                                .selectable(false),
                            );
                        }
                    });
                    if let Some(clean) = &extract_clean {
                        let (speaker_name, speaker_col) = match event {
                            Some(ev) => {
                                let raw_sender = reader::sender(names, ev);
                                let short = raw_sender
                                    .strip_suffix(" · operator")
                                    .unwrap_or(&raw_sender)
                                    .to_owned();
                                let actor_id = s(ev, "actor");
                                let actor_is_op = ev["invocation"].is_null()
                                    || matches!(
                                        actor_id.to_ascii_lowercase().as_str(),
                                        "user" | "studio-evaluator" | "operator"
                                    );
                                let col = if actor_is_op {
                                    operator_neutral_ink(p)
                                } else {
                                    p.ink(color_for(actor_id))
                                };
                                (short, col)
                            }
                            None => (contact.name.clone(), accent),
                        };
                        ui.add_space(3.0_f32);
                        paint_speaker_quote(
                            ui,
                            &speaker_name,
                            speaker_col,
                            clean,
                            2,
                            theme::SMALL_TEXT,
                            p.muted,
                            false,
                        );
                    }
                })
                .response;
            let click_resp = ui
                .interact(frame_resp.rect, card_id, egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_ui(|ui| {
                    if let Some(clean) = &extract_clean {
                        ui.label(truncate_words_clean(clean, 480));
                        ui.add_space(4.0_f32);
                    }
                    ui.label(RichText::new(reference).monospace().size(11.0_f32).color(p.muted));
                });
            let is_hovered = click_resp.hovered() || click_resp.has_focus();
            let fill = if is_hovered { p.hover } else { p.panel };
            let border = if is_hovered {
                accent.gamma_multiply(0.70_f32)
            } else {
                p.border
            };
            let stroke = Stroke::new(if is_hovered { 1.2_f32 } else { 1.0_f32 }, border);
            let corner = egui::CornerRadius::same(7);
            ui.painter().set(
                bg_slot,
                egui::Shape::Vec(vec![
                    egui::epaint::RectShape::filled(frame_resp.rect, corner, fill).into(),
                    egui::epaint::RectShape::stroke(
                        frame_resp.rect,
                        corner,
                        stroke,
                        egui::StrokeKind::Inside,
                    )
                    .into(),
                ]),
            );
            if click_resp.clicked() {
                action = Some(Action::Inspect(reference.to_owned()));
            }
        });
        ui.add_space(6.0_f32);
    }
    action
}

/// Paint an enlarged swept directional chevron (`wing_span >= 6.4px`) aligned with the
/// Bezier curve tangent at `t`, with a crisp canvas-colored micro-halo so it pops over ribbons.
fn paint_directional_chevron(
    painter: &egui::Painter,
    ctrl: [egui::Pos2; 4],
    t: f32,
    forward: bool,
    wing_span: f32,
    color: Color32,
    halo_fill: Color32,
) {
    let pos = cubic_bezier_point(ctrl, t);
    let raw_tang = cubic_bezier_tangent(ctrl, t);
    let len = raw_tang.length();
    if len <= 1e-4_f32 {
        return;
    }
    let dir = (raw_tang / len) * if forward { 1.0_f32 } else { -1.0_f32 };
    let perp = egui::vec2(-dir.y, dir.x);
    let span = wing_span.max(6.4_f32);
    let half_wing = span * 0.5_f32;
    let length = span * 1.12_f32;
    let tip = pos + dir * (length * 0.56_f32);
    let back = pos - dir * (length * 0.44_f32);
    let notch = pos - dir * (length * 0.22_f32);
    let halo_pts = vec![
        tip + dir * 1.1_f32,
        back + perp * (half_wing + 1.1_f32) - dir * 0.7_f32,
        back - perp * (half_wing + 1.1_f32) - dir * 0.7_f32,
    ];
    painter.add(egui::Shape::convex_polygon(halo_pts, halo_fill, Stroke::NONE));
    painter.add(egui::Shape::convex_polygon(
        vec![tip, back + perp * half_wing, notch],
        color,
        Stroke::NONE,
    ));
    painter.add(egui::Shape::convex_polygon(
        vec![tip, notch, back - perp * half_wing],
        color,
        Stroke::NONE,
    ));
}

/// Paint a crisp inline mid-arc count badge (`×104` / `×91`) with an opaque dark-glass (dark mode)
/// or light-vellum (light mode) knockout pill so curves never bleed through digits.
fn paint_arc_count_badge(
    painter: &egui::Painter,
    rect: egui::Rect,
    galley: Arc<egui::Galley>,
    hue: Color32,
    is_focused: bool,
    dimmed: bool,
    palette: theme::Palette,
) {
    let base = if palette.dark {
        palette
            .field
            .lerp_to_gamma(palette.panel, if is_focused { 0.88_f32 } else { 0.68_f32 })
    } else {
        palette
            .panel
            .lerp_to_gamma(palette.canvas, if is_focused { 0.08_f32 } else { 0.22_f32 })
    };
    let fill = Color32::from_rgb(base.r(), base.g(), base.b());
    // 1.5px opaque canvas knockout behind pill so arc stroke cleanly breaks around the badge.
    painter.rect_filled(rect.expand(1.5_f32), 6.5_f32, palette.field);
    let border_col = if is_focused {
        hue.gamma_multiply(0.88_f32)
    } else if dimmed {
        palette.border.lerp_to_gamma(hue, 0.28_f32)
    } else {
        palette.border.lerp_to_gamma(hue, 0.56_f32)
    };
    painter.rect(
        rect,
        5.5_f32,
        fill,
        Stroke::new(if is_focused { 1.15_f32 } else { 0.9_f32 }, border_col),
        egui::StrokeKind::Inside,
    );
    let fg = if dimmed {
        palette.ink_on(hue, fill).lerp_to_gamma(palette.muted, 0.35_f32)
    } else {
        palette.ink_on(hue, fill)
    };
    let sz = galley.size();
    painter.galley(
        egui::pos2(
            rect.center().x - sz.x * 0.5_f32,
            rect.center().y - sz.y * 0.5_f32,
        ),
        galley,
        fg,
    );
}

fn paint_account_ring(
    painter: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    status: AccountStatus,
    p: theme::Palette,
) {
    match status {
        AccountStatus::Current => {
            painter.circle_stroke(center, radius, Stroke::new(2.0_f32, p.ink(TEAL)));
        }
        AccountStatus::Retired => {
            let dashes = 14usize;
            let step = std::f32::consts::TAU / dashes as f32;
            let span = step * 0.52_f32;
            let stroke = Stroke::new(1.8_f32, p.muted.gamma_multiply(0.85_f32));
            for i in 0..dashes {
                let a0 = i as f32 * step - std::f32::consts::FRAC_PI_2;
                let a1 = a0 + span;
                let p0 = center + egui::vec2(a0.cos() * radius, a0.sin() * radius);
                let p1 = center + egui::vec2(a1.cos() * radius, a1.sin() * radius);
                painter.line_segment([p0, p1], stroke);
            }
        }
        AccountStatus::None => {}
    }
}

fn is_recent_timestamp(created: i64, window_secs: i64) -> bool {
    if created <= 0 {
        return false;
    }
    let Ok(now_dur) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return false;
    };
    let created_secs = if created > 1_000_000_000_000 {
        created / 1000
    } else {
        created
    };
    let age = (now_dur.as_secs() as i64).saturating_sub(created_secs);
    (0..=window_secs).contains(&age)
}

fn orbital_angles_deg(count: usize) -> &'static [f32] {
    match count {
        0 => &[],
        1 => &[-26.0_f32],
        2 => &[-154.0_f32, -26.0_f32],
        3 => &[-152.0_f32, -90.0_f32, -28.0_f32],
        4 => &[-154.0_f32, -26.0_f32, 22.0_f32, 158.0_f32],
        5 => &[-154.0_f32, -90.0_f32, -26.0_f32, 22.0_f32, 158.0_f32],
        6 => &[-158.0_f32, -116.0_f32, -64.0_f32, -22.0_f32, 20.0_f32, 160.0_f32],
        7 => &[
            -160.0_f32, -124.0_f32, -90.0_f32, -56.0_f32, -20.0_f32, 20.0_f32, 160.0_f32,
        ],
        _ => &[
            -160.0_f32, -124.0_f32, -56.0_f32, -20.0_f32, 16.0_f32, 46.0_f32, 134.0_f32,
            164.0_f32,
        ],
    }
}

/// Build a cubic Bezier lane between `origin` (center) and `target` (satellite) with angular
/// entry/exit port offsets clamped cleanly in `±[24°, 28°]` so opposing directional arcs
/// separate crisply and never cross behind satellite or center node labels.
fn make_dual_lane_ctrl(
    origin: egui::Pos2,
    target: egui::Pos2,
    r_start: f32,
    r_end: f32,
    lane_sign: f32,
    offset_deg: f32,
    avoid_rect: Option<egui::Rect>,
) -> [egui::Pos2; 4] {
    let delta = target - origin;
    let dist = delta.length().max(1.0_f32);
    let dir = delta / dist;
    let perp = egui::vec2(-dir.y, dir.x);
    let theta = offset_deg.clamp(24.0_f32, 28.0_f32).to_radians();
    let (sin_t, cos_t) = theta.sin_cos();

    let start_dir = dir * cos_t + perp * (lane_sign * sin_t);
    let end_port_dir = -dir * cos_t + perp * (lane_sign * sin_t);

    let p0 = origin + start_dir * r_start;
    let p3 = target + end_port_dir * r_end;
    let chord_len = (p3 - p0).length().max(1.0_f32);
    let mut handle = (chord_len * 0.35_f32).clamp(14.0_f32, 82.0_f32);

    if let Some(block) = avoid_rect {
        let inflated = block.expand(3.0_f32);
        for _ in 0..4 {
            let c1 = p0 + start_dir * handle;
            let c2 = p3 + end_port_dir * handle;
            let ctrl = [p0, c1, c2, p3];
            let hits = (1..12).any(|i| {
                inflated.contains(cubic_bezier_point(ctrl, i as f32 / 12.0_f32))
            });
            if !hits {
                return ctrl;
            }
            handle *= 0.72_f32;
        }
    }

    let c1 = p0 + start_dir * handle;
    let c2 = p3 + end_port_dir * handle;
    [p0, c1, c2, p3]
}

#[allow(clippy::too_many_arguments)]
fn paint_observatory_legend(
    painter: &egui::Painter,
    min_x: f32,
    right_x: f32,
    cy: f32,
    owner_name: &str,
    owner_ink: Color32,
    peer_label: &str,
    peer_compact_label: &str,
    peer_ink: Color32,
    teal_ink: Color32,
    palette: theme::Palette,
) {
    let owner_short = owner_name
        .split_whitespace()
        .next()
        .unwrap_or(owner_name);
    let owner_label = format!("From {}", truncate_words_clean(owner_short, 14));
    let font = FontId::proportional(10.0_f32);

    enum Swatch {
        Line(Color32),
        Ring(Color32),
    }
    struct Entry {
        swatch: Swatch,
        galley: Arc<egui::Galley>,
    }

    let build_entries = |items: &[(Swatch, String)]| -> (Vec<Entry>, f32) {
        let mut out = Vec::with_capacity(items.len());
        let mut total_w = 0.0_f32;
        for (i, (swatch, text)) in items.iter().enumerate() {
            if i > 0 {
                total_w += 10.0_f32;
            }
            let galley = painter.layout_no_wrap(text.clone(), font.clone(), palette.muted);
            let sw = match swatch {
                Swatch::Line(_) => 11.0_f32,
                Swatch::Ring(_) => 9.0_f32,
            };
            total_w += sw + 4.0_f32 + galley.size().x;
            let sw_copy = match swatch {
                Swatch::Line(c) => Swatch::Line(*c),
                Swatch::Ring(c) => Swatch::Ring(*c),
            };
            out.push(Entry {
                swatch: sw_copy,
                galley,
            });
        }
        (out, total_w)
    };

    let avail = right_x - min_x;
    if avail < 80.0_f32 {
        return;
    }
    let full_spec = [
        (Swatch::Line(owner_ink), owner_label.clone()),
        (Swatch::Line(peer_ink), peer_label.to_owned()),
        (Swatch::Ring(teal_ink), "Saved peer note".to_owned()),
    ];
    let compact_spec = [
        (Swatch::Line(owner_ink), owner_label.clone()),
        (Swatch::Line(peer_ink), peer_compact_label.to_owned()),
        (Swatch::Ring(teal_ink), "Peer note".to_owned()),
    ];
    let minimal_spec = [
        (Swatch::Line(owner_ink), owner_label),
        (Swatch::Line(peer_ink), peer_compact_label.to_owned()),
    ];

    let (entries, total_w) = {
        let full = build_entries(&full_spec);
        if full.1 <= avail {
            full
        } else {
            let compact = build_entries(&compact_spec);
            if compact.1 <= avail {
                compact
            } else {
                let minimal = build_entries(&minimal_spec);
                if minimal.1 <= avail {
                    minimal
                } else {
                    return;
                }
            }
        }
    };

    let mut x = right_x - total_w;
    for (i, entry) in entries.into_iter().enumerate() {
        if i > 0 {
            painter.circle_filled(
                egui::pos2(x + 5.0_f32, cy),
                1.1_f32,
                palette.muted.gamma_multiply(0.6_f32),
            );
            x += 10.0_f32;
        }
        match entry.swatch {
            Swatch::Line(col) => {
                painter.line_segment(
                    [egui::pos2(x, cy), egui::pos2(x + 9.0_f32, cy)],
                    Stroke::new(2.0_f32, col),
                );
                painter.circle_filled(egui::pos2(x + 9.0_f32, cy), 1.9_f32, col);
                x += 11.0_f32 + 4.0_f32;
            }
            Swatch::Ring(col) => {
                painter.circle_stroke(
                    egui::pos2(x + 4.5_f32, cy),
                    3.6_f32,
                    Stroke::new(1.6_f32, col),
                );
                x += 9.0_f32 + 4.0_f32;
            }
        }
        let sz = entry.galley.size();
        painter.galley(egui::pos2(x, cy - sz.y * 0.5_f32), entry.galley, palette.muted);
        x += sz.x;
    }
}

fn paint_warning_diamond(painter: &egui::Painter, center: egui::Pos2, radius: f32, p: theme::Palette) {
    let amber = p.ink(p.amber);
    let fill = p.wash(p.amber);
    let pts = vec![
        egui::pos2(center.x, center.y - radius),
        egui::pos2(center.x + radius, center.y),
        egui::pos2(center.x, center.y + radius),
        egui::pos2(center.x - radius, center.y),
    ];
    painter.add(egui::Shape::convex_polygon(
        pts,
        fill,
        Stroke::new(1.4_f32, amber),
    ));
    painter.circle_filled(center, 1.4_f32, amber);
}

fn paint_signal_beads(
    painter: &egui::Painter,
    ctrl: [egui::Pos2; 4],
    forward: bool,
    volume: u64,
    time: f64,
    phase_seed: f32,
    color: Color32,
    dark: bool,
) {
    let bead_count: usize = if volume >= 8 {
        3
    } else if volume >= 3 {
        2
    } else {
        1
    };
    let speed = 0.42_f64;
    let base_phase = ((time * speed) as f32 + phase_seed).rem_euclid(1.0_f32);
    let core_col = if dark {
        Color32::from_rgb(255, 252, 244)
    } else {
        color
    };
    for k in 0..bead_count {
        let raw_t = (base_phase + (k as f32) / (bead_count as f32)).rem_euclid(1.0_f32);
        let t = if forward { raw_t } else { 1.0_f32 - raw_t };
        let fade = (t * (1.0_f32 - t) * 4.0_f32).clamp(0.25_f32, 1.0_f32);
        let pos = cubic_bezier_point(ctrl, t);
        painter.circle_filled(
            pos,
            4.8_f32,
            color.gamma_multiply(if dark { 0.30_f32 } else { 0.22_f32 } * fade),
        );
        painter.circle_filled(pos, 2.35_f32, core_col.gamma_multiply(fade));
    }
}

#[allow(clippy::too_many_arguments)]
fn graph(
    ui: &mut Ui,
    contacts: &[MapContact],
    names: &NameCache,
    owner: &str,
    work: Option<&str>,
    owner_name: &str,
    events: &[Value],
    flow: &FlowLedger,
    active_selected: Option<&Contact>,
    docked: bool,
    fold_room: Option<f32>,
    paint_sigil: &dyn Fn(&Ui, egui::Rect, &str),
    color_for: &dyn Fn(&str) -> Color32,
    state_for: &dyn Fn(&str) -> Option<String>,
) -> Option<Action> {
    let width = ui.available_width();
    let two_row_readout = (docked || width < 640.0_f32)
        && contacts.iter().any(|c| c.latest.is_some());
    let base_height = if docked {
        if contacts.len() > 4 { 380.0_f32 } else { 348.0_f32 }
    } else if contacts.len() > 4 {
        324.0_f32
    } else {
        280.0_f32
    };
    let min_height = if contacts.len() > 4 {
        264.0_f32
    } else {
        252.0_f32
    };
    let height = match fold_room {
        Some(room) if room.is_finite() && room > 0.0_f32 => base_height.min(room.max(min_height)),
        _ => base_height,
    };
    let (bounds, bg_resp) =
        ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    let palette = theme::palette(ui);
    let dark = palette.dark;
    let sw_gl = design::is_software_gl();
    let owner_ink = palette.ink(color_for(owner));
    let amber_ink = palette.ink(palette.amber);
    let teal_ink = palette.ink(TEAL);

    let readout_h = if two_row_readout { 46.0_f32 } else { 30.0_f32 };
    let header_h = 22.0_f32;
    let side_margin = if docked { 24.0_f32 } else { 14.0_f32 };
    let stage = egui::Rect::from_min_max(
        egui::pos2(bounds.left() + side_margin, bounds.top() + header_h + 2.0_f32),
        egui::pos2(bounds.right() - side_margin, bounds.bottom() - readout_h - 4.0_f32),
    );
    let readout_rect = egui::Rect::from_min_max(
        egui::pos2(bounds.left() + 1.0_f32, bounds.bottom() - readout_h),
        egui::pos2(bounds.right() - 1.0_f32, bounds.bottom() - 1.0_f32),
    );

    let angles = orbital_angles_deg(contacts.len());
    let up_sin = angles
        .iter()
        .map(|d| (-d.to_radians().sin()).max(0.0_f32))
        .fold(0.0_f32, f32::max);
    let down_sin = angles
        .iter()
        .map(|d| d.to_radians().sin().max(0.0_f32))
        .fold(0.0_f32, f32::max);
    let top_pad = if up_sin > 0.0_f32 { 39.0_f32 } else { 34.0_f32 };
    let bot_pad = 39.0_f32;
    let center_below_need = 52.0_f32;
    let stage_h = stage.height().max(120.0_f32);
    let max_ry_top_center = if up_sin > 0.01_f32 {
        (stage_h - top_pad - center_below_need) / up_sin
    } else {
        108.0_f32
    };
    let max_ry_both = if up_sin + down_sin > 0.01_f32 {
        (stage_h - top_pad - bot_pad) / (up_sin + down_sin)
    } else {
        108.0_f32
    };
    let max_ry = max_ry_top_center.min(max_ry_both).clamp(58.0_f32, 108.0_f32);
    let ry = (stage_h * 0.43_f32).clamp(58.0_f32, 108.0_f32).min(max_ry);
    let need_above = if up_sin > 0.0_f32 {
        (up_sin * ry + top_pad).max(34.0_f32)
    } else {
        34.0_f32
    };
    let need_below = if down_sin > 0.0_f32 {
        (down_sin * ry + bot_pad).max(center_below_need)
    } else {
        center_below_need
    };
    let vertical_slack = (stage_h - (need_above + need_below)).max(0.0_f32);
    let center = egui::pos2(
        stage.center().x,
        stage.top() + need_above + vertical_slack * 0.5_f32,
    );
    let rx = (stage.width() * 0.37_f32)
        .clamp(96.0_f32, 310.0_f32)
        .min((stage.width() * 0.5_f32 - 26.0_f32).max(88.0_f32));

    // Measure center focal node pill BEFORE generating curves so Bezier control points
    // and count badges never cross behind the center label.
    let focal_rect = egui::Rect::from_center_size(center, egui::Vec2::splat(56.0_f32));
    let owner_max_w = 136.0_f32;
    let owner_galley = egui::WidgetText::from(
        design::semibold(owner_name, 12.0_f32).color(owner_ink),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        owner_max_w,
        egui::FontSelection::Default,
    );
    let osz = owner_galley.size();
    let center_pill_rect = egui::Rect::from_center_size(
        center + egui::vec2(0.0_f32, 41.0_f32),
        egui::vec2((osz.x + 14.0_f32).min(owner_max_w + 14.0_f32), 19.0_f32),
    );

    struct OrbitalSlot<'a> {
        pos: egui::Pos2,
        cos_a: f32,
        pill_above: bool,
        sigil_rect: egui::Rect,
        pill_rect: egui::Rect,
        hit_rect: egui::Rect,
        out_ctrl: [egui::Pos2; 4],
        in_ctrl: [egui::Pos2; 4],
        mid: egui::Pos2,
        is_operator: bool,
        peer_ink: Color32,
        out_edge: Option<&'a PairFlowEdge>,
        in_edge: Option<&'a PairFlowEdge>,
        out_count: u64,
        in_count: u64,
        problem_count: u32,
        has_recent: bool,
    }

    let lane_offset_deg = if contacts.len() >= 6 {
        24.5_f32
    } else {
        26.5_f32
    };
    let slots: Vec<OrbitalSlot<'_>> = contacts
        .iter()
        .enumerate()
        .map(|(n, contact)| {
            let deg = angles
                .get(n)
                .copied()
                .unwrap_or_else(|| {
                    -154.0_f32 + (n as f32) * (308.0_f32 / contacts.len().max(1) as f32)
                });
            let rad = deg.to_radians();
            let (sin_a, cos_a) = rad.sin_cos();
            let pos = egui::pos2(center.x + cos_a * rx, center.y + sin_a * ry);
            let sigil_rect = egui::Rect::from_center_size(pos, egui::Vec2::splat(34.0_f32));
            let pill_w =
                (contact.name.chars().count() as f32 * 7.2_f32 + 20.0_f32).clamp(56.0_f32, 130.0_f32);
            // Place satellite name pills on the OUTER hemisphere of the orbit so directional
            // Bezier arcs NEVER pass behind satellite text and `-90°` never collides with center halo.
            let pill_above = sin_a < -0.05_f32;
            let desired_pill_y = if pill_above {
                (pos.y - 29.0_f32).max(stage.top() + 9.5_f32)
            } else {
                (pos.y + 29.0_f32).min(stage.bottom() - 9.5_f32)
            };
            let mut pill_center = egui::pos2(
                pos.x.clamp(
                    stage.left() + pill_w * 0.5_f32,
                    stage.right() - pill_w * 0.5_f32,
                ),
                desired_pill_y,
            );
            // Ultra-compressed guard for 12-o'clock (`-90°`) satellite at `min_height = 252px`:
            // if top boundary pushes the above-pill down toward the sigil, place it cleanly beside it.
            if pill_above && (pos.y - pill_center.y) < 23.0_f32 && sin_a < -0.75_f32 {
                let side_x =
                    (pos.x + 24.0_f32 + pill_w * 0.5_f32).min(stage.right() - pill_w * 0.5_f32);
                pill_center = egui::pos2(side_x, pos.y);
            }
            let pill_rect =
                egui::Rect::from_center_size(pill_center, egui::vec2(pill_w, 18.0_f32));
            let hit_rect = sigil_rect.expand(6.0_f32).union(pill_rect.expand(2.0_f32));

            let is_operator = is_non_persona(&contact.person);
            let (out_edge, in_edge) = match (is_operator, work) {
                (false, None) => flow.pair_summary(owner, &contact.person.id),
                _ => (None, None),
            };
            // Single source of truth: match the Dossier's recorded sent/received counts.
            let out_count = contact.sent;
            let in_count = contact.received;
            let problem_count = out_edge.map_or(0, |e| e.problem_count)
                + in_edge.map_or(0, |e| e.problem_count);
            let has_recent = out_edge.is_some_and(|e| is_recent_timestamp(e.latest_created, 15))
                || in_edge.is_some_and(|e| is_recent_timestamp(e.latest_created, 15));

            let out_ctrl = make_dual_lane_ctrl(
                center,
                pos,
                32.0_f32,
                22.0_f32,
                1.0_f32,
                lane_offset_deg,
                Some(center_pill_rect),
            );
            let in_ctrl = make_dual_lane_ctrl(
                center,
                pos,
                32.0_f32,
                22.0_f32,
                -1.0_f32,
                lane_offset_deg,
                Some(center_pill_rect),
            );
            let mid = egui::pos2((center.x + pos.x) * 0.5_f32, (center.y + pos.y) * 0.5_f32);
            let peer_ink = if is_operator {
                operator_neutral_ink(palette)
            } else {
                palette.ink(color_for(&contact.person.id))
            };

            OrbitalSlot {
                pos,
                cos_a,
                pill_above,
                sigil_rect,
                pill_rect,
                hit_rect,
                out_ctrl,
                in_ctrl,
                mid,
                is_operator,
                peer_ink,
                out_edge,
                in_edge,
                out_count,
                in_count,
                problem_count,
                has_recent,
            }
        })
        .collect();

    // Hit-test orbital nodes first, then dual-lane ribbons so hover/click highlights on the same frame.
    let mut selected: Option<Action> = None;
    let mut node_hovered: Option<usize> = None;
    for (n, (contact, slot)) in contacts.iter().zip(&slots).enumerate() {
        let peer_state = (!slot.is_operator).then(|| state_for(&contact.person.id)).flatten();
        let resp = ui
            .interact(
                slot.hit_rect,
                ui.id().with(("orbital-contact-node", n, &contact.person.id)),
                egui::Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_ui(|ui| {
                ui.label(format!(
                    "{} ({}) · {}",
                    contact.name,
                    contact.role,
                    contact.note_status.label()
                ));
                if let Some(st) = &peer_state {
                    ui.weak(st);
                }
                ui.label(format!(
                    "{} sent · {} received · {} shared · {}",
                    slot.out_count,
                    slot.in_count,
                    contact.shared,
                    counted(contact.activity_count, "activity", "activities")
                ));
                if slot.problem_count > 0 {
                    ui.label(format!(
                        "⚠ {} flow {} recorded",
                        slot.problem_count,
                        if slot.problem_count == 1 {
                            "problem"
                        } else {
                            "problems"
                        }
                    ));
                }
            });
        if resp.hovered() || resp.has_focus() {
            node_hovered = Some(n);
        }
        if resp.clicked() {
            selected = Some(Action::Select(contact.person.clone()));
        }
    }

    let mut ribbon_hovered: Option<usize> = None;
    if node_hovered.is_none() && bg_resp.hovered() {
        if let Some(ptr) = ui.input(|i| i.pointer.hover_pos()) {
            let mut best_d2 = 121.0_f32; // within 11px of either lane
            for (n, slot) in slots.iter().enumerate() {
                let d2 = point_to_bezier_dist_sq(ptr, slot.out_ctrl)
                    .min(point_to_bezier_dist_sq(ptr, slot.in_ctrl));
                if d2 < best_d2 {
                    best_d2 = d2;
                    ribbon_hovered = Some(n);
                }
            }
        }
    }
    if let Some(ri) = ribbon_hovered {
        let c = &contacts[ri];
        let s = &slots[ri];
        if bg_resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_ui(|ui| {
                ui.label(format!("{owner_name} ↔ {}", c.name));
                ui.label(format!(
                    "{} sent · {} received · {} shared",
                    s.out_count, s.in_count, c.shared
                ));
                ui.weak("Click to inspect exchanges");
            })
            .clicked()
        {
            selected = Some(Action::Select(c.person.clone()));
        }
    }

    let selected_idx = active_selected
        .and_then(|sel| contacts.iter().position(|c| c.person == *sel));
    let hover_idx = node_hovered.or(ribbon_hovered);
    let focused_idx = hover_idx.or(if docked { selected_idx } else { None });

    // Strict 0.0 Hz idle CPU: ONLY schedule calm animation repaint when actively hovered
    // OR has a live/recent (<15s) relay.
    let any_animated = hover_idx.is_some() || slots.iter().any(|s| s.has_recent);
    let anim_time = if any_animated {
        ui.ctx()
            .request_repaint_after(design::calm_animation_interval(45));
        ui.input(|i| i.time)
    } else {
        0.0_f64
    };

    // Paint Observatory enclosure + subtle orbital calibration ellipse.
    let painter = ui.painter_at(bounds);
    painter.rect(
        bounds,
        9.0_f32,
        palette.field,
        Stroke::new(1.0_f32, palette.border),
        egui::StrokeKind::Inside,
    );
    design::specimen_card_chrome(&painter, bounds, 9.0_f32, None, palette, dark);

    // Subtle astronomical orbital track ellipse
    {
        const SEGMENTS: usize = 64;
        let mut ring_pts = Vec::with_capacity(SEGMENTS + 1);
        for i in 0..=SEGMENTS {
            let a = (i as f32 / SEGMENTS as f32) * std::f32::consts::TAU;
            ring_pts.push(egui::pos2(center.x + a.cos() * rx, center.y + a.sin() * ry));
        }
        painter.extend(egui::Shape::dashed_line(
            &ring_pts,
            Stroke::new(
                0.85_f32,
                palette
                    .hairline
                    .gamma_multiply(if dark { 0.85_f32 } else { 0.95_f32 }),
            ),
            4.0_f32,
            5.0_f32,
        ));
    }

    // Minimal observatory header caption + color-keyed legend inside top margin
    let hdr_y = bounds.top() + 13.0_f32;
    let title_galley = painter.layout_no_wrap(
        "ORBITAL FLOW OBSERVATORY".to_owned(),
        FontId::monospace(10.0_f32),
        palette.muted,
    );
    let title_sz = title_galley.size();
    let title_x = bounds.left() + 14.0_f32;
    painter.galley(
        egui::pos2(title_x, hdr_y - title_sz.y * 0.5_f32),
        title_galley,
        palette.muted,
    );
    let (legend_peer_label, legend_peer_compact, legend_peer_ink) =
        if let Some(fi) = focused_idx {
            let slot = &slots[fi];
            let c = &contacts[fi];
            if slot.is_operator {
                (
                    "From operator".to_owned(),
                    "Operator".to_owned(),
                    slot.peer_ink,
                )
            } else {
                let short = c.name.split_whitespace().next().unwrap_or(&c.name);
                (
                    format!("From {}", truncate_words_clean(short, 14)),
                    truncate_words_clean(short, 12),
                    slot.peer_ink,
                )
            }
        } else if let Some(first_persona) = slots.iter().find(|s| !s.is_operator) {
            (
                "From counterpart".to_owned(),
                "Counterpart".to_owned(),
                first_persona.peer_ink,
            )
        } else {
            (
                "From operator".to_owned(),
                "Operator".to_owned(),
                operator_neutral_ink(palette),
            )
        };
    paint_observatory_legend(
        &painter,
        title_x + title_sz.x + 12.0_f32,
        bounds.right() - 14.0_f32,
        hdr_y,
        owner_name,
        owner_ink,
        &legend_peer_label,
        &legend_peer_compact,
        legend_peer_ink,
        teal_ink,
        palette,
    );

    // Paint luminous dual-lane directional Bezier ribbons (unfocused first, focused on top)
    let paint_pair_ribbons = |n: usize, contact: &MapContact, slot: &OrbitalSlot<'_>| {
        let is_focused = focused_idx == Some(n);
        let dimmed = focused_idx.is_some() && !is_focused;
        let alpha_scale = if dimmed {
            0.48_f32
        } else if is_focused {
            1.0_f32
        } else {
            0.86_f32
        };
        let animate_this = (hover_idx == Some(n)) || slot.has_recent;

        if slot.out_count == 0 && slot.in_count == 0 {
            if contact.shared > 0 {
                let col = palette
                    .muted
                    .gamma_multiply(if is_focused { 0.92_f32 } else { 0.58_f32 * alpha_scale });
                let neutral_ctrl = make_dual_lane_ctrl(
                    center,
                    slot.pos,
                    32.0_f32,
                    22.0_f32,
                    1.0_f32,
                    24.0_f32,
                    Some(center_pill_rect),
                );
                paint_bezier_curve(
                    &painter,
                    neutral_ctrl,
                    Stroke::new(if is_focused { 1.5_f32 } else { 1.0_f32 }, col),
                    18,
                    Some((4.0_f32, 3.5_f32)),
                );
            }
            return;
        }

        let paint_lane = |ctrl: [egui::Pos2; 4],
                          count: u64,
                          forward: bool,
                          hue: Color32,
                          edge: Option<&PairFlowEdge>,
                          seed_offset: f32| {
            if count == 0 {
                return;
            }
            let base_w = (1.2_f32 + (count as f32).ln_1p() * 0.92_f32).clamp(1.2_f32, 4.4_f32);
            let stroke_w = if is_focused {
                (base_w + 0.55_f32).min(4.8_f32)
            } else {
                base_w
            };

            // Soft outer atmospheric bloom (skipped on non-hovered edges under software GL)
            if !sw_gl || is_focused {
                let bloom_alpha = if is_focused {
                    if dark { 0.28_f32 } else { 0.17_f32 }
                } else {
                    (if dark { 0.16_f32 } else { 0.09_f32 }) * alpha_scale
                };
                paint_bezier_curve(
                    &painter,
                    ctrl,
                    Stroke::new(stroke_w + 4.4_f32, hue.gamma_multiply(bloom_alpha)),
                    18,
                    None,
                );
            }

            let core_col = if is_focused {
                hue
            } else {
                palette
                    .border
                    .lerp_to_gamma(hue, if dark { 0.68_f32 } else { 0.62_f32 })
                    .gamma_multiply(alpha_scale)
            };
            paint_bezier_curve(&painter, ctrl, Stroke::new(stroke_w, core_col), 18, None);

            // Tension core overlay when this lane recorded problems
            let lane_problems = edge.map_or(0, |e| e.problem_count);
            if lane_problems > 0 {
                paint_bezier_curve(
                    &painter,
                    ctrl,
                    Stroke::new(1.25_f32, amber_ink.gamma_multiply(alpha_scale)),
                    18,
                    None,
                );
            }

            // Terminal port pips
            let pip_r = if is_focused { 2.4_f32 } else { 1.8_f32 };
            painter.circle_filled(ctrl[0], pip_r, hue.gamma_multiply(alpha_scale));
            painter.circle_filled(ctrl[3], pip_r, hue.gamma_multiply(alpha_scale));

            // Directional luminous signal beads ONLY when hovered/focused or recent (<15s)
            if animate_this {
                paint_signal_beads(
                    &painter,
                    ctrl,
                    forward,
                    count,
                    anim_time,
                    (n as f32) * 0.19_f32 + seed_offset,
                    hue,
                    dark,
                );
            }
        };

        paint_lane(
            slot.out_ctrl,
            slot.out_count,
            true,
            owner_ink,
            slot.out_edge,
            0.0_f32,
        );
        paint_lane(
            slot.in_ctrl,
            slot.in_count,
            false,
            slot.peer_ink,
            slot.in_edge,
            0.47_f32,
        );
    };

    for (n, (contact, slot)) in contacts.iter().zip(&slots).enumerate() {
        if focused_idx != Some(n) {
            paint_pair_ribbons(n, contact, slot);
        }
    }
    if let Some(hi) = focused_idx {
        paint_pair_ribbons(hi, &contacts[hi], &slots[hi]);
    }

    // Collect every node sigil, node label pill, and chrome boundary as obstacles so
    // inline arc count badges (`×104` / `×91`) NEVER collide with curves or node text.
    let mut obstacles: Vec<egui::Rect> = Vec::with_capacity(contacts.len() * 4 + 6);
    obstacles.push(focal_rect.expand(4.0_f32));
    obstacles.push(center_pill_rect.expand(4.0_f32));
    obstacles.push(egui::Rect::from_min_max(
        bounds.min,
        egui::pos2(bounds.right(), bounds.top() + header_h + 2.0_f32),
    ));
    obstacles.push(readout_rect.expand(2.0_f32));

    // Center focal persona 56px trait-seeded Optical Astrolabe sigil + subtle focal halo + name pill
    painter.circle_stroke(
        center,
        31.5_f32,
        Stroke::new(
            1.4_f32,
            owner_ink.gamma_multiply(if dark { 0.55_f32 } else { 0.45_f32 }),
        ),
    );
    paint_sigil(ui, focal_rect, owner);
    {
        let center_pill_fill = Color32::from_rgb(
            palette.panel.r(),
            palette.panel.g(),
            palette.panel.b(),
        );
        painter.rect(
            center_pill_rect,
            6.0_f32,
            center_pill_fill,
            Stroke::new(1.0_f32, owner_ink.gamma_multiply(0.50_f32)),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(
                center_pill_rect.center().x - osz.x * 0.5_f32,
                center_pill_rect.center().y - osz.y * 0.5_f32,
            ),
            owner_galley,
            palette.ink_on(owner_ink, center_pill_fill),
        );
    }

    // Orbital counterparty nodes: 34px sigil/operator crest + 2px Peer Note Ring + activity pill + outer name pill
    for (n, (contact, slot)) in contacts.iter().zip(&slots).enumerate() {
        let is_focused = focused_idx == Some(n);
        let dimmed = focused_idx.is_some() && !is_focused;

        // Soft focus halo behind hovered/focused sigil
        if is_focused {
            painter.circle_filled(
                slot.pos,
                24.0_f32,
                slot.peer_ink
                    .gamma_multiply(if dark { 0.20_f32 } else { 0.12_f32 }),
            );
        }

        // Recessed plinth behind sigil so dashed orbital track never cuts through it
        painter.circle_filled(slot.pos, 20.0_f32, palette.field);

        if slot.is_operator {
            paint_operator_crest(ui, slot.sigil_rect, palette);
        } else {
            paint_sigil(ui, slot.sigil_rect, &contact.person.id);
        }
        obstacles.push(slot.sigil_rect.expand(4.0_f32));

        // 2px Peer Note Ring (Current = solid TEAL, Retired = dashed muted, None = omitted)
        paint_account_ring(&painter, slot.pos, 20.5_f32, contact.note_status, palette);

        // Labeled shared-activity count badge on outer shoulder clear of pill & curves
        if contact.activity_count > 1 {
            let act_dx = if slot.cos_a >= 0.0_f32 {
                22.0_f32
            } else {
                -22.0_f32
            };
            let act_dy = if slot.pill_above { 12.0_f32 } else { -13.0_f32 };
            let act_txt = if contact.activity_count > 99 {
                "99+ acts".to_owned()
            } else {
                format!("{} acts", contact.activity_count)
            };
            let act_galley =
                painter.layout_no_wrap(act_txt, FontId::monospace(8.5_f32), palette.muted);
            let act_w = (act_galley.size().x + 7.0_f32).max(24.0_f32);
            let act_center = egui::pos2(
                (slot.pos.x + act_dx).clamp(
                    stage.left() + act_w * 0.5_f32,
                    stage.right() - act_w * 0.5_f32,
                ),
                (slot.pos.y + act_dy).clamp(stage.top() + 8.0_f32, stage.bottom() - 8.0_f32),
            );
            let act_rect = egui::Rect::from_center_size(act_center, egui::vec2(act_w, 13.0_f32));
            painter.rect(
                act_rect,
                5.0_f32,
                palette.panel,
                Stroke::new(0.9_f32, palette.border),
                egui::StrokeKind::Inside,
            );
            let asz = act_galley.size();
            painter.galley(
                egui::pos2(
                    act_rect.center().x - asz.x * 0.5_f32,
                    act_rect.center().y - asz.y * 0.5_f32,
                ),
                act_galley,
                if is_focused { palette.text } else { palette.muted },
            );
            obstacles.push(act_rect.expand(3.0_f32));
        }

        // Non-persona / operator nodes use a calm dark-glass / neutral pill;
        // persona nodes use a crisp opaque pill keyed to their cohort/persona hue.
        let is_active_label = is_focused || selected_idx == Some(n);
        let (pill_fill, pill_stroke, pill_text_col) = if slot.is_operator {
            let fill = operator_glass_fill(palette, is_active_label);
            let stroke = if is_active_label {
                Stroke::new(
                    1.1_f32,
                    palette.muted.lerp_to_gamma(palette.text, 0.30_f32),
                )
            } else {
                Stroke::new(0.85_f32, palette.border)
            };
            let fg = if dimmed {
                palette.ink_on(palette.muted, fill)
            } else {
                palette.ink_on(palette.text, fill)
            };
            (fill, stroke, fg)
        } else {
            let base_fill = if is_active_label {
                palette
                    .panel
                    .lerp_to_gamma(slot.peer_ink, if dark { 0.16_f32 } else { 0.09_f32 })
            } else {
                palette.panel
            };
            let fill = Color32::from_rgb(base_fill.r(), base_fill.g(), base_fill.b());
            let stroke = if is_active_label {
                Stroke::new(1.2_f32, slot.peer_ink.gamma_multiply(0.82_f32))
            } else {
                Stroke::new(0.8_f32, palette.hairline)
            };
            let fg = if is_active_label {
                palette.ink_on(slot.peer_ink, fill)
            } else if dimmed {
                palette.ink_on(palette.muted, fill)
            } else {
                palette.ink_on(palette.text, fill)
            };
            (fill, stroke, fg)
        };
        let max_label_w = (slot.pill_rect.width() - 10.0_f32).max(36.0_f32);
        let name_galley = egui::WidgetText::from(
            RichText::new(&contact.name)
                .size(11.5_f32)
                .color(pill_text_col),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_label_w,
            egui::FontSelection::Default,
        );
        let nsz = name_galley.size();
        let tight_pill = egui::Rect::from_center_size(
            slot.pill_rect.center(),
            egui::vec2((nsz.x + 12.0_f32).min(slot.pill_rect.width()), 18.0_f32),
        );
        painter.rect(
            tight_pill,
            5.5_f32,
            pill_fill,
            pill_stroke,
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(
                tight_pill.center().x - nsz.x * 0.5_f32,
                tight_pill.center().y - nsz.y * 0.5_f32,
            ),
            name_galley,
            pill_text_col,
        );
        obstacles.push(tight_pill.expand(4.0_f32));
    }

    // Reserve & paint problem warning diamonds in the open center eye between opposing arcs.
    for (n, slot) in slots.iter().enumerate() {
        if slot.problem_count > 0 {
            let is_focused = focused_idx == Some(n);
            let r = if is_focused { 6.0_f32 } else { 5.0_f32 };
            paint_warning_diamond(&painter, slot.mid, r, palette);
            obstacles.push(egui::Rect::from_center_size(
                slot.mid,
                egui::Vec2::splat(r * 2.0_f32 + 6.0_f32),
            ));
        }
    }

    // Pass 4: Enlarged mid-arc directional chevrons (>= 6px wing span) + collision-free inline
    // count badges (`×104` / `×91`) with opaque dark-glass / light-vellum knockout pills.
    let mut lane_order: Vec<usize> = (0..slots.len()).collect();
    lane_order.sort_by(|&a, &b| {
        let fa = focused_idx == Some(a);
        let fb = focused_idx == Some(b);
        fb.cmp(&fa).then_with(|| {
            (slots[b].out_count + slots[b].in_count)
                .cmp(&(slots[a].out_count + slots[a].in_count))
        })
    });

    for n in lane_order {
        let slot = &slots[n];
        let is_focused = focused_idx == Some(n);
        let dimmed = focused_idx.is_some() && !is_focused;
        let alpha_scale = if dimmed {
            0.55_f32
        } else if is_focused {
            1.0_f32
        } else {
            0.90_f32
        };
        let delta = slot.pos - center;
        let dist = delta.length().max(1.0_f32);
        let dir = delta / dist;
        let perp = egui::vec2(-dir.y, dir.x);
        let chev_wing_span = if is_focused { 8.4_f32 } else { 7.2_f32 };

        let mut place_and_paint_lane_markers = |ctrl: [egui::Pos2; 4],
                                                other_ctrl: [egui::Pos2; 4],
                                                count: u64,
                                                forward: bool,
                                                lane_sign: f32,
                                                hue: Color32| {
            if count == 0 {
                return;
            }
            let badge_txt = format!("×{count}");
            let badge_galley = egui::WidgetText::from(design::mono_bold(&badge_txt, 9.5_f32))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::FontSelection::Default,
                );
            let badge_size = egui::vec2((badge_galley.size().x + 9.0_f32).ceil(), 15.0_f32);
            let out_perp = perp * lane_sign;
            let t_candidates: [f32; 5] = if forward {
                [0.45_f32, 0.38_f32, 0.52_f32, 0.31_f32, 0.59_f32]
            } else {
                [0.55_f32, 0.62_f32, 0.48_f32, 0.69_f32, 0.41_f32]
            };
            let shifts = [0.0_f32, 9.0_f32, 15.0_f32, -8.0_f32];
            let safe_stage =
                stage.shrink2(badge_size * 0.5_f32 + egui::vec2(2.0_f32, 2.0_f32));
            let min_curve_clear_sq = (badge_size.y * 0.5_f32 + 4.5_f32).powi(2);

            let mut best_clean: Option<(egui::Rect, f32)> = None;
            let mut best_fallback: Option<(egui::Rect, f32)> = None;

            'search: for &t in &t_candidates {
                let base_pt = cubic_bezier_point(ctrl, t);
                for &shift in &shifts {
                    let raw_c = base_pt + out_perp * shift;
                    let cand_c = if safe_stage.width() > 0.0_f32 && safe_stage.height() > 0.0_f32 {
                        egui::pos2(
                            raw_c.x.clamp(safe_stage.left(), safe_stage.right()),
                            raw_c.y.clamp(safe_stage.top(), safe_stage.bottom()),
                        )
                    } else {
                        raw_c
                    };
                    let cand_rect = egui::Rect::from_center_size(cand_c, badge_size);
                    if obstacles.iter().any(|o| o.intersects(cand_rect)) {
                        continue;
                    }
                    let clears_opposing =
                        point_to_bezier_dist_sq(cand_c, other_ctrl) >= min_curve_clear_sq;
                    let clears_other_slots = slots.iter().enumerate().all(|(m, other)| {
                        if m == n {
                            return true;
                        }
                        let clear_out = other.out_count == 0
                            || point_to_bezier_dist_sq(cand_c, other.out_ctrl)
                                >= min_curve_clear_sq;
                        let clear_in = other.in_count == 0
                            || point_to_bezier_dist_sq(cand_c, other.in_ctrl)
                                >= min_curve_clear_sq;
                        clear_out && clear_in
                    });
                    if clears_opposing && clears_other_slots {
                        best_clean = Some((cand_rect, t));
                        break 'search;
                    }
                    if best_fallback.is_none() {
                        best_fallback = Some((cand_rect, t));
                    }
                }
            }

            let placed = best_clean.or(best_fallback);
            let chev_t = match placed {
                Some((badge_rect, badge_t)) => {
                    let cand_t = if forward {
                        if badge_t <= 0.54_f32 {
                            (badge_t + 0.26_f32).clamp(0.66_f32, 0.79_f32)
                        } else {
                            (badge_t - 0.26_f32).clamp(0.21_f32, 0.34_f32)
                        }
                    } else if badge_t >= 0.46_f32 {
                        (badge_t - 0.26_f32).clamp(0.21_f32, 0.34_f32)
                    } else {
                        (badge_t + 0.26_f32).clamp(0.66_f32, 0.79_f32)
                    };
                    if badge_rect
                        .expand(4.5_f32)
                        .contains(cubic_bezier_point(ctrl, cand_t))
                    {
                        if forward { 0.80_f32 } else { 0.20_f32 }
                    } else {
                        cand_t
                    }
                }
                None => {
                    if forward {
                        0.66_f32
                    } else {
                        0.34_f32
                    }
                }
            };

            paint_directional_chevron(
                &painter,
                ctrl,
                chev_t,
                forward,
                chev_wing_span,
                hue.gamma_multiply(alpha_scale),
                palette.field,
            );

            if let Some((badge_rect, _)) = placed {
                paint_arc_count_badge(
                    &painter,
                    badge_rect,
                    badge_galley,
                    hue,
                    is_focused,
                    dimmed,
                    palette,
                );
                obstacles.push(badge_rect.expand(3.0_f32));
            }
        };

        place_and_paint_lane_markers(
            slot.out_ctrl,
            slot.in_ctrl,
            slot.out_count,
            true,
            1.0_f32,
            owner_ink,
        );
        place_and_paint_lane_markers(
            slot.in_ctrl,
            slot.out_ctrl,
            slot.in_count,
            false,
            -1.0_f32,
            slot.peer_ink,
        );
    }

    // Docked single-strip Observatory Readout Bar along the bottom edge of the map canvas
    painter.rect_filled(
        readout_rect,
        egui::CornerRadius {
            nw: 0,
            ne: 0,
            sw: 8,
            se: 8,
        },
        palette.header,
    );
    painter.line_segment(
        [
            egui::pos2(readout_rect.left(), readout_rect.top()),
            egui::pos2(readout_rect.right(), readout_rect.top()),
        ],
        Stroke::new(1.0_f32, palette.hairline),
    );

    let readout_idx = focused_idx.or_else(|| {
        slots
            .iter()
            .enumerate()
            .max_by_key(|(_, s)| s.out_count + s.in_count)
            .map(|(i, _)| i)
    });
    if let Some(idx) = readout_idx {
        let c = &contacts[idx];
        let s = &slots[idx];
        let files = s.out_edge.map_or(0, |e| e.file_count) + s.in_edge.map_or(0, |e| e.file_count);
        let reviews = s.out_edge.map_or(0, |e| e.reviews) + s.in_edge.map_or(0, |e| e.reviews);
        let agreements =
            s.out_edge.map_or(0, |e| e.agreements) + s.in_edge.map_or(0, |e| e.agreements);
        let latest_from_relay: Option<(String, String)> = if let Some(wid) = work {
            flow.relays
                .iter()
                .rev()
                .find(|r| {
                    r.work_id == wid
                        && ((r.from_actor == owner && r.to.peer_id() == Some(c.person.id.as_str()))
                            || (r.from_actor == c.person.id && r.to.peer_id() == Some(owner)))
                })
                .map(|r| {
                    let spk = if r.from_actor == owner {
                        owner_name.to_owned()
                    } else if r.from_actor == c.person.id {
                        c.name.clone()
                    } else {
                        names.persona(&r.from_actor).to_owned()
                    };
                    let txt = if !r.body_preview.trim().is_empty() {
                        r.body_preview.clone()
                    } else {
                        r.headline.clone()
                    };
                    (spk, txt)
                })
        } else {
            None
        };
        let latest_from_event: Option<(String, String)> = c
            .latest
            .as_deref()
            .and_then(|reference| reader::event(events, reference))
            .and_then(|ev| {
                let body = &ev["body"];
                let txt = [
                    "text",
                    "reason",
                    "title",
                    "contribution",
                    "finding",
                    "description",
                ]
                .iter()
                .find_map(|key| body[*key].as_str().filter(|v| !v.trim().is_empty()))?;
                let raw_sender = reader::sender(names, ev);
                let spk = raw_sender
                    .strip_suffix(" · operator")
                    .unwrap_or(&raw_sender)
                    .to_owned();
                Some((spk, txt.to_owned()))
            });
        let latest_from_edge: Option<(String, String)> = match (s.out_edge, s.in_edge) {
            (Some(a), Some(b)) => {
                if a.latest_created >= b.latest_created {
                    a.latest_headline
                        .as_deref()
                        .map(|h| (owner_name.to_owned(), h.to_owned()))
                        .or_else(|| {
                            b.latest_headline
                                .as_deref()
                                .map(|h| (c.name.clone(), h.to_owned()))
                        })
                } else {
                    b.latest_headline
                        .as_deref()
                        .map(|h| (c.name.clone(), h.to_owned()))
                        .or_else(|| {
                            a.latest_headline
                                .as_deref()
                                .map(|h| (owner_name.to_owned(), h.to_owned()))
                        })
                }
            }
            (Some(a), None) => a
                .latest_headline
                .as_deref()
                .map(|h| (owner_name.to_owned(), h.to_owned())),
            (None, Some(b)) => b
                .latest_headline
                .as_deref()
                .map(|h| (c.name.clone(), h.to_owned())),
            (None, None) => None,
        };
        let latest_quote = latest_from_relay
            .or(latest_from_event)
            .or(latest_from_edge);

        let mut x = readout_rect.left() + 12.0_f32;
        let cy = if two_row_readout {
            readout_rect.top() + 14.0_f32
        } else {
            readout_rect.center().y
        };
        let max_x = readout_rect.right() - 12.0_f32;

        let mut paint_seg = |text: &str, color: Color32, mono: bool, bold: bool| {
            if x >= max_x - 24.0_f32 {
                return;
            }
            let rt = match (mono, bold) {
                (true, true) => design::mono_bold(text, 11.0_f32).color(color),
                (true, false) => RichText::new(text).monospace().size(11.0_f32).color(color),
                (false, true) => design::semibold(text, 11.0_f32).color(color),
                (false, false) => RichText::new(text).size(11.0_f32).color(color),
            };
            let avail = (max_x - x).max(20.0_f32);
            let galley = egui::WidgetText::from(rt).into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                avail,
                egui::FontSelection::Default,
            );
            let sz = galley.size();
            painter.galley(egui::pos2(x, cy - sz.y * 0.5_f32), galley, color);
            x += sz.x + 8.0_f32;
        };

        let prefix = if focused_idx.is_some() { "" } else { "Top · " };
        paint_seg(&format!("{prefix}{}", c.name), palette.text, false, true);
        paint_seg(
            &format!("→{}", s.out_count),
            palette.ink_on(owner_ink, palette.header),
            true,
            true,
        );
        paint_seg(
            &format!("←{}", s.in_count),
            palette.ink_on(s.peer_ink, palette.header),
            true,
            true,
        );
        let status_col = match c.note_status {
            AccountStatus::Current => palette.ink_on(teal_ink, palette.header),
            AccountStatus::Retired | AccountStatus::None => palette.muted,
        };
        paint_seg(c.note_status.short_label(), status_col, true, false);
        if files > 0 {
            paint_seg(
                &counted(u64::from(files), "file", "files"),
                palette.muted,
                true,
                false,
            );
        }
        if reviews > 0 {
            paint_seg(
                &counted(u64::from(reviews), "review", "reviews"),
                palette.muted,
                true,
                false,
            );
        }
        if agreements > 0 {
            paint_seg(
                &counted(u64::from(agreements), "agreement", "agreements"),
                palette.muted,
                true,
                false,
            );
        }
        if s.problem_count > 0 {
            paint_seg(
                &format!("⚠ {} tension", s.problem_count),
                palette.ink_on(amber_ink, palette.header),
                true,
                true,
            );
        }
        let headline_display = latest_quote
            .and_then(|(spk, raw)| {
                let clean = strip_inline_markdown(&raw);
                let trimmed = clean
                    .trim()
                    .trim_end_matches('↗')
                    .trim()
                    .trim_matches(|ch: char| matches!(ch, '"' | '“' | '”'))
                    .trim();
                if trimmed.is_empty() {
                    None
                } else {
                    let spk_prefix = format!("{spk}:");
                    if trimmed.starts_with(&spk_prefix) {
                        Some(trimmed.to_owned())
                    } else {
                        Some(format!("{spk}: “{trimmed}”"))
                    }
                }
            })
            .or_else(|| c.latest.as_ref().map(|_| "Open latest exchange".to_owned()));
        if let Some(hl) = headline_display {
            let clean_hl = hl.trim_end_matches('↗').trim_end();
            let (hl_x, hl_cy, hl_top, hl_bottom, prefix_str, underline_offset) = if two_row_readout {
                (
                    readout_rect.left() + 12.0_f32,
                    readout_rect.top() + 33.0_f32,
                    readout_rect.top() + 23.0_f32,
                    readout_rect.bottom() - 2.0_f32,
                    "",
                    0.0_f32,
                )
            } else {
                (
                    x,
                    cy,
                    readout_rect.top() + 3.0_f32,
                    readout_rect.bottom() - 3.0_f32,
                    "· ",
                    8.0_f32,
                )
            };
            let hl_avail = max_x - hl_x;
            let min_hl_w = if two_row_readout { 60.0_f32 } else { 120.0_f32 };
            if hl_avail >= min_hl_w {
                let hl_rect = egui::Rect::from_min_max(
                    egui::pos2(hl_x, hl_top),
                    egui::pos2(max_x, hl_bottom),
                );
                let hl_resp = ui
                    .interact(
                        hl_rect,
                        ui.id().with(("orbital-readout-headline", idx, &c.person.id)),
                        egui::Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_ui(|ui| {
                        ui.label(format!("Click to open latest exchange with {}", c.name));
                        ui.label(truncate_words_clean(clean_hl, 320));
                    });
                let hl_hov = hl_resp.hovered() || hl_resp.has_focus();
                let hl_col = if hl_hov {
                    palette.ink_on(owner_ink, palette.header)
                } else {
                    palette.muted
                };
                // Lay out `↗` separately so it stays pinned outside word-truncated text.
                let arrow_galley = painter.layout_no_wrap(
                    "↗".to_owned(),
                    FontId::proportional(11.0_f32),
                    hl_col,
                );
                let arrow_w = arrow_galley.size().x;
                let arrow_h = arrow_galley.size().y;
                let arrow_gap = 3.0_f32;
                let text_avail = (hl_avail - arrow_w - arrow_gap).max(18.0_f32);
                let body_text = if prefix_str.is_empty() {
                    clean_hl.to_owned()
                } else {
                    format!("{prefix_str}{clean_hl}")
                };
                let hl_galley = fit_single_line_words(
                    ui,
                    &body_text,
                    FontId::proportional(11.0_f32),
                    hl_col,
                    text_avail,
                );
                let sz = hl_galley.size();
                let text_pos = egui::pos2(hl_x, hl_cy - sz.y * 0.5_f32);
                painter.galley(text_pos, hl_galley, hl_col);
                let arrow_x = (text_pos.x + sz.x + arrow_gap).min(max_x - arrow_w);
                let arrow_pos = egui::pos2(arrow_x, hl_cy - arrow_h * 0.5_f32);
                painter.galley(arrow_pos, arrow_galley, hl_col);
                if hl_hov {
                    painter.line_segment(
                        [
                            egui::pos2(text_pos.x + underline_offset, text_pos.y + sz.y + 0.5_f32),
                            egui::pos2(arrow_x + arrow_w, text_pos.y + sz.y + 0.5_f32),
                        ],
                        Stroke::new(1.0_f32, hl_col),
                    );
                }
                if hl_resp.clicked() {
                    if let Some(ref reference) = c.latest {
                        selected = Some(Action::Inspect(reference.clone()));
                    } else {
                        selected = Some(Action::Select(c.person.clone()));
                    }
                }
            }
        }
    }

    selected
}
