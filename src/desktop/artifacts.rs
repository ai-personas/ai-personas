//! Produced-file browser, with decoding isolated from the foreground UI.
use super::page_view::{self, Orientation};
use super::renderers::{
    self, FileProbe, MetadataChip, RenderProfile, RenderedView, RendererGroup, RendererOffer,
    ShellAction, ViewCommand,
};
use super::{data_view, design, document, mesh, theme};
use eframe::{egui, glow};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

#[path = "artifact_load.rs"]
mod loader;
#[path = "artifact_input.rs"]
mod input;
#[path = "byte_view.rs"]
mod byte_view;
#[path = "file_formats.rs"]
mod formats;
use super::office_view as office;
#[path = "logic_trace.rs"]
mod logic_trace;
#[path = "sound_view.rs"]
mod sound;
#[path = "stitch_view.rs"]
mod stitch;
#[path = "image_sequence.rs"]
mod sequence;
#[path = "sqlite_view.rs"]
mod database;
#[path = "drawing_layers.rs"]
mod drawing_layers;
#[path = "native_preview.rs"]
mod native_preview;
#[path = "viewed_member.rs"]
mod viewed_member;
pub(super) use loader::read_file;
pub(super) use native_preview::{cam_layers, Cancellation as PreviewCancellation};
pub(super) use viewed_member::{MemberTarget, ViewedMember};

struct MagicGuardedRenderer {
    inner: Arc<dyn renderers::FileRenderer>,
    allowed_magic_formats: &'static [&'static str],
}

impl MagicGuardedRenderer {
    fn wrap(
        inner: Arc<dyn renderers::FileRenderer>,
        allowed_magic_formats: &'static [&'static str],
    ) -> Arc<dyn renderers::FileRenderer> {
        Arc::new(Self {
            inner,
            allowed_magic_formats,
        })
    }
}

impl renderers::FileRenderer for MagicGuardedRenderer {
    fn descriptor(&self) -> &renderers::RendererDescriptor {
        self.inner.descriptor()
    }

    fn score(&self, probe: &FileProbe, profile: RenderProfile) -> Option<i16> {
        if matches!(
            probe.confidence,
            renderers::ProbeConfidence::MagicBytes | renderers::ProbeConfidence::ContainerInspect
        ) && !self
            .allowed_magic_formats
            .iter()
            .any(|&fmt| probe.format_id.eq_ignore_ascii_case(fmt))
        {
            return None;
        }
        self.inner.score(probe, profile)
    }

    fn render(&self, input: &renderers::RenderInput) -> Result<Box<dyn RenderedView>, String> {
        self.inner.render(input)
    }

    fn runs_external_process(&self) -> bool {
        self.inner.runs_external_process()
    }
}

pub(crate) fn register_native_viewers(reg: &mut renderers::RendererRegistry) {
    sound::register_pcm_wave_builder();
    reg.register(MagicGuardedRenderer::wrap(
        database::sqlite_renderer(),
        &["sqlite"],
    ));
    reg.register(MagicGuardedRenderer::wrap(
        sound::wav_renderer(),
        &["wav"],
    ));
    reg.register(MagicGuardedRenderer::wrap(
        sound::midi_renderer(),
        &["mid", "midi"],
    ));
    reg.register(MagicGuardedRenderer::wrap(
        stitch::embroidery_renderer(),
        &["dst"],
    ));
    reg.register(MagicGuardedRenderer::wrap(
        sequence::animation_renderer(),
        &["gif", "webp", "png", "apng"],
    ));
    reg.register(MagicGuardedRenderer::wrap(
        mesh::mesh_renderer(),
        &["stl", "obj", "glb", "gltf", "3mf"],
    ));
    reg.register(byte_view::hex_renderer());
}

static NEXT_VIEWER_ID: AtomicU64 = AtomicU64::new(1);
const NARROW_SWITCHER_THRESHOLD_PX: f32 = 440.0;
const FIND_OVERLAY_HEIGHT_PX: f32 = 34.0;
const FIND_OVERLAY_RIGHT_INSET_PX: f32 = 24.0;
const INFO_PILL_HEIGHT_PX: f32 = 22.0;
const MAX_EXTERNAL_TEMP_DIRS: usize = 16;
const MAX_TEXT_FIND_HITS: usize = 5000;
const SHELL_TRUNCATION_BANNER_KEY: &str = "personas-viewer-shell-truncation-banner";

fn set_shell_truncation_banner_active(ctx: &egui::Context, active: bool) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::new(SHELL_TRUNCATION_BANNER_KEY), active));
}

fn render_registry_view(
    view: &mut dyn RenderedView,
    ui: &mut egui::Ui,
    actions: &mut Vec<ShellAction>,
) {
    let notice = view.truncation_notice();
    if let Some(ref msg) = notice {
        renderers::chrome_kit::amber_notice_banner(ui, msg);
    }
    let prev = renderers::shell::shell_truncation_banner_active(ui.ctx());
    set_shell_truncation_banner_active(ui.ctx(), notice.is_some());
    view.ui(ui, actions);
    set_shell_truncation_banner_active(ui.ctx(), prev);
}

#[derive(Clone)]
enum Source {
    File(PathBuf),
    Snapshot {
        path: PathBuf,
        sha256: String,
        _directory: Arc<tempfile::TempDir>,
    },
    Member {
        container: Arc<Source>,
        format: ArchiveFormat,
        index: usize,
        name: String,
    },
}
struct Entry {
    path: PathBuf,
    size: u64,
    source: Source,
    details: Option<String>,
}
struct Catalog {
    files: Vec<Entry>,
    note: String,
}
#[derive(Clone, Copy)]
enum ArchiveFormat {
    Zip,
    Tar,
    System,
}
#[derive(serde::Deserialize)]
struct ArchiveEntry {
    index: usize,
    name: String,
    size: u64,
    note: Option<String>,
}
#[derive(Clone)]
struct FileMeta {
    size: u64,
    format_id: String,
    encoding: &'static str,
    line_ending: &'static str,
    is_text: bool,
    provenance: String,
    probe: FileProbe,
    offers: Vec<RendererOffer>,
    converter_label: Option<String>,
}
#[derive(Clone, PartialEq, Eq)]
enum ViewSlot {
    Primary,
    Registry(String),
    Source,
    Hex,
}
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum ImageMat {
    #[default]
    Paper,
    Checker,
    Dark,
}
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum ArchiveSort {
    #[default]
    NameAsc,
    NameDesc,
    SizeDesc,
    SizeAsc,
    TypeAsc,
    TypeDesc,
}
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum WasmSort {
    #[default]
    NameAsc,
    NameDesc,
    KindAsc,
    KindDesc,
}
enum SidebarRow {
    Folder { path: PathBuf, empty: bool },
    File(usize),
}
struct SidebarListCache {
    catalog_version: u64,
    folder: PathBuf,
    filter: String,
    kind: usize,
    rows: Vec<SidebarRow>,
}
impl SidebarListCache {
    fn new() -> Self {
        Self {
            catalog_version: u64::MAX,
            folder: PathBuf::new(),
            filter: String::new(),
            kind: usize::MAX,
            rows: Vec::new(),
        }
    }
}
enum ArchiveRow {
    Folder { name: String, count: usize },
    File(usize),
}
struct ArchiveListCache {
    serial: u64,
    directory: String,
    filter: String,
    sort: ArchiveSort,
    total_uncompressed: u64,
    has_subline: bool,
    rows: Vec<ArchiveRow>,
}
impl ArchiveListCache {
    fn new() -> Self {
        Self {
            serial: u64::MAX,
            directory: String::new(),
            filter: String::new(),
            sort: ArchiveSort::NameAsc,
            total_uncompressed: 0,
            has_subline: false,
            rows: Vec::new(),
        }
    }
}
#[derive(Clone, Copy)]
enum WasmRow {
    Header { is_imports: bool, count: usize },
    Empty { is_imports: bool, total_empty: bool },
    Symbol { is_imports: bool, entry_idx: usize, row_idx: usize },
}
struct WasmListCache {
    serial: u64,
    filter: String,
    sort: WasmSort,
    rows: Vec<WasmRow>,
}
impl WasmListCache {
    fn new() -> Self {
        Self {
            serial: u64::MAX,
            filter: String::new(),
            sort: WasmSort::NameAsc,
            rows: Vec::new(),
        }
    }
}
enum Body {
    Image(egui::ColorImage, String),
    UploadedImage(String),
    Animation(sequence::Sequence),
    Text(String, bool),
    Html(Box<super::html_view::Document>),
    Parameters(serde_json::Value, String, Vec<data_view::Dataset>),
    Table(Vec<Vec<String>>, String),
    Mesh(Arc<mesh::Mesh>),
    Archive(ArchiveFormat, Vec<ArchiveEntry>, Option<Source>),
    Native(Arc<native_preview::Document>),
    Wasm(ai_personas::computation::ModuleInterface, usize),
    Bytes(byte_view::Page),
    Book(office::Book),
    Database(database::Page),
    Wave(Box<sound::Wave>),
    Score(Box<sound::Score>),
    Logic(logic_trace::Trace),
    Stitches(Box<stitch::Plan>),
    Registry(Box<dyn RenderedView>),
}
struct Decoded {
    body: Body,
    note: String,
    meta: Option<FileMeta>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BytePageTarget {
    Primary,
    AltHex,
    AltSource,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestLane {
    Scan,
    Primary,
    AltRegistry,
    AltSource,
    AltHex,
    BytePage(BytePageTarget),
}
struct CoalescingQueue<K, V> {
    items: std::collections::VecDeque<(K, V)>,
}
impl<K: PartialEq, V> CoalescingQueue<K, V> {
    fn new() -> Self {
        Self {
            items: std::collections::VecDeque::new(),
        }
    }
    fn push(&mut self, key: K, value: V) {
        if let Some((_, slot)) = self.items.iter_mut().find(|(k, _)| *k == key) {
            *slot = value;
        } else {
            self.items.push_back((key, value));
        }
    }
    fn pop(&mut self) -> Option<V> {
        self.items.pop_front().map(|(_, v)| v)
    }
    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}
enum Request {
    Scan(u64, PathBuf, bool, Arc<native_preview::Cancellation>),
    Load(u64, Source, Arc<native_preview::Cancellation>),
    AltRegistry(u64, Source, String, Arc<native_preview::Cancellation>),
    AltSource(u64, Source, Arc<native_preview::Cancellation>),
    AltHex(u64, Source, Arc<native_preview::Cancellation>),
    BytePage(u64, Arc<std::fs::File>, u64, BytePageTarget),
    Database(u64, Arc<database::Database>, usize, usize),
    NativePage(
        u64,
        Arc<native_preview::Document>,
        usize,
        Arc<native_preview::Cancellation>,
    ),
}
impl Request {
    fn lane(&self) -> RequestLane {
        match self {
            Self::Scan(..) => RequestLane::Scan,
            Self::Load(..) | Self::Database(..) | Self::NativePage(..) => RequestLane::Primary,
            Self::AltRegistry(..) => RequestLane::AltRegistry,
            Self::AltSource(..) => RequestLane::AltSource,
            Self::AltHex(..) => RequestLane::AltHex,
            Self::BytePage(_, _, _, target) => RequestLane::BytePage(*target),
        }
    }
}
enum Response {
    Catalog(u64, Result<Catalog, String>, Vec<PathBuf>),
    Preview(u64, Result<Decoded, String>),
    AltRegistry(u64, String, Result<Decoded, String>),
    AltSource(u64, Result<Decoded, String>),
    AltHex(u64, Result<Decoded, String>),
    NativePage(u64, Result<Decoded, String>),
    BytePage(u64, BytePageTarget, Result<byte_view::Page, String>),
}
enum OpenWith {
    Default,
    Choose,
    Player,
}
enum ExternalEvent {
    Opened(u64, Result<Option<tempfile::TempDir>, String>),
    Failed(u64, String),
}

pub struct Viewer {
    instance_id: u64,
    ctx: egui::Context,
    tx: Option<mpsc::Sender<Request>>,
    rx: mpsc::Receiver<Response>,
    worker: Option<std::thread::JoinHandle<()>>,
    serial: u64,
    alt_serial: u64,
    cancel: Arc<native_preview::Cancellation>,
    alt_cancel: Arc<native_preview::Cancellation>,
    scan_cancel: Arc<native_preview::Cancellation>,
    native_page: usize,
    page_jump: String,
    orientation: Orientation,
    native_info: String,
    drawing_layers: drawing_layers::View,
    context: String,
    initialized: bool,
    loading: bool,
    load_started: Option<Instant>,
    loading_converter: Option<String>,
    cancelled: bool,
    catalog: Catalog,
    catalog_dirs: Vec<PathBuf>,
    catalog_version: u64,
    folder: PathBuf,
    filter: String,
    kind: usize,
    sidebar_cache: SidebarListCache,
    show_hidden: bool,
    selected: Option<PathBuf>,
    source: Option<Source>,
    trail: Vec<(Source, super::folder_nav::Folders, String)>,
    decoded: Option<Decoded>,
    file_meta: Option<FileMeta>,
    active_slot: ViewSlot,
    primary_renderer_id: Option<String>,
    alt_views: HashMap<String, Box<dyn RenderedView>>,
    alt_source: Option<Decoded>,
    primary_text_line_starts: Vec<usize>,
    alt_source_line_starts: Vec<usize>,
    alt_hex: Option<byte_view::Page>,
    alt_loading: bool,
    alt_started: Option<Instant>,
    alt_error: Option<String>,
    alt_hex_text: bool,
    alt_source_text: bool,
    host_owns_actions: bool,
    native_document: Option<Arc<native_preview::Document>>,
    native_fallback_diag: Option<String>,
    texture: Option<egui::TextureHandle>,
    animation: sequence::Player,
    show_stitch_travel: bool,
    image_zoom: f32,
    image_pan: egui::Vec2,
    white_paper: Option<bool>,
    image_mat: ImageMat,
    source_text: bool,
    code_wrap: bool,
    registry_wrap: bool,
    text_page: usize,
    data_mode: usize,
    dataset: usize,
    office: office::View,
    logic: logic_trace::View,
    archive_filter: String,
    archive_folders: super::folder_nav::Folders,
    archive_sort: ArchiveSort,
    archive_cache: ArchiveListCache,
    focus_archive_filter: bool,
    wasm_filter: String,
    wasm_sort: WasmSort,
    wasm_cache: WasmListCache,
    focus_wasm_filter: bool,
    find_open: bool,
    find_query: String,
    focus_find_input: bool,
    find_match_idx: usize,
    find_scroll_pending: bool,
    last_dispatched_find: String,
    open_info_popover: bool,
    toast: Option<(String, Instant, bool)>,
    details: Option<String>,
    error: Option<String>,
    gl: Option<Arc<glow::Context>>,
    model: Option<mesh::Viewport>,
    table: data_view::TableView,
    external_tx: mpsc::Sender<ExternalEvent>,
    external_rx: mpsc::Receiver<ExternalEvent>,
    external_serial: u64,
    external_pending: Option<u64>,
    external_files: Vec<tempfile::TempDir>,
    external_error: Option<String>,
}
impl Viewer {
    pub fn new(ctx: &egui::Context, gl: Option<&Arc<glow::Context>>) -> Self {
        let (tx, requests) = mpsc::channel::<Request>();
        let (external_tx, external_rx) = mpsc::channel();
        let (responses, rx) = mpsc::channel();
        let worker_ctx = ctx.clone();
        let worker = std::thread::Builder::new()
            .name("studio-artifact-worker".into())
            .spawn(move || {
                let mut pending: CoalescingQueue<RequestLane, Request> = CoalescingQueue::new();
                loop {
                    if pending.is_empty() {
                        let Ok(first) = requests.recv() else {
                            break;
                        };
                        pending.push(first.lane(), first);
                    }
                    let mut disconnected = false;
                    loop {
                        match requests.try_recv() {
                            Ok(next) => pending.push(next.lane(), next),
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => {
                                disconnected = true;
                                break;
                            }
                        }
                    }
                    if disconnected {
                        break;
                    }
                    let Some(request) = pending.pop() else {
                        continue;
                    };
                    let response = match request {
                        Request::Scan(id, root, hidden, cancel) => {
                            let cat = loader::scan_cancellable(&root, hidden, &cancel);
                            let dirs = if cat.is_ok() && !cancel.is_cancelled() {
                                scan_subdirs(&root, hidden, &cancel)
                            } else {
                                Vec::new()
                            };
                            Response::Catalog(id, cat, dirs)
                        }
                        Request::Load(id, source, cancel) => {
                            Response::Preview(id, loader::decode(&source, &cancel))
                        }
                        Request::AltRegistry(id, source, renderer_id, cancel) => {
                            let res = loader::render_registry(&source, &renderer_id, &cancel);
                            Response::AltRegistry(id, renderer_id, res)
                        }
                        Request::AltSource(id, source, cancel) => {
                            Response::AltSource(id, loader::source_text(&source, &cancel))
                        }
                        Request::AltHex(id, source, cancel) => {
                            Response::AltHex(id, loader::raw(&source, &cancel))
                        }
                        Request::Database(id, db, table, page) => Response::Preview(
                            id,
                            database::Page::read(db, table, page).map(|page| Decoded {
                                body: Body::Database(page),
                                note: String::new(),
                                meta: None,
                            }),
                        ),
                        Request::BytePage(id, file, page, target) => {
                            Response::BytePage(id, target, byte_view::Page::read(file, page))
                        }
                        Request::NativePage(id, document, page, cancel) => {
                            Response::NativePage(id, native_preview::page(&document, page, &cancel))
                        }
                    };
                    if responses.send(response).is_err() {
                        break;
                    }
                    worker_ctx.request_repaint();
                }
            })
            .ok();
        Self {
            instance_id: NEXT_VIEWER_ID.fetch_add(1, Ordering::Relaxed),
            ctx: ctx.clone(),
            tx: worker.is_some().then_some(tx),
            rx,
            worker,
            serial: 0,
            alt_serial: 0,
            cancel: Arc::new(native_preview::Cancellation::default()),
            alt_cancel: Arc::new(native_preview::Cancellation::default()),
            scan_cancel: Arc::new(native_preview::Cancellation::default()),
            native_page: 0,
            page_jump: String::new(),
            orientation: Orientation::Original,
            native_info: String::new(),
            drawing_layers: Default::default(),
            context: String::new(),
            initialized: false,
            loading: false,
            load_started: None,
            loading_converter: None,
            cancelled: false,
            catalog: Catalog {
                files: Vec::new(),
                note: String::new(),
            },
            catalog_dirs: Vec::new(),
            catalog_version: 0,
            folder: PathBuf::new(),
            filter: String::new(),
            kind: 0,
            sidebar_cache: SidebarListCache::new(),
            show_hidden: false,
            selected: None,
            source: None,
            trail: Vec::new(),
            decoded: None,
            file_meta: None,
            active_slot: ViewSlot::Primary,
            primary_renderer_id: None,
            alt_views: HashMap::new(),
            alt_source: None,
            primary_text_line_starts: Vec::new(),
            alt_source_line_starts: Vec::new(),
            alt_hex: None,
            alt_loading: false,
            alt_started: None,
            alt_error: None,
            alt_hex_text: false,
            alt_source_text: true,
            host_owns_actions: false,
            native_document: None,
            native_fallback_diag: None,
            texture: None,
            animation: Default::default(),
            show_stitch_travel: false,
            image_zoom: 1.0_f32,
            image_pan: egui::Vec2::ZERO,
            white_paper: None,
            image_mat: ImageMat::Paper,
            source_text: false,
            code_wrap: false,
            registry_wrap: false,
            text_page: 0,
            data_mode: 0,
            dataset: 0,
            office: {
                let mut view = office::View::default();
                view.set_hosted_chrome(true);
                view
            },
            logic: Default::default(),
            archive_filter: String::new(),
            archive_folders: Default::default(),
            archive_sort: ArchiveSort::NameAsc,
            archive_cache: ArchiveListCache::new(),
            focus_archive_filter: false,
            wasm_filter: String::new(),
            wasm_sort: WasmSort::NameAsc,
            wasm_cache: WasmListCache::new(),
            focus_wasm_filter: false,
            find_open: false,
            find_query: String::new(),
            focus_find_input: false,
            find_match_idx: 0,
            find_scroll_pending: false,
            last_dispatched_find: String::new(),
            open_info_popover: false,
            toast: None,
            details: None,
            error: None,
            gl: gl.cloned(),
            model: None,
            table: data_view::TableView::default(),
            external_tx,
            external_rx,
            external_serial: 0,
            external_pending: None,
            external_files: vec![],
            external_error: None,
        }
    }
    fn send_request(&self, request: Request) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.send(request).is_ok())
    }
    fn shutdown_worker(&mut self) {
        self.cancel.cancel();
        self.alt_cancel.cancel();
        self.scan_cancel.cancel();
        self.tx.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
    fn mesh_mut(&mut self) -> &mut mesh::Viewport {
        self.model
            .get_or_insert_with(|| mesh::Viewport::new(self.gl.as_ref()))
    }
    pub fn destroy(&mut self) {
        self.shutdown_worker();
        if let Some(model) = &mut self.model {
            model.destroy();
        }
        self.gl = None;
    }
    /// Open an exact retained artifact supplied by the indexed workspace's
    /// read worker. The existing decoder and native renderers stay off the UI
    /// thread; Snapshot checks the retained digest again before rendering.
    pub(super) fn open_snapshot(
        &mut self,
        directory: Arc<tempfile::TempDir>,
        path: PathBuf,
        sha256: String,
        member: Option<MemberTarget>,
    ) -> Result<(), String> {
        self.trail.clear();
        self.details = None;
        let source = Source::Snapshot {
            path,
            sha256,
            _directory: directory,
        };
        if let Some(member) = member {
            match member.resolve(source, |parent, name| {
                let directory = ai_personas::library_folders::split(name).0.to_owned();
                self.trail.push((
                    parent.clone(),
                    super::folder_nav::Folders { directory },
                    String::new(),
                ));
            }) {
                Ok(source) => self.load(source),
                Err(error) => {
                    self.clear_selection();
                    return Err(error);
                }
            }
        } else {
            self.load(source);
        }
        Ok(())
    }
    pub(super) fn inside_archive(&self) -> bool {
        matches!(self.source, Some(Source::Member { .. }))
    }
    pub fn open_file(&mut self, path: PathBuf) {
        self.trail.clear();
        self.details = None;
        self.load(Source::File(path));
    }
    pub fn clear_selection(&mut self) {
        self.serial += 1;
        self.reset_preview();
        self.source = None;
        self.trail.clear();
        self.loading = false;
        self.load_started = None;
        self.loading_converter = None;
    }
    pub fn embedded_ui(&mut self, ui: &mut egui::Ui) {
        self.embedded_ui_with_header(ui, false);
    }
    pub fn embedded_ui_with_header(&mut self, ui: &mut egui::Ui, show_header: bool) {
        self.poll(ui.ctx());
        self.preview(ui, show_header);
    }
    pub fn set_host_owns_actions(&mut self, owns: bool) {
        self.host_owns_actions = owns;
    }
    pub(super) fn preview_kind_label(&self) -> &str {
        self.preview_kind()
    }
    pub(super) fn has_selection(&self) -> bool {
        self.source.is_some()
    }
    pub(super) fn current_source_name(&self) -> Option<String> {
        self.source.as_ref().map(|s| s.name())
    }
    pub(super) fn current_openable_path(
        &self,
    ) -> Option<(PathBuf, Option<Arc<tempfile::TempDir>>)> {
        let mut cur = self.source.as_ref()?;
        while let Source::Member { container, .. } = cur {
            cur = container.as_ref();
        }
        match cur {
            Source::File(path) => Some((path.clone(), None)),
            Source::Snapshot {
                path, _directory, ..
            } => Some((path.clone(), Some(Arc::clone(_directory)))),
            Source::Member { .. } => None,
        }
    }
    pub(super) fn workspace_file_count(&self) -> usize {
        self.catalog.files.len()
    }
    pub(super) fn workspace_dir_count(&self) -> usize {
        self.catalog_dirs.len()
    }
    pub(super) fn current_folder(&self) -> &Path {
        &self.folder
    }
    pub(super) fn navigate_parent_folder(&mut self) {
        self.folder.pop();
    }
    pub(super) fn current_folder_is_empty(&self) -> bool {
        if self.folder.as_os_str().is_empty() || self.loading {
            return false;
        }
        let has_files = self
            .catalog
            .files
            .iter()
            .any(|e| e.path.starts_with(&self.folder));
        let has_subdirs = self
            .catalog_dirs
            .iter()
            .any(|d| d != &self.folder && d.starts_with(&self.folder));
        !has_files && !has_subdirs
    }
    pub(super) fn sync_workspace_catalog(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        context: &str,
    ) {
        self.poll(ctx);
        if self.context != context {
            self.context = context.into();
            self.initialized = false;
            self.filter.clear();
            self.kind = 0;
            self.catalog_version = self.catalog_version.wrapping_add(1);
            self.sidebar_cache.rows.clear();
            self.sidebar_cache.catalog_version = u64::MAX;
        }
        if !self.initialized && !root.as_os_str().is_empty() {
            document::forget_local_images(ctx);
            self.scan(root);
        }
    }
    /// Render the workspace filesystem catalog inside an existing sidebar drawer
    /// (zero extra top bars or nested SidePanels). Returns `true` when a file is clicked.
    pub(super) fn workspace_sidebar_ui(
        &mut self,
        ui: &mut egui::Ui,
        root: &Path,
        context: &str,
    ) -> bool {
        self.sync_workspace_catalog(ui.ctx(), root, context);
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let mut opened_file = false;

        let inner_w = ui.available_width().max(1.0_f32);
        ui.set_max_width(inner_w);
        ui.spacing_mut().item_spacing.y = 5.0_f32;
        ui.allocate_ui_with_layout(
            egui::vec2(inner_w, 24.0_f32),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.set_max_width(inner_w);
                ui.spacing_mut().item_spacing.x = 4.0_f32;
                if theme::icon_button(ui, theme::Icon::Refresh, "Refresh workspace files").clicked()
                {
                    self.initialized = false;
                    self.catalog_version = self.catalog_version.wrapping_add(1);
                    self.sidebar_cache.rows.clear();
                    self.sidebar_cache.catalog_version = u64::MAX;
                    if !root.as_os_str().is_empty() {
                        document::forget_local_images(ui.ctx());
                        self.scan(root);
                    }
                }
                let search_w = ui.available_width().max(60.0_f32);
                ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text("Find workspace files…")
                        .desired_width(search_w),
                );
            },
        );

