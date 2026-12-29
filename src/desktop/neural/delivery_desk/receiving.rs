//! A receiving run belongs to a particular edition or dispatch slip. A command
//! result and the issuer's supported-use judgment are independently inspectable.
use super::*;
use std::borrow::{Borrow, Cow};
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

pub(super) use super::super::widgets::classify_receiving_check;

type Linked = Arc<OnceLock<Result<Value, String>>>;
const CHECKS_PER_PAGE: usize = 4;
const RECEIPT_CACHE_MAX: usize = 256;
const LINKED_CACHE_MAX: usize = 128;
const MAX_IN_FLIGHT_RECEIVING: usize = 4;

static IN_FLIGHT_RECEIVING: AtomicUsize = AtomicUsize::new(0);

fn try_acquire_slot(counter: &AtomicUsize, max: usize) -> bool {
    counter
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            (cur < max).then_some(cur + 1)
        })
        .is_ok()
}

struct InFlightGuard {
    ctx: egui::Context,
}

impl InFlightGuard {
    fn try_acquire(ctx: &egui::Context) -> Option<Self> {
        try_acquire_slot(&IN_FLIGHT_RECEIVING, MAX_IN_FLIGHT_RECEIVING)
            .then(|| Self { ctx: ctx.clone() })
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        IN_FLIGHT_RECEIVING.fetch_sub(1, Ordering::AcqRel);
        self.ctx.request_repaint();
    }
}

struct ReceiptMeta {
    command: String,
    full_command: String,
    elapsed_secs: Option<i64>,
}

type CachedReceiptMeta = Arc<OnceLock<Option<ReceiptMeta>>>;

/// Workspace-scoped FIFO-bounded cache stored under a single constant `egui::Id` so
/// `ctx.data` never grows unboundedly across files or workspace switches.
struct BoundedWorkspaceCache<K, V> {
    root: PathBuf,
    order: VecDeque<K>,
    entries: HashMap<K, V>,
}

impl<K, V> Default for BoundedWorkspaceCache<K, V> {
    fn default() -> Self {
        Self {
            root: PathBuf::new(),
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }
}

impl<K: Eq + Hash + Clone, V: Clone> BoundedWorkspaceCache<K, V> {
    fn get<Q>(&mut self, root: &std::path::Path, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        if self.root.as_path() != root {
            self.entries.clear();
            self.order.clear();
            self.root = root.to_path_buf();
            return None;
        }
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, root: &std::path::Path, key: K, cap: usize, val: V) {
        if self.root.as_path() != root {
            self.entries.clear();
            self.order.clear();
            self.root = root.to_path_buf();
        }
        if self.entries.contains_key(&key) {
            return;
        }
        while self.entries.len() >= cap.max(1) {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                self.entries.clear();
                break;
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, val);
    }

    fn remove<Q>(&mut self, root: &std::path::Path, key: &Q)
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        if self.root.as_path() == root {
            self.entries.remove(key);
            self.order.retain(|k| k.borrow() != key);
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PriorCheckKey {
    delivery: String,
    file: String,
    page: usize,
}

impl Hash for PriorCheckKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.delivery.as_str().hash(state);
        self.file.as_str().hash(state);
        self.page.hash(state);
    }
}

trait PriorCheckLookup {
    fn key(&self) -> (&str, &str, usize);
}

impl PriorCheckLookup for PriorCheckKey {
    fn key(&self) -> (&str, &str, usize) {
        (&self.delivery, &self.file, self.page)
    }
}

impl PriorCheckLookup for (&str, &str, usize) {
    fn key(&self) -> (&str, &str, usize) {
        *self
    }
}

impl PartialEq for dyn PriorCheckLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for dyn PriorCheckLookup + '_ {}

impl Hash for dyn PriorCheckLookup + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (delivery, file, page) = self.key();
        delivery.hash(state);
        file.hash(state);
        page.hash(state);
    }
}

