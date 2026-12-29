//! Sender, reader and replies are separate links in a peer's exchange.
use super::*;

pub(super) enum Action {
    Inspect(String),
    Follow(i64),
    Refresh,
}

#[derive(Default)]
pub(super) struct Cache {
    unavailable_scope: usize,
    original_short: Option<String>,
    reply_shorts: Vec<Option<String>>,
    refs_version: Option<(u64, u64)>,
    refs: Vec<Option<(String, Option<crate::desktop::renderers::FormatPresentation>)>>,
}

impl Cache {
    pub(super) fn set_report(&mut self, report: &Value) {
        self.unavailable_scope = report["recipient_experience_scope_now"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            .filter(|v| v.as_str() == Some("unavailable"))
            .count();
        self.original_short = short_if_long(s(report, "text"));
        self.reply_shorts = report["replies"]
            .as_array()
            .map(|replies| {
                replies
                    .iter()
                    .map(|reply| short_if_long(s(reply, "text")))
                    .collect()
            })
            .unwrap_or_default();
        self.refs_version = None;
        self.refs.clear();
    }
}

pub(super) fn sync_refs_cache(
    cache: &mut Cache,
    report: &Value,
    assets: &[Value],
    assets_version: u64,
    status: &Value,
    home_gen: u64,
) {
    let Some(refs) = report["references"].as_array().filter(|r| !r.is_empty()) else {
        cache.refs.clear();
        cache.refs_version = Some((assets_version, home_gen));
        return;
    };
    let version = (assets_version, home_gen);
    if cache.refs_version == Some(version) && cache.refs.len() == refs.len() {
        return;
    }
    cache.refs.clear();
    cache.refs.reserve(refs.len());
    for r in refs {
        cache
            .refs
            .push(r.as_str().map(|name| reference_title(assets, status, name)));
    }
    cache.refs_version = Some(version);
}

fn short_if_long(text: &str) -> Option<String> {
    let long = text.chars().nth(320).is_some() || text.lines().nth(4).is_some();
    long.then(|| document::excerpt(text, 240))
}

fn format_i64(n: i64, buf: &mut [u8; 24]) -> &str {
    let neg = n < 0;
    let mut mag = n.unsigned_abs();
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (mag % 10) as u8;
        mag /= 10;
        if mag == 0 {
            break;
        }
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("")
}

fn record_matches_reference(record: &Value, reference: &str) -> bool {
    let rf = &record["reference"];
    let Some(rest) = reference
        .strip_prefix(s(rf, "kind"))
        .and_then(|tail| tail.strip_prefix(':'))
        .and_then(|tail| tail.strip_prefix(s(rf, "id")))
        .and_then(|tail| tail.strip_prefix('@'))
    else {
        return false;
    };
    if let Some(rev) = rf["revision"].as_i64() {
        let mut buf = [0u8; 24];
        return format_i64(rev, &mut buf) == rest;
    }
    rf["revision"] == rest
}

fn with_rev(base: &str, rev: Option<&str>) -> String {
    match rev {
        Some(rev) => format!("{base} · v{rev}"),
        None => base.to_owned(),
    }
}

pub(in crate::desktop::neural) fn is_peer_message(e: &Value) -> bool {
    e["kind"] == "message"
        && e["invocation"].is_string()
        && e["actor"] != e["target"]
        && e["target"]
            .as_str()
            .is_some_and(|t| !matches!(t, "user" | "*"))
}

fn person(ui: &mut Ui, app: &App, id: &str, name: &str, work: Option<&str>) {
    let p = theme::palette(ui);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(24.0_f32, 24.0_f32), egui::Sense::hover());
    app.paint_persona_sigil(ui, rect, id, work);
    ui.label(design::semibold(name, 14.0_f32).color(p.ink(persona_color(id))))
        .on_hover_text(id);
}

fn reference_title(
    assets: &[Value],
    status: &Value,
    reference: &str,
) -> (String, Option<crate::desktop::renderers::FormatPresentation>) {
    if let Some(num) = reference
        .strip_prefix("experience:event-")
        .and_then(|r| r.strip_suffix("@1"))
    {
        return (format!("Event #{num}"), None);
    }
    let rev = reference.rsplit_once('@').map(|(_, rev)| rev);
    if reference.starts_with("asset:") {
        if let Some(path) = assets
            .iter()
            .find(|a| a["reference"] == reference)
            .and_then(|a| a["body"]["path"].as_str())
            .filter(|p| !p.is_empty())
        {
            let pres = crate::desktop::renderers::probe_path(path, None);
            return (with_rev(path, rev), Some(pres));
        }
    } else if let Some(table) = if reference.starts_with("delivery:") {
        Some("deliveries")
    } else if reference.starts_with("human_request:") {
        Some("human_requests")
    } else if reference.starts_with("outcome:") {
        Some("outcomes")
    } else {
        None
    } {
        let rows = status[table].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if let Some(found) = rows
            .iter()
            .find(|r| record_matches_reference(r, reference))
            .and_then(|r| r["body"]["title"].as_str())
            .filter(|t| !t.trim().is_empty())
        {
            return (with_rev(&excerpt(found, 48), rev), None);
        }
    }
    if let Some((kind, rest)) = reference.split_once(':') {
        let id = rest.rsplit_once('@').map_or(rest, |(id, _)| id);
        let head = format!("{} · {}", title(kind), excerpt(id, 24));
        return (with_rev(&head, rev), None);
    }
    (reference.to_owned(), None)
}