        let kinds = [
            "All formats",
            "Images & drawings",
            "3D geometry",
            "Documents & code",
            "Data & parameters",
            "Packages",
            "Other formats",
            "Electronics",
            "Audio & video",
        ];
        ui.allocate_ui_with_layout(
            egui::vec2(inner_w, 22.0_f32),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.set_max_width(inner_w);
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                let hid_active = self.show_hidden;
                let hid_fill = if hid_active { p.selection } else { p.field };
                let hid_fg = if hid_active {
                    p.ink_on(p.accent, hid_fill)
                } else {
                    p.muted
                };
                if ui
                    .add(
                        egui::Button::new(if hid_active {
                            design::semibold("Hidden", 10.5_f32).color(hid_fg)
                        } else {
                            design::medium("Hidden", 10.5_f32).color(hid_fg)
                        })
                        .fill(hid_fill)
                        .stroke(egui::Stroke::new(0.75_f32, p.hairline))
                        .corner_radius(4)
                        .min_size(egui::vec2(0.0_f32, 20.0_f32))
                        .wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .on_hover_text("Include hidden & cache files")
                    .clicked()
                {
                    self.show_hidden = !self.show_hidden;
                    self.initialized = false;
                    self.catalog_version = self.catalog_version.wrapping_add(1);
                    self.sidebar_cache.rows.clear();
                    self.sidebar_cache.catalog_version = u64::MAX;
                    if !root.as_os_str().is_empty() {
                        document::forget_local_images(ui.ctx());
                        self.scan(root);
                    }
                }
                let left_w = ui.available_width().max(60.0_f32);
                ui.allocate_ui_with_layout(
                    egui::vec2(left_w, 22.0_f32),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_max_width(left_w);
                        let combo_w = (left_w - 2.0_f32).max(60.0_f32);
                        egui::ComboBox::from_id_salt(("ws-sidebar-kind", self.instance_id))
                            .selected_text(kinds.get(self.kind).copied().unwrap_or(kinds[0]))
                            .width(combo_w)
                            .show_ui(ui, |ui| {
                                for (i, name) in kinds.iter().enumerate() {
                                    ui.selectable_value(&mut self.kind, i, *name);
                                }
                            });
                    },
                );
            },
        );

        ui.allocate_ui_with_layout(
            egui::vec2(inner_w, 20.0_f32),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.set_max_width(inner_w);
                ui.spacing_mut().item_spacing.x = 4.0_f32;
                let count_str = if self.loading && self.source.is_none() {
                    "Scanning…".to_owned()
                } else {
                    let n = self.catalog.files.len();
                    format!("{n}")
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(count_str)
                            .monospace()
                            .size(10.5_f32)
                            .color(p.muted),
                    )
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
                )
                .on_hover_text(&self.catalog.note);
                let left_w = ui.available_width().max(40.0_f32);
                ui.allocate_ui_with_layout(
                    egui::vec2(left_w, 20.0_f32),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_max_width(left_w);
                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                        if ui
                            .add_enabled(
                                !self.folder.as_os_str().is_empty(),
                                egui::Button::new(egui::RichText::new("↑").size(11.0_f32)).small(),
                            )
                            .on_hover_text("Parent folder")
                            .clicked()
                        {
                            self.folder.pop();
                        }
                        if ui
                            .add(egui::Button::new(egui::RichText::new("Root").size(11.0_f32)).small())
                            .on_hover_text(root.display().to_string())
                            .clicked()
                        {
                            self.folder.clear();
                            self.filter.clear();
                            self.kind = 0;
                        }
                        let folder_lbl = self
                            .folder
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "Workspace".into());
                        ui.add(
                            egui::Label::new(design::semibold(folder_lbl, 11.5_f32).color(p.text))
                                .truncate(),
                        )
                        .on_hover_text(format!("{}\n{}", root.display(), self.catalog.note));
                    },
                );
            },
        );

        ui.separator();

        let filter_trimmed = self.filter.trim();
        let cache_dirty = self.sidebar_cache.catalog_version != self.catalog_version
            || self.sidebar_cache.folder != self.folder
            || self.sidebar_cache.filter != filter_trimmed
            || self.sidebar_cache.kind != self.kind;
        if cache_dirty {
            let filtered = !filter_trimmed.is_empty() || self.kind != 0;
            let query = filter_trimmed.to_lowercase();
            let mut folders = BTreeSet::new();
            let mut non_empty_folders: HashSet<PathBuf> = HashSet::new();
            let mut entries = Vec::new();
            for (i, entry) in self.catalog.files.iter().enumerate() {
                if filtered {
                    if entry.path.to_string_lossy().to_lowercase().contains(&query)
                        && (self.kind == 0 || category(&entry.path) == self.kind)
                    {
                        entries.push(i);
                    }
                } else if let Ok(relative) = entry.path.strip_prefix(&self.folder) {
                    let mut parts = relative.components();
                    let first = parts.next();
                    if parts.next().is_some() {
                        if let Some(c) = first {
                            let child = self.folder.join(c);
                            folders.insert(child.clone());
                            non_empty_folders.insert(child);
                        }
                    } else {
                        entries.push(i);
                    }
                }
            }
            if !filtered {
                for dir in &self.catalog_dirs {
                    if let Ok(relative) = dir.strip_prefix(&self.folder) {
                        let mut parts = relative.components();
                        if let Some(first) = parts.next() {
                            let child = self.folder.join(first);
                            folders.insert(child.clone());
                            if parts.next().is_some() {
                                non_empty_folders.insert(child);
                            }
                        }
                    }
                }
            } else if self.kind == 0 && !query.is_empty() {
                for dir in &self.catalog_dirs {
                    if dir.to_string_lossy().to_lowercase().contains(&query) {
                        folders.insert(dir.clone());
                        let has_files = self.catalog.files.iter().any(|e| e.path.starts_with(dir));
                        let has_subs = self
                            .catalog_dirs
                            .iter()
                            .any(|d| d != dir && d.starts_with(dir));
                        if has_files || has_subs {
                            non_empty_folders.insert(dir.clone());
                        }
                    }
                }
            }
            self.sidebar_cache.rows.clear();
            self.sidebar_cache
                .rows
                .reserve(folders.len() + entries.len());
            for folder in folders {
                let empty = !non_empty_folders.contains(&folder);
                self.sidebar_cache
                    .rows
                    .push(SidebarRow::Folder { path: folder, empty });
            }
            for idx in entries {
                self.sidebar_cache.rows.push(SidebarRow::File(idx));
            }
            self.sidebar_cache.catalog_version = self.catalog_version;
            self.sidebar_cache.folder = self.folder.clone();
            self.sidebar_cache.filter = filter_trimmed.to_owned();
            self.sidebar_cache.kind = self.kind;
        }

        let mut open_idx = None;
        let mut enter_folder: Option<PathBuf> = None;
        let mut go_parent = false;
        let row_count = self.sidebar_cache.rows.len();
        const SIDEBAR_ROW_H: f32 = 24.0_f32;
        if row_count == 0 {
            egui::ScrollArea::vertical()
                .id_salt(("ws-sidebar-list", self.instance_id))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_max_width(inner_w);
                    if !filter_trimmed.is_empty() || self.kind != 0 {
                        ui.weak("No workspace files match this filter.");
                    } else if !self.folder.as_os_str().is_empty() {
                        ui.add_space(6.0_f32);
                        ui.weak("This folder is empty.");
                        ui.add_space(4.0_f32);
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("↑ Parent folder").size(11.5_f32),
                                )
                                .small(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            go_parent = true;
                        }
                    } else if !self.loading && self.error.is_none() && !self.cancelled {
                        ui.weak("No visible files in the working folder.");
                    }
                });
        } else {
            let folder_ink = p.ink(theme::ACCENT);
            egui::ScrollArea::vertical()
                .id_salt(("ws-sidebar-list", self.instance_id))
                .auto_shrink([false, false])
                .show_rows(ui, SIDEBAR_ROW_H, row_count, |ui, row_range| {
                    let list_w = ui.available_width().min(inner_w).max(60.0_f32);
                    ui.set_max_width(list_w);
                    ui.spacing_mut().item_spacing.y = 2.0_f32;
                    let end = row_range.end.min(self.sidebar_cache.rows.len());
                    let start = row_range.start.min(end);
                    let content_w = (list_w - 10.0_f32).max(40.0_f32);
                    for row in &self.sidebar_cache.rows[start..end] {
                        match row {
                            SidebarRow::Folder { path: folder, empty } => {
                                let empty = *empty;
                                let name =
                                    folder.file_name().unwrap_or_default().to_string_lossy();
                                let row_resp = egui::Frame::new()
                                    .fill(egui::Color32::TRANSPARENT)
                                    .corner_radius(4)
                                    .inner_margin(egui::Margin::symmetric(5, 2))
                                    .show(ui, |ui| {
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(content_w, 20.0_f32),
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.set_max_width(content_w);
                                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                                if empty {
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new("· empty")
                                                                .monospace()
                                                                .size(10.0_f32)
                                                                .color(p.muted),
                                                        )
                                                        .wrap_mode(egui::TextWrapMode::Extend)
                                                        .selectable(false),
                                                    );
                                                }
                                                let left_w = ui.available_width().max(24.0_f32);
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(left_w, 20.0_f32),
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.set_max_width(left_w);
                                                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                                                        theme::glyph(
                                                            ui,
                                                            theme::Icon::Folder,
                                                            if empty { p.muted } else { folder_ink },
                                                        );
                                                        let txt = if empty {
                                                            egui::RichText::new(name.as_ref())
                                                                .size(12.0_f32)
                                                                .color(p.muted)
                                                        } else {
                                                            design::medium(
                                                                name.as_ref(),
                                                                12.0_f32,
                                                            )
                                                            .color(p.text)
                                                        };
                                                        ui.add(
                                                            egui::Label::new(txt)
                                                                .truncate()
                                                                .selectable(false),
                                                        );
                                                    },
                                                );
                                            },
                                        );
                                    })
                                    .response
                                    .interact(egui::Sense::click())
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(if empty {
                                        format!("{}/ · empty folder", folder.display())
                                    } else {
                                        format!("{}/", folder.display())
                                    });
                                if row_resp.clicked() {
                                    enter_folder = Some(folder.clone());
                                }
                            }
                            SidebarRow::File(index) => {
                                let Some(e) = self.catalog.files.get(*index) else {
                                    continue;
                                };
                                let label = e
                                    .path
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy();
                                let selected = self.selected.as_ref() == Some(&e.path);
                                let pres = renderers::probe_path(label.as_ref(), None);
                                let row_bg = if selected {
                                    p.selection
                                } else {
                                    egui::Color32::TRANSPARENT
                                };
                                let row_resp = egui::Frame::new()
                                    .fill(row_bg)
                                    .corner_radius(4)
                                    .inner_margin(egui::Margin::symmetric(5, 2))
                                    .show(ui, |ui| {
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(content_w, 20.0_f32),
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.set_max_width(content_w);
                                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(size_label(e.size))
                                                            .monospace()
                                                            .size(10.0_f32)
                                                            .color(p.muted),
                                                    )
                                                    .wrap_mode(egui::TextWrapMode::Extend)
                                                    .selectable(false),
                                                );
                                                let left_w = ui.available_width().max(24.0_f32);
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(left_w, 20.0_f32),
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.set_max_width(left_w);
                                                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                                                        format_tag_pill(
                                                            ui, pres.tag, pres.color, p, dark,
                                                        );
                                                        let name_w =
                                                            ui.available_width().max(12.0_f32);
                                                        let text_col = if selected {
                                                            p.ink_on(p.text, row_bg)
                                                        } else {
                                                            p.text
                                                        };
                                                        let shown = theme::elide_filename_to_width(
                                                            ui,
                                                            label.as_ref(),
                                                            (name_w - 1.0_f32).max(1.0_f32),
                                                            |s| {
                                                                if selected {
                                                                    design::semibold(s, 12.0_f32)
                                                                        .color(text_col)
                                                                } else {
                                                                    egui::RichText::new(s)
                                                                        .size(12.0_f32)
                                                                        .color(text_col)
                                                                }
                                                            },
                                                        );
                                                        let txt = if selected {
                                                            design::semibold(
                                                                shown.as_ref(),
                                                                12.0_f32,
                                                            )
                                                            .color(text_col)
                                                        } else {
                                                            egui::RichText::new(shown.as_ref())
                                                                .size(12.0_f32)
                                                                .color(text_col)
                                                        };
                                                        ui.add(
                                                            egui::Label::new(txt)
                                                                .truncate()
                                                                .selectable(false),
                                                        );
                                                    },
                                                );
                                            },
                                        );
                                    })
                                    .response
                                    .interact(egui::Sense::click())
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_ui(|ui| {
                                        ui.label(format!(
                                            "{}\n{}",
                                            e.path.display(),
                                            size_label(e.size)
                                        ));
                                    });
                                if row_resp.clicked() {
                                    open_idx = Some(*index);
                                }
                            }
                        }
                    }
                });
        }

        if go_parent {
            self.folder.pop();
        }
        if let Some(folder) = enter_folder {
            self.folder = folder;
            if !self.filter.is_empty() {
                self.filter.clear();
            }
        }

        if let Some(index) = open_idx {
            if let Some(entry) = self.catalog.files.get(index) {
                self.selected = Some(entry.path.clone());
                self.details = entry.details.clone();
                let source = entry.source.clone();
                self.trail.clear();
                self.load(source);
                opened_file = true;
            }
        }
        opened_file
    }
    pub(super) fn can_open_external(&self) -> bool {
        self.source.is_some() && self.external_pending.is_none()
    }
    pub(super) fn open_current_external(&mut self, ctx: &egui::Context, choose: bool) {
        if self.external_pending.is_none() {
            if let Some(source) = self.source.clone() {
                self.open_external(ctx, source, choose);
            }
        }
    }
    pub(super) fn reload_current(&mut self) {
        if let Some(source) = self.source.clone() {
            self.load(source);
        }
    }
    pub(super) fn inspect_current_bytes(&mut self) {
        if self.source.is_some() {
            self.switch_view(ViewSlot::Hex);
        }
    }
    pub(super) fn focus_find(&mut self) {
        if !self.active_supports_find() {
            return;
        }
        match (&self.active_slot, self.decoded.as_ref().map(|d| &d.body)) {
            (ViewSlot::Primary, Some(Body::Archive(..))) => {
                self.focus_archive_filter = true;
            }
            (ViewSlot::Primary, Some(Body::Wasm(..))) => {
                self.focus_wasm_filter = true;
            }
            _ => {
                self.find_open = true;
                self.focus_find_input = true;
            }
        }
    }
    pub(super) fn find_is_open(&self) -> bool {
        self.find_open
    }
    pub(super) fn dismiss_find(&mut self) -> bool {
        if self.find_open {
            self.find_open = false;
            self.find_query.clear();
            self.find_match_idx = 0;
            self.find_scroll_pending = false;
            self.last_dispatched_find.clear();
            self.office.set_search(String::new());
            self.table.set_filter(String::new());
            if let Some(Body::Registry(view)) = self.decoded.as_mut().map(|d| &mut d.body) {
                view.on_command(ViewCommand::Find(String::new()), &self.ctx);
            }
            for view in self.alt_views.values_mut() {
                view.on_command(ViewCommand::Find(String::new()), &self.ctx);
            }
            self.ctx.request_repaint();
            return true;
        }
        false
    }
    pub(super) fn breadcrumb_trail(&self) -> Vec<String> {
        let mut items: Vec<String> = self.trail.iter().map(|(s, _, _)| s.name()).collect();
        if let Some(source) = &self.source {
            items.push(source.name());
        }
        items
    }
    pub(super) fn navigate_trail(&mut self, depth: usize) {
        if depth >= self.trail.len() {
            return;
        }
        let target = self.trail.remove(depth);
        self.trail.truncate(depth);
        let (source, folders, filter) = target;
        self.load(source);
        self.archive_folders = folders;
        self.archive_filter = filter;
    }
    pub fn workspace_mode(&mut self) {}
    fn reset_preview(&mut self) {
        self.cancel.cancel();
        self.cancel = Arc::new(native_preview::Cancellation::default());
        self.alt_cancel.cancel();
        self.alt_cancel = Arc::new(native_preview::Cancellation::default());
        self.alt_serial += 1;
        self.native_page = 0;
        self.page_jump.clear();
        self.orientation = Orientation::Original;
        self.drawing_layers = Default::default();
        self.native_info.clear();
        self.decoded = None;
        self.file_meta = None;
        self.active_slot = ViewSlot::Primary;
        self.primary_renderer_id = None;
        self.alt_views.clear();
        self.alt_source = None;
        self.primary_text_line_starts.clear();
        self.alt_source_line_starts.clear();
        self.alt_hex = None;
        self.alt_loading = false;
        self.alt_started = None;
        self.alt_error = None;
        self.alt_hex_text = false;
        self.alt_source_text = true;
        self.native_document = None;
        self.native_fallback_diag = None;
        self.texture = None;
        self.error = None;
        self.animation = Default::default();
        self.show_stitch_travel = false;
        self.image_zoom = 1.0_f32;
        self.image_pan = egui::Vec2::ZERO;
        self.white_paper = None;
        self.image_mat = ImageMat::Paper;
        self.source_text = false;
        self.code_wrap = false;
        self.registry_wrap = false;
        self.text_page = 0;
        self.data_mode = 0;
        self.dataset = 0;
        self.office = office::View::default();
        self.office.set_hosted_chrome(true);
        self.logic = Default::default();
        self.cancelled = false;
        self.archive_filter.clear();
        self.archive_folders.directory.clear();
        self.archive_sort = ArchiveSort::NameAsc;
        self.archive_cache.serial = u64::MAX;
        self.archive_cache.rows.clear();
        self.focus_archive_filter = false;
        self.wasm_filter.clear();
        self.wasm_sort = WasmSort::NameAsc;
        self.wasm_cache.serial = u64::MAX;
        self.wasm_cache.rows.clear();
        self.focus_wasm_filter = false;
        self.find_open = false;
        self.find_query.clear();
        self.focus_find_input = false;
        self.find_match_idx = 0;
        self.find_scroll_pending = false;
        self.last_dispatched_find.clear();
        self.open_info_popover = false;
        self.toast = None;
        self.external_error = None;
        if let Some(model) = &mut self.model {
            model.reset();
        }
        self.table = data_view::TableView::default();
    }
    fn load(&mut self, source: Source) {
        self.reset_preview();
        self.serial += 1;
        self.loading = true;
        self.load_started = Some(Instant::now());
        let name = source.name();
        let ext = extension(Path::new(&name));
        self.loading_converter = if matches!(ext.as_str(), "html" | "htm" | "xhtml") {
            None
        } else {
            native_preview::route(&ext)
                .map(|r| r.label.to_owned())
                .or_else(|| {
                    matches!(ext.as_str(), "zst" | "tzst").then(|| "Zstandard stream".to_owned())
                })
        };
        self.source = Some(source.clone());
        if !self.send_request(Request::Load(self.serial, source, self.cancel.clone())) {
            self.loading = false;
            self.load_started = None;
            self.loading_converter = None;
            self.error =
                Some("The preview worker is unavailable. Reopen the desktop to retry.".into());
        }
    }
    fn switch_view(&mut self, slot: ViewSlot) {
        if self.active_slot == slot && !self.alt_loading && self.alt_error.is_none() {
            return;
        }
        self.alt_cancel.cancel();
        self.alt_cancel = Arc::new(native_preview::Cancellation::default());
        self.alt_serial += 1;
        self.alt_loading = false;
        self.alt_started = None;
        self.alt_error = None;
        self.registry_wrap = false;
        self.last_dispatched_find.clear();
        match &slot {
            ViewSlot::Primary => {
                self.active_slot = ViewSlot::Primary;
                if self.texture.is_none()
                    && !self.loading
                    && self.error.is_none()
                    && self.native_fallback_diag.is_none()
                    && matches!(
                        self.decoded.as_ref().map(|d| &d.body),
                        Some(Body::Native(_))
                    )
                {
                    if let Some(document) = self.native_document() {
                        self.load_native_page(document, self.native_page);
                    }
                }
            }
            ViewSlot::Source => {
                self.active_slot = ViewSlot::Source;
                let primary_has_source = matches!(
                    self.decoded.as_ref().map(|d| &d.body),
                    Some(
                        Body::Text(..)
                            | Body::Table(..)
                            | Body::Parameters(..)
                            | Body::Html(_)
                    )
                );
                if primary_has_source {
                    self.text_page = 0;
                    return;
                }
                if self.alt_source.is_none() {
                    if let Some(source) = self.source.clone() {
                        self.alt_loading = true;
                        self.alt_started = Some(Instant::now());
                        if !self.send_request(Request::AltSource(
                            self.alt_serial,
                            source,
                            self.alt_cancel.clone(),
                        )) {
                            self.alt_loading = false;
                            self.alt_started = None;
                            self.alt_error = Some("The file reader is unavailable.".into());
                        }
                    }
                }
            }
            ViewSlot::Hex => {
                self.dismiss_find();
                self.active_slot = ViewSlot::Hex;
                self.alt_hex_text = false;
                if matches!(self.decoded.as_ref().map(|d| &d.body), Some(Body::Bytes(_))) {
                    self.active_slot = ViewSlot::Primary;
                    self.source_text = false;
                    return;
                }
                if self.alt_hex.is_none() {
                    if let Some(source) = self.source.clone() {
                        self.alt_loading = true;
                        self.alt_started = Some(Instant::now());
                        if !self.send_request(Request::AltHex(
                            self.alt_serial,
                            source,
                            self.alt_cancel.clone(),
                        )) {
                            self.alt_loading = false;
                            self.alt_started = None;
                            self.alt_error = Some("The file reader is unavailable.".into());
                        }
                    }
                }
            }
            ViewSlot::Registry(id) => {
                if self.primary_renderer_id.as_deref() == Some(id.as_str()) {
                    self.active_slot = ViewSlot::Primary;
                    return;
                }
                self.active_slot = ViewSlot::Registry(id.clone());
                if !self.alt_views.contains_key(id) {
                    if let Some(source) = self.source.clone() {
                        self.alt_loading = true;
                        self.alt_started = Some(Instant::now());
                        if !self.send_request(Request::AltRegistry(
                            self.alt_serial,
                            source,
                            id.clone(),
                            self.alt_cancel.clone(),
                        )) {
                            self.alt_loading = false;
                            self.alt_started = None;
                            self.alt_error = Some("The preview worker is unavailable.".into());
                        }
                    }
                }
            }
        }
    }
    fn native_document(&self) -> Option<Arc<native_preview::Document>> {
        self.native_document.clone()
    }
    fn load_native_page(&mut self, document: Arc<native_preview::Document>, page: usize) {
        self.cancel.cancel();
        self.cancel = Arc::new(native_preview::Cancellation::default());
        self.serial += 1;
        self.native_page = page;
        self.loading = true;
        self.load_started = Some(Instant::now());
        self.loading_converter = Some(document.kind.to_owned());
        self.cancelled = false;
        self.error = None;
        self.texture = None;
        self.native_info.clear();
        self.image_zoom = 1.0_f32;
        self.image_pan = egui::Vec2::ZERO;
        if !self.send_request(Request::NativePage(
            self.serial,
            document,
            page,
            self.cancel.clone(),
        )) {
            self.loading = false;
            self.load_started = None;
            self.loading_converter = None;
            self.error =
                Some("The preview worker is unavailable. Reopen the desktop to retry.".into());
        }
    }
    fn scan(&mut self, root: &Path) {
        self.scan_cancel.cancel();
        self.scan_cancel = Arc::new(native_preview::Cancellation::default());
        self.serial += 1;
        self.loading = true;
        self.load_started = Some(Instant::now());
        self.loading_converter = None;
        self.initialized = true;
        self.catalog.files.clear();
        self.catalog.note.clear();
        self.catalog_dirs.clear();
        self.catalog_version = self.catalog_version.wrapping_add(1);
        self.sidebar_cache.rows.clear();
        self.sidebar_cache.catalog_version = u64::MAX;
        self.folder.clear();
        self.selected = None;
        self.source = None;
        self.trail.clear();
        self.details = None;
        self.reset_preview();
        let request = Request::Scan(
            self.serial,
            root.into(),
            self.show_hidden,
            self.scan_cancel.clone(),
        );
        if !self.send_request(request) {
            self.loading = false;
            self.load_started = None;
            self.error =
                Some("The file worker is unavailable. Reopen the desktop to retry.".into());
        }
    }
    fn poll(&mut self, ctx: &egui::Context) {
        if let Some((_, at, is_err)) = &self.toast {
            let ttl = if *is_err { 5 } else { 3 };
            if at.elapsed() >= Duration::from_secs(ttl) {
                self.toast = None;
            }
        }
        while let Ok(result) = self.external_rx.try_recv() {
            match result {
                ExternalEvent::Opened(id, result) => {
                    if self.external_pending == Some(id) {
                        self.external_pending = None;
                    }
                    match result {
                        Ok(Some(dir)) => {
                            self.external_files.push(dir);
                            if self.external_files.len() > MAX_EXTERNAL_TEMP_DIRS {
                                let excess = self.external_files.len() - MAX_EXTERNAL_TEMP_DIRS;
                                self.external_files.drain(..excess);
                            }
                        }
                        Ok(None) => {}
                        Err(error) if id == self.external_serial => {
                            self.toast =
                                Some((concise_external_toast(&error), Instant::now(), true));
                            self.external_error = Some(error);
                        }
                        Err(_) => {}
                    }
                }
                ExternalEvent::Failed(id, error) if id == self.external_serial => {
                    self.toast = Some((concise_external_toast(&error), Instant::now(), true));
                    self.external_error = Some(error);
                }
                ExternalEvent::Failed(_, _) => {}
            }
        }
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Response::Catalog(id, result, dirs) if id == self.serial => {
                    self.loading = false;
                    self.load_started = None;
                    self.loading_converter = None;
                    match result {
                        Ok(c) => {
                            self.catalog = c;
                            self.catalog_dirs = dirs;
                            self.catalog_version = self.catalog_version.wrapping_add(1);
                            self.sidebar_cache.rows.clear();
                            self.sidebar_cache.catalog_version = u64::MAX;
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                Response::Preview(id, result) if id == self.serial => {
                    self.loading = false;
                    self.load_started = None;
                    self.loading_converter = None;
                    match result {
                        Ok(Decoded { body, note, meta }) => {
                            if let Some(m) = meta {
                                self.file_meta = Some(m);
                            }
                            if let Body::Parameters(_, _, datasets) = &body {
                                self.table = data_view::TableView::with_header(
                                    datasets.first().and_then(|d| d.header),
                                );
                            }
                            if let Body::Bytes(page) = &body {
                                self.source_text = page.prefer_text;
                            }
                            if matches!(&body, Body::Database(_)) {
                                self.table = data_view::TableView::with_header(Some(true));
                                self.last_dispatched_find.clear();
                            }
                            // Only workspace Markdown renders local `file://` images via egui's
                            // image cache; invalidate only the URIs referenced by this document.
                            if let (Body::Text(text, true), Some(Source::File(path))) =
                                (&body, &self.source)
                            {
                                if let Some(parent) = path.parent() {
                                    document::forget_local_images_for(ctx, text, parent);
                                }
                            }
                            self.primary_renderer_id = match &body {
                                Body::Registry(view) => Some(view.renderer_id().to_owned()),
                                _ => None,
                            };
                            let body = match body {
                                Body::Image(image, info) => {
                                    self.texture = Some(ctx.load_texture(
                                        "artifact-preview",
                                        image,
                                        page_view::SAMPLING,
                                    ));
                                    Body::UploadedImage(info)
                                }
                                other => other,
                            };
                            self.native_document = match &body {
                                Body::Native(document) => Some(document.clone()),
                                _ => None,
                            };
                            self.primary_text_line_starts = match &body {
                                Body::Text(text, _)
                                | Body::Table(_, text)
                                | Body::Parameters(_, text, _)
                                    if text.len() > 64 * 1024 =>
                                {
                                    compute_line_starts(text)
                                }
                                _ => Vec::new(),
                            };
                            self.decoded = Some(Decoded {
                                body,
                                note,
                                meta: None,
                            });
                            if let Some(document) = self.native_document() {
                                self.white_paper = Some(document.white_background);
                                self.image_mat = if document.white_background {
                                    ImageMat::Paper
                                } else {
                                    ImageMat::Dark
                                };
                                self.load_native_page(document, 0);
                            }
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                Response::AltRegistry(id, renderer_id, result) if id == self.alt_serial => {
                    self.alt_loading = false;
                    self.alt_started = None;
                    match result {
                        Ok(Decoded {
                            body: Body::Registry(view),
                            meta,
                            ..
                        }) => {
                            if self.file_meta.is_none() {
                                self.file_meta = meta;
                            }
                            self.alt_views.insert(renderer_id, view);
                            self.alt_error = None;
                        }
                        Ok(_) => {
                            self.alt_error =
                                Some("Renderer returned an unexpected view type.".into());
                        }
                        Err(e) => self.alt_error = Some(e),
                    }
                }
                Response::AltSource(id, result) if id == self.alt_serial => {
                    self.alt_loading = false;
                    self.alt_started = None;
                    match result {
                        Ok(decoded) => {
                            if self.file_meta.is_none() {
                                self.file_meta = decoded.meta.clone();
                            }
                            if let Body::Bytes(page) = &decoded.body {
                                self.alt_source_text = page.prefer_text;
                            }
                            self.alt_source_line_starts = match &decoded.body {
                                Body::Text(text, _) if text.len() > 64 * 1024 => {
                                    compute_line_starts(text)
                                }
                                _ => Vec::new(),
                            };
                            self.alt_source = Some(decoded);
                            self.alt_error = None;
                        }
                        Err(e) => self.alt_error = Some(e),
                    }
                }
                Response::AltHex(id, result) if id == self.alt_serial => {
                    self.alt_loading = false;
                    self.alt_started = None;
                    match result {
                        Ok(Decoded {
                            body: Body::Bytes(page),
                            meta,
                            ..
                        }) => {
                            if self.file_meta.is_none() {
                                self.file_meta = meta;
                            }
                            self.alt_hex = Some(page);
                            self.alt_error = None;
                        }
                        Ok(_) => {
                            self.alt_error = Some("Could not load raw byte page.".into());
                        }
                        Err(e) => self.alt_error = Some(e),
                    }
                }
                Response::BytePage(id, target, result)
                    if (target == BytePageTarget::Primary && id == self.serial)
                        || (target != BytePageTarget::Primary && id == self.alt_serial) =>
                {
                    match target {
                        BytePageTarget::AltHex => {
                            self.alt_loading = false;
                            self.alt_started = None;
                            match result {
                                Ok(page) => {
                                    self.alt_hex = Some(page);
                                    self.alt_error = None;
                                }
                                Err(reason) => self.alt_error = Some(reason),
                            }
                        }
                        BytePageTarget::AltSource => {
                            self.alt_loading = false;
                            self.alt_started = None;
                            match (result, &mut self.alt_source) {
                                (Ok(mut page), Some(view)) => {
                                    page.prefer_text = true;
                                    view.body = Body::Bytes(page);
                                    self.alt_error = None;
                                }
                                (Err(reason), _) => self.alt_error = Some(reason),
                                _ => {}
                            }
                        }
                        BytePageTarget::Primary => {
                            self.loading = false;
                            self.load_started = None;
                            self.loading_converter = None;
                            match (result, &mut self.decoded) {
                                (Ok(page), Some(view)) => view.body = Body::Bytes(page),
                                (Err(reason), _) => self.error = Some(reason),
                                _ => {}
                            }
                        }
                    }
                }
                Response::NativePage(id, result) if id == self.serial => {
                    self.loading = false;
                    self.load_started = None;
                    self.loading_converter = None;
                    match result {
                        Ok(Decoded { body, note, .. }) => {
                            let body = match body {
                                Body::Image(image, info) => {
                                    self.texture = Some(ctx.load_texture(
                                        "native-page",
                                        image,
                                        page_view::SAMPLING,
                                    ));
                                    self.native_info = info.clone();
                                    Body::UploadedImage(info)
                                }
                                other => {
                                    self.texture = None;
                                    if let Some(model) = &mut self.model {
                                        model.reset();
                                    }
                                    if let Body::Parameters(_, _, datasets) = &other {
                                        self.table = data_view::TableView::with_header(
                                            datasets.first().and_then(|d| d.header),
                                        );
                                    }
                                    other
                                }
                            };
                            self.primary_text_line_starts = match &body {
                                Body::Text(text, _)
                                | Body::Table(_, text)
                                | Body::Parameters(_, text, _)
                                    if text.len() > 64 * 1024 =>
                                {
                                    compute_line_starts(text)
                                }
                                _ => Vec::new(),
                            };
                            self.decoded = Some(Decoded {
                                body,
                                note,
                                meta: None,
                            });
                        }
                        Err(error) => {
                            let fallback_slot = if self.native_page == 0 && !self.cancelled {
                                self.file_meta.as_ref().and_then(|meta| {
                                    meta.offers
                                        .iter()
                                        .filter(|o| {
                                            !matches!(
                                                o.group,
                                                RendererGroup::Binary | RendererGroup::Source
                                            )
                                        })
                                        .max_by_key(|o| o.score)
                                        .map(|o| ViewSlot::Registry(o.id.clone()))
                                        .or_else(|| {
                                            meta.offers.iter().max_by_key(|o| o.score).map(|o| {
                                                match o.group {
                                                    RendererGroup::Source => ViewSlot::Source,
                                                    RendererGroup::Binary => ViewSlot::Hex,
                                                    _ => ViewSlot::Registry(o.id.clone()),
                                                }
                                            })
                                        })
                                })
                            } else {
                                None
                            };
                            if let Some(slot) = fallback_slot {
                                self.native_fallback_diag = Some(error);
                                self.error = None;
                                self.switch_view(slot);
                            } else {
                                self.error = Some(error);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    fn preview_kind(&self) -> &str {
        match &self.active_slot {
            ViewSlot::Hex => return "Byte inspector",
            ViewSlot::Source => return "Source text",
            ViewSlot::Registry(id) => {
                if let Some(view) = self.alt_views.get(id) {
                    return view.label();
                }
            }
            ViewSlot::Primary => {}
        }
        if let Some(doc) = &self.native_document {
            return doc.kind;
        }
        match self.decoded.as_ref().map(|d| &d.body) {
            Some(Body::Animation(_)) => "Animated image",
            Some(Body::Image(..) | Body::UploadedImage(_)) => "Image",
            Some(Body::Text(_, true)) => "Markdown document",
            Some(Body::Html(_)) => "HTML document",
            Some(Body::Text(..)) => "Source text",
            Some(Body::Parameters(..)) => "Structured data",
            Some(Body::Table(..)) => "Data table",
            Some(Body::Mesh(_)) => "3D model",
            Some(Body::Archive(..)) => "Archive",
            Some(Body::Wasm(..)) => "WebAssembly interface",
            Some(Body::Database(_)) => "SQLite database",
            Some(Body::Bytes(_)) => "Byte inspector",
            Some(Body::Book(book)) => book.kind,
            Some(Body::Wave(_)) => "Audio waveform",
            Some(Body::Logic(_)) => "Digital logic trace",
            Some(Body::Score(_)) => "MIDI piano roll",
            Some(Body::Stitches(_)) => "Tajima stitch plan",
            Some(Body::Registry(view)) => view.label(),
            _ => "File preview",
        }
    }

    fn active_registry_chips(&self) -> Vec<MetadataChip> {
        match &self.active_slot {
            ViewSlot::Primary => match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Registry(view)) => view.metadata_chips(),
                _ => Vec::new(),
            },
            ViewSlot::Registry(id) => self
                .alt_views
                .get(id)
                .map(|view| view.metadata_chips())
                .unwrap_or_default(),
            ViewSlot::Source | ViewSlot::Hex => Vec::new(),
        }
    }

    fn build_view_pills(&self) -> Vec<(ViewSlot, String, String)> {
        let mut pills: Vec<(ViewSlot, String, String)> = Vec::new();
        let format_id = self
            .file_meta
            .as_ref()
            .map(|m| m.format_id.as_str())
            .unwrap_or("");
        if let Some(decoded) = &self.decoded {
            let (label, tip) = if let (
                Some(doc),
                Body::Native(_) | Body::Image(..) | Body::UploadedImage(_),
            ) = (&self.native_document, &decoded.body)
            {
                ("Rendered".to_owned(), doc.kind.to_owned())
            } else {
                match &decoded.body {
                    Body::Native(doc) => ("Rendered".to_owned(), doc.kind.to_owned()),
                    Body::Image(..) | Body::UploadedImage(_) => {
                        if format_id == "svg" {
                            ("Vector".to_owned(), "Rendered SVG vector preview".to_owned())
                        } else {
                            ("Image".to_owned(), "Raster image viewport".to_owned())
                        }
                    }
                    Body::Animation(_) => {
                        ("Animation".to_owned(), "Animated frame player".to_owned())
                    }
                    Body::Mesh(_) => {
                        ("3D Model".to_owned(), "Interactive 3D mesh viewport".to_owned())
                    }
                    Body::Table(..) => (
                        "Table / Plot".to_owned(),
                        "Interactive table, record inspector, and numeric plot".to_owned(),
                    ),
                    Body::Parameters(..) => (
                        "Parameters".to_owned(),
                        "Structured tree and discovered datasets".to_owned(),
                    ),
                    Body::Archive(..) => {
                        ("Archive".to_owned(), "Browsable package catalog".to_owned())
                    }
                    Body::Wasm(..) => (
                        "Interface".to_owned(),
                        "WebAssembly exports and imports".to_owned(),
                    ),
                    Body::Html(_) => (
                        "Document".to_owned(),
                        "Structured HTML reading view".to_owned(),
                    ),
                    Body::Text(_, true) => ("Document".to_owned(), "Rendered Markdown".to_owned()),
                    Body::Text(_, false) => {
                        ("Source".to_owned(), "Syntax-highlighted source".to_owned())
                    }
                    Body::Book(book) => {
                        (book.kind.to_owned(), format!("Built-in {} view", book.kind))
                    }
                    Body::Database(_) => ("Tables".to_owned(), "Read-only SQLite browser".to_owned()),
                    Body::Wave(_) => ("Waveform".to_owned(), "PCM audio waveform".to_owned()),
                    Body::Score(_) => ("Piano Roll".to_owned(), "MIDI note sequence".to_owned()),
                    Body::Logic(_) => {
                        ("Logic Trace".to_owned(), "Digital waveform trace".to_owned())
                    }
                    Body::Stitches(_) => {
                        ("Stitches".to_owned(), "Tajima DST stitch plan".to_owned())
                    }
                    Body::Bytes(_) => {
                        ("Hex".to_owned(), "Paged hexadecimal and text bytes".to_owned())
                    }
                    Body::Registry(view) => (
                        view.label().to_owned(),
                        format!("Renderer: {}", view.renderer_id()),
                    ),
                }
            };
            pills.push((ViewSlot::Primary, label, tip));
        }

        // Always query the live RendererRegistry alongside the active built-in viewer.
        let mut live_offers: Vec<RendererOffer> = Vec::new();
        if let Some(meta) = &self.file_meta {
            live_offers = renderers::RendererRegistry::standard()
                .match_all(&meta.probe, RenderProfile::FullDesk);
        }
        let primary_body = self.decoded.as_ref().map(|d| &d.body);
        let native_active = self.native_document.is_some();
        for offer in live_offers {
            if self.primary_renderer_id.as_deref() == Some(offer.id.as_str()) {
                continue;
            }
            if matches!(offer.group, RendererGroup::Binary | RendererGroup::Source) {
                continue;
            }
            let duplicated_builtin = match (offer.id.as_str(), primary_body) {
                ("builtin.office", Some(Body::Book(_))) => true,
                ("builtin.sqlite", Some(Body::Database(_))) => true,
                ("builtin.audio_wave", Some(Body::Wave(_))) => true,
                ("builtin.midi_score", Some(Body::Score(_))) => true,
                ("builtin.embroidery", Some(Body::Stitches(_))) => true,
                ("builtin.mesh", Some(Body::Mesh(_))) => true,
                (
                    "builtin.image" | "builtin.svg" | "builtin.animation",
                    Some(Body::Image(..) | Body::UploadedImage(_) | Body::Animation(_)),
                ) if !native_active => true,
                _ => false,
            };
            if duplicated_builtin {
                continue;
            }
            if pills
                .iter()
                .any(|(_, existing, _)| existing.eq_ignore_ascii_case(&offer.label))
            {
                continue;
            }
            pills.push((ViewSlot::Registry(offer.id), offer.label, offer.description));
        }

        let meta_is_text = self.file_meta.as_ref().is_some_and(|m| {
            let binary_magic = matches!(
                m.probe.confidence,
                renderers::ProbeConfidence::MagicBytes
                    | renderers::ProbeConfidence::ContainerInspect
            ) && !m.probe.format_id.eq_ignore_ascii_case("rtf");
            (m.is_text || m.probe.is_text) && !binary_magic
        });
        let primary_has_text = match self.decoded.as_ref().map(|d| &d.body) {
            Some(
                Body::Text(_, true)
                | Body::Html(_)
                | Body::Table(..)
                | Body::Parameters(..),
            ) => true,
            Some(Body::Registry(_)) => meta_is_text,
            _ => false,
        };
        if (meta_is_text || primary_has_text)
            && !pills
                .iter()
                .any(|(_, existing, _)| existing.eq_ignore_ascii_case("source"))
        {
            pills.push((
                ViewSlot::Source,
                "Source".to_owned(),
                "Inspect syntax-highlighted raw source text".to_owned(),
            ));
        }
        if !pills
            .iter()
            .any(|(_, existing, _)| existing.eq_ignore_ascii_case("hex"))
        {
            pills.push((
                ViewSlot::Hex,
                "Hex".to_owned(),
                "Inspect paged hexadecimal bytes without losing the primary view".to_owned(),
            ));
        }
        pills
    }

    fn is_active_hex_view(&self) -> bool {
        match &self.active_slot {
            ViewSlot::Hex => true,
            ViewSlot::Primary => match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Bytes(_)) => true,
                Some(Body::Registry(v)) => v.renderer_id() == "builtin.hex",
                _ => false,
            },
            ViewSlot::Registry(id) => {
                id == "builtin.hex"
                    || self
                        .alt_views
                        .get(id)
                        .is_some_and(|v| v.renderer_id() == "builtin.hex")
            }
            ViewSlot::Source => {
                !matches!(
                    self.decoded.as_ref().map(|d| &d.body),
                    Some(
                        Body::Text(..)
                            | Body::Table(..)
                            | Body::Parameters(..)
                            | Body::Html(_)
                    )
                ) && matches!(
                    self.alt_source.as_ref().map(|d| &d.body),
                    Some(Body::Bytes(_))
                )
            }
        }
    }

    fn active_supports_find(&self) -> bool {
        if self.is_active_hex_view() {
            return false;
        }
        match &self.active_slot {
            ViewSlot::Source => true,
            ViewSlot::Hex => false,
            ViewSlot::Registry(id) => self
                .alt_views
                .get(id)
                .is_some_and(|v| v.capabilities().searchable),
            ViewSlot::Primary => match self.decoded.as_ref().map(|d| &d.body) {
                Some(
                    Body::Text(..)
                    | Body::Table(..)
                    | Body::Database(_)
                    | Body::Archive(..)
                    | Body::Wasm(..)
                    | Body::Html(_)
                    | Body::Book(_),
                ) => true,
                Some(Body::Registry(v)) => v.capabilities().searchable,
                _ => false,
            },
        }
    }

    fn active_view_capabilities(&self) -> (bool, bool, bool, bool) {
        if self.is_active_hex_view() {
            return (false, false, false, false);
        }
        match &self.active_slot {
            ViewSlot::Source => {
                let is_html = matches!(self.decoded.as_ref().map(|d| &d.body), Some(Body::Html(_)));
                let has_text = matches!(
                    self.decoded.as_ref().map(|d| &d.body),
                    Some(Body::Text(..) | Body::Table(..) | Body::Parameters(..))
                ) || matches!(
                    self.alt_source.as_ref().map(|d| &d.body),
                    Some(Body::Text(..))
                );
                (has_text || is_html, self.code_wrap, false, has_text)
            }
            ViewSlot::Hex => (false, false, false, false),
            ViewSlot::Registry(id) => self
                .alt_views
                .get(id)
                .map(|v| {
                    let c = v.capabilities();
                    (
                        c.wrappable,
                        self.registry_wrap,
                        c.zoomable && !v.has_own_hud(),
                        c.copyable,
                    )
                })
                .unwrap_or((false, false, false, false)),
            ViewSlot::Primary => match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Registry(v)) => {
                    let c = v.capabilities();
                    (
                        c.wrappable,
                        self.registry_wrap,
                        c.zoomable && !v.has_own_hud(),
                        c.copyable,
                    )
                }
                Some(Body::Text(_, false)) => (true, self.code_wrap, false, true),
                Some(Body::Html(_)) => (true, self.code_wrap, false, false),
                Some(Body::Book(book)) => (
                    false,
                    false,
                    false,
                    book.active_plain_text(&self.office).is_some(),
                ),
                Some(
                    Body::Text(_, true)
                        | Body::Table(..)
                        | Body::Parameters(..)
                        | Body::Mesh(_),
                ) => (false, false, false, true),
                _ => (false, false, false, false),
            },
        }
    }

    fn active_registry_find_status(&self) -> Option<(usize, usize)> {
        match &self.active_slot {
            ViewSlot::Primary => match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Registry(v)) => v.find_status(),
                _ => None,
            },
            ViewSlot::Registry(id) => self.alt_views.get(id).and_then(|v| v.find_status()),
            _ => None,
        }
    }

    fn active_registry_find_capped(&self) -> bool {
        match &self.active_slot {
            ViewSlot::Primary => match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Registry(v)) => v.find_matches_capped(),
                _ => false,
            },
            ViewSlot::Registry(id) => self
                .alt_views
                .get(id)
                .is_some_and(|v| v.find_matches_capped()),
            _ => false,
        }
    }

    fn is_active_registry_view(&self) -> bool {
        match &self.active_slot {
            ViewSlot::Primary => {
                matches!(self.decoded.as_ref().map(|d| &d.body), Some(Body::Registry(_)))
            }
            ViewSlot::Registry(id) => self.alt_views.contains_key(id),
            _ => false,
        }
    }

    fn dispatch_registry_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match &self.active_slot {
            ViewSlot::Primary => {
                if let Some(Body::Registry(view)) = self.decoded.as_mut().map(|d| &mut d.body) {
                    view.on_command(cmd, ctx);
                }
            }
            ViewSlot::Registry(id) => {
                if let Some(view) = self.alt_views.get_mut(id) {
                    view.on_command(cmd, ctx);
                }
            }
            _ => {}
        }
    }

    fn dispatch_registry_find_step(&mut self, step: i32) {
        match &self.active_slot {
            ViewSlot::Primary => {
                if let Some(Body::Registry(view)) = self.decoded.as_mut().map(|d| &mut d.body) {
                    if step > 0 {
                        view.find_next();
                    } else if step < 0 {
                        view.find_prev();
                    }
                }
            }
            ViewSlot::Registry(id) => {
                if let Some(view) = self.alt_views.get_mut(id) {
                    if step > 0 {
                        view.find_next();
                    } else if step < 0 {
                        view.find_prev();
                    }
                }
            }
            _ => {}
        }
    }

    fn active_copyable_text(&self) -> Option<(String, &'static str)> {
        match &self.active_slot {
            ViewSlot::Source => match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Text(text, _)) => Some((text.clone(), "Copied source")),
                Some(Body::Table(_, text)) => Some((text.clone(), "Copied raw table")),
                Some(Body::Parameters(_, text, _)) => Some((text.clone(), "Copied JSON")),
                _ => match self.alt_source.as_ref().map(|d| &d.body) {
                    Some(Body::Text(text, _)) => Some((text.clone(), "Copied source")),
                    _ => None,
                },
            },
            ViewSlot::Primary => match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Text(text, _)) => Some((text.clone(), "Copied source")),
                Some(Body::Table(_, text)) => Some((text.clone(), "Copied raw table")),
                Some(Body::Parameters(_, text, _)) => Some((text.clone(), "Copied JSON")),
                Some(Body::Book(book)) => book
                    .active_plain_text(&self.office)
                    .map(|text| (text, "Copied text")),
                Some(Body::Mesh(mesh)) => Some((mesh.copy_summary(), "Copied model dimensions")),
                _ => None,
            },
            _ => None,
        }
    }

    /// Single sleek 32px hairline bar merging optional header identity, multi-view switcher
    /// pills (capped at 4 + overflow menu), contextual capability controls, Find, and `[⋯]`.
    /// Returns `true` when the user clicked Back to archive.
    fn render_switcher_bar(&mut self, ui: &mut egui::Ui, show_header: bool) -> bool {
        let Some(source) = self.source.clone() else {
            return false;
        };
        let pills = self.build_view_pills();
        let show_archive_back = !self.trail.is_empty() && !self.host_owns_actions;
        let show_actions_menu = !self.host_owns_actions;
        let searchable = self.active_supports_find();
        let (can_wrap, wrap_active, can_fit, can_copy) = self.active_view_capabilities();
        let has_json_datasets = self.active_slot == ViewSlot::Primary
            && matches!(
                self.decoded.as_ref().map(|d| &d.body),
                Some(Body::Parameters(_, _, datasets)) if !datasets.is_empty()
            );
        let is_media = category(Path::new(&source.name())) == 8
            || self.native_document.as_ref().is_some_and(|d| d.media)
            || match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Wave(_) | Body::Score(_)) => true,
                Some(Body::Registry(v)) => {
                    matches!(v.renderer_id(), "builtin.audio_wave" | "builtin.midi_score")
                }
                _ => false,
            };
        let is_hex_view = self.is_active_hex_view();
        let has_any_right_action = is_media
            || has_json_datasets
            || can_wrap
            || can_fit
            || can_copy
            || searchable
            || self.toast.is_some()
            || (is_hex_view && self.file_meta.is_some());
        if (pills.is_empty() && !show_header && !show_archive_back)
            || (!show_header
                && !show_archive_back
                && !show_actions_menu
                && pills.len() <= 1
                && !has_any_right_action)
        {
            return false;
        }
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let can_ext = self.external_pending.is_none();
        let name = source.name();
        let source_label = source.label();
        let header_pres = self
            .file_meta
            .as_ref()
            .map(|m| m.probe.presentation)
            .unwrap_or_else(|| renderers::probe_path(&name, None));
        let header_tag = self
            .file_meta
            .as_ref()
            .filter(|m| !m.format_id.is_empty())
            .map(|m| m.format_id.to_uppercase())
            .unwrap_or_else(|| header_pres.tag.to_owned());
        let native_doc_diag = self
            .native_document
            .as_ref()
            .map(|d| (d.summary.clone(), d.diagnostics.clone()));
        let fallback_diag = self.native_fallback_diag.clone();
        let details_copy = self.details.clone();
        let has_meta = self.file_meta.is_some();
        let instance_id = self.instance_id;
        let bar_avail_w = ui.available_width();
        let narrow_switcher = pills.len() > 1 && bar_avail_w < NARROW_SWITCHER_THRESHOLD_PX;

        // Cap visible view switcher pills at 4; put any extras in compact `▾` overflow menu.
        let mut visible_indices: Vec<usize> = Vec::with_capacity(4);
        let mut overflow_indices: Vec<usize> = Vec::new();
        if pills.len() <= 4 {
            visible_indices.extend(0..pills.len());
        } else {
            let active_idx = pills.iter().position(|(slot, _, _)| slot == &self.active_slot);
            if let Some(aidx) = active_idx.filter(|&i| i >= 4) {
                visible_indices.extend([0, 1, 2, aidx]);
                for i in 3..pills.len() {
                    if i != aidx {
                        overflow_indices.push(i);
                    }
                }
            } else {
                visible_indices.extend(0..4);
                overflow_indices.extend(4..pills.len());
            }
        }

        let mut back = false;
        let mut clicked_slot: Option<ViewSlot> = None;
        let mut toggle_wrap = false;
        let mut trigger_fit = false;
        let mut trigger_copy = false;
        let mut toggle_find = false;
        let mut do_reload = false;
        let mut do_bytes = false;
        let mut do_external: Option<(Source, OpenWith)> = None;
        let mut do_copy_path = false;
        let mut do_open_info = false;
        let active_slot = self.active_slot.clone();

        let bar = egui::Frame::new()
            .fill(p.header)
            .inner_margin(egui::Margin::symmetric(10, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.spacing_mut().interact_size.y = 22.0_f32;
                egui::Sides::new()
                    .height(24.0_f32)
                    .shrink_left()
                    .spacing(8.0_f32)
                    .show(
                        ui,
                        |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                if show_archive_back {
                                    let back_btn = egui::Button::new(
                                        egui::RichText::new("← Archive")
                                            .size(11.5_f32)
                                            .color(p.text),
                                    )
                                    .fill(p.panel)
                                    .stroke(egui::Stroke::new(0.75_f32, p.border))
                                    .corner_radius(5)
                                    .min_size(egui::vec2(0.0_f32, 22.0_f32));
                                    if ui
                                        .add(back_btn)
                                        .on_hover_text("Return to enclosing archive")
                                        .clicked()
                                    {
                                        back = true;
                                    }
                                }
                                if show_header {
                                    format_tag_pill(
                                        ui,
                                        &header_tag,
                                        header_pres.color,
                                        p,
                                        dark,
                                    );
                                    let avail = ui.available_width().max(24.0_f32);
                                    let max_name_w = if pills.is_empty() {
                                        avail
                                    } else if narrow_switcher {
                                        (avail * 0.38_f32).clamp(64.0_f32, 148.0_f32).min(avail)
                                    } else {
                                        (avail * 0.42_f32).clamp(80.0_f32, 280.0_f32).min(avail)
                                    };
                                    let display_name = theme::elide_filename_to_width(
                                        ui,
                                        &name,
                                        (max_name_w - 4.0_f32).max(20.0_f32),
                                        |s| design::semibold(s, 12.5_f32).color(p.text),
                                    );
                                    let natural_w = egui::WidgetText::from(
                                        design::semibold(display_name.as_ref(), 12.5_f32)
                                            .color(p.text),
                                    )
                                    .into_galley(
                                        ui,
                                        Some(egui::TextWrapMode::Extend),
                                        f32::INFINITY,
                                        egui::FontSelection::Default,
                                    )
                                    .size()
                                    .x
                                        + 4.0_f32;
                                    ui.add_sized(
                                        [natural_w.min(max_name_w), 20.0_f32],
                                        egui::Label::new(
                                            design::semibold(display_name.as_ref(), 12.5_f32)
                                                .color(p.text),
                                        )
                                        .truncate()
                                        .halign(egui::Align::Min),
                                    )
                                    .on_hover_text(&source_label);
                                    if !pills.is_empty() {
                                        bar_hairline_sep(ui, p);
                                    }
                                }

                                if narrow_switcher {
                                    let active_label = pills
                                        .iter()
                                        .find(|(slot, _, _)| slot == &active_slot)
                                        .map(|(_, label, _)| label.as_str())
                                        .unwrap_or_else(|| pills[0].1.as_str());
                                    let btn_label = format!("View: {active_label} ▾");
                                    let fill = p.selection;
                                    let fg = p.ink_on(p.accent, fill);
                                    let stroke_col = fg.gamma_multiply(0.55_f32);
                                    let compact_btn = ui
                                        .add(
                                            egui::Button::new(
                                                design::semibold(btn_label, 11.5_f32).color(fg),
                                            )
                                            .fill(fill)
                                            .stroke(egui::Stroke::new(0.9_f32, stroke_col))
                                            .corner_radius(5)
                                            .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Switch active file view");
                                    let popup_id =
                                        ui.id().with(("narrow-view-switcher", instance_id));
                                    egui::Popup::from_toggle_button_response(&compact_btn)
                                        .id(popup_id)
                                        .gap(4.0_f32)
                                        .close_behavior(
                                            egui::PopupCloseBehavior::CloseOnClickOutside,
                                        )
                                        .width(200.0_f32)
                                        .show(|ui| {
                                            ui.spacing_mut().item_spacing.y = 2.0_f32;
                                            for (slot, label, tip) in &pills {
                                                let active = &active_slot == slot;
                                                let row_label = if active {
                                                    format!("✓  {label}")
                                                } else {
                                                    format!("    {label}")
                                                };
                                                let rich = if active {
                                                    design::semibold(row_label, 12.0_f32)
                                                        .color(p.ink(p.accent))
                                                } else {
                                                    design::medium(row_label, 12.0_f32)
                                                        .color(p.text)
                                                };
                                                let resp = ui
                                                    .add(
                                                        egui::Button::new(rich)
                                                            .frame(false)
                                                            .min_size(egui::vec2(
                                                                ui.available_width(),
                                                                24.0_f32,
                                                            )),
                                                    )
                                                    .on_hover_cursor(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                let resp = if tip.is_empty() {
                                                    resp
                                                } else {
                                                    resp.on_hover_text(tip)
                                                };
                                                if resp.clicked() {
                                                    if !active {
                                                        clicked_slot = Some(slot.clone());
                                                    }
                                                    ui.close();
                                                }
                                            }
                                        });
                                } else {
                                    for &idx in &visible_indices {
                                        let (slot, label, tip) = &pills[idx];
                                        let active = &active_slot == slot;
                                        let fill = if active { p.selection } else { p.field };
                                        let fg = if active {
                                            p.ink_on(p.accent, fill)
                                        } else {
                                            p.ink_on(p.muted, fill)
                                        };
                                        let stroke_col = if active {
                                            fg.gamma_multiply(0.55_f32)
                                        } else {
                                            p.hairline
                                        };
                                        let rt = if active {
                                            design::semibold(label, 11.5_f32).color(fg)
                                        } else {
                                            design::medium(label, 11.5_f32).color(fg)
                                        };
                                        let resp = ui
                                            .add(
                                                egui::Button::new(rt)
                                                    .fill(fill)
                                                    .stroke(egui::Stroke::new(
                                                        if active { 0.9_f32 } else { 0.75_f32 },
                                                        stroke_col,
                                                    ))
                                                    .corner_radius(5)
                                                    .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                                    .wrap_mode(egui::TextWrapMode::Extend),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(tip);
                                        if resp.clicked() {
                                            clicked_slot = Some(slot.clone());
                                        }
                                    }

                                    if !overflow_indices.is_empty() {
                                        let more_lbl = format!("+{} ▾", overflow_indices.len());
                                        ui.menu_button(
                                            design::medium(more_lbl, 11.5_f32).color(p.muted),
                                            |ui| {
                                                ui.set_min_width(160.0_f32);
                                                for &idx in &overflow_indices {
                                                    let (slot, label, tip) = &pills[idx];
                                                    let active = &active_slot == slot;
                                                    if ui
                                                        .selectable_label(active, label)
                                                        .on_hover_text(tip)
                                                        .clicked()
                                                    {
                                                        clicked_slot = Some(slot.clone());
                                                        ui.close();
                                                    }
                                                }
                                            },
                                        );
                                    }
                                }
                            });
                        },
                        |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0_f32;
                                if is_media {
                                    let play_btn = egui::Button::new(
                                        design::semibold("▶ Play", 11.0_f32)
                                            .color(p.ink_on(p.accent, p.field)),
                                    )
                                    .fill(p.field)
                                    .stroke(egui::Stroke::new(0.75_f32, p.hairline))
                                    .corner_radius(5)
                                    .min_size(egui::vec2(0.0_f32, 22.0_f32));
                                    if ui
                                        .add_enabled(can_ext, play_btn)
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Play in external media player")
                                        .clicked()
                                    {
                                        let how = match self.decoded.as_ref().map(|d| &d.body) {
                                            Some(Body::Score(_)) => OpenWith::Default,
                                            Some(Body::Registry(v))
                                                if v.renderer_id() == "builtin.midi_score" =>
                                            {
                                                OpenWith::Default
                                            }
                                            _ => OpenWith::Player,
                                        };
                                        do_external = Some((source.clone(), how));
                                    }
                                }
                                if has_json_datasets {
                                    let plot_on = self.data_mode == 1;
                                    if slim_bar_btn(
                                        ui,
                                        if plot_on { "Tree" } else { "Plot" },
                                        plot_on,
                                        p,
                                    )
                                    .on_hover_text(if plot_on {
                                        "Switch to structured parameter tree"
                                    } else {
                                        "Switch to discovered dataset table & plot"
                                    })
                                    .clicked()
                                    {
                                        self.data_mode = if plot_on { 0 } else { 1 };
                                    }
                                }
                                if can_wrap
                                    && slim_bar_btn(ui, "Wrap", wrap_active, p)
                                        .on_hover_text("Toggle soft line wrapping")
                                        .clicked()
                                {
                                    toggle_wrap = true;
                                }
                                if can_fit
                                    && slim_bar_btn(ui, "Fit", false, p)
                                        .on_hover_text("Reset zoom to fit view")
                                        .clicked()
                                {
                                    trigger_fit = true;
                                }
                                if can_copy
                                    && slim_bar_btn(ui, "Copy", false, p)
                                        .on_hover_text("Copy view contents to clipboard")
                                        .clicked()
                                {
                                    trigger_copy = true;
                                }
                                if searchable
                                    && slim_bar_icon_btn(ui, theme::Icon::Search, self.find_open, p)
                                        .on_hover_text("Find in view (Ctrl+F)")
                                        .clicked()
                                {
                                    toggle_find = true;
                                }

                                // Docked File Info & Provenance pill (never floats over document/code/notebook content)
                                self.render_docked_info_pill(ui, bar_avail_w);

                                // Overflow `[⋯]` popover menu: Actions, Open external, Copy path, Diagnostics, File info
                                if show_actions_menu {
                                ui.menu_button(
                                    design::semibold("⋯", 13.0_f32).color(p.muted),
                                    |ui| {
                                        ui.set_min_width(210.0_f32);
                                        if ui.button("Reload preview").clicked() {
                                            do_reload = true;
                                            ui.close();
                                        }
                                        if self.active_slot != ViewSlot::Hex
                                            && ui.button("Inspect bytes (Hex)").clicked()
                                        {
                                            do_bytes = true;
                                            ui.close();
                                        }
                                        if ui.button("Copy file path").clicked() {
                                            do_copy_path = true;
                                            ui.close();
                                        }
                                        ui.separator();
                                        if ui
                                            .add_enabled(
                                                can_ext,
                                                egui::Button::new("Open in external application"),
                                            )
                                            .clicked()
                                        {
                                            do_external =
                                                Some((source.clone(), OpenWith::Default));
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(can_ext, egui::Button::new("Open with…"))
                                            .clicked()
                                        {
                                            do_external =
                                                Some((source.clone(), OpenWith::Choose));
                                            ui.close();
                                        }
                                        if let Source::File(path) = &source {
                                            if ui
                                                .add_enabled(
                                                    can_ext,
                                                    egui::Button::new("Open containing folder"),
                                                )
                                                .clicked()
                                            {
                                                if let Some(parent) = path.parent() {
                                                    do_external = Some((
                                                        Source::File(parent.into()),
                                                        OpenWith::Default,
                                                    ));
                                                }
                                                ui.close();
                                            }
                                        }
                                        if has_meta {
                                            ui.separator();
                                            if ui.button("File info & provenance…").clicked() {
                                                do_open_info = true;
                                                ui.close();
                                            }
                                        }
                                        let has_diag = native_doc_diag.is_some()
                                            || fallback_diag.is_some()
                                            || details_copy.is_some();
                                        if has_diag {
                                            ui.separator();
                                            ui.menu_button("Diagnostics", |ui| {
                                                ui.set_max_width(420.0_f32);
                                                if let Some(ref fb) = fallback_diag {
                                                    ui.label(
                                                        design::semibold(
                                                            "Native converter fallback",
                                                            theme::SMALL_TEXT,
                                                        )
                                                        .color(p.text),
                                                    );
                                                    egui::ScrollArea::vertical()
                                                        .id_salt("menu-fb-diag")
                                                        .max_height(120.0_f32)
                                                        .show(ui, |ui| {
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(fb)
                                                                        .monospace()
                                                                        .size(11.0_f32),
                                                                )
                                                                .wrap()
                                                                .selectable(true),
                                                            );
                                                        });
                                                    if ui.small_button("Copy diagnostics").clicked()
                                                    {
                                                        ui.ctx().copy_text(fb.clone());
                                                        ui.close();
                                                    }
                                                }
                                                if let Some((ref summary, ref diag)) =
                                                    native_doc_diag
                                                {
                                                    if !summary.is_empty() {
                                                        ui.add(egui::Label::new(summary).wrap());
                                                    }
                                                    if !diag.trim().is_empty() {
                                                        ui.separator();
                                                        egui::ScrollArea::vertical()
                                                            .id_salt("menu-native-diag")
                                                            .max_height(140.0_f32)
                                                            .show(ui, |ui| {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(diag)
                                                                            .monospace()
                                                                            .size(11.0_f32),
                                                                    )
                                                                    .wrap()
                                                                    .selectable(true),
                                                                );
                                                            });
                                                    }
                                                }
                                                if let Some(ref det) = details_copy {
                                                    ui.separator();
                                                    ui.label(
                                                        design::semibold(
                                                            "Source & qualifications",
                                                            theme::SMALL_TEXT,
                                                        )
                                                        .color(p.text),
                                                    );
                                                    egui::ScrollArea::vertical()
                                                        .id_salt("menu-details-diag")
                                                        .max_height(140.0_f32)
                                                        .show(ui, |ui| {
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(det)
                                                                        .monospace()
                                                                        .size(11.0_f32),
                                                                )
                                                                .wrap()
                                                                .selectable(true),
                                                            );
                                                        });
                                                }
                                            });
                                        }
                                    },
                                );
                                }
                            });
                        },
                    );
            });
        // Crisp 1px bottom hairline instead of a chunky rounded card border or vertical spacer.
        let r = bar.response.rect;
        ui.painter().line_segment(
            [r.left_bottom(), r.right_bottom()],
            egui::Stroke::new(1.0_f32, p.hairline),
        );

        if let Some(slot) = clicked_slot {
            self.switch_view(slot);
        }
        if toggle_wrap {
            if self.is_active_registry_view() {
                self.registry_wrap = !self.registry_wrap;
                self.dispatch_registry_command(ViewCommand::ToggleWrap, ui.ctx());
            } else {
                self.code_wrap = !self.code_wrap;
            }
        }
        if trigger_fit {
            self.dispatch_registry_command(ViewCommand::ResetZoom, ui.ctx());
        }
        if trigger_copy {
            if self.is_active_registry_view() {
                self.dispatch_registry_command(ViewCommand::Copy, ui.ctx());
                self.toast = Some(("Copied".into(), Instant::now(), false));
            } else if let Some((text, msg)) = self.active_copyable_text() {
                ui.ctx().copy_text(text);
                self.toast = Some((msg.into(), Instant::now(), false));
            }
        }
        if toggle_find {
            if self.find_open {
                self.dismiss_find();
            } else {
                self.focus_find();
            }
        }
        if do_bytes {
            self.switch_view(ViewSlot::Hex);
        }
        if do_reload {
            self.load(source);
        }
        if do_copy_path {
            ui.ctx().copy_text(source_label);
            self.toast = Some(("Copied path".into(), Instant::now(), false));
        }
        if let Some((src, how)) = do_external {
            self.open_in(ui.ctx(), src, how);
        }
        if do_open_info {
            self.open_info_popover = true;
            ui.ctx().request_repaint();
        }
        back
    }

    fn active_searchable_text(&self) -> Option<&str> {
        match &self.active_slot {
            ViewSlot::Primary => match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Text(text, _)) => Some(text.as_str()),
                _ => None,
            },
            ViewSlot::Source => match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Text(text, _))
                | Some(Body::Table(_, text))
                | Some(Body::Parameters(_, text, _)) => Some(text.as_str()),
                _ => match self.alt_source.as_ref().map(|d| &d.body) {
                    Some(Body::Text(text, _)) => Some(text.as_str()),
                    _ => None,
                },
            },
            _ => None,
        }
    }

    /// Floating Top-Right `Ctrl+F` Find Overlay (0px vertical shift on the viewport).
    fn render_find_overlay(&mut self, ui: &mut egui::Ui, viewport_rect: egui::Rect) {
        if !self.find_open || viewport_rect.width() < 160.0_f32 || viewport_rect.height() < 44.0_f32
        {
            return;
        }
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let mut close_find = false;
        let mut step: i32 = 0;
        let mut query_changed = false;

        let text_match_info: Option<(usize, usize, usize, bool)> =
            self.active_searchable_text().and_then(|text| {
                let q = self.find_query.trim();
                if q.is_empty() {
                    return None;
                }
                let mut hits = find_matching_lines(text, q, MAX_TEXT_FIND_HITS + 1);
                let capped = hits.len() > MAX_TEXT_FIND_HITS;
                if capped {
                    hits.truncate(MAX_TEXT_FIND_HITS);
                }
                if hits.is_empty() {
                    return Some((0, 0, 0, false));
                }
                let idx = self.find_match_idx % hits.len();
                let (line_no, byte_off, _) = hits[idx];
                Some((hits.len(), line_no, byte_off, capped))
            });
        let reg_status = self.active_registry_find_status();
        let reg_capped = self.active_registry_find_capped();
        let is_reg = self.is_active_registry_view();
        let table_status = (self.active_slot == ViewSlot::Primary)
            .then(|| match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Table(rows, _)) => self.table.filter_match_count(rows),
                Some(Body::Database(page)) => self.table.filter_match_count(&page.rows),
                _ => None,
            })
            .flatten();
        let book_matches = (self.active_slot == ViewSlot::Primary)
            .then(|| match self.decoded.as_ref().map(|d| &d.body) {
                Some(Body::Book(book)) => book.find_match_count(&self.office),
                _ => None,
            })
            .flatten();

        let status_label: Option<(String, bool)> =
            if let Some((total, line_no, _, capped)) = text_match_info {
                if total == 0 {
                    Some(("0/0".into(), true))
                } else {
                    let cur = (self.find_match_idx % total) + 1;
                    let suffix = if capped { "+" } else { "" };
                    Some((format!("{cur}/{total}{suffix} · L{line_no}"), false))
                }
            } else if let Some((cur, total)) = reg_status {
                if total == 0 {
                    Some(("0/0".into(), true))
                } else {
                    let suffix = if reg_capped { "+" } else { "" };
                    Some((format!("{cur}/{total}{suffix}"), false))
                }
            } else if let Some((cur, total)) = table_status {
                if total == 0 {
                    Some(("0/0".into(), true))
                } else {
                    Some((format!("{cur}/{total}"), false))
                }
            } else if let Some(total) = book_matches {
                if total == 0 {
                    Some(("0/0".into(), true))
                } else {
                    Some((format!("{total}"), false))
                }
            } else {
                None
            };
        let has_nav = text_match_info.is_some_and(|(tot, _, _, _)| tot > 0)
            || reg_status.is_some_and(|(_, tot)| tot > 0)
            || table_status.is_some_and(|(_, tot)| tot > 0);

        // Offset left by 14pt beyond the normal 10pt margin (24pt total) so the `×`
        // button never overlaps a right-edge vertical scrollbar track.
        let overlay_w = (viewport_rect.width() - FIND_OVERLAY_RIGHT_INSET_PX - 8.0_f32)
            .clamp(128.0_f32, 340.0_f32);
        let overlay_h = FIND_OVERLAY_HEIGHT_PX;
        let overlay_rect = egui::Rect::from_min_size(
            egui::pos2(
                (viewport_rect.right() - FIND_OVERLAY_RIGHT_INSET_PX - overlay_w)
                    .max(viewport_rect.left() + 8.0_f32),
                viewport_rect.top() + 8.0_f32,
            ),
            egui::vec2(overlay_w, overlay_h),
        );
        let glass_bg = if dark {
            egui::Color32::from_rgba_unmultiplied(32, 34, 38, 240)
        } else {
            egui::Color32::from_rgba_unmultiplied(252, 250, 245, 244)
        };
        let glass_border = p.border.lerp_to_gamma(p.accent, 0.25_f32);

        ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt(("artifact-find-overlay", self.instance_id))
                .max_rect(overlay_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                egui::Frame::new()
                    .fill(glass_bg)
                    .stroke(egui::Stroke::new(1.0_f32, glass_border))
                    .corner_radius(7)
                    .shadow(p.elevated_shadow())
                    .inner_margin(egui::Margin::symmetric(7, 4))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                        ui.spacing_mut().interact_size.y = 22.0_f32;
                        let reserved = 24.0_f32
                            + if has_nav { 44.0_f32 } else { 0.0_f32 }
                            + status_label.as_ref().map_or(0.0_f32, |(s, _)| {
                                (s.len() as f32) * 6.5_f32 + 12.0_f32
                            });
                        let input_w = (overlay_w - 22.0_f32 - reserved).clamp(56.0_f32, 190.0_f32);
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.find_query)
                                .hint_text("Find in view…")
                                .desired_width(input_w),
                        );
                        if self.focus_find_input {
                            resp.request_focus();
                            self.focus_find_input = false;
                        }
                        if resp.changed() {
                            self.find_match_idx = 0;
                            query_changed = true;
                        }
                        let key_from_input = resp.has_focus() || resp.lost_focus();
                        if key_from_input
                            && ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                            })
                        {
                            close_find = true;
                        }
                        if key_from_input {
                            if ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::SHIFT, egui::Key::Enter)
                            }) {
                                step = -1;
                                resp.request_focus();
                            } else if ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            }) {
                                step = 1;
                                resp.request_focus();
                            }
                        }
                        if let Some((ref label, empty)) = status_label {
                            let col = if empty {
                                p.ink_on(theme::ACCENT, glass_bg)
                            } else {
                                p.muted
                            };
                            ui.label(
                                egui::RichText::new(label)
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(col),
                            );
                        }
                        if has_nav {
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("▲").size(10.0_f32).color(p.text),
                                    )
                                    .fill(egui::Color32::TRANSPARENT)
                                    .stroke(egui::Stroke::NONE)
                                    .min_size(egui::vec2(18.0_f32, 20.0_f32)),
                                )
                                .on_hover_text("Previous match (Shift+Enter)")
                                .clicked()
                            {
                                step = -1;
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("▼").size(10.0_f32).color(p.text),
                                    )
                                    .fill(egui::Color32::TRANSPARENT)
                                    .stroke(egui::Stroke::NONE)
                                    .min_size(egui::vec2(18.0_f32, 20.0_f32)),
                                )
                                .on_hover_text("Next match (Enter)")
                                .clicked()
                            {
                                step = 1;
                            }
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("×").size(12.5_f32).color(p.muted),
                                )
                                .fill(egui::Color32::TRANSPARENT)
                                .stroke(egui::Stroke::NONE)
                                .min_size(egui::vec2(18.0_f32, 20.0_f32)),
                            )
                            .on_hover_text("Close find (Esc)")
                            .clicked()
                        {
                            close_find = true;
                        }
                    });
            },
        );

        if query_changed && is_reg {
            self.dispatch_registry_command(ViewCommand::Find(self.find_query.clone()), ui.ctx());
            self.last_dispatched_find = self.find_query.clone();
        }
        if step != 0 {
            if is_reg {
                self.dispatch_registry_find_step(step);
            } else if let Some((total, _, _, _)) = text_match_info {
                if total > 0 {
                    self.find_match_idx = if step > 0 {
                        (self.find_match_idx + 1) % total
                    } else {
                        (self.find_match_idx + total.saturating_sub(1)) % total
                    };
                    self.find_scroll_pending = true;
                    if let Some(text) = self.active_searchable_text() {
                        let hits = find_matching_lines(text, &self.find_query, MAX_TEXT_FIND_HITS);
                        if let Some(&(_, offset, _)) = hits.get(self.find_match_idx) {
                            if text.len() > 64 * 1024 {
                                self.text_page = offset / (12 * 1024);
                            }
                        }
                    }
                }
            } else if table_status.is_some_and(|(_, tot)| tot > 0) {
                let rows = self.decoded.as_ref().and_then(|d| match &d.body {
                    Body::Table(rows, _) => Some(rows.as_slice()),
                    Body::Database(page) => Some(page.rows.as_slice()),
                    _ => None,
                });
                if let Some(rows) = rows {
                    if step > 0 {
                        self.table.find_next(rows);
                    } else {
                        self.table.find_prev(rows);
                    }
                }
            }
        } else if query_changed {
            self.find_scroll_pending = !self.find_query.trim().is_empty();
            if let Some((total, _, offset, _)) = text_match_info {
                if total > 0 {
                    if let Some(text) = self.active_searchable_text() {
                        if text.len() > 64 * 1024 {
                            self.text_page = offset / (12 * 1024);
                        }
                    }
                }
            }
        }

        if close_find {
            self.dismiss_find();
        }
        if step != 0 || query_changed || close_find {
            ui.ctx().request_repaint();
        }
    }

    /// Docked 22px header-bar File Info & Provenance pill (`14.2 KiB · UTF-8` + vector info icon,
    /// or compact icon-only button on narrow panes) opening a crisp File Info & Provenance Popover.
    /// Docked directly in the slim chrome bar so it NEVER floats over document, notebook, hex, or diff content.
    fn render_docked_info_pill(&mut self, ui: &mut egui::Ui, bar_avail_w: f32) {
        if self.source.is_none() {
            return;
        }
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let toast_info = self
            .toast
            .as_ref()
            .map(|(msg, _, is_err)| (msg.clone(), *is_err));
        if toast_info.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }

        if let Some((msg, is_err)) = &toast_info {
            let tone = if *is_err { theme::ACCENT } else { theme::GREEN };
            let t_bg = p
                .panel
                .lerp_to_gamma(tone, if dark { 0.24_f32 } else { 0.16_f32 });
            let t_fg = p.ink_on(tone, t_bg);
            egui::Frame::new()
                .fill(t_bg)
                .stroke(egui::Stroke::new(0.75_f32, t_fg.gamma_multiply(0.45_f32)))
                .corner_radius(11)
                .inner_margin(egui::Margin::symmetric(8, 2))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(msg)
                            .monospace()
                            .size(10.5_f32)
                            .color(t_fg),
                    );
                });
        }

        let Some(meta) = self.file_meta.clone() else {
            return;
        };
        let source_name = self
            .source
            .as_ref()
            .map(Source::name)
            .unwrap_or_default();
        let source_label = self
            .source
            .as_ref()
            .map(Source::label)
            .unwrap_or_default();
        let snapshot_sha = match &self.source {
            Some(Source::Snapshot { sha256, .. }) => Some(sha256.clone()),
            _ => None,
        };

        let compact = bar_avail_w < 560.0_f32;
        let short_encoding = match meta.encoding {
            "ASCII / UTF-8" => "UTF-8",
            other => other,
        };
        let pill_summary = format!("{} · {}", size_label(meta.size), short_encoding);
        let pill_h = INFO_PILL_HEIGHT_PX;
        let alloc_pill_w = if compact {
            24.0_f32
        } else {
            let measured_summary_w = egui::WidgetText::from(
                egui::RichText::new(&pill_summary)
                    .monospace()
                    .size(10.5_f32),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            )
            .size()
            .x;
            (measured_summary_w + 30.0_f32)
                .ceil()
                .clamp(82.0_f32, 220.0_f32)
        };

        let info_popup_id = ui.id().with(("artifact-file-info-popover", self.instance_id));
        let popup_open = egui::Popup::is_id_open(ui.ctx(), info_popup_id);
        let mut copied_toast: Option<String> = None;

        let (pill_rect, pill_resp) =
            ui.allocate_exact_size(egui::vec2(alloc_pill_w, pill_h), egui::Sense::click());
        pill_resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                true,
                format!("File info: {pill_summary}"),
            )
        });

        let hovered = pill_resp.hovered();
        let pill_bg = if popup_open {
            p.accent.gamma_multiply(if dark { 0.22_f32 } else { 0.14_f32 })
        } else if hovered {
            p.hover
        } else {
            p.field
        };
        let pill_border = if popup_open || pill_resp.has_focus() {
            p.accent
        } else if hovered {
            p.border
        } else {
            p.hairline
        };
        let text_col = if hovered || popup_open {
            p.ink_on(p.text, pill_bg)
        } else {
            p.ink_on(p.muted, pill_bg)
        };
        let icon_col = if hovered || popup_open {
            p.ink_on(p.accent, pill_bg)
        } else {
            p.ink_on(p.muted, pill_bg)
        };

        let painter = ui.painter();
        painter.rect(
            pill_rect,
            egui::CornerRadius::same(11),
            pill_bg,
            egui::Stroke::new(0.8_f32, pill_border),
            egui::StrokeKind::Inside,
        );

        let cy = pill_rect.center().y;
        if compact {
            let icon_rect = egui::Rect::from_center_size(
                pill_rect.center(),
                egui::vec2(11.0_f32, 11.0_f32),
            );
            paint_info_icon(painter, icon_rect, icon_col);
        } else {
            let icon_rect = egui::Rect::from_center_size(
                egui::pos2(pill_rect.right() - 10.5_f32, cy),
                egui::vec2(11.0_f32, 11.0_f32),
            );
            let text_x = pill_rect.left() + 9.0_f32;
            let text_max_w = (icon_rect.left() - 5.0_f32 - text_x).max(16.0_f32);
            let summary_galley = egui::WidgetText::from(
                egui::RichText::new(&pill_summary)
                    .monospace()
                    .size(10.5_f32),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                text_max_w,
                egui::FontSelection::Default,
            );
            painter.galley(
                egui::pos2(text_x, cy - summary_galley.size().y * 0.5_f32),
                summary_galley,
                text_col,
            );
            paint_info_icon(painter, icon_rect, icon_col);
        }

        let pill_resp = pill_resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("File info & provenance ({pill_summary})"));

        if self.open_info_popover {
            egui::Popup::open_id(ui.ctx(), info_popup_id);
            self.open_info_popover = false;
        }

        let pop_w = 328.0_f32.min((ui.ctx().content_rect().width() - 28.0_f32).max(200.0_f32));
        egui::Popup::from_toggle_button_response(&pill_resp)
            .id(info_popup_id)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .width(pop_w)
            .show(|ui| {
                // Lazily collect registry metadata chips & diagnostics only while popover is open.
                let chips = self.active_registry_chips();
                let decoded_note = self
                    .decoded
                    .as_ref()
                    .map(|d| d.note.clone())
                    .unwrap_or_default();
                let fallback_diag = self.native_fallback_diag.clone();
                let details_copy = self.details.clone();
                let kind_label = self.preview_kind().to_owned();

                ui.spacing_mut().item_spacing.y = 5.0_f32;
                let fmt_tag = if meta.format_id.is_empty() {
                    meta.probe.presentation.tag.to_owned()
                } else {
                    meta.format_id.to_uppercase()
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    format_tag_pill(
                        ui,
                        &fmt_tag,
                        meta.probe.presentation.color,
                        p,
                        dark,
                    );
                    ui.label(
                        design::semibold(meta.probe.presentation.display_name, 12.5_f32)
                            .color(p.text),
                    );
                });
                if !source_name.is_empty() {
                    ui.add(
                        egui::Label::new(
                            design::semibold(&source_name, 12.0_f32).color(p.text),
                        )
                        .wrap()
                        .selectable(true),
                    )
                    .on_hover_text(&source_label);
                }
                ui.separator();

                egui::Grid::new(("file-info-grid", self.instance_id))
                    .num_columns(2)
                    .spacing([10.0_f32, 4.0_f32])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("Confidence").size(11.0_f32).color(p.muted));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            viewer_pill(
                                ui,
                                meta.probe.confidence.short_label(),
                                p.accent,
                                p,
                            );
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(meta.probe.confidence.description())
                                        .size(11.0_f32)
                                        .color(p.muted),
                                )
                                .wrap(),
                            );
                        });
                        ui.end_row();

                        ui.label(egui::RichText::new("Size").size(11.0_f32).color(p.muted));
                        ui.label(
                            egui::RichText::new(format!(
                                "{} ({} bytes)",
                                size_label(meta.size),
                                format_u64(meta.size)
                            ))
                            .monospace()
                            .size(11.0_f32)
                            .color(p.text),
                        );
                        ui.end_row();

                        ui.label(egui::RichText::new("Encoding").size(11.0_f32).color(p.muted));
                        let enc_text = if meta.line_ending.is_empty() {
                            meta.encoding.to_owned()
                        } else {
                            format!("{} · {}", meta.encoding, meta.line_ending)
                        };
                        ui.label(
                            egui::RichText::new(enc_text)
                                .monospace()
                                .size(11.0_f32)
                                .color(p.text),
                        );
                        ui.end_row();

                        ui.label(egui::RichText::new("Viewer").size(11.0_f32).color(p.muted));
                        let viewer_desc = match &meta.converter_label {
                            Some(conv) if conv != &kind_label => {
                                format!("{kind_label} ({conv})")
                            }
                            _ => kind_label.clone(),
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(viewer_desc)
                                    .size(11.0_f32)
                                    .color(p.text),
                            )
                            .wrap(),
                        );
                        ui.end_row();

                        ui.label(egui::RichText::new("Provenance").size(11.0_f32).color(p.muted));
                        if let Some(ref sha) = snapshot_sha {
                            let short = &sha[..sha.len().min(16)];
                            let sha_btn = ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new(format!("sha256:{short}…"))
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.ink_on(theme::GREEN, p.field)),
                                    )
                                    .fill(p.field)
                                    .stroke(egui::Stroke::new(0.75_f32, p.hairline))
                                    .corner_radius(4),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!(
                                    "Verified SHA-256 (click to copy)\n{sha}"
                                ));
                            if sha_btn.clicked() {
                                ui.ctx().copy_text(sha.clone());
                                copied_toast = Some("Copied SHA-256".into());
                            }
                        } else {
                            let prov_btn = ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new(&meta.provenance)
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.text),
                                    )
                                    .frame(false)
                                    .truncate(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!("{source_label}\nClick to copy path"));
                            if prov_btn.clicked() {
                                ui.ctx().copy_text(source_label.clone());
                                copied_toast = Some("Copied path".into());
                            }
                        }
                        ui.end_row();
                    });

                if !chips.is_empty() {
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                        for chip in &chips {
                            let col = chip.tone.unwrap_or(p.muted);
                            viewer_pill(ui, &chip.label, col, p);
                        }
                    });
                }

                if !decoded_note.is_empty() {
                    ui.separator();
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&decoded_note)
                                .size(11.0_f32)
                                .color(p.muted),
                        )
                        .wrap()
                        .selectable(true),
                    );
                }
                if let Some(ref fb) = fallback_diag {
                    ui.separator();
                    ui.collapsing("Native fallback diagnostics", |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("info-pop-fb")
                            .max_height(110.0_f32)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(fb)
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(p.muted),
                                    )
                                    .wrap()
                                    .selectable(true),
                                );
                            });
                    });
                }
                if let Some(ref det) = details_copy {
                    ui.separator();
                    ui.collapsing("Source & qualifications", |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("info-pop-det")
                            .max_height(120.0_f32)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(det)
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(p.muted),
                                    )
                                    .wrap()
                                    .selectable(true),
                                );
                            });
                    });
                }
            });

        if let Some(msg) = copied_toast {
            self.toast = Some((msg, Instant::now(), false));
        }
    }

    fn compute_hud_safe_zones(&self, viewport_rect: egui::Rect) -> renderers::shell::HudSafeZones {
        let find_visible = self.find_open
            && viewport_rect.width() >= 160.0_f32
            && viewport_rect.height() >= 44.0_f32;
        let top_right_inset = if find_visible {
            FIND_OVERLAY_HEIGHT_PX + 10.0_f32
        } else {
            0.0_f32
        };

        renderers::shell::HudSafeZones {
            top_right_inset,
            bottom_right_width: 0.0_f32,
            bottom_right_height: 0.0_f32,
        }
    }

    fn preview(&mut self, ui: &mut egui::Ui, show_header: bool) {
        ui.push_id(("studio-viewer-instance", self.instance_id), |ui| {
            self.preview_inner(ui, show_header);
        });
    }

    fn preview_inner(&mut self, ui: &mut egui::Ui, show_header: bool) {
        // Keyboard shortcut: Ctrl+F opens floating find when supported; Esc closes it.
        let unoccluded = !ui.ctx().data(|d| {
            d.get_temp::<bool>(egui::Id::new("studio_tool_sheet_occluded"))
                .unwrap_or(false)
        }) && ui.ctx().memory(|m| m.top_modal_layer().is_none());
        if unoccluded
            && self.source.is_some()
            && self.active_supports_find()
            && !ui.ctx().wants_keyboard_input()
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
        {
            self.focus_find();
        }
        if unoccluded
            && self.find_open
            && !ui.ctx().wants_keyboard_input()
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.dismiss_find();
        }

        // Single sleek 32px unified hairline bar (replaces giant 55px serif header + card chrome).
        let prev_gap = ui.spacing().item_spacing.y;
        ui.spacing_mut().item_spacing.y = 0.0_f32;
        let back = self.render_switcher_bar(ui, show_header);
        ui.spacing_mut().item_spacing.y = prev_gap;

        if back {
            if let Some((source, folders, filter)) = self.trail.pop() {
                self.load(source);
                self.archive_folders = folders;
                self.archive_filter = filter;
            }
            return;
        }

        if self.external_pending.is_some() {
            let p = theme::palette(ui);
            ui.horizontal(|ui| {
                paint_calm_arc(ui, 14.0_f32, p.accent);
                ui.weak("Opening externally or waiting for application selection…");
            });
        }
        if let Some(error) = self.external_error.clone() {
            let p = theme::palette(ui);
            let dark = ui.visuals().dark_mode;
            let bg = p
                .panel
                .lerp_to_gamma(theme::ACCENT, if dark { 0.18_f32 } else { 0.10_f32 });
            let fg = p.ink_on(theme::ACCENT, bg);
            let bar = egui::Frame::new()
                .fill(bg)
                .inner_margin(egui::Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width().max(1.0_f32));
                    egui::Sides::new()
                        .height(20.0_f32)
                        .shrink_left()
                        .spacing(8.0_f32)
                        .show(
                            ui,
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        design::medium(&error, 11.5_f32).color(fg),
                                    )
                                    .wrap(),
                                );
                            },
                            |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("Dismiss")
                                                .size(11.0_f32)
                                                .color(fg),
                                        )
                                        .frame(false),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.external_error = None;
                                }
                            },
                        );
                });
            let r = bar.response.rect;
            ui.painter().line_segment(
                [r.left_bottom(), r.right_bottom()],
                egui::Stroke::new(1.0_f32, p.hairline),
            );
        }
        if self.active_slot != ViewSlot::Primary {
            if let Some(diag) = self.native_fallback_diag.clone() {
                let mut dismiss = false;
                let p = theme::palette(ui);
                let (headline, _) = split_diagnostics(&diag);
                egui::Frame::new()
                    .fill(p.panel)
                    .inner_margin(egui::Margin::symmetric(8, 3))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width().max(1.0_f32));
                        egui::Sides::new()
                            .height(20.0_f32)
                            .shrink_left()
                            .spacing(6.0_f32)
                            .show(
                                ui,
                                |ui| {
                                    ui.collapsing(
                                        egui::RichText::new(format!(
                                            "Native preview fallback · {headline}"
                                        ))
                                        .size(11.0_f32)
                                        .color(p.ink_on(theme::ACCENT, p.panel)),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&diag)
                                                        .monospace()
                                                        .size(11.0_f32)
                                                        .color(p.muted),
                                                )
                                                .wrap()
                                                .selectable(true),
                                            );
                                            if ui.small_button("Copy diagnostics").clicked() {
                                                ui.ctx().copy_text(diag.clone());
                                            }
                                        },
                                    );
                                },
                                |ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new("×")
                                                    .size(12.0_f32)
                                                    .color(p.muted),
                                            )
                                            .frame(false),
                                        )
                                        .on_hover_text("Dismiss notice")
                                        .clicked()
                                    {
                                        dismiss = true;
                                    }
                                },
                            );
                    });
                if dismiss {
                    self.native_fallback_diag = None;
                }
            }
        }

        // Native document page controls (only when Primary view is active and document has pages/layers)
        if self.active_slot == ViewSlot::Primary {
            if let Some(document) = self.native_document() {
                let has_page_controls = document.pdf_count().is_some_and(|c| c > 1)
                    || document.layers.is_some()
                    || document.labels.len() > 1;
                if has_page_controls {
                    let p = theme::palette(ui);
                    let mut page = self.native_page;
                    let bar = egui::Frame::new()
                        .fill(p.panel)
                        .inner_margin(egui::Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width().max(1.0_f32));
                            ui.horizontal_wrapped(|ui| {
                                if let Some(count) = document.pdf_count().filter(|&c| c > 1) {
                                    let mut number = page + 1;
                                    ui.push_id(("page-reader", self.serial), |ui| {
                                        page_view::navigation(
                                            ui,
                                            &mut number,
                                            Some(count),
                                            &mut self.page_jump,
                                        );
                                        if self.orientation.control(ui) {
                                            self.image_pan = egui::Vec2::ZERO;
                                        }
                                    });
                                    page = number.saturating_sub(1);
                                } else if document.layers.is_some() {
                                    ui.selectable_value(
                                        &mut self.drawing_layers.open,
                                        false,
                                        "Drawing",
                                    );
                                    ui.selectable_value(
                                        &mut self.drawing_layers.open,
                                        true,
                                        "Layer register",
                                    );
                                } else if document.labels.len() > 1 {
                                    if ui
                                        .add_enabled(page > 0, egui::Button::new("Previous").small())
                                        .clicked()
                                    {
                                        page = page.saturating_sub(1);
                                    }
                                    egui::ComboBox::from_id_salt("native-preview-page")
                                        .selected_text(
                                            document
                                                .labels
                                                .get(page)
                                                .map(String::as_str)
                                                .unwrap_or(""),
                                        )
                                        .show_ui(ui, |ui| {
                                            for (index, label) in document.labels.iter().enumerate()
                                            {
                                                ui.selectable_value(&mut page, index, label);
                                            }
                                        });
                                    if ui
                                        .add_enabled(
                                            page + 1 < document.labels.len(),
                                            egui::Button::new("Next").small(),
                                        )
                                        .clicked()
                                    {
                                        page += 1;
                                    }
                                    ui.weak(format!("{} / {}", page + 1, document.labels.len()));
                                }
                            });
                        });
                    ui.painter().line_segment(
                        [bar.response.rect.left_bottom(), bar.response.rect.right_bottom()],
                        egui::Stroke::new(1.0_f32, p.hairline),
                    );
                    if page != self.native_page {
                        self.load_native_page(document, page);
                    }
                }
            }
        }

        // Capture full viewport rect before drawing body so floating HUD overlays align cleanly
        // with 0px vertical shift across ALL slots (Primary, Registry, Source, Hex), and publish
        // the shared 4-zone HUD safe-zone contract so canvas-first viewers never collide with them.
        let viewport_rect = ui.available_rect_before_wrap();
        let safe_zones = self.compute_hud_safe_zones(viewport_rect);
        renderers::shell::set_hud_safe_zones(ui.ctx(), safe_zones);
        self.render_preview_body(ui);
        renderers::shell::set_hud_safe_zones(ui.ctx(), renderers::shell::HudSafeZones::default());
        if self.active_supports_find() {
            self.render_find_overlay(ui, viewport_rect);
        }
    }

    fn render_preview_body(&mut self, ui: &mut egui::Ui) {
        if self.active_slot == ViewSlot::Primary {
            if let Some(document) = self.native_document() {
                if let Some(register) = document.layers.as_ref().filter(|_| self.drawing_layers.open)
                {
                    egui::ScrollArea::vertical()
                        .id_salt(("drawing-register", self.serial))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            if let Some(source) = &self.source {
                                self.drawing_layers.show(ui, register, &source.name());
                            }
                        });
                    return;
                }
            }
        }

        // Secondary slot rendering (Hex / Source / Registry) — NEVER destroys primary!
        let active_slot = self.active_slot.clone();
        if active_slot != ViewSlot::Primary {
            let mut deferred_switch: Option<ViewSlot> = None;
            let mut deferred_actions: Vec<ShellAction> = Vec::new();
            let mut deferred_alt_byte_page: Option<(Arc<std::fs::File>, u64, BytePageTarget)> =
                None;
            let mut retry_alt = false;
            let mut open_ext = false;

            if self.alt_loading {
                let converter_hint = match &active_slot {
                    ViewSlot::Registry(id) => Some(id.as_str()),
                    ViewSlot::Source => Some("Source reader"),
                    ViewSlot::Hex => Some("Byte inspector"),
                    ViewSlot::Primary => None,
                };
                if render_loading_card(
                    ui,
                    "Preparing view…",
                    converter_hint,
                    self.alt_started,
                    "Cancel loading this alternate view and return to the primary view.",
                ) {
                    self.alt_cancel.cancel();
                    self.alt_serial += 1;
                    self.alt_loading = false;
                    self.alt_started = None;
                    deferred_switch = Some(ViewSlot::Primary);
                }
            } else if let Some(err) = self.alt_error.clone() {
                let has_primary = self.decoded.is_some();
                match render_diagnostics_card(
                    ui,
                    "Alternate view unavailable",
                    &err,
                    active_slot != ViewSlot::Source
                        && self.file_meta.as_ref().is_some_and(|m| m.is_text),
                    active_slot != ViewSlot::Hex && self.source.is_some(),
                    has_primary,
                    self.source.is_some() && self.external_pending.is_none(),
                ) {
                    DiagAction::BackPrimary => deferred_switch = Some(ViewSlot::Primary),
                    DiagAction::InspectSource => deferred_switch = Some(ViewSlot::Source),
                    DiagAction::InspectHex => deferred_switch = Some(ViewSlot::Hex),
                    DiagAction::Retry => retry_alt = true,
                    DiagAction::OpenExternal => open_ext = true,
                    DiagAction::None => {}
                }
            } else {
                match active_slot.clone() {
                    ViewSlot::Hex => {
                        if let Some(page) = &self.alt_hex {
                            if let Some(index) = page.ui(ui, &mut self.alt_hex_text) {
                                deferred_alt_byte_page =
                                    Some((page.file.clone(), index, BytePageTarget::AltHex));
                            }
                        } else if let Some(Body::Bytes(page)) =
                            self.decoded.as_ref().map(|d| &d.body)
                        {
                            if let Some(index) = page.ui(ui, &mut self.source_text) {
                                deferred_alt_byte_page =
                                    Some((page.file.clone(), index, BytePageTarget::Primary));
                            }
                        }
                    }
                    ViewSlot::Source => {
                        let lang = self
                            .source
                            .as_ref()
                            .map(|s| extension(Path::new(&s.name())))
                            .unwrap_or_default();
                        let serial = self.serial;
                        let html_id = format!("html-{}-{}", self.instance_id, self.serial);
                        let html_query = if self.find_open {
                            self.find_query.as_str()
                        } else {
                            ""
                        };
                        match self.decoded.as_mut().map(|d| &mut d.body) {
                            Some(Body::Html(doc)) => {
                                let mut show_src = true;
                                doc.show_hosted(
                                    ui,
                                    &html_id,
                                    &mut show_src,
                                    html_query,
                                    self.code_wrap,
                                );
                                if !show_src {
                                    deferred_switch = Some(ViewSlot::Primary);
                                }
                            }
                            Some(Body::Text(text, _)) => {
                                render_code_plate(
                                    ui,
                                    text,
                                    &lang,
                                    serial,
                                    &mut self.text_page,
                                    self.code_wrap,
                                    Some(&self.primary_text_line_starts),
                                );
                            }
                            Some(Body::Table(_, text)) => {
                                render_code_plate(
                                    ui,
                                    text,
                                    "text",
                                    serial,
                                    &mut self.text_page,
                                    self.code_wrap,
                                    Some(&self.primary_text_line_starts),
                                );
                            }
                            Some(Body::Parameters(_, text, _)) => {
                                render_code_plate(
                                    ui,
                                    text,
                                    "json",
                                    serial,
                                    &mut self.text_page,
                                    self.code_wrap,
                                    Some(&self.primary_text_line_starts),
                                );
                            }
                            _ => {
                                if let Some(alt) = &self.alt_source {
                                    if !alt.note.is_empty() {
                                        render_note_banner(ui, &alt.note, false);
                                    }
                                    match &alt.body {
                                        Body::Text(text, _) => {
                                            render_code_plate(
                                                ui,
                                                text,
                                                &lang,
                                                serial,
                                                &mut self.text_page,
                                                self.code_wrap,
                                                Some(&self.alt_source_line_starts),
                                            );
                                        }
                                        Body::Bytes(page) => {
                                            if let Some(index) =
                                                page.ui(ui, &mut self.alt_source_text)
                                            {
                                                deferred_alt_byte_page = Some((
                                                    page.file.clone(),
                                                    index,
                                                    BytePageTarget::AltSource,
                                                ));
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    ViewSlot::Registry(id) => {
                        if let Some(view) = self.alt_views.get_mut(&id) {
                            let desired = if self.find_open {
                                self.find_query.as_str()
                            } else {
                                ""
                            };
                            if desired != self.last_dispatched_find {
                                view.on_command(ViewCommand::Find(desired.to_owned()), ui.ctx());
                                self.last_dispatched_find = desired.to_owned();
                            }
                            render_registry_view(view.as_mut(), ui, &mut deferred_actions);
                        }
                    }
                    ViewSlot::Primary => {}
                }
            }

            if let Some((file, index, target)) = deferred_alt_byte_page {
                if target == BytePageTarget::Primary {
                    self.serial += 1;
                    self.loading =
                        self.send_request(Request::BytePage(self.serial, file, index, target));
                    self.load_started = self.loading.then(Instant::now);
                    if !self.loading {
                        self.error = Some("The file reader is unavailable.".into());
                    }
                } else {
                    self.alt_serial += 1;
                    self.alt_loading =
                        self.send_request(Request::BytePage(self.alt_serial, file, index, target));
                    self.alt_started = self.alt_loading.then(Instant::now);
                    if !self.alt_loading {
                        self.alt_error = Some("The file reader is unavailable.".into());
                    }
                }
            }
            if retry_alt {
                let target = active_slot.clone();
                if let ViewSlot::Registry(id) = &target {
                    self.alt_views.remove(id);
                } else if target == ViewSlot::Source {
                    self.alt_source = None;
                    self.alt_source_line_starts.clear();
                } else if target == ViewSlot::Hex {
                    self.alt_hex = None;
                }
                self.alt_error = None;
                self.switch_view(target);
            }
            if open_ext {
                if let Some(source) = self.source.clone() {
                    self.open_external(ui.ctx(), source, false);
                }
            }
            if let Some(slot) = deferred_switch {
                self.switch_view(slot);
            }
            self.handle_shell_actions(ui.ctx(), deferred_actions);
            return;
        }

        // Primary loading state (calm 12 Hz arc + active converter + elapsed seconds)
        if self.loading {
            let label = if self.source.is_some() {
                "Preparing preview…"
            } else {
                "Reading workspace file list…"
            };
            if render_loading_card(
                ui,
                label,
                self.loading_converter.as_deref(),
                self.load_started,
                "Stop an owned native converter and dismiss this request. Other decoding may finish, but its result will not open.",
            ) {
                self.cancel.cancel();
                self.serial += 1;
                self.loading = false;
                self.load_started = None;
                self.loading_converter = None;
                self.cancelled = true;
            }
            return;
        }

        // Primary error / cancelled state (or native fallback returned to Primary)
        let primary_native_failed = self.native_fallback_diag.is_some()
            && self.texture.is_none()
            && matches!(self.decoded.as_ref().map(|d| &d.body), Some(Body::Native(_)));
        if self.error.is_some() || self.cancelled || primary_native_failed {
            let title = if self.cancelled {
                "Preview request cancelled"
            } else {
                "Preview unavailable"
            };
            let raw_err = self
                .error
                .clone()
                .or_else(|| self.native_fallback_diag.clone())
                .unwrap_or_else(|| "Preview request cancelled.".into());
            let show_source = self.source.is_some()
                && self
                    .file_meta
                    .as_ref()
                    .map(|m| m.is_text)
                    .unwrap_or(true);
            match render_diagnostics_card(
                ui,
                title,
                &raw_err,
                show_source,
                self.source.is_some(),
                false,
                self.source.is_some() && self.external_pending.is_none(),
            ) {
                DiagAction::InspectSource => self.switch_view(ViewSlot::Source),
                DiagAction::InspectHex => self.switch_view(ViewSlot::Hex),
                DiagAction::OpenExternal => {
                    if let Some(source) = self.source.clone() {
                        self.open_external(ui.ctx(), source, false);
                    }
                }
                DiagAction::Retry => {
                    self.native_fallback_diag = None;
                    if let Some(document) = self.native_document() {
                        self.load_native_page(document, self.native_page);
                    } else if let Some(source) = self.source.clone() {
                        self.load(source);
                    } else {
                        self.initialized = false;
                    }
                }
                DiagAction::BackPrimary | DiagAction::None => {}
            }
            return;
        }

        // Empty state
        if self.decoded.is_none() {
            let dark = ui.visuals().dark_mode;
            let p = theme::palette(ui);
            ui.add_space(24.0_f32);
            let card = egui::Frame::new()
                .fill(p.panel)
                .stroke(egui::Stroke::new(1.0_f32, p.border))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(20, 18))
                .show(ui, |ui| {
                    ui.set_max_width(540.0_f32);
                    ui.label(design::caption(
                        "Universal Inspector",
                        p.ink_on(p.accent, p.panel),
                    ));
                    ui.add_space(2.0_f32);
                    ui.label(design::display("Preview produced files", 28.0_f32));
                    ui.add_space(4.0_f32);
                    ui.label(
                        egui::RichText::new(
                            "Select an image, drawing, BOM table, notebook, diff, diagram, code module, document, 3D model, or archive.",
                        )
                        .color(p.muted),
                    );
                });
            design::specimen_card_chrome(
                ui.painter(),
                card.response.rect,
                8.0_f32,
                Some(p.accent),
                p,
                dark,
            );
            return;
        }

        // Only surface `decoded.note` when non-empty (zero unconditional separator!).
        let note_text = self
            .decoded
            .as_ref()
            .map(|d| d.note.clone())
            .unwrap_or_default();
        if !note_text.is_empty() {
            render_note_banner(ui, &note_text, self.native_document.is_some());
        }

        // Prepare read-only metadata before borrowing `self.decoded` mutably.
        let source_name = self
            .source
            .as_ref()
            .map(Source::name)
            .unwrap_or_default();
        let source_ext = extension(Path::new(&source_name));
        let is_file_source = matches!(self.source, Some(Source::File(_)));
        let file_parent = match &self.source {
            Some(Source::File(path)) => path.parent().map(Path::to_path_buf),
            _ => None,
        };
        let mut archive_entry: Option<(ArchiveFormat, usize, String, Option<Source>)> = None;
        let mut deferred_switch: Option<ViewSlot> = None;
        let mut deferred_db: Option<(Arc<database::Database>, usize, usize)> = None;
        let mut deferred_byte_page: Option<(Arc<std::fs::File>, u64)> = None;
        let mut deferred_mesh: Option<Arc<mesh::Mesh>> = None;
        let mut shell_actions: Vec<ShellAction> = Vec::new();
        let mut copy_toast: Option<String> = None;

        if let Some(decoded) = self.decoded.as_mut() {
            match &mut decoded.body {
                Body::Registry(view) => {
                    let desired = if self.find_open {
                        self.find_query.as_str()
                    } else {
                        ""
                    };
                    if desired != self.last_dispatched_find {
                        view.on_command(ViewCommand::Find(desired.to_owned()), ui.ctx());
                        self.last_dispatched_find = desired.to_owned();
                    }
                    render_registry_view(view.as_mut(), ui, &mut shell_actions);
                }
                Body::Animation(sequence) => {
                    let default_white = !ui.visuals().dark_mode;
                    let mut white = self.white_paper.unwrap_or(default_white);
                    sequence.ui(
                        ui,
                        &mut self.animation,
                        &mut self.texture,
                        &mut self.image_zoom,
                        &mut self.image_pan,
                        &mut white,
                    );
                    if white != self.white_paper.unwrap_or(default_white) {
                        self.white_paper = Some(white);
                    }
                }
                Body::Image(_, info) | Body::UploadedImage(info) => {
                    image_preview_mat(
                        ui,
                        self.texture.as_ref(),
                        &mut self.image_zoom,
                        &mut self.image_pan,
                        &mut self.image_mat,
                        info,
                        self.orientation,
                    );
                    self.white_paper = Some(self.image_mat == ImageMat::Paper);
                }
                Body::Native(_) => {
                    image_preview_mat(
                        ui,
                        self.texture.as_ref(),
                        &mut self.image_zoom,
                        &mut self.image_pan,
                        &mut self.image_mat,
                        &self.native_info,
                        self.orientation,
                    );
                    self.white_paper = Some(self.image_mat == ImageMat::Paper);
                }
                Body::Mesh(mesh) => deferred_mesh = Some(Arc::clone(mesh)),
                Body::Wasm(module, size) => {
                    let dark = ui.visuals().dark_mode;
                    let p = theme::palette(ui);
                    viewer_toolbar(ui, |ui| {
                        format_tag_pill(
                            ui,
                            "WASM",
                            egui::Color32::from_rgb(132, 118, 198),
                            p,
                            dark,
                        );
                        viewer_pill(ui, &size_label(*size as u64), p.muted, p);
                        viewer_pill(
                            ui,
                            &format!(
                                "{} {} · {} {}",
                                module.exports.len(),
                                if module.exports.len() == 1 { "export" } else { "exports" },
                                module.imports.len(),
                                if module.imports.len() == 1 { "import" } else { "imports" }
                            ),
                            p.muted,
                            p,
                        );
                        if module.compute_exports && module.imports.is_empty() {
                            format_tag_pill(ui, "compute.wasm.v1", theme::GREEN, p, dark);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !self.wasm_filter.is_empty() && ui.small_button("×").clicked() {
                                self.wasm_filter.clear();
                            }
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.wasm_filter)
                                    .id(ui.make_persistent_id(("wasm-symbol-filter", self.instance_id)))
                                    .hint_text("Filter symbols…")
                                    .desired_width(180.0_f32),
                            );
                            if self.focus_wasm_filter {
                                resp.request_focus();
                                self.focus_wasm_filter = false;
                            }
                        });
                    });
                    ui.add_space(6.0_f32);
                    let filter_trimmed = self.wasm_filter.trim();
                    let wasm_dirty = self.wasm_cache.serial != self.serial
                        || self.wasm_cache.filter != filter_trimmed
                        || self.wasm_cache.sort != self.wasm_sort;
                    if wasm_dirty {
                        let filter_q = filter_trimmed.to_lowercase();
                        self.wasm_cache.rows.clear();
                        for (is_imports, entries) in [
                            (false, &module.exports),
                            (true, &module.imports),
                        ] {
                            let mut indices: Vec<usize> = entries
                                .iter()
                                .enumerate()
                                .filter(|(_, (n, k))| {
                                    filter_q.is_empty()
                                        || n.to_lowercase().contains(&filter_q)
                                        || k.to_lowercase().contains(&filter_q)
                                })
                                .map(|(i, _)| i)
                                .collect();
                            match self.wasm_sort {
                                WasmSort::NameAsc => {
                                    indices.sort_by(|&a, &b| entries[a].0.cmp(&entries[b].0))
                                }
                                WasmSort::NameDesc => {
                                    indices.sort_by(|&a, &b| entries[b].0.cmp(&entries[a].0))
                                }
                                WasmSort::KindAsc => indices.sort_by(|&a, &b| {
                                    entries[a]
                                        .1
                                        .cmp(&entries[b].1)
                                        .then(entries[a].0.cmp(&entries[b].0))
                                }),
                                WasmSort::KindDesc => indices.sort_by(|&a, &b| {
                                    entries[b]
                                        .1
                                        .cmp(&entries[a].1)
                                        .then(entries[a].0.cmp(&entries[b].0))
                                }),
                            }
                            self.wasm_cache.rows.push(WasmRow::Header {
                                is_imports,
                                count: indices.len(),
                            });
                            if indices.is_empty() {
                                self.wasm_cache.rows.push(WasmRow::Empty {
                                    is_imports,
                                    total_empty: entries.is_empty(),
                                });
                            } else {
                                for (row_idx, entry_idx) in indices.into_iter().enumerate() {
                                    self.wasm_cache.rows.push(WasmRow::Symbol {
                                        is_imports,
                                        entry_idx,
                                        row_idx,
                                    });
                                }
                            }
                        }
                        self.wasm_cache.serial = self.serial;
                        self.wasm_cache.filter = filter_trimmed.to_owned();
                        self.wasm_cache.sort = self.wasm_sort;
                    }

                    const WASM_ROW_H: f32 = 30.0_f32;
                    let mut next_sort: Option<WasmSort> = None;
                    let frame = egui::Frame::new()
                        .fill(p.panel)
                        .stroke(egui::Stroke::new(1.0_f32, p.border))
                        .corner_radius(6)
                        .inner_margin(0)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width().max(1.0_f32));
                            ui.spacing_mut().item_spacing.y = 0.0_f32;
                            let cur_sort = self.wasm_sort;
                            let row_count = self.wasm_cache.rows.len();
                            egui::ScrollArea::vertical()
                                .id_salt(("module-interface", self.serial))
                                .auto_shrink([false, false])
                                .show_rows(ui, WASM_ROW_H, row_count, |ui, row_range| {
                                    ui.spacing_mut().item_spacing.y = 0.0_f32;
                                    let end = row_range.end.min(self.wasm_cache.rows.len());
                                    let start = row_range.start.min(end);
                                    for &row in &self.wasm_cache.rows[start..end] {
                                        match row {
                                            WasmRow::Header { is_imports, count } => {
                                                let heading =
                                                    if is_imports { "Imports" } else { "Exports" };
                                                egui::Frame::new()
                                                    .fill(p.header)
                                                    .inner_margin(egui::Margin::symmetric(10, 5))
                                                    .show(ui, |ui| {
                                                        let (left_sort, right_sort) =
                                                            egui::Sides::new()
                                                                .height(20.0_f32)
                                                                .shrink_left()
                                                                .spacing(8.0_f32)
                                                                .show(
                                                                    ui,
                                                                    |ui| -> Option<WasmSort> {
                                                                        let name_lbl = match cur_sort
                                                                        {
                                                                            WasmSort::NameAsc => {
                                                                                format!(
                                                                                    "{heading} ({count})  ▲"
                                                                                )
                                                                            }
                                                                            WasmSort::NameDesc => {
                                                                                format!(
                                                                                    "{heading} ({count})  ▼"
                                                                                )
                                                                            }
                                                                            _ => format!(
                                                                                "{heading} ({count})"
                                                                            ),
                                                                        };
                                                                        if ui
                                                                            .add(
                                                                                egui::Button::new(
                                                                                    design::semibold(
                                                                                        name_lbl,
                                                                                        12.0_f32,
                                                                                    )
                                                                                    .color(p.text),
                                                                                )
                                                                                .frame(false),
                                                                            )
                                                                            .clicked()
                                                                        {
                                                                            Some(match cur_sort {
                                                                                WasmSort::NameAsc => {
                                                                                    WasmSort::NameDesc
                                                                                }
                                                                                _ => {
                                                                                    WasmSort::NameAsc
                                                                                }
                                                                            })
                                                                        } else {
                                                                            None
                                                                        }
                                                                    },
                                                                    |ui| -> Option<WasmSort> {
                                                                        let kind_lbl = match cur_sort
                                                                        {
                                                                            WasmSort::KindAsc => {
                                                                                "Signature  ▲"
                                                                            }
                                                                            WasmSort::KindDesc => {
                                                                                "Signature  ▼"
                                                                            }
                                                                            _ => "Signature",
                                                                        };
                                                                        if ui
                                                                            .add(
                                                                                egui::Button::new(
                                                                                    design::medium(
                                                                                        kind_lbl,
                                                                                        12.0_f32,
                                                                                    )
                                                                                    .color(p.muted),
                                                                                )
                                                                                .frame(false),
                                                                            )
                                                                            .clicked()
                                                                        {
                                                                            Some(match cur_sort {
                                                                                WasmSort::KindAsc => {
                                                                                    WasmSort::KindDesc
                                                                                }
                                                                                _ => {
                                                                                    WasmSort::KindAsc
                                                                                }
                                                                            })
                                                                        } else {
                                                                            None
                                                                        }
                                                                    },
                                                                );
                                                        if let Some(s) = left_sort.or(right_sort) {
                                                            next_sort = Some(s);
                                                        }
                                                    });
                                            }
                                            WasmRow::Empty {
                                                is_imports,
                                                total_empty,
                                            } => {
                                                egui::Frame::new()
                                                    .fill(p.panel)
                                                    .inner_margin(egui::Margin::symmetric(10, 5))
                                                    .show(ui, |ui| {
                                                        ui.set_min_height(20.0_f32);
                                                        ui.weak(if total_empty {
                                                            if is_imports {
                                                                "No imports declared."
                                                            } else {
                                                                "No exports declared."
                                                            }
                                                        } else {
                                                            "No matching symbols."
                                                        });
                                                    });
                                            }
                                            WasmRow::Symbol {
                                                is_imports,
                                                entry_idx,
                                                row_idx,
                                            } => {
                                                let entries = if is_imports {
                                                    &module.imports
                                                } else {
                                                    &module.exports
                                                };
                                                let Some((sym_name, sym_kind)) =
                                                    entries.get(entry_idx)
                                                else {
                                                    continue;
                                                };
                                                let row_bg = if row_idx % 2 == 1 {
                                                    p.field
                                                } else {
                                                    p.panel
                                                };
                                                let (k_tag, k_hue) = wasm_kind_tag(sym_kind);
                                                egui::Frame::new()
                                                    .fill(row_bg)
                                                    .inner_margin(egui::Margin::symmetric(10, 5))
                                                    .show(ui, |ui| {
                                                        egui::Sides::new()
                                                            .height(20.0_f32)
                                                            .shrink_left()
                                                            .spacing(10.0_f32)
                                                            .show(
                                                                ui,
                                                                |ui| {
                                                                    format_tag_pill(
                                                                        ui, k_tag, k_hue, p, dark,
                                                                    );
                                                                    let resp = ui
                                                                        .add(
                                                                            egui::Label::new(
                                                                                egui::RichText::new(
                                                                                    sym_name
                                                                                        .as_str(),
                                                                                )
                                                                                .monospace()
                                                                                .size(12.5_f32)
                                                                                .color(p.text),
                                                                            )
                                                                            .truncate()
                                                                            .sense(
                                                                                egui::Sense::click(),
                                                                            ),
                                                                        )
                                                                        .on_hover_ui(|ui| {
                                                                            ui.label(format!(
                                                                                "{sym_name}\nClick to copy symbol"
                                                                            ));
                                                                        });
                                                                    if resp.clicked() {
                                                                        ui.ctx().copy_text(
                                                                            sym_name.clone(),
                                                                        );
                                                                        copy_toast = Some(format!(
                                                                            "Copied {sym_name}"
                                                                        ));
                                                                    }
                                                                },
                                                                |ui| {
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            egui::RichText::new(
                                                                                sym_kind.as_str(),
                                                                            )
                                                                            .monospace()
                                                                            .size(11.5_f32)
                                                                            .color(p.muted),
                                                                        )
                                                                        .truncate(),
                                                                    )
                                                                    .on_hover_text(
                                                                        sym_kind.as_str(),
                                                                    );
                                                                },
                                                            );
                                                    });
                                            }
                                        }
                                    }
                                });
                        });
                    if let Some(next) = next_sort {
                        self.wasm_sort = next;
                    }
                    design::specimen_card_chrome(
                        ui.painter(),
                        frame.response.rect,
                        6.0_f32,
                        None,
                        p,
                        dark,
                    );
                }
                Body::Html(document) => {
                    let html_id = format!("html-{}-{}", self.instance_id, self.serial);
                    let html_query = if self.find_open {
                        self.find_query.as_str()
                    } else {
                        ""
                    };
                    let mut show_src = false;
                    document.show_hosted(
                        ui,
                        &html_id,
                        &mut show_src,
                        html_query,
                        self.code_wrap,
                    );
                    if show_src {
                        deferred_switch = Some(ViewSlot::Source);
                    }
                }
                Body::Text(text, markdown) => {
                    let p = theme::palette(ui);
                    let paged = text.len() > 64 * 1024;
                    if *markdown {
                        if !is_file_source && text.contains("![") {
                            egui::Frame::new()
                                .fill(p.panel)
                                .inner_margin(egui::Margin::symmetric(14, 4))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width().max(1.0_f32));
                                    ui.label(
                                        egui::RichText::new(
                                            "Local images resolve in workspace Markdown; recorded/packaged Markdown keeps image links unresolved.",
                                        )
                                        .size(11.0_f32)
                                        .color(p.muted),
                                    );
                                });
                        }
                        let (shown, _) = if paged {
                            source_page_with_line(
                                ui,
                                text,
                                &mut self.text_page,
                                Some(&self.primary_text_line_starts),
                            )
                        } else {
                            (text.as_str(), 1)
                        };
                        egui::Frame::new()
                            .fill(p.panel)
                            .inner_margin(egui::Margin::symmetric(18, 12))
                            .show(ui, |ui| {
                                egui::ScrollArea::vertical()
                                    .id_salt(("artifact-markdown", self.serial, self.text_page))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width().max(1.0_f32));
                                        let q = self.find_query.trim();
                                        if q.is_empty() {
                                            document::markdown_at(ui, shown, file_parent.as_deref());
                                        } else {
                                            let dark = ui.visuals().dark_mode;
                                            let layer_id = ui.painter().layer_id();
                                            let start_idx = ui.painter().add(egui::Shape::Noop);
                                            let scroll_match = self.find_scroll_pending;
                                            self.find_scroll_pending = false;
                                            let _report = document::markdown_document(
                                                ui,
                                                shown,
                                                file_parent.as_deref(),
                                                document::MarkdownViewOptions {
                                                    find_query: q,
                                                    active_match: self.find_match_idx,
                                                    scroll_to_match: scroll_match,
                                                    scroll_to_heading: None,
                                                    ..Default::default()
                                                },
                                            );
                                            let end_idx = ui.painter().add(egui::Shape::Noop);
                                            renderers::code::upgrade_markdown_find_highlights(
                                                ui,
                                                layer_id,
                                                start_idx,
                                                end_idx,
                                                q,
                                                p,
                                                dark,
                                            );
                                        }
                                        ui.add_space(28.0_f32);
                                    });
                            });
                    } else {
                        render_code_plate(
                            ui,
                            text,
                            &source_ext,
                            self.serial,
                            &mut self.text_page,
                            self.code_wrap,
                            Some(&self.primary_text_line_starts),
                        );
                    }
                }
                Body::Table(rows, _) => {
                    self.table.set_hosted_chrome(true);
                    let desired = if self.find_open {
                        self.find_query.as_str()
                    } else {
                        ""
                    };
                    if desired != self.last_dispatched_find {
                        self.table.set_filter(desired.to_owned());
                        self.last_dispatched_find = desired.to_owned();
                    }
                    self.table.ui(ui, rows);
                }
                Body::Parameters(value, _, datasets) => {
                    let p = theme::palette(ui);
                    if self.data_mode == 1 && !datasets.is_empty() {
                        let before = self.dataset;
                        let label = |dataset: &data_view::Dataset| {
                            if dataset.pointer.is_empty() {
                                "Document root".to_owned()
                            } else {
                                dataset.pointer.clone()
                            }
                        };
                        if let Some(dataset) = datasets.get(self.dataset) {
                            egui::Frame::new()
                                .fill(p.panel)
                                .inner_margin(egui::Margin::symmetric(10, 4))
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        egui::ComboBox::from_id_salt("json-dataset")
                                            .selected_text(label(dataset))
                                            .show_ui(ui, |ui| {
                                                for (index, dataset) in datasets.iter().enumerate()
                                                {
                                                    ui.selectable_value(
                                                        &mut self.dataset,
                                                        index,
                                                        label(dataset),
                                                    );
                                                }
                                            });
                                        ui.weak("Exact JSON Pointer dataset");
                                    });
                                });
                        }
                        if let Some(dataset) = datasets.get(self.dataset) {
                            if before != self.dataset {
                                self.table = data_view::TableView::with_header(dataset.header);
                            }
                            if let Some(trunc) = dataset.truncation.as_ref() {
                                renderers::chrome_kit::amber_notice_banner(ui, &trunc.summary());
                            }
                            self.table.ui(ui, &dataset.rows);
                        }
                    } else {
                        egui::Frame::new()
                            .fill(p.panel)
                            .inner_margin(egui::Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                egui::ScrollArea::both()
                                    .id_salt(("parameters", self.serial))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        data_view::parameters(ui, value);
                                        ui.add_space(28.0_f32);
                                    });
                            });
                    }
                }
                Body::Archive(format, entries, container_override) => {
                    let dark = ui.visuals().dark_mode;
                    let p = theme::palette(ui);
                    let n = entries.len();
                    if self.archive_cache.serial != self.serial {
                        self.archive_cache.total_uncompressed =
                            entries.iter().map(|e| e.size).sum();
                    }
                    let total_uncompressed = self.archive_cache.total_uncompressed;
                    let pkg_tag = match format {
                        ArchiveFormat::Zip => "ZIP",
                        ArchiveFormat::Tar => "TAR",
                        ArchiveFormat::System => "ARCHIVE",
                    };
                    viewer_toolbar(ui, |ui| {
                        format_tag_pill(
                            ui,
                            pkg_tag,
                            egui::Color32::from_rgb(177, 124, 54),
                            p,
                            dark,
                        );
                        viewer_pill(
                            ui,
                            &format!(
                                "{} {} · {}",
                                n,
                                if n == 1 { "entry" } else { "entries" },
                                size_label(total_uncompressed)
                            ),
                            p.muted,
                            p,
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !self.archive_filter.is_empty() && ui.small_button("×").clicked() {
                                self.archive_filter.clear();
                            }
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.archive_filter)
                                    .id(ui.make_persistent_id(("archive-entry-filter", self.instance_id)))
                                    .hint_text("Filter archive entries…")
                                    .desired_width(210.0_f32),
                            );
                            if self.focus_archive_filter {
                                resp.request_focus();
                                self.focus_archive_filter = false;
                            }
                        });
                    });
                    ui.add_space(5.0_f32);

                    // Clickable breadcrumb trail inside archive
                    use ai_personas::library_folders::{self, Entry as FolderEntry};
                    let filter = self.archive_filter.trim().to_lowercase();
                    if filter.is_empty() {
                        let mut nav_dir: Option<String> = None;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                            if !self.archive_folders.directory.is_empty()
                                && ui
                                    .small_button("↑ Up")
                                    .on_hover_text("Parent folder")
                                    .clicked()
                            {
                                nav_dir = Some(
                                    self.archive_folders
                                        .directory
                                        .rsplit_once('/')
                                        .map_or("", |pair| pair.0)
                                        .to_owned(),
                                );
                            }
                            let at_root = self.archive_folders.directory.is_empty();
                            let root_txt = if at_root {
                                design::semibold("Package root", theme::SMALL_TEXT).color(p.text)
                            } else {
                                design::medium("Package root", theme::SMALL_TEXT)
                                    .color(p.ink_on(p.accent, p.canvas))
                            };
                            if ui
                                .add(egui::Button::new(root_txt).frame(false))
                                .clicked()
                                && !at_root
                            {
                                nav_dir = Some(String::new());
                            }
                            if !at_root {
                                let parts: Vec<&str> =
                                    self.archive_folders.directory.split('/').collect();
                                let mut accum = String::new();
                                for (i, part) in parts.iter().enumerate() {
                                    if !accum.is_empty() {
                                        accum.push('/');
                                    }
                                    accum.push_str(part);
                                    ui.label(
                                        egui::RichText::new("›")
                                            .size(theme::SMALL_TEXT)
                                            .color(p.muted),
                                    );
                                    let is_last = i + 1 == parts.len();
                                    let seg_txt = if is_last {
                                        design::semibold(*part, theme::SMALL_TEXT).color(p.text)
                                    } else {
                                        design::medium(*part, theme::SMALL_TEXT)
                                            .color(p.ink_on(p.accent, p.canvas))
                                    };
                                    if ui
                                        .add(egui::Button::new(seg_txt).frame(false))
                                        .clicked()
                                        && !is_last
                                    {
                                        nav_dir = Some(accum.clone());
                                    }
                                }
                            }
                        });
                        if let Some(dir) = nav_dir {
                            self.archive_folders.directory = dir;
                        }
                    } else {
                        ui.horizontal(|ui| {
                            viewer_pill(ui, "SEARCH ALL FOLDERS", p.accent, p);
                        });
                    }
                    ui.add_space(4.0_f32);

                    let archive_dirty = self.archive_cache.serial != self.serial
                        || self.archive_cache.directory != self.archive_folders.directory
                        || self.archive_cache.filter != filter
                        || self.archive_cache.sort != self.archive_sort;
                    if archive_dirty {
                        let rows = library_folders::entries(
                            filter
                                .is_empty()
                                .then_some(self.archive_folders.directory.as_str()),
                            entries
                                .iter()
                                .enumerate()
                                .filter(|(_, e)| {
                                    filter.is_empty() || e.name.to_lowercase().contains(&filter)
                                })
                                .map(|(i, e)| (i, e.name.as_str())),
                        );

                        let mut folders_out: Vec<(String, usize)> = Vec::new();
                        let mut files_out: Vec<usize> = Vec::new();
                        for row in rows {
                            match row {
                                FolderEntry::Folder { name, files } => {
                                    folders_out.push((name, files))
                                }
                                FolderEntry::File(i) => files_out.push(i),
                            }
                        }
                        if matches!(self.archive_sort, ArchiveSort::NameDesc) {
                            folders_out.reverse();
                        }
                        files_out.sort_by(|&a, &b| {
                            let ea = &entries[a];
                            let eb = &entries[b];
                            let na = library_folders::split(&ea.name).1;
                            let nb = library_folders::split(&eb.name).1;
                            match self.archive_sort {
                                ArchiveSort::NameAsc => na
                                    .to_ascii_lowercase()
                                    .cmp(&nb.to_ascii_lowercase())
                                    .then(ea.index.cmp(&eb.index)),
                                ArchiveSort::NameDesc => nb
                                    .to_ascii_lowercase()
                                    .cmp(&na.to_ascii_lowercase())
                                    .then(ea.index.cmp(&eb.index)),
                                ArchiveSort::SizeDesc => eb
                                    .size
                                    .cmp(&ea.size)
                                    .then(na.to_ascii_lowercase().cmp(&nb.to_ascii_lowercase())),
                                ArchiveSort::SizeAsc => ea
                                    .size
                                    .cmp(&eb.size)
                                    .then(na.to_ascii_lowercase().cmp(&nb.to_ascii_lowercase())),
                                ArchiveSort::TypeAsc => {
                                    let ta = renderers::probe_path(&ea.name, None).tag;
                                    let tb = renderers::probe_path(&eb.name, None).tag;
                                    ta.cmp(tb).then(
                                        na.to_ascii_lowercase().cmp(&nb.to_ascii_lowercase()),
                                    )
                                }
                                ArchiveSort::TypeDesc => {
                                    let ta = renderers::probe_path(&ea.name, None).tag;
                                    let tb = renderers::probe_path(&eb.name, None).tag;
                                    tb.cmp(ta).then(
                                        na.to_ascii_lowercase().cmp(&nb.to_ascii_lowercase()),
                                    )
                                }
                            }
                        });
                        let has_subline = !filter.is_empty()
                            || files_out.iter().any(|&i| entries[i].note.is_some());
                        self.archive_cache.rows.clear();
                        self.archive_cache
                            .rows
                            .reserve(folders_out.len() + files_out.len());
                        for (name, count) in folders_out {
                            self.archive_cache
                                .rows
                                .push(ArchiveRow::Folder { name, count });
                        }
                        for i in files_out {
                            self.archive_cache.rows.push(ArchiveRow::File(i));
                        }
                        self.archive_cache.serial = self.serial;
                        self.archive_cache.directory = self.archive_folders.directory.clone();
                        self.archive_cache.filter = filter.clone();
                        self.archive_cache.sort = self.archive_sort;
                        self.archive_cache.has_subline = has_subline;
                    }

                    let mut enter_folder: Option<String> = None;
                    let catalog_frame = egui::Frame::new()
                        .fill(p.panel)
                        .stroke(egui::Stroke::new(1.0_f32, p.border))
                        .corner_radius(6)
                        .inner_margin(0)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width().max(1.0_f32));
                            // Sortable header bar
                            egui::Frame::new()
                                .fill(p.header)
                                .inner_margin(egui::Margin::symmetric(10, 5))
                                .show(ui, |ui| {
                                    ui.spacing_mut().interact_size.y = 20.0_f32;
                                    ui.spacing_mut().button_padding = egui::vec2(0.0_f32, 0.0_f32);
                                    let cur_sort = self.archive_sort;
                                    let (left_sort, right_sort) = egui::Sides::new()
                                        .height(20.0_f32)
                                        .shrink_left()
                                        .spacing(8.0_f32)
                                        .show(
                                            ui,
                                            |ui| -> Option<ArchiveSort> {
                                                let name_lbl = match cur_sort {
                                                    ArchiveSort::NameAsc => "Name  ▲",
                                                    ArchiveSort::NameDesc => "Name  ▼",
                                                    _ => "Name",
                                                };
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            design::semibold(name_lbl, 12.0_f32)
                                                                .color(p.text),
                                                        )
                                                        .frame(false)
                                                        .min_size(egui::vec2(0.0_f32, 20.0_f32)),
                                                    )
                                                    .clicked()
                                                {
                                                    Some(match cur_sort {
                                                        ArchiveSort::NameAsc => {
                                                            ArchiveSort::NameDesc
                                                        }
                                                        _ => ArchiveSort::NameAsc,
                                                    })
                                                } else {
                                                    None
                                                }
                                            },
                                            |ui| -> Option<ArchiveSort> {
                                                let mut next = None;
                                                ui.spacing_mut().item_spacing.x = 12.0_f32;
                                                let type_lbl = match cur_sort {
                                                    ArchiveSort::TypeAsc => "Type  ▲",
                                                    ArchiveSort::TypeDesc => "Type  ▼",
                                                    _ => "Type",
                                                };
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            design::medium(type_lbl, 12.0_f32)
                                                                .color(p.muted),
                                                        )
                                                        .frame(false)
                                                        .min_size(egui::vec2(0.0_f32, 20.0_f32)),
                                                    )
                                                    .clicked()
                                                {
                                                    next = Some(match cur_sort {
                                                        ArchiveSort::TypeAsc => {
                                                            ArchiveSort::TypeDesc
                                                        }
                                                        _ => ArchiveSort::TypeAsc,
                                                    });
                                                }
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(76.0_f32, 20.0_f32),
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        let size_lbl = match cur_sort {
                                                            ArchiveSort::SizeDesc => "Size  ▼",
                                                            ArchiveSort::SizeAsc => "Size  ▲",
                                                            _ => "Size",
                                                        };
                                                        if ui
                                                            .add(
                                                                egui::Button::new(
                                                                    design::medium(
                                                                        size_lbl,
                                                                        12.0_f32,
                                                                    )
                                                                    .color(p.muted),
                                                                )
                                                                .frame(false)
                                                                .min_size(egui::vec2(
                                                                    0.0_f32, 20.0_f32,
                                                                )),
                                                            )
                                                            .clicked()
                                                        {
                                                            next = Some(match cur_sort {
                                                                ArchiveSort::SizeDesc => {
                                                                    ArchiveSort::SizeAsc
                                                                }
                                                                _ => ArchiveSort::SizeDesc,
                                                            });
                                                        }
                                                    },
                                                );
                                                next
                                            },
                                        );
                                    if let Some(next) = left_sort.or(right_sort) {
                                        self.archive_sort = next;
                                    }
                                });

                            let total_rows = self.archive_cache.rows.len();
                            let inner_h = if self.archive_cache.has_subline {
                                36.0_f32
                            } else {
                                22.0_f32
                            };
                            let row_h = inner_h + 10.0_f32;
                            if total_rows == 0 {
                                egui::Frame::new()
                                    .inner_margin(egui::Margin::symmetric(10, 10))
                                    .show(ui, |ui| {
                                        ui.weak("No matching entries.");
                                    });
                            } else {
                                egui::ScrollArea::vertical()
                                    .id_salt((
                                        "archive",
                                        self.serial,
                                        &self.archive_folders.directory,
                                        &filter,
                                    ))
                                    .auto_shrink([false, false])
                                    .show_rows(ui, row_h, total_rows, |ui, row_range| {
                                        ui.spacing_mut().item_spacing.y = 0.0_f32;
                                        let end = row_range.end.min(self.archive_cache.rows.len());
                                        let start = row_range.start.min(end);
                                        for (offset, row) in
                                            self.archive_cache.rows[start..end].iter().enumerate()
                                        {
                                            let row_num = start + offset;
                                            let row_bg = if row_num % 2 == 1 {
                                                p.field
                                            } else {
                                                p.panel
                                            };
                                            match row {
                                                ArchiveRow::Folder {
                                                    name: fname,
                                                    count: fcount,
                                                } => {
                                                    let fcount = *fcount;
                                                    let next_path = library_folders::child(
                                                        &self.archive_folders.directory,
                                                        fname,
                                                    );
                                                    egui::Frame::new()
                                                        .fill(row_bg)
                                                        .inner_margin(egui::Margin::symmetric(
                                                            10, 5,
                                                        ))
                                                        .show(ui, |ui| {
                                                            egui::Sides::new()
                                                                .height(inner_h)
                                                                .shrink_left()
                                                                .spacing(8.0_f32)
                                                                .show(
                                                                    ui,
                                                                    |ui| {
                                                                        theme::glyph(
                                                                            ui,
                                                                            theme::Icon::Folder,
                                                                            p.ink_on(
                                                                                theme::ACCENT,
                                                                                row_bg,
                                                                            ),
                                                                        );
                                                                        if ui
                                                                            .add(
                                                                                egui::Button::new(
                                                                                    design::semibold(
                                                                                        fname,
                                                                                        14.5_f32,
                                                                                    )
                                                                                    .color(p.text),
                                                                                )
                                                                                .frame(false)
                                                                                .truncate(),
                                                                            )
                                                                            .on_hover_ui(|ui| {
                                                                                ui.label(format!(
                                                                                    "{next_path}/ · {fcount} {}",
                                                                                    if fcount == 1 {
                                                                                        "file"
                                                                                    } else {
                                                                                        "files"
                                                                                    }
                                                                                ));
                                                                            })
                                                                            .clicked()
                                                                        {
                                                                            enter_folder = Some(
                                                                                next_path.clone(),
                                                                            );
                                                                        }
                                                                    },
                                                                    |ui| {
                                                                        ui.spacing_mut()
                                                                            .item_spacing
                                                                            .x = 12.0_f32;
                                                                        format_tag_pill(
                                                                            ui,
                                                                            "DIR",
                                                                            theme::ACCENT,
                                                                            p,
                                                                            dark,
                                                                        );
                                                                        ui.allocate_ui_with_layout(
                                                                            egui::vec2(
                                                                                76.0_f32, 22.0_f32,
                                                                            ),
                                                                            egui::Layout::right_to_left(
                                                                                egui::Align::Center,
                                                                            ),
                                                                            |ui| {
                                                                                ui.label(
                                                                                    egui::RichText::new(
                                                                                        format!(
                                                                                            "{fcount} {}",
                                                                                            if fcount == 1 {
                                                                                                "file"
                                                                                            } else {
                                                                                                "files"
                                                                                            }
                                                                                        ),
                                                                                    )
                                                                                    .monospace()
                                                                                    .size(11.5_f32)
                                                                                    .color(p.muted),
                                                                                );
                                                                            },
                                                                        );
                                                                    },
                                                                );
                                                        });
                                                }
                                                ArchiveRow::File(i) => {
                                                    let Some(entry) = entries.get(*i) else {
                                                        continue;
                                                    };
                                                    let (parent, name) =
                                                        library_folders::split(&entry.name);
                                                    let pres =
                                                        renderers::probe_path(&entry.name, None);
                                                    ui.push_id(entry.index, |ui| {
                                                        egui::Frame::new()
                                                            .fill(row_bg)
                                                            .inner_margin(egui::Margin::symmetric(
                                                                10, 5,
                                                            ))
                                                            .show(ui, |ui| {
                                                                egui::Sides::new()
                                                                    .height(inner_h)
                                                                    .shrink_left()
                                                                    .spacing(10.0_f32)
                                                                    .show(
                                                                        ui,
                                                                        |ui| {
                                                                            ui.vertical(|ui| {
                                                                                ui.spacing_mut()
                                                                                    .item_spacing
                                                                                    .y = 1.0_f32;
                                                                                if ui
                                                                                    .add_enabled(
                                                                                        entry
                                                                                            .note
                                                                                            .is_none(),
                                                                                        egui::Button::new(
                                                                                            egui::RichText::new(name)
                                                                                                .color(if entry.note.is_none() {
                                                                                                    p.text
                                                                                                } else {
                                                                                                    p.muted
                                                                                                }),
                                                                                        )
                                                                                        .frame(false)
                                                                                        .truncate(),
                                                                                    )
                                                                                    .on_hover_text(
                                                                                        &entry.name,
                                                                                    )
                                                                                    .clicked()
                                                                                {
                                                                                    archive_entry = Some((
                                                                                        *format,
                                                                                        entry.index,
                                                                                        entry
                                                                                            .name
                                                                                            .clone(),
                                                                                        container_override
                                                                                            .clone(),
                                                                                    ));
                                                                                }
                                                                                if !filter.is_empty()
                                                                                    && !parent
                                                                                        .is_empty()
                                                                                {
                                                                                    ui.add(
                                                                                        egui::Label::new(
                                                                                            egui::RichText::new(parent)
                                                                                                .monospace()
                                                                                                .size(11.0_f32)
                                                                                                .color(p.muted),
                                                                                        )
                                                                                        .truncate(),
                                                                                    )
                                                                                    .on_hover_text(
                                                                                        parent,
                                                                                    );
                                                                                } else if let Some(
                                                                                    note,
                                                                                ) = &entry.note
                                                                                {
                                                                                    ui.add(
                                                                                        egui::Label::new(
                                                                                            egui::RichText::new(note)
                                                                                                .size(11.0_f32)
                                                                                                .color(p.muted),
                                                                                        )
                                                                                        .truncate(),
                                                                                    );
                                                                                }
                                                                            });
                                                                        },
                                                                        |ui| {
                                                                            ui.spacing_mut()
                                                                                .item_spacing
                                                                                .x = 12.0_f32;
                                                                            format_tag_pill(
                                                                                ui,
                                                                                pres.tag,
                                                                                pres.color,
                                                                                p,
                                                                                dark,
                                                                            );
                                                                            ui.allocate_ui_with_layout(
                                                                                egui::vec2(
                                                                                    76.0_f32,
                                                                                    22.0_f32,
                                                                                ),
                                                                                egui::Layout::right_to_left(
                                                                                    egui::Align::Center,
                                                                                ),
                                                                                |ui| {
                                                                                    ui.label(
                                                                                        egui::RichText::new(
                                                                                            size_label(
                                                                                                entry
                                                                                                    .size,
                                                                                            ),
                                                                                        )
                                                                                        .monospace()
                                                                                        .size(
                                                                                            11.5_f32,
                                                                                        )
                                                                                        .color(
                                                                                            p.muted,
                                                                                        ),
                                                                                    )
                                                                                    .on_hover_ui(
                                                                                        |ui| {
                                                                                            ui.label(format!(
                                                                                                "{} bytes",
                                                                                                format_u64(entry.size)
                                                                                            ));
                                                                                        },
                                                                                    );
                                                                                },
                                                                            );
                                                                        },
                                                                    );
                                                            });
                                                    });
                                                }
                                            }
                                        }
                                    });
                            }
                        });
                    design::specimen_card_chrome(
                        ui.painter(),
                        catalog_frame.response.rect,
                        6.0_f32,
                        None,
                        p,
                        dark,
                    );
                    if let Some(dir) = enter_folder {
                        self.archive_folders.directory = dir;
                    }
                }
                Body::Database(page) => {
                    let desired = if self.find_open {
                        self.find_query.as_str()
                    } else {
                        ""
                    };
                    if desired != self.last_dispatched_find {
                        self.table.set_filter(desired.to_owned());
                        self.last_dispatched_find = desired.to_owned();
                    }
                    if let Some((table, index)) = page.ui(ui, &mut self.table) {
                        deferred_db = Some((page.db.clone(), table, index));
                    }
                }
                Body::Book(book) => {
                    let desired = if self.find_open {
                        self.find_query.as_str()
                    } else {
                        ""
                    };
                    if desired != self.last_dispatched_find {
                        self.office.set_search(desired.to_owned());
                        self.last_dispatched_find = desired.to_owned();
                    }
                    book.ui(ui, &mut self.office, &mut self.table);
                }
                Body::Wave(wave) => wave.ui(ui),
                Body::Score(score) => score.ui(ui),
                Body::Logic(trace) => {
                    ui.push_id(("logic-timing", self.serial), |ui| {
                        self.logic.show(ui, trace, &source_name);
                    });
                }
                Body::Stitches(plan) => {
                    plan.ui(ui, &mut self.show_stitch_travel, &mut self.texture)
                }
                Body::Bytes(page) => {
                    if let Some(index) = page.ui(ui, &mut self.source_text) {
                        deferred_byte_page = Some((page.file.clone(), index));
                    }
                }
            }
        }

        if let Some(mesh) = deferred_mesh {
            self.mesh_mut().ui(ui, &mesh);
        }

        if let Some(msg) = copy_toast {
            self.toast = Some((msg, Instant::now(), false));
        }
        if let Some((db, table, index)) = deferred_db {
            self.serial += 1;
            self.table = data_view::TableView::with_header(Some(true));
            self.last_dispatched_find.clear();
            self.loading = self.send_request(Request::Database(self.serial, db, table, index));
            self.load_started = self.loading.then(Instant::now);
            if !self.loading {
                self.error = Some("The database reader is unavailable.".into());
            }
        }
        if let Some((file, index)) = deferred_byte_page {
            self.serial += 1;
            self.loading = self.send_request(Request::BytePage(
                self.serial,
                file,
                index,
                BytePageTarget::Primary,
            ));
            self.load_started = self.loading.then(Instant::now);
            if !self.loading {
                self.error = Some("The file reader is unavailable.".into());
            }
        }
        if let Some((format, index, name, container_override)) = archive_entry {
            if let Some(source) = self.source.clone() {
                let container = container_override.unwrap_or_else(|| source.clone());
                self.trail.push((
                    source,
                    self.archive_folders.clone(),
                    self.archive_filter.clone(),
                ));
                self.load(Source::Member {
                    container: Arc::new(container),
                    format,
                    index,
                    name,
                });
            }
        }
        if let Some(slot) = deferred_switch {
            self.switch_view(slot);
        }
        self.handle_shell_actions(ui.ctx(), shell_actions);
    }

    fn handle_shell_actions(&mut self, ctx: &egui::Context, actions: Vec<ShellAction>) {
        for action in actions {
            match action {
                ShellAction::CopyText(text) => {
                    ctx.copy_text(text);
                    self.toast = Some(("Copied to clipboard".into(), Instant::now(), false));
                }
                ShellAction::SwitchRenderer(id) => {
                    if id.eq_ignore_ascii_case("hex") {
                        self.switch_view(ViewSlot::Hex);
                    } else if id.eq_ignore_ascii_case("source") {
                        self.switch_view(ViewSlot::Source);
                    } else if self.primary_renderer_id.as_deref() == Some(id.as_str()) {
                        self.switch_view(ViewSlot::Primary);
                    } else {
                        self.switch_view(ViewSlot::Registry(id));
                    }
                }
                ShellAction::OpenMember { name } => {
                    let target = match self.decoded.as_ref().map(|d| &d.body) {
                        Some(Body::Archive(fmt, entries, container_override)) => entries
                            .iter()
                            .find(|e| e.name == name && e.note.is_none())
                            .map(|e| (*fmt, e.index, e.name.clone(), container_override.clone())),
                        _ => None,
                    };
                    if let (Some((format, index, member_name, container_override)), Some(source)) =
                        (target, self.source.clone())
                    {
                        let container = container_override.unwrap_or_else(|| source.clone());
                        self.trail.push((
                            source,
                            self.archive_folders.clone(),
                            self.archive_filter.clone(),
                        ));
                        self.load(Source::Member {
                            container: Arc::new(container),
                            format,
                            index,
                            name: member_name,
                        });
                    }
                }
                ShellAction::Toast(msg) => {
                    self.toast = Some((msg, Instant::now(), false));
                }
            }
        }
    }
    fn open_external(&mut self, ctx: &egui::Context, source: Source, choose: bool) {
        self.open_in(ctx, source, if choose { OpenWith::Choose } else { OpenWith::Default });
    }
    fn open_in(&mut self, ctx: &egui::Context, source: Source, how: OpenWith) {
        if self.external_pending.is_some() {
            return;
        }
        self.external_serial += 1;
        let id = self.external_serial;
        self.external_pending = Some(id);
        self.external_error = None;
        let tx = self.external_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<Option<tempfile::TempDir>, String> {
                let application = if matches!(how, OpenWith::Choose) {
                    let Some(path) = rfd::FileDialog::new()
                        .set_title("Choose an application to open this file")
                        .pick_file()
                    else {
                        return Ok(None);
                    };
                    Some(path)
                } else {
                    None
                };
                let mut temporary = None;
                let path = match &source {
                    Source::File(path) => path.clone(),
                    _ => {
                        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
                        let name = source.name();
                        let name = Path::new(&name)
                            .file_name()
                            .filter(|n| !n.is_empty())
                            .unwrap_or(std::ffi::OsStr::new("artifact"));
                        let path = dir.path().join(name);
                        let cancel = native_preview::Cancellation::default();
                        input::copy(&mut source.open_input(&cancel)?, &mut std::fs::File::create(&path).map_err(|e|e.to_string())?, &cancel)?;
                        temporary = Some(dir);
                        path
                    }
                };
                let chose_app = application.is_some();
                let command = application.unwrap_or_else(|| {
                    #[cfg(target_os = "macos")]
                    {
                        PathBuf::from("open")
                    }
                    #[cfg(target_os = "windows")]
                    {
                        PathBuf::from("explorer.exe")
                    }
                    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                    {
                        PathBuf::from("xdg-open")
                    }
                });
                let is_player = matches!(how, OpenWith::Player);
                let player = is_player
                    .then(|| native_preview::executable("ffplay"))
                    .flatten();
                let using_ffplay = player.is_some();
                let used_default_windows_opener =
                    cfg!(target_os = "windows") && !using_ffplay && !chose_app;
                let mut playback = if let Some(player) = player {
                    let mut command = std::process::Command::new(player);
                    command.args([
                        "-autoexit",
                        "-loglevel",
                        "error",
                        "-protocol_whitelist",
                        "file,pipe",
                        "-window_title",
                        "Persona Studio · Playback",
                        "-i",
                    ]);
                    command
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::piped());
                    command
                } else {
                    let mut cmd = std::process::Command::new(command);
                    if is_player {
                        cmd.stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::piped());
                    }
                    cmd
                };
                ai_personas::platform::configure_no_window(&mut playback);
                let path = ai_personas::platform::canonicalize(&path).unwrap_or_else(|_| {
                    if path.is_relative() {
                        match std::env::current_dir() {
                            Ok(cwd) => cwd.join(&path),
                            Err(_) => Path::new(".").join(&path),
                        }
                    } else {
                        path
                    }
                });
                let mut child = playback.arg(&path).spawn().map_err(|e| {
                    if is_player {
                        "Audio playback unavailable on this system".to_owned()
                    } else {
                        format!("Could not open {}: {e}", path.display())
                    }
                })?;
                let stderr_pipe = (using_ffplay || is_player)
                    .then(|| child.stderr.take())
                    .flatten();
                let errors = tx.clone();
                let repaint = ctx.clone();
                let label = source.label();
                std::thread::spawn(move || {
                    use std::io::BufRead;
                    let mut reported = false;
                    let mut stderr_buf = String::new();
                    if let Some(stderr) = stderr_pipe {
                        let reader = std::io::BufReader::new(stderr);
                        for line in reader.lines().map_while(Result::ok) {
                            if !reported && is_fatal_audio_error(&line) {
                                reported = true;
                                let _ = errors.send(ExternalEvent::Failed(
                                    id,
                                    "Audio playback unavailable on this system".into(),
                                ));
                                repaint.request_repaint();
                            }
                            if stderr_buf.len() < 4096 {
                                if !stderr_buf.is_empty() {
                                    stderr_buf.push('\n');
                                }
                                stderr_buf.push_str(&line);
                            }
                        }
                    }
                    if let Ok(status) = child.wait() {
                        if !reported && !status.success() && !used_default_windows_opener {
                            let message = if is_player {
                                if stderr_buf.trim().is_empty() || is_audio_stderr(&stderr_buf) {
                                    "Audio playback unavailable on this system".to_owned()
                                } else {
                                    let first = stderr_buf
                                        .lines()
                                        .map(str::trim)
                                        .find(|l| !l.is_empty())
                                        .unwrap_or("playback failed");
                                    format!("Audio playback unavailable on this system ({first})")
                                }
                            } else {
                                format!(
                                    "The external application for {label} exited with {status}. Choose another application with Open with…"
                                )
                            };
                            let _ = errors.send(ExternalEvent::Failed(id, message));
                            repaint.request_repaint();
                        }
                    }
                });
                Ok(temporary)
            })();
            let _ = tx.send(ExternalEvent::Opened(id, result));
            ctx.request_repaint();
        });
    }
}
fn bar_hairline_sep(ui: &mut egui::Ui, p: theme::Palette) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(5.0_f32, 16.0_f32), egui::Sense::hover());
    ui.painter().line_segment(
        [
            egui::pos2(r.center().x, r.top() + 2.0_f32),
            egui::pos2(r.center().x, r.bottom() - 2.0_f32),
        ],
        egui::Stroke::new(1.0_f32, p.hairline),
    );
}

