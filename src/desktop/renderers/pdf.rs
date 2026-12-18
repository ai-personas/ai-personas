//! Built-in PDF document renderer (`builtin.pdf`) for `RendererRegistry`.
//!
//! Probes page count and rasterizes page 1 immediately off the UI thread via
//! `ai_personas::pdf_preview` (sandboxed local Poppler) for instant opening, then
//! lazily rasterizes pages `2..=N` on demand via a single cancellable background
//! worker into a bounded 6-page `Arc<egui::ColorImage>` LRU cache and a 3-texture
//! (`active ± 1`) GPU sliding window inside `PdfDocView::ui`.

use super::{
    canvas_kit::{glass_hud_btn, glass_hud_btn_sized, glass_hud_divider},
    FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
    RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{
    design,
    page_view::{self, Orientation},
    theme,
};
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui,
    UiBuilder, Vec2,
};
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs,
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, OnceLock,
    },
    time::{Duration, Instant},
};

const MAX_PDF_BYTES: u64 = 24 * 1024 * 1024;
const PAGE_CACHE_CAPACITY: usize = 6;
const PAGE_TEXT_CACHE_LIMIT: usize = 128;
const MAX_PAGE_TEXT_BYTES: usize = 512 * 1024;
const GPU_TEXTURE_WINDOW_RADIUS: usize = 1;
const SINGLE_PAGE_MAX_SIDE: u32 = 2200;
const MULTI_PAGE_MAX_SIDE: u32 = 1600;
const MAX_PNG_DIM: u32 = 4096;
const MAX_PNG_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
const FIRST_PAGE_TIMEOUT: Duration = Duration::from_secs(12);
const PAGE_RENDER_TIMEOUT: Duration = Duration::from_secs(15);
const PAGE_TEXT_TIMEOUT: Duration = Duration::from_secs(3);
const ON_DEMAND_TEXT_TIMEOUT: Duration = Duration::from_secs(2);
const PREFETCH_DEBOUNCE: Duration = Duration::from_millis(60);
const MIN_ZOOM: f32 = 0.15;
const MAX_ZOOM: f32 = 8.0;

static NEXT_PDF_VIEW_ID: AtomicU64 = AtomicU64::new(1);

/// Built-in primary PDF renderer backed by sandboxed Poppler rasterization.
pub struct PdfDocRenderer;

impl PdfDocRenderer {
    fn static_descriptor() -> &'static RendererDescriptor {
        static DESC: OnceLock<RendererDescriptor> = OnceLock::new();
        DESC.get_or_init(|| {
            RendererDescriptor::builtin(
                "builtin.pdf",
                "PDF Document",
                RendererGroup::Primary,
                95,
                Some(MAX_PDF_BYTES),
                true,
                "Interactive PDF page viewer with paper framing, zoom, rotation, and page navigation",
            )
        })
    }
}

impl FileRenderer for PdfDocRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        Self::static_descriptor()
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        let mime = probe
            .declared_mime
            .split(';')
            .next()
            .map(str::trim)
            .unwrap_or("");
        if probe.format_id.eq_ignore_ascii_case("pdf")
            || probe.ext.eq_ignore_ascii_case("pdf")
            || mime.eq_ignore_ascii_case("application/pdf")
        {
            return Some(95);
        }
        None
    }

    fn runs_external_process(&self) -> bool {
        true
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        if crate::desktop::renderers::plugins::is_active_plugin_cancelled() {
            return Err("PDF preview cancelled.".into());
        }
        let bytes = read_pdf_bytes(input)?;
        let slice = bytes.as_ref();
        if slice.is_empty() || !ai_personas::pdf_preview::is_pdf(slice) {
            return Err("File bytes do not contain a valid PDF header.".into());
        }
        if crate::desktop::renderers::plugins::is_active_plugin_cancelled() {
            return Err("PDF preview cancelled.".into());
        }

        let first_deadline = Instant::now() + FIRST_PAGE_TIMEOUT;
        let first = ai_personas::pdf_preview::render_with_control(slice, 1, || {
            crate::desktop::renderers::plugins::is_active_plugin_cancelled()
                || Instant::now() >= first_deadline
        })
        .map_err(|err| err.to_string())?;

        if crate::desktop::renderers::plugins::is_active_plugin_cancelled() {
            return Err("PDF preview cancelled.".into());
        }

        let total_pages = first.page_count.max(1);
        let max_side = if total_pages == 1 {
            SINGLE_PAGE_MAX_SIDE
        } else {
            MULTI_PAGE_MAX_SIDE
        };

        let first_image = decode_pdf_png(&first.png, max_side, 1)?;
        let first_dims = (first.width.max(1), first.height.max(1));

        let source = prepare_pdf_source(input, bytes)?;
        let first_text = if crate::desktop::renderers::plugins::is_active_plugin_cancelled() {
            None
        } else {
            extract_page_text_from_path(
                &source.path,
                1,
                crate::desktop::renderers::plugins::is_active_plugin_cancelled,
                ON_DEMAND_TEXT_TIMEOUT,
            )
        };

        Ok(Box::new(PdfDocView::new(
            input.display_name.clone(),
            first_image,
            first_dims,
            first_text,
            total_pages,
            max_side,
            Some(source),
        )))
    }
}

fn read_pdf_bytes(input: &RenderInput) -> Result<Arc<[u8]>, String> {
    if let Some(buf) = &input.bytes {
        if (buf.len() as u64) > MAX_PDF_BYTES {
            return Err("PDF exceeds the 24 MiB preview limit.".into());
        }
        return Ok(Arc::clone(buf));
    }
    let (owned, truncated) = input.read_bytes_capped(MAX_PDF_BYTES)?;
    if truncated {
        return Err("PDF exceeds the 24 MiB preview limit.".into());
    }
    Ok(Arc::from(owned))
}