fn link(ui: &mut Ui, title: &str, reference: &Value, action: &mut Option<Action>) {
    if let Some(r) = reference.as_str() {
        if ui.link(title).on_hover_text(r).clicked() {
            *action = Some(Action::Inspect(r.into()));
        }
    }
}

fn words(ui: &mut Ui, text: &str, short: Option<&str>, id: &str) {
    if let Some(short) = short {
        ui.add(egui::Label::new(short).wrap().selectable(true));
        egui::CollapsingHeader::new("Full message")
            .id_salt(id)
            .show(ui, |ui| {
                document::message_markdown(ui, text);
            });
    } else if !text.trim().is_empty() {
        document::message_markdown(ui, text);
    }
}

pub(super) fn show(
    ui: &mut Ui,
    app: &App,
    event: i64,
    report: &Value,
    cache: &Cache,
) -> Option<Action> {
    let p = theme::palette(ui);
    let from = s(report, "sender");
    let to = s(report, "recipient");
    let from_label = app.label(from);
    let to_label = app.label(to);
    let work_raw = s(report, "work");
    let work = (!work_raw.is_empty()).then_some(work_raw);
    let mut action = None;
    card(ui).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            person(ui, app, from, from_label, work);
            ui.weak("→");
            person(ui, app, to, to_label, work);
        });
        ui.small(format!(
            "Message #{event}  ·  {}",
            time_label(report["sent_at"].as_i64().unwrap_or_default())
        ));
        ui.add_space(4.0_f32);
        words(
            ui,
            s(report, "text"),
            cache.original_short.as_deref(),
            "original-peer-message",
        );
        ui.add_space(3.0_f32);
        ui.horizontal_wrapped(|ui| {
            link(
                ui,
                "Sending decision",
                &report["sent"]["decision"],
                &mut action,
            );
            link(ui, "Inbox receipt", &report["sent"]["receipt"], &mut action);
        });
        if let Some(refs) = report["references"].as_array().filter(|r| !r.is_empty()) {
            let scope = &report["recipient_experience_scope_now"];
            let unavailable = cache.unavailable_scope;
            if unavailable > 0 {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!("Unavailable in {to_label}’s history · {unavailable}"),
                );
            }
            egui::CollapsingHeader::new(format!("Shared references · {}", refs.len())).show(
                ui,
                |ui| {
                    ui.small("These are addresses, not a receipt for reading their contents.");
                    for (idx, r) in refs.iter().enumerate() {
                        if let Some(name) = r.as_str() {
                            let cached = cache.refs.get(idx).and_then(|entry| entry.as_ref());
                            let fallback;
                            let (readable, pres) = match cached {
                                Some((readable, pres)) => (readable.as_str(), *pres),
                                None => {
                                    fallback = reference_title(
                                        &app.snapshot.assets,
                                        &app.snapshot.status,
                                        name,
                                    );
                                    (fallback.0.as_str(), fallback.1)
                                }
                            };
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                                if let Some(pres) = pres {
                                    design::pill_tag(ui, pres.tag, pres.color, true, false)
                                        .on_hover_text(format!(
                                            "{} · {}",
                                            pres.display_name, pres.discipline
                                        ));
                                }
                                link(ui, readable, r, &mut action);
                                match scope[name].as_str() {
                                    Some("in_history") => {
                                        ui.weak(format!("In {to_label}’s history now"));
                                    }
                                    Some("unavailable") => {
                                        ui.weak(format!("Unavailable to {to_label} now"));
                                    }
                                    _ => (),
                                }
                            });
                        }
                    }
                    if scope.is_object() {
                        ui.small("Opening a link inspects the operator’s copy. It does not give the recipient access or change their original input.");
                    }
                },
            );
        } else {
            ui.small("Text only · no shared references");
        }
    });
    if let Some(arrivals) = report["sending_window"]["from_recipient_before_send"]
        .as_array()
        .filter(|a| !a.is_empty())
    {
        ui.add_space(8.0_f32);
        card(ui).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(design::semibold("Messages crossed", 14.5_f32).color(p.text));
            ui.add(
                egui::Label::new(format!(
                    "{to_label} wrote to {from_label} after {from_label}’s input was frozen, but before this message was posted. This send could not be a response to the following:"
                ))
                .wrap(),
            );
            ui.horizontal_wrapped(|ui| {
                for message in arrivals {
                    if let Some(n) = message["event"].as_i64() {
                        if ui
                            .link(format!("{to_label} · #{n}"))
                            .on_hover_text("Open this peer exchange")
                            .clicked()
                        {
                            action = Some(Action::Follow(n));
                        }
                    }
                }
            });
        });
    }
    ui.add_space(8.0_f32);
    card(ui).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(design::semibold(format!("On {to_label}’s desk"), 14.5_f32).color(p.text));
        let read = &report["received"];
        if read.is_object() {
            ui.horizontal_wrapped(|ui| {
                theme::badge(ui, "Message received", TEAL);
                link(ui, "Receiving decision", &read["decision"], &mut action);
            });
            ui.label(match s(read, "via") {
                "incoming_event" => "The full message arrived in this decision’s input.",
                "selection" | "experience_read" => {
                    "The full exchange was supplied as a chosen record."
                }
                _ => "The full exchange returned as an earlier observation.",
            });
            match (
                read["cited_in_work"] == true,
                read["considered_for_character"] == true,
            ) {
                (true, true) => {
                    ui.small("In that decision: cited in work evidence; considered for character maintenance.");
                }
                (true, false) => {
                    ui.small("In that decision: cited in work evidence.");
                }
                (false, true) => {
                    ui.small("In that decision: considered for character maintenance.");
                }
                (false, false) => {}
            }
        } else {
            theme::badge(ui, "In the inbox", p.muted);
            ui.label("No full message verified in an accepted recipient decision in this activity.");
        }
        if let Some(gaps) = report["unverified_inputs"]
            .as_array()
            .filter(|v| !v.is_empty())
        {
            egui::CollapsingHeader::new(format!("Inputs with incomplete evidence · {}", gaps.len()))
                .show(ui, |ui| {
                    for gap in gaps {
                        link(
                            ui,
                            "Inspect candidate decision",
                            &gap["decision"],
                            &mut action,
                        );
                        ui.small(s(gap, "reason"));
                    }
                });
        }
    });
    ui.add_space(8.0_f32);
    card(ui).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        let replies = report["replies"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        ui.label(
            design::semibold(format!("Direct replies here · {}", replies.len()), 14.5_f32)
                .color(p.text),
        );
        if replies.is_empty() {
            ui.weak("No verified peer message explicitly replies to this one.");
        } else {
            ui.small("Only peer messages addressed back to this exact exchange.");
        }
        for (idx, reply) in replies.iter().enumerate() {
            let Some(n) = reply["event"].as_i64() else {
                continue;
            };
            let reply_short = cache
                .reply_shorts
                .get(idx)
                .and_then(|s| s.as_deref());
            ui.push_id(n, |ui| {
                ui.add_space(5.0_f32);
                egui::Frame::new()
                    .fill(p.field)
                    .stroke(Stroke::new(0.75_f32, p.hairline))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(
                            design::semibold(format!("{to_label} · #{n}"), 13.5_f32).color(p.text),
                        );
                        words(ui, s(reply, "text"), reply_short, "peer-reply");
                        ui.small(match s(reply, "parent_via") {
                            "incoming_event" => {
                                "The original message arrived with this replying decision."
                            }
                            "selection" | "experience_read" => {
                                "The replying decision received the original exchange as a chosen record."
                            }
                            "reply_address" => {
                                "Linked by reply address; a full read in this replying decision was not verified."
                            }
                            _ => {
                                "The replying decision received the original exchange as an earlier observation."
                            }
                        });
                        ui.horizontal_wrapped(|ui| {
                            if ui.link("Follow reply →").clicked() {
                                action = Some(Action::Follow(n));
                            }
                            link(
                                ui,
                                "Replying decision",
                                &reply["sent"]["decision"],
                                &mut action,
                            );
                        });
                    });
            });
        }
        for gap in report["unverified_replies"]
            .as_array()
            .into_iter()
            .flatten()
        {
            ui.weak(format!(
                "Unverified reply #{} · {}",
                gap["event"],
                s(gap, "reason")
            ));
        }
    });
    ui.add_space(6.0_f32);
    ui.horizontal_wrapped(|ui| {
        ui.small(format!(
            "Checked through event #{}",
            report["through_event"]
        ));
        if theme::ghost_btn(ui, "Refresh").clicked() {
            action = Some(Action::Refresh);
        }
    });
    action
}
