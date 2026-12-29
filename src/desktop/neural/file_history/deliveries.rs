use super::*;
use std::collections::{HashMap, VecDeque};

const PACKAGES: usize = 4;
const MAX_CACHED_USES: usize = 64;

#[derive(Clone)]
struct CachedUses {
    issue: (usize, String),
    offset: usize,
    result: Result<Arc<Value>, String>,
}

type PendingUsesRx = (u64, mpsc::Receiver<(u64, Result<Value, String>)>);

#[derive(Default)]
pub(super) struct Uses {
    pending_subject: String,
    pending_issue: (usize, String),
    pending_offset: usize,
    serial: u64,
    pending: Option<PendingUsesRx>,
    cache: HashMap<String, CachedUses>,
    cache_order: VecDeque<String>,
}

impl Uses {
    fn get_cached(&mut self, reference: &str) -> Option<CachedUses> {
        let entry = self.cache.get(reference).cloned()?;
        if self.cache_order.back().map(String::as_str) != Some(reference) {
            if let Some(pos) = self
                .cache_order
                .iter()
                .position(|k| k.as_str() == reference)
            {
                if let Some(key) = self.cache_order.remove(pos) {
                    self.cache_order.push_back(key);
                }
            }
        }
        Some(entry)
    }

    fn insert_cache(&mut self, subject: String, entry: CachedUses) {
        if let Some(pos) = self
            .cache_order
            .iter()
            .position(|k| k.as_str() == subject.as_str())
        {
            self.cache_order.remove(pos);
        }
        if !self.cache.contains_key(&subject) {
            while self.cache.len() >= MAX_CACHED_USES {
                if let Some(oldest) = self.cache_order.pop_front() {
                    self.cache.remove(&oldest);
                } else {
                    self.cache.clear();
                    break;
                }
            }
        }
        self.cache_order.push_back(subject.clone());
        self.cache.insert(subject, entry);
    }

    fn remove_cache(&mut self, reference: &str) {
        self.cache.remove(reference);
        if let Some(pos) = self
            .cache_order
            .iter()
            .position(|k| k.as_str() == reference)
        {
            self.cache_order.remove(pos);
        }
    }

    fn is_pending_for(&self, reference: &str) -> bool {
        self.pending.is_some() && self.pending_subject == reference
    }

    fn poll(&mut self) {
        let Some((expected_serial, rx)) = self.pending.as_ref() else {
            return;
        };
        let expected_serial = *expected_serial;
        let received = match rx.try_recv() {
            Ok((serial, res)) => {
                self.pending = None;
                if serial != expected_serial {
                    return;
                }
                res
            }
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                Err("The delivery reader stopped.".into())
            }
        };
        let subject = std::mem::take(&mut self.pending_subject);
        if !subject.is_empty() {
            let issue = std::mem::take(&mut self.pending_issue);
            let offset = self.pending_offset;
            self.insert_cache(
                subject,
                CachedUses {
                    issue,
                    offset,
                    result: received.map(Arc::new),
                },
            );
        }
    }

    fn load(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        reference: &str,
        issue: (usize, String),
        offset: usize,
    ) {
        self.serial = self.serial.wrapping_add(1);
        let serial = self.serial;
        self.pending_subject = reference.into();
        self.pending_issue = issue;
        self.pending_offset = offset;
        let (tx, rx) = mpsc::channel();
        self.pending = Some((serial, rx));
        let root = root.to_owned();
        let reference = reference.to_owned();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = open_readonly(&root).and_then(|db| {
                ai_personas::neural::asset_history::deliveries(&db, &reference, offset, PACKAGES)
                    .map_err(|e| e.to_string())
            });
            let _ = tx.send((serial, res));
            ctx.request_repaint();
        });
    }
}

