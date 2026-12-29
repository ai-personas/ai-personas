//! Read one review where it was published or returned. Independent of the
//! comparison editor: inspecting a notice never re-addresses a review draft.
use super::*;
use ai_personas::neural::package_review::{EvidenceFile, FindingNotice};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

fn hover_str(resp: egui::Response, text: &str) -> egui::Response {
    resp.on_hover_ui(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.add(egui::Label::new(text));
    })
}

fn lazy_hover_text(resp: egui::Response, text: impl FnOnce() -> String) -> egui::Response {
    resp.on_hover_ui(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.add(egui::Label::new(text()));
    })
}

struct CachedMember {
    path: String,
    reference: String,
    link_label: String,
    pres: crate::desktop::renderers::FormatPresentation,
}

struct CachedBasisItem {
    reference: String,
    label: String,
    pres: Option<crate::desktop::renderers::FormatPresentation>,
}

#[derive(Default)]
struct BasisCache {
    stamp: Option<(u64, usize)>,
    inputs: Vec<CachedBasisItem>,
    evidence: Vec<CachedBasisItem>,
}

impl BasisCache {
    fn clear(&mut self) {
        self.stamp = None;
        self.inputs.clear();
        self.evidence.clear();
    }

    fn sync(&mut self, notice: &FindingNotice, assets: &[Value], assets_version: u64) {
        let stamp = (assets_version, assets.len());
        if self.stamp == Some(stamp) {
            return;
        }
        let r = &notice.record.body;
        let subject = &r["subject"];
        let mut needed: HashSet<&str> = HashSet::new();
        for list in [&subject["inputs"], &r["evidence"]] {
            if let Some(items) = list.as_array() {
                for item in items.iter().filter_map(Value::as_str) {
                    needed.insert(item);
                }
            }
        }
        let mut asset_paths: HashMap<&str, &str> = HashMap::with_capacity(needed.len());
        if !needed.is_empty() {
            for asset in assets {
                if let Some(reference) = asset["reference"].as_str() {
                    if needed.remove(reference) {
                        if let Some(path) = asset["body"]["path"].as_str().filter(|p| !p.is_empty())
                        {
                            asset_paths.insert(reference, path);
                        }
                        if needed.is_empty() {
                            break;
                        }
                    }
                }
            }
        }
        resolve_basis_items(&subject["inputs"], &asset_paths, &mut self.inputs);
        resolve_basis_items(&r["evidence"], &asset_paths, &mut self.evidence);
        self.stamp = Some(stamp);
    }
}

fn resolve_basis_items(
    list: &Value,
    asset_paths: &HashMap<&str, &str>,
    out: &mut Vec<CachedBasisItem>,
) {
    out.clear();
    let Some(items) = list.as_array().filter(|v| !v.is_empty()) else {
        return;
    };
    out.reserve(items.len());
    for item in items.iter().filter_map(Value::as_str) {
        if let Some(&asset_path) = asset_paths.get(item) {
            let pres = crate::desktop::renderers::probe_path(asset_path, None);
            let ver = item.rsplit('@').next().unwrap_or(item);
            out.push(CachedBasisItem {
                reference: item.to_owned(),
                label: format!("{asset_path} · v{ver}"),
                pres: Some(pres),
            });
        } else {
            out.push(CachedBasisItem {
                reference: item.to_owned(),
                label: evidence_label(item),
                pres: None,
            });
        }
    }
}

struct LoadedNotice {
    notice: FindingNotice,
    is_persona: bool,
    is_operator: bool,
    author_hue: Color32,
    verdict_tone: Color32,
    verdict_title: String,
    source_label: String,
    files_label: String,
    inputs_label: Option<String>,
    issue_label: Option<String>,
    issuing_decision: Option<String>,
    basis_count: usize,
    reviewed_brief: Option<(String, String)>,
    reporting_brief: Option<(String, String)>,
    members: Vec<CachedMember>,
    decision_ref: Option<String>,
}