fn slim_bar_icon_btn(
    ui: &mut egui::Ui,
    icon: theme::Icon,
    active: bool,
    p: theme::Palette,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(26.0_f32, 22.0_f32), egui::Sense::click());
    let fill = if active {
        p.selection
    } else if resp.hovered() {
        p.hover
    } else {
        p.field
    };
    let fg = if active {
        p.ink_on(p.accent, fill)
    } else {
        p.ink_on(p.muted, fill)
    };
    let stroke = if active {
        fg.gamma_multiply(0.55_f32)
    } else if resp.hovered() {
        p.border
    } else {
        p.hairline
    };
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            5,
            fill,
            egui::Stroke::new(0.75_f32, stroke),
            egui::StrokeKind::Inside,
        );
        let icon_rect = egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(12.0_f32));
        theme::paint_icon(painter, icon_rect, icon, fg);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn slim_bar_btn(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    p: theme::Palette,
) -> egui::Response {
    let fill = if active { p.selection } else { p.field };
    let fg = if active {
        p.ink_on(p.accent, fill)
    } else {
        p.ink_on(p.muted, fill)
    };
    let stroke = if active {
        fg.gamma_multiply(0.55_f32)
    } else {
        p.hairline
    };
    let rt = if active {
        design::semibold(label, 11.0_f32).color(fg)
    } else {
        design::medium(label, 11.0_f32).color(fg)
    };
    ui.add(
        egui::Button::new(rt)
            .fill(fill)
            .stroke(egui::Stroke::new(0.75_f32, stroke))
            .corner_radius(5)
            .min_size(egui::vec2(0.0_f32, 22.0_f32)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Crisp 11x11 custom vector info icon (circle + dot + stem) with zero font-glyph dependency.
fn paint_info_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let c = rect.center();
    painter.circle_stroke(c, 4.8_f32, egui::Stroke::new(1.0_f32, color));
    painter.circle_filled(egui::pos2(c.x, c.y - 2.1_f32), 0.85_f32, color);
    painter.line_segment(
        [
            egui::pos2(c.x, c.y - 0.5_f32),
            egui::pos2(c.x, c.y + 2.6_f32),
        ],
        egui::Stroke::new(1.1_f32, color),
    );
}

/// Calm 12 Hz painted arc indicator (avoids 60+ Hz spinner redraw burn).
pub(super) fn paint_calm_arc(ui: &mut egui::Ui, diameter: f32, color: egui::Color32) {
    design::inline_calm_spinner(ui, diameter, color);
}

fn viewer_pill(ui: &mut egui::Ui, text: &str, color: egui::Color32, p: theme::Palette) {
    let fg = p.ink_on(color, p.plinth);
    let font = egui::FontId::new(11.5_f32, theme::font_mono_bold());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let size = galley.size() + egui::vec2(14.0_f32, 4.0_f32);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(rect, 5, p.plinth);
        painter.rect_stroke(
            rect,
            5,
            egui::Stroke::new(0.75_f32, p.hairline),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(
                rect.left() + 7.0_f32,
                rect.center().y - galley.size().y * 0.5_f32,
            ),
            galley,
            fg,
        );
    }
}

fn format_tag_pill(
    ui: &mut egui::Ui,
    text: &str,
    hue: egui::Color32,
    p: theme::Palette,
    dark: bool,
) {
    let fill = p
        .panel
        .lerp_to_gamma(hue, if dark { 0.24_f32 } else { 0.14_f32 });
    let fg = p.ink_on(hue, fill);
    let border = fg.gamma_multiply(0.32_f32);
    let font = egui::FontId::new(11.0_f32, theme::font_mono_bold());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let size = galley.size() + egui::vec2(10.0_f32, 3.0_f32);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(rect, 4, fill);
        painter.rect_stroke(
            rect,
            4,
            egui::Stroke::new(0.75_f32, border),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(
                rect.left() + 5.0_f32,
                rect.center().y - galley.size().y * 0.5_f32,
            ),
            galley,
            fg,
        );
    }
}

