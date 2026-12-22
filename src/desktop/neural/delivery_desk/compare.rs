//! Compare the actual member bytes of two chosen, issued ZIPs. Opening this
//! window does not run a check on behalf of a persona or record a package review.
mod locations;
use super::*;
use ai_personas::neural::{
    issued_files::{Edition, Source},
    issued_zip::{self, Comparison, Difference, Locations, MemberAddress, Side},
    tools::DeliveryScope,
};
use crate::desktop::renderers::diff::DiffView;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

const PAGE: usize = 5;
const MEMBER_DIFF_MAX_BYTES: u64 = 512 * 1024;
const MEMBER_DIFF_ALIGNMENT_CELLS: usize = 1_500_000;
const MEMBER_DIFF_LINE_DISPLAY: usize = 360;

enum MemberDiffData {
    Lines {
        rows: Vec<(Option<usize>, Option<usize>, String, bool)>,
        added: usize,
        removed: usize,
        shortened: bool,
        before_text: String,
        after_text: String,
    },
    Region {
        before: Vec<(usize, String)>,
        after: Vec<(usize, String)>,
        before_count: usize,
        after_count: usize,
        before_text: String,
        after_text: String,
    },
    NotText(String),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum MemberPreviewMode {
    #[default]
    Diff,
    SelectedMarkdown,
    BaselineMarkdown,
}

struct MemberDiffState {
    open: bool,
    mode: MemberPreviewMode,
    loader: Option<Arc<OnceLock<Result<MemberDiffData, String>>>>,
    view: Option<DiffView>,
}

impl Default for MemberDiffState {
    fn default() -> Self {
        Self {
            open: false,
            mode: MemberPreviewMode::Diff,
            loader: None,
            view: None,
        }
    }
}
struct Choice {
    edition: String,
    file: String,
    title: String,
    path: String,
}
pub(super) struct Window {
    root: PathBuf,
    options: Vec<Choice>,
    target: Option<usize>,
    baseline: Option<usize>,
    query: String,
    choose_page: usize,
    compare: Option<Arc<OnceLock<Result<Comparison, String>>>>,
    member_query: String,
    locations: Option<Result<Locations, String>>,
    pending_lookup: Option<(MemberAddress, usize)>,
    open_member: Option<(String, String, artifacts::MemberTarget)>,
    scroll_top: bool,
    baseline_root: String,
    selected_root: String,
    differences_only: bool,
    member_page: usize,
    counts: Option<[usize; 4]>,
    visible_members: Vec<usize>,
    member_diffs: HashMap<String, MemberDiffState>,
}
impl Window {
    pub(super) fn new(app: &App, p: &Package) -> Self {
        let assets: HashMap<&str, &Value> = app
            .snapshot
            .assets
            .iter()
            .map(|a| (s(a, "reference"), a))
            .collect();
        let mut options = Vec::new();
        for record in app.records("deliveries") {
            let edition = inbox::handle(record);
            for file in strings(&record["body"]["artifacts"]) {
                let Some(asset) = assets.get(file) else {
                    continue;
                };
                let path = s(&asset["body"], "path");
                if Format::identify(path, s(asset, "media")).archive() {
                    options.push(Choice {
                        edition: edition.clone(),
                        file: file.into(),
                        path: path.into(),
                        title: s(&record["body"], "title").into(),
                    });
                }
            }
        }
        options.sort_by(|a, b| {
            (&a.title, &a.path, &a.edition, &a.file).cmp(&(&b.title, &b.path, &b.edition, &b.file))
        });
        let mut here = options
            .iter()
            .enumerate()
            .filter(|(_, c)| c.edition == p.reference);
        let target = match (here.next(), here.next()) {
            (Some((i, _)), None) => Some(i),
            _ => options.iter().position(|c| {
                c.edition == p.reference
                    && Some(c.file.as_str()) == app.delivery_desk.selected_file()
            }),
        };
        Self {
            root: app.root.clone(),
            options,
            target,
            baseline: None,
            query: String::new(),
            choose_page: 0,
            compare: None,
            member_query: String::new(),
            locations: None,
            pending_lookup: None,
            open_member: None,
            scroll_top: false,
            baseline_root: String::new(),
            selected_root: String::new(),
            differences_only: true,
            member_page: 0,
            counts: None,
            visible_members: Vec::new(),
            member_diffs: HashMap::new(),
        }
    }

