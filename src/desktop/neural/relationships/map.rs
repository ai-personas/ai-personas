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
            Self::Current => "Current account",
            Self::Retired => "Retired account",
            Self::None => "No account note",
        }
    }

    fn short_label(self) -> &'static str {
        match self {
            Self::Current => "Current",
            Self::Retired => "Retired",
            Self::None => "No account",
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

fn paint_operator_crest(ui: &Ui, rect: egui::Rect, p: theme::Palette) {
    let painter = ui.painter();
    let center = rect.center();
    let r = (rect.width().min(rect.height()) * 0.5_f32).max(4.0_f32);
    let accent = p.ink(theme::BLUE);
    painter.circle_filled(center, r, p.plinth);
    painter.circle_stroke(center, r - 0.75_f32, Stroke::new(1.25_f32, accent.gamma_multiply(0.70_f32)));
    let icon_rect = egui::Rect::from_center_size(center, egui::Vec2::splat(r * 1.15_f32));
    theme::paint_icon(painter, icon_rect, theme::Icon::People, accent);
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
                owner,
                work,
                names.persona(owner),
                flow,
                active_selected,
                docked,
                fold_room,
                paint_sigil,
            )
        } else {
            let mut selected = None;
            for contact in visible {
                let (rect, resp) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 56.0_f32),
                    egui::Sense::click(),
                );
                paint_contact_card(ui, rect, contact, resp.hovered(), paint_sigil);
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
            latest_encounters(ui, visible, events, names, paint_sigil)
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
) {
    let p = theme::palette(ui);
    let painter = ui.painter_at(rect);
    let accent = match contact.person.kind {
        Kind::Persona => p.ink(persona_color(&contact.person.id)),
        Kind::Operator => p.ink(theme::BLUE),
    };
    let fill = if hovered { p.hover } else { p.panel };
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
    match contact.person.kind {
        Kind::Persona => paint_sigil(ui, icon_rect, &contact.person.id),
        Kind::Operator => paint_operator_crest(ui, icon_rect, p),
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
            let accent = match contact.person.kind {
                Kind::Persona => p.ink(persona_color(&contact.person.id)),
                Kind::Operator => p.ink(theme::BLUE),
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
                        match contact.person.kind {
                            Kind::Persona => paint_sigil(ui, sig_rect, &contact.person.id),
                            Kind::Operator => paint_operator_crest(ui, sig_rect, p),
                        }
                        ui.add(
                            egui::Label::new(
                                design::semibold(contact.label.as_str(), 15.0_f32).color(p.text),
                            )
                            .selectable(false),
                        );
                        let kind = event
                            .map(|e| {
                                format!(
                                    "{} from {}",
                                    title(s(e, "kind")),
                                    reader::sender(names, e)
                                )
                            })
                            .unwrap_or_else(|| "Open exchange".to_owned());
                        ui.add(
                            egui::Label::new(
                                RichText::new(kind)
                                    .size(theme::SMALL_TEXT)
                                    .color(p.ink(TEAL)),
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
                        ui.add_space(3.0_f32);
                        let mut job = egui::WidgetText::from(
                            RichText::new(widgets::short_text(clean, 240))
                                .size(theme::SMALL_TEXT)
                                .color(p.muted),
                        )
                        .into_layout_job(
                            ui.style(),
                            egui::FontSelection::Default,
                            egui::Align::Min,
                        );
                        Arc::make_mut(&mut job).wrap.max_rows = 2;
                        ui.add(egui::Label::new(job).wrap().selectable(false));
                    }
                })
                .response;
            let click_resp = ui
                .interact(frame_resp.rect, card_id, egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_ui(|ui| {
                    if let Some(clean) = &extract_clean {
                        ui.label(widgets::short_text(clean, 480));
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

fn paint_micro_chevron(
    painter: &egui::Painter,
    ctrl: [egui::Pos2; 4],
    t: f32,
    forward: bool,
    size: f32,
    color: Color32,
) {
    let pos = cubic_bezier_point(ctrl, t);
    let raw_tang = cubic_bezier_tangent(ctrl, t);
    let len = raw_tang.length();
    if len <= 1e-4_f32 {
        return;
    }
    let dir = (raw_tang / len) * if forward { 1.0_f32 } else { -1.0_f32 };
    let perp = egui::vec2(-dir.y, dir.x);
    let tip = pos + dir * (size * 0.55_f32);
    let back = pos - dir * (size * 0.45_f32);
    let wing = perp * (size * 0.48_f32);
    painter.add(egui::Shape::convex_polygon(
        vec![tip, back + wing, back - wing],
        color,
        Stroke::NONE,
    ));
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
        3 => &[-154.0_f32, -90.0_f32, -26.0_f32],
        4 => &[-154.0_f32, -26.0_f32, 26.0_f32, 154.0_f32],
        5 => &[-154.0_f32, -90.0_f32, -26.0_f32, 26.0_f32, 154.0_f32],
        6 => &[-154.0_f32, -114.0_f32, -66.0_f32, -26.0_f32, 26.0_f32, 154.0_f32],
        7 => &[
            -154.0_f32, -116.0_f32, -64.0_f32, -26.0_f32, 26.0_f32, 118.0_f32, 154.0_f32,
        ],
        _ => &[
            -154.0_f32, -118.0_f32, -62.0_f32, -26.0_f32, 26.0_f32, 62.0_f32, 118.0_f32,
            154.0_f32,
        ],
    }
}

fn make_dual_lane_ctrl(
    origin: egui::Pos2,
    target: egui::Pos2,
    r_start: f32,
    r_end: f32,
    lane_sign: f32,
    lane_sep: f32,
) -> [egui::Pos2; 4] {
    let delta = target - origin;
    let dist = delta.length().max(1.0_f32);
    let dir = delta / dist;
    let perp = egui::vec2(-dir.y, dir.x);
    let p0 = origin + dir * r_start + perp * (lane_sign * (lane_sep * 0.55_f32));
    let p3 = target - dir * r_end + perp * (lane_sign * (lane_sep * 0.55_f32));
    let chord_len = (p3 - p0).length().max(1.0_f32);
    let bow = (chord_len * 0.16_f32).clamp(11.0_f32, 32.0_f32) + lane_sep;
    let c1 = p0 + dir * (chord_len * 0.34_f32) + perp * (lane_sign * bow);
    let c2 = p3 - dir * (chord_len * 0.34_f32) + perp * (lane_sign * bow);
    [p0, c1, c2, p3]
}

fn paint_observatory_legend(
    painter: &egui::Painter,
    min_x: f32,
    right_x: f32,
    cy: f32,
    owner_name: &str,
    owner_ink: Color32,
    peer_ink: Color32,
    teal_ink: Color32,
    palette: theme::Palette,
) {
    let owner_short = owner_name
        .split_whitespace()
        .next()
        .unwrap_or(owner_name);
    let owner_label = format!("From {}", excerpt(owner_short, 12));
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
        (Swatch::Line(peer_ink), "From counterpart".to_owned()),
        (Swatch::Ring(teal_ink), "Saved account".to_owned()),
    ];
    let compact_spec = [
        (Swatch::Line(owner_ink), owner_label.clone()),
        (Swatch::Line(peer_ink), "Counterpart".to_owned()),
        (Swatch::Ring(teal_ink), "Account".to_owned()),
    ];
    let minimal_spec = [
        (Swatch::Line(owner_ink), owner_label),
        (Swatch::Line(peer_ink), "Counterpart".to_owned()),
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
    owner: &str,
    work: Option<&str>,
    owner_name: &str,
    flow: &FlowLedger,
    active_selected: Option<&Contact>,
    docked: bool,
    fold_room: Option<f32>,
    paint_sigil: &dyn Fn(&Ui, egui::Rect, &str),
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
    let owner_ink = palette.ink(persona_color(owner));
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
    let center = stage.center();
    let rx = (stage.width() * 0.37_f32)
        .clamp(96.0_f32, 310.0_f32)
        .min((stage.width() * 0.5_f32 - 26.0_f32).max(88.0_f32));
    let max_ry = if contacts.len() >= 7 {
        ((stage.height() * 0.5_f32 - 39.0_f32) / 0.883_f32).max(64.0_f32)
    } else {
        (stage.height() * 0.5_f32 - 24.0_f32).max(64.0_f32)
    };
    let ry = (stage.height() * 0.365_f32)
        .clamp(64.0_f32, 108.0_f32)
        .min(max_ry);

    struct OrbitalSlot<'a> {
        pos: egui::Pos2,
        sigil_rect: egui::Rect,
        pill_rect: egui::Rect,
        hit_rect: egui::Rect,
        out_ctrl: [egui::Pos2; 4],
        in_ctrl: [egui::Pos2; 4],
        mid: egui::Pos2,
        peer_ink: Color32,
        out_edge: Option<&'a PairFlowEdge>,
        in_edge: Option<&'a PairFlowEdge>,
        out_count: u64,
        in_count: u64,
        problem_count: u32,
        has_recent: bool,
    }

    let angles = orbital_angles_deg(contacts.len());
    let slots: Vec<OrbitalSlot<'_>> = contacts
        .iter()
        .enumerate()
        .map(|(n, contact)| {
            let deg = angles
                .get(n)
                .copied()
                .unwrap_or_else(|| -154.0_f32 + (n as f32) * (308.0_f32 / contacts.len().max(1) as f32));
            let rad = deg.to_radians();
            let pos = egui::pos2(center.x + rad.cos() * rx, center.y + rad.sin() * ry);
            let sigil_rect = egui::Rect::from_center_size(pos, egui::Vec2::splat(34.0_f32));
            let pill_w = (contact.name.chars().count() as f32 * 7.2_f32 + 20.0_f32).clamp(56.0_f32, 126.0_f32);
            let pill_center = egui::pos2(
                pos.x.clamp(stage.left() + pill_w * 0.5_f32, stage.right() - pill_w * 0.5_f32),
                (pos.y + 29.0_f32).min(stage.bottom() - 10.0_f32),
            );
            let pill_rect = egui::Rect::from_center_size(pill_center, egui::vec2(pill_w, 18.0_f32));
            let hit_rect = sigil_rect.expand(6.0_f32).union(pill_rect.expand(2.0_f32));

            let (out_edge, in_edge) = match (contact.person.kind, work) {
                (Kind::Persona, None) => flow.pair_summary(owner, &contact.person.id),
                _ => (None, None),
            };
            // Single source of truth: match the Dossier's recorded sent/received counts.
            let out_count = contact.sent;
            let in_count = contact.received;
            let problem_count = out_edge.map_or(0, |e| e.problem_count)
                + in_edge.map_or(0, |e| e.problem_count);
            let has_recent = out_edge.is_some_and(|e| is_recent_timestamp(e.latest_created, 15))
                || in_edge.is_some_and(|e| is_recent_timestamp(e.latest_created, 15));

            let both_lanes = out_count > 0 && in_count > 0;
            let lane_sep = if both_lanes { 6.5_f32 } else { 5.2_f32 };
            let out_ctrl = make_dual_lane_ctrl(center, pos, 32.0_f32, 23.0_f32, 1.0_f32, lane_sep);
            let in_ctrl = make_dual_lane_ctrl(center, pos, 32.0_f32, 23.0_f32, -1.0_f32, lane_sep);
            let mid = egui::pos2((center.x + pos.x) * 0.5_f32, (center.y + pos.y) * 0.5_f32);
            let peer_ink = match contact.person.kind {
                Kind::Persona => palette.ink(persona_color(&contact.person.id)),
                Kind::Operator => palette.ink(theme::BLUE),
            };

            OrbitalSlot {
                pos,
                sigil_rect,
                pill_rect,
                hit_rect,
                out_ctrl,
                in_ctrl,
                mid,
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
    let legend_peer_ink = focused_idx
        .and_then(|i| slots.get(i))
        .map(|s| s.peer_ink)
        .unwrap_or_else(|| palette.ink(PURPLE));
    paint_observatory_legend(
        &painter,
        title_x + title_sz.x + 12.0_f32,
        bounds.right() - 14.0_f32,
        hdr_y,
        owner_name,
        owner_ink,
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
                let neutral_ctrl =
                    make_dual_lane_ctrl(center, slot.pos, 32.0_f32, 23.0_f32, 1.0_f32, 4.0_f32);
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

            // Crisp directional chevron
            let chev_size = if is_focused { 6.2_f32 } else { 5.0_f32 };
            paint_micro_chevron(
                &painter,
                ctrl,
                if forward { 0.64_f32 } else { 0.36_f32 },
                forward,
                chev_size,
                hue.gamma_multiply(alpha_scale),
            );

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

        if slot.problem_count > 0 {
            paint_warning_diamond(&painter, slot.mid, if is_focused { 6.0_f32 } else { 5.0_f32 }, palette);
        }
    };

    for (n, (contact, slot)) in contacts.iter().zip(&slots).enumerate() {
        if focused_idx != Some(n) {
            paint_pair_ribbons(n, contact, slot);
        }
    }
    if let Some(hi) = focused_idx {
        paint_pair_ribbons(hi, &contacts[hi], &slots[hi]);
    }

    // Center focal persona 56px trait-seeded Optical Astrolabe sigil + subtle focal halo + name pill
    let focal_rect = egui::Rect::from_center_size(center, egui::Vec2::splat(56.0_f32));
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
        let pill_rect = egui::Rect::from_center_size(
            center + egui::vec2(0.0_f32, 41.0_f32),
            egui::vec2((osz.x + 14.0_f32).min(owner_max_w + 14.0_f32), 19.0_f32),
        );
        painter.rect(
            pill_rect,
            6.0_f32,
            palette.panel,
            Stroke::new(1.0_f32, owner_ink.gamma_multiply(0.45_f32)),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(
                pill_rect.center().x - osz.x * 0.5_f32,
                pill_rect.center().y - osz.y * 0.5_f32,
            ),
            owner_galley,
            owner_ink,
        );
    }

    // Orbital counterparty nodes: 34px trait-seeded sigil + 2px Relationship Account Ring + activity indicator + name pill
    for (n, (contact, slot)) in contacts.iter().zip(&slots).enumerate() {
        let is_focused = focused_idx == Some(n);
        let dimmed = focused_idx.is_some() && !is_focused;

        // Soft focus halo behind hovered/focused sigil
        if is_focused {
            painter.circle_filled(
                slot.pos,
                24.0_f32,
                slot.peer_ink
                    .gamma_multiply(if dark { 0.22_f32 } else { 0.13_f32 }),
            );
        }

        // Recessed plinth behind sigil so dashed orbital track never cuts through it
        painter.circle_filled(slot.pos, 20.0_f32, palette.field);

        match contact.person.kind {
            Kind::Persona => paint_sigil(ui, slot.sigil_rect, &contact.person.id),
            Kind::Operator => paint_operator_crest(ui, slot.sigil_rect, palette),
        }

        // 2px Relationship Account Ring (Current = solid TEAL, Retired = dashed muted, None = omitted)
        paint_account_ring(&painter, slot.pos, 20.5_f32, contact.note_status, palette);

        // Labeled shared-activity count badge only when multiple activities exist (avoid mystery "1" badge)
        if contact.activity_count > 1 {
            let act_center = slot.pos + egui::vec2(17.0_f32, -16.0_f32);
            let act_txt = if contact.activity_count > 99 {
                "99+ acts".to_owned()
            } else {
                format!("{} acts", contact.activity_count)
            };
            let act_galley =
                painter.layout_no_wrap(act_txt, FontId::monospace(8.5_f32), palette.muted);
            let act_w = (act_galley.size().x + 7.0_f32).max(24.0_f32);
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
        }

        // Subtle hairlined name pill when unfocused; crisp accented pill on hover/selection
        let is_active_label = is_focused || selected_idx == Some(n);
        let pill_fill = if is_active_label {
            palette
                .panel
                .lerp_to_gamma(slot.peer_ink, if dark { 0.16_f32 } else { 0.09_f32 })
        } else {
            Color32::from_rgba_unmultiplied(
                palette.field.r(),
                palette.field.g(),
                palette.field.b(),
                if dark { 215 } else { 232 },
            )
        };
        let pill_stroke = if is_active_label {
            Stroke::new(1.2_f32, slot.peer_ink.gamma_multiply(0.82_f32))
        } else {
            Stroke::new(0.7_f32, palette.hairline)
        };
        let pill_text_col = if is_active_label {
            palette.ink_on(slot.peer_ink, pill_fill)
        } else if dimmed {
            palette.ink_on(palette.muted, pill_fill)
        } else {
            palette.text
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
            5.0_f32,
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
        let latest_headline_owned: Option<String> = if let Some(wid) = work {
            flow.relays
                .iter()
                .rev()
                .find(|r| {
                    r.work_id == wid
                        && ((r.from_actor == owner && r.to.peer_id() == Some(c.person.id.as_str()))
                            || (r.from_actor == c.person.id && r.to.peer_id() == Some(owner)))
                })
                .map(|r| {
                    if !r.body_preview.trim().is_empty() {
                        r.body_preview.clone()
                    } else {
                        r.headline.clone()
                    }
                })
        } else {
            None
        };
        let latest_headline = latest_headline_owned.as_deref().or_else(|| match (s.out_edge, s.in_edge) {
            (Some(a), Some(b)) => {
                if a.latest_created >= b.latest_created {
                    a.latest_headline.as_deref().or(b.latest_headline.as_deref())
                } else {
                    b.latest_headline.as_deref().or(a.latest_headline.as_deref())
                }
            }
            (Some(a), None) => a.latest_headline.as_deref(),
            (None, Some(b)) => b.latest_headline.as_deref(),
            (None, None) => None,
        });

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
        let headline_display = latest_headline
            .map(strip_inline_markdown)
            .filter(|t| !t.is_empty())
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
                        ui.label(clean_hl);
                    });
                let hl_hov = hl_resp.hovered() || hl_resp.has_focus();
                let hl_col = if hl_hov {
                    palette.ink_on(owner_ink, palette.header)
                } else {
                    palette.muted
                };
                // Lay out `↗` separately so it stays pinned outside truncated text.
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
                let hl_galley = egui::WidgetText::from(
                    RichText::new(body_text).size(11.0_f32).color(hl_col),
                )
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Truncate),
                    text_avail,
                    egui::FontSelection::Default,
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