impl<'a> Borrow<dyn PriorCheckLookup + 'a> for PriorCheckKey {
    fn borrow(&self) -> &(dyn PriorCheckLookup + 'a) {
        self
    }
}

type ReceiptCacheHandle = Arc<Mutex<BoundedWorkspaceCache<String, CachedReceiptMeta>>>;
type IssueCheckCacheHandle = Arc<Mutex<BoundedWorkspaceCache<i64, Linked>>>;
type PriorCheckCacheHandle = Arc<Mutex<BoundedWorkspaceCache<PriorCheckKey, Linked>>>;

fn format_elapsed_secs(secs: i64) -> String {
    if secs <= 0 {
        "<1s".to_owned()
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    } else {
        let hrs = secs / 3600;
        let mins = (secs % 3600) / 60;
        format!("{hrs}h {mins}m")
    }
}

fn cached_receipt_meta(
    ui: &mut Ui,
    root: &std::path::Path,
    receipt: &str,
) -> Option<CachedReceiptMeta> {
    if receipt.is_empty() {
        return None;
    }
    let cache_id = egui::Id::new("receiving-receipt-meta-bounded-cache");
    let cache: ReceiptCacheHandle = ui.data_mut(|d| {
        Arc::clone(d.get_temp_mut_or_insert_with(cache_id, || {
            Arc::new(Mutex::new(BoundedWorkspaceCache::default()))
        }))
    });
    let (slot, spawn_job): (
        Option<CachedReceiptMeta>,
        Option<(CachedReceiptMeta, InFlightGuard)>,
    ) = {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.get(root, receipt) {
            (Some(existing), None)
        } else if let Some(in_flight) = InFlightGuard::try_acquire(ui.ctx()) {
            let cell: CachedReceiptMeta = Arc::new(OnceLock::new());
            guard.insert(
                root,
                receipt.to_owned(),
                RECEIPT_CACHE_MAX,
                Arc::clone(&cell),
            );
            (Some(Arc::clone(&cell)), Some((cell, in_flight)))
        } else {
            (None, None)
        }
    };
    if let Some((writer, in_flight)) = spawn_job {
        let root = root.to_path_buf();
        let receipt = receipt.to_owned();
        if std::thread::Builder::new()
            .spawn(move || {
                let _in_flight = in_flight;
                let meta = data::open(&root)
                    .and_then(|db| ai_personas::neural::store::exact(&db, &receipt))
                    .ok()
                    .map(|record| {
                        let body = &record.body;
                        let argv0 = body["argv0"].as_str().unwrap_or("").trim();
                        let bin = argv0.rsplit('/').next().unwrap_or(argv0);
                        let args: Vec<&str> = body["arguments"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .collect();
                        let mut full = argv0.to_owned();
                        for arg in &args {
                            if !full.is_empty() {
                                full.push(' ');
                            }
                            full.push_str(arg);
                        }
                        let mut compact = bin.to_owned();
                        for arg in args.iter().take(2) {
                            let short_arg = arg.rsplit('/').next().unwrap_or(arg);
                            if !compact.is_empty() {
                                compact.push(' ');
                            }
                            compact.push_str(short_arg);
                        }
                        if args.len() > 2 {
                            compact.push_str(" …");
                        }
                        let elapsed_secs =
                            match (body["started"].as_i64(), body["finished"].as_i64()) {
                                (Some(start), Some(end)) if end >= start => Some(end - start),
                                _ => None,
                            };
                        ReceiptMeta {
                            command: compact,
                            full_command: full,
                            elapsed_secs,
                        }
                    });
                let _ = writer.set(meta);
            })
            .is_err()
        {
            if let Some(cell) = &slot {
                let _ = cell.set(None);
            }
        }
    }
    slot
}

fn receipt_status_bar(ui: &mut Ui, check: &Value, meta: Option<&ReceiptMeta>) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let (raw_status, passed) = super::super::widgets::classify_receiving_check(check);
    let accent = if passed {
        theme::GREEN
    } else {
        widgets::PEER_CONCERN_COLOR
    };
    let ink = p.ink(accent);
    let verdict_label = if passed {
        "✓ PASS · exit 0".to_owned()
    } else if let Some(code) = check["exit_code"].as_i64() {
        let suffix = raw_status
            .split_once(" · ")
            .map(|(_, rest)| format!(" · {rest}"))
            .unwrap_or_default();
        format!("× FAIL · exit {code}{suffix}")
    } else {
        format!("× FAIL · {raw_status}")
    };
    let cmd_text = meta
        .map(|m| m.command.as_str())
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| {
            let prog = s(check, "program");
            prog.rsplit('/').next().unwrap_or(prog)
        });
    let cmd_hover = meta
        .map(|m| m.full_command.as_str())
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| s(check, "program"));
    let elapsed_label = meta
        .and_then(|m| m.elapsed_secs)
        .map(format_elapsed_secs);

    egui::Frame::new()
        .fill(widgets::dual_wash(p, dark, accent))
        .stroke(Stroke::new(0.85_f32, widgets::dual_border(p, dark, accent)))
        .corner_radius(5)
        .inner_margin(egui::Margin {
            left: 10,
            right: 7,
            top: 3,
            bottom: 3,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(ref elapsed) = elapsed_label {
                        egui::Frame::new()
                            .fill(p.panel.lerp_to_gamma(p.header, 0.55_f32))
                            .stroke(Stroke::new(0.75_f32, p.border))
                            .corner_radius(4)
                            .inner_margin(egui::Margin::symmetric(5, 1))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(elapsed)
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(p.muted),
                                );
                            })
                            .response
                            .on_hover_text("Recorded wall-clock duration from command receipt");
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(design::mono_bold(&verdict_label, 10.5_f32).color(ink));
                        if !cmd_text.is_empty() {
                            ui.label(RichText::new("·").small().color(p.muted));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(cmd_text)
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(p.text),
                                )
                                .truncate(),
                            )
                            .on_hover_text(cmd_hover);
                        }
                    });
                });
            });
        });
}