impl App {
    pub(super) fn file_deliveries(
        &mut self,
        ui: &mut Ui,
        reference: &str,
        action: &mut Option<Action>,
    ) {
        let issues = &self.home_index.deliveries;
        let newest = issues
            .first()
            .and_then(|i| self.records("deliveries").get(*i))
            .map(inbox::handle)
            .unwrap_or_default();
        let stamp = (issues.len(), newest);
        let uses = &mut self.file_history.uses;
        uses.poll();
        let cached = uses.get_cached(reference);
        let pending_here = uses.is_pending_for(reference);
        let result = cached.as_ref().map(|entry| entry.result.clone());
        let ready = !pending_here;
        let current_offset = cached.as_ref().map_or(0, |entry| entry.offset);

        let header_label = match &result {
            Some(Ok(page)) => {
                let total = page["total"].as_u64().unwrap_or(0);
                format!("Deliveries using this revision · {total}")
            }
            Some(Err(_)) => "Deliveries using this revision · unavailable".to_owned(),
            None if pending_here => "Deliveries using this revision…".to_owned(),
            None => "Deliveries using this revision".to_owned(),
        };

        let mut is_open = false;
        let mut next_offset: Option<usize> = None;
        let mut retry = false;
        let p = theme::palette(ui);

        egui::CollapsingHeader::new(header_label)
            .id_salt(("file-edition-deliveries", reference))
            .default_open(true)
            .show(ui, |ui| {
                is_open = true;
                let Some(res) = result else {
                    ui.horizontal(|ui| {
                        design::inline_calm_spinner(ui, 14.0, p.accent);
                        ui.label(RichText::new("Reading issued packages…").size(12.5_f32).color(p.muted));
                    });
                    return;
                };
                let page = match res {
                    Ok(page) => page,
                    Err(reason) => {
                        design::state_card(
                            ui,
                            design::StateKind::Error,
                            "Package evidence unavailable",
                            &reason,
                            |ui| {
                                if ui
                                    .small_button("Retry packages")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    retry = true;
                                }
                            },
                        );
                        return;
                    }
                };
                let total = page["total"].as_u64().unwrap_or(0) as usize;
                if total == 0 {
                    ui.label(
                        RichText::new("No verified delivery includes this exact revision.")
                            .size(12.5_f32)
                            .color(p.muted),
                    );
                }
                for package in rows(&page) {
                    let handle = s(package, "reference");
                    let owner = s(package, "owner");
                    let work = s(package, "work");
                    egui::Frame::new()
                        .fill(p.field)
                        .stroke(Stroke::new(0.8_f32, p.hairline))
                        .corner_radius(5)
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            if ui
                                .link(design::semibold(s(package, "title"), 15.0_f32))
                                .on_hover_text(handle)
                                .clicked()
                            {
                                *action = Some(Action::Open(Target::Delivery(handle.into())));
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                if self.is_persona(owner) {
                                    let (sig_rect, _) = ui.allocate_exact_size(
                                        egui::Vec2::splat(16.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    self.paint_persona_sigil(
                                        ui,
                                        sig_rect,
                                        owner,
                                        (!work.is_empty()).then_some(work),
                                    );
                                }
                                let owner_col = if self.is_persona(owner) {
                                    p.ink_on(self.color(owner), p.field)
                                } else {
                                    p.muted
                                };
                                ui.label(
                                    RichText::new(format!("Issued by {}", self.label(owner)))
                                        .size(12.0_f32)
                                        .color(owner_col),
                                )
                                .on_hover_text(self.work_name(work));
                                if let Some(n) = package["files"].as_u64() {
                                    ui.label(
                                        RichText::new(format!("· {}", counted(n, "file", "files")))
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.muted),
                                    );
                                }
                            });
                        });
                    ui.add_space(4.0_f32);
                }
                if page["unverified"].as_u64().unwrap_or(0) > 0 {
                    ui.label(
                        RichText::new("Some package evidence could not be verified.")
                            .size(11.5_f32)
                            .color(p.ink(theme::ACCENT)),
                    );
                }
                if total > PACKAGES {
                    let offset = page["offset"].as_u64().unwrap_or(0) as usize;
                    let range_text = format!(
                        "{}–{} of {total}",
                        offset + 1,
                        (offset + PACKAGES).min(total)
                    );
                    let (prev, next) = design::editorial_pager(
                        ui,
                        &range_text,
                        ready && offset > 0,
                        ready && offset + PACKAGES < total,
                    );
                    if prev {
                        next_offset = Some(offset.saturating_sub(PACKAGES));
                    } else if next {
                        next_offset = Some(offset + PACKAGES);
                    }
                }
            });

        if retry {
            self.file_history.uses.remove_cache(reference);
            self.file_history
                .uses
                .load(ui.ctx(), &self.root, reference, stamp, current_offset);
        } else if let Some(offset) = next_offset {
            self.file_history
                .uses
                .load(ui.ctx(), &self.root, reference, stamp, offset);
        } else if is_open && !pending_here {
            match &cached {
                None => {
                    self.file_history
                        .uses
                        .load(ui.ctx(), &self.root, reference, stamp, 0);
                }
                Some(entry) if entry.issue != stamp => {
                    self.file_history.uses.load(
                        ui.ctx(),
                        &self.root,
                        reference,
                        stamp,
                        entry.offset,
                    );
                }
                Some(_) => {}
            }
        }
    }
}
