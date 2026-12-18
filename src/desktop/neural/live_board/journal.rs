//! Browse what participants actually decided. Selecting an edition pins it
//! while new work arrives; this projection never schedules a persona.
use super::*;
use crate::desktop::design::safe_display;
use ai_personas::neural::store;
use std::{collections::HashMap, path::Path, sync::OnceLock};

#[derive(Clone, Debug)]
struct CharacterStance {
    leading_drives: Vec<String>,
    restrained_axes: Vec<String>,
    discretionary_effect: String,
}

const MAX_STANCES_CACHE: usize = 512;

struct JournalWorkCache {
    root: PathBuf,
    work: String,
    decisions_len: usize,
    first_inv: String,
    last_inv: String,
    all_work_indices: Vec<usize>,
    indices_by_person: BTreeMap<String, Vec<usize>>,
    inv_positions: HashMap<String, (usize, usize)>,
}

#[derive(Default)]
pub(super) struct Journal {
    person: Option<String>,
    pinned: Option<String>,
    stances: BTreeMap<(PathBuf, String), Arc<OnceLock<Option<CharacterStance>>>>,
    stance_order: VecDeque<(PathBuf, String)>,
    work_cache: Option<Arc<JournalWorkCache>>,
}

impl Journal {
    fn stance(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        selected: &Value,
    ) -> Option<CharacterStance> {
        if let Some(parsed) = selected
            .get("character_stance")
            .filter(|v| v.is_object())
            .and_then(parse_character_stance)
        {
            return Some(parsed);
        }
        if let Some(parsed) = selected
            .get("character_state")
            .filter(|v| v.is_object())
            .and_then(parse_character_state_as_stance)
        {
            return Some(parsed);
        }
        let response_ref = selected["response"].as_str().filter(|r| !r.is_empty());
        let invocation = s(selected, "invocation");
        let id_key = if let Some(reference) = response_ref {
            reference.to_owned()
        } else if !invocation.is_empty() {
            format!("invocation:{invocation}")
        } else {
            return None;
        };
        let key = (root.to_path_buf(), id_key);
        if let Some(slot) = self.stances.get(&key) {
            return slot.get().and_then(|cached| cached.clone());
        }
        while self.stances.len() >= MAX_STANCES_CACHE {
            if let Some(oldest) = self.stance_order.pop_front() {
                self.stances.remove(&oldest);
            } else {
                self.stances.clear();
                break;
            }
        }
        let slot = Arc::new(OnceLock::new());
        let target = Arc::clone(&slot);
        let root = root.to_path_buf();
        let response_ref = response_ref.map(str::to_owned);
        let invocation = invocation.to_owned();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let loaded = load_character_stance(&root, response_ref.as_deref(), &invocation);
            let _ = target.set(loaded);
            ctx.request_repaint();
        });
        self.stance_order.push_back(key.clone());
        self.stances.insert(key, slot);
        None
    }
}

fn parse_character_stance(value: &Value) -> Option<CharacterStance> {
    let obj = value.as_object()?;
    let clean_list = |key: &str| -> Vec<String> {
        obj.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|item| !clean_axis_label(item).is_empty())
            .map(str::to_owned)
            .collect()
    };
    let leading_drives = clean_list("leading_drives");
    let restrained_axes = clean_list("restrained_axes");
    let discretionary_effect = obj
        .get("discretionary_effect")
        .and_then(Value::as_str)
        .map(clean_effect)
        .unwrap_or("")
        .to_owned();
    if leading_drives.is_empty()
        && restrained_axes.is_empty()
        && discretionary_effect.is_empty()
    {
        return None;
    }
    Some(CharacterStance {
        leading_drives,
        restrained_axes,
        discretionary_effect,
    })
}

fn clean_effect(raw: &str) -> &str {
    raw.trim()
        .trim_matches(|c| matches!(c, '"' | '“' | '”'))
        .trim()
}

fn parse_character_state_as_stance(state: &Value) -> Option<CharacterStance> {
    let obj = state.as_object()?;
    let read_poles = |key: &str| -> Vec<String> {
        obj.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| {
                item.get("axis")
                    .and_then(Value::as_str)
                    .or_else(|| item.as_str())
            })
            .map(str::trim)
            .filter(|item| !clean_axis_label(item).is_empty())
            .map(str::to_owned)
            .collect()
    };
    let mut leading_drives = read_poles("dominant_poles");
    let mut restrained_axes = read_poles("restrained_poles");
    if leading_drives.is_empty() && restrained_axes.is_empty() {
        if let Some(incl) = obj.get("inclinations").and_then(Value::as_object) {
            let mut vals: Vec<(f64, String)> = incl
                .iter()
                .filter_map(|(axis, v)| {
                    let num = v.as_f64().or_else(|| v.get("value").and_then(Value::as_f64))?;
                    (!clean_axis_label(axis).is_empty()).then(|| (num, axis.clone()))
                })
                .collect();
            vals.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            leading_drives = vals
                .iter()
                .filter(|(v, _)| *v >= 0.25)
                .take(3)
                .map(|(_, axis)| axis.clone())
                .collect();
            restrained_axes = vals
                .iter()
                .rev()
                .filter(|(v, _)| *v <= -0.20)
                .take(3)
                .map(|(_, axis)| axis.clone())
                .collect();
        }
    }
    if leading_drives.is_empty() && restrained_axes.is_empty() {
        return None;
    }
    Some(CharacterStance {
        leading_drives,
        restrained_axes,
        discretionary_effect: String::new(),
    })
}