/// The two ends can belong to the same decision, different people, or even
/// different activities. Only offer decision links after checking their origin.
fn issue_and_check(ui: &mut Ui, app: &App, package: &Package, seq: i64, checker: &str) -> Option<String> {
    let mut open = None;
    let reference = format!("experience:event-{seq}@1");
    egui::CollapsingHeader::new("Issue & check")
        .id_salt(("receiving-decisions", &app.root, &reference))
        .show(ui, |ui| {
            let cache_id = egui::Id::new("receiving-issue-and-check-bounded-cache");
            let cache: IssueCheckCacheHandle = ui.data_mut(|d| {
                Arc::clone(d.get_temp_mut_or_insert_with(cache_id, || {
                    Arc::new(Mutex::new(BoundedWorkspaceCache::default()))
                }))
            });
            let (slot, spawn_job): (Option<Linked>, Option<(Linked, InFlightGuard)>) = {
                let mut guard = cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(existing) = guard.get(&app.root, &seq) {
                    (Some(existing), None)
                } else if let Some(in_flight) = InFlightGuard::try_acquire(ui.ctx()) {
                    let cell: Linked = Arc::new(OnceLock::new());
                    guard.insert(&app.root, seq, LINKED_CACHE_MAX, Arc::clone(&cell));
                    (Some(Arc::clone(&cell)), Some((cell, in_flight)))
                } else {
                    (None, None)
                }
            };
            if let Some((reader, in_flight)) = spawn_job {
                let root = app.root.clone();
                let reference = reference.clone();
                if std::thread::Builder::new()
                    .spawn(move || {
                        let _in_flight = in_flight;
                        let read = data::open(&root).and_then(|db| {
                            ai_personas::neural::context::read(&db, &reference, None, None)
                        });
                        let _ = reader.set(read.map_err(|e| e.to_string()));
                    })
                    .is_err()
                {
                    if let Some(cell) = &slot {
                        let _ = cell
                            .set(Err("Unable to start receiving check reader.".into()));
                    }
                }
            }
            match slot.as_ref().and_then(|cell| cell.get()) {
                None => {
                    let p = theme::palette(ui);
                    design::inline_calm_spinner(ui, 14.0, p.accent);
                }
                Some(Ok(r)) if r["issuance_checked"]["delivery"] == package.reference => {
                    let link = &r["issuance_checked"];
                    let issuer = s(link, "issuer");
                    for (person, role, address) in [
                        (issuer, "Issued this edition", Cow::Borrowed(s(link, "decision"))),
                        (checker, "Chose the receiving run", Cow::Owned(format!("experience:{}@1", s(link, "checking_call")))),
                    ] {
                        ui.horizontal_wrapped(|ui| {
                            let (av, _) = ui.allocate_exact_size(
                                egui::vec2(20.0_f32, 20.0_f32),
                                egui::Sense::hover(),
                            );
                            if person.starts_with("operator:") {
                                theme::paint_icon(ui.painter(), av.shrink(2.0_f32), Icon::People, theme::palette(ui).muted);
                            } else {
                                let work_id = s(&package.body, "work");
                                app.paint_persona_sigil(
                                    ui,
                                    av,
                                    person,
                                    (!work_id.is_empty()).then_some(work_id),
                                );
                            }
                            let p = theme::palette(ui);
                            ui.label(design::semibold(app.label(person), theme::BODY_TEXT).color(p.text));
                            ui.weak(role);
                            if ui.link("Open choice ↗").on_hover_text(address.as_ref()).clicked() {
                                open = Some(address.into_owned());
                            }
                        });
                    }
                }
                Some(_) => { ui.weak("The issuing and checking choices could not be linked."); }
            }
            if ui.small_button("Observation record ↗").on_hover_text(&reference).clicked() {
                open = Some(reference);
            }
        });
    open
}

