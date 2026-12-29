//! Inspect exact files from another activity while browsing work or a persona.
use super::*;
use ai_personas::neural::activity_sources::{inspect, Query};
use std::path::Path;

const PAGE: usize = 10;

#[derive(Default)]
pub(super) struct Window {
    work: String,
    persona: Option<String>,
    source: Option<String>,
    offset: usize,
    changed: (i64, usize, i64),
    workspace_changed: (i64, u64),
    reader: Option<mpsc::Receiver<Result<Value, String>>>,
    report: Option<Result<Value, String>>,
}

impl App {
    pub(super) fn open_sources(&mut self, ctx: &egui::Context, work: &str, persona: Option<&str>) {
        let mut window = Window {
            work: work.to_owned(),
            persona: persona.map(str::to_owned),
            changed: self.source_stamp(work),
            workspace_changed: (self.cursor, self.decisions_generation),
            ..Default::default()
        };
        window.read(ctx, &self.root);
        self.activity_sources = window;
    }

    fn source_stamp(&self, work: &str) -> (i64, usize, i64) {
        let last = self
            .events
            .iter()
            .rev()
            .find(|e| e["work"] == work)
            .and_then(|e| e["event"].as_i64())
            .unwrap_or(0);
        let (choices, latest_order) = self
            .character_decisions
            .iter()
            .filter(|d| d["work"] == work)
            .fold((0usize, 0i64), |(count, max_order), d| {
                (count + 1, max_order.max(d["order"].as_i64().unwrap_or(0)))
            });
        (last, choices, latest_order)
    }

    pub(super) fn sources_window(&mut self, ctx: &egui::Context) {
        if self.activity_sources.work.is_empty() {
            return;
        }
        let mut window = std::mem::take(&mut self.activity_sources);
        let preview = self.preview_generation;
        let mut visible = true;
        let allow_dismiss = self.dialog.is_none() && !self.workspace_find.open;
        let work_title = self.work_name(&window.work);
        let subtitle = if work_title.is_empty() {
            "Earlier file history".to_owned()
        } else {
            document::excerpt(&work_title, 115)
        };
        design::modal_sheet(
            ctx,
            &mut visible,
            design::ModalSheetSpec::new("activity-sources", "Earlier work")
                .subtitle(&subtitle)
                .default_size(egui::vec2(740.0_f32, 510.0_f32))
                .min_size(egui::vec2(260.0_f32, 200.0_f32))
                .close_on_scrim(allow_dismiss)
                .close_on_escape(allow_dismiss)
                .show_esc_hint(true),
            |ui| {
                window.draw(ui, self);
            },
        );
        if visible && self.preview_generation == preview {
            self.activity_sources = window;
        }
    }
}

