//! Workspace storage allocation breakdown and database/staging file inventory view.

use super::super::{card, counted, design, number, s, section, theme, PURPLE, TEAL};
use super::{
    stats::{human_bytes, value},
    view::{fact, pill},
};
use eframe::egui::{self, Color32, RichText, Stroke, Ui};
use serde_json::Value;
use std::path::Path;

pub(super) fn storage_view(ui: &mut Ui, report: &Value, verifying: bool) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let all = &report["distinct_object_payload"];
    let known_bytes = report["known_workspace_file_bytes"].as_u64();
    let payload_bytes = all["payload_bytes"].as_u64();
    let distinct_objects = all["distinct_objects"].as_u64();
    let outputs = &report["private_provider_output"];
    let private_receipts = outputs["receipts"].as_u64().unwrap_or(0);
    let private_bytes = outputs["payload_bytes"].as_u64().unwrap_or(0);

    let known_display = known_bytes.map(human_bytes).unwrap_or_else(|| "unknown".into());
    let known_sub = known_bytes.map(|b| format!("{} bytes on disk", number(b)));
    let payload_display = payload_bytes.map(human_bytes).unwrap_or_else(|| {
        if verifying {
            "Measuring…".into()
        } else {
            "unknown".into()
        }
    });
    let payload_sub = match (payload_bytes, distinct_objects) {
        (Some(b), Some(o)) => Some(format!(
            "{} B · {}",
            number(b),
            counted(o, "distinct object", "distinct objects")
        )),
        (Some(b), None) => Some(format!("{} bytes", number(b))),
        _ if verifying => Some("Scanning retained objects…".to_owned()),
        _ => None,
    };

    let (third_label, third_val, third_color, third_sub) = if private_receipts > 0 {
        (
            "Private outputs",
            human_bytes(private_bytes),
            theme::ACCENT,
            Some(format!(
                "{} B · {}",
                number(private_bytes),
                counted(private_receipts, "receipt", "receipts")
            )),
        )
    } else if let (Some(k), Some(r)) = (known_bytes, payload_bytes) {
        let overhead = k.saturating_sub(r);
        let pct = if k > 0 {
            100.0_f64 * (r as f64) / (k as f64)
        } else {
            0.0_f64
        };
        (
            "SQLite indexes & WAL",
            human_bytes(overhead),
            p.amber,
            Some(format!("{pct:.0}% object payload density")),
        )
    } else if verifying {
        (
            "Distinct objects",
            "Measuring…".to_owned(),
            theme::BLUE,
            Some("Scanning object store…".to_owned()),
        )
    } else {
        (
            "Distinct objects",
            value(&all["distinct_objects"]),
            theme::BLUE,
            Some("Content-addressed store".to_owned()),
        )
    };

    let stat_cols = if ui.available_width() >= 640.0_f32 { 3 } else { 1 };
    if stat_cols == 3 {
        ui.columns(3, |cols| {
            fact(&mut cols[0], "Workspace files", known_display.clone(), TEAL, known_sub.as_deref());
            fact(&mut cols[1], "Retained objects", payload_display.clone(), PURPLE, payload_sub.as_deref());
            fact(&mut cols[2], third_label, third_val.clone(), third_color, third_sub.as_deref());
        });
    } else {
        fact(ui, "Workspace files", known_display, TEAL, known_sub.as_deref());
        ui.add_space(6.0_f32);
        fact(ui, "Retained objects", payload_display, PURPLE, payload_sub.as_deref());
        ui.add_space(6.0_f32);
        fact(ui, third_label, third_val, third_color, third_sub.as_deref());
    }

    let unknown = report["workspace_files_with_unknown_size"]
        .as_u64()
        .unwrap_or(0);
    if unknown > 0 {
        ui.add_space(4.0_f32);
        ui.weak(format!(
            "{} unavailable.",
            counted(
                unknown,
                "workspace file size is",
                "workspace file sizes are",
            ),
        ));
    }

    ui.add_space(10.0_f32);

    // Visual Storage Allocation Instrument — exclude `head_asset_content` from stacked total
    // because it is a strict subset of `all_retained_asset_content` (no 2× double-counting!).
    let head_asset = &report["overlapping_payload_roles"]["head_asset_content"];
    let head_asset_bytes = head_asset["payload_bytes"].as_u64();
    let head_asset_objs = head_asset["distinct_objects"].as_u64();

    let roles_meta: [(&str, &str, Color32); 6] = [
        ("all_retained_asset_content", "All retained asset contents", TEAL),
        ("asset_revision_metadata", "Asset names, versions & qualifications", PURPLE),
        ("request_snapshots", "Recorded decision inputs", theme::ACCENT),
        ("provider_responses", "Provider responses", p.amber),
        ("provider_receipts", "Provider receipts", theme::GREEN),
        ("event_records", "Event records", theme::BLUE),
    ];
    type StorageRoleEntry<'a> = (&'a str, &'a str, Color32, Option<u64>, Option<u64>);
    let mut role_entries: Vec<StorageRoleEntry<'_>> = roles_meta
        .iter()
        .map(|&(key, label, tone)| {
            let role = &report["overlapping_payload_roles"][key];
            (
                key,
                label,
                tone,
                role["payload_bytes"].as_u64(),
                role["distinct_objects"].as_u64(),
            )
        })
        .collect();
    let categorized_bytes: u64 = role_entries.iter().filter_map(|e| e.3).sum();
    let categorized_objs: u64 = role_entries.iter().filter_map(|e| e.4).sum();
    if let Some(other_bytes) = payload_bytes
        .and_then(|total| total.checked_sub(categorized_bytes))
        .filter(|&b| b > 0)
    {
        let other_objs = distinct_objects
            .map(|total| total.saturating_sub(categorized_objs))
            .filter(|&o| o > 0);
        role_entries.push((
            "other_workspace_records",
            "Other workspace records (lower bound)",
            p.muted,
            Some(other_bytes),
            other_objs,
        ));
    }
    let role_byte_vals: Vec<u64> = role_entries
        .iter()
        .map(|e| e.3.unwrap_or(0))
        .collect();
    let role_pct_of_distinct: Vec<Option<f64>> = role_byte_vals
        .iter()
        .map(|&b| {
            payload_bytes
                .filter(|&total| total > 0)
                .map(|total| (b as f64 * 100.0_f64) / (total as f64))
        })
        .collect();
    let role_sum: u64 = role_byte_vals.iter().sum();
    let role_max: u64 = role_byte_vals.iter().copied().max().unwrap_or(0);

    let alloc_resp = card(ui)
        .corner_radius(8)
        .stroke(Stroke::new(1.0_f32, p.border))
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
            section(
                ui,
                "Overlapping payload roles",
                if verifying && payload_bytes.is_none() {
                    "Verifying details…"
                } else {
                    "Shared content-addressed digests may appear in multiple roles (percentages are vs distinct retained bytes and may overlap)"
                },
            );

            // Segmented relative comparison strip across non-zero roles (excluding `head_asset_content` subset)
            let strip_h = 11.0_f32;
            let strip_r = 4_u8;
            let (strip_rect, strip_resp) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), strip_h),
                egui::Sense::hover(),
            );
            ui.painter().rect_filled(strip_rect, strip_r, p.field);
            let nonzero: Vec<(u64, Option<f64>, Color32, &str)> = role_entries
                .iter()
                .zip(role_pct_of_distinct.iter().copied())
                .filter_map(|(&(_, label, tone, bytes, _), pct_opt)| {
                    bytes.filter(|&b| b > 0).map(|b| (b, pct_opt, tone, label))
                })
                .collect();
            if !nonzero.is_empty() && role_sum > 0 && strip_rect.width() > 0.0_f32 {
                let gap = 2.0_f32;
                let total_gap = gap * nonzero.len().saturating_sub(1) as f32;
                let usable = (strip_rect.width() - total_gap).max(0.0_f32);
                let min_seg = 4.0_f32.min(usable / nonzero.len() as f32);
                let raw: Vec<f32> = nonzero
                    .iter()
                    .map(|&(bytes, _, _, _)| {
                        (usable * (bytes as f64 / role_sum as f64) as f32).max(min_seg)
                    })
                    .collect();
                let raw_sum: f32 = raw.iter().sum();
                let scale = if raw_sum > 0.0_f32 {
                    usable / raw_sum
                } else {
                    0.0_f32
                };
                let mut x = strip_rect.left();
                let last_idx = nonzero.len() - 1;
                for (idx, (&(_, _, tone, _), &w)) in nonzero.iter().zip(&raw).enumerate() {
                    let right = if idx == last_idx {
                        strip_rect.right()
                    } else {
                        (x + (w * scale).max(1.0_f32)).min(strip_rect.right())
                    };
                    if right > x {
                        let lr = if idx == 0 { strip_r } else { 1_u8 };
                        let rr = if idx == last_idx { strip_r } else { 1_u8 };
                        ui.painter().rect_filled(
                            egui::Rect::from_min_max(
                                egui::pos2(x, strip_rect.top()),
                                egui::pos2(right, strip_rect.bottom()),
                            ),
                            egui::CornerRadius {
                                nw: lr,
                                sw: lr,
                                ne: rr,
                                se: rr,
                            },
                            p.ink(tone).gamma_multiply(0.86_f32),
                        );
                    }
                    x = (right + gap).min(strip_rect.right());
                }
            }
            ui.painter().rect_stroke(
                strip_rect,
                strip_r,
                Stroke::new(0.6_f32, p.border.gamma_multiply(0.7_f32)),
                egui::StrokeKind::Inside,
            );
            if !nonzero.is_empty() {
                strip_resp.on_hover_ui(|ui| {
                    for &(b, pct_opt, _, label) in &nonzero {
                        let pct_str = pct_opt
                            .map(|pct| format!(" ({pct:.1}% of distinct retained)"))
                            .unwrap_or_default();
                        ui.label(
                            RichText::new(format!("{label}: {}{pct_str}", human_bytes(b)))
                                .monospace()
                                .size(11.0_f32),
                        );
                    }
                    ui.add_space(2.0_f32);
                    ui.label(
                        RichText::new(format!(
                            "Sum of overlapping role totals: {}",
                            human_bytes(role_sum)
                        ))
                        .monospace()
                        .size(11.0_f32)
                        .color(p.text),
                    );
                    if let Some(pb) = payload_bytes {
                        ui.label(
                            RichText::new(format!(
                                "Distinct retained object payload: {} (deduplicated)",
                                human_bytes(pb)
                            ))
                            .monospace()
                            .size(11.0_f32)
                            .color(p.muted),
                        );
                    }
                    if let Some(hb) = head_asset_bytes {
                        ui.label(
                            RichText::new(format!(
                                "Current head assets (subset of retained): {}",
                                human_bytes(hb)
                            ))
                            .size(11.0_f32)
                            .color(p.muted),
                        );
                    }
                });
            }

            ui.add_space(12.0_f32);
            let draw_role = |ui: &mut Ui,
                             key: &str,
                             label: &str,
                             tone: Color32,
                             bytes: Option<u64>,
                             objs: Option<u64>,
                             pct_opt: Option<f64>| {
                let ink = p.ink(tone);
                let active_bytes = bytes.unwrap_or(0);
                let has_bytes = active_bytes > 0;
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let human = match (bytes, pct_opt) {
                            (Some(b), Some(pct)) => {
                                format!("{} · {pct:.1}% of distinct", human_bytes(b))
                            }
                            (Some(b), None) => human_bytes(b),
                            (None, _) => "unknown".into(),
                        };
                        ui.label(
                            design::mono_bold(human, 11.5_f32)
                                .color(if has_bytes { ink } else { p.muted }),
                        )
                        .on_hover_ui(|ui| {
                            ui.label(
                                bytes
                                    .map(|b| match pct_opt {
                                        Some(pct) => format!(
                                            "{} B ({pct:.1}% of distinct retained payload; roles may overlap)",
                                            number(b),
                                        ),
                                        None => format!("{} B", number(b)),
                                    })
                                    .unwrap_or_else(|| "unknown".into()),
                            );
                        });
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let (dot_r, _) = ui.allocate_exact_size(
                                egui::vec2(10.0_f32, 16.0_f32),
                                egui::Sense::hover(),
                            );
                            ui.painter().circle_filled(
                                dot_r.center(),
                                3.5_f32,
                                if has_bytes {
                                    ink
                                } else {
                                    p.muted.gamma_multiply(0.45_f32)
                                },
                            );
                            ui.add(
                                egui::Label::new(
                                    design::semibold(label, 12.5_f32)
                                        .color(if has_bytes { p.text } else { p.muted }),
                                )
                                .truncate(),
                            )
                            .on_hover_text(label);
                        });
                    });
                });
                ui.add_space(2.0_f32);
                let (bar, bar_resp) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 5.5_f32),
                    egui::Sense::hover(),
                );
                ui.painter().rect_filled(bar, 2.5_f32, p.field);
                if has_bytes && role_max > 0 {
                    let frac = (active_bytes as f64 / role_max as f64) as f32;
                    let fill = egui::Rect::from_min_size(
                        bar.min,
                        egui::vec2((bar.width() * frac).max(3.0_f32).min(bar.width()), bar.height()),
                    );
                    ui.painter()
                        .rect_filled(fill, 2.5_f32, ink.gamma_multiply(0.84_f32));
                }
                ui.painter().rect_stroke(
                    bar,
                    2.5_f32,
                    Stroke::new(0.5_f32, p.border.gamma_multiply(0.6_f32)),
                    egui::StrokeKind::Inside,
                );
                let meta_str = match (bytes, objs) {
                    (Some(b), Some(o)) => format!(
                        "{} bytes · {}",
                        number(b),
                        counted(o, "object", "objects")
                    ),
                    (Some(b), None) if key == "other_workspace_records" => {
                        format!("{} bytes · manifests, personas & metadata", number(b))
                    }
                    (Some(b), None) => format!("{} bytes", number(b)),
                    _ if verifying => "Measuring…".to_owned(),
                    _ => "unknown".to_owned(),
                };
                bar_resp.on_hover_ui(|ui| {
                    ui.label(format!("{label}\n{meta_str}"));
                    if key == "other_workspace_records" {
                        ui.label(
                            RichText::new(
                                "Retained objects outside the 6 primary categories (personas, work manifests, outcomes, deliveries, and workspace metadata).",
                            )
                            .size(11.0_f32)
                            .color(p.muted),
                        );
                    } else if key == "all_retained_asset_content" {
                        if let Some(hb) = head_asset_bytes {
                            let pct = if active_bytes > 0 {
                                format!(
                                    " ({:.0}% of retained)",
                                    (hb as f64 / active_bytes as f64) * 100.0
                                )
                            } else {
                                String::new()
                            };
                            ui.label(
                                RichText::new(format!(
                                    "Current head subset: {} ({} B){pct}",
                                    human_bytes(hb),
                                    number(hb)
                                ))
                                .size(11.0_f32)
                                .color(p.muted),
                            );
                        }
                    }
                });
                ui.label(RichText::new(meta_str).size(11.0_f32).color(p.muted));
                if key == "all_retained_asset_content" {
                    if let Some(hb) = head_asset_bytes {
                        let pct_part = if active_bytes > 0 {
                            format!(" · {:.0}% of retained", (hb as f64 / active_bytes as f64) * 100.0)
                        } else {
                            String::new()
                        };
                        let obj_part = head_asset_objs
                            .map(|o| format!(" · {}", counted(o, "object", "objects")))
                            .unwrap_or_default();
                        ui.label(
                            RichText::new(format!(
                                "↳ incl. current head: {}{obj_part}{pct_part}",
                                human_bytes(hb),
                            ))
                            .monospace()
                            .size(10.5_f32)
                            .color(p.muted),
                        );
                    }
                }
            };

            let indexed_roles: Vec<_> = role_entries
                .iter()
                .zip(role_pct_of_distinct.iter().copied())
                .collect();
            let two_cols = ui.available_width() >= 680.0_f32;
            if two_cols {
                let split = indexed_roles.len().div_ceil(2);
                let (left, right) = indexed_roles.split_at(split);
                let avail_w = ui.available_width();
                let col_gap = 24.0_f32;
                let col_w = ((avail_w - col_gap) * 0.5_f32).max(160.0_f32);
                let prev_x = ui.spacing().item_spacing.x;
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0_f32;
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.x = prev_x;
                        ui.set_width(col_w);
                        ui.set_max_width(col_w);
                        for (idx, &(&(key, label, tone, bytes, objs), pct_t)) in
                            left.iter().enumerate()
                        {
                            if idx > 0 {
                                ui.add_space(8.0_f32);
                            }
                            draw_role(ui, key, label, tone, bytes, objs, pct_t);
                        }
                    });
                    ui.add_space(col_gap);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.x = prev_x;
                        ui.set_width(col_w);
                        ui.set_max_width(col_w);
                        for (idx, &(&(key, label, tone, bytes, objs), pct_t)) in
                            right.iter().enumerate()
                        {
                            if idx > 0 {
                                ui.add_space(8.0_f32);
                            }
                            draw_role(ui, key, label, tone, bytes, objs, pct_t);
                        }
                    });
                });
            } else {
                for (idx, &(&(key, label, tone, bytes, objs), pct_t)) in
                    indexed_roles.iter().enumerate()
                {
                    if idx > 0 {
                        ui.add_space(8.0_f32);
                    }
                    draw_role(ui, key, label, tone, bytes, objs, pct_t);
                }
            }
        });
    design::specimen_card_chrome(
        ui.painter(),
        alloc_resp.response.rect,
        8.0_f32,
        None,
        p,
        dark,
    );

    // Database & observed staging files card (visible immediately, proportional bars)
    let db_files = report["database_files_and_observed_staging"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !db_files.is_empty() {
        ui.add_space(10.0_f32);
        let max_db_bytes = db_files
            .iter()
            .filter_map(|f| f["bytes"].as_u64())
            .max()
            .unwrap_or(0);
        let total_db_bytes: u64 = db_files.iter().filter_map(|f| f["bytes"].as_u64()).sum();
        let db_resp = card(ui)
            .corner_radius(8)
            .stroke(Stroke::new(1.0_f32, p.border))
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
                section(
                    ui,
                    "Database & staging files",
                    &counted(db_files.len() as u64, "observed file", "observed files"),
                );
                egui::ScrollArea::vertical()
                    .id_salt("usage-storage-files-scroll")
                    .max_height(260.0_f32)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        for (idx, file) in db_files.iter().enumerate() {
                            if idx > 0 {
                                ui.add_space(6.0_f32);
                            }
                            let full_path = s(file, "path");
                            let name = Path::new(full_path)
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or(full_path);
                            let state = s(file, "state");
                            let bytes = file["bytes"].as_u64();
                            let tone = if name.ends_with(".sqlite") || name.ends_with(".db") {
                                TEAL
                            } else if name.contains("wal") || name.contains("shm") {
                                p.amber
                            } else {
                                PURPLE
                            };
                            let ink = p.ink(tone);
                            ui.horizontal(|ui| {
                                ui.label(design::mono_bold(name, 12.0_f32).color(p.text))
                                    .on_hover_text(full_path);
                                if !state.is_empty() {
                                    pill(ui, state, p.muted, 40.0_f32);
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if let Some(b) = bytes {
                                            ui.label(
                                                RichText::new(format!(
                                                    "{}  ({} B)",
                                                    human_bytes(b),
                                                    number(b)
                                                ))
                                                .monospace()
                                                .size(11.0_f32)
                                                .color(ink),
                                            );
                                        } else {
                                            ui.label(
                                                RichText::new("unknown")
                                                    .monospace()
                                                    .size(11.0_f32)
                                                    .color(p.muted),
                                            );
                                        }
                                    },
                                );
                            });
                            if let Some(b) = bytes.filter(|&b| b > 0 && max_db_bytes > 0) {
                                ui.add_space(2.0_f32);
                                let (bar, bar_resp) = ui.allocate_exact_size(
                                    egui::vec2(ui.available_width(), 4.5_f32),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(bar, 2.0_f32, p.field);
                                let frac = (b as f64 / max_db_bytes as f64) as f32;
                                let fill = egui::Rect::from_min_size(
                                    bar.min,
                                    egui::vec2(
                                        (bar.width() * frac).max(3.0_f32).min(bar.width()),
                                        bar.height(),
                                    ),
                                );
                                ui.painter()
                                    .rect_filled(fill, 2.0_f32, ink.gamma_multiply(0.80_f32));
                                bar_resp.on_hover_ui(|ui| {
                                    let share_pct = if total_db_bytes > 0 {
                                        100.0_f64 * (b as f64) / (total_db_bytes as f64)
                                    } else {
                                        0.0_f64
                                    };
                                    let state_part = if !state.is_empty() {
                                        format!(" · {state}")
                                    } else {
                                        String::new()
                                    };
                                    ui.label(design::mono_bold(name, 11.5_f32).color(p.text));
                                    ui.label(
                                        RichText::new(format!(
                                            "{} ({} B · {share_pct:.1}% of observed DB files){state_part}",
                                            human_bytes(b),
                                            number(b),
                                        ))
                                        .monospace()
                                        .size(11.0_f32)
                                        .color(ink),
                                    );
                                    if full_path != name {
                                        ui.label(
                                            RichText::new(full_path)
                                                .size(10.5_f32)
                                                .color(p.muted),
                                        );
                                    }
                                });
                            }
                        }
                    });
            });
        design::specimen_card_chrome(
            ui.painter(),
            db_resp.response.rect,
            8.0_f32,
            None,
            p,
            dark,
        );
    }

    ui.add_space(8.0_f32);
    ui.small("External working files, unlisted backups, provider-side storage and earlier peak temporary space are unmeasured.");
}