fn scoped_purpose_markdown(ui: &mut Ui, text: &str) {
    ui.scope(|ui| {
        ui.style_mut().text_styles.insert(
            egui::TextStyle::Body,
            egui::FontId::proportional(13.0_f32),
        );
        ui.style_mut().text_styles.insert(
            egui::TextStyle::Monospace,
            egui::FontId::monospace(12.0_f32),
        );
        document::message_markdown(ui, text);
    });
}

fn observed(check: &Value) -> (String, Color32) {
    let (status, passed) = super::super::widgets::classify_receiving_check(check);
    (
        status,
        if passed {
            theme::GREEN
        } else {
            widgets::PEER_CONCERN_COLOR
        },
    )
}

fn prior_file_checks(ui: &mut Ui, app: &App, package: &Package) -> Option<String> {
    use ai_personas::neural::activity_sources::{prior_checks, PriorChecks};
    let mut open = None;
    egui::CollapsingHeader::new("Earlier receiving runs")
        .id_salt(("prior-file-checks", &package.reference))
        .show(ui, |ui| {
            let subject = ui.make_persistent_id(("prior-check-scope", &app.root, &package.reference));
            let mut file = ui.data(|d| d.get_temp::<String>(subject)).unwrap_or_default();
            let mut file_changed = false;
            let selected = package.by_reference.get(&file).map(|&i| package.files[i].path.as_str());
            ui.small("What traveled in an earlier handoff?");
            egui::ComboBox::from_id_salt(subject)
                .selected_text(selected.unwrap_or("Complete set of issued files"))
                .width(ui.available_width()).truncate().show_ui(ui, |ui| {
                    ui.set_max_width(ui.available_width());
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                    let mut all_resp =
                        ui.selectable_label(file.is_empty(), "Complete set of issued files");
                    if all_resp.clicked() && !file.is_empty() {
                        file.clear();
                        all_resp.mark_changed();
                        file_changed = true;
                    }
                    for f in &package.files {
                        let mut resp = ui.selectable_label(file == f.reference, &f.path);
                        if resp.clicked() && file != f.reference {
                            file.clone_from(&f.reference);
                            resp.mark_changed();
                            file_changed = true;
                        }
                        resp.on_hover_text(&f.reference);
                    }
                }).response.on_hover_text(selected.unwrap_or("Use the complete set of exact issued revisions at their original paths"));
            let page_id = subject.with(("page", &file));
            if file_changed {
                ui.data_mut(|d| { d.insert_temp(subject, file.clone()); d.remove::<usize>(page_id); });
            }
            let mut page = ui.data(|d| d.get_temp::<usize>(page_id)).unwrap_or_default();
            let cache_id = egui::Id::new("receiving-prior-checks-bounded-cache");
            let cache: PriorCheckCacheHandle = ui.data_mut(|d| {
                Arc::clone(d.get_temp_mut_or_insert_with(cache_id, || {
                    Arc::new(Mutex::new(BoundedWorkspaceCache::default()))
                }))
            });
            let lookup = (package.reference.as_str(), file.as_str(), page);
            let (slot, spawn_job): (Option<Linked>, Option<(Linked, InFlightGuard)>) = {
                let mut guard = cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(existing) = guard.get(&app.root, &lookup as &dyn PriorCheckLookup) {
                    (Some(existing), None)
                } else if let Some(in_flight) = InFlightGuard::try_acquire(ui.ctx()) {
                    let cell: Linked = Arc::new(OnceLock::new());
                    let key = PriorCheckKey {
                        delivery: package.reference.clone(),
                        file: file.clone(),
                        page,
                    };
                    guard.insert(
                        &app.root,
                        key,
                        LINKED_CACHE_MAX,
                        Arc::clone(&cell),
                    );
                    (Some(Arc::clone(&cell)), Some((cell, in_flight)))
                } else {
                    (None, None)
                }
            };
            if let Some((reader, in_flight)) = spawn_job {
                let root = app.root.clone();
                let query = PriorChecks {
                    delivery: package.reference.clone(),
                    file: (!file.is_empty()).then(|| file.clone()),
                    offset: page * CHECKS_PER_PAGE,
                    page_size: CHECKS_PER_PAGE,
                };
                if std::thread::Builder::new()
                    .spawn(move || {
                        let _in_flight = in_flight;
                        let r = data::open(&root).and_then(|db| prior_checks(&db, None, &query));
                        let _ = reader.set(r.map_err(|e| e.to_string()));
                    })
                    .is_err()
                {
                    if let Some(cell) = &slot {
                        let _ = cell
                            .set(Err("Unable to start earlier runs reader.".into()));
                    }
                }
            }
            let Some(result) = slot.as_ref().and_then(|cell| cell.get()) else {
                let p = theme::palette(ui);
                design::inline_calm_spinner(ui, 14.0, p.accent);
                return;
            };
            let report = match result {
                Ok(r) => r,
                Err(e) => {
                    ui.weak(e);
                    if ui.small_button("Retry earlier runs").clicked() {
                        let mut guard = cache
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let lookup = (package.reference.as_str(), file.as_str(), page);
                        guard.remove(&app.root, &lookup as &dyn PriorCheckLookup);
                        ui.ctx().request_repaint();
                    }
                    return;
                }
            };
            let count = report["total"].as_u64().unwrap_or_default() as usize;
            if count == 0 {
                ui.weak(if file.is_empty() { "No earlier full-edition run on this file set." } else { "No earlier receiving run staged this exact file revision." });
                return;
            }
            ui.weak(if file.is_empty() { "These exact files were staged together. The earlier edition had its own instructions." }
                else { "This file revision was staged in an earlier run; accompanying files and instructions may differ." });
            let p = theme::palette(ui);
            let rows = report["items"].as_array().map(Vec::as_slice).unwrap_or_default();
            for (idx, row) in rows.iter().enumerate() {
                ui.add_space(4.0_f32);
                ui.push_id(("prior-check-row", page, idx), |ui| {
                    let (label, tint) = observed(row);
                    let card_resp = egui::Frame::new()
                        .fill(p.field)
                        .stroke(Stroke::new(0.75_f32, p.border))
                        .corner_radius(5)
                        .inner_margin(egui::Margin {
                            left: 11,
                            right: 8,
                            top: 6,
                            bottom: 6,
                        })
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            if let Some(path) = row["staged_file"]["path"].as_str() {
                                let slip = row["dispatch"].as_u64().map_or_else(
                                    || "Full earlier edition".to_owned(),
                                    |n| format!("Earlier dispatch #{n}"),
                                );
                                ui.small(format!(
                                    "{slip} · {} staged",
                                    counted(
                                        row["files_staged"].as_u64().unwrap_or_default(),
                                        "file",
                                        "files"
                                    )
                                ));
                                ui.add(
                                    egui::Label::new(format!("Earlier staging path: {path}"))
                                        .wrap()
                                        .selectable(true),
                                );
                            }
                            let who = s(row, "checker");
                            ui.horizontal_wrapped(|ui| {
                                let (av, _) = ui.allocate_exact_size(
                                    egui::vec2(20.0_f32, 20.0_f32),
                                    egui::Sense::hover(),
                                );
                                if who.starts_with("operator:") {
                                    theme::paint_icon(
                                        ui.painter(),
                                        av.shrink(2.0_f32),
                                        Icon::People,
                                        p.muted,
                                    );
                                } else {
                                    let work_id = s(&package.body, "work");
                                    app.paint_persona_sigil(
                                        ui,
                                        av,
                                        who,
                                        (!work_id.is_empty()).then_some(work_id),
                                    );
                                }
                                ui.label(
                                    design::semibold(app.label(who), theme::BODY_TEXT).color(p.text),
                                );
                                status_pill(ui, &label, tint, "Observed status of this earlier run");
                                if ui.link("Checking choice ↗").clicked() {
                                    open = Some(s(row, "checking_choice").to_owned());
                                }
                                if ui.link("Observation ↗").clicked() {
                                    open = Some(s(row, "observation").to_owned());
                                }
                            });
                            let purpose = s(row, "purpose");
                            if !purpose.is_empty() {
                                scoped_purpose_markdown(ui, purpose);
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.weak(format!("Original issue · {}", app.label(s(row, "issuer"))));
                                if ui
                                    .link(s(row, "title"))
                                    .on_hover_text(s(row, "earlier_edition"))
                                    .clicked()
                                {
                                    open = Some(s(row, "earlier_edition").to_owned());
                                }
                            });
                        })
                        .response;
                    paint_left_stripe(ui, card_resp.rect, 2.5_f32, 3.0_f32, 4.0_f32, p.ink(tint));
                });
            }
            widgets::pager(ui, &mut page, count, CHECKS_PER_PAGE, "earlier runs");
            ui.data_mut(|d| d.insert_temp(page_id, page));
        });
    open
}