impl LoadedNotice {
    fn from_notice(notice: FindingNotice) -> Self {
        let summary = notice.subject();
        let r = &notice.record.body;
        let subject = &r["subject"];
        let author_id = s(r, "author");
        let is_persona = r["author_kind"] == "persona";
        let is_operator = r["author_kind"] == "operator";
        let author_hue = if is_persona {
            persona_color(author_id)
        } else {
            Color32::TRANSPARENT
        };
        let verdict = s(r, "verdict");
        let verdict_tone = match verdict {
            "supported" => TEAL,
            "concern" => widgets::PEER_CONCERN_COLOR,
            _ => theme::ACCENT,
        };
        let verdict_title = title(verdict);
        let source_label = if notice.event == notice.publication_event {
            format!("Published · #{}", notice.event)
        } else {
            format!(
                "Published · #{}  /  Returned to {} · #{}",
                notice.publication_event,
                notice.issuer_label().unwrap_or("issuer"),
                notice.event
            )
        };
        let files_label = counted(
            summary["file_count"].as_u64().unwrap_or_default(),
            "file",
            "files",
        );
        let inputs_label = summary["input_count"]
            .as_u64()
            .filter(|n| *n > 0)
            .map(|n| counted(n, "governing input", "governing inputs"));
        let issue_label = match (subject["delivery"].as_str(), summary["issue_event"].as_i64()) {
            (Some(_), Some(seq)) => Some(format!(
                "{} · Issue #{seq}",
                notice.issuer_label().unwrap_or("Issuer")
            )),
            _ => None,
        };
        let issuing_decision = notice.issuing_decision();
        let basis_count = subject["members"]
            .as_object()
            .map_or(0, serde_json::Map::len)
            + subject["inputs"].as_array().map_or(0, Vec::len)
            + r["evidence"].as_array().map_or(0, Vec::len)
            + r["attachments"].as_array().map_or(0, Vec::len);
        let reviewed_brief = subject["mandate"].as_str().map(|brief| {
            let label = format!(
                "Reviewed brief · {}",
                brief.rsplit('@').next().unwrap_or(brief)
            );
            (brief.to_owned(), label)
        });
        let reporting_brief = r["reporting_mandate"]
            .as_str()
            .filter(|b| Some(*b) != subject["mandate"].as_str())
            .map(|reporting| {
                let label = format!(
                    "Reporting brief · {}",
                    reporting.rsplit('@').next().unwrap_or(reporting)
                );
                (reporting.to_owned(), label)
            });
        let members = subject["members"]
            .as_object()
            .map(|map| {
                map.iter()
                    .map(|(path, file)| {
                        let reference = s(file, "reference");
                        let pres = crate::desktop::renderers::probe_path(path, None);
                        let link_label = format!(
                            "{path} · v{}",
                            reference.rsplit('@').next().unwrap_or(reference)
                        );
                        CachedMember {
                            path: path.clone(),
                            reference: reference.to_owned(),
                            link_label,
                            pres,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let decision_ref = r["decision"]
            .as_str()
            .map(|call| format!("experience:{call}@1"));
        Self {
            notice,
            is_persona,
            is_operator,
            author_hue,
            verdict_tone,
            verdict_title,
            source_label,
            files_label,
            inputs_label,
            issue_label,
            issuing_decision,
            basis_count,
            reviewed_brief,
            reporting_brief,
            members,
            decision_ref,
        }
    }
}

type Report = Result<LoadedNotice, String>;
pub(super) struct Reader {
    event: i64,
    digest: String,
    work: String,
    return_label: String,
    header_tag: String,
    unavailable_title: String,
    pending: Option<mpsc::Receiver<Report>>,
    report: Option<Report>,
    basis: bool,
    basis_cache: BasisCache,
    epoch_gen: Option<u64>,
    author_epoch: Option<(u64, String)>,
    follow: Option<Open>,
    back: Option<Place>,
}

enum Place {
    Choice { reference: String, issued: bool },
    Edition(String),
    Preview(u64),
}
impl Place {
    fn showing(&self, app: &App) -> bool {
        match self {
            Self::Choice { reference, .. } => {
                app.tool == Some(Tool::Activity) && app.live_board.holding_choice(reference)
            }
            Self::Edition(r) => app.tool == Some(Tool::Delivery) && &app.layout.delivery == r,
            Self::Preview(serial) => {
                app.tool == Some(Tool::Artifacts)
                    && app.artifact_mode == ArtifactView::Retained
                    && app.preview_generation == *serial
            }
        }
    }
}

impl Reader {
    fn load(&mut self, ctx: &egui::Context, root: &Path) {
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.basis_cache.clear();
        self.epoch_gen = None;
        self.author_epoch = None;
        let previous = self
            .report
            .take()
            .and_then(Result::ok)
            .filter(|_| self.follow.is_some())
            .map(|loaded| loaded.notice);
        let (ctx, root, event, work, digest) = (
            ctx.clone(),
            root.to_owned(),
            self.event,
            self.work.clone(),
            self.digest.clone(),
        );
        std::thread::spawn(move || {
            let r = data::open(&root).and_then(|db| FindingNotice::at(&db, &work, event, &digest));
            let r = r.map_err(|e| e.to_string()).and_then(|r| {
                if previous.is_some_and(|p| !p.same_publication(&r)) {
                    return Err(
                        "The published finding changed. Read it again before opening a link."
                            .into(),
                    );
                }
                Ok(LoadedNotice::from_notice(r))
            });
            let _ = tx.send(r);
            ctx.request_repaint();
        });
    }
    fn poll(&mut self) {
        if let Some(rx) = &self.pending {
            self.report = Some(match rx.try_recv() {
                Ok(r) => r,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Err("The finding reader stopped.".into()),
            });
            self.pending = None;
            self.basis_cache.clear();
            self.epoch_gen = None;
            self.author_epoch = None;
        }
    }
}

enum Open {
    Edition(String),
    Record(String),
    IssuedFile {
        file: String,
        edition: String,
        path: String,
    },
    File(EvidenceFile),
    Reviews(String),
}

fn link(ui: &mut Ui, reference: &str, label: &str, action: &mut Option<Open>) {
    if hover_str(ui.link(label), reference).clicked() {
        *action = Some(Open::Record(reference.into()));
    }
}

fn evidence_label(reference: &str) -> String {
    let Some((kind, address)) = reference.split_once(':') else {
        return reference.into();
    };
    match address.rsplit_once('@') {
        Some((id, n)) => format!("{} · {} · v{n}", title(kind), excerpt(id, 22)),
        None => format!("{} · {}", title(kind), excerpt(address, 22)),
    }
}

fn persona_epoch_for(app: &App, id: &str) -> Option<u64> {
    app.records("personas")
        .iter()
        .find(|p| p["body"]["id"] == id)
        .and_then(|p| p["body"]["epoch"].as_u64())
        .filter(|&e| e > 0)
}

fn epoch_pill(ui: &mut Ui, epoch: u64, label: &str, color: Color32) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let tone = if epoch > 1 { p.amber } else { color };
    let base_ink = p.ink(tone);
    let fill = base_ink.gamma_multiply(if dark { 0.14_f32 } else { 0.10_f32 });
    let ink = p.ink_on(tone, fill);
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::new(10.0_f32, theme::font_mono_bold()),
        ink,
    );
    let w = galley.size().x + 10.0_f32;
    let h = (galley.size().y + 3.0_f32).max(16.0_f32);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
    ui.painter().rect_filled(rect, 5, fill);
    ui.painter().rect_stroke(
        rect,
        5,
        Stroke::new(0.75_f32, base_ink.gamma_multiply(0.42_f32)),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        egui::pos2(
            rect.center().x - galley.size().x * 0.5_f32,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
    lazy_hover_text(resp, || format!("Active character epoch {epoch}"));
}

#[allow(clippy::too_many_arguments)]
fn report(
    app: &App,
    ui: &mut Ui,
    work: &str,
    loaded: &LoadedNotice,
    author_epoch: Option<(u64, &str)>,
    basis: &mut bool,
    basis_cache: &mut BasisCache,
    can_compare: bool,
) -> Option<Open> {
    let notice = &loaded.notice;
    let r = &notice.record.body;
    let subject = &r["subject"];
    let p = theme::palette(ui);
    let mut open = None;
    let delivery = subject["delivery"].as_str();
    let author_id = s(r, "author");
    let label = notice.author_label.as_deref().unwrap_or(author_id);
    let is_persona = loaded.is_persona;
    let verdict_tone = loaded.verdict_tone;
    let work_filter = (!work.is_empty()).then_some(work);

    // Subject & author header directly on the sheet (no nested specimen card chrome).
    ui.vertical(|ui| {
        ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
        ui.horizontal_wrapped(|ui| {
            if is_persona {
                let (sig_rect, sig_resp) = ui.allocate_exact_size(
                    egui::Vec2::splat(28.0_f32),
                    egui::Sense::hover(),
                );
                app.paint_persona_sigil(ui, sig_rect, author_id, work_filter);
                hover_str(sig_resp, author_id);
                hover_str(
                    ui.label(
                        design::semibold(label, 14.5_f32).color(p.ink(loaded.author_hue)),
                    ),
                    author_id,
                );
                if let Some((ep, ep_label)) = author_epoch {
                    epoch_pill(ui, ep, ep_label, loaded.author_hue);
                }
            } else {
                let (crest, _) = ui.allocate_exact_size(
                    egui::Vec2::splat(26.0_f32),
                    egui::Sense::hover(),
                );
                ui.painter().rect_filled(crest, 6, p.field);
                ui.painter().rect_stroke(
                    crest,
                    6,
                    Stroke::new(0.8_f32, p.hairline),
                    egui::StrokeKind::Inside,
                );
                theme::paint_icon(ui.painter(), crest.shrink(5.5_f32), Icon::People, p.text);
                ui.label(design::semibold(label, 14.5_f32).color(p.text));
            }
            theme::badge(
                ui,
                if loaded.is_operator {
                    "Operator finding"
                } else {
                    "Persona finding"
                },
                if is_persona {
                    loaded.author_hue
                } else {
                    p.muted
                },
            );
            ui.label(
                RichText::new(&loaded.source_label)
                    .monospace()
                    .size(10.5_f32)
                    .color(p.muted),
            );
        });
        ui.add_space(6.0_f32);
        ui.label(design::caption(
            if delivery.is_some() {
                "Reviewed edition"
            } else {
                "Proposed files"
            },
            p.muted,
        ));
        ui.add(
            egui::Label::new(inbox::safe_display(
                subject["title"].as_str().unwrap_or("File set at review"),
                21.0_f32,
                p.text,
            ))
            .wrap(),
        );
        ui.add_space(3.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.small(&loaded.files_label);
            if let Some(inputs_label) = &loaded.inputs_label {
                ui.small(inputs_label);
            }
            if let (Some(edition), Some(issue_label)) = (delivery, &loaded.issue_label) {
                ui.small(issue_label);
                if hover_str(ui.link("Open package ↗"), edition).clicked() {
                    open = Some(Open::Edition(edition.into()));
                }
                if let Some(choice) = &loaded.issuing_decision {
                    if hover_str(
                        ui.link("Issuing choice ↗"),
                        "Read the decision that issued these files, not a response to the later finding.",
                    )
                    .clicked()
                    {
                        open = Some(Open::Record(choice.clone()));
                    }
                }
            } else {
                ui.weak("Not a finding on an issued delivery");
            }
        });
    });

    ui.add_space(8.0_f32);
    let basis_count = loaded.basis_count;
    design::segmented_tabs(
        ui,
        ("finding-notice-tabs", notice.event),
        basis,
        &[
            (false, "Finding", None),
            (true, "Review basis", (basis_count > 0).then_some(basis_count)),
        ],
        Some(verdict_tone),
    );
    ui.add_space(6.0_f32);

    if *basis {
        basis_cache.sync(notice, &app.snapshot.assets, app.snapshot.assets_version);
        egui::Frame::new()
            .fill(p.field)
            .corner_radius(7)
            .stroke(Stroke::new(0.75_f32, p.hairline))
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
                if let Some((brief, brief_label)) = &loaded.reviewed_brief {
                    link(ui, brief, brief_label, &mut open);
                }
                if let Some((reporting, reporting_label)) = &loaded.reporting_brief {
                    link(ui, reporting, reporting_label, &mut open);
                }
                ui.add_space(4.0_f32);
                ui.label(design::caption("File revisions at review", p.muted));
                for member in &loaded.members {
                    let pres = member.pres;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                        lazy_hover_text(
                            design::pill_tag(ui, pres.tag, pres.color, true, false),
                            || format!("{} · {}", pres.display_name, pres.discipline),
                        );
                        if hover_str(ui.link(&member.link_label), &member.reference).clicked() {
                            open = Some(match delivery {
                                Some(edition) => Open::IssuedFile {
                                    file: member.reference.clone(),
                                    edition: edition.into(),
                                    path: member.path.clone(),
                                },
                                None => Open::Record(member.reference.clone()),
                            });
                        }
                    });
                }
                for (caption, items) in [
                    ("Governing inputs", basis_cache.inputs.as_slice()),
                    ("Cited evidence", basis_cache.evidence.as_slice()),
                ] {
                    if !items.is_empty() {
                        ui.add_space(4.0_f32);
                        ui.label(design::caption(caption, p.muted));
                        for item in items {
                            if let Some(pres) = item.pres {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                                    lazy_hover_text(
                                        design::pill_tag(ui, pres.tag, pres.color, true, false),
                                        || format!("{} · {}", pres.display_name, pres.discipline),
                                    );
                                    link(ui, &item.reference, &item.label, &mut open);
                                });
                            } else {
                                link(ui, &item.reference, &item.label, &mut open);
                            }
                        }
                    }
                }
                if let Some(files) = r["attachments"].as_array().filter(|a| !a.is_empty()) {
                    ui.add_space(5.0_f32);
                    ui.label(
                        design::semibold("Reviewer’s files · not part of the package", 14.0_f32)
                            .color(p.text),
                    );
                    for f in files {
                        if let Some(file) = package_reviews::file_button(
                            ui,
                            s(r, "reference"),
                            s(f, "name"),
                            s(f, "reference"),
                            f["bytes"].as_u64().unwrap_or_default(),
                        ) {
                            open = Some(Open::File(file));
                        }
                    }
                }
            });
    } else {
        let verdict_ink = p.ink(verdict_tone);
        let body_card = egui::Frame::new()
            .fill(p.field)
            .corner_radius(7)
            .stroke(Stroke::new(0.75_f32, p.hairline))
            .inner_margin(egui::Margin {
                left: 14,
                right: 12,
                top: 10,
                bottom: 10,
            })
            .show(ui, |ui| {
                ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
                ui.horizontal_wrapped(|ui| {
                    theme::badge(ui, &loaded.verdict_title, verdict_tone);
                    ui.weak("On this criterion · not acceptance");
                });
                let criterion = document::excerpt(s(r, "criterion"), 320);
                if !criterion.is_empty() {
                    ui.add_space(4.0_f32);
                    ui.add(
                        egui::Label::new(design::semibold(criterion, 14.5_f32).color(p.text))
                            .wrap()
                            .selectable(true),
                    );
                }
                let finding_text = s(r, "finding");
                if !finding_text.trim().is_empty() {
                    ui.add_space(6.0_f32);
                    document::message_markdown(ui, finding_text);
                }
                ui.add_space(6.0_f32);
                design::divider_h(ui);
                ui.add_space(4.0_f32);
                ui.horizontal_wrapped(|ui| {
                    if let Some(decision_ref) = &loaded.decision_ref {
                        link(ui, decision_ref, "Reviewer's choice ↗", &mut open);
                    }
                    link(ui, s(r, "reference"), "Review record ↗", &mut open);
                    if let Some(edition) = delivery {
                        if ui
                            .add_enabled(can_compare, egui::Link::new("Compare reviews…"))
                            .on_disabled_hover_text(
                                "Finish or cancel the open review draft before changing its subject.",
                            )
                            .clicked()
                        {
                            open = Some(Open::Reviews(edition.into()));
                        }
                    }
                });
            });
        let cr = body_card.response.rect;
        ui.painter().rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(cr.left() + 1.0_f32, cr.top() + 6.0_f32),
                egui::pos2(cr.left() + 4.0_f32, cr.bottom() - 6.0_f32),
            ),
            2,
            verdict_ink.gamma_multiply(0.85_f32),
        );
    }
    open
}

