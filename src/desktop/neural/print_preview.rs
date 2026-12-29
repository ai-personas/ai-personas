//! Print the selected immutable HTML revision and inspect the resulting PDF.
use super::*;
use ai_personas::{
    document_print::{self, Resource},
    neural::{self, failure, store},
};
use rusqlite::Connection;
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

pub(super) fn is_html(path: &str, media: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let mime = media.split(';').next().unwrap_or("").trim();
    ["html", "htm", "xhtml"]
        .iter()
        .any(|value| ext.eq_ignore_ascii_case(value))
        || ["text/html", "application/xhtml+xml"]
            .iter()
            .any(|value| mime.eq_ignore_ascii_case(value))
}

#[derive(Clone)]
pub(super) struct Source {
    pub path: String,
    pub reference: String,
    pub package: Option<String>,
}

#[derive(Clone)]
pub(super) struct Document {
    pub pdf: Arc<Vec<u8>>,
    pub pages: u32,
    renderer: String,
    companions: usize,
}

fn asset(db: &Connection, reference: &str) -> neural::Result<(String, String)> {
    let file = store::exact(db, reference)?;
    if file.reference.kind != "asset" || file.reference.handle() != reference {
        return Err(failure("Select an exact file revision."));
    }
    let path = file.body["path"]
        .as_str()
        .ok_or_else(|| failure("This revision has no retained filename."))?;
    let blob = file.body["blob"]
        .as_str()
        .ok_or_else(|| failure("This revision has no retained bytes."))?;
    Ok((path.into(), blob.into()))
}

fn public_bytes(db: &Connection, digest: &str) -> neural::Result<Vec<u8>> {
    let (bytes, metadata_only) = data::preview_bytes(db, digest)?;
    if metadata_only {
        return Err(failure(
            "Provider receipt metadata cannot be used as a print file.",
        ));
    }
    Ok(bytes)
}

fn print(root: &Path, source: &Source, stopped: &AtomicBool) -> neural::Result<Document> {
    let cancelled = || stopped.load(Ordering::Relaxed);
    let db = data::open(root)?;
    let edition = source.package.as_deref().map(|r| neural::human_requests::Materials::open(&db, r)).transpose()?;
    let bytes = if let Some(edition) = &edition {
        let file = edition.read(&source.reference)?;
        if file.path != source.path { return Err(failure("The filename differs from the selected issued file.")); }
        file.bytes
    } else if let Some(blob) = source.reference.strip_prefix("object:") {
        public_bytes(&db, blob)?
    } else {
        let (path, blob) = asset(&db, &source.reference)?;
        if path != source.path { return Err(failure("The selected filename differs from its exact revision.")); }
        public_bytes(&db, &blob)?
    };
    if bytes.starts_with(b"%PDF-") {
        return Err(failure("This revision already contains a PDF. Open the file to view its pages."));
    }
    let mut resources = Vec::new();
    if let Some(edition) = &edition {
        for member in edition.members()?.iter().filter(|r| **r != source.reference) {
            if cancelled() { return Err(failure("Print preview cancelled.")); }
            let file = edition.read(member)?;
            resources.push(Resource { path: file.path, bytes: file.bytes });
        }
    }
    drop(db);
    let result = if source.package.is_some() {
        document_print::print_html_at_with_control(&bytes, &source.path, &resources, cancelled)
    } else {
        document_print::print_html_with_control(&bytes, &[], cancelled)
    }
    .map_err(failure)?;
    Ok(Document {
        pdf: Arc::new(result.pdf),
        pages: result.pages,
        renderer: result.renderer,
        companions: resources.len(),
    })
}

enum Output {
    Document(Document),
    Page(egui::ColorImage),
}

type Job = Box<dyn FnOnce() + Send>;

/// Serialize print operations across selections. Closing Studio drains the
/// cancelled queue and reaps the running renderer before the process exits.
#[derive(Default)]
pub(super) struct Worker {
    thread: Option<(mpsc::Sender<Job>, std::thread::JoinHandle<()>)>,
}