fn wasm_kind_tag(kind: &str) -> (&'static str, egui::Color32) {
    let lower = kind.to_ascii_lowercase();
    if lower.contains("func") || lower.starts_with('(') || lower.contains("->") {
        ("FUNC", theme::BLUE)
    } else if lower.contains("mem") {
        ("MEM", theme::GREEN)
    } else if lower.contains("global") {
        ("GLOB", theme::ACCENT)
    } else if lower.contains("table") {
        ("TBL", egui::Color32::from_rgb(148, 122, 198))
    } else {
        ("SYM", egui::Color32::from_rgb(138, 178, 212))
    }
}

fn find_matching_lines<'a>(
    text: &'a str,
    query: &str,
    max_hits: usize,
) -> Vec<(usize, usize, &'a str)> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut offset = 0usize;
    for (idx, line) in text.split('\n').enumerate() {
        if line.to_lowercase().contains(&needle) {
            hits.push((idx + 1, offset, line.trim_end_matches('\r')));
            if hits.len() >= max_hits {
                break;
            }
        }
        offset += line.len() + 1;
    }
    hits
}

fn render_code_plate(
    ui: &mut egui::Ui,
    text: &str,
    language: &str,
    serial: u64,
    text_page: &mut usize,
    code_wrap: bool,
    line_starts: Option<&[usize]>,
) {
    let p = theme::palette(ui);
    let paged = text.len() > 64 * 1024;
    let (shown, start_line) = if paged {
        source_page_with_line(ui, text, text_page, line_starts)
    } else {
        (text, 1)
    };
    egui::Frame::new()
        .fill(p.field)
        .inner_margin(0)
        .show(ui, |ui| {
            if code_wrap {
                egui::ScrollArea::vertical()
                    .id_salt(("artifact-code-wrap", serial, *text_page))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        document::code_view(ui, shown, language, true, start_line);
                        ui.add_space(28.0_f32);
                    });
            } else {
                egui::ScrollArea::both()
                    .id_salt(("artifact-code", serial, *text_page))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        document::code_view(ui, shown, language, false, start_line);
                        ui.add_space(28.0_f32);
                    });
            }
        });
}