impl Window {
    fn read(&mut self, ctx: &egui::Context, root: &Path) {
        let (tx, rx) = mpsc::channel();
        self.reader = Some(rx);
        self.report = None;
        let (root, work, actor, ctx) = (
            root.to_owned(),
            self.work.clone(),
            self.persona.clone(),
            ctx.clone(),
        );
        let query = Query {
            source_work: self.source.clone(),
            offset: self.offset,
            page_size: PAGE,
        };
        std::thread::spawn(move || {
            let result =
                data::open(&root).and_then(|db| inspect(&db, &work, actor.as_deref(), &query));
            let _ = tx.send(result.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }

    fn draw(&mut self, ui: &mut Ui, app: &mut App) {
        if let Some(reader) = &self.reader {
            match reader.try_recv() {
                Ok(result) => {
                    self.report = Some(result);
                    self.reader = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.report = Some(Err("The file history reader stopped.".to_owned()));
                    self.reader = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let p = theme::palette(ui);
        let mut reload = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(design::medium("Show activity by", theme::SMALL_TEXT).color(p.muted));
            let before = self.persona.clone();
            egui::ComboBox::from_id_salt("earlier-work-persona")
                .selected_text(
                    self.persona
                        .as_deref()
                        .map_or("All personas", |id| app.label(id)),
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.persona, None, "All personas");
                    for member in app
                        .records("participation")
                        .iter()
                        .filter(|r| r["body"]["work"] == self.work)
                    {
                        let id = s(&member["body"], "persona");
                        ui.selectable_value(&mut self.persona, Some(id.to_owned()), app.label(id));
                    }
                });
            if self.persona != before {
                self.offset = 0;
                reload = true;
            }
            if let Some(source) = &self.source {
                let name = app.work_name(source);
                if ui
                    .button(format!("{}  ×", document::excerpt(&name, 45)))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Show all origin activities")
                    .clicked()
                {
                    self.source = None;
                    self.offset = 0;
                    reload = true;
                }
            }
        });
        ui.add_space(8.0_f32);
        let mut origin = None;
        let mut narrow = None;
        if let Some(Ok(report)) = &self.report {
            let coverage = &report["coverage"];
            let count = |key: &str| coverage[key].as_u64().unwrap_or(0);
            let tiles = [
                ("Source activity", "Source activities", count("source_activities")),
                ("File revision", "File revisions", count("distinct_files")),
                ("Verified decision", "Verified decisions", count("verified_decisions")),
            ];
            ui.columns(tiles.len(), |columns| {
                for (col, (one, many, n)) in columns.iter_mut().zip(tiles) {
                    let cp = theme::palette(col);
                    egui::Frame::new()
                        .fill(cp.field)
                        .stroke(Stroke::new(0.75_f32, cp.hairline))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(col, |ui| {
                            ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
                            ui.label(design::mono_bold(number(n), 18.0_f32).color(cp.text));
                            ui.label(
                                RichText::new(if n == 1 { one } else { many })
                                    .size(11.5_f32)
                                    .color(cp.muted_subtle()),
                            );
                        });
                }
            });
            let unverified = count("unverified_decisions");
            let incomplete = count("unverified_receipts");
            let unknown = count("unattributed_files");
            if incomplete > 0 || unknown > 0 {
                ui.add_space(4.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "Evidence gaps · {incomplete} unverified tool or package receipts · {unknown} file revisions with unknown origin"
                        ))
                        .size(theme::SMALL_TEXT)
                        .color(p.muted_subtle()),
                    )
                    .wrap(),
                );
            }
            if unverified > 0 {
                ui.add_space(2.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "Input evidence is unavailable for {unverified} of {} ordinary decisions.",
                            count("ordinary_decisions")
                        ))
                        .size(theme::SMALL_TEXT)
                        .color(p.ink_on(theme::ACCENT, p.canvas)),
                    )
                    .wrap(),
                );
            }
            let rows = report["items"].as_array().map_or(&[][..], Vec::as_slice);
            ui.add_space(6.0_f32);
            design::divider_h(ui);
            ui.add_space(6.0_f32);
            if rows.is_empty() {
                if self.offset == 0 {
                    ui.label(design::semibold("No earlier file use found", 14.5_f32).color(p.text));
                    ui.add_space(2.0_f32);
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "This selection has no recorded catalogue entries, file content, tool inputs or package members from another activity.",
                            )
                            .size(theme::SMALL_TEXT)
                            .color(p.muted),
                        )
                        .wrap(),
                    );
                } else {
                    ui.label(
                        RichText::new("No more file history on this page.")
                            .size(theme::SMALL_TEXT)
                            .color(p.muted_subtle()),
                    );
                }
            }
            egui::ScrollArea::vertical()
                .id_salt(("source-rows", &self.work, self.offset))
                .max_height((ui.available_height() - 40.0_f32).max(120.0_f32))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (index, row) in rows.iter().enumerate() {
                        if index > 0 {
                            ui.add_space(5.0_f32);
                            design::divider_h(ui);
                            ui.add_space(5.0_f32);
                        }
                        ui.push_id(index, |ui| {
                            file_row(ui, app, row, &mut origin, &mut narrow);
                        });
                    }
                });
            ui.add_space(4.0_f32);
            let next_offset = report["next_offset"].as_u64();
            let range = if report["total"] == 1 {
                "1 record".to_owned()
            } else if !rows.is_empty() {
                let start = report["offset"].as_u64().unwrap_or(0);
                format!(
                    "{}–{} of {} records",
                    start + 1,
                    start + rows.len() as u64,
                    report["total"]
                )
            } else {
                String::new()
            };
            if self.offset > 0 || next_offset.is_some() {
                let (prev, next) = design::editorial_pager(
                    ui,
                    &range,
                    self.offset > 0,
                    next_offset.is_some(),
                );
                if prev {
                    self.offset = self.offset.saturating_sub(PAGE);
                    reload = true;
                } else if let (true, Some(n)) = (next, next_offset) {
                    self.offset = n as usize;
                    reload = true;
                }
            } else if !range.is_empty() {
                ui.label(
                    RichText::new(range)
                        .monospace()
                        .size(11.5_f32)
                        .color(p.muted_subtle()),
                );
            }
        } else if let Some(Err(message)) = &self.report {
            ui.add(
                egui::Label::new(RichText::new(message).color(ui.visuals().error_fg_color)).wrap(),
            );
            ui.add_space(4.0_f32);
            reload |= ui
                .button("Retry")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked();
        } else {
            ui.horizontal(|ui| {
                design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                ui.label(
                    RichText::new("Checking the recorded file history…")
                        .size(theme::SMALL_TEXT)
                        .color(p.muted),
                );
            });
        }
        if let Some(id) = narrow {
            self.source = Some(id);
            self.offset = 0;
            reload = true;
        }
        if let Some(id) = origin {
            app.work = id;
            app.tool = Some(Tool::Activity);
            self.work.clear();
            return;
        }
        let checkpoint = (app.cursor, app.decisions_generation);
        let stamp = if checkpoint != self.workspace_changed {
            app.source_stamp(&self.work)
        } else {
            self.changed
        };
        if reload || (self.reader.is_none() && stamp != self.changed) {
            self.changed = stamp;
            self.workspace_changed = checkpoint;
            self.read(ui.ctx(), &app.root);
        } else if stamp == self.changed {
            self.workspace_changed = checkpoint;
        }
    }
}

