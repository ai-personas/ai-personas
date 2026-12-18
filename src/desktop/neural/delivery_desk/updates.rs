//! What a recipient can learn *now*, distinct from the author's frozen release.
use super::*;
use ai_personas::neural::package_review::{
    after_issue::{self, Entry, Page},
    Verdict,
};
use std::sync::OnceLock;

const PER_PAGE: usize = 4;
const SUMMARY_BATCH: usize = 64;
const SUMMARY_LIMIT: usize = 256;

pub(super) struct Loaded {
    page: Page,
    summary: Summary,
    summarized: usize,
}

pub(super) type Read = Arc<OnceLock<Result<Loaded, String>>>;

#[derive(Clone, Copy, Default)]
pub(super) struct Summary {
    pub total: usize,
    pub concerns: usize,
    pub supported: usize,
    pub inconclusive: usize,
    pub citations: usize,
    pub unavailable: usize,
}

fn summarize_entries(items: &[Entry], out: &mut Summary) {
    for item in items {
        match item {
            Entry::Finding { verdict, .. } => match verdict {
                Verdict::Concern => out.concerns += 1,
                Verdict::Supported => out.supported += 1,
                Verdict::Inconclusive => out.inconclusive += 1,
            },
            Entry::Citation { .. } => out.citations += 1,
            Entry::Unavailable { .. } => out.unavailable += 1,
        }
    }
}

fn summarize_page(page: &Page) -> Summary {
    let mut out = Summary {
        total: page.total_candidates,
        ..Summary::default()
    };
    summarize_entries(&page.items, &mut out);
    out
}