fn render_loading_card(
    ui: &mut egui::Ui,
    label: &str,
    converter: Option<&str>,
    started: Option<Instant>,
    cancel_tip: &str,
) -> bool {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let mut cancelled = false;
    let card = egui::Frame::new()
        .fill(p.panel)
        .stroke(egui::Stroke::new(1.0_f32, p.border))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                paint_calm_arc(ui, 16.0_f32, p.accent);
                ui.label(design::semibold(label, 15.5_f32).color(p.text));
                if let Some(conv) = converter {
                    viewer_pill(ui, conv, p.accent, p);
                }
                if let Some(t0) = started {
                    let secs = t0.elapsed().as_secs_f32();
                    viewer_pill(ui, &format!("{secs:.1} s"), p.muted, p);
                }
                if ui
                    .button("Cancel loading")
                    .on_hover_text(cancel_tip)
                    .clicked()
                {
                    cancelled = true;
                }
            });
        });
    design::specimen_card_chrome(ui.painter(), card.response.rect, 8.0_f32, None, p, dark);
    cancelled
}

fn split_diagnostics(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ("Preview unavailable.".into(), None);
    }
    let lines: Vec<&str> = trimmed.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() <= 1 && !trimmed.contains("Traceback") {
        return (trimmed.to_owned(), None);
    }
    let first = lines[0].trim();
    let headline = if trimmed.contains("Traceback (most recent call last):") {
        let last = lines.last().map(|l| l.trim()).unwrap_or(first);
        if last != first && !last.is_empty() {
            format!("{first} — {last}")
        } else {
            first.to_owned()
        }
    } else {
        first.to_owned()
    };
    (headline, Some(trimmed.to_owned()))
}