impl App {
    pub(super) fn receiving_checks(&mut self, ui: &mut Ui, package: &Package) {
        let events = self.home_index.receiving_checks(&package.reference);
        let mut page = self.delivery_desk.check_page;
        let mut inspect = None;
        let mut record = None;
        let mut activity = None;
        ui.add_space(8.0_f32);
        panel(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let p = theme::palette(ui);
            ui.horizontal_wrapped(|ui| {
                theme::glyph(ui, Icon::Activity, p.ink(TEAL));
                heading(ui, "Receiving checks");
                if !events.is_empty() {
                    ui.weak(format!(
                        "{} on this edition",
                        counted(events.len() as u64, "run", "runs")
                    ));
                }
            });
            if events.is_empty() {
                ui.add_space(2.0_f32);
                ui.weak("No receiving checks recorded for this edition yet.");
            } else {
                let max_page = events.len().saturating_sub(1) / CHECKS_PER_PAGE;
                page = page.min(max_page);
                let start = page * CHECKS_PER_PAGE;
                let end = (start + CHECKS_PER_PAGE).min(events.len());
                ui.add_space(4.0_f32);
                for offset in start..end {
                    let seq = events[events.len() - 1 - offset];
                    ui.push_id(("receiving-check-card", seq), |ui| {
                        let Ok(index) = self
                            .events
                            .binary_search_by_key(&seq, |e| e["event"].as_i64().unwrap_or(0))
                        else {
                            ui.weak(
                                "This receiving check event is not loaded in the current workspace view.",
                            );
                            return;
                        };
                        let event = &self.events[index];
                        let check = &event["body"];
                        let who = s(event, "actor");
                        let name = self.label(who);
                        let slip = check["dispatch"]
                            .as_u64()
                            .and_then(|n| n.checked_sub(1))
                            .and_then(|i| package.body["dispatches"].get(i as usize));
                        let receipt_meta = cached_receipt_meta(ui, &self.root, s(check, "receipt"));
                        let (_, passed) =
                            super::super::widgets::classify_receiving_check(check);
                        let stripe_col = p.ink(if passed {
                            theme::GREEN
                        } else {
                            widgets::PEER_CONCERN_COLOR
                        });
                        let card_resp = egui::Frame::new()
                            .fill(p.field)
                            .stroke(Stroke::new(0.8_f32, p.border))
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
                                    let (av, _) = ui.allocate_exact_size(
                                        egui::vec2(22.0_f32, 22.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    if who.starts_with("operator:") {
                                        theme::paint_icon(
                                            ui.painter(),
                                            av.shrink(2.0_f32),
                                            Icon::People,
                                            p.muted,
                                        );
                                    } else {
                                        let work_id = s(&package.body, "work");
                                        self.paint_persona_sigil(
                                            ui,
                                            av,
                                            who,
                                            (!work_id.is_empty()).then_some(work_id),
                                        );
                                    }
                                    ui.label(
                                        design::semibold(name, theme::BODY_TEXT).color(p.text),
                                    );
                                    let scope = slip.map_or("Full delivery", |s| {
                                        s["recipient"].as_str().unwrap_or("Dispatch")
                                    });
                                    ui.label(format!("→ {scope}"));
                                    ui.weak(RichText::new(short_utc(s(event, "created_utc"))).small())
                                        .on_hover_text(s(event, "created_utc"));
                                });
                                ui.add_space(3.0_f32);
                                receipt_status_bar(
                                    ui,
                                    check,
                                    receipt_meta
                                        .as_ref()
                                        .and_then(|cell| cell.get())
                                        .and_then(Option::as_ref),
                                );
                                ui.add_space(2.0_f32);
                                let purpose = s(check, "purpose");
                                if !purpose.is_empty() {
                                    scoped_purpose_markdown(ui, purpose);
                                }
                                ui.horizontal_wrapped(|ui| {
                                    let count = check["files_staged"].as_u64().unwrap_or(0);
                                    ui.small(format!(
                                        "{} staged",
                                        counted(count, "file", "files"),
                                    ));
                                    match s(check, "receiving_environment") {
                                        "receiving_launcher" => {
                                            ui.small("· Receiving toolchain").on_hover_text(
                                                "A receiving launcher was selected. Inspect the run for its identity and result.",
                                            );
                                        }
                                        "local_toolchain" => {
                                            ui.small("· Local toolchain").on_hover_text(
                                                "Fresh files with the ordinary local toolchain.",
                                            );
                                        }
                                        _ => {}
                                    }
                                    if ui
                                        .add_enabled(!self.busy, egui::Link::new("Inspect run"))
                                        .on_hover_text(
                                            "Open the command, staged files, output and diagnostics",
                                        )
                                        .clicked()
                                    {
                                        inspect = check["receipt"].as_str().map(str::to_owned);
                                    }
                                    if let Some(work) = check["checking_work"]
                                        .as_str()
                                        .filter(|w| *w != s(&package.body, "work"))
                                    {
                                        if ui
                                            .link("Receiving activity ↗")
                                            .on_hover_text(self.work_name(work))
                                            .clicked()
                                        {
                                            activity = Some(work.to_owned());
                                        }
                                    }
                                });
                                if let Some(link) = issue_and_check(ui, self, package, seq, who) {
                                    record = Some(link);
                                }
                                if let Some(error) = check["error"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|e| !e.is_empty())
                                {
                                    ui.colored_label(p.ink(theme::ACCENT), error);
                                }
                            })
                            .response;
                        paint_left_stripe(ui, card_resp.rect, 2.5_f32, 3.0_f32, 5.0_f32, stripe_col);
                    });
                    if offset + 1 < end {
                        ui.add_space(5.0_f32);
                    }
                }
                widgets::pager(ui, &mut page, events.len(), CHECKS_PER_PAGE, "checks");
                ui.add_space(4.0_f32);
                ui.separator();
            }
            ui.add_space(4.0_f32);
            if let Some(prior_ref) = prior_file_checks(ui, self, package) {
                record = Some(prior_ref);
            }
        });
        self.delivery_desk.check_page = page;
        if let Some(reference) = inspect {
            let command = self.command_bench.locate(reference);
            self.command(ui.ctx(), command);
        } else if let Some(reference) = record {
            if reference.starts_with("delivery:") { self.open_issued_package(ui.ctx(), &reference); }
            else { self.open_choice_or_record(ui.ctx(), reference); }
        } else if let Some(work) = activity {
            self.open_home_activity(&work);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn try_acquire_slot_enforces_cap_and_releases() {
        let counter = AtomicUsize::new(0);
        for _ in 0..MAX_IN_FLIGHT_RECEIVING {
            assert!(try_acquire_slot(&counter, MAX_IN_FLIGHT_RECEIVING));
        }
        assert_eq!(counter.load(Ordering::Acquire), MAX_IN_FLIGHT_RECEIVING);
        assert!(!try_acquire_slot(&counter, MAX_IN_FLIGHT_RECEIVING));

        counter.fetch_sub(1, Ordering::AcqRel);
        assert!(try_acquire_slot(&counter, MAX_IN_FLIGHT_RECEIVING));
        assert!(!try_acquire_slot(&counter, MAX_IN_FLIGHT_RECEIVING));
    }

    #[test]
    fn try_acquire_slot_concurrent_never_exceeds_cap() {
        let counter = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let threads = 12;
        let rounds_per_thread = 40;
        let barrier = Arc::new(Barrier::new(threads));

        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let counter = Arc::clone(&counter);
            let peak = Arc::clone(&peak);
            let completed = Arc::clone(&completed);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let mut done = 0usize;
                while done < rounds_per_thread {
                    if try_acquire_slot(&counter, MAX_IN_FLIGHT_RECEIVING) {
                        let cur = counter.load(Ordering::Acquire);
                        peak.fetch_max(cur, Ordering::AcqRel);
                        std::thread::yield_now();
                        counter.fetch_sub(1, Ordering::AcqRel);
                        done += 1;
                    } else {
                        std::thread::yield_now();
                    }
                }
                completed.fetch_add(done, Ordering::AcqRel);
            }));
        }
        for handle in handles {
            handle.join().expect("worker thread joined");
        }
        assert_eq!(counter.load(Ordering::Acquire), 0);
        assert!(peak.load(Ordering::Acquire) <= MAX_IN_FLIGHT_RECEIVING);
        assert_eq!(completed.load(Ordering::Acquire), threads * rounds_per_thread);
    }
}