fn summarize_all(db: &rusqlite::Connection, edition: &str, page: &Page) -> (Summary, usize) {
    if page.total_candidates <= page.items.len() {
        return (summarize_page(page), page.items.len());
    }
    let target = page.total_candidates.min(SUMMARY_LIMIT);
    let mut out = Summary {
        total: page.total_candidates,
        ..Summary::default()
    };
    let mut scanned = 0usize;
    let mut offset = 0usize;
    if page.offset == 0 {
        summarize_entries(&page.items, &mut out);
        scanned = page.items.len();
        offset = page.items.len();
    }
    while offset < target {
        let size = (target - offset).min(SUMMARY_BATCH);
        let Ok(batch) = after_issue::page(db, edition, offset, size) else {
            return (summarize_page(page), page.items.len());
        };
        if batch.items.is_empty() {
            break;
        }
        summarize_entries(&batch.items, &mut out);
        scanned += batch.items.len();
        offset += batch.items.len();
        if batch.items.len() < size {
            break;
        }
    }
    (out, scanned)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct UpdatesStamp {
    pub(super) deliveries_count: usize,
    pub(super) deliveries_rev_sum: u64,
    pub(super) package_reviews_count: u64,
    pub(super) package_reviews_verdicts: (u64, u64, u64),
}

#[derive(Default)]
pub(super) struct Updates {
    page: usize,
    read: Option<(String, UpdatesStamp, usize, Read)>,
    cached_summary: Option<(String, UpdatesStamp, Summary, usize)>,
    expanded: Option<String>,
}

impl Updates {
    /// Summarize verified findings and citations across all pages of this edition for the desk header.
    pub(super) fn summary(&self, edition: &str, stamp: UpdatesStamp) -> Summary {
        if let Some(result) = self
            .read
            .as_ref()
            .filter(|(ed, at, p, _)| ed == edition && *at == stamp && *p == self.page)
            .and_then(|(_, _, _, r)| r.get())
        {
            return match result {
                Ok(loaded) => loaded.summary,
                Err(_) => Summary {
                    total: 1,
                    unavailable: 1,
                    ..Summary::default()
                },
            };
        }
        if let Some((ed, at, summary, _)) = &self.cached_summary {
            if ed == edition && *at == stamp {
                return *summary;
            }
        }
        Summary::default()
    }

    // The desk resets this state on navigation. Keep at most one worker for
    // this edition, and never paint a page from a stale deliveries/reviews snapshot.
    pub(super) fn load(
        &mut self,
        ctx: &egui::Context,
        root: &std::path::Path,
        edition: &str,
        stamp: UpdatesStamp,
    ) -> Option<Read> {
        if let Some((ed, at, page, read)) = &self.read {
            if ed == edition && *at == stamp && *page == self.page {
                if let Some(Ok(loaded)) = read.get() {
                    if self
                        .cached_summary
                        .as_ref()
                        .is_none_or(|(ced, cat, _, _)| ced != edition || *cat != stamp)
                    {
                        self.cached_summary = Some((
                            edition.to_owned(),
                            stamp,
                            loaded.summary,
                            loaded.summarized,
                        ));
                    }
                }
                return Some(read.clone());
            }
            if read.get().is_none() {
                return None;
            }
        }
        let cached = self
            .cached_summary
            .as_ref()
            .filter(|(ed, at, _, _)| ed == edition && *at == stamp)
            .map(|(_, _, summary, summarized)| (*summary, *summarized));
        let edition_owned = edition.to_owned();
        let offset = self.page * PER_PAGE;
        let root = root.to_owned();
        let ctx = ctx.clone();
        let read = Arc::new(OnceLock::new());
        let output = read.clone();
        let worker_edition = edition_owned.clone();
        std::thread::spawn(move || {
            let loaded = data::open(&root).and_then(|db| {
                let page = after_issue::page(&db, &worker_edition, offset, PER_PAGE)?;
                let (summary, summarized) = match cached {
                    Some((summary, summarized)) if summary.total == page.total_candidates => {
                        (summary, summarized)
                    }
                    _ => summarize_all(&db, &worker_edition, &page),
                };
                Ok(Loaded {
                    page,
                    summary,
                    summarized,
                })
            });
            let _ = output.set(loaded.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
        self.read = Some((edition_owned, stamp, self.page, read.clone()));
        Some(read)
    }
}

fn lifecycle_pill(ui: &mut Ui, label: &str, color: Color32, active: bool, hover: &str) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let (fill, stroke) = if active {
        (
            widgets::dual_wash(p, dark, color),
            Stroke::new(0.8_f32, widgets::dual_border(p, dark, color)),
        )
    } else {
        (p.field, Stroke::new(0.75_f32, p.border))
    };
    let ink = if active { p.ink_on(color, fill) } else { p.muted };
    let galley = egui::WidgetText::from(design::mono_bold(label, 9.5_f32).color(ink))
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let pad = egui::vec2(5.5_f32, 1.5_f32);
    let size = egui::vec2(
        galley.size().x + pad.x * 2.0_f32,
        (galley.size().y + pad.y * 2.0_f32).max(16.0_f32),
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter()
        .rect(rect, 4, fill, stroke, egui::StrokeKind::Inside);
    ui.painter().galley(
        egui::pos2(
            rect.left() + pad.x,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
    if !hover.is_empty() {
        resp.on_hover_text(hover);
    }
}

fn compact_check_pill(ui: &mut Ui, tally: ReceivingCheckTally) {
    if tally.total == 0 {
        return;
    }
    if tally.issues > 0 {
        let col = if tally.passed > 0 {
            theme::ACCENT
        } else {
            widgets::PEER_CONCERN_COLOR
        };
        let label = format!("! {}/{} check issue", tally.issues, tally.total);
        lifecycle_pill(
            ui,
            &label,
            col,
            true,
            "Recorded receiving check flagged an issue on this edition",
        );
    } else if tally.all_passed() {
        let label = format!("✓ {}/{} passed", tally.passed, tally.total);
        lifecycle_pill(
            ui,
            &label,
            theme::GREEN,
            true,
            "All recorded receiving checks passed on this edition",
        );
    } else {
        let label = counted(tally.total as u64, "check", "checks");
        lifecycle_pill(
            ui,
            &label,
            theme::palette(ui).muted,
            false,
            "Recorded receiving checks on this edition",
        );
    }
}

impl App {
    pub(super) fn edition_updates(&mut self, ui: &mut Ui, p: &Package) {
        let updates_stamp = self.updates_stamp();
        let read = self.delivery_desk.updates.load(
            ui.ctx(),
            &self.root,
            &p.reference,
            updates_stamp,
        );
        let colors = theme::palette(ui);
        let mut edition = None;
        let mut evidence = None;
        let mut evidence_file = None;
        let mut retry = false;
        let mut save_handoff = false;
        ui.add_space(8.0_f32);
        let Some(result) = read.as_ref().and_then(|r| r.get()) else {
            panel(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    design::inline_calm_spinner(ui, 14.0, colors.accent);
                    ui.weak("Looking for verification findings and later citations…");
                });
            });
            return;
        };
        if result.as_ref().is_ok_and(|r| r.page.total_candidates == 0) {
            panel(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    theme::glyph(ui, Icon::Conversation, colors.muted);
                    eyebrow(ui, "After issue");
                    ui.weak("No verification findings on this edition or later citations found.");
                });
            });
            return;
        }
        panel(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let loaded = match result {
                Ok(loaded) => loaded,
                Err(e) => {
                    ui.horizontal_wrapped(|ui| {
                        theme::glyph(ui, Icon::Conversation, colors.ink(theme::ACCENT));
                        heading(ui, "After this edition was issued");
                        status_pill(
                            ui,
                            "! Lookup failed",
                            theme::ACCENT,
                            "Could not read after-issue findings from the workspace",
                        );
                    });
                    ui.add_space(4.0_f32);
                    ui.add(egui::Label::new(e).wrap());
                    retry = ui.small_button("Retry lookup").clicked();
                    return;
                }
            };
            let report = &loaded.page;
            let counts = loaded.summary;
            let all_checked = loaded.summarized >= counts.total;
            let scope_note = if counts.total <= report.items.len() {
                "on this edition"
            } else if all_checked {
                "across all pages"
            } else {
                "across checked records"
            };
            let check_tally = self.cached_active_check_tally(&p.reference);
            let op_review = &self.snapshot.status["delivery_reviews"][&p.reference];
            let op_accepted = op_review["accepted"].as_bool();
            let (_, tally_sup, tally_con, tally_inc) =
                self.peer_review_tally(&p.reference, &p.body);
            let peer_concerns = tally_con.max(counts.concerns as u64);
            let peer_supported = tally_sup.max(counts.supported as u64);
            let peer_inconclusive = tally_inc.max(counts.inconclusive as u64);
            let brief_drift = self.brief_drift_warning(&p.reference);
            ui.horizontal_wrapped(|ui| {
                theme::glyph(ui, Icon::Conversation, colors.muted);
                heading(ui, "After this edition was issued");
                // 3 strictly separate, non-masking stages: Issued → Checks → Peer Review → Human Acceptance
                let issued_hover = p
                    .issued
                    .as_deref()
                    .map(|utc| format!("Issued {utc}\n{}", p.reference))
                    .unwrap_or_else(|| p.reference.clone());
                lifecycle_pill(ui, "ISSUED", TEAL, true, &issued_hover);
                ui.weak("→");
                if check_tally.issues > 0 {
                    lifecycle_pill(
                        ui,
                        &format!("CHECKS · !{}", check_tally.issues),
                        if check_tally.passed > 0 {
                            theme::ACCENT
                        } else {
                            widgets::PEER_CONCERN_COLOR
                        },
                        true,
                        "One or more automated/receiving checks recorded an issue on this edition",
                    );
                } else if check_tally.all_passed() {
                    lifecycle_pill(
                        ui,
                        &format!("CHECKS · ✓{}", check_tally.passed),
                        theme::GREEN,
                        true,
                        "All recorded automated/receiving checks passed on this edition (distinct from peer review and human acceptance)",
                    );
                } else if check_tally.total > 0 {
                    lifecycle_pill(
                        ui,
                        &format!("CHECKS · {}", check_tally.total),
                        colors.muted,
                        true,
                        "Receiving checks recorded on this edition",
                    );
                } else {
                    lifecycle_pill(
                        ui,
                        "NO CHECKS",
                        colors.muted,
                        false,
                        "No automated or receiving checks recorded for this edition yet",
                    );
                }
                ui.weak("→");
                if peer_concerns > 0 {
                    lifecycle_pill(
                        ui,
                        &format!("PEER · !{} CONCERN", peer_concerns),
                        widgets::PEER_CONCERN_COLOR,
                        true,
                        "Open peer review concern(s) recorded on this edition (never hidden by passing checks or acceptance)",
                    );
                } else if peer_supported > 0 {
                    lifecycle_pill(
                        ui,
                        &format!("PEER · {} SUPPORTED", peer_supported),
                        TEAL,
                        true,
                        "Independent peer review(s) supported criteria on this edition (distinct from human acceptance)",
                    );
                } else if peer_inconclusive > 0 {
                    lifecycle_pill(
                        ui,
                        &format!("PEER · ?{}", peer_inconclusive),
                        theme::ACCENT,
                        true,
                        "Peer review(s) marked inconclusive on this edition",
                    );
                } else {
                    lifecycle_pill(
                        ui,
                        "NO PEER REVIEW",
                        colors.muted,
                        false,
                        "No independent peer review recorded on this edition yet",
                    );
                }
                ui.weak("→");
                match op_accepted {
                    Some(true) => lifecycle_pill(
                        ui,
                        "HUMAN · ✓ ACCEPTED",
                        theme::GREEN,
                        true,
                        "Human operator accepted this edition",
                    ),
                    Some(false) => lifecycle_pill(
                        ui,
                        "HUMAN · ! CHANGES REQUESTED",
                        widgets::PEER_CONCERN_COLOR,
                        true,
                        "Human operator requested changes on this edition",
                    ),
                    None => lifecycle_pill(
                        ui,
                        "PENDING HUMAN ACCEPTANCE",
                        colors.muted,
                        false,
                        "No human operator acceptance verdict recorded yet",
                    ),
                }
                if let Some(drift_msg) = &brief_drift {
                    lifecycle_pill(
                        ui,
                        &format!("! {drift_msg}"),
                        theme::ACCENT,
                        true,
                        "The activity brief was amended after this edition was issued or reviewed",
                    );
                }
            });
            ui.add_space(3.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                if counts.concerns > 0 {
                    status_pill(
                        ui,
                        &format!("! {}", counted(counts.concerns as u64, "concern", "concerns")),
                        widgets::PEER_CONCERN_COLOR,
                        &format!("Verification findings flagging a concern {scope_note}"),
                    );
                }
                if counts.supported > 0 {
                    status_pill(
                        ui,
                        &format!("✓ {} supported", counts.supported),
                        theme::GREEN,
                        &format!("Verification findings supporting a criterion {scope_note}"),
                    );
                }
                if counts.inconclusive > 0 {
                    status_pill(
                        ui,
                        &format!("? {} inconclusive", counts.inconclusive),
                        colors.muted,
                        &format!("Verification findings marked inconclusive {scope_note}"),
                    );
                }
                if counts.citations > 0 {
                    status_pill(
                        ui,
                        &format!(
                            "↗ {}",
                            counted(counts.citations as u64, "later citation", "later citations")
                        ),
                        PURPLE,
                        &format!("Later deliveries citing this edition as evidence or review input {scope_note}"),
                    );
                }
                if counts.unavailable > 0 {
                    status_pill(
                        ui,
                        &format!("! {} unreadable", counts.unavailable),
                        theme::ACCENT,
                        &format!("Records that could not be confirmed {scope_note}"),
                    );
                }
                if counts.total > loaded.summarized {
                    let unchecked = counts.total - loaded.summarized;
                    let older_records = if unchecked == 1 {
                        "older record"
                    } else {
                        "older records"
                    };
                    status_pill(
                        ui,
                        &format!("+{unchecked} more"),
                        colors.muted,
                        &format!(
                            "Showing {} on this page · summary checked latest {} of {} total records ({unchecked} {older_records} not yet summarized)",
                            report.items.len(),
                            loaded.summarized,
                            counts.total
                        ),
                    );
                } else if counts.total > report.items.len() {
                    let other_pages = counts.total - report.items.len();
                    status_pill(
                        ui,
                        &format!("+{other_pages} more"),
                        colors.muted,
                        &format!(
                            "Showing {} of {} total records ({other_pages} on other pages) · summary badges include all {} records",
                            report.items.len(),
                            counts.total,
                            counts.total
                        ),
                    );
                }
            });
            ui.add_space(3.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.weak("Supplemental notes recorded alongside this edition.");
                save_handoff = ui
                    .small_button("Save with edition notes…")
                    .on_hover_text("Take the full offline sheet with recorded findings and later issuers' terms, beside this edition's original files.")
                    .clicked();
            });
            ui.add_space(5.0_f32);
            for item in &report.items {
                match item {
                    Entry::Finding {
                        reference,
                        author,
                        author_kind,
                        author_label,
                        criterion,
                        verdict,
                        finding,
                        evidence: sources,
                        attachments,
                        ..
                    } => {
                        let expanded =
                            self.delivery_desk.updates.expanded.as_ref() == Some(reference);
                        let (verdict_label, verdict_tint) = match verdict {
                            Verdict::Concern => ("! Concern", widgets::PEER_CONCERN_COLOR),
                            Verdict::Supported => ("✓ Supported", theme::GREEN),
                            Verdict::Inconclusive => ("? Inconclusive", colors.muted),
                        };
                        let receipt_count = sources
                            .iter()
                            .filter(|r| r.starts_with("command_run:"))
                            .count();
                        let stripe_col = colors.ink(verdict_tint);
                        let mut toggle = false;
                        ui.push_id(("finding-card", reference), |ui| {
                            let bg_slot = ui.painter().add(egui::Shape::Noop);
                            let mut hit_rect = egui::Rect::NOTHING;
                            let card_resp = egui::Frame::NONE
                                .inner_margin(egui::Margin {
                                    left: 11,
                                    right: 8,
                                    top: 7,
                                    bottom: 7,
                                })
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    let head_resp = ui
                                        .vertical(|ui| {
                                            ui.set_width(ui.available_width());
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing =
                                                    egui::vec2(6.0_f32, 3.0_f32);
                                                status_pill(ui, verdict_label, verdict_tint, "");
                                                if author_kind == "operator" {
                                                    let (av, _) = ui.allocate_exact_size(
                                                        egui::vec2(18.0_f32, 18.0_f32),
                                                        egui::Sense::hover(),
                                                    );
                                                    theme::paint_icon(
                                                        ui.painter(),
                                                        av.shrink(2.0_f32),
                                                        Icon::People,
                                                        colors.muted,
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            design::semibold(
                                                                author,
                                                                theme::BODY_TEXT,
                                                            )
                                                            .color(colors.text),
                                                        )
                                                        .selectable(false),
                                                    );
                                                } else {
                                                    let display_name =
                                                        author_label.as_deref().unwrap_or(author);
                                                    let (av, _) = ui.allocate_exact_size(
                                                        egui::vec2(18.0_f32, 18.0_f32),
                                                        egui::Sense::hover(),
                                                    );
                                                    let work_id = s(&p.body, "work");
                                                    self.paint_persona_sigil(
                                                        ui,
                                                        av,
                                                        author,
                                                        (!work_id.is_empty()).then_some(work_id),
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            design::semibold(
                                                                display_name,
                                                                theme::BODY_TEXT,
                                                            )
                                                            .color(colors.text),
                                                        )
                                                        .selectable(false),
                                                    );
                                                }
                                                if receipt_count > 0 {
                                                    lifecycle_pill(
                                                        ui,
                                                        &format!(
                                                            "✓ {}",
                                                            counted(
                                                                receipt_count as u64,
                                                                "receipt",
                                                                "receipts"
                                                            )
                                                        ),
                                                        TEAL,
                                                        true,
                                                        "",
                                                    );
                                                }
                                                if !attachments.is_empty() {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(format!(
                                                                "· {}",
                                                                counted(
                                                                    attachments.len() as u64,
                                                                    "file",
                                                                    "files"
                                                                )
                                                            ))
                                                            .small()
                                                            .color(colors.muted),
                                                        )
                                                        .selectable(false),
                                                    );
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(if expanded {
                                                                    "▾ Hide"
                                                                } else {
                                                                    "▸ Read"
                                                                })
                                                                .small()
                                                                .color(colors.muted),
                                                            )
                                                            .selectable(false),
                                                        );
                                                    },
                                                );
                                            });
                                            ui.add_space(2.0_f32);
                                            ui.add(
                                                egui::Label::new(
                                                    design::semibold(criterion, theme::BODY_TEXT)
                                                        .color(colors.text),
                                                )
                                                .wrap()
                                                .selectable(false),
                                            );
                                        })
                                        .response;
                                    hit_rect = head_resp.rect;
                                    if expanded {
                                        ui.add_space(4.0_f32);
                                        ui.separator();
                                        ui.add_space(4.0_f32);
                                        document::message_markdown(ui, finding);
                                        if !sources.is_empty() {
                                            ui.add_space(4.0_f32);
                                            ui.horizontal_wrapped(|ui| {
                                                ui.small("Cited evidence:");
                                                for (i, r) in sources.iter().enumerate() {
                                                    if ui
                                                        .link(format!(
                                                            "{} {} ↗",
                                                            match r
                                                                .split_once(':')
                                                                .map(|(k, _)| k)
                                                            {
                                                                Some("command_run") =>
                                                                    "Command receipt",
                                                                Some("asset") => "File",
                                                                Some("object") => "Object",
                                                                Some("delivery") => "Edition",
                                                                _ => "Record",
                                                            },
                                                            i + 1
                                                        ))
                                                        .on_hover_text(r)
                                                        .clicked()
                                                    {
                                                        evidence = Some(r.clone());
                                                    }
                                                }
                                            });
                                        }
                                        if !attachments.is_empty() {
                                            ui.add_space(5.0_f32);
                                            egui::Frame::new()
                                                .fill(colors.panel)
                                                .stroke(Stroke::new(0.75_f32, colors.border))
                                                .corner_radius(5)
                                                .inner_margin(egui::Margin::symmetric(8, 6))
                                                .show(ui, |ui| {
                                                    ui.set_width(ui.available_width());
                                                    ui.label(
                                                        design::semibold(
                                                            "Reviewer’s files · not part of the issued package",
                                                            theme::BODY_TEXT,
                                                        )
                                                        .color(colors.text),
                                                    );
                                                    for f in attachments {
                                                        if let Some(file) =
                                                            super::super::package_reviews::file_button(
                                                                ui,
                                                                reference,
                                                                &f.name,
                                                                &f.reference,
                                                                f.bytes,
                                                            )
                                                        {
                                                            evidence_file = Some(file);
                                                        }
                                                    }
                                                });
                                        }
                                        ui.add_space(4.0_f32);
                                        exact_ref(ui, reference);
                                    }
                                })
                                .response;
                            let card_rect = card_resp.rect;
                            let click_rect = if expanded {
                                egui::Rect::from_min_max(
                                    card_rect.min,
                                    egui::pos2(card_rect.right(), hit_rect.bottom() + 4.0_f32),
                                )
                            } else {
                                card_rect
                            };
                            let click_resp = ui
                                .interact(click_rect, ui.id().with("toggle"), egui::Sense::click())
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(if expanded {
                                    format!("Click to collapse finding\n{reference}")
                                } else {
                                    format!("Click to read full finding\n{reference}")
                                });
                            if click_resp.clicked() {
                                toggle = true;
                            }
                            let hovered = click_resp.hovered() || click_resp.has_focus();
                            let fill = if hovered { colors.hover } else { colors.field };
                            let stroke = if click_resp.has_focus() {
                                Stroke::new(1.2_f32, colors.accent)
                            } else if hovered {
                                Stroke::new(
                                    1.0_f32,
                                    colors.border.lerp_to_gamma(stripe_col, 0.50_f32),
                                )
                            } else {
                                Stroke::new(0.8_f32, colors.border)
                            };
                            let corners = egui::CornerRadius::same(6);
                            ui.painter().set(
                                bg_slot,
                                egui::Shape::Vec(vec![
                                    egui::epaint::RectShape::filled(card_rect, corners, fill)
                                        .into(),
                                    egui::epaint::RectShape::stroke(
                                        card_rect,
                                        corners,
                                        stroke,
                                        egui::StrokeKind::Inside,
                                    )
                                    .into(),
                                ]),
                            );
                            paint_left_stripe(ui, card_rect, 2.5_f32, 3.0_f32, 5.0_f32, stripe_col);
                        });
                        if toggle {
                            self.delivery_desk.updates.expanded =
                                (!expanded).then(|| reference.clone());
                        }
                        ui.add_space(4.0_f32);
                    }
                    Entry::Citation {
                        reference,
                        issuer,
                        issuer_label,
                        title,
                        in_evidence,
                        in_review_inputs,
                        ..
                    } => {
                        let cited_tally = self.receiving_check_tally(reference, None);
                        let stripe_col = colors.ink(PURPLE);
                        let card_resp = egui::Frame::new()
                            .fill(colors.field)
                            .stroke(Stroke::new(0.8_f32, colors.border))
                            .corner_radius(6)
                            .inner_margin(egui::Margin {
                                left: 11,
                                right: 8,
                                top: 6,
                                bottom: 6,
                            })
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                                    lifecycle_pill(
                                        ui,
                                        "ISSUED",
                                        PURPLE,
                                        true,
                                        "A subsequent issued edition explicitly citing this delivery",
                                    );
                                    let display_name = issuer_label.as_deref().unwrap_or(issuer);
                                    let (av, _) = ui.allocate_exact_size(
                                        egui::vec2(18.0_f32, 18.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    if issuer.starts_with("operator:") {
                                        theme::paint_icon(
                                            ui.painter(),
                                            av.shrink(2.0_f32),
                                            Icon::People,
                                            colors.muted,
                                        );
                                    } else {
                                        let work_id = s(&p.body, "work");
                                        self.paint_persona_sigil(
                                            ui,
                                            av,
                                            issuer,
                                            (!work_id.is_empty()).then_some(work_id),
                                        );
                                    }
                                    ui.label(
                                        design::semibold(display_name, theme::BODY_TEXT)
                                            .color(colors.text),
                                    )
                                    .on_hover_text(issuer);
                                    compact_check_pill(ui, cited_tally);
                                    ui.weak(match (in_evidence, in_review_inputs) {
                                        (true, true) => {
                                            "cited as evidence & review input"
                                        }
                                        (true, _) => "cited as evidence",
                                        _ => "named as review input",
                                    });
                                });
                                ui.add_space(2.0_f32);
                                ui.horizontal_wrapped(|ui| {
                                    if ui
                                        .link(design::semibold(title, theme::BODY_TEXT))
                                        .on_hover_text(format!("Open this later edition\n{reference}"))
                                        .clicked()
                                    {
                                        edition = Some(reference.clone());
                                    }
                                    if let Some(rev) = revision(reference) {
                                        ui.weak(format!("· Rev {rev}")).on_hover_text(reference);
                                    }
                                });
                            })
                            .response;
                        paint_left_stripe(ui, card_resp.rect, 2.5_f32, 3.0_f32, 5.0_f32, stripe_col);
                        ui.add_space(4.0_f32);
                    }
                    Entry::Unavailable { reason } => {
                        let stripe_col = colors.ink(theme::ACCENT);
                        let card_resp = egui::Frame::new()
                            .fill(colors.field)
                            .stroke(Stroke::new(0.8_f32, colors.border))
                            .corner_radius(6)
                            .inner_margin(egui::Margin {
                                left: 11,
                                right: 8,
                                top: 6,
                                bottom: 6,
                            })
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                                    lifecycle_pill(
                                        ui,
                                        "CHECKED · !",
                                        theme::ACCENT,
                                        true,
                                        "This later record could not be confirmed",
                                    );
                                    ui.label(
                                        design::semibold(
                                            "A later record could not be confirmed",
                                            theme::BODY_TEXT,
                                        )
                                        .color(colors.text),
                                    );
                                    retry |= ui.small_button("Retry lookup").clicked();
                                });
                                ui.add_space(2.0_f32);
                                ui.add(egui::Label::new(reason).wrap());
                            })
                            .response;
                        paint_left_stripe(ui, card_resp.rect, 2.5_f32, 3.0_f32, 5.0_f32, stripe_col);
                        ui.add_space(4.0_f32);
                    }
                }
            }
            let page = &mut self.delivery_desk.updates.page;
            *page = (*page).min(report.total_candidates.saturating_sub(1) / PER_PAGE);
            widgets::pager(ui, page, report.total_candidates, PER_PAGE, "later records");
        });
        if let Some(f) = evidence_file {
            self.save_review_file(f);
        }
        if save_handoff {
            self.save_delivery_handoff(&p.reference, s(&p.body, "title"), p.files.len());
        }
        if retry {
            self.delivery_desk.updates.read = None;
            self.delivery_desk.updates.cached_summary = None;
            ui.ctx().request_repaint();
        }
        if let Some(r) = edition {
            self.open_issued_package(ui.ctx(), &r);
        }
        if let Some(r) = evidence {
            self.open_choice_or_record(ui.ctx(), r);
        }
    }
}