enum DiagAction {
    None,
    InspectSource,
    InspectHex,
    BackPrimary,
    Retry,
    OpenExternal,
}

fn render_diagnostics_card(
    ui: &mut egui::Ui,
    title: &str,
    raw_error: &str,
    show_source_btn: bool,
    show_hex_btn: bool,
    show_back_primary_btn: bool,
    show_external_btn: bool,
) -> DiagAction {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let (headline, details) = split_diagnostics(raw_error);
    let accent_ink = p.ink_on(theme::ACCENT, p.panel);
    let mut action = DiagAction::None;
    let card = egui::Frame::new()
        .fill(p.panel)
        .stroke(egui::Stroke::new(1.0_f32, p.border))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_max_width(640.0_f32);
            ui.label(design::caption(title, accent_ink));
            ui.add_space(3.0_f32);
            ui.add(
                egui::Label::new(egui::RichText::new(&headline).color(p.text))
                    .wrap()
                    .selectable(true),
            );
            if let Some(full) = &details {
                ui.add_space(6.0_f32);
                egui::CollapsingHeader::new(
                    egui::RichText::new("Converter diagnostics")
                        .size(theme::SMALL_TEXT)
                        .color(p.muted),
                )
                .id_salt(("converter-diag", headline.len(), full.len()))
                .show(ui, |ui| {
                    egui::Frame::new()
                        .fill(p.field)
                        .stroke(egui::Stroke::new(0.75_f32, p.hairline))
                        .corner_radius(5)
                        .inner_margin(8)
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .max_height(180.0_f32)
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(full)
                                                .monospace()
                                                .size(11.5_f32)
                                                .color(p.muted),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                });
                        });
                    ui.add_space(4.0_f32);
                    if ui.small_button("Copy diagnostics").clicked() {
                        ui.ctx().copy_text(full.clone());
                    }
                });
            }
            ui.add_space(8.0_f32);
            ui.horizontal_wrapped(|ui| {
                if show_back_primary_btn && ui.button("Return to primary view").clicked() {
                    action = DiagAction::BackPrimary;
                }
                if show_source_btn && ui.button("Inspect source").clicked() {
                    action = DiagAction::InspectSource;
                }
                if show_hex_btn && ui.button("Inspect bytes (Hex)").clicked() {
                    action = DiagAction::InspectHex;
                }
                if ui.button("Retry").clicked() {
                    action = DiagAction::Retry;
                }
                if show_external_btn && ui.button("Open externally").clicked() {
                    action = DiagAction::OpenExternal;
                }
            });
        });
    design::specimen_card_chrome(
        ui.painter(),
        card.response.rect,
        8.0_f32,
        Some(theme::ACCENT),
        p,
        dark,
    );
    action
}