impl App {
    pub(super) fn open_finding_notice(&mut self, ctx: &egui::Context, event: i64, digest: &str) {
        let mut reader = Reader {
            event,
            digest: digest.into(),
            work: self.work.clone(),
            return_label: format!("← Finding at #{event}"),
            header_tag: format!("FINDING  ·  #{event}"),
            unavailable_title: format!("Finding unavailable · #{event}"),
            pending: None,
            report: None,
            basis: false,
            basis_cache: BasisCache::default(),
            epoch_gen: None,
            author_epoch: None,
            follow: None,
            back: None,
        };
        reader.load(ctx, &self.root);
        self.finding_notice = Some(reader);
    }
    pub(super) fn finding_return_link(&mut self, ui: &mut Ui) {
        let Some(r) = self
            .finding_notice
            .as_ref()
            .filter(|r| r.back.as_ref().is_some_and(|b| b.showing(self)))
        else {
            return;
        };
        let back = ui.link(&r.return_label).clicked();
        if matches!(r.back, Some(Place::Choice { issued: true, .. })) {
            ui.small("This choice issued the files. It does not show that the issuer read the finding.");
        }
        if back {
            let (work, event, digest, basis) = (r.work.clone(), r.event, r.digest.clone(), r.basis);
            // Returning to a read is not a request to address its author.
            self.open_home_activity(&work);
            self.live_board.show_event(&work, event, self.cursor);
            self.open_finding_notice(ui.ctx(), event, &digest);
            if let Some(r) = self.finding_notice.as_mut() {
                r.basis = basis;
            }
        }
    }
    pub(super) fn finding_notice_window(&mut self, ctx: &egui::Context) {
        let Some(mut reader) = self.finding_notice.take() else {
            return;
        };
        if let Some(back) = &reader.back {
            if back.showing(self) {
                self.finding_notice = Some(reader);
            }
            return;
        }
        reader.poll();
        // The report can remain on screen while the workspace changes. Recheck
        // the exact notice before following any of its addresses.
        if reader.report.is_some() {
            if let Some(open) = reader
                .follow
                .take()
                .filter(|_| matches!(&reader.report, Some(Ok(_))))
            {
                match open {
                    Open::Edition(r) => {
                        self.open_issued_package(ctx, &r);
                        reader.back = Some(Place::Edition(r));
                    }
                    Open::IssuedFile {
                        file,
                        edition,
                        path,
                    } => {
                        self.open_named_resource(ctx, file, Some((edition, path)));
                        reader.back = Some(Place::Preview(self.preview_generation));
                    }
                    Open::Record(r) => {
                        let prior = self.preview_generation;
                        self.open_choice_or_record(ctx, r.clone());
                        if self.preview_generation != prior {
                            reader.back = Some(Place::Preview(self.preview_generation));
                        } else if self.tool == Some(Tool::Activity) && self.live_board.holding_choice(&r) {
                            let issued = reader
                                .report
                                .as_ref()
                                .and_then(|f| f.as_ref().ok())
                                .and_then(|f| f.issuing_decision.as_ref())
                                == Some(&r);
                            reader.back = Some(Place::Choice { reference: r, issued });
                        }
                    }
                    Open::File(file) => {
                        self.save_review_file(file);
                        self.finding_notice = Some(reader);
                        return;
                    }
                    Open::Reviews(r) => {
                        self.package_reviews
                            .open(ctx, &self.root, &reader.work, Some(&r))
                    }
                }
                if reader.back.is_some() {
                    self.finding_notice = Some(reader);
                }
                return;
            }
        }
        if let Some(Ok(loaded)) = &reader.report {
            if loaded.is_persona && reader.epoch_gen != Some(self.home_index.generation) {
                let author_id = s(&loaded.notice.record.body, "author");
                reader.author_epoch =
                    persona_epoch_for(self, author_id).map(|ep| (ep, format!("E{ep}")));
                reader.epoch_gen = Some(self.home_index.generation);
            }
        }
        let mut visible = true;
        let mut again = false;
        let mut open = None;
        let accent = reader
            .report
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .map(|loaded| loaded.verdict_tone)
            .unwrap_or(TEAL);
        let allow_dismiss = !self.workspace_find.open;
        let spec = design::ModalSheetSpec::new(
            ("finding-notice", &self.root, reader.event),
            "Published finding",
        )
        .subtitle(&reader.header_tag)
        .surface(design::ModalSurface::Panel)
        .accent(accent)
        .default_size(egui::vec2(660.0_f32, 560.0_f32))
        .min_size(egui::vec2(280.0_f32, 180.0_f32))
        .close_on_scrim(allow_dismiss)
        .close_on_escape(allow_dismiss)
        .show_esc_hint(true);
        design::modal_sheet(ctx, &mut visible, spec, |ui| {
            let p = theme::palette(ui);
            egui::ScrollArea::vertical()
                .id_salt(("finding-notice-scroll", reader.event))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    match &reader.report {
                        Some(Ok(loaded)) => {
                            let author_epoch = reader
                                .author_epoch
                                .as_ref()
                                .map(|(ep, lbl)| (*ep, lbl.as_str()));
                            open = report(
                                self,
                                ui,
                                &reader.work,
                                loaded,
                                author_epoch,
                                &mut reader.basis,
                                &mut reader.basis_cache,
                                self.package_reviews.can_browse(),
                            );
                        }
                        Some(Err(e)) => {
                            ui.label(
                                design::semibold(&reader.unavailable_title, 14.5_f32)
                                    .color(p.text),
                            );
                            ui.label(
                                "Studio could not verify this notice and its reviewed subject.",
                            );
                            again = ui.button("Check again").clicked();
                            ui.collapsing("Verification details", |ui| {
                                ui.add(egui::Label::new(e).wrap().selectable(true));
                            });
                        }
                        None => {
                            ui.horizontal(|ui| {
                                design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                                ui.weak("Checking the notice and reviewed subject…");
                            });
                        }
                    }
                    ui.add_space(6.0_f32);
                });
        });
        if !visible {
            return;
        }
        if open.is_some() || again {
            reader.follow = open;
            reader.load(ctx, &self.root);
        }
        self.finding_notice = Some(reader);
    }
}