    fn choose(&mut self, ui: &mut Ui, p: &Package) {
        eyebrow(ui, "Selected edition");
        let pal = theme::palette(ui);
        ui.add(
            egui::Label::new(design::semibold(s(&p.body, "title"), theme::BODY_TEXT).color(pal.text))
                .wrap(),
        );
        let target = self.target;
        egui::ComboBox::from_id_salt("comparison-target-file")
            .selected_text(
                target.map_or("Choose an issued ZIP…", |i| self.options[i].path.as_str()),
            )
            .width(ui.available_width())
            .truncate()
            .show_ui(ui, |ui| {
                for (i, c) in self
                    .options
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.edition == p.reference)
                {
                    ui.selectable_value(&mut self.target, Some(i), &c.path)
                        .on_hover_text(&c.file);
                }
            });
        if self.target != target {
            self.baseline = None;
            self.choose_page = 0;
        }
        let Some(t) = self.target else {
            return;
        };
        ui.add_space(8.);
        eyebrow(ui, "Choose a baseline");
        ui.label("Pick the issued ZIP to compare against. Neither package will be changed.");
        if ui
            .add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("Find an edition, ZIP path or reference…")
                    .desired_width(f32::INFINITY),
            )
            .changed()
        {
            self.choose_page = 0;
            self.baseline = None;
        }
        let query = self.query.trim().to_lowercase();
        let choices = self
            .options
            .iter()
            .enumerate()
            .filter(|(i, c)| {
                *i != t
                    && [&c.title, &c.path, &c.edition, &c.file]
                        .iter()
                        .any(|s| s.to_lowercase().contains(&query))
            })
            .collect::<Vec<_>>();
        if choices.is_empty() {
            ui.weak("No other issued ZIP matches this selection.");
        }
        self.choose_page = self.choose_page.min(choices.len().saturating_sub(1) / PAGE);
        if !choices.is_empty() {
            ui.add_space(2.0_f32);
        }
        for &(i, c) in choices.iter().skip(self.choose_page * PAGE).take(PAGE) {
            ui.push_id((&c.edition, &c.file), |ui| {
                let row_id = ui.id().with("baseline-choice-row");
                let selected = self.baseline == Some(i);
                let was_hovered = ui.data(|d| d.get_temp::<bool>(row_id).unwrap_or(false));
                let fill = if selected {
                    pal.wash(theme::ACCENT)
                } else if was_hovered {
                    pal.hover
                } else {
                    pal.field
                };
                let border = if selected {
                    pal.ink_on(theme::ACCENT, fill)
                } else if was_hovered {
                    pal.border.lerp_to_gamma(pal.muted, 0.45_f32)
                } else {
                    pal.border
                };
                let title_col = if selected {
                    pal.ink_on(theme::ACCENT, fill)
                } else {
                    pal.text
                };
                let frame_resp = egui::Frame::new()
                    .fill(fill)
                    .stroke(Stroke::new(
                        if selected { 1.2_f32 } else { 0.85_f32 },
                        border,
                    ))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                        ui.add(
                            egui::Label::new(
                                design::semibold(&c.title, theme::BODY_TEXT).color(title_col),
                            )
                            .wrap()
                            .selectable(false),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(&c.path)
                                    .monospace()
                                    .small()
                                    .color(pal.ink_on(pal.muted, fill)),
                            )
                            .wrap()
                            .selectable(false),
                        );
                    })
                    .response;
                let resp = ui
                    .interact(frame_resp.rect, row_id, egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("{}\n{}", c.edition, c.file));
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        ui.is_enabled(),
                        selected,
                        c.title.as_str(),
                    )
                });
                let is_hovered = resp.hovered() || resp.has_focus();
                if is_hovered != was_hovered {
                    ui.data_mut(|d| d.insert_temp(row_id, is_hovered));
                    ui.ctx().request_repaint();
                }
                if resp.clicked() {
                    self.baseline = Some(i);
                }
            });
            ui.add_space(4.0_f32);
        }
        widgets::pager(ui, &mut self.choose_page, choices.len(), PAGE, "ZIPs");
        ui.add_space(6.);
        if let Some(b) = self.baseline {
            ui.small(format!(
                "Baseline: {} · {}",
                self.options[b].title, self.options[b].path
            ));
        }
        if ui
            .add_enabled_ui(self.baseline.is_some(), |ui| {
                theme::primary_btn(ui, "Compare member bytes")
            })
            .inner
            .clicked()
        {
            self.begin(ui.ctx(), None);
        }
    }
    fn begin(&mut self, ctx: &egui::Context, address: Option<(MemberAddress, usize)>) {
        let (Some(b), Some(t)) = (self.baseline, self.target) else {
            return;
        };
        let (b, t) = (&self.options[b], &self.options[t]);
        let (be, bf, te, tf) = (
            b.edition.clone(),
            b.file.clone(),
            t.edition.clone(),
            t.file.clone(),
        );
        let (br, tr) = (self.baseline_root.clone(), self.selected_root.clone());
        let (ctx, root) = (ctx.clone(), self.root.clone());
        let state = Arc::new(OnceLock::new());
        self.compare = Some(state.clone());
        self.locations = None;
        self.pending_lookup = address;
        self.scroll_top = true;
        self.counts = None;
        self.member_page = 0;
        self.visible_members.clear();
        self.member_diffs.clear();
        std::thread::spawn(move || {
            let result = data::open(&root)
                .and_then(|db| issued_zip::compare(&db, &be, &bf, &te, &tf, &br, &tr));
            let _ = state.set(result.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }
    fn root_choice(ui: &mut Ui, side: &str, enclosing: &str, choice: &mut String) {
        ui.small(side);
        egui::ComboBox::from_id_salt(("enclosing-folder", side))
            .selected_text(if choice.is_empty() {
                "Original paths"
            } else {
                choice.as_str()
            })
            .width(ui.available_width())
            .truncate()
            .show_ui(ui, |ui| {
                for prefix in std::iter::once("")
                    .chain(enclosing.match_indices('/').map(|(n, _)| &enclosing[..=n]))
                {
                    if ui
                        .selectable_label(
                            choice == prefix,
                            if prefix.is_empty() {
                                "Original paths"
                            } else {
                                prefix
                            },
                        )
                        .clicked()
                    {
                        choice.clear();
                        choice.push_str(prefix);
                    }
                }
            });
    }
    fn terms(app: &App, ui: &mut Ui, source: &Source) {
        let issue = &source.at_issue;
        let scope = match issue.scope {
            DeliveryScope::Partial => "Partial edition",
            DeliveryScope::ClaimedComplete => "Complete",
        };
        ui.collapsing(format!("{scope} · Use & limits"), |ui| {
            let p = theme::palette(ui);
            ui.label(
                design::semibold(format!("Issued by {}", app.label(&issue.issuer)), theme::BODY_TEXT)
                    .color(p.text),
            );
            if !issue.supported_use.trim().is_empty() {
                document::message_markdown(ui, &issue.supported_use);
            }
            if !issue.remaining.is_empty() {
                ui.small("Still open at issue");
                for item in &issue.remaining {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(RichText::new("•").color(theme::palette(ui).muted));
                        ui.vertical(|ui| {
                            ui.set_width(ui.available_width());
                            document::message_markdown(ui, item);
                        });
                    });
                }
            }
            let file = &source.registration;
            ui.separator();
            ui.label(
                design::semibold(
                    format!("File notes · {}", app.label(&file.owner)),
                    theme::BODY_TEXT,
                )
                .color(p.text),
            );
            ui.small("Recorded on this file revision, not a later review.");
            if file.retired {
                ui.label("Retired in this revision");
            }
            if let (Some(by), Some(reason)) = (&file.organized_by, &file.organization_reason) {
                ui.small(format!("Organization note · {}", app.label(by)));
                document::message_markdown(ui, reason);
            }
            if file.qualifications.is_empty() {
                ui.weak("No qualifications recorded on this revision.");
            }
            for item in &file.qualifications {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    ui.label(RichText::new("•").color(theme::palette(ui).muted));
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width());
                        document::message_markdown(ui, item);
                    });
                });
            }
        });
    }
    fn side_card(app: &App, ui: &mut Ui, label: &str, accent: Color32, source: &Source) {
        let p = theme::palette(ui);
        let stripe_col = p.ink(accent);
        ui.push_id(label, |ui| {
            let card_resp = egui::Frame::new()
                .fill(p.field)
                .stroke(Stroke::new(0.85_f32, p.border))
                .corner_radius(6)
                .inner_margin(egui::Margin {
                    left: 11,
                    right: 9,
                    top: 7,
                    bottom: 7,
                })
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    eyebrow(ui, label);
                    ui.add(
                        egui::Label::new(
                            design::semibold(&source.title, theme::BODY_TEXT).color(p.text),
                        )
                        .wrap(),
                    )
                    .on_hover_text(&source.edition);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&source.path)
                                .monospace()
                                .small()
                                .color(p.muted),
                        )
                        .wrap(),
                    )
                    .on_hover_text(&source.file);
                    ui.add_space(3.0_f32);
                    let short_sha: String = source.sha256.chars().take(12).collect();
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 2.0_f32);
                        ui.label(
                            RichText::new(size(source.bytes))
                                .monospace()
                                .small()
                                .color(p.muted),
                        )
                        .on_hover_text(counted(source.bytes, "byte", "bytes"));
                        ui.label(RichText::new("·").small().color(p.muted));
                        ui.label(
                            RichText::new(format!("sha256:{short_sha}…"))
                                .monospace()
                                .small()
                                .color(p.text),
                        )
                        .on_hover_text(&source.sha256);
                        if ui
                            .small_button("Copy")
                            .on_hover_text(format!("Copy full SHA-256:\n{}", source.sha256))
                            .clicked()
                        {
                            ui.ctx().copy_text(source.sha256.clone());
                        }
                    });
                    ui.add_space(2.0_f32);
                    Self::terms(app, ui, source);
                })
                .response;
            paint_left_stripe(ui, card_resp.rect, 2.5_f32, 3.0_f32, 5.0_f32, stripe_col);
        });
    }

    fn result(&mut self, app: &App, ui: &mut Ui, r: &Comparison) {
        let avail_w = ui.available_width();
        if avail_w >= 480.0_f32 {
            let gap = 10.0_f32;
            let col_w = ((avail_w - gap) * 0.5_f32).max(200.0_f32);
            let spacing_x = ui.spacing().item_spacing.x;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing_x;
                    ui.set_width(col_w);
                    ui.set_max_width(col_w);
                    Self::side_card(app, ui, "Baseline", PURPLE, &r.baseline);
                });
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing_x;
                    ui.set_width(col_w);
                    ui.set_max_width(col_w);
                    Self::side_card(app, ui, "Selected", TEAL, &r.selected);
                });
            });
        } else {
            Self::side_card(app, ui, "Baseline", PURPLE, &r.baseline);
            ui.add_space(6.0_f32);
            Self::side_card(app, ui, "Selected", TEAL, &r.selected);
        }
        ui.add_space(4.0_f32);
        ui.weak(if r.baseline.sha256 == r.selected.sha256 {
            "The ZIP files themselves are byte-identical."
        } else {
            "The ZIP files themselves have different bytes."
        });
        ui.collapsing("Exact sources & scope", |ui| {
            let pal = theme::palette(ui);
            for (side, s) in [("Baseline", &r.baseline), ("Selected", &r.selected)] {
                ui.label(design::semibold(side, theme::BODY_TEXT).color(pal.text));
                for (what, id) in [
                    ("Delivery", &s.edition),
                    ("Issued file", &s.file),
                    ("Content revision", &s.content_revision),
                    ("Content recording decision", &s.content_decision),
                    ("ZIP SHA-256", &s.sha256),
                ] {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{what}: {id}")).monospace().small(),
                        )
                        .wrap()
                        .selectable(true),
                    );
                }
            }
            ui.label(r.contents.scope);
        });
        let files = &r.contents;
        if !files.baseline_root.is_empty() || !files.selected_root.is_empty() {
            ui.label(format!(
                "Comparing inside: baseline {} · selected {}",
                display_root(&files.baseline_root),
                display_root(&files.selected_root)
            ));
        }
        if !files.baseline_enclosing_folder.is_empty()
            || !files.selected_enclosing_folder.is_empty()
        {
            let mut apply = false;
            ui.collapsing("Align enclosing folders…",|ui|{
                ui.weak("For a changed package wrapper, choose where each path starts. Every file stays in the comparison.");
                Self::root_choice(ui,"Baseline folder",&files.baseline_enclosing_folder,&mut self.baseline_root);
                Self::root_choice(ui,"Selected folder",&files.selected_enclosing_folder,&mut self.selected_root);
                apply = ui
                    .add_enabled_ui(
                        self.baseline_root != files.baseline_root
                            || self.selected_root != files.selected_root,
                        |ui| theme::primary_btn(ui, "Compare at these folders"),
                    )
                    .inner
                    .clicked();
            });
            if apply {
                self.begin(ui.ctx(), None);
                return;
            }
        }
        ui.separator();
        let first = self.counts.is_none();
        let counts = self.counts.get_or_insert_with(|| {
            let mut counts = [0; 4];
            for m in &files.members {
                counts[m.difference as usize] += 1;
            }
            counts
        });
        ui.horizontal_wrapped(|ui| {
            for (kind, label, color) in [
                (Difference::Changed, "changed", theme::ACCENT),
                (Difference::OnlyBaseline, "baseline only", PURPLE),
                (Difference::OnlySelected, "selected only", TEAL),
                (Difference::Same, "same", theme::palette(ui).muted),
            ] {
                theme::badge(ui, &format!("{} {label}", counts[kind as usize]), color);
            }
        });
        ui.small("Comparing uncompressed file contents by exact path.");
        let toggled = ui
            .checkbox(&mut self.differences_only, "Differences only")
            .changed();
        if ui
            .add(
                egui::TextEdit::singleline(&mut self.member_query)
                    .hint_text("Find a member path…")
                    .desired_width(f32::INFINITY),
            )
            .changed()
            || toggled
            || first
        {
            self.member_page = 0;
            let query = self.member_query.trim().to_lowercase();
            self.visible_members = files
                .members
                .iter()
                .enumerate()
                .filter_map(|(i, m)| {
                    ((!self.differences_only || m.difference != Difference::Same)
                        && (query.is_empty() || m.path.to_lowercase().contains(&query)))
                    .then_some(i)
                })
                .collect();
        }
        let rows = &self.visible_members;
        if rows.is_empty() {
            ui.weak(
                if self.member_query.trim().is_empty() && self.differences_only {
                    "No member differences."
                } else {
                    "No matching members."
                },
            );
        }
        let visible_slice: Vec<usize> = self
            .visible_members
            .iter()
            .skip(self.member_page * PAGE)
            .take(PAGE)
            .copied()
            .collect();
        let total_visible = self.visible_members.len();
        for i in visible_slice {
            let m = &files.members[i];
            let label = match m.difference {
                Difference::Same => "Same bytes",
                Difference::Changed => "Different bytes",
                Difference::OnlySelected => "Only in selected ZIP",
                Difference::OnlyBaseline => "Only in baseline ZIP",
            };
            let diff_pair = if m.difference == Difference::Changed {
                match (&m.baseline, &m.selected) {
                    (Some(b), Some(s)) => Some((b, s)),
                    _ => None,
                }
            } else {
                None
            };
            ui.push_id(&m.path, |ui| {
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    let pal = theme::palette(ui);
                    let pres = crate::desktop::renderers::probe_path(&m.path, None);
                    super::file_tag_pill(ui, pres.tag, pres.color, pres.display_name);
                    ui.add(
                        egui::Label::new(
                            design::mono_bold(&m.path, theme::MONO_TEXT).color(pal.text),
                        )
                        .wrap()
                        .selectable(true),
                    );
                    if let Some((base_entry, sel_entry)) = diff_pair {
                        let base_b = base_entry.fingerprint.bytes;
                        let sel_b = sel_entry.fingerprint.bytes;
                        let delta = sel_b as i128 - base_b as i128;
                        let (delta_str, delta_col) = if delta > 0 {
                            (
                                format!(
                                    "{} → {} (+{})",
                                    size(base_b),
                                    size(sel_b),
                                    size(delta as u64)
                                ),
                                pal.ink(theme::GREEN),
                            )
                        } else if delta < 0 {
                            (
                                format!(
                                    "{} → {} (−{})",
                                    size(base_b),
                                    size(sel_b),
                                    size(delta.unsigned_abs() as u64)
                                ),
                                pal.ink(theme::CORAL),
                            )
                        } else {
                            (format!("{} (same size)", size(sel_b)), pal.muted)
                        };
                        ui.label(
                            RichText::new(delta_str)
                                .monospace()
                                .size(11.0_f32)
                                .color(delta_col),
                        );
                    } else if m.difference == Difference::OnlySelected {
                        if let Some(sel_entry) = &m.selected {
                            ui.label(
                                RichText::new(format!("+{}", size(sel_entry.fingerprint.bytes)))
                                    .monospace()
                                    .size(11.0_f32)
                                    .color(pal.ink(theme::GREEN)),
                            );
                        }
                    } else if m.difference == Difference::OnlyBaseline {
                        if let Some(base_entry) = &m.baseline {
                            ui.label(
                                RichText::new(format!("−{}", size(base_entry.fingerprint.bytes)))
                                    .monospace()
                                    .size(11.0_f32)
                                    .color(pal.ink(theme::CORAL)),
                            );
                        }
                    } else if let Some(sel_entry) = &m.selected {
                        ui.label(
                            RichText::new(size(sel_entry.fingerprint.bytes))
                                .monospace()
                                .size(11.0_f32)
                                .color(pal.muted),
                        );
                    }
                    if let Some((base_entry, sel_entry)) = diff_pair {
                        let within_cap = base_entry.fingerprint.bytes <= MEMBER_DIFF_MAX_BYTES
                            && sel_entry.fingerprint.bytes <= MEMBER_DIFF_MAX_BYTES;
                        let is_open = self
                            .member_diffs
                            .get(&m.path)
                            .is_some_and(|st| st.open);
                        if within_cap {
                            let btn_text = if is_open { "Hide diff" } else { "Show diff" };
                            let btn_rich = if is_open {
                                design::semibold(btn_text, 11.5_f32)
                            } else {
                                design::medium(btn_text, 11.5_f32)
                            };
                            if ui
                                .add(egui::Button::new(btn_rich).small().selected(is_open))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Inspect inline text diff for this changed ZIP member")
                                .clicked()
                            {
                                let entry = self
                                    .member_diffs
                                    .entry(m.path.clone())
                                    .or_insert_with(|| MemberDiffState {
                                        mode: if is_markdown_path(&m.path) {
                                            MemberPreviewMode::SelectedMarkdown
                                        } else {
                                            MemberPreviewMode::Diff
                                        },
                                        ..MemberDiffState::default()
                                    });
                                entry.open = !entry.open;
                                if entry.open && entry.loader.is_none() {
                                    let slot = Arc::new(OnceLock::new());
                                    entry.loader = Some(Arc::clone(&slot));
                                    spawn_member_diff_loader(
                                        ui.ctx().clone(),
                                        self.root.clone(),
                                        r.baseline.edition.clone(),
                                        r.baseline.file.clone(),
                                        base_entry.index,
                                        r.selected.edition.clone(),
                                        r.selected.file.clone(),
                                        sel_entry.index,
                                        slot,
                                    );
                                }
                            }
                        } else {
                            ui.label(
                                RichText::new("> 512 KiB")
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(theme::palette(ui).muted),
                            )
                            .on_hover_text("Inline member diff supports UTF-8 text files up to 512 KiB");
                        }
                    }
                });

                if let Some(state) = self.member_diffs.get_mut(&m.path).filter(|st| st.open) {
                    ui.add_space(4.0_f32);
                    render_member_diff_panel(ui, &m.path, state);
                    ui.add_space(4.0_f32);
                }

                ui.collapsing(label, |ui| {
                    for (side, label, root, entry) in [
                        (Side::Baseline, "Baseline", &files.baseline_root, &m.baseline),
                        (Side::Selected, "Selected", &files.selected_root, &m.selected),
                    ] {
                        if let Some(entry) = entry {
                            let issued_zip::Fingerprint { bytes, sha256 } = &entry.fingerprint;
                            if !root.is_empty() {
                                ui.add(
                                    egui::Label::new(format!("{label} path: {root}{}", m.path))
                                        .wrap()
                                        .selectable(true),
                                );
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.small(format!("{label} · {bytes} bytes · SHA-256"));
                                if ui
                                    .small_button("Copy hash")
                                    .on_hover_text("Copy full SHA-256 digest")
                                    .clicked()
                                {
                                    ui.ctx().copy_text(sha256.clone());
                                }
                            });
                            ui.add(
                                egui::Label::new(RichText::new(sha256).monospace().small())
                                    .wrap()
                                    .selectable(true),
                            );
                            let other = if side == Side::Baseline { "selected" } else { "baseline" };
                            if ui.link(format!("Locate these bytes in {other} ZIP →")).clicked() {
                                let anchor = MemberAddress { side, path: format!("{root}{}", m.path) };
                                self.locations = Some(files.locate(&anchor, 0, PAGE).map_err(|e| e.to_string()));
                                self.scroll_top = true;
                            }
                        }
                    }
                });
            });
        }
        widgets::pager(ui, &mut self.member_page, total_visible, PAGE, "members");
    }
    fn show(&mut self, app: &App, ui: &mut Ui, p: &Package) {
        let Some(state) = self.compare.clone() else {
            self.choose(ui, p);
            return;
        };
        if std::mem::take(&mut self.scroll_top) { ui.scroll_to_cursor(Some(egui::Align::Min)); }
        if let Some(Ok(r)) = state.get() {
            if let Some((address, offset)) = self.pending_lookup.take() {
                self.locations = Some(r.contents.locate(&address, offset, PAGE).map_err(|e| e.to_string()));
            }
        }
        match state.get() {
            Some(Ok(r)) if self.locations.is_some() => {
                match self.locations.as_ref().unwrap() {
                    Ok(found) => match locations::show(app, ui, r, found) {
                        Some(locations::Action::Back) => self.locations = None,
                        Some(locations::Action::Page(offset)) => {
                            self.locations = Some(r.contents.locate(&found.source, offset, PAGE).map_err(|e| e.to_string()));
                        }
                        Some(locations::Action::Open(side, path)) => {
                            let zip = locations::source(r, side);
                            if let Some(entry) = r.contents.at_original(side, &path) {
                                let member = artifacts::MemberTarget::from_zip(zip.sha256.clone(), zip.path.clone(), entry.index, path);
                                self.open_member = Some((zip.edition.clone(), zip.file.clone(), member));
                            }
                        }
                        None => {}
                    },
                    Err(reason) => {
                        ui.colored_label(ui.visuals().error_fg_color, reason);
                        if ui.button("Back to differences").clicked() { self.locations = None; }
                    }
                }
                return;
            }
            Some(Ok(r)) => self.result(app, ui, r),
            Some(Err(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, e);
                if ui.button("Check these ZIPs again").clicked() {
                    let address = self.pending_lookup.take();
                    self.begin(ui.ctx(), address);
                }
            }
            None => {
                let p = theme::palette(ui);
                ui.horizontal(|ui| {
                    design::inline_calm_spinner(ui, 14.0, p.accent);
                    ui.label("Verifying editions and reading member bytes…");
                });
                return;
            }
        }
        if ui.button("Choose ZIPs…").clicked() {
            self.compare = None;
            self.member_page = 0;
            self.member_query.clear();
            self.baseline_root.clear();
            self.selected_root.clear();
            self.counts = None;
            self.visible_members.clear();
            self.member_diffs.clear();
        }
    }
}
/// Return to the same pair and original path, not to cached proof of issue.
/// Keep the picker settings but release the old fingerprint table while away.
pub(super) struct Return {
    window: Window,
    edition: String,
    address: MemberAddress,
    offset: usize,
}
impl Return {
    pub(super) fn reopen(self, app: &mut App, ctx: &egui::Context) {
        let Self { mut window, edition, address, offset } = self;
        if window.root != app.root { return; }
        app.open_issued_package(ctx, &edition);
        if app.tool != Some(Tool::Delivery) || app.layout.delivery != edition { return; }
        app.refresh_delivery_model();
        window.begin(ctx, Some((address, offset)));
        app.delivery_desk.compare = Some(window);
    }
}
fn display_root(prefix: &str) -> &str {
    if prefix.is_empty() {
        "(ZIP root)"
    } else {
        prefix
    }
}
impl App {
    pub(super) fn zip_comparison_window(&mut self, ctx: &egui::Context, p: &Package) {
        let Some(mut w) = self.delivery_desk.compare.take() else {
            return;
        };
        if self.root != w.root {
            return;
        }
        let mut open = true;
        let subtitle = "Compare member bytes against an earlier issued archive";
        let comparing = w.compare.is_some();
        let modal_h = if comparing { 620.0_f32 } else { 420.0_f32 };
        let allow_dismiss = self.dialog.is_none() && !self.workspace_find.open;
        design::modal_sheet(
            ctx,
            &mut open,
            design::ModalSheetSpec::new(
                ("issued-zip-comparison", &p.reference, comparing),
                "Compare issued ZIPs",
            )
            .subtitle(subtitle)
            .accent(theme::ACCENT)
            .default_size(egui::vec2(760.0_f32, modal_h))
            .close_on_scrim(allow_dismiss)
            .close_on_escape(allow_dismiss)
            .show_esc_hint(true),
            |ui| {
                ui.set_max_width(ui.available_width());
                let scroll_h = ui.available_height().max(140.0_f32);
                egui::ScrollArea::vertical()
                    .id_salt(("issued-zip-comparison-scroll", &p.reference, comparing))
                    .max_height(scroll_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        w.show(self, ui, p);
                    });
            },
        );
        if let Some((edition, file, member)) = w.open_member.take() {
            // Re-open the real edition on the chosen side (which can belong to
            // a different activity). The Save and Back actions must follow it.
            self.open_issued_package(ctx, &edition);
            if self.layout.delivery == edition && self.tool == Some(Tool::Delivery) {
                self.open_package_file(ctx, &edition, &file);
                self.preview_member = Some(member);
                if let (Some(Ok(found)), Some(state)) = (w.locations.take(), w.compare.take()) {
                    if let Some(Ok(r)) = state.get() {
                        // The enclosing-folder controls may contain an unapplied draft.
                        w.baseline_root.clone_from(&r.contents.baseline_root);
                        w.selected_root.clone_from(&r.contents.selected_root);
                    }
                    self.delivery_desk.lookup_return = Some(Return {
                        window: w, edition: p.reference.clone(), address: found.source, offset: found.offset,
                    });
                }
            }
        } else if open {
            self.delivery_desk.compare = Some(w);
        }
    }
}