fn file_row(
    ui: &mut Ui,
    app: &mut App,
    row: &Value,
    origin: &mut Option<String>,
    narrow: &mut Option<String>,
) {
    let p = theme::palette(ui);
    let reference = s(row, "reference");
    let source = s(row, "source_work");
    let path = s(row, "path");
    let (label, color) = match s(row, "kind") {
        "catalog" if row["role"] == "zip_directory" => ("ZIP directory received", PURPLE),
        "catalog" if row["role"] == "zip_member_metadata" => ("Member metadata only", PURPLE),
        "text" if row["role"] == "zip_member_text" => ("Member text received", TEAL),
        "catalog" => ("Listed in search", PURPLE),
        "text" => ("Text received", TEAL),
        "image" => ("Image received", TEAL),
        "execution" if row["status"] == "failed" => ("Tool failed", theme::ACCENT),
        "execution" if row["role"] == "program" => ("Program executed", theme::GREEN),
        "execution" => ("Used as tool input", theme::GREEN),
        "delivery" => ("In delivery", theme::GREEN),
        "human_request" => ("Attached to human request", theme::ACCENT),
        _ => ("Recorded", p.muted),
    };
    ui.add_space(2.0_f32);
    ui.horizontal_wrapped(|ui| {
        design::pill_tag(ui, label, color, false, false);
        let actor = app.label(s(row, "actor"));
        ui.label(design::semibold(actor, 13.5_f32).color(p.text));
        if let Some(pair) = row["range"].as_array().filter(|pair| pair.len() == 2) {
            if let (Some(start), Some(end)) = (pair[0].as_u64(), pair[1].as_u64()) {
                ui.label(
                    RichText::new(format!(
                        "{} bytes · {}..{}",
                        number(end.saturating_sub(start)),
                        number(start),
                        number(end)
                    ))
                    .monospace()
                    .size(11.0_f32)
                    .color(p.muted_subtle()),
                );
            }
        }
        if let Some(stamp) = row["created_unix"].as_i64() {
            ui.label(
                RichText::new(time_label(stamp))
                    .monospace()
                    .size(11.0_f32)
                    .color(p.muted_subtle()),
            );
        }
    });
    ui.add_space(2.0_f32);
    ui.horizontal_wrapped(|ui| {
        theme::glyph(ui, Icon::Files, p.muted_subtle());
        if ui
            .link(design::mono_bold(
                if path.is_empty() { reference } else { path },
                12.5_f32,
            ))
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(reference)
            .clicked()
        {
            app.open_resource(ui.ctx(), reference.into());
        }
        if let Some((_, rev)) = reference.rsplit_once('@') {
            ui.label(
                RichText::new(format!("rev. {rev}"))
                    .monospace()
                    .size(11.0_f32)
                    .color(p.muted_subtle()),
            );
        }
    });
    let detail = &row["detail"];
    if let Some(member) = detail["member"].as_str() {
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Inside ZIP · {member}"))
                        .size(theme::SMALL_TEXT)
                        .color(p.text),
                )
                .wrap()
                .selectable(true),
            );
            if let Some(index) = detail["member_index"].as_u64().and_then(|n| usize::try_from(n).ok()) {
                if ui
                    .link("Open whole member ↗")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("View this member of the exact archive, not just the range supplied to the persona.")
                    .clicked()
                {
                    app.open_resource(ui.ctx(), reference.into());
                    app.preview_member = Some(artifacts::MemberTarget::Zip(index, member.into()));
                }
            }
        });
        if row["role"] == "zip_member_text" {
            if let (Some(start), Some(end), Some(size)) = (detail["member_range"][0].as_u64(), detail["member_range"][1].as_u64(), detail["member_bytes"].as_u64()) {
                ui.label(
                    RichText::new(format!("Member bytes {start}..{end} of {size}"))
                        .monospace()
                        .size(11.0_f32)
                        .color(p.muted_subtle()),
                );
            }
        }
    } else if let Some(count) = detail["listed_member_count"].as_u64() {
        ui.label(
            RichText::new(format!("Directory entries shown: {count} · no contents"))
                .size(12.0_f32)
                .color(p.muted_subtle()),
        );
    }
    let source_name = app.work_name(source);
    let author = app.label(s(row, "author")).to_owned();
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(format!(
                "Source activity · {}",
                document::excerpt(&source_name, 72)
            ))
            .size(12.0_f32)
            .color(p.muted),
        )
        .on_hover_text(&source_name);
        if !author.is_empty() {
            ui.label(
                RichText::new(format!("· Saved by {author}"))
                    .size(12.0_f32)
                    .color(p.muted_subtle()),
            );
        }
    });
    ui.collapsing("Details", |ui| {
        let detail = &row["detail"];
        if row["tool"] == "document.render_pdf" {
            if let (Some(page), Some(count), Some(image)) =
                (detail["page"].as_u64(), detail["page_count"].as_u64(), detail["image"].as_str())
            {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("PDF page {page} of {count}"))
                            .size(theme::SMALL_TEXT)
                            .color(p.muted),
                    );
                    if ui
                        .link("Open rendered page")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(image)
                        .clicked()
                    {
                        app.open_resource(ui.ctx(), image.into());
                    }
                });
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("{} · {}", s(row, "tool"), title(s(row, "role"))))
                    .monospace()
                    .size(11.0_f32)
                    .color(p.muted_subtle()),
            );
            if ui
                .small_button("Open origin activity")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                *origin = Some(source.into());
            }
            if ui
                .small_button("Filter to this origin")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                *narrow = Some(source.into());
            }
        });
        ui.horizontal_wrapped(|ui| {
            for (field, label) in [
                ("decision", "Consuming decision"),
                ("source_decision", "File author’s decision"),
                ("evidence", "Exact record"),
            ] {
                if let Some(handle) = row[field].as_str() {
                    if ui
                        .small_button(label)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(handle)
                        .clicked()
                    {
                        app.open_resource(ui.ctx(), handle.into());
                    }
                }
            }
        });
    });
}