impl Worker {
    fn spawn_thread() -> (mpsc::Sender<Job>, std::thread::JoinHandle<()>) {
        let (queue, jobs) = mpsc::channel::<Job>();
        let worker = std::thread::spawn(move || {
            for job in jobs {
                job();
            }
        });
        (queue, worker)
    }

    fn send(&mut self, job: Job) -> Result<(), mpsc::SendError<Job>> {
        if self
            .thread
            .as_ref()
            .is_some_and(|(_, handle)| handle.is_finished())
        {
            if let Some((queue, handle)) = self.thread.take() {
                drop(queue);
                let _ = handle.join();
            }
        }
        let (queue, _) = self.thread.get_or_insert_with(Self::spawn_thread);
        match queue.send(job) {
            Ok(()) => Ok(()),
            Err(mpsc::SendError(job)) => {
                if let Some((old_queue, handle)) = self.thread.take() {
                    drop(old_queue);
                    let _ = handle.join();
                }
                let (fresh_queue, _) = self.thread.get_or_insert_with(Self::spawn_thread);
                fresh_queue.send(job)
            }
        }
    }

    pub(super) fn shutdown(&mut self) {
        if let Some((queue, worker)) = self.thread.take() {
            drop(queue);
            let _ = worker.join();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct JobGuard {
    tx: Option<mpsc::Sender<Result<Output, String>>>,
    ctx: egui::Context,
}

impl JobGuard {
    fn finish(mut self, result: Result<Output, String>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(result);
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        // Close the result channel before requesting a repaint so the UI thread
        // immediately observes `Disconnected` if the worker panicked while unwinding.
        self.tx.take();
        self.ctx.request_repaint();
    }
}

struct Task {
    stop: Arc<AtomicBool>,
    result: mpsc::Receiver<Result<Output, String>>,
}

impl Task {
    fn start(
        worker: &mut Worker,
        ctx: &egui::Context,
        work: impl FnOnce(&AtomicBool) -> neural::Result<Output> + Send + 'static,
    ) -> Self {
        let (tx, result) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let ctx = ctx.clone();
        let _ = worker.send(Box::new(move || {
            if !flag.load(Ordering::Relaxed) {
                let guard = JobGuard {
                    tx: Some(tx),
                    ctx,
                };
                let outcome = work(&flag).map_err(|error| error.to_string());
                guard.finish(outcome);
            }
        }));
        Self { stop, result }
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

enum State {
    Working(Task),
    Ready(egui::TextureHandle),
    Error(String),
    Cancelled,
}

pub(super) struct Preview {
    source: Source,
    on_desk: bool,
    document: Option<Document>,
    pages: pdf_pages::Pages,
    state: State,
    focus: bool,
    trigger: Option<egui::Id>,
    export: Option<u64>,
    saved_to: Option<String>,
}

impl Preview {
    fn request(&mut self, ctx: &egui::Context, root: &Path, worker: &mut Worker) {
        self.state = State::Working(if let Some(doc) = &self.document {
            let pdf = doc.pdf.clone();
            let count = doc.pages;
            let page = self.pages.page;
            let max_side = ctx.input(|input| input.max_texture_side);
            Task::start(worker, ctx, move |stop| {
                let (pixels, actual) =
                    pdf_pages::render(&pdf, page, max_side, || stop.load(Ordering::Relaxed))?;
                if actual != count {
                    return Err(failure("The PDF page count differs from the print result."));
                }
                Ok(Output::Page(pixels))
            })
        } else {
            let root = root.to_owned();
            let source = self.source.clone();
            Task::start(worker, ctx, move |stop| {
                print(&root, &source, stop).map(Output::Document)
            })
        });
        ctx.request_repaint();
    }

    fn poll(&mut self, ctx: &egui::Context, root: &Path, worker: &mut Worker) {
        let State::Working(task) = &self.state else {
            return;
        };
        match task.result.try_recv() {
            Ok(Ok(Output::Document(doc))) => {
                self.pages.count = Some(doc.pages);
                self.document = Some(doc);
                self.request(ctx, root, worker);
            }
            Ok(Ok(Output::Page(image))) => {
                self.state =
                    State::Ready(ctx.load_texture("printed-html-page", image, pdf_pages::SAMPLING));
            }
            Ok(Err(error)) => self.state = State::Error(error),
            Err(mpsc::TryRecvError::Disconnected) => {
                self.state = State::Error("The print preview worker stopped.".into())
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    pub(super) fn finish_export(&mut self, serial: u64, destination: Option<&str>) {
        if self.export == Some(serial) {
            self.focus = true;
            self.saved_to = destination.map(str::to_owned);
        }
    }

    fn show(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        exporting: bool,
        worker: &mut Worker,
    ) -> (bool, bool) {
        self.poll(ctx, root, worker);
        let popup_open_before = egui::Popup::is_any_open(ctx);
        let origin = if self.source.package.is_some() {
            "Issued package"
        } else {
            "Retained file"
        };
        let edition = self
            .source
            .reference
            .rsplit_once('@')
            .map(|(_, n)| format!("Revision {n}"))
            .unwrap_or_else(|| "Exact object".into());
        let subtitle = format!("{}  ·  {origin}  ·  {edition}", self.source.path);
        let mut open = true;
        let mut save = false;
        design::modal_sheet(
            ctx,
            &mut open,
            design::ModalSheetSpec::new("retained-html-print", "Print preview")
                .subtitle(&subtitle)
                .chrome(design::ModalChrome::None)
                .default_size(egui::vec2(680.0_f32, 780.0_f32))
                .min_size(egui::vec2(280.0_f32, 240.0_f32))
                .fade_out(false)
                .dismissible(!exporting),
            |ui| {
                let live_h = ui.available_height().max(180.0_f32);
                egui::ScrollArea::vertical()
                    .id_salt("print-window-scroll")
                    .max_height(live_h)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        let top = ui.cursor().top();
                        ui.set_min_width(680.0_f32.min(ui.available_width()));
                        ui.horizontal_wrapped(|ui| {
                            let can_save = self.document.is_some() && !exporting;
                            let save_resp = ui
                                .add_enabled(can_save, theme::primary("Save PDF…"))
                                .on_hover_text("Save the PDF shown in this preview");
                            if !exporting && std::mem::take(&mut self.focus) {
                                ctx.move_to_top(ui.layer_id());
                                if can_save {
                                    save_resp.request_focus();
                                } else {
                                    ctx.memory_mut(|m| {
                                        if let Some(id) = m.focused() {
                                            m.surrender_focus(id);
                                        }
                                    });
                                }
                            }
                            save = save_resp.clicked();
                            if matches!(self.state, State::Working(_))
                                && ui.button("Cancel rendering").clicked()
                            {
                                self.state = State::Cancelled;
                            }
                        });
                        if let Some(destination) = &self.saved_to {
                            ui.add(egui::Label::new(destination).wrap());
                        }
                        egui::CollapsingHeader::new("Print details")
                            .id_salt(("print-origin", &self.source.reference))
                            .show(ui, |ui| {
                                ui.label(format!("HTML source  ·  {}", self.source.reference));
                                if let Some(package) = &self.source.package {
                                    ui.label(format!("Package  ·  {package}"));
                                }
                                if let Some(doc) = &self.document {
                                    ui.label(format!(
                                        "{}  ·  {} PDF  ·  {}",
                                        doc.renderer,
                                        size(doc.pdf.len() as u64),
                                        counted(
                                            doc.companions as u64,
                                            "companion file",
                                            "companion files"
                                        )
                                    ));
                                }
                            });
                        if self.document.is_some() {
                            ui.add_space(5.0_f32);
                            let original = self.pages.page;
                            let focused = ctx
                                .memory(|m| m.focused())
                                .and_then(|id| ctx.read_response(id));
                            let shortcuts = !exporting
                                && !popup_open_before
                                && !egui::Popup::is_any_open(ctx)
                                && ctx.top_layer_id() == Some(ui.layer_id())
                                && focused.is_none_or(|w| w.layer_id == ui.layer_id());
                            if shortcuts {
                                ui.input_mut(|i| {
                                    if i.consume_key(egui::Modifiers::NONE, egui::Key::PageUp) {
                                        self.pages.page = self.pages.page.saturating_sub(1).max(1);
                                    }
                                    if i.consume_key(egui::Modifiers::NONE, egui::Key::PageDown) {
                                        self.pages.page = self
                                            .pages
                                            .page
                                            .saturating_add(1)
                                            .min(self.pages.count.unwrap_or(1));
                                    }
                                });
                            }
                            self.pages.navigation(ui, &self.source.reference);
                            if self.pages.page != original {
                                self.request(ctx, root, worker);
                            }
                        }
                        ui.add_space(5.0_f32);
                        self.pages.height_limit = Some(
                            (live_h - (ui.cursor().top() - top) - 8.0_f32).max(140.0_f32),
                        );
                        match &self.state {
                            State::Working(_) if self.document.is_some() => self.pages.loading(ui),
                            State::Working(_) => {
                                ui.horizontal_wrapped(|ui| {
                                    design::inline_calm_spinner(
                                        ui,
                                        14.0_f32,
                                        theme::palette(ui).accent,
                                    );
                                    ui.label("Laying out print pages…");
                                });
                            }
                            State::Ready(texture) => self.pages.show(
                                ui,
                                texture,
                                &self.source.path,
                                &self.source.reference,
                            ),
                            State::Error(reason) => {
                                ui.label(
                                    design::semibold(
                                        if self.document.is_some() {
                                            "Page preview unavailable"
                                        } else {
                                            "Print layout unavailable"
                                        },
                                        14.5_f32,
                                    )
                                    .color(theme::palette(ui).text),
                                );
                                ui.add(egui::Label::new(reason).wrap());
                                if ui.button("Retry rendering").clicked() {
                                    self.request(ctx, root, worker);
                                }
                            }
                            State::Cancelled => {
                                ui.label("Rendering cancelled.");
                                if ui.button("Resume preview").clicked() {
                                    self.request(ctx, root, worker);
                                }
                            }
                        }
                    });
            },
        );
        (open, save)
    }
}

impl App {
    pub(super) fn open_print_preview(
        &mut self,
        ctx: &egui::Context,
        reference: &str,
        path: &str,
        package: Option<String>,
        trigger: Option<egui::Id>,
    ) {
        let mut preview = Preview {
            source: Source {
                path: path.into(),
                reference: reference.into(),
                package,
            },
            on_desk: self.tool == Some(Tool::Delivery),
            document: None,
            pages: Default::default(),
            state: State::Cancelled,
            focus: true,
            trigger,
            export: None,
            saved_to: None,
        };
        preview.request(ctx, &self.root, &mut self.print_worker);
        self.print_preview = Some(preview);
    }

    pub(super) fn print_preview_window(&mut self, ctx: &egui::Context) {
        let Some(mut preview) = self.print_preview.take() else {
            return;
        };
        let source = &preview.source;
        let active = if preview.on_desk {
            self.tool == Some(Tool::Delivery)
                && source.package.as_deref() == Some(self.layout.delivery.as_str())
                && self.delivery_desk.selected_file() == Some(source.reference.as_str())
        } else {
            self.tool == Some(Tool::Artifacts)
                && self.artifact_mode == ArtifactView::Retained
                && self.selected_reference == source.reference
        };
        if !active {
            return;
        }
        let (open, save) = preview.show(
            ctx,
            &self.root,
            self.export_dialog.is_some(),
            &mut self.print_worker,
        );
        if !open {
            if let Some(id) = preview
                .trigger
                .filter(|id| ctx.read_response(*id).is_some())
            {
                ctx.memory_mut(|m| m.request_focus(id));
            }
            return;
        }
        if save {
            if let Some(document) = &preview.document {
                self.save_print_pdf(&preview.source, document);
                preview.export = Some(self.export_generation);
                preview.saved_to = None;
            }
        }
        self.print_preview = Some(preview);
    }
}