fn load_character_stance(
    root: &Path,
    response_ref: Option<&str>,
    invocation: &str,
) -> Option<CharacterStance> {
    let db = store::open_inspection(root).ok()?;
    let digest = response_ref
        .and_then(|r| r.strip_prefix("object:"))
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            if invocation.is_empty() {
                return None;
            }
            db.query_row(
                "SELECT response FROM invocations WHERE id = ?1 AND state = 'accepted'",
                [invocation],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
            .filter(|d| !d.is_empty())
        });
    if let Some(digest) = digest {
        if let Ok(decision) = store::object::<Value>(&db, &digest) {
            if let Some(stance) = parse_character_stance(&decision["character_stance"]) {
                return Some(stance);
            }
        }
    }
    if invocation.is_empty() {
        return None;
    }
    // DecisionV4: derive leading & restrained drives from `character_use.character_state`
    // (or `compass`), falling back to the invocation snapshot's `data.tray_1_compass` / `data.character_state`.
    if let Some(usage_bytes) = db
        .query_row(
            "SELECT o.bytes FROM heads h JOIN objects o ON o.digest = h.digest WHERE h.kind = 'character_use' AND h.id = ?1",
            [invocation],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .ok()
    {
        if let Ok(usage) = serde_json::from_slice::<Value>(&usage_bytes) {
            if let Some(stance) = parse_character_state_as_stance(&usage["character_state"])
                .or_else(|| parse_character_state_as_stance(&usage["compass"]))
            {
                return Some(stance);
            }
        }
    }
    if let Some(snap_digest) = db
        .query_row(
            "SELECT snapshot FROM invocations WHERE id = ?1",
            [invocation],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .filter(|d| !d.is_empty())
    {
        if let Ok(snap) = store::object::<Value>(&db, &snap_digest) {
            if let Some(stance) = snap["data"]
                .get("character_state")
                .and_then(parse_character_state_as_stance)
                .or_else(|| {
                    snap["data"]
                        .get("tray_1_compass")
                        .and_then(parse_character_state_as_stance)
                })
                .or_else(|| {
                    snap.get("tray_1_compass")
                        .and_then(parse_character_state_as_stance)
                })
            {
                return Some(stance);
            }
        }
    }
    None
}

fn parse_evaluation_as_stance(
    eval: &ai_personas::persona_model::Evaluation,
) -> Option<CharacterStance> {
    let leading_drives: Vec<String> = widgets::top_drives(eval, 3)
        .into_iter()
        .filter(|(axis, val)| val.is_finite() && *val > 0.0 && !clean_axis_label(axis).is_empty())
        .map(|(axis, _)| axis)
        .collect();
    let mut restrained: Vec<(f64, &str)> = eval
        .outputs
        .iter()
        .filter_map(|(axis, out)| {
            (out.value.is_finite() && out.value <= -0.20 && !clean_axis_label(axis).is_empty())
                .then_some((out.value, axis.as_str()))
        })
        .collect();
    restrained.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let restrained_axes: Vec<String> = restrained
        .into_iter()
        .take(3)
        .map(|(_, axis)| axis.to_owned())
        .collect();
    if leading_drives.is_empty() && restrained_axes.is_empty() {
        return None;
    }
    Some(CharacterStance {
        leading_drives,
        restrained_axes,
        discretionary_effect: String::new(),
    })
}

fn fallback_row_stance(
    row: &Value,
    participations: &[Value],
    evaluations: &BTreeMap<String, ai_personas::persona_model::Evaluation>,
    characters: &BTreeMap<String, super::super::data::Character>,
) -> Option<CharacterStance> {
    if let Some(outputs) = row
        .get("evaluation")
        .and_then(|ev| ev.get("outputs"))
        .and_then(Value::as_object)
    {
        let mut vals: Vec<(f64, String)> = outputs
            .iter()
            .filter_map(|(axis, v)| {
                let num = v
                    .as_f64()
                    .or_else(|| v.get("value").and_then(Value::as_f64))?;
                (num.is_finite() && !clean_axis_label(axis).is_empty())
                    .then(|| (num, axis.clone()))
            })
            .collect();
        vals.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let leading_drives: Vec<String> = vals
            .iter()
            .filter(|(v, _)| *v > 0.0)
            .take(3)
            .map(|(_, axis)| axis.clone())
            .collect();
        let restrained_axes: Vec<String> = vals
            .iter()
            .rev()
            .filter(|(v, _)| *v <= -0.20)
            .take(3)
            .map(|(_, axis)| axis.clone())
            .collect();
        if !leading_drives.is_empty() || !restrained_axes.is_empty() {
            return Some(CharacterStance {
                leading_drives,
                restrained_axes,
                discretionary_effect: String::new(),
            });
        }
    }
    let actor = s(row, "actor");
    let work = s(row, "work");
    let eval = row["evaluation"]
        .as_str()
        .and_then(|eref| evaluations.get(eref))
        .or_else(|| {
            if actor.is_empty() {
                return None;
            }
            if row["basis"].as_str() == Some("baseline") {
                characters.get(actor).map(|c| &c.baseline)
            } else {
                participations
                    .iter()
                    .map(|r| &r["body"])
                    .find(|b| b["work"] == work && b["persona"] == actor)
                    .and_then(|b| b["last_evaluation"].as_str())
                    .and_then(|eref| evaluations.get(eref))
                    .or_else(|| characters.get(actor).map(|c| &c.baseline))
            }
        });
    if let Some(stance) = eval.and_then(parse_evaluation_as_stance) {
        return Some(stance);
    }
    let reason = clean_effect(s(&row["judgment"], "reason"));
    if !reason.is_empty() {
        return Some(CharacterStance {
            leading_drives: Vec::new(),
            restrained_axes: Vec::new(),
            discretionary_effect: excerpt(reason, 180),
        });
    }
    None
}

pub(super) fn clean_axis_label(raw: &str) -> String {
    raw.trim()
        .trim_start_matches(['↑', '↓'])
        .trim()
        .replace('_', " ")
}

fn axis_meaning(raw: &str) -> Option<&'static str> {
    let contract = super::super::radar::standard_contract();
    let token = raw
        .trim()
        .trim_start_matches(['↑', '↓', '+', '-'])
        .trim()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    contract
        .outputs
        .iter()
        .find(|axis| axis.id == token)
        .map(|axis| axis.meaning.as_str())
}

fn stance_pill(ui: &mut Ui, text: &str, color: Color32, emphasized: bool, hover: &str) {
    let p = theme::palette(ui);
    let fill = if emphasized {
        p.panel
            .lerp_to_gamma(color, if p.dark { 0.20_f32 } else { 0.12_f32 })
    } else {
        p.wash(color)
    };
    let ink = p.ink_on(color, fill);
    let stroke_width = if emphasized { 0.9_f32 } else { 0.75_f32 };
    let rich = if emphasized {
        design::semibold(text, theme::SMALL_TEXT).color(ink)
    } else {
        design::medium(text, theme::SMALL_TEXT).color(ink)
    };
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(stroke_width, p.border_for(color)))
        .inner_margin(egui::Margin::symmetric(7, 2))
        .corner_radius(10);
    let text_size = egui::WidgetText::from(rich.clone())
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
        .size();
    let desired = text_size + frame.total_margin().sum();
    ui.allocate_ui_with_layout(
        desired,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            frame
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(rich)
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(false),
                    );
                })
                .response
                .on_hover_text(hover);
        },
    );
}