fn is_markdown_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("md")
                || ext.eq_ignore_ascii_case("markdown")
                || ext.eq_ignore_ascii_case("mdx")
                || ext.eq_ignore_ascii_case("mdown")
                || ext.eq_ignore_ascii_case("mkd")
                || ext.eq_ignore_ascii_case("mkdn")
        })
}

#[allow(clippy::too_many_arguments)]
fn spawn_member_diff_loader(
    ctx: egui::Context,
    root: PathBuf,
    baseline_edition: String,
    baseline_file: String,
    baseline_index: usize,
    selected_edition: String,
    selected_file: String,
    selected_index: usize,
    slot: Arc<OnceLock<Result<MemberDiffData, String>>>,
) {
    std::thread::spawn(move || {
        let res = load_member_diff(
            &root,
            &baseline_edition,
            &baseline_file,
            baseline_index,
            &selected_edition,
            &selected_file,
            selected_index,
        );
        let _ = slot.set(res);
        ctx.request_repaint();
    });
}

fn read_zip_member_capped(zip_bytes: &[u8], index: usize, max_bytes: u64) -> Result<Vec<u8>, String> {
    let mut zip = issued_zip::directory(zip_bytes).map_err(|e| e.to_string())?;
    let mut file = zip.by_index(index).map_err(|e| e.to_string())?;
    if file.size() > max_bytes {
        return Err(format!(
            "Member exceeds the {} inline diff limit.",
            size(max_bytes)
        ));
    }
    let mut out = Vec::with_capacity(file.size().min(max_bytes) as usize);
    file.by_ref()
        .take(max_bytes + 1)
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    if (out.len() as u64) > max_bytes {
        return Err(format!(
            "Member exceeds the {} inline diff limit.",
            size(max_bytes)
        ));
    }
    Ok(out)
}

