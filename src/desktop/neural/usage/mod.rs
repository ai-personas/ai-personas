//! Usage and workspace storage telemetry panel.
//!
//! Coordinates two-phase background SQLite telemetry loading, an asynchronous
//! file-stamp probe (`StampProbe`) so the UI thread never blocks on `stat()`,
//! LRU report caching, and persona display-index caching (`PersonaIndexCache`).

mod calls;
mod loader;
mod stats;
mod storage;
mod view;

use super::{card, counted, data, design, number, theme};
use calls::CallFilterCache;
use eframe::egui::{self, RichText, Stroke, Ui};
use loader::{load_activity_2phase, load_storage_2phase, tune_read_connection};
use serde_json::Value;
use stats::{
    build_persona_index, personas_fingerprint, read_file_stamp, root_fingerprint,
    status_fingerprint, ActivityStats, CacheStamp, FileStamp, PersonaIndex,
};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
        Arc,
    },
    time::{Duration, Instant},
};
use storage::storage_view;
use view::{activity_view, draw_activity_picker, pill, ActivityViewCtx, ActivityViewState};

const MAX_CACHED_REPORTS: usize = 16;
const STAMP_RECHECK_INTERVAL: Duration = Duration::from_millis(500);

enum UsageProgress {
    FileStamp(PathBuf, FileStamp),
    Phase1(Arc<Value>, Option<Arc<ActivityStats>>),
    Complete(Arc<Value>, Option<Arc<ActivityStats>>),
    Error(String),
}

struct StampProbe {
    req_tx: Sender<(u64, PathBuf, FileStamp, egui::Context)>,
    res_rx: Receiver<(u64, PathBuf, FileStamp)>,
    in_flight: bool,
}

impl StampProbe {
    fn spawn() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<(u64, PathBuf, FileStamp, egui::Context)>();
        let (res_tx, res_rx) = mpsc::channel::<(u64, PathBuf, FileStamp)>();
        std::thread::spawn(move || {
            while let Ok((generation, root, expected, ctx)) = req_rx.recv() {
                let fresh = read_file_stamp(&root);
                if res_tx.send((generation, root, fresh)).is_err() {
                    break;
                }
                if fresh != expected {
                    ctx.request_repaint();
                }
            }
        });
        Self {
            req_tx,
            res_rx,
            in_flight: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    storage: bool,
    scope: String,
    stamp: CacheStamp,
}

struct CachedReport {
    report: Arc<Value>,
    stats: Option<Arc<ActivityStats>>,
    last_used: u64,
}

#[derive(Default)]
struct PersonaIndexCache {
    valid: bool,
    personas_hash: u64,
    index: PersonaIndex,
}

impl PersonaIndexCache {
    fn refresh(&mut self, status: &Value) {
        let hash = personas_fingerprint(status);
        if self.valid && self.personas_hash == hash {
            return;
        }
        self.personas_hash = hash;
        self.valid = true;
        self.index = build_persona_index(status);
    }
}

fn drop_large_report_off_thread(report: Option<Arc<Value>>) {
    if let Some(r) = report {
        if Arc::strong_count(&r) == 1
            && r["calls"].as_array().is_some_and(|calls| calls.len() > 500)
        {
            std::thread::spawn(move || drop(r));
        }
    }
}

pub(super) struct Panel {
    storage: bool,
    gaps_only: bool,
    selected_call: Option<String>,
    scope: Option<String>,
    active_key: Option<CacheKey>,
    active_cancel: Option<Arc<AtomicBool>>,
    pending: Option<Receiver<UsageProgress>>,
    verifying: bool,
    report: Option<Arc<Value>>,
    stats: Option<Arc<ActivityStats>>,
    error: Option<String>,
    cache: HashMap<CacheKey, CachedReport>,
    cache_tick: u64,
    last_stamp_root: PathBuf,
    last_root_hash: u64,
    last_stamp_assessments: usize,
    last_status_hash: u64,
    last_file_stamp: FileStamp,
    last_stamp_check: Option<Instant>,
    known_file_stamps: HashMap<PathBuf, FileStamp>,
    stamp_generation: u64,
    stamp_probe: Option<StampProbe>,
    call_filter: String,
    filter_cache: CallFilterCache,
    persona_cache: PersonaIndexCache,
}

impl Drop for Panel {
    fn drop(&mut self) {
        if let Some(flag) = self.active_cancel.take() {
            flag.store(true, Ordering::Release);
        }
    }
}

impl Default for Panel {
    fn default() -> Self {
        Self {
            storage: false,
            gaps_only: false,
            selected_call: None,
            scope: None,
            active_key: None,
            active_cancel: None,
            pending: None,
            verifying: false,
            report: None,
            stats: None,
            error: None,
            cache: HashMap::new(),
            cache_tick: 0,
            last_stamp_root: PathBuf::new(),
            last_root_hash: 0,
            last_stamp_assessments: 0,
            last_status_hash: 0,
            last_file_stamp: FileStamp::default(),
            last_stamp_check: None,
            known_file_stamps: HashMap::new(),
            stamp_generation: 0,
            stamp_probe: None,
            call_filter: String::new(),
            filter_cache: CallFilterCache::default(),
            persona_cache: PersonaIndexCache::default(),
        }
    }
}

impl Panel {
    #[allow(dead_code)]
    pub(super) fn is_storage_mode(&self) -> bool {
        self.storage
    }