fn mini_stance_pill(ui: &mut Ui, text: &str, color: Color32, hover: &str) {
    let p = theme::palette(ui);
    let fill = p.wash(color);
    let ink = p.ink_on(color, fill);
    let rich = design::semibold(text, 10.5_f32).color(ink);
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, p.border_for(color)))
        .inner_margin(egui::Margin::symmetric(5, 1))
        .corner_radius(8);
    let text_size = egui::WidgetText::from(rich.clone())
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
        .size();
    let desired = text_size + frame.total_margin().sum();
    ui.allocate_ui_with_layout(
        desired,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            frame
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(rich)
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(false),
                    );
                })
                .response
                .on_hover_text(hover);
        },
    );
}

fn short_journal_utc(utc: &str) -> &str {
    if let Some((_, time_part)) = utc.split_once(' ') {
        time_part.trim_end_matches(" UTC")
    } else {
        utc
    }
}

const STOP_CORAL: Color32 = Color32::from_rgb(237, 133, 130);

fn continuation_badge(ui: &mut Ui, label: &str, color: Color32) {
    let p = theme::palette(ui);
    let fill = p.wash(color);
    let ink = p.ink_on(color, fill);
    let rich = design::mono_bold(label, 11.0_f32)
        .extra_letter_spacing(1.0_f32)
        .color(ink);
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.85_f32, p.border_for(color)))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .corner_radius(6);
    let text_size = egui::WidgetText::from(rich.clone())
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
        .size();
    let desired = text_size + frame.total_margin().sum();
    ui.allocate_ui_with_layout(
        desired,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            frame.show(ui, |ui| {
                ui.add(
                    egui::Label::new(rich)
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(false),
                );
            });
        },
    );
}

fn render_character_stance(
    ui: &mut Ui,
    p: theme::Palette,
    tint: Color32,
    stance: &CharacterStance,
) {
    let dark = ui.visuals().dark_mode;
    let restrained_base = theme::ACCENT.lerp_to_gamma(STOP_CORAL, 0.35_f32);
    egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(11, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("CHARACTER STANCE")
                        .monospace()
                        .size(11.0_f32)
                        .color(p.muted)
                        .extra_letter_spacing(1.1_f32),
                )
                .on_hover_text(
                    "Active character drives and restrained axes steering discretionary choices on this turn.",
                );
                for axis in &stance.leading_drives {
                    let clean = clean_axis_label(axis);
                    if clean.is_empty() {
                        continue;
                    }
                    let hover = match axis_meaning(axis) {
                        Some(meaning) => format!("Leading drive · {meaning}"),
                        None => "Leading drive on this turn".to_owned(),
                    };
                    stance_pill(ui, &format!("↑ {clean}"), TEAL, true, &hover);
                }
                for axis in &stance.restrained_axes {
                    let clean = clean_axis_label(axis);
                    if clean.is_empty() {
                        continue;
                    }
                    let hover = match axis_meaning(axis) {
                        Some(meaning) => format!("Restrained axis · {meaning}"),
                        None => "Restrained axis on this turn".to_owned(),
                    };
                    stance_pill(ui, &format!("↓ {clean}"), restrained_base, false, &hover);
                }
            });
            let effect = clean_effect(&stance.discretionary_effect);
            if !effect.is_empty() {
                ui.add_space(7.0_f32);
                let quote = egui::Frame::new()
                    .inner_margin(egui::Margin {
                        left: 12,
                        right: 4,
                        top: 2,
                        bottom: 2,
                    })
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(design::safe_display_italic(
                                &format!("“{effect}”"),
                                18.0_f32,
                                p.text,
                            ))
                                .wrap(),
                        );
                    });
                let qrect = quote.response.rect;
                let rule_bottom = (qrect.bottom() - 2.0_f32).max(qrect.top() + 6.0_f32);
                ui.painter().rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(qrect.left() + 1.0_f32, qrect.top() + 2.0_f32),
                        egui::pos2(qrect.left() + 3.0_f32, rule_bottom),
                    ),
                    1.0_f32,
                    tint.gamma_multiply(if dark { 0.68_f32 } else { 0.55_f32 }),
                );
            }
        });
}

impl Board {
    pub(in super::super) fn holding_choice(&self, reference: &str) -> bool {
        self.view == View::Journal && self.journal.pinned.as_deref().is_some_and(|id| reference == format!("experience:{id}@1"))
    }
}

enum Action {
    Inspect(String),
    Profile(String),
    Select(String),
    Images,
    Preview,
    Character,
    Older,
    Newer,
    Latest,
}