fn load_member_diff(
    root: &Path,
    baseline_edition: &str,
    baseline_file: &str,
    baseline_index: usize,
    selected_edition: &str,
    selected_file: &str,
    selected_index: usize,
) -> Result<MemberDiffData, String> {
    let db = data::open(root).map_err(|e| e.to_string())?;
    let (_, base_zip) = Edition::open(&db, baseline_edition)
        .map_err(|e| e.to_string())?
        .read(baseline_file, None)
        .map_err(|e| e.to_string())?;
    let base_bytes = read_zip_member_capped(&base_zip, baseline_index, MEMBER_DIFF_MAX_BYTES)?;
    let sel_bytes = if baseline_edition == selected_edition && baseline_file == selected_file {
        read_zip_member_capped(&base_zip, selected_index, MEMBER_DIFF_MAX_BYTES)?
    } else {
        let (_, sel_zip) = Edition::open(&db, selected_edition)
            .map_err(|e| e.to_string())?
            .read(selected_file, None)
            .map_err(|e| e.to_string())?;
        read_zip_member_capped(&sel_zip, selected_index, MEMBER_DIFF_MAX_BYTES)?
    };

    let decode_utf8_text = |bytes: &[u8]| -> Option<String> {
        let text = std::str::from_utf8(bytes).ok()?;
        (!text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')))
        .then(|| text.to_owned())
    };

    let (Some(before_text), Some(after_text)) =
        (decode_utf8_text(&base_bytes), decode_utf8_text(&sel_bytes))
    else {
        return Ok(MemberDiffData::NotText(
            "Binary or non-UTF-8 member — inline text diff is unavailable.".into(),
        ));
    };

    Ok(compute_member_text_diff(before_text, after_text))
}

fn format_member_diff_line(line: &str) -> (String, bool) {
    let (line, ending) = if let Some(s) = line.strip_suffix("\r\n") {
        (s, "  [CRLF]")
    } else if let Some(s) = line.strip_suffix('\n') {
        (s, "")
    } else {
        (line, "  [no final newline]")
    };
    let mut chars = line.chars();
    let mut text: String = chars.by_ref().take(MEMBER_DIFF_LINE_DISPLAY).collect();
    let shortened = chars.next().is_some();
    if shortened {
        text.push('…');
    }
    text.push_str(ending);
    (text, shortened)
}

fn compute_member_text_diff(before_text: String, after_text: String) -> MemberDiffData {
    let a: Vec<&str> = before_text.split_inclusive('\n').collect();
    let b: Vec<&str> = after_text.split_inclusive('\n').collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (x, y) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);

    if x.len().saturating_add(y.len()) > 16_000
        || (x.len() + 1).saturating_mul(y.len() + 1) > MEMBER_DIFF_ALIGNMENT_CELLS
    {
        let before = x
            .iter()
            .take(12)
            .enumerate()
            .map(|(idx, line)| (prefix + idx + 1, format_member_diff_line(line).0))
            .collect();
        let after = y
            .iter()
            .take(12)
            .enumerate()
            .map(|(idx, line)| (prefix + idx + 1, format_member_diff_line(line).0))
            .collect();
        return MemberDiffData::Region {
            before,
            after,
            before_count: x.len(),
            after_count: y.len(),
            before_text,
            after_text,
        };
    }

    let stride = y.len() + 1;
    let mut lengths = vec![0_u32; (x.len() + 1) * stride];
    for i in (0..x.len()).rev() {
        for j in (0..y.len()).rev() {
            lengths[i * stride + j] = if x[i] == y[j] {
                lengths[(i + 1) * stride + j + 1] + 1
            } else {
                lengths[(i + 1) * stride + j].max(lengths[i * stride + j + 1])
            };
        }
    }

    let mut indices = Vec::new();
    for i in prefix.saturating_sub(1)..prefix {
        indices.push((Some(i), Some(i)));
    }
    let (mut i, mut j, mut added, mut removed) = (0usize, 0usize, 0usize, 0usize);
    while i < x.len() || j < y.len() {
        if i < x.len() && j < y.len() && x[i] == y[j] {
            indices.push((Some(prefix + i), Some(prefix + j)));
            i += 1;
            j += 1;
        } else if i < x.len()
            && (j == y.len() || lengths[(i + 1) * stride + j] >= lengths[i * stride + j + 1])
        {
            indices.push((Some(prefix + i), None));
            i += 1;
            removed += 1;
        } else {
            indices.push((None, Some(prefix + j)));
            j += 1;
            added += 1;
        }
    }
    if suffix > 0 {
        indices.push((Some(a.len() - suffix), Some(b.len() - suffix)));
    }

    let mut rows = Vec::new();
    let mut shortened = false;
    let mut gap = false;
    for (idx, &(old, new)) in indices.iter().enumerate() {
        if old.is_some()
            && new.is_some()
            && !indices[idx.saturating_sub(1)..(idx + 2).min(indices.len())]
                .iter()
                .any(|(ox, oy)| ox.is_none() || oy.is_none())
        {
            gap = true;
            continue;
        }
        let raw_line = old.map(|n| a[n]).unwrap_or_else(|| b[new.unwrap()]);
        let (text, clipped) = format_member_diff_line(raw_line);
        shortened |= clipped;
        rows.push((old.map(|n| n + 1), new.map(|n| n + 1), text, gap));
        gap = false;
    }

    MemberDiffData::Lines {
        rows,
        added,
        removed,
        shortened,
        before_text,
        after_text,
    }
}