    fn record_file_stamp(&mut self, root: &Path, file_stamp: FileStamp) {
        if self.known_file_stamps.len() >= MAX_CACHED_REPORTS
            && !self.known_file_stamps.contains_key(root)
        {
            self.known_file_stamps.clear();
        }
        self.known_file_stamps
            .insert(root.to_path_buf(), file_stamp);
        if root == self.last_stamp_root.as_path() {
            self.last_file_stamp = file_stamp;
            self.last_stamp_check = Some(Instant::now());
        }
    }

    fn drain_stamp_probe(&mut self) {
        let mut latest: Option<(u64, PathBuf, FileStamp)> = None;
        let mut disconnected = false;
        if let Some(probe) = self.stamp_probe.as_mut() {
            loop {
                match probe.res_rx.try_recv() {
                    Ok((generation, probe_root, file_stamp)) => {
                        probe.in_flight = false;
                        latest = Some((generation, probe_root, file_stamp));
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.stamp_probe = None;
        }
        if let Some((generation, probe_root, file_stamp)) = latest {
            if generation == self.stamp_generation {
                self.record_file_stamp(&probe_root, file_stamp);
            }
        }
    }

    fn maybe_schedule_stamp_probe(&mut self, ctx: &egui::Context, root: &Path, force_stat: bool) {
        if self.pending.is_some() {
            return;
        }
        let now = Instant::now();
        let due = force_stat
            || self
                .last_stamp_check
                .is_none_or(|at| now.duration_since(at) >= STAMP_RECHECK_INTERVAL);
        if !due {
            return;
        }
        let probe = self.stamp_probe.get_or_insert_with(StampProbe::spawn);
        if probe.in_flight {
            return;
        }
        if probe
            .req_tx
            .send((
                self.stamp_generation,
                root.to_path_buf(),
                self.last_file_stamp,
                ctx.clone(),
            ))
            .is_ok()
        {
            probe.in_flight = true;
            self.last_stamp_check = Some(now);
        } else {
            self.stamp_probe = None;
        }
    }

    fn current_stamp(
        &mut self,
        root: &Path,
        status: &Value,
        workspace_assessments: usize,
    ) -> (CacheStamp, bool) {
        let root_changed = self.last_stamp_root.as_path() != root;
        if root_changed {
            self.last_stamp_root = root.to_path_buf();
            self.last_root_hash = root_fingerprint(root);
            self.stamp_generation = self.stamp_generation.wrapping_add(1);
            self.last_file_stamp = self
                .known_file_stamps
                .get(root)
                .copied()
                .unwrap_or_default();
            self.last_stamp_check = None;
        }
        let status_hash = status_fingerprint(self.last_root_hash, status, workspace_assessments);
        let status_changed = root_changed
            || self.last_stamp_assessments != workspace_assessments
            || status_hash != self.last_status_hash;
        self.last_stamp_assessments = workspace_assessments;
        self.last_status_hash = status_hash;
        let stamp = CacheStamp {
            status_hash,
            file: self.last_file_stamp,
        };
        (stamp, status_changed)
    }

    fn insert_cache(&mut self, key: CacheKey, report: Arc<Value>, stats: Option<Arc<ActivityStats>>) {
        if !self.cache.contains_key(&key) && self.cache.len() >= MAX_CACHED_REPORTS {
            if let Some(evict_key) = self
                .cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            {
                if let Some(evicted) = self.cache.remove(&evict_key) {
                    drop_large_report_off_thread(Some(evicted.report));
                }
            }
        }
        self.cache_tick = self.cache_tick.wrapping_add(1);
        if let Some(prev) = self.cache.insert(
            key,
            CachedReport {
                report,
                stats,
                last_used: self.cache_tick,
            },
        ) {
            drop_large_report_off_thread(Some(prev.report));
        }
    }

    fn drain_pending(&mut self) {
        let Some(receiver) = self.pending.take() else {
            return;
        };
        let mut keep_open = true;
        let mut latest_file_stamp: Option<(PathBuf, FileStamp)> = None;
        let mut latest_phase1: Option<(Arc<Value>, Option<Arc<ActivityStats>>)> = None;
        let mut latest_complete: Option<(Arc<Value>, Option<Arc<ActivityStats>>)> = None;
        let mut latest_error: Option<String> = None;
        loop {
            match receiver.try_recv() {
                Ok(UsageProgress::FileStamp(loaded_root, file_stamp)) => {
                    latest_file_stamp = Some((loaded_root, file_stamp));
                }
                Ok(UsageProgress::Phase1(report, stats)) => {
                    latest_phase1 = Some((report, stats));
                }
                Ok(UsageProgress::Complete(report, stats)) => {
                    latest_complete = Some((report, stats));
                    keep_open = false;
                    break;
                }
                Ok(UsageProgress::Error(reason)) => {
                    latest_error = Some(reason);
                    keep_open = false;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if latest_phase1.is_none()
                        && latest_complete.is_none()
                        && self.report.is_none()
                        && self.error.is_none()
                    {
                        latest_error = Some("Measurement worker closed".to_owned());
                    }
                    self.verifying = false;
                    keep_open = false;
                    break;
                }
            }
        }
        if let Some((loaded_root, file_stamp)) = latest_file_stamp {
            self.record_file_stamp(&loaded_root, file_stamp);
            if loaded_root == self.last_stamp_root {
                if let Some(active_key) = self.active_key.as_mut() {
                    active_key.stamp.file = file_stamp;
                }
            }
        }
        if let Some((report, stats)) = latest_complete {
            let prev = self.report.replace(Arc::clone(&report));
            drop_large_report_off_thread(prev);
            self.stats = stats.clone();
            self.error = None;
            self.verifying = false;
            if let Some(active_key) = self.active_key.clone() {
                self.insert_cache(active_key, report, stats);
            }
        } else if let Some((report, stats)) = latest_phase1 {
            let is_partial = stats
                .as_deref()
                .is_some_and(|st| st.loaded_calls < st.call_count);
            let keep_existing_full = is_partial
                && self.stats.as_deref().is_some_and(|cur| {
                    cur.loaded_calls >= cur.call_count && cur.loaded_calls > 0
                });
            if !keep_existing_full {
                let prev = self.report.replace(report);
                drop_large_report_off_thread(prev);
                self.stats = stats;
            }
            self.error = None;
            self.verifying = keep_open;
        } else if let Some(reason) = latest_error {
            self.error = Some(reason);
            self.verifying = false;
        }
        if keep_open {
            self.pending = Some(receiver);
        }
    }

    fn cancel_active_scan(&mut self) {
        if let Some(flag) = self.active_cancel.take() {
            flag.store(true, Ordering::Release);
        }
    }

    fn load(&mut self, ctx: &egui::Context, root: &Path, work: &str, preserve_report: bool) {
        self.cancel_active_scan();
        self.stamp_generation = self.stamp_generation.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Some(Arc::clone(&cancel));
        let root = root.to_owned();
        let work = work.to_owned();
        let storage = self.storage;
        let ctx = ctx.clone();
        let (sender, receiver) = mpsc::channel();
        self.pending = Some(receiver);
        if !preserve_report {
            let prev = self.report.take();
            drop_large_report_off_thread(prev);
            self.stats = None;
        }
        self.verifying = true;
        self.error = None;
        std::thread::spawn(move || {
            let file_stamp = read_file_stamp(&root);
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let _ = sender.send(UsageProgress::FileStamp(root.clone(), file_stamp));
            let outcome = match data::open(&root) {
                Ok(db) => {
                    tune_read_connection(&db);
                    if storage {
                        load_storage_2phase(&db, &root, &sender, &ctx, &cancel)
                    } else {
                        load_activity_2phase(&db, &work, &sender, &ctx, &cancel)
                    }
                }
                Err(e) => Err(e.to_string()),
            };
            if let Err(reason) = outcome {
                if !cancel.load(Ordering::Acquire)
                    && sender.send(UsageProgress::Error(reason)).is_ok()
                {
                    ctx.request_repaint();
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        root: &Path,
        work: &mut String,
        activities: &[(String, String)],
        status: &Value,
        sigils: &BTreeMap<String, design::PersonaSigilSpec>,
        workspace_assessments: usize,
    ) -> Option<String> {
        self.drain_stamp_probe();
        self.drain_pending();
        let row_w = ui.available_width();
        let mode_tabs = [
            (false, "Selected activity", None),
            (true, "Workspace storage", None),
        ];
        let show_inline_picker = !self.storage && activities.len() > 1 && row_w >= 680.0_f32;
        let verifying_badge: Option<(String, String)> = if self.verifying && self.report.is_some() {
            if !self.storage {
                if let Some(st) = self.stats.as_deref() {
                    if st.loaded_calls < st.call_count {
                        Some((
                            format!(
                                "Showing newest {} of {} · Loading full history…",
                                number(st.loaded_calls),
                                number(st.call_count),
                            ),
                            format!(
                                "Live telemetry from the newest {} of {}; full history and verification are loading in the background.",
                                number(st.loaded_calls),
                                counted(st.call_count, "call", "calls"),
                            ),
                        ))
                    } else {
                        Some((
                            "Verifying details…".to_owned(),
                            "Primary telemetry is live; background verification is completing."
                                .to_owned(),
                        ))
                    }
                } else {
                    Some((
                        "Verifying details…".to_owned(),
                        "Primary telemetry is live; background verification is completing."
                            .to_owned(),
                    ))
                }
            } else {
                Some((
                    "Verifying details…".to_owned(),
                    "Primary storage stats are live; object store scan is completing.".to_owned(),
                ))
            }
        } else {
            None
        };
        let badge_is_wide = verifying_badge
            .as_ref()
            .is_some_and(|(label, _)| label.len() > 24);
        let inline_badge = verifying_badge.is_some()
            && (!badge_is_wide
                || (!show_inline_picker && row_w >= 760.0_f32)
                || row_w >= 1020.0_f32);
        let refresh = crate::desktop::llm_tracker::ui::take_audit_refresh_request(ui.ctx());
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let p = theme::palette(ui);
                if inline_badge {
                    if let Some((badge_text, badge_tip)) = &verifying_badge {
                        pill(ui, badge_text, p.muted, 0.0_f32).on_hover_text(badge_tip);
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    design::segmented_tabs(
                        ui,
                        "usage-mode-tabs",
                        &mut self.storage,
                        &mode_tabs,
                        None,
                    );
                    if show_inline_picker {
                        ui.add_space(6.0_f32);
                        let picker_w =
                            (ui.available_width() - 8.0_f32).clamp(160.0_f32, 340.0_f32);
                        draw_activity_picker(ui, work, activities, picker_w, true);
                    }
                });
            });
        });
        let show_sub_picker = !self.storage && activities.len() > 1 && !show_inline_picker;
        let show_sub_badge = !inline_badge && verifying_badge.is_some();
        if show_sub_picker || show_sub_badge {
            ui.add_space(4.0_f32);
            let p = theme::palette(ui);
            ui.horizontal_wrapped(|ui| {
                if show_sub_picker {
                    let picker_w = row_w.clamp(160.0_f32, 360.0_f32);
                    draw_activity_picker(ui, work, activities, picker_w, false);
                }
                if let Some((badge_text, badge_tip)) = &verifying_badge {
                    if show_sub_badge {
                        pill(ui, badge_text, p.muted, 0.0_f32).on_hover_text(badge_tip);
                    }
                }
            });
        }
        ui.add_space(6.0_f32);
        design::divider_h(ui);
        if !self.storage && work.is_empty() {
            self.cancel_active_scan();
            self.scope = None;
            self.active_key = None;
            self.pending = None;
            self.verifying = false;
            let prev = self.report.take();
            drop_large_report_off_thread(prev);
            self.stats = None;
            self.error = None;
            let p = theme::palette(ui);
            ui.add_space(10.0_f32);
            card(ui)
                .corner_radius(8)
                .stroke(Stroke::new(1.0_f32, p.border))
                .inner_margin(egui::Margin::symmetric(16, 14))
                .show(ui, |ui| {
                    let inner_w = (ui.available_width() - 2.0_f32).max(0.0_f32);
                    ui.set_min_width(inner_w);
                    ui.set_max_width(inner_w);
                    if activities.is_empty() {
                        ui.label(design::semibold("No activity usage yet", 15.0_f32).color(p.text));
                        ui.add_space(4.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "No activities yet — start a task or conversation to inspect token usage and prompt cache efficiency.",
                                )
                                .color(p.muted),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Switch to Workspace storage above to inspect retained database and file bytes.",
                                )
                                .small()
                                .color(p.muted),
                            )
                            .wrap(),
                        );
                    } else {
                        ui.label(design::semibold("No activity selected", 15.0_f32).color(p.text));
                        ui.add_space(4.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Select an activity to inspect token usage, prompt cache efficiency, and call receipts.",
                                )
                                .color(p.muted),
                            )
                            .wrap(),
                        );
                    }
                });
            return None;
        }
        let scope = if self.storage {
            String::from("workspace storage")
        } else {
            work.clone()
        };
        let same_scope = self.scope.as_ref() == Some(&scope)
            && self
                .active_key
                .as_ref()
                .is_some_and(|k| k.storage == self.storage);
        let (stamp, status_changed) = self.current_stamp(root, status, workspace_assessments);
        let key = CacheKey {
            storage: self.storage,
            scope: scope.clone(),
            stamp,
        };
        if self.active_key.as_ref() != Some(&key) || refresh {
            if !same_scope {
                self.selected_call = None;
                self.gaps_only = false;
                self.call_filter.clear();
            }
            self.scope = Some(scope);
            self.active_key = Some(key.clone());
            let cached = if !refresh {
                self.cache.get_mut(&key).map(|entry| {
                    self.cache_tick = self.cache_tick.wrapping_add(1);
                    entry.last_used = self.cache_tick;
                    (Arc::clone(&entry.report), entry.stats.clone())
                })
            } else {
                None
            };
            if let Some((report, stats)) = cached {
                self.cancel_active_scan();
                self.pending = None;
                self.verifying = false;
                self.error = None;
                self.report = Some(report);
                self.stats = stats;
            } else {
                let preserve_report = same_scope && self.report.is_some();
                self.load(ui.ctx(), root, work, preserve_report);
            }
        }
        self.maybe_schedule_stamp_probe(ui.ctx(), root, !same_scope || status_changed || refresh);
        if self.report.is_none() && self.pending.is_some() {
            ui.add_space(10.0_f32);
            design::state_card(
                ui,
                design::StateKind::Loading,
                if self.storage {
                    "Measuring workspace storage…"
                } else {
                    "Computing usage telemetry…"
                },
                if self.storage {
                    "Scanning database size, artifact files, and retained workspace bytes."
                } else {
                    "Aggregating verified provider calls, token counts, and prompt cache hits."
                },
                |_| {},
            );
            return None;
        }
        if let Some(reason) = &self.error {
            ui.colored_label(theme::palette(ui).ink(theme::ACCENT), reason);
        }
        let report = self.report.as_ref().map(Arc::clone)?;
        if !self.storage {
            self.persona_cache.refresh(status);
        }
        let stats = if !self.storage {
            self.stats.as_ref().map(Arc::clone)
        } else {
            None
        };
        let verifying = self.verifying;
        let report_ptr = Arc::as_ptr(&report) as usize;
        let mut open = None;
        egui::ScrollArea::vertical()
            .id_salt(("neural-usage", &self.scope))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 0,
                        right: 8,
                        top: 0,
                        bottom: 0,
                    })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add_space(7.0_f32);
                        if self.storage {
                            storage_view(ui, &report, verifying)
                        } else if let Some(stats) = stats.as_deref() {
                            let view_ctx = ActivityViewCtx {
                                work: work.as_str(),
                                report: &report,
                                report_ptr,
                                stats,
                                verifying,
                                personas: &self.persona_cache.index,
                                sigils,
                                workspace_assessments,
                            };
                            let mut view_state = ActivityViewState {
                                selected_call: &mut self.selected_call,
                                gaps_only: &mut self.gaps_only,
                                call_filter: &mut self.call_filter,
                                filter_cache: &mut self.filter_cache,
                            };
                            open = activity_view(ui, &view_ctx, &mut view_state);
                        }
                    });
            });
        open
    }
}