fn render_note_banner(ui: &mut egui::Ui, note: &str, calm: bool) {
    let p = theme::palette(ui);
    let (headline, details) = split_diagnostics(note);
    if details.is_some() {
        let accent_ink = p.ink_on(theme::ACCENT, p.panel);
        egui::Frame::new()
            .fill(p.panel)
            .stroke(egui::Stroke::new(0.75_f32, p.border))
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&headline)
                            .size(theme::SMALL_TEXT)
                            .color(accent_ink),
                    )
                    .wrap(),
                );
                if let Some(full) = &details {
                    egui::CollapsingHeader::new(
                        egui::RichText::new("Converter diagnostics")
                            .size(11.5_f32)
                            .color(p.muted),
                    )
                    .id_salt(("note-diag", headline.len(), full.len()))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(140.0_f32)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(full)
                                            .monospace()
                                            .size(11.5_f32)
                                            .color(p.muted),
                                    )
                                    .wrap()
                                    .selectable(true),
                                );
                            });
                        if ui.small_button("Copy diagnostics").clicked() {
                            ui.ctx().copy_text(full.clone());
                        }
                    });
                }
            });
    } else if calm {
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(12, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&headline)
                            .size(11.5_f32)
                            .color(p.muted),
                    )
                    .truncate(),
                )
                .on_hover_text(&headline);
            });
    } else {
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(12, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&headline)
                            .small()
                            .color(p.ink(theme::ACCENT)),
                    )
                    .wrap(),
                );
            });
    }
}

fn viewer_toolbar(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let bar = egui::Frame::new()
        .fill(p.header)
        .stroke(egui::Stroke::new(1.0_f32, p.border))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0_f32));
            ui.horizontal_wrapped(add);
        });
    design::specimen_card_chrome(ui.painter(), bar.response.rect, 6.0_f32, None, p, dark);
}

