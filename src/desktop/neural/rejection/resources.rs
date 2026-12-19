//! Show what the author declared, never today's classification of a historical tool.
use super::*;

fn resolve_slot<'a>(row: &'a Value, slot_key: &str) -> Option<(&'a Value, &'a str)> {
    let unified = &row["maintenance"];
    match unified["kind"].as_str()? {
        "no_change" => Some((unified, "no_change")),
        "detailed" => {
            let slot = &unified[slot_key];
            slot["kind"].as_str().map(|k| (slot, k))
        }
        _ => None,
    }
}

pub(super) fn show(ui: &mut Ui, row: &Value, invocation: &str) {
    let char_slot = resolve_slot(row, "character");
    let arch_slot = resolve_slot(row, "archive");

    if char_slot.is_none() && arch_slot.is_none() {
        muted_note(ui, "Character & archive maintenance declarations unavailable");
        return;
    }

    if let Some((decl, kind)) = char_slot {
        egui::CollapsingHeader::new(format!("Character maintenance (Slot 2) · {}", title(kind)))
            .id_salt(("declared-character-maint", invocation))
            .show(ui, |ui| {
                if let Some(reason) = decl["reason"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                {
                    document::message_markdown(ui, reason);
                } else {
                    muted_note(ui, "No readable character maintenance reason in this response.");
                }
                if let Some(question) = decl["question"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                {
                    ui.small("Deferred question");
                    document::message_markdown(ui, question);
                }
                if let Some(cond) = decl["revisit"]["condition"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                {
                    ui.small("Revisit when");
                    document::message_markdown(ui, cond);
                }
                if let Some(base) = decl["base"].as_str().filter(|t| !t.trim().is_empty()) {
                    ui.horizontal_wrapped(|ui| {
                        ui.small("Base question");
                        ui.code(base);
                    });
                }
                if let Some(cited) = decl["considered_experience"]
                    .as_array()
                    .filter(|arr| !arr.is_empty())
                {
                    ui.horizontal_wrapped(|ui| {
                        ui.small("Considered experience:");
                        for item in cited {
                            if let Some(r) = item.as_str() {
                                ui.code(r);
                            }
                        }
                    });
                }
            });
    } else {
        muted_note(ui, "Character maintenance (Slot 2) declaration unavailable");
    }

    if let Some((declaration, kind)) = arch_slot {
        egui::CollapsingHeader::new(format!("Archive maintenance (Slot 3) · {}", title(kind)))
            .id_salt(("declared-resources", invocation))
            .show(ui, |ui| {
                if let Some(reason) = declaration["reason"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                {
                    document::message_markdown(ui, reason);
                } else {
                    muted_note(ui, "No readable archive maintenance reason in this response.");
                }
                let Some(ids) = declaration["operations"].as_array() else {
                    if declaration.get("operations").is_some() {
                        muted_note(ui, "Local operation ID list unavailable");
                    }
                    return;
                };
                if ids.is_empty() {
                    muted_note(ui, "No local operation IDs listed");
                }
                for id in ids {
                    let Some(id) = id.as_str() else {
                        muted_note(ui, "Not a text operation ID");
                        continue;
                    };
                    let mut named = row["operations"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|op| op["id"].as_str() == Some(id));
                    let description = match (named.next(), named.next()) {
                        (Some(op), None) => op["tool"].as_str().unwrap_or("Tool name unavailable"),
                        (None, _) if !row["operations"].is_array() => "Operation list unavailable",
                        (None, _) => "No operation with this ID",
                        _ => "More than one operation with this ID",
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.code(id);
                        ui.label("→");
                        ui.label(description);
                    });
                }
            });
    } else {
        muted_note(ui, "Archive maintenance (Slot 3) declaration unavailable");
    }
}