impl App {
    fn resolve_evidence(&self, reference: &str) -> (Option<(&'static str, Color32)>, String) {
        if reference.starts_with("asset:") {
            if let Some(asset) = self
                .snapshot
                .assets
                .iter()
                .find(|a| a["reference"] == reference)
            {
                let path = s(&asset["body"], "path");
                if !path.is_empty() {
                    let pill = widgets::format_pill(path);
                    let label = match reference.rsplit_once('@') {
                        Some((_, rev)) => format!("{path} (v{rev})"),
                        None => path.to_owned(),
                    };
                    return (Some(pill), label);
                }
            }
        } else if reference.starts_with("delivery:") {
            let title = self
                .records("deliveries")
                .iter()
                .find(|d| inbox::handle(d) == reference)
                .map(|d| s(&d["body"], "title"))
                .filter(|t| !t.is_empty())
                .or_else(|| {
                    let seq = self.home_index.delivery_issue(reference)?;
                    let idx = self
                        .events
                        .binary_search_by_key(&seq, |e| e["event"].as_i64().unwrap_or(-1))
                        .ok()?;
                    let body = &self.events[idx]["body"];
                    body["title"]
                        .as_str()
                        .or_else(|| body["record"]["title"].as_str())
                        .filter(|t| !t.is_empty())
                });
            if let Some(title) = title {
                let label = match reference.rsplit_once('@') {
                    Some((_, rev)) => format!("{title} (v{rev})"),
                    None => title.to_owned(),
                };
                return (Some(("DELIVERY", PURPLE)), label);
            }
        } else if reference.starts_with("human_request:") {
            if let Some(req) = self
                .records("human_requests")
                .iter()
                .find(|r| inbox::handle(r) == reference)
            {
                let title = s(&req["body"], "title");
                if !title.is_empty() {
                    return (Some(("REQUEST", theme::ACCENT)), title.to_owned());
                }
            }
        } else if reference.starts_with("outcome:") {
            if let Some(out) = self
                .records("outcomes")
                .iter()
                .find(|r| inbox::handle(r) == reference)
            {
                let desc = s(&out["body"], "description");
                if !desc.is_empty() {
                    return (Some(("OUTCOME", TEAL)), excerpt(desc, 80));
                }
            }
        } else if let Some(idx) = home_navigation::event_position(&self.events, reference) {
            let ev = &self.events[idx];
            let seq = ev["event"].as_i64().unwrap_or(0);
            let label = format!(
                "#{seq} · {} {}",
                self.event_author(ev),
                self.event_heading(ev)
            );
            return (Some(("EVENT", theme::BLUE)), excerpt(&label, 86));
        }
        (None, reference.to_owned())
    }
    /// Follow a receipt to the actual choice, even when sender and receiver
    /// worked in different activities. Later choices must not move this view.
    pub(in super::super) fn open_choice_or_record(&mut self, ctx: &egui::Context, reference: String) {
        let call = reference.strip_prefix("experience:").and_then(|r| r.strip_suffix("@1"));
        let choice = call.and_then(|id| {
            self.character_decisions.iter().find(|d| d["invocation"] == id && d["character_use"].is_string())
        });
        if let Some(choice) = choice {
            let work = s(choice, "work").to_owned();
            let person = s(choice, "actor").to_owned();
            let pinned = s(choice, "invocation").to_owned();
            self.open_home_activity(&work);
            self.persona.clone_from(&person);
            self.live_board.view = View::Journal;
            self.live_board.journal.person = Some(person);
            self.live_board.journal.pinned = Some(pinned);
        } else {
            self.open_resource(ctx, reference);
        }
    }

    fn journal_work_cache(&mut self) -> Arc<JournalWorkCache> {
        let decisions_len = self.character_decisions.len();
        let first_inv = self
            .character_decisions
            .first()
            .map_or("", |d| s(d, "invocation"));
        let last_inv = self
            .character_decisions
            .last()
            .map_or("", |d| s(d, "invocation"));
        if let Some(cached) = self.live_board.journal.work_cache.as_ref() {
            if cached.root == self.root
                && cached.work == self.work
                && cached.decisions_len == decisions_len
                && cached.first_inv == first_inv
                && cached.last_inv == last_inv
            {
                return Arc::clone(cached);
            }
        }
        let mut all_work_indices = Vec::new();
        let mut indices_by_person: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut inv_positions: HashMap<String, (usize, usize)> = HashMap::new();
        for (idx, d) in self.character_decisions.iter().enumerate().rev() {
            if d["work"] == self.work && d["character_use"].is_string() {
                let all_pos = all_work_indices.len();
                all_work_indices.push(idx);
                let person_pos = if let Some(actor) = d["actor"].as_str() {
                    if let Some(list) = indices_by_person.get_mut(actor) {
                        let pos = list.len();
                        list.push(idx);
                        pos
                    } else {
                        indices_by_person.insert(actor.to_owned(), vec![idx]);
                        0
                    }
                } else {
                    usize::MAX
                };
                if let Some(inv) = d["invocation"].as_str() {
                    if !inv_positions.contains_key(inv) {
                        inv_positions.insert(inv.to_owned(), (all_pos, person_pos));
                    }
                }
            }
        }
        let built = Arc::new(JournalWorkCache {
            root: self.root.clone(),
            work: self.work.clone(),
            decisions_len,
            first_inv: first_inv.to_owned(),
            last_inv: last_inv.to_owned(),
            all_work_indices,
            indices_by_person,
            inv_positions,
        });
        self.live_board.journal.work_cache = Some(Arc::clone(&built));
        built
    }

    pub(super) fn decision_journal(&mut self, ui: &mut Ui) {
        let scroll_rect = ui.available_rect_before_wrap().intersect(ui.clip_rect());
        let scroll_h = scroll_rect.height().max(80.0_f32);
        ui.scope(|ui| {
        ui.visuals_mut().clip_rect_margin = 0.0_f32;
        ui.set_clip_rect(scroll_rect);
        egui::ScrollArea::vertical()
            .id_salt(("decision-journal", &self.work))
            .max_height(scroll_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let p = theme::palette(ui);
                self.finding_return_link(ui);
                ui.label(
                    RichText::new(
                        "Read what each persona judged sufficient, what was still open, and why they chose to continue, wait or stop.",
                    )
                    .size(12.5_f32)
                    .color(p.muted),
                );
                ui.add_space(7.0_f32);
                let cache = self.journal_work_cache();
                let mut person = self.live_board.journal.person.clone();
                let total_work_choices = cache.all_work_indices.len();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                    let everyone_active = person.is_none();
                    let ev_fill = if everyone_active {
                        p.wash(theme::ACCENT)
                    } else {
                        p.panel
                    };
                    let ev_ink = p.ink_on(theme::ACCENT, ev_fill);
                    let ev_stroke = if everyone_active {
                        Stroke::new(1.0_f32, p.border_for(theme::ACCENT))
                    } else {
                        Stroke::new(0.75_f32, p.border)
                    };
                    let mut ev_painter = None;
                    let mut ev_slot = None;
                    let ev_frame = egui::Frame::new()
                        .fill(ev_fill)
                        .stroke(ev_stroke)
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            let painter = ui.painter().clone();
                            ev_slot = Some(painter.add(egui::Shape::Noop));
                            ev_painter = Some(painter);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                theme::glyph(
                                    ui,
                                    Icon::People,
                                    if everyone_active { ev_ink } else { p.muted },
                                );
                                let lbl = if everyone_active {
                                    design::semibold("Everyone", 12.0_f32).color(ev_ink)
                                } else {
                                    design::medium("Everyone", 12.0_f32).color(p.text)
                                };
                                ui.add(egui::Label::new(lbl).selectable(false));
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(total_work_choices.to_string())
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(p.muted),
                                    )
                                    .selectable(false),
                                );
                            });
                        });
                    let ev_resp = ev_frame
                        .response
                        .interact(egui::Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(format!(
                            "Show recorded decisions from everyone ({} total)",
                            counted(total_work_choices as u64, "decision", "decisions"),
                        ));
                    ev_resp.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            ui.is_enabled(),
                            everyone_active,
                            "Everyone",
                        )
                    });
                    if !everyone_active && ev_resp.hovered() {
                        if let (Some(painter), Some(slot)) = (ev_painter, ev_slot) {
                            painter.set(
                                slot,
                                egui::Shape::Rect(egui::epaint::RectShape::filled(
                                    ev_resp.rect.shrink(1.0_f32),
                                    egui::CornerRadius::same(5),
                                    p.hover,
                                )),
                            );
                        }
                        ui.painter().rect_stroke(
                            ev_resp.rect,
                            egui::CornerRadius::same(6),
                            Stroke::new(0.9_f32, p.border_for(theme::ACCENT)),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if ev_resp.has_focus() {
                        ui.painter().rect_stroke(
                            ev_resp.rect,
                            egui::CornerRadius::same(6),
                            Stroke::new(1.5_f32, p.accent),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if ev_resp.clicked() {
                        person = None;
                    }
                    for member in self
                        .records("participation")
                        .iter()
                        .map(|r| &r["body"])
                        .filter(|m| m["work"] == self.work)
                    {
                        let id = s(member, "persona");
                        let n = cache.indices_by_person.get(id).map_or(0, Vec::len);
                        let active = person.as_deref() == Some(id);
                        let hue = self.color(id);
                        let chip_fill = if active { p.wash(hue) } else { p.panel };
                        let ink = p.ink_on(hue, chip_fill);
                        let chip_stroke = if active {
                            Stroke::new(1.0_f32, p.border_for(hue))
                        } else {
                            Stroke::new(0.75_f32, p.border)
                        };
                        let mut chip_painter = None;
                        let mut chip_slot = None;
                        let chip_frame = egui::Frame::new()
                            .fill(chip_fill)
                            .stroke(chip_stroke)
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                let painter = ui.painter().clone();
                                chip_slot = Some(painter.add(egui::Shape::Noop));
                                chip_painter = Some(painter);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    let (sig_r, _) = ui.allocate_exact_size(
                                        egui::Vec2::splat(16.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    self.paint_persona_sigil(
                                        ui,
                                        sig_r,
                                        id,
                                        Some(self.work.as_str()),
                                    );
                                    let lbl = if active {
                                        design::semibold(self.label(id), 12.0_f32).color(ink)
                                    } else {
                                        design::medium(self.label(id), 12.0_f32).color(p.text)
                                    };
                                    ui.add(egui::Label::new(lbl).selectable(false));
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(n.to_string())
                                                .monospace()
                                                .size(10.5_f32)
                                                .color(p.muted),
                                        )
                                        .selectable(false),
                                    );
                                });
                            });
                        let chip = chip_frame
                            .response
                            .interact(egui::Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!(
                                "Filter Decision journal to {} ({} recorded)",
                                self.label(id),
                                counted(n as u64, "decision", "decisions"),
                            ));
                        let name = self.label(id);
                        chip.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                ui.is_enabled(),
                                active,
                                name,
                            )
                        });
                        if !active && chip.hovered() {
                            if let (Some(painter), Some(slot)) = (chip_painter, chip_slot) {
                                painter.set(
                                    slot,
                                    egui::Shape::Rect(egui::epaint::RectShape::filled(
                                        chip.rect.shrink(1.0_f32),
                                        egui::CornerRadius::same(5),
                                        p.hover,
                                    )),
                                );
                            }
                            ui.painter().rect_stroke(
                                chip.rect,
                                egui::CornerRadius::same(6),
                                Stroke::new(0.9_f32, p.border_for(hue)),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if chip.has_focus() {
                            ui.painter().rect_stroke(
                                chip.rect,
                                egui::CornerRadius::same(6),
                                Stroke::new(1.5_f32, p.accent),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if chip.clicked() {
                            person = if active { None } else { Some(id.to_owned()) };
                        }
                    }
                });
                if person != self.live_board.journal.person {
                    self.live_board.journal.person = person;
                    self.live_board.journal.pinned = None;
                }
                let pinned_id = self.live_board.journal.pinned.clone();
                let filter_person = self.live_board.journal.person.clone();
                let choice_indices: &[usize] = match filter_person.as_deref() {
                    None => &cache.all_work_indices,
                    Some(id) => cache
                        .indices_by_person
                        .get(id)
                        .map_or(&[], Vec::as_slice),
                };
                let Some(&latest_idx) = choice_indices.first() else {
                    ui.separator();
                    ui.weak("No accepted work decision under an active character in this selection yet.");
                    return;
                };
                let latest = &self.character_decisions[latest_idx];
                // Store the selected decision's identity rather than list offset
                // so a new arrival cannot replace the open record.
                let Some(sel_idx) = (match pinned_id.as_deref() {
                    None => Some(0),
                    Some(id) => cache
                        .inv_positions
                        .get(id)
                        .and_then(|&(all_pos, person_pos)| {
                            let pos = if filter_person.is_none() {
                                all_pos
                            } else {
                                person_pos
                            };
                            choice_indices
                                .get(pos)
                                .and_then(|&idx| self.character_decisions.get(idx))
                                .is_some_and(|d| d["invocation"] == id)
                                .then_some(pos)
                        }),
                }) else {
                    ui.weak("The selected decision is unavailable.");
                    if ui.button("Show latest").clicked() {
                        self.live_board.journal.pinned = None;
                    }
                    return;
                };
                let selected = &self.character_decisions[choice_indices[sel_idx]];
                let newer_id = sel_idx
                    .checked_sub(1)
                    .and_then(|i| choice_indices.get(i))
                    .and_then(|&idx| self.character_decisions.get(idx))
                    .and_then(|d| d["invocation"].as_str())
                    .map(str::to_owned);
                let older_id = choice_indices
                    .get(sel_idx + 1)
                    .and_then(|&idx| self.character_decisions.get(idx))
                    .and_then(|d| d["invocation"].as_str())
                    .map(str::to_owned);
                let latest_inv = s(latest, "invocation").to_owned();
                let mut action = None;
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(older_id.is_some(), egui::Button::new("← Older")).clicked() {
                        action = Some(Action::Older);
                    }
                    if ui.add_enabled(newer_id.is_some(), egui::Button::new("Newer →")).clicked() {
                        action = Some(Action::Newer);
                    }
                    ui.label(
                        RichText::new(format!("{} / {}", sel_idx + 1, choice_indices.len()))
                            .monospace()
                            .size(11.0_f32)
                            .color(p.muted),
                    );
                    if self.live_board.journal.pinned.is_none() {
                        ui.small("Following latest");
                        if ui.small_button("Hold this decision").clicked() {
                            self.live_board.journal.pinned = selected["invocation"].as_str().map(str::to_owned);
                        }
                    } else {
                        ui.small(if latest["invocation"] == selected["invocation"] { "Held at latest" } else { "Reading history" });
                        if ui.small_button("Follow latest").clicked() { action = Some(Action::Latest); }
                    }
                });
                ui.add_space(7.0_f32);
                let stance = self
                    .live_board
                    .journal
                    .stance(ui.ctx(), &self.root, selected);
                let id = s(selected, "actor");
                let hue = self.color(id);
                let tint = p.ink(hue);
                let actor_name = self.label(id);
                let assessment = &selected["judgment"];
                let (label, color) = match s(assessment, "status") {
                    "ongoing" => ("Work in progress", tint),
                    "blocked" => ("Reports a blocker", p.ink(theme::ACCENT)),
                    "partial" => ("Partial result", p.ink(theme::ACCENT)),
                    "individual_sufficient" => ("Judges own contribution sufficient", tint),
                    "shared_sufficient" => ("Judges shared work sufficient", tint),
                    _ => ("Recorded assessment", p.muted),
                };
                let panel = egui::Frame::new()
                    .fill(p.header)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(8)
                    .inner_margin(egui::Margin {
                        left: 16,
                        right: 14,
                        top: 14,
                        bottom: 14,
                    })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            let (sig_rect, sig_resp) = ui.allocate_exact_size(
                                egui::Vec2::splat(36.0_f32),
                                egui::Sense::click(),
                            );
                            self.paint_persona_sigil(ui, sig_rect, id, Some(self.work.as_str()));
                            if sig_resp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!("Open {actor_name}’s profile"))
                                .clicked()
                            {
                                action = Some(Action::Profile(id.to_owned()));
                            }
                            ui.label(safe_display(actor_name, 25.0_f32, tint))
                                .on_hover_text(id);
                            theme::badge(ui, label, color);
                            if let Some(basis) = selected["basis"].as_str() {
                                let (basis_label, basis_color) = match basis {
                                    "contextual" => ("Contextual", TEAL),
                                    "baseline" => ("Baseline", p.muted),
                                    other => (other, p.muted),
                                };
                                theme::badge(ui, basis_label, basis_color);
                            }
                            let accepted_utc = s(selected, "accepted_utc");
                            if !accepted_utc.is_empty() {
                                ui.label(
                                    RichText::new(accepted_utc)
                                        .monospace()
                                        .size(11.5_f32)
                                        .color(p.muted),
                                );
                            }
                        });
                        if let Some(stance) = &stance {
                            ui.add_space(8.0_f32);
                            render_character_stance(ui, p, tint, stance);
                        }
                        ui.add_space(if stance.is_some() { 9.0_f32 } else { 5.0_f32 });
                        let reason = s(assessment, "reason");
                        if !reason.is_empty() {
                            document::message_markdown(ui, reason);
                        }
                    });
                let rect = panel.response.rect.shrink(1.0_f32);
                let bar_bottom = (rect.bottom() - 8.0_f32).max(rect.top() + 12.0_f32);
                ui.painter().rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(rect.left() + 2.5_f32, rect.top() + 8.0_f32),
                        egui::pos2(rect.left() + 5.5_f32, bar_bottom),
                    ),
                    1.5_f32,
                    tint,
                );
                ui.add_space(10.0_f32);
                let remaining = |ui: &mut Ui| {
                    let items = assessment["remaining"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(7)
                        .inner_margin(egui::Margin::symmetric(13, 11))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                eyebrow(ui, "Still needed at this decision");
                                if !items.is_empty() {
                                    ui.label(
                                        RichText::new(format!("·  {}", items.len()))
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.muted),
                                    );
                                }
                            });
                            ui.add_space(6.0_f32);
                            if items.is_empty() {
                                ui.label(
                                    RichText::new("No remaining items listed by this persona.")
                                        .color(p.muted),
                                );
                            }
                            for text in items.iter().filter_map(Value::as_str) {
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    ui.label(RichText::new("•").color(p.muted));
                                    ui.vertical(|ui| {
                                        ui.set_width(ui.available_width());
                                        document::message_markdown(ui, text);
                                    });
                                });
                            }
                        });
                };
                let next = |ui: &mut Ui| {
                    let step = &selected["continuation"];
                    let (badge_label, badge_color, text) = match s(step, "kind") {
                        "ready" => ("CONTINUE", TEAL, s(step, "purpose")),
                        "wait" => ("WAIT", theme::BLUE, s(step, "reason")),
                        "stop" => ("STOP", STOP_CORAL, s(step, "reason")),
                        _ => ("UNRECORDED", p.muted, ""),
                    };
                    let badge_ink = p.ink(badge_color);
                    let dark = ui.visuals().dark_mode;
                    let step_frame = egui::Frame::new()
                        .fill(p.panel.lerp_to_gamma(
                            badge_color,
                            if dark { 0.04_f32 } else { 0.025_f32 },
                        ))
                        .stroke(Stroke::new(
                            1.0_f32,
                            p.border.lerp_to_gamma(badge_ink, 0.24_f32),
                        ))
                        .corner_radius(7)
                        .inner_margin(egui::Margin {
                            left: 15,
                            right: 13,
                            top: 11,
                            bottom: 11,
                        })
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                eyebrow(ui, "Chosen next step");
                                continuation_badge(ui, badge_label, badge_color);
                            });
                            if !text.is_empty() {
                                ui.add_space(6.0_f32);
                                document::message_markdown(ui, text);
                            }
                            if step["kind"] == "wait" {
                                ui.add_space(5.0_f32);
                                let events = wake_labels(step, |id| self.label(id));
                                ui.label(
                                    RichText::new(if events.is_empty() {
                                        "Wake on any incoming event".to_owned()
                                    } else {
                                        format!("Wake on: {}", events.join(" or "))
                                    })
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted),
                                );
                                if let Some(time) = step["wake_at_unix"].as_i64() {
                                    ui.label(
                                        RichText::new(format!(
                                            "Scheduled wake · {}",
                                            time_label(time)
                                        ))
                                        .monospace()
                                        .size(11.5_f32)
                                        .color(p.muted),
                                    )
                                    .on_hover_text(format!("Unix timestamp {time}"));
                                }
                            }
                        });
                    let srect = step_frame.response.rect.shrink(1.0_f32);
                    let sbar_bottom = (srect.bottom() - 7.0_f32).max(srect.top() + 11.0_f32);
                    ui.painter().rect_filled(
                        egui::Rect::from_min_max(
                            egui::pos2(srect.left() + 2.5_f32, srect.top() + 7.0_f32),
                            egui::pos2(srect.left() + 5.0_f32, sbar_bottom),
                        ),
                        1.25_f32,
                        badge_ink,
                    );
                };
                if ui.available_width() >= 630.0_f32 {
                    ui.columns(2, |cols| {
                        let left = egui::Layout::top_down(egui::Align::Min);
                        cols[0].with_layout(left, remaining);
                        cols[1].with_layout(left, next);
                    });
                } else {
                    remaining(ui);
                    ui.add_space(8.0_f32);
                    next(ui);
                }
                ui.add_space(10.0_f32);
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Character at this decision…").clicked() {
                        action = Some(Action::Character);
                    }
                    if selected["has_image_inputs"] == true
                        && ui.button("Images at this decision…").clicked()
                    {
                        action = Some(Action::Images);
                    }
                    if ui
                        .button("Preview comparison input…")
                        .on_hover_text(
                            "Inspect the frozen encounter. Does not sample a response or resume anyone.",
                        )
                        .clicked()
                    {
                        action = Some(Action::Preview);
                    }
                    ui.menu_button("Inspect ▾", |ui| {
                        let record_ref = format!("experience:{}@1", s(selected, "invocation"));
                        if ui
                            .button("Open decision record (JSON)")
                            .on_hover_text(&record_ref)
                            .clicked()
                        {
                            action = Some(Action::Inspect(record_ref.clone()));
                            ui.close();
                        }
                        if ui.button("Copy decision address").clicked() {
                            ui.ctx().copy_text(record_ref);
                            ui.close();
                        }
                    });
                });
                let evidence = assessment["evidence"].as_array().map(Vec::as_slice).unwrap_or_default();
                if !evidence.is_empty() {
                    egui::CollapsingHeader::new(format!("Evidence cited · {}", evidence.len()))
                        .id_salt(("journal-evidence", s(selected, "invocation")))
                        .show(ui, |ui| {
                            for reference in evidence.iter().filter_map(Value::as_str) {
                                let (pill, label) = self.resolve_evidence(reference);
                                ui.horizontal_wrapped(|ui| {
                                    if let Some((tag, tag_color)) = pill {
                                        theme::badge(ui, tag, tag_color);
                                    }
                                    if ui
                                        .link(&label)
                                        .on_hover_text(reference)
                                        .clicked()
                                    {
                                        action = Some(Action::Inspect(reference.into()));
                                    }
                                });
                            }
                        });
                }
                if choice_indices.len() > 1 {
                    ui.add_space(12.0_f32);
                    let window = 8usize;
                    let win_start = sel_idx
                        .saturating_sub(2)
                        .min(choice_indices.len().saturating_sub(window));
                    let win_end = (win_start + window).min(choice_indices.len());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        eyebrow(ui, "Recent decisions");
                        ui.label(
                            RichText::new(format!(
                                "· {}–{} of {}",
                                win_start + 1,
                                win_end,
                                choice_indices.len()
                            ))
                            .monospace()
                            .size(10.5_f32)
                            .color(p.muted),
                        );
                    });
                    ui.add_space(4.0_f32);
                    let sel_inv = s(selected, "invocation");
                    for &row_idx in &choice_indices[win_start..win_end] {
                        let row = &self.character_decisions[row_idx];
                        let row_stance = self
                            .live_board
                            .journal
                            .stance(ui.ctx(), &self.root, row)
                            .or_else(|| {
                                let participations = self.snapshot.status["participation"]
                                    .as_array()
                                    .map(Vec::as_slice)
                                    .unwrap_or(&[]);
                                fallback_row_stance(
                                    row,
                                    participations,
                                    &self.snapshot.evaluations,
                                    &self.snapshot.characters,
                                )
                            });
                        let row_inv = s(row, "invocation");
                        let is_selected = row_inv == sel_inv;
                        let row_actor = s(row, "actor");
                        let row_name = self.label(row_actor);
                        let row_hue = self.color(row_actor);
                        let row_bg = if is_selected { p.selection } else { p.panel };
                        let row_ink = p.ink_on(row_hue, row_bg);
                        let (step_tag, step_col) = match s(&row["continuation"], "kind") {
                            "ready" => ("CONT", TEAL),
                            "wait" => ("WAIT", theme::BLUE),
                            "stop" => ("STOP", STOP_CORAL),
                            _ => ("TURN", p.muted),
                        };
                        let step_ink = p.ink_on(step_col, row_bg);
                        let row_reason = s(&row["judgment"], "reason").trim();
                        let row_reason_excerpt =
                            (!row_reason.is_empty()).then(|| excerpt(row_reason, 180));
                        let row_utc = s(row, "accepted_utc");
                        let mut tip = format!("{row_name} · {step_tag}");
                        if !row_utc.is_empty() {
                            tip.push_str(&format!(" · {row_utc}"));
                        }
                        if let Some(ref st) = row_stance {
                            let drives: Vec<String> = st
                                .leading_drives
                                .iter()
                                .take(3)
                                .map(|axis| clean_axis_label(axis))
                                .filter(|axis| !axis.is_empty())
                                .collect();
                            if !drives.is_empty() {
                                tip.push_str(&format!("\nStance: ↑ {}", drives.join(" · ↑ ")));
                            }
                            let effect = clean_effect(&st.discretionary_effect);
                            if !effect.is_empty()
                                && effect != row_reason
                                && row_reason_excerpt.as_deref() != Some(effect)
                            {
                                tip.push_str(&format!("\n“{effect}”"));
                            }
                        }
                        if let Some(ref text) = row_reason_excerpt {
                            tip.push_str(&format!("\n{text}"));
                        }
                        ui.push_id(("journal-row", row_inv), |ui| {
                            let mut row_painter = None;
                            let mut hover_slot = None;
                            let row_frame = egui::Frame::new()
                                .fill(row_bg)
                                .stroke(Stroke::new(
                                    if is_selected { 1.0_f32 } else { 0.8_f32 },
                                    if is_selected { p.accent } else { p.border },
                                ))
                                .corner_radius(6)
                                .inner_margin(egui::Margin {
                                    left: 11,
                                    right: 10,
                                    top: 6,
                                    bottom: 6,
                                })
                                .show(ui, |ui| {
                                    let painter = ui.painter().clone();
                                    hover_slot = Some(painter.add(egui::Shape::Noop));
                                    row_painter = Some(painter);
                                    ui.set_width(ui.available_width().max(80.0_f32));
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                                        let (sig_r, _) = ui.allocate_exact_size(
                                            egui::Vec2::splat(18.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        self.paint_persona_sigil(
                                            ui,
                                            sig_r,
                                            row_actor,
                                            Some(self.work.as_str()),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                design::semibold(row_name, 12.5_f32).color(row_ink),
                                            )
                                            .selectable(false),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                design::mono_bold(step_tag, 10.0_f32)
                                                    .color(step_ink),
                                            )
                                            .selectable(false),
                                        );
                                        if let Some(ref st) = row_stance {
                                            for axis in st.leading_drives.iter().take(2) {
                                                let clean = clean_axis_label(axis);
                                                if clean.is_empty() {
                                                    continue;
                                                }
                                                let axis_tip = match axis_meaning(axis) {
                                                    Some(m) => format!("Leading drive · {m}"),
                                                    None => "Recorded leading drive on this turn"
                                                        .to_owned(),
                                                };
                                                mini_stance_pill(
                                                    ui,
                                                    &format!("↑ {clean}"),
                                                    TEAL,
                                                    &axis_tip,
                                                );
                                            }
                                        }
                                        if !row_utc.is_empty() {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(short_journal_utc(row_utc))
                                                        .monospace()
                                                        .size(10.5_f32)
                                                        .color(p.muted),
                                                )
                                                .selectable(false),
                                            );
                                        }
                                    });
                                    if !row_reason.is_empty() {
                                        ui.add_space(2.0_f32);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(excerpt(row_reason, 132))
                                                    .size(12.0_f32)
                                                    .color(if is_selected { p.text } else { p.muted }),
                                            )
                                            .wrap()
                                            .selectable(false),
                                        );
                                    }
                                });
                            let rr = row_frame.response.rect;
                            let resp = row_frame
                                .response
                                .interact(egui::Sense::click())
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(tip);
                            resp.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::SelectableLabel,
                                    ui.is_enabled(),
                                    is_selected,
                                    row_name,
                                )
                            });
                            let hovered = resp.hovered();
                            if !is_selected && hovered {
                                if let (Some(painter), Some(slot)) = (row_painter, hover_slot) {
                                    painter.set(
                                        slot,
                                        egui::Shape::Rect(egui::epaint::RectShape::filled(
                                            rr.shrink(1.0_f32),
                                            egui::CornerRadius::same(5),
                                            p.hover,
                                        )),
                                    );
                                }
                                ui.painter().rect_stroke(
                                    rr,
                                    egui::CornerRadius::same(6),
                                    Stroke::new(1.0_f32, p.border.lerp_to_gamma(row_ink, 0.45_f32)),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            if resp.has_focus() {
                                ui.painter().rect_stroke(
                                    rr,
                                    egui::CornerRadius::same(6),
                                    Stroke::new(1.5_f32, p.accent),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            if rr.height() > 10.0_f32 {
                                ui.painter().rect_filled(
                                    egui::Rect::from_min_max(
                                        egui::pos2(rr.left() + 1.5_f32, rr.top() + 4.0_f32),
                                        egui::pos2(rr.left() + 3.8_f32, rr.bottom() - 4.0_f32),
                                    ),
                                    1.2_f32,
                                    if is_selected || hovered {
                                        row_ink
                                    } else {
                                        row_ink.gamma_multiply(0.45_f32)
                                    },
                                );
                            }
                            if resp.clicked() {
                                action = Some(Action::Select(row_inv.to_owned()));
                            }
                            ui.add_space(4.0_f32);
                        });
                    }
                }
                ui.add_space(14.0_f32);
                match action {
                    Some(Action::Preview) => self.encounter.preview(ui.ctx(), &self.root, selected),
                    Some(Action::Character) => self.character_paths.open(ui.ctx(), &self.root, selected),
                    Some(Action::Profile(person)) => self.show_person(&person),
                    Some(Action::Select(inv)) => {
                        if inv == latest_inv && self.live_board.journal.pinned.is_none() {
                            self.live_board.journal.pinned = None;
                        } else {
                            self.live_board.journal.pinned = Some(inv);
                        }
                    }
                    Some(Action::Images) => {
                        self.profile_images.open_decision(ui.ctx(), &self.root, id, s(selected, "invocation"));
                        let person = id.to_owned();
                        self.show_person(&person);
                        self.profile_view = people::ProfileView::Images;
                    }
                    Some(Action::Inspect(r)) => self.open_resource(ui.ctx(), r),
                    Some(Action::Newer) => self.live_board.journal.pinned = newer_id,
                    Some(Action::Older) => self.live_board.journal.pinned = older_id,
                    Some(Action::Latest) => self.live_board.journal.pinned = None,
                    None => {}
                }
            });
        });
    }
}