fn paint_viewport_hud_pill(
    painter: &egui::Painter,
    anchor: egui::Pos2,
    align: egui::Align2,
    text: &str,
    white_stage: bool,
    fg: egui::Color32,
) {
    let font = egui::FontId::monospace(11.0_f32);
    let galley = painter.layout_no_wrap(text.to_owned(), font, fg);
    let size = galley.size() + egui::vec2(12.0_f32, 6.0_f32);
    let min = egui::pos2(
        match align.x() {
            egui::Align::Min => anchor.x,
            egui::Align::Center => anchor.x - size.x * 0.5_f32,
            egui::Align::Max => anchor.x - size.x,
        },
        match align.y() {
            egui::Align::Min => anchor.y,
            egui::Align::Center => anchor.y - size.y * 0.5_f32,
            egui::Align::Max => anchor.y - size.y,
        },
    );
    let pill = egui::Rect::from_min_size(min, size);
    let (bg, border) = if white_stage {
        (
            egui::Color32::from_rgba_unmultiplied(248, 246, 240, 228),
            egui::Color32::from_rgba_unmultiplied(154, 150, 140, 180),
        )
    } else {
        (
            egui::Color32::from_rgba_unmultiplied(22, 24, 27, 224),
            egui::Color32::from_rgba_unmultiplied(84, 88, 94, 180),
        )
    };
    painter.rect_filled(pill, 4, bg);
    painter.rect_stroke(
        pill,
        4,
        egui::Stroke::new(0.75_f32, border),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        egui::pos2(
            pill.left() + 6.0_f32,
            pill.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        fg,
    );
}

fn image_hud_btn(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    fg: egui::Color32,
    active_fg: egui::Color32,
    active_fill: egui::Color32,
    mono: bool,
) -> egui::Response {
    let col = if active { active_fg } else { fg };
    let rt = match (mono, active) {
        (true, true) => design::mono_bold(label, 11.0_f32).color(col),
        (true, false) => egui::RichText::new(label)
            .monospace()
            .size(11.0_f32)
            .color(col),
        (false, true) => design::semibold(label, 11.0_f32).color(col),
        (false, false) => design::medium(label, 11.0_f32).color(col),
    };
    ui.add(
        egui::Button::new(rt)
            .fill(if active {
                active_fill
            } else {
                egui::Color32::TRANSPARENT
            })
            .stroke(egui::Stroke::NONE)
            .corner_radius(4)
            .min_size(egui::vec2(0.0_f32, 20.0_f32)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn image_hud_sep(ui: &mut egui::Ui, color: egui::Color32) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(4.0_f32, 14.0_f32), egui::Sense::hover());
    ui.painter().line_segment(
        [
            egui::pos2(r.center().x, r.top() + 2.0_f32),
            egui::pos2(r.center().x, r.bottom() - 2.0_f32),
        ],
        egui::Stroke::new(0.8_f32, color),
    );
}

fn image_preview_mat(
    ui: &mut egui::Ui,
    texture: Option<&egui::TextureHandle>,
    zoom: &mut f32,
    pan: &mut egui::Vec2,
    mat: &mut ImageMat,
    info: &str,
    orientation: Orientation,
) {
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let grid_id = ui.id().with("studio-viewer-grid-overlay");
    let hud_rect_id = ui.id().with("studio-viewer-image-hud-rect");
    let hud_w_id = ui.id().with("studio-viewer-image-hud-w");
    let mut show_grid = ui.data(|d| d.get_temp::<bool>(grid_id)).unwrap_or(false);
    let prev_hud_rect = ui.data(|d| d.get_temp::<egui::Rect>(hud_rect_id));

    let oriented_size = texture.map(|t| orientation.size(t.size_vec2()));
    let dim_readout = match oriented_size {
        Some(sz) => {
            let w = sz.x.round().max(1.0_f32) as u32;
            let h = sz.y.round().max(1.0_f32) as u32;
            format!("{w}×{h}")
        }
        None => info.trim().to_owned(),
    };

    let (rect, response) = ui.allocate_exact_size(
        ui.available_size().max(egui::vec2(40.0_f32, 40.0_f32)),
        egui::Sense::click_and_drag(),
    );
    let pointer_over_hud = egui::Popup::is_any_open(ui.ctx())
        || ui
            .input(|i| i.pointer.hover_pos())
            .is_some_and(|pos| prev_hud_rect.is_some_and(|hr| hr.contains(pos)));

    let painter = ui.painter().with_clip_rect(rect);
    // Outer stage surround strictly uses `p.plinth` (no dark-mode Paper flashbang).
    painter.rect_filled(rect, egui::CornerRadius::ZERO, p.plinth);

    let hud_visible = rect.width() >= 200.0_f32 && rect.height() >= 76.0_f32;
    let pad = (rect.width().min(rect.height()) * 0.035_f32).clamp(12.0_f32, 20.0_f32);
    let bottom_hud_pad = if hud_visible && rect.height() >= 160.0_f32 {
        36.0_f32 + pad
    } else {
        pad
    };
    let stage = egui::Rect::from_min_max(
        egui::pos2(rect.left() + pad, rect.top() + pad),
        egui::pos2(
            (rect.right() - pad).max(rect.left() + pad + 1.0_f32),
            (rect.bottom() - bottom_hud_pad).max(rect.top() + pad + 1.0_f32),
        ),
    );
    let stage_center = stage.center();
    let light_specimen = *mat == ImageMat::Paper;
    let actual_fit = oriented_size
        .map(|sz| {
            (stage.width() / sz.x.max(1.0_f32))
                .min(stage.height() / sz.y.max(1.0_f32))
                .max(0.01_f32)
        })
        .unwrap_or(1.0_f32);

    if !pointer_over_hud {
        if response.dragged() {
            *pan += ui.input(|i| i.pointer.delta());
        }
        if response.hovered() {
            let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll_y.abs() > 0.01_f32 {
                let prev_zoom = *zoom;
                let next_zoom =
                    (prev_zoom * (scroll_y * 0.003_f32).exp()).clamp(0.15_f32, 16.0_f32);
                if let Some(cursor) = response.hover_pos() {
                    let anchor = cursor - stage_center;
                    let ratio = next_zoom / prev_zoom.max(1e-4_f32);
                    *pan = anchor * (1.0_f32 - ratio) + *pan * ratio;
                }
                *zoom = next_zoom;
            }
        }
        if response.double_clicked() {
            if (*zoom - 1.0_f32).abs() < 0.03_f32 && pan.length_sq() < 9.0_f32 {
                *zoom = (1.0_f32 / actual_fit).clamp(0.15_f32, 16.0_f32);
            } else {
                *zoom = 1.0_f32;
            }
            *pan = egui::Vec2::ZERO;
        }
    }

    // Clamp pan so the specimen can never drift off-screen.
    if !pan.x.is_finite() || !pan.y.is_finite() {
        *pan = egui::Vec2::ZERO;
    }
    if let Some(size) = oriented_size {
        let factor = actual_fit * *zoom;
        let half_img = size * factor * 0.5_f32;
        let half_rect = rect.size() * 0.5_f32;
        let keep_x = half_img.x.min(48.0_f32);
        let keep_y = half_img.y.min(48.0_f32);
        let max_x = (half_rect.x + half_img.x - keep_x).max(0.0_f32);
        let max_y = (half_rect.y + half_img.y - keep_y).max(0.0_f32);
        pan.x = pan.x.clamp(-max_x, max_x);
        pan.y = pan.y.clamp(-max_y, max_y);
    }

    let mut grid_pitch_px: Option<u32> = None;
    let mut hover_px: Option<(u32, u32)> = None;

    if let Some(texture) = texture {
        let size = orientation.size(texture.size_vec2());
        let factor = actual_fit * *zoom;
        let target = egui::Rect::from_center_size(stage_center + *pan, size * factor);
        match *mat {
            ImageMat::Paper => {
                if dark {
                    painter.rect_filled(
                        target.translate(egui::vec2(0.0_f32, 4.0_f32)).expand(4.0_f32),
                        egui::CornerRadius::same(2),
                        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 62),
                    );
                    painter.rect_filled(
                        target.translate(egui::vec2(0.0_f32, 2.0_f32)).expand(1.5_f32),
                        egui::CornerRadius::same(1),
                        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 88),
                    );
                } else {
                    painter.rect_filled(
                        target.translate(egui::vec2(0.0_f32, 3.0_f32)).expand(3.5_f32),
                        egui::CornerRadius::same(2),
                        egui::Color32::from_rgba_unmultiplied(40, 36, 28, 24),
                    );
                    painter.rect_filled(
                        target.translate(egui::vec2(0.0_f32, 1.5_f32)).expand(1.0_f32),
                        egui::CornerRadius::same(1),
                        egui::Color32::from_rgba_unmultiplied(40, 36, 28, 42),
                    );
                }
                painter.rect_filled(
                    target,
                    egui::CornerRadius::ZERO,
                    egui::Color32::from_rgb(252, 250, 245),
                );
            }
            ImageMat::Checker => {
                let vis = target.intersect(rect);
                if vis.width() > 0.0_f32
                    && vis.height() > 0.0_f32
                    && vis.width().is_finite()
                    && vis.height().is_finite()
                {
                    let tex = artifacts_checkerboard_texture(painter.ctx());
                    const CELL: f32 = 12.0_f32;
                    let period = CELL * 2.0_f32;
                    let uv = egui::Rect::from_min_max(
                        egui::pos2(
                            (vis.left() - target.left()) / period,
                            (vis.top() - target.top()) / period,
                        ),
                        egui::pos2(
                            (vis.right() - target.left()) / period,
                            (vis.bottom() - target.top()) / period,
                        ),
                    );
                    painter.image(tex.id(), vis, uv, egui::Color32::WHITE);
                }
            }
            ImageMat::Dark => {
                painter.rect_filled(
                    target,
                    egui::CornerRadius::ZERO,
                    egui::Color32::from_rgb(22, 24, 28),
                );
            }
        }
        orientation.paint(&painter, texture.id(), target);
        painter.rect_stroke(
            target,
            egui::CornerRadius::ZERO,
            egui::Stroke::new(
                0.85_f32,
                if dark {
                    egui::Color32::from_rgba_unmultiplied(245, 242, 236, 48)
                } else {
                    egui::Color32::from_rgba_unmultiplied(112, 108, 100, 124)
                },
            ),
            egui::StrokeKind::Outside,
        );

        // Precision pixel calibration grid overlay locked to image coordinates.
        if show_grid && factor > 1e-3_f32 {
            let mut step_img = 512.0_f32;
            for candidate in [
                8.0_f32, 16.0_f32, 32.0_f32, 64.0_f32, 128.0_f32, 256.0_f32, 512.0_f32,
            ] {
                if candidate * factor >= 26.0_f32 {
                    step_img = candidate;
                    break;
                }
            }
            grid_pitch_px = Some(step_img as u32);
            let step_scr = (step_img * factor).max(16.0_f32);
            let minor = egui::Stroke::new(
                0.65_f32,
                if light_specimen {
                    egui::Color32::from_rgba_unmultiplied(40, 56, 78, 40)
                } else {
                    egui::Color32::from_rgba_unmultiplied(196, 214, 232, 30)
                },
            );
            let major = egui::Stroke::new(
                0.95_f32,
                if light_specimen {
                    egui::Color32::from_rgba_unmultiplied(40, 56, 78, 82)
                } else {
                    egui::Color32::from_rgba_unmultiplied(196, 214, 232, 62)
                },
            );
            let first_ix = ((rect.left() - target.left()) / step_scr).floor() as i32;
            let last_ix = ((rect.right() - target.left()) / step_scr).ceil() as i32;
            if (last_ix - first_ix).abs() <= 160 {
                for ix in first_ix..=last_ix {
                    let gx = target.left() + (ix as f32) * step_scr;
                    let stroke = if ix.rem_euclid(4) == 0 { major } else { minor };
                    painter.line_segment(
                        [egui::pos2(gx, rect.top()), egui::pos2(gx, rect.bottom())],
                        stroke,
                    );
                }
            }
            let first_iy = ((rect.top() - target.top()) / step_scr).floor() as i32;
            let last_iy = ((rect.bottom() - target.top()) / step_scr).ceil() as i32;
            if (last_iy - first_iy).abs() <= 160 {
                for iy in first_iy..=last_iy {
                    let gy = target.top() + (iy as f32) * step_scr;
                    let stroke = if iy.rem_euclid(4) == 0 { major } else { minor };
                    painter.line_segment(
                        [egui::pos2(rect.left(), gy), egui::pos2(rect.right(), gy)],
                        stroke,
                    );
                }
            }
            // Center optical reticle crosshair
            let center = target.center();
            let reticle = egui::Stroke::new(1.0_f32, p.accent.gamma_multiply(0.55_f32));
            let arm = 16.0_f32;
            painter.line_segment(
                [
                    egui::pos2(center.x - arm, center.y),
                    egui::pos2(center.x + arm, center.y),
                ],
                reticle,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x, center.y - arm),
                    egui::pos2(center.x, center.y + arm),
                ],
                reticle,
            );
        }

        if !pointer_over_hud {
            if let Some(cursor) = response.hover_pos() {
                if target.contains(cursor) && factor > 1e-4_f32 {
                    let px = ((cursor.x - target.left()) / factor)
                        .floor()
                        .clamp(0.0_f32, (size.x - 1.0_f32).max(0.0_f32)) as u32;
                    let py = ((cursor.y - target.top()) / factor)
                        .floor()
                        .clamp(0.0_f32, (size.y - 1.0_f32).max(0.0_f32)) as u32;
                    hover_px = Some((px, py));
                }
            }
        }
    }

    // Subtle non-colliding corner HUD pills (grid pitch at bottom-left, live hover px at top-left).
    let hud_fg = if !dark {
        egui::Color32::from_rgb(44, 43, 39)
    } else {
        egui::Color32::from_rgb(232, 230, 224)
    };
    if let Some((px, py)) = hover_px {
        if rect.width() > 210.0_f32 && rect.height() > 90.0_f32 {
            paint_viewport_hud_pill(
                &painter,
                egui::pos2(rect.left() + 14.0_f32, rect.top() + 12.0_f32),
                egui::Align2::LEFT_TOP,
                &format!("X {px} · Y {py} px"),
                !dark,
                hud_fg,
            );
        }
    }
    if let Some(pitch) = grid_pitch_px {
        if rect.width() > 460.0_f32 && rect.height() > 90.0_f32 {
            paint_viewport_hud_pill(
                &painter,
                egui::pos2(rect.left() + 14.0_f32, rect.bottom() - 12.0_f32),
                egui::Align2::LEFT_BOTTOM,
                &format!("GRID {pitch} px"),
                !dark,
                hud_fg,
            );
        }
    }

    // Sleek 26px bottom-center translucent floating glass HUD:
    // `[− | 100% | + | Fit] · [Paper | Checker | Dark] · [Grid] · W×H`
    if hud_visible {
        let effective_pct = (actual_fit * *zoom * 100.0_f32).round().max(1.0_f32) as i32;
        let is_fit = (*zoom - 1.0_f32).abs() < 0.02_f32 && pan.length_sq() < 4.0_f32;
        let is_actual = (actual_fit * *zoom - 1.0_f32).abs() < 0.02_f32;
        let show_dims = !dim_readout.is_empty() && rect.width() >= 560.0_f32;
        let show_mats = rect.width() >= 360.0_f32;

        let g = renderers::canvas_kit::floating_glass_hud_palette(dark, p);
        let (glass_border, glass_fg, glass_muted, glass_accent, active_fill) =
            (g.border, g.text, g.muted, g.accent, g.active_bg);

        let hud_h = 26.0_f32;
        let est_w = ui
            .data(|d| d.get_temp::<f32>(hud_w_id))
            .filter(|w| w.is_finite() && *w > 60.0_f32)
            .unwrap_or(if show_dims {
                380.0_f32
            } else if show_mats {
                300.0_f32
            } else {
                180.0_f32
            });
        let safe = renderers::shell::hud_safe_zones(ui.ctx());
        let right_guard = if safe.bottom_right_width > 0.0_f32 {
            (rect.right() - 10.0_f32 - safe.bottom_right_width - 8.0_f32)
                .max(rect.left() + 10.0_f32 + 120.0_f32)
        } else if rect.width() >= 540.0_f32 {
            rect.right() - 156.0_f32
        } else {
            rect.right() - 10.0_f32
        };
        let max_hud_w = (right_guard - (rect.left() + 10.0_f32)).max(120.0_f32);
        let clamped_w = est_w.min(max_hud_w);
        let ideal_left = rect.center().x - clamped_w * 0.5_f32;
        let left = ideal_left
            .min((right_guard - clamped_w).max(rect.left() + 10.0_f32))
            .max(rect.left() + 10.0_f32);
        let hud_bounds = egui::Rect::from_min_size(
            egui::pos2(left, rect.bottom() - 10.0_f32 - hud_h),
            egui::vec2((right_guard - left).max(120.0_f32), hud_h),
        );

        let hud_resp = ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt("image-floating-glass-hud")
                .max_rect(hud_bounds)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                renderers::canvas_kit::apply_glass_hud_widget_visuals(ui, &g);
                renderers::canvas_kit::floating_glass_hud_frame(dark, p)
                    .show(ui, |ui| {
                        ui.set_height(20.0_f32);
                        ui.spacing_mut().item_spacing.x = 3.0_f32;
                        ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 1.0_f32);

                        if image_hud_btn(ui, "−", false, glass_fg, glass_accent, active_fill, true)
                            .on_hover_text("Zoom out")
                            .clicked()
                        {
                            *zoom = (*zoom / 1.25_f32).clamp(0.15_f32, 16.0_f32);
                        }
                        if image_hud_btn(
                            ui,
                            &format!("{effective_pct}%"),
                            is_actual,
                            glass_fg,
                            glass_accent,
                            active_fill,
                            true,
                        )
                        .on_hover_text("Inspect at 100% native 1:1 pixel scale")
                        .clicked()
                        {
                            *zoom = (1.0_f32 / actual_fit).clamp(0.15_f32, 16.0_f32);
                            *pan = egui::Vec2::ZERO;
                        }
                        if image_hud_btn(ui, "+", false, glass_fg, glass_accent, active_fill, true)
                            .on_hover_text("Zoom in")
                            .clicked()
                        {
                            *zoom = (*zoom * 1.25_f32).clamp(0.15_f32, 16.0_f32);
                        }
                        if image_hud_btn(ui, "Fit", is_fit, glass_fg, glass_accent, active_fill, false)
                            .on_hover_text("Fit specimen inside viewport")
                            .clicked()
                        {
                            *zoom = 1.0_f32;
                            *pan = egui::Vec2::ZERO;
                        }

                        if show_mats {
                            image_hud_sep(ui, glass_border);
                            for (choice, label, tip) in [
                                (ImageMat::Paper, "Paper", "Archival paper mat"),
                                (ImageMat::Checker, "Checker", "Transparency checkerboard mat"),
                                (ImageMat::Dark, "Dark", "Dark drafting stage"),
                            ] {
                                if image_hud_btn(
                                    ui,
                                    label,
                                    *mat == choice,
                                    glass_muted,
                                    glass_accent,
                                    active_fill,
                                    false,
                                )
                                .on_hover_text(tip)
                                .clicked()
                                {
                                    *mat = choice;
                                }
                            }
                        }

                        image_hud_sep(ui, glass_border);
                        if image_hud_btn(
                            ui,
                            "Grid",
                            show_grid,
                            glass_muted,
                            glass_accent,
                            active_fill,
                            false,
                        )
                        .on_hover_text("Toggle pixel calibration grid and reticle")
                        .clicked()
                        {
                            show_grid = !show_grid;
                        }

                        if show_dims {
                            image_hud_sep(ui, glass_border);
                            ui.label(
                                egui::RichText::new(&dim_readout)
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(glass_muted),
                            )
                            .on_hover_text(if info.trim().is_empty() {
                                dim_readout.clone()
                            } else {
                                info.trim().to_owned()
                            });
                        }
                    })
                    .response
            },
        );
        ui.data_mut(|d| {
            d.insert_temp(hud_rect_id, hud_resp.inner.rect);
            d.insert_temp(hud_w_id, hud_resp.inner.rect.width());
        });
    }
    ui.data_mut(|d| d.insert_temp(grid_id, show_grid));
}
impl Drop for Viewer {
    fn drop(&mut self) {
        self.shutdown_worker();
    }
}
fn extension(path: &Path) -> String {
    path.extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}
fn category(path: &Path) -> usize {
    let ext = extension(path);
    if ArchiveFormat::for_name(&path.to_string_lossy()).is_some()
        || matches!(ext.as_str(), "zst" | "tzst")
    {
        return 5;
    }
    match ext.as_str() {
        "png" | "apng" | "jpg" | "jpeg" | "webp" | "gif" | "svg" | "bmp" | "tiff" | "tif" | "ico" | "dxf" | "qoi" | "tga" | "hdr" | "dds" | "avif" | "heic" | "exr" | "jxl" | "psd" | "jp2" | "pcx" | "ppm" | "pgm" => 1,
        "stl" | "obj" | "glb" | "gltf" | "3mf" | "scad" | "step" | "stp" | "iges" | "igs" | "blend" | "fcstd" => 2,
        "csv" | "tsv" | "json" | "jsonl" | "ndjson" | "yaml" | "yml" | "toml" | "ini" | "xml" | "h5" | "hdf5" | "hdf" | "sqlite" | "sqlite3" | "db" | "xlsx" | "xls" | "xlsm" | "xlsb" | "xlam" | "ods" => 4,
        "vcd" | "kicad_pcb" | "kicad_sch" | "kicad_pro" | "kicad_mod" | "kicad_sym" | "gbrjob" | "net" | "brd" | "sch" | "gbr" | "ger" | "gerber" | "gtl" | "gbl" | "gts" | "gbs" | "gto" | "gbo" | "gtp" | "gbp" | "gko" | "gml" | "gm1" | "drl" | "xln" | "exc" => 7,
        ext if ext.strip_prefix('g').is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())) => 7,
        "mp3" | "wav" | "ogg" | "flac" | "m4a" | "aac" | "mp4" | "mov" | "webm" | "avi" | "mkv" | "m4v" | "mid" | "midi" | "opus" | "aif" | "aiff" | "mpg" | "mpeg" | "ogv" | "wmv" | "flv" => 8,
        "bin" | "dst" | "dwg" | "wasm" => 6,
        _ => 3,
    }
}
fn artifacts_checkerboard_texture(ctx: &egui::Context) -> egui::TextureHandle {
    let id = egui::Id::new("artifacts-image-mat-checkerboard-gpu-2x2-v1");
    if let Some(tex) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return tex;
    }
    let light = egui::Color32::from_rgb(232, 232, 230);
    let dark_sq = egui::Color32::from_rgb(198, 198, 194);
    let img = egui::ColorImage {
        size: [2, 2],
        source_size: egui::vec2(2.0_f32, 2.0_f32),
        pixels: vec![light, dark_sq, dark_sq, light],
    };
    let tex = ctx.load_texture(
        "artifacts-image-mat-checkerboard",
        img,
        egui::TextureOptions::NEAREST_REPEAT,
    );
    ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
    tex
}

fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = Vec::with_capacity((text.len() / 48).clamp(1, 65_536));
    starts.push(0);
    for (idx, &b) in text.as_bytes().iter().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

// Each boundary depends only on its page number. Nearby line endings give
// readable excerpts, including when the source contains a single long line.
fn source_page_with_line<'a>(
    ui: &mut egui::Ui,
    text: &'a str,
    page: &mut usize,
    line_starts: Option<&[usize]>,
) -> (&'a str, usize) {
    const CHUNK: usize = 12 * 1024;
    let pages = text.len().div_ceil(CHUNK).max(1);
    *page = (*page).min(pages - 1);
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(*page > 0, egui::Button::new("Previous page").small())
            .clicked()
        {
            *page -= 1;
        }
        let mut number = *page + 1;
        ui.label("Page");
        if ui
            .add(egui::DragValue::new(&mut number).range(1..=pages))
            .changed()
        {
            *page = number - 1;
        }
        ui.label(format!("of {pages}"));
        if ui
            .add_enabled(*page + 1 < pages, egui::Button::new("Next page").small())
            .clicked()
        {
            *page += 1;
        }
    });
    let bound = |n: usize| {
        if n == 0 {
            return 0;
        }
        if n >= pages {
            return text.len();
        }
        let mut end = n * CHUNK;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.as_bytes()[end.saturating_sub(512)..end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(end, |i| end.saturating_sub(512) + i + 1)
    };
    let (start, end) = (bound(*page), bound(*page + 1));
    let start_line = if let Some(starts) = line_starts.filter(|s| !s.is_empty()) {
        starts.partition_point(|&off| off <= start).max(1)
    } else {
        text[..start].bytes().filter(|&b| b == b'\n').count() + 1
    };
    ui.small(format!(
        "Source bytes {}–{} of {} · starting at line {}",
        start + 1,
        end,
        text.len(),
        start_line
    ));
    (&text[start..end], start_line)
}

pub(super) fn source_page<'a>(ui: &mut egui::Ui, text: &'a str, page: &mut usize) -> &'a str {
    source_page_with_line(ui, text, page, None).0
}

fn size_label(size: u64) -> String {
    super::fmt::format_bytes(size)
}

fn scan_subdirs(
    root: &Path,
    show_hidden: bool,
    cancel: &native_preview::Cancellation,
) -> Vec<PathBuf> {
    const MAX_SCAN_DEPTH: usize = 32;
    const MAX_SCAN_DIRS: usize = 25_000;
    let Ok(root) = std::fs::canonicalize(root) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    let mut stack = vec![(root.clone(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if cancel.is_cancelled() || dirs.len() >= MAX_SCAN_DIRS {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.is_cancelled() || dirs.len() >= MAX_SCAN_DIRS {
                break;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !show_hidden
                && (name.starts_with('.')
                    || matches!(name.as_ref(), "__pycache__" | "node_modules"))
            {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let path = entry.path();
                if let Ok(rel) = path.strip_prefix(&root) {
                    if !rel.as_os_str().is_empty() {
                        dirs.push(rel.to_path_buf());
                    }
                }
                if depth < MAX_SCAN_DEPTH {
                    stack.push((path, depth + 1));
                }
            }
        }
    }
    dirs.sort();
    dirs
}

fn is_fatal_audio_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("audio open failed")
        || lower.contains("failed to open audio")
        || lower.contains("could not open audio")
        || lower.contains("cannot open audio")
        || lower.contains("no available audio device")
        || lower.contains("could not initialize sdl")
        || lower.contains("sdl_openaudio")
        || lower.contains("no soundcard")
}

fn is_audio_stderr(text: &str) -> bool {
    if is_fatal_audio_error(text) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("alsa")
        || lower.contains("pulseaudio")
        || lower.contains("pipewire")
        || lower.contains("audio device")
        || lower.contains("sdl")
}

fn concise_external_toast(error: &str) -> String {
    if error.starts_with("Audio playback unavailable") {
        "Audio playback unavailable".to_owned()
    } else {
        "External launch failed".to_owned()
    }
}

fn format_u64(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalescing_queue_preserves_distinct_request_lanes_and_coalesces_duplicates() {
        let mut q: CoalescingQueue<RequestLane, &str> = CoalescingQueue::new();
        q.push(RequestLane::Scan, "scan-1");
        q.push(RequestLane::Primary, "load-1");
        q.push(RequestLane::Scan, "scan-2");
        q.push(RequestLane::AltHex, "hex-1");
        q.push(RequestLane::Primary, "load-2");
        q.push(RequestLane::AltSource, "src-1");
        q.push(RequestLane::BytePage(BytePageTarget::Primary), "bp-prim-1");
        q.push(RequestLane::BytePage(BytePageTarget::AltHex), "bp-hex-1");
        q.push(RequestLane::BytePage(BytePageTarget::Primary), "bp-prim-2");

        let mut drained = Vec::new();
        while let Some(item) = q.pop() {
            drained.push(item);
        }
        assert_eq!(
            drained,
            vec!["scan-2", "load-2", "hex-1", "src-1", "bp-prim-2", "bp-hex-1"]
        );
    }
}