fn render_member_diff_panel(ui: &mut Ui, path: &str, state: &mut MemberDiffState) {
    let p = theme::palette(ui);
    let Some(loader) = state.loader.clone() else {
        return;
    };
    let Some(outcome) = loader.get() else {
        ui.horizontal(|ui| {
            design::inline_calm_spinner(ui, 13.0_f32, p.accent);
            ui.weak("Loading member bytes and computing diff…");
        });
        return;
    };
    match outcome {
        Err(err) => {
            ui.colored_label(ui.visuals().error_fg_color, err);
        }
        Ok(MemberDiffData::NotText(note)) => {
            ui.weak(note);
        }
        Ok(MemberDiffData::Lines {
            rows,
            added,
            removed,
            shortened,
            before_text,
            after_text,
        }) => {
            let is_md = is_markdown_path(path);
            let view = state.view.get_or_insert_with(|| {
                DiffView::from_aligned_lines(path.to_owned(), rows.iter().cloned())
                    .with_toolbar(false)
                    .with_single_file_header(false)
                    .with_id_salt(format!("zip-member-diff-{path}"))
            });

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                design::pill_tag(
                    ui,
                    &format!("+{}", number(*added as u64)),
                    theme::GREEN,
                    true,
                    false,
                );
                design::pill_tag(
                    ui,
                    &format!("−{}", number(*removed as u64)),
                    theme::CORAL,
                    true,
                    false,
                );
                if is_md {
                    design::segmented_tabs(
                        ui,
                        ("zip-member-md-mode", path),
                        &mut state.mode,
                        &[
                            (MemberPreviewMode::SelectedMarkdown, "Selected preview", None),
                            (MemberPreviewMode::BaselineMarkdown, "Baseline preview", None),
                            (MemberPreviewMode::Diff, "Diff", None),
                        ],
                        Some(TEAL),
                    );
                }
                if !is_md || state.mode == MemberPreviewMode::Diff {
                    let mut mode_idx = if view.is_split() {
                        2u8
                    } else if view.is_compact() {
                        1u8
                    } else {
                        0u8
                    };
                    if design::segmented_tabs(
                        ui,
                        ("zip-member-diff-layout", path),
                        &mut mode_idx,
                        &[(0u8, "Full", None), (1u8, "Compact", None), (2u8, "Split", None)],
                        None,
                    ) {
                        view.set_split(mode_idx == 2);
                        view.set_compact(mode_idx == 1);
                    }
                    let wrap_on = view.wrap();
                    let wrap_rich = if wrap_on {
                        design::semibold("Wrap", 11.5_f32)
                    } else {
                        design::medium("Wrap", 11.5_f32)
                    };
                    if ui
                        .add(egui::Button::new(wrap_rich).small().selected(wrap_on))
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        view.toggle_wrap();
                    }
                }
            });
            ui.add_space(4.0_f32);

            if is_md && state.mode != MemberPreviewMode::Diff {
                let text = if state.mode == MemberPreviewMode::SelectedMarkdown {
                    after_text.as_str()
                } else {
                    before_text.as_str()
                };
                egui::Frame::new()
                    .fill(p.canvas)
                    .stroke(Stroke::new(0.85_f32, p.border))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical()
                            .id_salt(("zip-member-md-scroll", path, state.mode as u8))
                            .max_height(260.0_f32)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                document::message_markdown(ui, text);
                            });
                    });
            } else {
                if *shortened {
                    ui.label(
                        RichText::new(
                            "Long lines are shortened here. Open the file to inspect complete lines.",
                        )
                        .small()
                        .color(p.muted),
                    );
                    ui.add_space(2.0_f32);
                }
                let diff_h = 260.0_f32;
                let avail_w = ui.available_width().max(200.0_f32);
                ui.allocate_ui_with_layout(
                    egui::vec2(avail_w, diff_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_size(egui::vec2(avail_w, diff_h));
                        ui.set_max_height(diff_h);
                        view.ui(ui);
                    },
                );
            }
        }
        Ok(MemberDiffData::Region {
            before,
            after,
            before_count,
            after_count,
            before_text,
            after_text,
        }) => {
            let is_md = is_markdown_path(path);
            if is_md {
                design::segmented_tabs(
                    ui,
                    ("zip-member-region-md-mode", path),
                    &mut state.mode,
                    &[
                        (MemberPreviewMode::SelectedMarkdown, "Selected preview", None),
                        (MemberPreviewMode::BaselineMarkdown, "Baseline preview", None),
                        (MemberPreviewMode::Diff, "Diff excerpts", None),
                    ],
                    Some(TEAL),
                );
                ui.add_space(4.0_f32);
            }
            if is_md && state.mode != MemberPreviewMode::Diff {
                let text = if state.mode == MemberPreviewMode::SelectedMarkdown {
                    after_text.as_str()
                } else {
                    before_text.as_str()
                };
                egui::Frame::new()
                    .fill(p.canvas)
                    .stroke(Stroke::new(0.85_f32, p.border))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical()
                            .id_salt(("zip-member-region-md-scroll", path, state.mode as u8))
                            .max_height(260.0_f32)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                document::message_markdown(ui, text);
                            });
                    });
            } else {
                ui.weak("Differing region is large — showing leading lines from each side.");
                for (heading_lbl, lines, total, tone) in [
                    ("Baseline", before, *before_count, theme::CORAL),
                    ("Selected", after, *after_count, theme::GREEN),
                ] {
                    ui.small(format!("{heading_lbl} · first {} of {total} differing lines", lines.len()));
                    egui::Frame::new()
                        .fill(p.field)
                        .stroke(Stroke::new(0.75_f32, p.border))
                        .corner_radius(5)
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            for (line_no, text) in lines {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("{line_no:>5}  {text}"))
                                            .monospace()
                                            .size(11.5_f32)
                                            .color(p.ink(tone)),
                                    )
                                    .truncate(),
                                );
                            }
                        });
                    ui.add_space(3.0_f32);
                }
            }
        }
    }
}