fn decode_pdf_png(
    png_bytes: &[u8],
    max_side: u32,
    page_num: u32,
) -> Result<Arc<egui::ColorImage>, String> {
    let mut reader =
        image::ImageReader::with_format(Cursor::new(png_bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PNG_DIM);
    limits.max_image_height = Some(MAX_PNG_DIM);
    limits.max_alloc = Some(MAX_PNG_ALLOC_BYTES);
    reader.limits(limits);

    let decoded = reader
        .decode()
        .map_err(|err| format!("Could not decode rendered PDF page {page_num}: {err}"))?;
    let resized = if decoded.width().max(decoded.height()) > max_side {
        decoded.resize(max_side, max_side, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    let rgba = resized.into_rgba8();
    Ok(Arc::new(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    )))
}

struct PdfSource {
    /// On-disk path (canonicalized source file if file-backed, or one-time staged temp file
    /// if memory-backed) passed directly to Poppler without re-reading or copying on page turns.
    path: PathBuf,
    /// Retained in-memory bytes used only as a fallback if the source path becomes unreadable.
    bytes: Arc<[u8]>,
    _staged_dir: Option<tempfile::TempDir>,
}

fn prepare_pdf_source(input: &RenderInput, bytes: Arc<[u8]>) -> Result<Arc<PdfSource>, String> {
    if let Some(path) = input.path.as_ref().filter(|p| p.is_file()) {
        let resolved = ai_personas::platform::canonicalize(path).unwrap_or_else(|_| path.clone());
        return Ok(Arc::new(PdfSource {
            path: resolved,
            bytes,
            _staged_dir: None,
        }));
    }
    let dir = tempfile::Builder::new()
        .prefix("personas-pdf-view-")
        .tempdir()
        .map_err(|e| format!("Could not create PDF staging directory: {e}"))?;
    let staged = dir.path().join("document.pdf");
    fs::write(&staged, bytes.as_ref())
        .map_err(|e| format!("Could not stage PDF bytes for page navigation: {e}"))?;
    Ok(Arc::new(PdfSource {
        path: staged,
        bytes,
        _staged_dir: Some(dir),
    }))
}

fn find_poppler_executable(name: &str) -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path).filter(|dir| dir.is_absolute()) {
            for candidate in ai_personas::platform::executable_candidates(&dir, name) {
                if ai_personas::platform::is_executable_file(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }
    Err(format!("Poppler utility `{name}` is unavailable on PATH."))
}

fn drain_capped(mut pipe: impl Read, max_bytes: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 4096];
    loop {
        let n = pipe.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if out.len() < max_bytes {
            let take = (max_bytes - out.len()).min(n);
            out.extend_from_slice(&buf[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    Ok((out, truncated))
}

#[cfg(target_os = "linux")]
const fn expected_audit_arch() -> Option<u32> {
    #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
    {
        Some(0xC000_003E)
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        Some(0xC000_00B7)
    }
    #[cfg(all(target_arch = "x86", target_endian = "little"))]
    {
        Some(0x4000_0003)
    }
    #[cfg(all(target_arch = "arm", target_endian = "little"))]
    {
        Some(0x4000_0028)
    }
    #[cfg(all(target_arch = "riscv64", target_endian = "little"))]
    {
        Some(0xC000_00F3)
    }
    #[cfg(all(target_arch = "powerpc64", target_endian = "little"))]
    {
        Some(0xC000_0015)
    }
    #[cfg(all(target_arch = "s390x", target_endian = "big"))]
    {
        Some(0x8000_0016)
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_endian = "little"),
        all(target_arch = "aarch64", target_endian = "little"),
        all(target_arch = "x86", target_endian = "little"),
        all(target_arch = "arm", target_endian = "little"),
        all(target_arch = "riscv64", target_endian = "little"),
        all(target_arch = "powerpc64", target_endian = "little"),
        all(target_arch = "s390x", target_endian = "big"),
    )))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
fn deny_network(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    const SECCOMP_DATA_NR_OFFSET: u32 = 0;
    const SECCOMP_DATA_ARCH_OFFSET: u32 = 4;
    let Some(expected_arch) = expected_audit_arch() else {
        return;
    };
    let ins = |code: u16, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let ld = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    let eq = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    let ret = (libc::BPF_RET | libc::BPF_K) as u16;
    let eperm = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    let filter = [
        ins(ld, 0, 0, SECCOMP_DATA_ARCH_OFFSET),
        ins(eq, 1, 0, expected_arch),
        ins(ret, 0, 0, eperm),
        ins(ld, 0, 0, SECCOMP_DATA_NR_OFFSET),
        ins(eq, 3, 0, libc::SYS_socket as u32),
        ins(eq, 2, 0, libc::SYS_socketpair as u32),
        ins(eq, 1, 0, libc::SYS_connect as u32),
        ins(eq, 0, 1, libc::SYS_sendto as u32),
        ins(ret, 0, 0, eperm),
        ins(ret, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    // SAFETY: only prctl and errno inspection run inside the forked child prior to exec.
    unsafe {
        command.pre_exec(move || {
            let program = libc::sock_fprog {
                len: filter.len() as u16,
                filter: filter.as_ptr().cast_mut(),
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &program,
                    0,
                    0,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn run_poppler_command(
    name: &str,
    args: &[&OsStr],
    cwd: &Path,
    max_stdout: usize,
    is_cancelled: &mut impl FnMut() -> bool,
    deadline: Instant,
) -> Result<(Vec<u8>, bool), String> {
    if is_cancelled() || Instant::now() >= deadline {
        return Err("PDF operation cancelled.".into());
    }
    let exe = find_poppler_executable(name)?;
    let mut command = Command::new(exe);
    command
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        ai_personas::platform::apply_clean_env(&mut command, cwd, true);
        command.env("LC_ALL", "C");
    }
    #[cfg(not(windows))]
    {
        command
            .env_clear()
            .env("LC_ALL", "C")
            .env("XDG_CACHE_HOME", cwd);
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
    }
    ai_personas::platform::configure_no_window(&mut command);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(target_os = "linux")]
    deny_network(&mut command);

    let mut child = command
        .spawn()
        .map_err(|e| format!("Could not start {name}: {e}"))?;
    let stdout = child.stdout.take().ok_or("Missing Poppler stdout pipe.")?;
    let stderr = child.stderr.take().ok_or("Missing Poppler stderr pipe.")?;
    std::thread::scope(|threads| {
        let out_handle = threads.spawn(move || drain_capped(stdout, max_stdout));
        let err_handle = threads.spawn(move || drain_capped(stderr, 16 * 1024));
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Ok(st),
                Ok(None) if !is_cancelled() && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                result => {
                    ai_personas::platform::kill_process_tree(&mut child);
                    let _ = child.wait();
                    break Err(result.err().map_or_else(
                        || "PDF operation cancelled.".to_owned(),
                        |e| format!("PDF subprocess error: {e}"),
                    ));
                }
            }
        }?;
        let (out_bytes, out_truncated) = out_handle
            .join()
            .map_err(|_| "Could not join Poppler stdout reader.".to_owned())?
            .map_err(|e| format!("Could not read {name} output: {e}"))?;
        let (err_bytes, _err_truncated) = err_handle
            .join()
            .map_err(|_| "Could not join Poppler stderr reader.".to_owned())?
            .map_err(|e| format!("Could not read {name} diagnostics: {e}"))?;
        if status.success() {
            return Ok((out_bytes, out_truncated));
        }
        let diag = String::from_utf8_lossy(&err_bytes);
        if diag.to_ascii_lowercase().contains("password") {
            return Err("The PDF is password locked.".into());
        }
        Err(format!("{name} failed to process PDF ({status})."))
    })
}

fn extract_page_text_from_path(
    pdf_path: &Path,
    page_num: u32,
    mut is_cancelled: impl FnMut() -> bool,
    timeout: Duration,
) -> Option<String> {
    if page_num == 0 || !pdf_path.is_file() || is_cancelled() {
        return None;
    }
    let page_str = page_num.to_string();
    let cwd = std::env::temp_dir();
    let args: [&OsStr; 9] = [
        OsStr::new("-f"),
        OsStr::new(&page_str),
        OsStr::new("-l"),
        OsStr::new(&page_str),
        OsStr::new("-enc"),
        OsStr::new("UTF-8"),
        OsStr::new("-nopgbrk"),
        pdf_path.as_os_str(),
        OsStr::new("-"),
    ];
    let (out, truncated) = run_poppler_command(
        "pdftotext",
        &args,
        &cwd,
        MAX_PAGE_TEXT_BYTES,
        &mut is_cancelled,
        Instant::now() + timeout,
    )
    .ok()?;
    let decoded = String::from_utf8_lossy(&out);
    let cleaned = decoded.trim_matches(|c: char| c == '\u{000c}' || c == '\r' || c == '\n');
    if cleaned.trim().is_empty() && !truncated {
        Some(String::new())
    } else if truncated {
        if cleaned.trim().is_empty() {
            Some("[Extracted page text truncated at 512 KiB limit.]".to_owned())
        } else {
            Some(format!(
                "{cleaned}\n\n[Extracted page text truncated at 512 KiB limit.]"
            ))
        }
    } else {
        Some(cleaned.to_owned())
    }
}

fn render_page_direct(
    pdf_path: &Path,
    page_num: u32,
    max_side: u32,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<CachedPage, String> {
    if !pdf_path.is_file() {
        return Err("PDF source file is not readable on disk.".into());
    }
    let stage = tempfile::Builder::new()
        .prefix("personas-pdf-page-")
        .tempdir()
        .map_err(|e| format!("Could not create PDF page output directory: {e}"))?;
    let page_str = page_num.to_string();
    let edge_str = max_side.clamp(256, MAX_PNG_DIM).to_string();
    let args: [&OsStr; 10] = [
        OsStr::new("-f"),
        OsStr::new(&page_str),
        OsStr::new("-l"),
        OsStr::new(&page_str),
        OsStr::new("-singlefile"),
        OsStr::new("-scale-to"),
        OsStr::new(&edge_str),
        OsStr::new("-png"),
        pdf_path.as_os_str(),
        OsStr::new("page"),
    ];
    let mut check_cancel = || cancel.load(Ordering::Acquire);
    run_poppler_command(
        "pdftoppm",
        &args,
        stage.path(),
        16 * 1024,
        &mut check_cancel,
        deadline,
    )?;
    if cancel.load(Ordering::Acquire) {
        return Err("PDF page rendering cancelled.".into());
    }
    let file = fs::File::open(stage.path().join("page.png"))
        .map_err(|e| format!("Could not read rendered PDF page {page_num}: {e}"))?;
    let output_bound = u64::from(MAX_PNG_DIM).pow(2) * 5 + 65536;
    if file
        .metadata()
        .map_err(|e| format!("Could not inspect rendered PDF page {page_num}: {e}"))?
        .len()
        > output_bound
    {
        return Err("Rendered PDF page exceeded output safety limit.".into());
    }
    let mut png = Vec::new();
    file.take(output_bound + 1)
        .read_to_end(&mut png)
        .map_err(|e| format!("Could not read rendered PNG for page {page_num}: {e}"))?;
    if png.len() < 24
        || (png.len() as u64) > output_bound
        || !png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
    {
        return Err("Poppler did not return a valid PNG page.".into());
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]).max(1);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]).max(1);
    let image = decode_pdf_png(&png, max_side, page_num)?;
    Ok(CachedPage {
        image,
        dims: (width, height),
    })
}

struct CachedPage {
    image: Arc<egui::ColorImage>,
    dims: (u32, u32),
}

struct PageLruCache {
    capacity: usize,
    entries: Vec<(usize, CachedPage)>,
}

impl PageLruCache {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            entries: Vec::with_capacity(cap),
        }
    }

    fn get(&mut self, page_idx: usize) -> Option<&CachedPage> {
        let pos = self.entries.iter().position(|(idx, _)| *idx == page_idx)?;
        if pos + 1 != self.entries.len() {
            let entry = self.entries.remove(pos);
            self.entries.push(entry);
        }
        self.entries.last().map(|(_, page)| page)
    }

    fn peek(&self, page_idx: usize) -> Option<&CachedPage> {
        self.entries
            .iter()
            .find(|(idx, _)| *idx == page_idx)
            .map(|(_, page)| page)
    }

    fn insert(&mut self, page_idx: usize, page: CachedPage) {
        if let Some(pos) = self.entries.iter().position(|(idx, _)| *idx == page_idx) {
            self.entries.remove(pos);
        } else if self.entries.len() >= self.capacity {
            self.entries.remove(0);
        }
        self.entries.push((page_idx, page));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageJobPriority {
    Demand,
    Prefetch,
}

struct PageLoadJob {
    page_idx: usize,
    request_id: u64,
    priority: PageJobPriority,
    cancel: Arc<AtomicBool>,
    ctx: egui::Context,
}

struct PageLoadResult {
    page_idx: usize,
    request_id: u64,
    priority: PageJobPriority,
    outcome: Result<CachedPage, String>,
    text: Option<String>,
}

struct PendingPageLoad {
    page_idx: usize,
    request_id: u64,
    priority: PageJobPriority,
    cancel: Arc<AtomicBool>,
}

fn render_page_from_source(
    source: &PdfSource,
    page_num: u32,
    max_side: u32,
    cancel: &AtomicBool,
) -> (Result<CachedPage, String>, Option<String>) {
    if cancel.load(Ordering::Acquire) {
        return (Err("PDF page rendering cancelled.".into()), None);
    }
    let deadline = Instant::now() + PAGE_RENDER_TIMEOUT;
    // Fast path: invoke `pdftoppm` directly against `&source.path` with zero disk re-read
    // or PDF byte copy; fall back to in-memory `Arc<[u8]>` bytes only if the file path moved.
    let page_res = match render_page_direct(&source.path, page_num, max_side, cancel, deadline) {
        Ok(page) => Ok(page),
        Err(direct_err) => {
            if cancel.load(Ordering::Acquire) {
                Err("PDF page rendering cancelled.".into())
            } else {
                ai_personas::pdf_preview::render_with_control(
                    source.bytes.as_ref(),
                    page_num,
                    || cancel.load(Ordering::Acquire) || Instant::now() >= deadline,
                )
                .map_err(|err| {
                    if err.to_string().is_empty() {
                        direct_err
                    } else {
                        err.to_string()
                    }
                })
                .and_then(|raster| {
                    if cancel.load(Ordering::Acquire) {
                        return Err("PDF page rendering cancelled.".into());
                    }
                    let image = decode_pdf_png(&raster.png, max_side, page_num)?;
                    Ok(CachedPage {
                        image,
                        dims: (raster.width.max(1), raster.height.max(1)),
                    })
                })
            }
        }
    };
    let text = if page_res.is_ok() && !cancel.load(Ordering::Acquire) {
        extract_page_text_from_path(
            &source.path,
            page_num,
            || cancel.load(Ordering::Acquire),
            PAGE_TEXT_TIMEOUT,
        )
    } else {
        None
    };
    (page_res, text)
}

fn pdf_page_worker_loop(
    source: Arc<PdfSource>,
    max_side: u32,
    job_rx: mpsc::Receiver<PageLoadJob>,
    result_tx: mpsc::Sender<PageLoadResult>,
) {
    while let Ok(mut job) = job_rx.recv() {
        // Coalesce superseded page requests already queued in the channel.
        while let Ok(newer) = job_rx.try_recv() {
            job = newer;
        }
        if job.cancel.load(Ordering::Acquire) {
            continue;
        }
        // Give low-priority speculative prefetch a brief cancel-checked yield so rapid
        // page stepping never spawns Poppler for skipped intermediate pages.
        if job.priority == PageJobPriority::Prefetch {
            let mut waited = Duration::ZERO;
            let mut preempted = false;
            while waited < PREFETCH_DEBOUNCE {
                if job.cancel.load(Ordering::Acquire) {
                    preempted = true;
                    break;
                }
                if let Ok(newer) = job_rx.try_recv() {
                    job = newer;
                    while let Ok(latest) = job_rx.try_recv() {
                        job = latest;
                    }
                    break;
                }
                let step = Duration::from_millis(15).min(PREFETCH_DEBOUNCE - waited);
                std::thread::sleep(step);
                waited += step;
            }
            if preempted || job.cancel.load(Ordering::Acquire) {
                continue;
            }
        }
        let page_num = (job.page_idx + 1) as u32;
        let (outcome, text) =
            render_page_from_source(&source, page_num, max_side, &job.cancel);
        if job.cancel.load(Ordering::Acquire) {
            continue;
        }
        let ctx = job.ctx;
        if result_tx
            .send(PageLoadResult {
                page_idx: job.page_idx,
                request_id: job.request_id,
                priority: job.priority,
                outcome,
                text,
            })
            .is_ok()
        {
            ctx.request_repaint();
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PdfZoomMode {
    #[default]
    FitPage,
    FitWidth,
    Manual,
}

struct PdfDocView {
    view_id: u64,
    tex_prefix: String,
    display_name: String,
    source: Option<Arc<PdfSource>>,
    max_side: u32,
    page_cache: PageLruCache,
    page_texts: HashMap<usize, String>,
    textures: HashMap<usize, egui::TextureHandle>,
    current_page: usize,
    total_pages: u32,
    default_dims: (u32, u32),
    last_tex_size: Vec2,
    worker_tx: Option<mpsc::Sender<PageLoadJob>>,
    result_rx: Option<mpsc::Receiver<PageLoadResult>>,
    pending: Option<PendingPageLoad>,
    failed_prefetch_page: Option<usize>,
    next_request_id: u64,
    page_error: Option<(usize, String)>,
    zoom_mode: PdfZoomMode,
    zoom: f32,
    pan: Vec2,
    snap_to_top: bool,
    orientation: Orientation,
    page_jump: String,
    prev_hud_rect: Option<Rect>,
    cached_zoom_pct: Option<u32>,
    cached_zoom_label: String,
}

impl Drop for PdfDocView {
    fn drop(&mut self) {
        self.cancel_pending_page();
        self.worker_tx = None;
    }
}

impl PdfDocView {
    fn new(
        display_name: String,
        first_image: Arc<egui::ColorImage>,
        first_dims: (u32, u32),
        first_text: Option<String>,
        total_pages: u32,
        max_side: u32,
        source: Option<Arc<PdfSource>>,
    ) -> Self {
        let view_id = NEXT_PDF_VIEW_ID.fetch_add(1, Ordering::Relaxed);
        let last_tex_size = Vec2::new(
            first_image.size[0].max(1) as f32,
            first_image.size[1].max(1) as f32,
        );
        let mut page_cache = PageLruCache::new(PAGE_CACHE_CAPACITY);
        page_cache.insert(
            0,
            CachedPage {
                image: first_image,
                dims: first_dims,
            },
        );
        let mut page_texts = HashMap::new();
        if let Some(text) = first_text {
            page_texts.insert(0, text);
        }
        Self {
            view_id,
            tex_prefix: format!("pdf-doc-{view_id}"),
            display_name,
            source,
            max_side,
            page_cache,
            page_texts,
            textures: HashMap::with_capacity(GPU_TEXTURE_WINDOW_RADIUS * 2 + 1),
            current_page: 0,
            total_pages: total_pages.max(1),
            default_dims: first_dims,
            last_tex_size,
            worker_tx: None,
            result_rx: None,
            pending: None,
            failed_prefetch_page: None,
            next_request_id: 1,
            page_error: None,
            zoom_mode: PdfZoomMode::FitPage,
            zoom: 1.0,
            pan: Vec2::ZERO,
            snap_to_top: false,
            orientation: Orientation::Original,
            page_jump: String::new(),
            prev_hud_rect: None,
            cached_zoom_pct: None,
            cached_zoom_label: String::new(),
        }
    }

    fn cache_page_text(&mut self, page_idx: usize, text: String) {
        if self.page_texts.len() >= PAGE_TEXT_CACHE_LIMIT
            && !self.page_texts.contains_key(&page_idx)
        {
            if let Some(&evict_key) = self
                .page_texts
                .keys()
                .max_by_key(|&&k| k.abs_diff(self.current_page))
            {
                self.page_texts.remove(&evict_key);
            }
        }
        self.page_texts.insert(page_idx, text);
    }

    fn evict_distant_textures(&mut self) {
        let active = self.current_page;
        self.textures
            .retain(|&idx, _| idx.abs_diff(active) <= GPU_TEXTURE_WINDOW_RADIUS);
    }

    fn cancel_pending_page(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.cancel.store(true, Ordering::Release);
        }
    }

    fn ensure_page_requested(
        &mut self,
        page_idx: usize,
        priority: PageJobPriority,
        ctx: &egui::Context,
    ) {
        if let Some(pending) = self.pending.as_mut() {
            if pending.page_idx == page_idx {
                if priority == PageJobPriority::Demand {
                    pending.priority = PageJobPriority::Demand;
                }
                return;
            }
        }
        self.cancel_pending_page();
        let Some(source) = self.source.as_ref().map(Arc::clone) else {
            if priority == PageJobPriority::Demand {
                self.page_error =
                    Some((page_idx, "PDF source is unavailable for this page.".into()));
            }
            return;
        };

        if self.worker_tx.is_none() {
            let (job_tx, job_rx) = mpsc::channel::<PageLoadJob>();
            let (result_tx, result_rx) = mpsc::channel::<PageLoadResult>();
            let max_side = self.max_side;
            let worker_source = Arc::clone(&source);
            match std::thread::Builder::new()
                .name("pdf-page-worker".into())
                .spawn(move || {
                    pdf_page_worker_loop(worker_source, max_side, job_rx, result_tx);
                }) {
                Ok(_) => {
                    self.worker_tx = Some(job_tx);
                    self.result_rx = Some(result_rx);
                }
                Err(err) => {
                    if priority == PageJobPriority::Demand {
                        self.page_error = Some((
                            page_idx,
                            format!("Could not start PDF page worker: {err}"),
                        ));
                    } else {
                        self.failed_prefetch_page = Some(page_idx);
                    }
                    return;
                }
            }
        }

        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let job = PageLoadJob {
            page_idx,
            request_id,
            priority,
            cancel: Arc::clone(&cancel),
            ctx: ctx.clone(),
        };
        if let Some(tx) = &self.worker_tx {
            if tx.send(job).is_ok() {
                self.pending = Some(PendingPageLoad {
                    page_idx,
                    request_id,
                    priority,
                    cancel,
                });
            } else {
                self.worker_tx = None;
                self.result_rx = None;
                if priority == PageJobPriority::Demand {
                    self.page_error = Some((
                        page_idx,
                        "PDF page renderer stopped unexpectedly.".into(),
                    ));
                }
            }
        }
    }

    fn poll_page_results(&mut self) {
        let mut disconnected = false;
        let mut completed: Vec<PageLoadResult> = Vec::new();
        if let Some(rx) = &self.result_rx {
            loop {
                match rx.try_recv() {
                    Ok(res) => completed.push(res),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for res in completed {
            let matches_pending = self
                .pending
                .as_ref()
                .is_some_and(|p| p.request_id == res.request_id);
            if matches_pending {
                self.pending = None;
                match res.outcome {
                    Ok(cached) => {
                        if res.page_idx == self.current_page {
                            self.default_dims = cached.dims;
                        }
                        self.page_cache.insert(res.page_idx, cached);
                        if let Some(text) = res.text {
                            self.cache_page_text(res.page_idx, text);
                        }
                        if self
                            .page_error
                            .as_ref()
                            .is_some_and(|(idx, _)| *idx == res.page_idx)
                        {
                            self.page_error = None;
                        }
                        if self.failed_prefetch_page == Some(res.page_idx) {
                            self.failed_prefetch_page = None;
                        }
                    }
                    Err(err) => {
                        if res.page_idx == self.current_page {
                            self.page_error = Some((res.page_idx, err));
                        } else if res.priority == PageJobPriority::Prefetch {
                            self.failed_prefetch_page = Some(res.page_idx);
                        }
                    }
                }
            }
        }
        if disconnected {
            self.worker_tx = None;
            self.result_rx = None;
            if let Some(pending) = self.pending.take() {
                if pending.page_idx == self.current_page {
                    self.page_error = Some((
                        pending.page_idx,
                        "PDF page renderer stopped unexpectedly.".into(),
                    ));
                }
            }
        }
    }

    fn reset_view(&mut self) {
        self.zoom_mode = PdfZoomMode::FitPage;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.snap_to_top = false;
    }

    fn set_page(&mut self, index: usize) {
        let total = self.total_pages.max(1) as usize;
        let clamped = index.min(total - 1);
        if clamped != self.current_page {
            self.current_page = clamped;
            self.pan.x = 0.0;
            if self.zoom_mode == PdfZoomMode::FitPage {
                self.pan.y = 0.0;
                self.snap_to_top = false;
            } else {
                self.snap_to_top = true;
            }
            // Drop distant GPU textures immediately on page turn (keep only active ± 1).
            self.evict_distant_textures();
            // Cancel any in-flight render for a superseded page, or promote an in-flight
            // speculative prefetch for the new active page into a demand load.
            if let Some(pending) = self.pending.as_mut() {
                if pending.page_idx == clamped {
                    pending.priority = PageJobPriority::Demand;
                } else {
                    self.cancel_pending_page();
                }
            }
            if self
                .failed_prefetch_page
                .is_some_and(|idx| idx != clamped + 1)
            {
                self.failed_prefetch_page = None;
            }
            if self
                .page_error
                .as_ref()
                .is_some_and(|(idx, _)| *idx != clamped)
            {
                self.page_error = None;
            }
        }
    }

    fn active_dims(&self) -> (u32, u32) {
        let (w, h) = self
            .page_cache
            .peek(self.current_page)
            .map(|p| p.dims)
            .unwrap_or(self.default_dims);
        match self.orientation {
            Orientation::Right | Orientation::Left => (h, w),
            Orientation::Original | Orientation::Half => (w, h),
        }
    }

    fn copy_summary(&self) -> String {
        let (w, h) = self.active_dims();
        let page_num = self.current_page + 1;
        if self.total_pages == 1 {
            format!("{} · PDF · 1 page · {w} × {h} px", self.display_name)
        } else {
            format!(
                "{} · PDF · page {page_num} of {} · {w} × {h} px",
                self.display_name, self.total_pages
            )
        }
    }

    fn copy_current_page_text(&mut self) -> String {
        if let Some(cached) = self.page_texts.get(&self.current_page) {
            return if cached.is_empty() {
                self.copy_summary()
            } else {
                cached.clone()
            };
        }
        if let Some(source) = self.source.as_ref().map(Arc::clone) {
            let page_num = (self.current_page + 1) as u32;
            if let Some(extracted) =
                extract_page_text_from_path(&source.path, page_num, || false, ON_DEMAND_TEXT_TIMEOUT)
            {
                self.cache_page_text(self.current_page, extracted.clone());
                if !extracted.is_empty() {
                    return extracted;
                }
            }
        }
        self.copy_summary()
    }
}

impl RenderedView for PdfDocView {
    fn renderer_id(&self) -> &str {
        "builtin.pdf"
    }

    fn label(&self) -> &str {
        "PDF Document"
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: false,
            copyable: true,
            zoomable: true,
            wrappable: false,
        }
    }

    fn has_own_hud(&self) -> bool {
        true
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::ResetZoom => {
                self.reset_view();
                self.orientation = Orientation::Original;
            }
            ViewCommand::Copy => {
                let text = self.copy_current_page_text();
                ctx.copy_text(text);
            }
            ViewCommand::Find(_) | ViewCommand::ToggleWrap => {}
        }
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let (w, h) = self.active_dims();
        let mut chips = Vec::with_capacity(3);
        chips.push(MetadataChip::tinted("PDF", theme::TEAL));
        if self.total_pages == 1 {
            chips.push(MetadataChip::plain("1 page"));
        } else {
            chips.push(MetadataChip::plain(format!("{} pages", self.total_pages)));
        }
        chips.push(MetadataChip::plain(format!("{w} × {h} px")));
        chips
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        self.poll_page_results();

        let page_count = self.total_pages.max(1) as usize;
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);
        let multi_page = page_count > 1;
        let popup_open = egui::Popup::is_any_open(ui.ctx());

        // Edge-to-edge viewport canvas allocation (0px top chrome).
        let (rect, mut response) = ui.allocate_exact_size(
            ui.available_size().max(egui::vec2(64.0_f32, 64.0_f32)),
            Sense::click_and_drag(),
        );

        let hud_visible = rect.width() >= 140.0_f32 && rect.height() >= 56.0_f32;
        let pad = (rect.width().min(rect.height()) * 0.035_f32).clamp(10.0_f32, 22.0_f32);
        let bottom_hud_pad = if hud_visible && rect.height() >= 160.0_f32 {
            38.0_f32
        } else {
            pad
        };
        let stage = Rect::from_min_max(
            egui::pos2(rect.left() + pad, rect.top() + pad),
            egui::pos2(
                (rect.right() - pad).max(rect.left() + pad + 1.0_f32),
                (rect.bottom() - bottom_hud_pad).max(rect.top() + pad + 1.0_f32),
            ),
        );
        let stage_center = stage.center();

        // Keyboard page navigation & view shortcuts (guarded against focused inputs / popups).
        let mut kb_zoom_in = false;
        let mut kb_zoom_out = false;
        let mut kb_fit = false;
        let mut kb_width = false;
        let mut kb_actual = false;
        let mut kb_rot_ccw = false;
        let mut kb_rot_cw = false;
        if !ui.ctx().wants_keyboard_input() && !popup_open {
            if multi_page {
                let (prev_key, next_key, home_key, end_key) = ui.input_mut(|i| {
                    let prev = i.consume_key(egui::Modifiers::NONE, egui::Key::PageUp)
                        || i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft);
                    let next = !prev
                        && (i.consume_key(egui::Modifiers::NONE, egui::Key::PageDown)
                            || i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight));
                    let home = !prev
                        && !next
                        && i.consume_key(egui::Modifiers::NONE, egui::Key::Home);
                    let end = !prev
                        && !next
                        && !home
                        && i.consume_key(egui::Modifiers::NONE, egui::Key::End);
                    (prev, next, home, end)
                });
                if prev_key && self.current_page > 0 {
                    self.set_page(self.current_page - 1);
                } else if next_key && self.current_page + 1 < page_count {
                    self.set_page(self.current_page + 1);
                } else if home_key {
                    self.set_page(0);
                } else if end_key {
                    self.set_page(page_count - 1);
                }
            }
            ui.input_mut(|i| {
                kb_zoom_in = i.consume_key(egui::Modifiers::NONE, egui::Key::Plus)
                    || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Plus)
                    || i.consume_key(egui::Modifiers::NONE, egui::Key::Equals)
                    || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Equals);
                kb_zoom_out = i.consume_key(egui::Modifiers::NONE, egui::Key::Minus)
                    || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Minus);
                kb_fit = i.consume_key(egui::Modifiers::NONE, egui::Key::Num0);
                kb_actual = i.consume_key(egui::Modifiers::NONE, egui::Key::Num1);
                kb_width = i.consume_key(egui::Modifiers::NONE, egui::Key::W);
                kb_rot_ccw = i.consume_key(egui::Modifiers::SHIFT, egui::Key::R);
                kb_rot_cw = !kb_rot_ccw && i.consume_key(egui::Modifiers::NONE, egui::Key::R);
            });
        }

        // Clamp active page, keep GPU sliding window strictly bounded (active ± 1),
        // and lazily upload or request the active page on demand.
        self.current_page = self.current_page.min(page_count - 1);
        let page_idx = self.current_page;
        self.evict_distant_textures();

        let active_tex = if let Some(cached) = self.page_cache.get(page_idx) {
            let image_arc = Arc::clone(&cached.image);
            let dims = cached.dims;
            self.default_dims = dims;
            if self.pending.as_ref().is_some_and(|pending| {
                pending.page_idx != page_idx
                    && !(pending.priority == PageJobPriority::Prefetch
                        && pending.page_idx == page_idx + 1)
            }) {
                self.cancel_pending_page();
            }
            if self
                .page_error
                .as_ref()
                .is_some_and(|(idx, _)| *idx == page_idx)
            {
                self.page_error = None;
            }
            let tex = self.textures.entry(page_idx).or_insert_with(|| {
                let name = format!("{}-p{}", self.tex_prefix, page_idx + 1);
                ui.ctx().load_texture(
                    name,
                    egui::ImageData::Color(image_arc),
                    page_view::SAMPLING,
                )
            });
            let size = tex.size_vec2();
            self.last_tex_size = size;
            let tex_out = (tex.id(), size);
            // Idle next-page speculative prefetch once current page is ready.
            let next_idx = page_idx + 1;
            if multi_page
                && next_idx < page_count
                && self.pending.is_none()
                && self.page_cache.peek(next_idx).is_none()
                && self.failed_prefetch_page != Some(next_idx)
            {
                self.ensure_page_requested(next_idx, PageJobPriority::Prefetch, ui.ctx());
            }
            Some(tex_out)
        } else {
            let has_error = self
                .page_error
                .as_ref()
                .is_some_and(|(idx, _)| *idx == page_idx);
            if !has_error {
                self.ensure_page_requested(page_idx, PageJobPriority::Demand, ui.ctx());
            }
            None
        };
        let tex_size = active_tex.map_or(self.last_tex_size, |(_, size)| size);

        let pre_oriented = self.orientation.size(tex_size);
        let pre_fit_page = (stage.width() / pre_oriented.x.max(1.0_f32))
            .min(stage.height() / pre_oriented.y.max(1.0_f32))
            .max(0.01_f32);
        let pre_fit_width = (stage.width() / pre_oriented.x.max(1.0_f32)).clamp(MIN_ZOOM, MAX_ZOOM);
        let pre_scale = match self.zoom_mode {
            PdfZoomMode::FitPage => pre_fit_page,
            PdfZoomMode::FitWidth => pre_fit_width,
            PdfZoomMode::Manual => self.zoom.clamp(MIN_ZOOM.min(pre_fit_page), MAX_ZOOM),
        };

        if kb_fit {
            self.reset_view();
        } else if kb_width {
            self.zoom_mode = PdfZoomMode::FitWidth;
            self.pan.x = 0.0;
            self.snap_to_top = true;
        } else if kb_actual {
            self.zoom_mode = PdfZoomMode::Manual;
            self.zoom = 1.0_f32;
            self.pan = Vec2::ZERO;
            self.snap_to_top = true;
        } else if kb_zoom_in {
            self.zoom_mode = PdfZoomMode::Manual;
            self.zoom = (pre_scale * 1.25_f32).clamp(MIN_ZOOM, MAX_ZOOM);
        } else if kb_zoom_out {
            self.zoom_mode = PdfZoomMode::Manual;
            self.zoom = (pre_scale / 1.25_f32).clamp(MIN_ZOOM, MAX_ZOOM);
        }
        if kb_rot_ccw {
            self.orientation = self.orientation.rotate_ccw();
            self.pan = Vec2::ZERO;
            self.snap_to_top = self.zoom_mode != PdfZoomMode::FitPage;
        } else if kb_rot_cw {
            self.orientation = self.orientation.rotate_cw();
            self.pan = Vec2::ZERO;
            self.snap_to_top = self.zoom_mode != PdfZoomMode::FitPage;
        }

        // Exclude floating HUD area from canvas drag, wheel, double-click, and grab cursor.
        let (pointer_pos, press_origin) =
            ui.input(|i| (i.pointer.hover_pos(), i.pointer.press_origin()));
        let interact_pos = response.interact_pointer_pos();
        let hud_contains = |pos: Pos2| self.prev_hud_rect.is_some_and(|r| r.contains(pos));
        let pointer_over_hud = popup_open || pointer_pos.is_some_and(hud_contains);
        let press_in_hud = popup_open
            || press_origin.is_some_and(hud_contains)
            || interact_pos.is_some_and(hud_contains);

        let oriented_size = self.orientation.size(tex_size);
        let fit_page_scale = (stage.width() / oriented_size.x.max(1.0_f32))
            .min(stage.height() / oriented_size.y.max(1.0_f32))
            .max(0.01_f32);
        let fit_width_scale =
            (stage.width() / oriented_size.x.max(1.0_f32)).clamp(MIN_ZOOM, MAX_ZOOM);
        let min_zoom = MIN_ZOOM.min(fit_page_scale);

        let mut scale = match self.zoom_mode {
            PdfZoomMode::FitPage => fit_page_scale,
            PdfZoomMode::FitWidth => fit_width_scale,
            PdfZoomMode::Manual => self.zoom.clamp(min_zoom, MAX_ZOOM),
        };

        let overflowing_now = oriented_size.x * scale > stage.width() + 2.0_f32
            || oriented_size.y * scale > stage.height() + 2.0_f32;
        if response.dragged() && !press_in_hud && overflowing_now {
            response = response.on_hover_cursor(CursorIcon::Grabbing);
        } else if response.hovered() && !pointer_over_hud && overflowing_now {
            response = response.on_hover_cursor(CursorIcon::Grab);
        }

        // Drag pan (excluded when drag started on HUD).
        if response.dragged() && !press_in_hud {
            self.pan += ui.input(|i| i.pointer.delta());
            self.snap_to_top = false;
        }

        // Pointer-anchored Ctrl+scroll / pinch zoom, plus natural scroll panning when zoomed in.
        if response.hovered() && !pointer_over_hud {
            let (zoom_delta, scroll_delta) =
                ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta));
            if (zoom_delta - 1.0_f32).abs() > 1e-4_f32 {
                let prev_scale = scale;
                let next_scale = (prev_scale * zoom_delta).clamp(min_zoom, MAX_ZOOM);
                if let Some(cursor) = response.hover_pos() {
                    let anchor = cursor - stage_center;
                    let ratio = next_scale / prev_scale.max(1e-4_f32);
                    self.pan = anchor * (1.0_f32 - ratio) + self.pan * ratio;
                }
                self.zoom_mode = PdfZoomMode::Manual;
                self.snap_to_top = false;
                scale = next_scale;
            } else if overflowing_now && scroll_delta.length_sq() > 0.01_f32 {
                self.pan += scroll_delta;
                self.snap_to_top = false;
            }
        }

        // Double-click toggles between Fit Page and Fit Width (or 150% when already near width).
        if response.double_clicked() && !press_in_hud && !pointer_over_hud {
            if self.zoom_mode == PdfZoomMode::FitPage {
                if fit_width_scale > fit_page_scale * 1.08_f32 {
                    self.zoom_mode = PdfZoomMode::FitWidth;
                    scale = fit_width_scale;
                    self.pan.x = 0.0;
                    self.snap_to_top = true;
                } else {
                    let prev_scale = scale;
                    let next_scale = (fit_page_scale * 1.6_f32).clamp(MIN_ZOOM, MAX_ZOOM);
                    if let Some(cursor) = response.interact_pointer_pos() {
                        let anchor = cursor - stage_center;
                        let ratio = next_scale / prev_scale.max(1e-4_f32);
                        self.pan = anchor * (1.0_f32 - ratio) + self.pan * ratio;
                    } else {
                        self.pan = Vec2::ZERO;
                    }
                    self.zoom_mode = PdfZoomMode::Manual;
                    self.snap_to_top = false;
                    scale = next_scale;
                }
            } else {
                self.reset_view();
                scale = fit_page_scale;
            }
        }

        // Clamp pan cleanly so the paper sheet can never drift off-screen.
        let img_w = oriented_size.x * scale;
        let img_h = oriented_size.y * scale;
        if self.zoom_mode == PdfZoomMode::FitPage {
            self.pan = Vec2::ZERO;
            self.snap_to_top = false;
        } else {
            let max_pan_x = ((img_w - rect.width()) * 0.5_f32 + pad).max(0.0_f32);
            self.pan.x = if img_w <= rect.width() - pad * 2.0_f32 {
                0.0_f32
            } else {
                self.pan.x.clamp(-max_pan_x, max_pan_x)
            };

            if img_h <= stage.height() {
                self.pan.y = 0.0_f32;
                self.snap_to_top = false;
            } else {
                let top_pan_y = rect.top() + pad + img_h * 0.5_f32 - stage_center.y;
                let bot_pan_y = rect.bottom() - bottom_hud_pad - img_h * 0.5_f32 - stage_center.y;
                if self.snap_to_top {
                    self.pan.y = top_pan_y;
                    self.snap_to_top = false;
                } else {
                    self.pan.y = self.pan.y.clamp(bot_pan_y, top_pan_y);
                }
            }
        }
        self.zoom = scale;

        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Image,
                true,
                format!("{}, page {} of {}", self.display_name, page_idx + 1, self.total_pages),
            )
        });

        // Paint studio desk surround, paper drop shadow, archival white page mat, and PDF page.
        let painter = ui.painter().with_clip_rect(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, p.plinth);

        let target = Rect::from_center_size(stage_center + self.pan, oriented_size * scale);
        let visible_target = target.intersect(rect);
        if visible_target.width() > 0.0_f32 && visible_target.height() > 0.0_f32 {
            // Layered paper elevation shadow
            if dark {
                painter.rect_filled(
                    target.translate(egui::vec2(0.0_f32, 4.0_f32)).expand(4.0_f32),
                    CornerRadius::same(2),
                    Color32::from_rgba_unmultiplied(0, 0, 0, 62),
                );
                painter.rect_filled(
                    target.translate(egui::vec2(0.0_f32, 2.0_f32)).expand(1.5_f32),
                    CornerRadius::same(1),
                    Color32::from_rgba_unmultiplied(0, 0, 0, 88),
                );
            } else {
                painter.rect_filled(
                    target.translate(egui::vec2(0.0_f32, 3.0_f32)).expand(3.5_f32),
                    CornerRadius::same(2),
                    Color32::from_rgba_unmultiplied(40, 36, 28, 24),
                );
                painter.rect_filled(
                    target.translate(egui::vec2(0.0_f32, 1.5_f32)).expand(1.0_f32),
                    CornerRadius::same(1),
                    Color32::from_rgba_unmultiplied(40, 36, 28, 42),
                );
            }

            // Crisp paper backing behind the page texture
            painter.rect_filled(visible_target, CornerRadius::ZERO, Color32::WHITE);
        }

        if let Some((tex_id, _)) = active_tex {
            self.orientation.paint(&painter, tex_id, target);
        } else if visible_target.width() >= 48.0_f32 && visible_target.height() >= 32.0_f32 {
            let current_error = self
                .page_error
                .as_ref()
                .filter(|(idx, _)| *idx == page_idx)
                .map(|(_, msg)| msg.clone());
            let mut retry_page = false;
            if let Some(err_msg) = current_error {
                let top_pad = ((visible_target.height() - 64.0_f32) * 0.5_f32).max(8.0_f32);
                ui.scope_builder(
                    UiBuilder::new()
                        .id_salt(("pdf-page-error", self.view_id))
                        .max_rect(visible_target)
                        .layout(egui::Layout::top_down(egui::Align::Center)),
                    |ui| {
                        ui.set_clip_rect(visible_target.intersect(ui.clip_rect()));
                        ui.add_space(top_pad);
                        egui::Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(250, 247, 242, 242))
                            .stroke(Stroke::new(
                                0.75_f32,
                                Color32::from_rgba_unmultiplied(186, 178, 166, 200),
                            ))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(egui::Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.set_max_width(
                                    (visible_target.width() - 32.0_f32).clamp(120.0_f32, 320.0_f32),
                                );
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        design::semibold(
                                            format!("Could not render page {}", page_idx + 1),
                                            theme::SMALL_TEXT,
                                        )
                                        .color(Color32::from_rgb(56, 54, 50)),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(err_msg)
                                                .size(11.0_f32)
                                                .color(Color32::from_rgb(104, 100, 94)),
                                        )
                                        .wrap(),
                                    );
                                    ui.add_space(4.0_f32);
                                    if ui
                                        .add(
                                            egui::Button::new(design::medium(
                                                "Retry",
                                                theme::SMALL_TEXT,
                                            ))
                                            .small(),
                                        )
                                        .clicked()
                                    {
                                        retry_page = true;
                                    }
                                });
                            });
                    },
                );
            } else {
                let top_pad = ((visible_target.height() - 28.0_f32) * 0.5_f32).max(4.0_f32);
                ui.scope_builder(
                    UiBuilder::new()
                        .id_salt(("pdf-page-loading", self.view_id))
                        .max_rect(visible_target)
                        .layout(egui::Layout::top_down(egui::Align::Center)),
                    |ui| {
                        ui.set_clip_rect(visible_target.intersect(ui.clip_rect()));
                        ui.add_space(top_pad);
                        egui::Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(248, 246, 242, 236))
                            .stroke(Stroke::new(
                                0.75_f32,
                                Color32::from_rgba_unmultiplied(178, 174, 166, 185),
                            ))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(egui::Margin::symmetric(10, 5))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    design::inline_calm_spinner(
                                        ui,
                                        13.0_f32,
                                        Color32::from_rgb(92, 95, 90),
                                    );
                                    ui.label(
                                        design::medium(
                                            format!("Page {}…", page_idx + 1),
                                            theme::SMALL_TEXT,
                                        )
                                        .color(Color32::from_rgb(76, 78, 72)),
                                    );
                                });
                            });
                    },
                );
            }
            if retry_page {
                self.page_error = None;
                self.ensure_page_requested(page_idx, PageJobPriority::Demand, ui.ctx());
                ui.ctx().request_repaint();
            }
        }

        let paper_border = if dark {
            Color32::from_rgba_unmultiplied(245, 242, 236, 46)
        } else {
            Color32::from_rgba_unmultiplied(112, 108, 100, 118)
        };
        painter.rect_stroke(
            target,
            CornerRadius::ZERO,
            Stroke::new(0.85_f32, paper_border),
            StrokeKind::Outside,
        );

        // Floating translucent glass HUD capsule anchored at bottom-center.
        // Page controls (`‹ 1 / N ›`) are hidden for single-page documents.
        let zoom_pct = (scale * 100.0_f32).round().max(1.0_f32) as u32;
        if self.cached_zoom_pct != Some(zoom_pct) {
            self.cached_zoom_pct = Some(zoom_pct);
            self.cached_zoom_label = format!("{zoom_pct}%");
        }

        if hud_visible {
            let inset = 10.0_f32;
            let capsule_h = 26.0_f32;
            let show_zoom = !multi_page || rect.width() >= 210.0_f32;
            let show_extended = if multi_page {
                rect.width() >= 360.0_f32
            } else {
                rect.width() >= 250.0_f32
            };
            let est_w = (if multi_page { 120.0_f32 } else { 0.0_f32 })
                + (if show_zoom { 108.0_f32 } else { 0.0_f32 })
                + (if show_extended { 138.0_f32 } else { 0.0_f32 })
                + (if show_extended && self.orientation.degrees() != 0 {
                    34.0_f32
                } else {
                    0.0_f32
                });

            let safe = super::shell::hud_safe_zones(ui.ctx());
            let right_reserve = if safe.bottom_right_width > 0.0_f32 {
                safe.bottom_right_width + 8.0_f32
            } else {
                0.0_f32
            };
            let max_avail_w = (rect.width() - inset * 2.0_f32).max(80.0_f32);
            let prev_w = self.prev_hud_rect.map(|r| r.width());
            let desired_w = prev_w.unwrap_or(est_w).min(max_avail_w);
            let right_limit = (rect.right() - inset - right_reserve)
                .max(rect.left() + inset + 40.0_f32);
            let fits_same_row = rect.left() + inset + desired_w <= right_limit + 1.0_f32;

            let (hud_left, hud_bottom, hud_right) = if fits_same_row {
                let ideal_left = rect.center().x - desired_w * 0.5_f32;
                let left = if ideal_left + desired_w <= right_limit {
                    ideal_left.max(rect.left() + inset)
                } else {
                    (right_limit - desired_w).max(rect.left() + inset)
                };
                (
                    left,
                    rect.bottom() - inset,
                    right_limit.max(left + 40.0_f32),
                )
            } else {
                let lifted_bottom = if safe.bottom_right_height > 0.0_f32 {
                    rect.bottom() - inset - safe.bottom_right_height - 6.0_f32
                } else {
                    rect.bottom() - inset
                };
                let left = (rect.center().x - desired_w * 0.5_f32).max(rect.left() + inset);
                (
                    left,
                    lifted_bottom.max(rect.top() + inset + capsule_h),
                    (rect.right() - inset).max(left + 40.0_f32),
                )
            };
            let hud_max = Rect::from_min_max(
                egui::pos2(hud_left, hud_bottom - capsule_h),
                egui::pos2(hud_right, hud_bottom),
            );

            let (hud_bg, hud_border, hud_text, hud_muted, hud_accent, hud_active_bg, hud_hover_bg) =
                if dark {
                    (
                        Color32::from_rgba_unmultiplied(22, 24, 28, 224),
                        Color32::from_rgba_unmultiplied(92, 96, 106, 180),
                        Color32::from_rgb(238, 236, 230),
                        Color32::from_rgb(164, 166, 172),
                        p.accent,
                        Color32::from_rgba_unmultiplied(
                            p.accent.r(),
                            p.accent.g(),
                            p.accent.b(),
                            36,
                        ),
                        Color32::from_rgba_unmultiplied(255, 252, 246, 24),
                    )
                } else {
                    (
                        Color32::from_rgba_unmultiplied(250, 248, 242, 236),
                        Color32::from_rgba_unmultiplied(166, 162, 152, 195),
                        Color32::from_rgb(34, 35, 32),
                        Color32::from_rgb(96, 97, 90),
                        p.accent,
                        Color32::from_rgba_unmultiplied(
                            p.accent.r(),
                            p.accent.g(),
                            p.accent.b(),
                            28,
                        ),
                        Color32::from_rgba_unmultiplied(34, 32, 28, 18),
                    )
                };

            let mut hud_changed = false;
            let mut next_page_req: Option<usize> = None;

            let hud_resp = ui.scope_builder(
                UiBuilder::new()
                    .id_salt(("pdf-doc-hud", self.view_id))
                    .max_rect(hud_max)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    ui.set_clip_rect(rect.intersect(ui.clip_rect()));
                    {
                        let w = &mut ui.visuals_mut().widgets;
                        w.hovered.weak_bg_fill = hud_hover_bg;
                        w.hovered.bg_fill = hud_hover_bg;
                        w.hovered.bg_stroke = Stroke::NONE;
                        w.active.weak_bg_fill = hud_active_bg;
                        w.active.bg_fill = hud_active_bg;
                        w.active.bg_stroke = Stroke::NONE;
                    }
                    egui::Frame::new()
                        .fill(hud_bg)
                        .stroke(Stroke::new(1.0_f32, hud_border))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.set_height(20.0_f32);
                            ui.spacing_mut().item_spacing = egui::vec2(2.0_f32, 0.0_f32);
                            ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 1.0_f32);
                            ui.spacing_mut().interact_size = egui::vec2(18.0_f32, 20.0_f32);

                            // Compact `‹ 1 / N ›` page controls (hidden for single-page PDFs)
                            if multi_page {
                                let can_prev = self.current_page > 0;
                                let can_next = self.current_page + 1 < page_count;
                                let prev_col = if can_prev {
                                    hud_text
                                } else {
                                    hud_muted.gamma_multiply(0.68_f32)
                                };
                                if glass_hud_btn_sized(
                                    ui,
                                    "‹",
                                    14.0_f32,
                                    prev_col,
                                    can_prev,
                                    false,
                                    hud_active_bg,
                                    false,
                                )
                                .on_hover_text("Previous page (← / PageUp)")
                                .clicked()
                                {
                                    next_page_req = Some(self.current_page.saturating_sub(1));
                                    hud_changed = true;
                                }

                                let cur_display = self.current_page + 1;
                                let counter_label = format!("{cur_display} / {page_count} ▾");
                                let counter_tip =
                                    format!("Page {cur_display} of {page_count} — click to jump");
                                let choose = glass_hud_btn(
                                    ui,
                                    &counter_label,
                                    hud_text,
                                    false,
                                    hud_active_bg,
                                    true,
                                )
                                .on_hover_text(counter_tip);
                                if choose.clicked() {
                                    self.page_jump.clear();
                                }

                                let popup_w = 184.0_f32
                                    .min((ui.ctx().content_rect().width() - 24.0_f32).max(120.0_f32));
                                egui::Popup::from_toggle_button_response(&choose)
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                    .width(popup_w)
                                    .show(|ui| {
                                        ui.vertical(|ui| {
                                            let heading = ui.label(
                                                design::semibold("Go to page", theme::SMALL_TEXT)
                                                    .color(p.text),
                                            );
                                            let range_note = format!("Pages 1–{page_count}");
                                            ui.label(
                                                RichText::new(range_note)
                                                    .monospace()
                                                    .size(11.5_f32)
                                                    .color(p.muted),
                                            );
                                            let entry = ui
                                                .add(
                                                    egui::TextEdit::singleline(&mut self.page_jump)
                                                        .hint_text(format!("1–{page_count}"))
                                                        .char_limit(12)
                                                        .desired_width(ui.available_width()),
                                                )
                                                .labelled_by(heading.id);
                                            if choose.clicked() {
                                                entry.request_focus();
                                            }
                                            if ui.input_mut(|i| {
                                                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                                            }) {
                                                ui.close();
                                                return;
                                            }
                                            let parsed = self
                                                .page_jump
                                                .trim()
                                                .parse::<usize>()
                                                .ok()
                                                .filter(|n| (1..=page_count).contains(n));
                                            let enter = entry.lost_focus()
                                                && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                            ui.horizontal_wrapped(|ui| {
                                                if ui
                                                    .add_enabled(
                                                        parsed.is_some(),
                                                        egui::Button::new(design::semibold(
                                                            "Open",
                                                            theme::SMALL_TEXT,
                                                        ))
                                                        .small(),
                                                    )
                                                    .clicked()
                                                    || enter
                                                {
                                                    if let Some(target_one_based) = parsed {
                                                        next_page_req = Some(target_one_based - 1);
                                                        hud_changed = true;
                                                        self.page_jump.clear();
                                                        ui.close();
                                                    } else {
                                                        entry.request_focus();
                                                    }
                                                }
                                                if ui
                                                    .add_enabled(
                                                        can_prev,
                                                        egui::Button::new(design::medium(
                                                            "First",
                                                            theme::SMALL_TEXT,
                                                        ))
                                                        .small(),
                                                    )
                                                    .on_hover_text("First page (Home)")
                                                    .clicked()
                                                {
                                                    next_page_req = Some(0);
                                                    hud_changed = true;
                                                    self.page_jump.clear();
                                                    ui.close();
                                                }
                                                if ui
                                                    .add_enabled(
                                                        can_next,
                                                        egui::Button::new(design::medium(
                                                            "Last",
                                                            theme::SMALL_TEXT,
                                                        ))
                                                        .small(),
                                                    )
                                                    .on_hover_text("Last page (End)")
                                                    .clicked()
                                                {
                                                    next_page_req = Some(page_count - 1);
                                                    hud_changed = true;
                                                    self.page_jump.clear();
                                                    ui.close();
                                                }
                                            });
                                        });
                                    });

                                let next_col = if can_next {
                                    hud_text
                                } else {
                                    hud_muted.gamma_multiply(0.68_f32)
                                };
                                if glass_hud_btn_sized(
                                    ui,
                                    "›",
                                    14.0_f32,
                                    next_col,
                                    can_next,
                                    false,
                                    hud_active_bg,
                                    false,
                                )
                                .on_hover_text("Next page (→ / PageDown)")
                                .clicked()
                                {
                                    next_page_req = Some((self.current_page + 1).min(page_count - 1));
                                    hud_changed = true;
                                }
                            }

                            // Zoom controls (`− | 100% | +`)
                            if show_zoom {
                                if multi_page {
                                    glass_hud_divider(ui, hud_border);
                                }
                                if glass_hud_btn(ui, "−", hud_text, false, hud_active_bg, true)
                                    .on_hover_text("Zoom out (-)")
                                    .clicked()
                                {
                                    self.zoom_mode = PdfZoomMode::Manual;
                                    self.zoom = (scale / 1.25_f32).clamp(min_zoom, MAX_ZOOM);
                                    hud_changed = true;
                                }
                                let is_fit_page = self.zoom_mode == PdfZoomMode::FitPage;
                                let zoom_tip = if is_fit_page {
                                    "Fit page active — click for Fit width (W)"
                                } else {
                                    "Click to fit entire page inside viewport (0)"
                                };
                                if glass_hud_btn(
                                    ui,
                                    self.cached_zoom_label.as_str(),
                                    if self.zoom_mode == PdfZoomMode::Manual {
                                        hud_accent
                                    } else {
                                        hud_text
                                    },
                                    false,
                                    hud_active_bg,
                                    true,
                                )
                                .on_hover_text(zoom_tip)
                                .clicked()
                                {
                                    if is_fit_page {
                                        self.zoom_mode = PdfZoomMode::FitWidth;
                                        self.pan.x = 0.0;
                                        self.snap_to_top = true;
                                    } else {
                                        self.reset_view();
                                    }
                                    hud_changed = true;
                                }
                                if glass_hud_btn(ui, "+", hud_text, false, hud_active_bg, true)
                                    .on_hover_text("Zoom in (+)")
                                    .clicked()
                                {
                                    self.zoom_mode = PdfZoomMode::Manual;
                                    self.zoom = (scale * 1.25_f32).clamp(min_zoom, MAX_ZOOM);
                                    hud_changed = true;
                                }
                            }

                            // Extended Fit / Width & Rotation controls
                            if show_extended {
                                glass_hud_divider(ui, hud_border);
                                let is_fit_page = self.zoom_mode == PdfZoomMode::FitPage;
                                if glass_hud_btn(
                                    ui,
                                    "Fit",
                                    if is_fit_page { hud_accent } else { hud_muted },
                                    is_fit_page,
                                    hud_active_bg,
                                    false,
                                )
                                .on_hover_text("Fit entire page inside viewport (0)")
                                .clicked()
                                {
                                    self.reset_view();
                                    hud_changed = true;
                                }
                                let is_fit_width = self.zoom_mode == PdfZoomMode::FitWidth;
                                if glass_hud_btn(
                                    ui,
                                    "Width",
                                    if is_fit_width { hud_accent } else { hud_muted },
                                    is_fit_width,
                                    hud_active_bg,
                                    false,
                                )
                                .on_hover_text(if is_fit_width {
                                    "Fit width active — click to fit full page (0)"
                                } else {
                                    "Fit page width for reading (W)"
                                })
                                .clicked()
                                {
                                    if is_fit_width {
                                        self.reset_view();
                                    } else {
                                        self.zoom_mode = PdfZoomMode::FitWidth;
                                        self.pan.x = 0.0;
                                        self.snap_to_top = true;
                                    }
                                    hud_changed = true;
                                }

                                glass_hud_divider(ui, hud_border);
                                if glass_hud_btn(ui, "⟲", hud_text, false, hud_active_bg, false)
                                    .on_hover_text("Rotate 90° counter-clockwise (Shift+R)")
                                    .clicked()
                                {
                                    self.orientation = self.orientation.rotate_ccw();
                                    self.pan = Vec2::ZERO;
                                    self.snap_to_top = self.zoom_mode != PdfZoomMode::FitPage;
                                    hud_changed = true;
                                }
                                if glass_hud_btn(ui, "⟳", hud_text, false, hud_active_bg, false)
                                    .on_hover_text("Rotate 90° clockwise (R)")
                                    .clicked()
                                {
                                    self.orientation = self.orientation.rotate_cw();
                                    self.pan = Vec2::ZERO;
                                    self.snap_to_top = self.zoom_mode != PdfZoomMode::FitPage;
                                    hud_changed = true;
                                }
                                if self.orientation.degrees() != 0 {
                                    let deg_lbl = match self.orientation.degrees() {
                                        90 => "90°",
                                        180 => "180°",
                                        270 => "270°",
                                        _ => "0°",
                                    };
                                    if glass_hud_btn(
                                        ui,
                                        deg_lbl,
                                        hud_accent,
                                        true,
                                        hud_active_bg,
                                        true,
                                    )
                                    .on_hover_text("Reset rotation to 0°")
                                    .clicked()
                                    {
                                        self.orientation = Orientation::Original;
                                        self.pan = Vec2::ZERO;
                                        self.snap_to_top = self.zoom_mode != PdfZoomMode::FitPage;
                                        hud_changed = true;
                                    }
                                }
                            }
                        })
                        .response
                        .rect
                },
            );

            if let Some(target_idx) = next_page_req {
                self.set_page(target_idx);
                if self.page_cache.peek(self.current_page).is_none()
                    && !self
                        .page_error
                        .as_ref()
                        .is_some_and(|(idx, _)| *idx == self.current_page)
                {
                    self.ensure_page_requested(
                        self.current_page,
                        PageJobPriority::Demand,
                        ui.ctx(),
                    );
                }
            }
            let actual_rect = hud_resp.inner;
            let width_shifted = prev_w.is_none_or(|w| (w - actual_rect.width()).abs() > 0.5_f32);
            self.prev_hud_rect = Some(actual_rect);
            if hud_changed || width_shifted {
                ui.ctx().request_repaint();
            }
        } else {
            self.prev_hud_rect = None;
        }
    }
}

