//! Single-source-of-truth file format probing engine across the desktop app.
//!
//! Combines magic-byte inspection, ZIP container classification (OOXML, ODF,
//! 3MF, EPUB, WHL, JAR) without mutating file seek offsets, BOM-aware content
//! sniffing, exact filename matching, comprehensive persona extension mapping,
//! declared MIME fallback, and encoding / line-ending detection.

use eframe::egui::Color32;
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

const SNIFF_HEAD_BYTES: usize = 8192;
const TEXT_SNIFF_BYTES: usize = 4096;

// Harmonious Persona Studio discipline hues (designed to pair with Palette::ink_on).
const COLOR_CODE: Color32 = Color32::from_rgb(78, 138, 214);
const COLOR_DATA: Color32 = Color32::from_rgb(172, 150, 221);
const COLOR_DOCS: Color32 = Color32::from_rgb(103, 198, 185);
const COLOR_CAD: Color32 = Color32::from_rgb(120, 191, 153);
const COLOR_EDA: Color32 = Color32::from_rgb(238, 178, 88);
const COLOR_CAM: Color32 = Color32::from_rgb(82, 206, 152);
const COLOR_DIAGRAMS: Color32 = Color32::from_rgb(126, 178, 224);
const COLOR_MEDIA: Color32 = Color32::from_rgb(219, 134, 158);
const COLOR_ARCHIVES: Color32 = Color32::from_rgb(230, 180, 96);
const COLOR_DATABASES: Color32 = Color32::from_rgb(146, 132, 214);
const COLOR_NOTEBOOKS: Color32 = Color32::from_rgb(235, 148, 88);
const COLOR_DIFFS: Color32 = Color32::from_rgb(138, 196, 128);
const COLOR_LOGS: Color32 = Color32::from_rgb(186, 166, 134);
const COLOR_BINARY: Color32 = Color32::from_rgb(160, 166, 172);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeConfidence {
    MagicBytes,
    ContainerInspect,
    ContentSniff,
    ExactFilename,
    Extension,
    DeclaredMime,
    TextFallback,
    BinaryFallback,
}

impl ProbeConfidence {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::MagicBytes => "magic",
            Self::ContainerInspect => "container",
            Self::ContentSniff => "sniff",
            Self::ExactFilename => "name",
            Self::Extension => "ext",
            Self::DeclaredMime => "mime",
            Self::TextFallback => "text",
            Self::BinaryFallback => "binary",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::MagicBytes => "Identified from file header magic bytes",
            Self::ContainerInspect => "Identified by inspecting archive container members",
            Self::ContentSniff => "Identified by inspecting leading text structure",
            Self::ExactFilename => "Identified from exact filename convention",
            Self::Extension => "Identified from file extension",
            Self::DeclaredMime => "Identified from declared media type",
            Self::TextFallback => "Unclassified text file",
            Self::BinaryFallback => "Unclassified binary file",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatPresentation {
    pub tag: &'static str,
    pub discipline: &'static str,
    pub display_name: &'static str,
    pub color: Color32,
}

#[derive(Clone, Debug)]
pub struct FileProbe {
    pub filename: String,
    pub ext: String,
    pub compound_ext: String,
    pub declared_mime: String,
    pub format_id: String,
    pub confidence: ProbeConfidence,
    pub encoding: &'static str,
    pub line_ending: &'static str,
    pub is_text: bool,
    pub is_animated: bool,
    pub size: u64,
    pub presentation: FormatPresentation,
}

/// Zero-I/O format presentation lookup from filename/path and optional MIME type.
pub fn probe_path(path: &str, media: Option<&str>) -> FormatPresentation {
    let base = basename(path);
    let (ext, compound_ext) = extract_extensions(base);

    if let Some((_fmt, pres)) = match_exact_filename(base) {
        return pres;
    }
    if !compound_ext.is_empty() {
        if let Some(pres) = presentation_for_compound_ext(&compound_ext) {
            return pres;
        }
    }
    if !ext.is_empty() {
        if let Some((fmt, custom_pres)) = match_extension(&ext) {
            return custom_pres.unwrap_or_else(|| presentation_for_format(fmt));
        }
    }
    if let Some(mime) = media {
        if let Some(fmt) = format_from_mime(mime) {
            return presentation_for_format(fmt);
        }
    }
    FormatPresentation {
        tag: "FILE",
        discipline: "Binary",
        display_name: "File",
        color: COLOR_BINARY,
    }
}

/// Zero-I/O stat probe producing a full `FileProbe` from display name, byte size, and declared MIME.
pub fn probe_stat(display_name: &str, size: u64, declared_mime: Option<&str>) -> FileProbe {
    probe_with_head(display_name, &[], size, declared_mime, None)
}

/// Probe an in-memory byte slice (or leading head bytes) alongside its display name and MIME.
pub fn probe_bytes(display_name: &str, bytes: &[u8], declared_mime: Option<&str>) -> FileProbe {
    let zip_sub = if is_zip_magic(bytes) {
        inspect_zip_container(Cursor::new(bytes))
    } else {
        None
    };
    probe_with_head(
        display_name,
        bytes,
        bytes.len() as u64,
        declared_mime,
        zip_sub,
    )
}

/// Probe an on-disk path (reads at most 8 KiB plus ZIP central directory if PK-magic).
pub fn probe_file(
    path: &Path,
    display_name: &str,
    declared_mime: Option<&str>,
) -> std::io::Result<FileProbe> {
    let mut file = File::open(path)?;
    probe_handle(&mut file, display_name, declared_mime)
}

/// Probe an already-open `File` handle without mutating its seek offset.
pub fn probe_handle(
    file: &mut File,
    display_name: &str,
    declared_mime: Option<&str>,
) -> std::io::Result<FileProbe> {
    let saved_pos = file.stream_position()?;
    let size = file.metadata()?.len();

    let result = (|| -> std::io::Result<FileProbe> {
        file.seek(SeekFrom::Start(0))?;
        let mut head = [0u8; SNIFF_HEAD_BYTES];
        let mut read_total = 0usize;
        while read_total < head.len() {
            match file.read(&mut head[read_total..]) {
                Ok(0) => break,
                Ok(n) => read_total += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        let slice = &head[..read_total];
        let zip_sub = if is_zip_magic(slice) {
            let _ = file.seek(SeekFrom::Start(0));
            inspect_zip_container(&mut *file)
        } else {
            None
        };
        Ok(probe_with_head(
            display_name,
            slice,
            size,
            declared_mime,
            zip_sub,
        ))
    })();

    let restore = file.seek(SeekFrom::Start(saved_pos));
    match (result, restore) {
        (Ok(probe), Ok(_)) => Ok(probe),
        (Err(e), _) => Err(e),
        (Ok(_), Err(e)) => Err(e),
    }
}

/// Returns true for inner-layer numbered Gerber extensions (`g1`, `g2`, `gp1`, `gl2`, …).
pub fn is_numbered_gerber_ext(ext: &str) -> bool {
    let rest = ext
        .strip_prefix("gp")
        .or_else(|| ext.strip_prefix("gl"))
        .or_else(|| ext.strip_prefix('g'));
    rest.is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Detect animated WebP (`RIFF....WEBPVP8X` with animation flag `0x02`) or
/// multi-frame APNG (`acTL` chunk before `IDAT` with `num_frames > 1`) from
/// the leading sniff bytes without full decoding.
fn detect_animated_raster(bytes: &[u8]) -> bool {
    if bytes.len() >= 21
        && bytes.starts_with(b"RIFF")
        && &bytes[8..12] == b"WEBP"
        && &bytes[12..16] == b"VP8X"
    {
        let chunk_size = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        return chunk_size >= 10 && (bytes[20] & 0x02) != 0;
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let mut pos = 8usize;
        while pos + 12 <= bytes.len() {
            let len =
                u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                    as usize;
            let chunk_type = &bytes[pos + 4..pos + 8];
            if chunk_type == b"acTL" {
                if len >= 8 {
                    let num_frames = u32::from_be_bytes([
                        bytes[pos + 8],
                        bytes[pos + 9],
                        bytes[pos + 10],
                        bytes[pos + 11],
                    ]);
                    return num_frames > 1;
                }
                return false;
            }
            if chunk_type == b"IDAT" || chunk_type == b"IEND" {
                return false;
            }
            let Some(next) = pos.checked_add(12).and_then(|n| n.checked_add(len)) else {
                return false;
            };
            pos = next;
        }
    }
    false
}

fn probe_with_head(
    display_name: &str,
    head: &[u8],
    size: u64,
    declared_mime: Option<&str>,
    zip_container: Option<&'static str>,
) -> FileProbe {
    let base = basename(display_name);
    let (ext, compound_ext) = extract_extensions(base);
    let mime_str = declared_mime.unwrap_or("").trim();

    let (mut encoding, mut is_text, decoded_sample) = if head.is_empty() {
        let likely_binary = is_known_binary_ext(&ext);
        if likely_binary {
            ("Binary", false, String::new())
        } else {
            ("UTF-8", true, String::new())
        }
    } else {
        decode_sniff_sample(head)
    };
    let mut line_ending = if is_text {
        detect_line_ending(&decoded_sample)
    } else {
        "—"
    };

    let exact_match = match_exact_filename(base);
    let ext_match = if !ext.is_empty() {
        match_extension(&ext)
    } else {
        None
    };

    let mut chosen: Option<(&'static str, ProbeConfidence, Option<FormatPresentation>)> = None;

    // 1. Magic bytes & ZIP container inspection.
    if let Some((magic_fmt, confidence)) = detect_magic_bytes(head, &ext, zip_container) {
        if is_binary_magic_format(magic_fmt) {
            is_text = false;
            encoding = "Binary";
            line_ending = "—";
        }
        let compound_pres = if !compound_ext.is_empty()
            && matches!(magic_fmt, "gz" | "bz2" | "xz" | "zst")
        {
            presentation_for_compound_ext(&compound_ext)
        } else {
            None
        };
        chosen = Some((magic_fmt, confidence, compound_pres));
    }

    // 2. BOM-aware content sniffing (first 4 KiB).
    if chosen.is_none() && is_text && !decoded_sample.is_empty() {
        if let Some(sniffed) = sniff_text_content(&decoded_sample, &ext, ext_match.map(|(f, _)| f))
        {
            let custom_pres = if sniffed == "xml" && matches!(ext.as_str(), "sch" | "brd") {
                Some(FormatPresentation {
                    tag: "XML",
                    discipline: "EDA/PCB",
                    display_name: if ext == "sch" {
                        "Eagle Schematic (XML)"
                    } else {
                        "Eagle Board (XML)"
                    },
                    color: COLOR_EDA,
                })
            } else {
                None
            };
            chosen = Some((sniffed, ProbeConfidence::ContentSniff, custom_pres));
        }
    }

    // 3. Exact filenames (Makefile, Dockerfile, Cargo.lock, SHA256SUMS, LICENSE, README, …).
    if chosen.is_none() {
        if let Some((fmt, pres)) = exact_match {
            chosen = Some((fmt, ProbeConfidence::ExactFilename, Some(pres)));
        }
    }

    // 4. Extensions (including compound extensions and numbered Gerbers).
    if chosen.is_none() {
        if let Some((fmt, custom_pres)) = ext_match {
            let pres = if !compound_ext.is_empty() {
                presentation_for_compound_ext(&compound_ext).or(custom_pres)
            } else {
                custom_pres
            };
            chosen = Some((fmt, ProbeConfidence::Extension, pres));
        }
    }

    // 5. Declared MIME type.
    if chosen.is_none() && !mime_str.is_empty() {
        if let Some(fmt) = format_from_mime(mime_str) {
            chosen = Some((fmt, ProbeConfidence::DeclaredMime, None));
        }
    }

    // 6. Text or binary fallback.
    let (format_id, confidence, custom_pres) = match chosen {
        Some((fmt, conf, pres)) => (fmt.to_owned(), conf, pres),
        None if is_text => (
            "txt".to_owned(),
            ProbeConfidence::TextFallback,
            Some(FormatPresentation {
                tag: "TXT",
                discipline: "Docs",
                display_name: "Plain Text",
                color: COLOR_DOCS,
            }),
        ),
        None => (
            "bin".to_owned(),
            ProbeConfidence::BinaryFallback,
            Some(FormatPresentation {
                tag: "BIN",
                discipline: "Binary",
                display_name: "Binary Data",
                color: COLOR_BINARY,
            }),
        ),
    };

    let presentation = custom_pres.unwrap_or_else(|| presentation_for_format(&format_id));
    let is_animated = detect_animated_raster(head);

    FileProbe {
        filename: display_name.to_owned(),
        ext,
        compound_ext,
        declared_mime: mime_str.to_owned(),
        format_id,
        confidence,
        encoding,
        line_ending,
        is_text,
        is_animated,
        size,
        presentation,
    }
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
}

fn extract_extensions(base: &str) -> (String, String) {
    let trimmed = base.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }
    // Dotfiles without an extra dot (e.g. `.gitignore`, `.env`) have no extension.
    let effective = trimmed.strip_prefix('.').unwrap_or(trimmed);
    let Some((stem, last)) = effective.rsplit_once('.') else {
        return (String::new(), String::new());
    };
    if stem.is_empty() || last.is_empty() || last.len() > 16 {
        return (String::new(), String::new());
    }
    let ext = last.to_ascii_lowercase();
    let compound = if let Some((_, prev)) = stem.rsplit_once('.') {
        let prev_lower = prev.to_ascii_lowercase();
        if matches!(
            prev_lower.as_str(),
            "tar" | "d" | "min" | "spec" | "test" | "svg" | "json" | "csv" | "log" | "sql" | "xml"
        ) {
            format!("{prev_lower}.{ext}")
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    (ext, compound)
}

fn is_zip_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
}

fn inspect_zip_container<R: Read + Seek>(reader: R) -> Option<&'static str> {
    let mut archive = zip::ZipArchive::new(reader).ok()?;

    // OOXML & 3MF via `[Content_Types].xml`
    if archive.index_for_name("[Content_Types].xml").is_some() {
        for (member, fmt) in [
            ("word/document.xml", "docx"),
            ("xl/workbook.xml", "xlsx"),
            ("xl/workbook.bin", "xlsb"),
            ("ppt/presentation.xml", "pptx"),
            ("3D/3dmodel.model", "3mf"),
            ("3d/3dmodel.model", "3mf"),
        ] {
            if archive.index_for_name(member).is_some() {
                return Some(fmt);
            }
        }
    }

    // 3MF fallback (some writers use alternate casing or model path)
    if archive.index_for_name("3D/3dmodel.model").is_some()
        || archive.index_for_name("3d/3dmodel.model").is_some()
    {
        return Some("3mf");
    }

    // ODF & EPUB via `mimetype` entry
    if let Ok(member) = archive.by_name("mimetype") {
        let mut mime = String::new();
        if member.take(256).read_to_string(&mut mime).is_ok() {
            match mime.trim() {
                "application/vnd.oasis.opendocument.text" => return Some("odt"),
                "application/vnd.oasis.opendocument.spreadsheet" => return Some("ods"),
                "application/vnd.oasis.opendocument.presentation" => return Some("odp"),
                "application/epub+zip" => return Some("epub"),
                _ => {}
            }
        }
    }

    // EPUB container marker
    if archive.index_for_name("META-INF/container.xml").is_some() {
        return Some("epub");
    }

    // FreeCAD `.fcstd`
    if archive.index_for_name("Document.xml").is_some()
        && archive.index_for_name("GuiDocument.xml").is_some()
    {
        return Some("fcstd");
    }

    // Scan bounded entry directory for Python Wheel (`.dist-info/WHEEL`), 3MF (`.model`), or JAR.
    let inspect_limit = archive.len().min(256);
    let mut has_manifest_mf = false;
    for i in 0..inspect_limit {
        let Ok(entry) = archive.by_index_raw(i) else {
            continue;
        };
        let name = entry.name();
        if name.ends_with(".dist-info/WHEEL") || name.contains(".dist-info/WHEEL") {
            return Some("whl");
        }
        if name.starts_with("3D/") && name.ends_with(".model") {
            return Some("3mf");
        }
        if name.eq_ignore_ascii_case("META-INF/MANIFEST.MF") {
            has_manifest_mf = true;
        }
    }
    if has_manifest_mf {
        return Some("jar");
    }

    None
}

/// Validate a Windows/OS2 BMP magic header (`BM`) without misclassifying
/// plain text starting with `"BM"` (e.g. `"BMP note..."`, `"BM-123"`).
pub(crate) fn is_bmp_magic(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"BM") {
        return false;
    }
    if bytes.len() >= 14 {
        let file_size = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
        let reserved_zero = &bytes[6..10] == b"\0\0\0\0";
        let pixel_offset = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]);
        reserved_zero && file_size >= 14 && pixel_offset >= 14 && pixel_offset <= 64 * 1024 * 1024
    } else if bytes.len() >= 6 {
        bytes[2..6].contains(&0)
    } else {
        false
    }
}

/// Returns true if `trimmed` (starting with `{`) is a valid top-level Jupyter
/// notebook JSON object (numeric top-level `"nbformat"` plus array `"cells"` or
/// `"worksheets"`), preventing arbitrary `.json` files that merely mention
/// `"nbformat"` inside nested objects or string values from hijacking to `ipynb`.
pub(crate) fn is_top_level_notebook_json(trimmed: &str) -> bool {
    if !trimmed.starts_with('{') {
        return false;
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(val) => {
            let Some(obj) = val.as_object() else {
                return false;
            };
            let has_nbformat = obj
                .get("nbformat")
                .and_then(serde_json::Value::as_u64)
                .is_some();
            let has_cells = obj.get("cells").is_some_and(serde_json::Value::is_array)
                || obj
                    .get("worksheets")
                    .is_some_and(serde_json::Value::is_array);
            has_nbformat && has_cells
        }
        Err(err) if err.is_eof() => {
            // Sniff window truncated a large JSON file: scan strictly at depth 1.
            scan_top_level_notebook_keys(trimmed)
        }
        Err(_) => false,
    }
}

fn scan_top_level_notebook_keys(s: &str) -> bool {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0_usize;
    let mut depth = 0_usize;
    let mut expect_key = false;
    let mut has_nbformat = false;
    let mut has_cells = false;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'{' => {
                depth += 1;
                if depth == 1 {
                    expect_key = true;
                }
                i += 1;
            }
            b'}' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
                if depth == 0 {
                    break;
                }
                i += 1;
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
                i += 1;
            }
            b',' => {
                if depth == 1 {
                    expect_key = true;
                }
                i += 1;
            }
            b'"' => {
                let start = i + 1;
                i += 1;
                while i < len {
                    match bytes[i] {
                        b'\\' => {
                            i += 1;
                            if i < len {
                                i += 1;
                            }
                        }
                        b'"' => break,
                        _ => i += 1,
                    }
                }
                if i >= len {
                    break;
                }
                let end = i;
                i += 1; // closing quote
                if depth == 1 && expect_key {
                    expect_key = false;
                    let key = &bytes[start..end];
                    while i < len && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if i < len && bytes[i] == b':' {
                        i += 1;
                        while i < len && bytes[i].is_ascii_whitespace() {
                            i += 1;
                        }
                        if i < len {
                            if key == b"nbformat" && bytes[i].is_ascii_digit() {
                                has_nbformat = true;
                            } else if (key == b"cells" || key == b"worksheets") && bytes[i] == b'['
                            {
                                has_cells = true;
                            }
                            if has_nbformat && has_cells {
                                return true;
                            }
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    has_nbformat && has_cells
}

fn detect_magic_bytes(
    bytes: &[u8],
    ext: &str,
    zip_container: Option<&'static str>,
) -> Option<(&'static str, ProbeConfidence)> {
    if bytes.is_empty() {
        return None;
    }

    // ZIP & ZIP-based document/package containers
    if is_zip_magic(bytes) {
        if let Some(sub) = zip_container {
            return Some((sub, ProbeConfidence::ContainerInspect));
        }
        let zip_ext = match ext {
            "docx" => Some("docx"),
            "xlsx" | "xlsm" => Some("xlsx"),
            "xlsb" => Some("xlsb"),
            "pptx" => Some("pptx"),
            "odt" => Some("odt"),
            "ods" => Some("ods"),
            "odp" => Some("odp"),
            "3mf" => Some("3mf"),
            "epub" => Some("epub"),
            "whl" => Some("whl"),
            "jar" | "war" | "ear" => Some("jar"),
            "fcstd" => Some("fcstd"),
            _ => None,
        };
        return Some((zip_ext.unwrap_or("zip"), ProbeConfidence::MagicBytes));
    }

    // PDF (exact header or within first 1024 bytes for unmarked/pdf files)
    if bytes.starts_with(b"%PDF-")
        || ((is_generic_ext(ext) || ext == "pdf") && ai_personas::pdf_preview::is_pdf(bytes))
    {
        return Some(("pdf", ProbeConfidence::MagicBytes));
    }

    // RIFF containers (WEBP, WAV, AVI)
    if bytes.starts_with(b"RIFF") && bytes.len() >= 12 {
        match &bytes[8..12] {
            b"WEBP" => return Some(("webp", ProbeConfidence::MagicBytes)),
            b"WAVE" => return Some(("wav", ProbeConfidence::MagicBytes)),
            b"AVI " => return Some(("avi", ProbeConfidence::MagicBytes)),
            _ => {}
        }
    }

    // ISO BMFF containers (`ftyp` box: AVIF, HEIC, M4A, M4V, MOV, MP4)
    if bytes.get(4..8) == Some(b"ftyp") {
        let brand = bytes.get(8..12);
        let fmt = match brand {
            Some(b"avif" | b"avis") => "avif",
            Some(b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1") => "heic",
            Some(b"M4A " | b"M4B ") => "m4a",
            Some(b"M4V ") => "m4v",
            Some(b"qt  ") => "mov",
            _ if ext == "m4a" => "m4a",
            _ if ext == "m4v" => "m4v",
            _ if ext == "mov" => "mov",
            _ => "mp4",
        };
        return Some((fmt, ProbeConfidence::MagicBytes));
    }

    // POSIX / GNU TAR (`ustar` at offset 257)
    if bytes.get(257..262) == Some(b"ustar") {
        return Some(("tar", ProbeConfidence::MagicBytes));
    }

    // EBML / Matroska / WebM
    if bytes.starts_with(b"\x1a\x45\xdf\xa3") {
        let probe_len = bytes.len().min(64);
        let is_webm = bytes[..probe_len].windows(4).any(|w| w == b"webm") || ext == "webm";
        return Some((
            if is_webm { "webm" } else { "mkv" },
            ProbeConfidence::MagicBytes,
        ));
    }

    // Ogg containers (`OggS` — distinguish Opus from generic Ogg audio)
    if bytes.starts_with(b"OggS") {
        let probe_len = bytes.len().min(96);
        let is_opus = bytes[..probe_len].windows(8).any(|w| w == b"OpusHead") || ext == "opus";
        return Some((
            if is_opus { "opus" } else { "ogg" },
            ProbeConfidence::MagicBytes,
        ));
    }

    // Direct prefix magic table
    const MAGIC_TABLE: &[(&[u8], &str)] = &[
        (b"\x89PNG\r\n\x1a\n", "png"),
        (b"\xff\xd8\xff", "jpeg"),
        (b"GIF87a", "gif"),
        (b"GIF89a", "gif"),
        (b"II*\0", "tiff"),
        (b"MM\0*", "tiff"),
        (b"II+\0", "tiff"),
        (b"MM\0+", "tiff"),
        (b"qoif", "qoi"),
        (b"8BPS", "psd"),
        (b"DDS ", "dds"),
        (b"#?RADIANCE", "hdr"),
        (b"#?RGBE", "hdr"),
        (b"farbfeld", "ff"),
        (b"\x1f\x8b", "gz"),
        (b"\xfd7zXZ\0", "xz"),
        (b"\x28\xb5\x2f\xfd", "zst"),
        (b"7z\xbc\xaf\x27\x1c", "7z"),
        (b"Rar!\x1a\x07", "rar"),
        (b"SQLite format 3\0", "sqlite"),
        (b"\0asm", "wasm"),
        (b"glTF", "glb"),
        (b"MThd", "mid"),
        (b"fLaC", "flac"),
        (b"ID3", "mp3"),
        (b"\x89HDF\r\n\x1a\n", "hdf5"),
        (b"\x89HDF", "hdf5"),
        (b"{\\rtf", "rtf"),
        (b"OTTO", "otf"),
        (b"ttcf", "ttc"),
        (b"wOFF", "woff"),
        (b"wOF2", "woff2"),
        (b"\x00\x01\x00\x00\x00", "ttf"),
    ];

    for &(magic, fmt) in MAGIC_TABLE {
        if bytes.starts_with(magic) {
            return Some((fmt, ProbeConfidence::MagicBytes));
        }
    }

    // BZIP2: `BZh` + block size digit `'1'..='9'`
    if bytes.starts_with(b"BZh") && bytes.get(3).is_some_and(|b| (b'1'..=b'9').contains(b)) {
        return Some(("bz2", ProbeConfidence::MagicBytes));
    }

    // ICO / CUR: `\x00\x00\x01\x00` (+ non-zero image count when >= 6 bytes)
    if bytes.starts_with(b"\x00\x00\x01\x00")
        && (bytes.len() < 6 || u16::from_le_bytes([bytes[4], bytes[5]]) > 0)
    {
        return Some(("ico", ProbeConfidence::MagicBytes));
    }

    // BMP: `BM` guarded against plain ASCII text starting with "BM"
    if is_bmp_magic(bytes) {
        return Some(("bmp", ProbeConfidence::MagicBytes));
    }

    // Raw MPEG Layer-3 (MP3) frame sync without ID3v2 tag
    if bytes.len() >= 2
        && bytes[0] == 0xff
        && matches!(bytes[1], 0xfb | 0xf3 | 0xf2)
        && (ext == "mp3" || is_generic_ext(ext))
    {
        return Some(("mp3", ProbeConfidence::MagicBytes));
    }

    // ADTS AAC frame sync
    if bytes.len() >= 2
        && bytes[0] == 0xff
        && matches!(bytes[1], 0xf1 | 0xf9)
        && ext == "aac"
    {
        return Some(("aac", ProbeConfidence::MagicBytes));
    }

    None
}

fn is_binary_magic_format(fmt: &str) -> bool {
    !matches!(fmt, "rtf")
}

fn decode_sniff_sample(bytes: &[u8]) -> (&'static str, bool, String) {
    let sample = &bytes[..bytes.len().min(TEXT_SNIFF_BYTES)];
    if let Some(rest) = sample.strip_prefix(&[0xff, 0xfe]) {
        let even = rest.len() - (rest.len() % 2);
        let units: Vec<u16> = rest[..even]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return ("UTF-16 LE", true, String::from_utf16_lossy(&units));
    }
    if let Some(rest) = sample.strip_prefix(&[0xfe, 0xff]) {
        let even = rest.len() - (rest.len() % 2);
        let units: Vec<u16> = rest[..even]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return ("UTF-16 BE", true, String::from_utf16_lossy(&units));
    }
    let (encoding, body) = match sample.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        Some(rest) => ("UTF-8 BOM", rest),
        None => ("UTF-8", sample),
    };
    if body.contains(&0) {
        return ("Binary", false, String::new());
    }
    let ctrl_count = body
        .iter()
        .filter(|&&b| matches!(b, 1..=7 | 14..=26 | 28..=31 | 127))
        .count();
    let ctrl_ok = ctrl_count == 0 || (body.len() >= 50 && ctrl_count * 50 < body.len());
    if !ctrl_ok {
        return ("Binary", false, String::new());
    }
    match std::str::from_utf8(body) {
        Ok(s) => (encoding, true, s.to_owned()),
        Err(err) if err.error_len().is_none() => {
            // Valid UTF-8 truncated mid-codepoint at the 4 KiB sniff boundary.
            let valid = &body[..err.valid_up_to()];
            (
                encoding,
                true,
                std::str::from_utf8(valid).unwrap_or("").to_owned(),
            )
        }
        Err(_) => {
            // Single-byte Latin-1 / Windows-1252 text (°, µ, ±, smart quotes) with
            // zero NULs and < 2% control bytes still classifies cleanly as text.
            ("Latin-1", true, super::decode_latin1_fallback(body))
        }
    }
}

fn detect_line_ending(text: &str) -> &'static str {
    let bytes = text.as_bytes();
    let mut lf = 0usize;
    let mut crlf = 0usize;
    let mut cr = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                if bytes.get(i + 1) == Some(&b'\n') {
                    crlf += 1;
                    i += 2;
                } else {
                    cr += 1;
                    i += 1;
                }
            }
            b'\n' => {
                lf += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    match (lf > 0, crlf > 0, cr > 0) {
        (false, false, false) => "—",
        (true, false, false) => "LF",
        (false, true, false) => "CRLF",
        (false, false, true) => "CR",
        _ => "Mixed",
    }
}

fn is_generic_ext(ext: &str) -> bool {
    matches!(
        ext,
        "" | "txt" | "text" | "bin" | "data" | "dat" | "blob" | "tmp" | "out" | "raw" | "file"
    )
}

fn sniff_text_content(
    sample: &str,
    ext: &str,
    ext_format: Option<&'static str>,
) -> Option<&'static str> {
    let trimmed = sample.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let generic = is_generic_ext(ext);
    let lower_head = trimmed.to_ascii_lowercase();

    // 1. Shebang on line 1 (`#!/usr/bin/env python3`, `#!/bin/bash`, …)
    if let Some(rest) = trimmed.strip_prefix("#!") {
        let first_line = rest.lines().next().unwrap_or("").trim();
        if let Some(lang) = parse_shebang_language(first_line) {
            if generic || ext_format == Some(lang) || matches!(ext, "sh" | "bash" | "py" | "js") {
                return Some(lang);
            }
        }
    }

    // 2. SVG (`<svg` or `<?xml` containing `<svg`)
    if (lower_head.starts_with("<svg")
        || (lower_head.starts_with("<?xml") && lower_head.contains("<svg")))
        && (generic || matches!(ext, "svg" | "xml"))
    {
        return Some("svg");
    }

    // 3. HTML (`<!doctype html` or `<html`)
    if (lower_head.starts_with("<!doctype html") || lower_head.starts_with("<html"))
        && (generic || matches!(ext, "html" | "htm" | "xhtml" | "xml"))
    {
        return Some("html");
    }

    // 4. XML (`<?xml`) and Eagle XML schematics/boards (`.sch` / `.brd` containing `<?xml` or `<eagle`)
    if matches!(ext, "sch" | "brd")
        && (lower_head.contains("<?xml") || lower_head.contains("<eagle"))
    {
        return Some("xml");
    }
    if lower_head.starts_with("<?xml") && (generic || ext == "xml") {
        return Some("xml");
    }

    // 5. Jupyter Notebook (require `.ipynb` extension or valid top-level notebook JSON)
    if trimmed.starts_with('{')
        && ((ext == "ipynb" && sample.contains("\"nbformat\""))
            || ((generic || ext == "json") && is_top_level_notebook_json(trimmed)))
    {
        return Some("ipynb");
    }

    // 6. Unified / Git Diff
    if (generic || matches!(ext, "diff" | "patch" | "log")) && looks_like_unified_diff(trimmed) {
        return Some("diff");
    }

    // 7. KiCad S-expression formats (including legacy `(module` footprints)
    if generic || ext.starts_with("kicad_") || matches!(ext, "sexp" | "mod" | "sym") {
        if starts_with_sexpr_tag(trimmed, "(kicad_pcb") {
            return Some("kicad_pcb");
        }
        if starts_with_sexpr_tag(trimmed, "(kicad_sch") {
            return Some("kicad_sch");
        }
        if starts_with_sexpr_tag(trimmed, "(footprint")
            || (starts_with_sexpr_tag(trimmed, "(module")
                && (ext == "kicad_mod"
                    || ext == "mod"
                    || ext.starts_with("kicad_")
                    || looks_like_kicad_legacy_module(trimmed)))
        {
            return Some("kicad_mod");
        }
        if starts_with_sexpr_tag(trimmed, "(kicad_symbol_lib") {
            return Some("kicad_sym");
        }
        if starts_with_sexpr_tag(trimmed, "(fp_lib_table")
            || starts_with_sexpr_tag(trimmed, "(sym_lib_table")
        {
            return Some("kicad_lib_table");
        }
    }

    // 8. Gerber RS-274X / X2 (`%FSLA`, `%FSTA`, `%MOIN`, `%MOMM`, `G04`)
    if (generic || ext_format == Some("gerber")) && looks_like_gerber(trimmed) {
        return Some("gerber");
    }

    // 9. Excellon drill (`M48` + `T01`/`METRIC`/`INCH`)
    if (generic || matches!(ext_format, Some("excellon" | "gerber")))
        && looks_like_excellon(trimmed)
    {
        return Some("excellon");
    }

    // 10. SPICE netlist (`.subckt`, `.tran`, `.ac`, `.model`)
    if (generic || matches!(ext_format, Some("spice" | "net"))) && looks_like_spice(sample) {
        return Some("spice");
    }

    // 11. Graphviz DOT vs Mermaid diagrams
    // Check DOT before Mermaid when `{` is present so `graph G { ... }` resolves to DOT.
    if (generic || matches!(ext, "dot" | "gv")) && looks_like_dot(trimmed) {
        return Some("dot");
    }
    if (generic || matches!(ext, "mmd" | "mermaid")) && looks_like_mermaid(trimmed) {
        return Some("mermaid");
    }

    // 12. JSONL / NDJSON (multiple JSON object lines) before plain JSON
    if (generic || matches!(ext, "jsonl" | "ndjson" | "log")) && looks_like_jsonl(trimmed) {
        return Some("jsonl");
    }

    // 13. JSON (`{` or `[` with JSON-like structural start)
    if (generic || matches!(ext, "json" | "jsonc")) && looks_like_json(trimmed) {
        return Some("json");
    }

    None
}

fn parse_shebang_language(line: &str) -> Option<&'static str> {
    let mut parts = line.split_whitespace();
    let first = parts.next()?;
    let cmd = basename(first);
    let interpreter = if cmd == "env" {
        // Skip flags like `-S`, `-i`, or `KEY=VAL` assignments.
        let mut chosen = None;
        for tok in parts {
            if tok.starts_with('-') || tok.contains('=') {
                continue;
            }
            chosen = Some(basename(tok));
            break;
        }
        chosen?
    } else {
        cmd
    };
    let lower = interpreter.to_ascii_lowercase();
    if lower.starts_with("python") {
        return Some("py");
    }
    match lower.as_str() {
        "sh" | "bash" | "zsh" | "dash" | "ash" | "ksh" | "fish" => Some("sh"),
        "node" | "nodejs" | "deno" | "bun" => Some("js"),
        "ts-node" | "tsx" => Some("ts"),
        "ruby" => Some("rb"),
        "perl" => Some("pl"),
        "lua" | "luajit" => Some("lua"),
        "awk" | "gawk" | "mawk" => Some("awk"),
        "php" => Some("php"),
        "rscript" => Some("r"),
        "pwsh" => Some("ps1"),
        _ => None,
    }
}

fn looks_like_unified_diff(text: &str) -> bool {
    if text.starts_with("diff --git ") {
        return true;
    }
    let mut has_old = false;
    let mut has_new = false;
    let mut has_hunk = false;
    for line in text.lines().take(60) {
        if line.starts_with("diff --git ") {
            return true;
        }
        if line.starts_with("--- ") {
            has_old = true;
        } else if has_old && line.starts_with("+++ ") {
            has_new = true;
        } else if has_old && has_new && line.starts_with("@@ ") {
            has_hunk = true;
            break;
        }
    }
    has_old && has_new && has_hunk
}

fn prefix_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn looks_like_gerber(text: &str) -> bool {
    let head = prefix_utf8(text, 2048);
    if head.starts_with("%FSLA")
        || head.starts_with("%FSTA")
        || head.starts_with("%MOIN")
        || head.starts_with("%MOMM")
        || head.starts_with("%TF.")
    {
        return true;
    }
    if head.starts_with("G04") {
        return head.contains("%FS")
            || head.contains("%MOIN")
            || head.contains("%MOMM")
            || head.contains("%ADD")
            || head.contains("D01*")
            || head.contains("D02*")
            || head.contains("M02*");
    }
    head.lines().take(24).any(|l| {
        let t = l.trim();
        t.starts_with("%FSLA") || t.starts_with("%MOIN") || t.starts_with("%MOMM")
    })
}

fn looks_like_excellon(text: &str) -> bool {
    let mut saw_m48 = false;
    let mut saw_marker = false;
    for line in text.lines().take(40) {
        let t = line.trim();
        if t == "M48" || t.starts_with("M48") && t.len() <= 6 {
            saw_m48 = true;
        }
        if t.starts_with("METRIC")
            || t.starts_with("INCH")
            || t.starts_with("FMAT")
            || t.starts_with("T01")
            || t.starts_with("T1C")
        {
            saw_marker = true;
        }
        if saw_m48 && saw_marker {
            return true;
        }
    }
    false
}

fn starts_with_sexpr_tag(s: &str, tag: &str) -> bool {
    let Some(rest) = s.strip_prefix(tag) else {
        return false;
    };
    rest.is_empty()
        || rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '(' || c == '"' || c == ')')
}

fn looks_like_kicad_legacy_module(sample: &str) -> bool {
    sample.contains("(layer ")
        || sample.contains("(pad ")
        || sample.contains("(fp_text ")
        || sample.contains("(fp_line ")
        || sample.contains("(tedit ")
        || sample.contains("(descr ")
        || sample.contains("(at ")
}

fn looks_like_spice_component_line(line: &str) -> bool {
    let clean = line.split(';').next().unwrap_or(line).trim();
    let mut parts = clean.split_whitespace();
    let Some(refdes) = parts.next() else {
        return false;
    };
    let bytes = refdes.as_bytes();
    if bytes.len() < 2 || bytes.len() > 24 {
        return false;
    }
    let kind = bytes[0].to_ascii_uppercase();
    if !matches!(
        kind,
        b'R' | b'C'
            | b'L'
            | b'D'
            | b'Q'
            | b'M'
            | b'J'
            | b'V'
            | b'I'
            | b'E'
            | b'F'
            | b'G'
            | b'H'
            | b'K'
            | b'X'
            | b'S'
            | b'W'
    ) {
        return false;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-' || *b == b'$')
    {
        return false;
    }
    let has_digit = bytes[1..].iter().any(|b| b.is_ascii_digit());
    let all_upper = bytes.iter().all(|b| !b.is_ascii_lowercase());
    if !has_digit && !all_upper {
        return false;
    }
    let rest: Vec<&str> = parts.collect();
    if rest.len() < 3 {
        return false;
    }
    match kind {
        b'R' | b'C' | b'L' => {
            let val = rest[2];
            val.starts_with(|c: char| c.is_ascii_digit() || c == '{' || c == '.')
                || val.contains('=')
        }
        b'K' => {
            rest[0].starts_with(|c: char| c == 'L' || c == 'l')
                && rest[1].starts_with(|c: char| c == 'L' || c == 'l')
        }
        _ => true,
    }
}

fn looks_like_spice(text: &str) -> bool {
    let mut strong = 0usize;
    let mut weak = 0usize;
    let mut components = 0usize;
    for (idx, line) in text.lines().take(80).enumerate() {
        let t = line.trim_start();
        if t.is_empty() || t.starts_with('*') || t.starts_with('+') {
            continue;
        }
        let lower = t.to_ascii_lowercase();
        if lower.starts_with(".subckt ")
            || lower.starts_with(".tran ")
            || lower.starts_with(".ac ")
            || lower.starts_with(".dc ")
            || lower.starts_with(".model ")
            || lower.starts_with(".meas ")
            || lower.starts_with(".measure ")
        {
            strong += 1;
        } else if lower == ".op"
            || lower.starts_with(".op ")
            || lower == ".ends"
            || lower.starts_with(".ends ")
            || lower == ".end"
            || lower.starts_with(".end ")
            || lower.starts_with(".param ")
            || lower.starts_with(".include ")
            || lower.starts_with(".lib ")
            || lower.starts_with(".options ")
            || lower.starts_with(".ic ")
            || lower.starts_with(".nodeset ")
            || lower.starts_with(".global ")
        {
            weak += 1;
        } else if idx > 0 && looks_like_spice_component_line(t) {
            components += 1;
        }
    }
    strong >= 1 || weak >= 2 || (weak >= 1 && components >= 1) || components >= 3
}

fn first_meaningful_line<'a>(text: &'a str, comment_prefix: &str) -> Option<&'a str> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with(comment_prefix))
}

fn looks_like_dot(text: &str) -> bool {
    let Some(first) = first_meaningful_line(text, "//") else {
        return false;
    };
    let lower = first.to_ascii_lowercase();
    let starts_dot = lower.starts_with("digraph ")
        || lower.starts_with("digraph{")
        || lower.starts_with("strict digraph ")
        || lower.starts_with("strict digraph{")
        || lower.starts_with("strict graph ")
        || lower.starts_with("strict graph{")
        || lower.starts_with("graph ")
        || lower.starts_with("graph{");
    if !starts_dot {
        return false;
    }
    prefix_utf8(text, 1024).contains('{')
}

fn looks_like_mermaid(text: &str) -> bool {
    let Some(first) = first_meaningful_line(text, "%%") else {
        return false;
    };
    if first.starts_with("graph ") {
        // Disambiguate Mermaid `graph TD` / `graph LR` from Graphviz `graph G {`.
        let head = prefix_utf8(text, 512);
        if head.contains('{') && !first.contains("TD") && !first.contains("LR") && !first.contains("TB") && !first.contains("RL") && !first.contains("BT") {
            return false;
        }
        return true;
    }
    first.starts_with("flowchart ")
        || first.starts_with("sequenceDiagram")
        || first.starts_with("stateDiagram")
        || first.starts_with("classDiagram")
        || first.starts_with("erDiagram")
        || first.starts_with("gantt")
        || first.starts_with("pie")
        || first.starts_with("gitGraph")
        || first.starts_with("mindmap")
        || first.starts_with("timeline")
        || first.starts_with("xychart-beta")
}

fn looks_like_jsonl(text: &str) -> bool {
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    let Some(second) = lines.next() else {
        return false;
    };
    let first_obj = first.starts_with('{') && first.ends_with('}');
    let second_obj = second.starts_with('{') && (second.ends_with('}') || second.len() > 2);
    first_obj && second_obj
}

fn looks_like_json(text: &str) -> bool {
    let bytes = text.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if first != b'{' && first != b'[' {
        return false;
    }
    let rest = text[1..].trim_start();
    let Some(&next) = rest.as_bytes().first() else {
        return false;
    };
    if first == b'{' {
        matches!(next, b'"' | b'}')
    } else {
        matches!(
            next,
            b']' | b'{' | b'[' | b'"' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n'
        )
    }
}

fn match_exact_filename(base: &str) -> Option<(&'static str, FormatPresentation)> {
    match base {
        "Makefile" | "GNUmakefile" | "makefile" => Some((
            "makefile",
            FormatPresentation {
                tag: "MAKE",
                discipline: "Code",
                display_name: "Makefile",
                color: COLOR_CODE,
            },
        )),
        "Dockerfile" | "Containerfile" => Some((
            "dockerfile",
            FormatPresentation {
                tag: "DOCK",
                discipline: "Code",
                display_name: "Dockerfile",
                color: COLOR_CODE,
            },
        )),
        "Cargo.lock" => Some((
            "toml",
            FormatPresentation {
                tag: "LOCK",
                discipline: "Data",
                display_name: "Cargo Lockfile",
                color: COLOR_DATA,
            },
        )),
        "SHA256SUMS" | "SHA512SUMS" | "MD5SUMS" | "CHECKSUMS" => Some((
            "sha256",
            FormatPresentation {
                tag: "HASH",
                discipline: "Data",
                display_name: "Checksums",
                color: COLOR_DATA,
            },
        )),
        "LICENSE" | "LICENCE" | "COPYING" | "NOTICE" => Some((
            "license",
            FormatPresentation {
                tag: "LIC",
                discipline: "Docs",
                display_name: "License",
                color: COLOR_DOCS,
            },
        )),
        "README" => Some((
            "readme",
            FormatPresentation {
                tag: "DOC",
                discipline: "Docs",
                display_name: "README",
                color: COLOR_DOCS,
            },
        )),
        "fp-lib-table" => Some((
            "kicad_lib_table",
            FormatPresentation {
                tag: "EDA",
                discipline: "EDA/PCB",
                display_name: "KiCad Footprint Table",
                color: COLOR_EDA,
            },
        )),
        "sym-lib-table" => Some((
            "kicad_lib_table",
            FormatPresentation {
                tag: "EDA",
                discipline: "EDA/PCB",
                display_name: "KiCad Symbol Table",
                color: COLOR_EDA,
            },
        )),
        ".gitignore" | ".dockerignore" | ".gitattributes" => Some((
            "gitignore",
            FormatPresentation {
                tag: "GIT",
                discipline: "Code",
                display_name: "Git Config",
                color: COLOR_CODE,
            },
        )),
        ".env" => Some((
            "dotenv",
            FormatPresentation {
                tag: "ENV",
                discipline: "Data",
                display_name: "Environment Config",
                color: COLOR_DATA,
            },
        )),
        _ => {
            if base.starts_with("Dockerfile.") || base.starts_with("Containerfile.") {
                return Some((
                    "dockerfile",
                    FormatPresentation {
                        tag: "DOCK",
                        discipline: "Code",
                        display_name: "Dockerfile",
                        color: COLOR_CODE,
                    },
                ));
            }
            if base.starts_with(".env.") {
                return Some((
                    "dotenv",
                    FormatPresentation {
                        tag: "ENV",
                        discipline: "Data",
                        display_name: "Environment Config",
                        color: COLOR_DATA,
                    },
                ));
            }
            None
        }
    }
}

fn presentation_for_compound_ext(compound: &str) -> Option<FormatPresentation> {
    match compound {
        "tar.gz" => Some(FormatPresentation {
            tag: "TGZ",
            discipline: "Archives",
            display_name: "Gzip TAR Archive",
            color: COLOR_ARCHIVES,
        }),
        "tar.bz2" => Some(FormatPresentation {
            tag: "TBZ2",
            discipline: "Archives",
            display_name: "Bzip2 TAR Archive",
            color: COLOR_ARCHIVES,
        }),
        "tar.xz" => Some(FormatPresentation {
            tag: "TXZ",
            discipline: "Archives",
            display_name: "XZ TAR Archive",
            color: COLOR_ARCHIVES,
        }),
        "tar.zst" => Some(FormatPresentation {
            tag: "TZST",
            discipline: "Archives",
            display_name: "Zstandard TAR Archive",
            color: COLOR_ARCHIVES,
        }),
        "d.ts" => Some(FormatPresentation {
            tag: "TS",
            discipline: "Code",
            display_name: "TypeScript Declarations",
            color: COLOR_CODE,
        }),
        _ => None,
    }
}

fn match_extension(ext: &str) -> Option<(&'static str, Option<FormatPresentation>)> {
    if is_numbered_gerber_ext(ext) {
        return Some((
            "gerber",
            Some(FormatPresentation {
                tag: "GBR",
                discipline: "CAM/Gerber",
                display_name: "Gerber Inner Layer",
                color: COLOR_CAM,
            }),
        ));
    }

    let mapped: (&'static str, Option<FormatPresentation>) = match ext {
        // CAM / Gerber / Excellon
        "gtl" => (
            "gerber",
            Some(FormatPresentation {
                tag: "GTL",
                discipline: "CAM/Gerber",
                display_name: "Gerber Top Copper",
                color: COLOR_CAM,
            }),
        ),
        "gbl" => (
            "gerber",
            Some(FormatPresentation {
                tag: "GBL",
                discipline: "CAM/Gerber",
                display_name: "Gerber Bottom Copper",
                color: COLOR_CAM,
            }),
        ),
        "gts" => (
            "gerber",
            Some(FormatPresentation {
                tag: "GTS",
                discipline: "CAM/Gerber",
                display_name: "Gerber Top Mask",
                color: COLOR_CAM,
            }),
        ),
        "gbs" => (
            "gerber",
            Some(FormatPresentation {
                tag: "GBS",
                discipline: "CAM/Gerber",
                display_name: "Gerber Bottom Mask",
                color: COLOR_CAM,
            }),
        ),
        "gto" => (
            "gerber",
            Some(FormatPresentation {
                tag: "GTO",
                discipline: "CAM/Gerber",
                display_name: "Gerber Top Silkscreen",
                color: COLOR_CAM,
            }),
        ),
        "gbo" => (
            "gerber",
            Some(FormatPresentation {
                tag: "GBO",
                discipline: "CAM/Gerber",
                display_name: "Gerber Bottom Silkscreen",
                color: COLOR_CAM,
            }),
        ),
        "gtp" => (
            "gerber",
            Some(FormatPresentation {
                tag: "GTP",
                discipline: "CAM/Gerber",
                display_name: "Gerber Top Paste",
                color: COLOR_CAM,
            }),
        ),
        "gbp" => (
            "gerber",
            Some(FormatPresentation {
                tag: "GBP",
                discipline: "CAM/Gerber",
                display_name: "Gerber Bottom Paste",
                color: COLOR_CAM,
            }),
        ),
        "gko" | "gml" | "gm1" | "gm2" | "gm3" => (
            "gerber",
            Some(FormatPresentation {
                tag: "GKO",
                discipline: "CAM/Gerber",
                display_name: "Gerber Board Outline",
                color: COLOR_CAM,
            }),
        ),
        "gbr" | "ger" | "gerber" => ("gerber", None),
        "gbrjob" => ("gbrjob", None),
        "drl" | "xln" | "exc" => ("excellon", None),
        "pos" | "cpl" | "ipc" => ("cam", None),
        "gcode" | "nc" | "tap" => ("gcode", None),

        // EDA / PCB / Schematics / HDL / Simulation
        "kicad_pcb" => ("kicad_pcb", None),
        "kicad_sch" => ("kicad_sch", None),
        "kicad_pro" => ("kicad_pro", None),
        "kicad_prl" => ("kicad_prl", None),
        "kicad_mod" => ("kicad_mod", None),
        "kicad_sym" => ("kicad_sym", None),
        "kicad_wks" => ("kicad_wks", None),
        "cir" | "sp" | "spice" | "ckt" => ("spice", None),
        "net" => ("net", None),
        "rpt" => ("rpt", None),
        "v" | "sv" | "svh" => ("verilog", None),
        "vhd" | "vhdl" => ("vhdl", None),
        "vcd" => ("vcd", None),
        "pcb" | "brd" | "sch" | "dsn" | "ses" | "asc" => ("eda", None),

        // CAD / 3D
        "step" | "stp" => ("step", None),
        "iges" | "igs" => ("iges", None),
        "stl" => ("stl", None),
        "obj" => ("obj", None),
        "glb" => ("glb", None),
        "gltf" => ("gltf", None),
        "3mf" => ("3mf", None),
        "dxf" => ("dxf", None),
        "dwg" => ("dwg", None),
        "scad" => ("scad", None),
        "geo" => ("geo", None),
        "fcstd" => ("fcstd", None),
        "blend" => ("blend", None),
        "dst" => ("dst", None),

        // Notebooks
        "ipynb" => ("ipynb", None),

        // Diffs
        "diff" | "patch" => ("diff", None),

        // Diagrams
        "dot" | "gv" => ("dot", None),
        "mmd" | "mermaid" => ("mermaid", None),
        "puml" | "plantuml" => ("plantuml", None),
        "d2" => ("d2", None),

        // Code
        "py" | "pyi" | "pyw" => ("py", None),
        "rs" => ("rs", None),
        "c" => ("c", None),
        "h" => ("h", None),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => ("cpp", None),
        "js" | "mjs" | "cjs" | "jsx" => ("js", None),
        "ts" | "mts" | "cts" | "tsx" => ("ts", None),
        "sh" | "bash" | "zsh" | "fish" => ("sh", None),
        "sql" => ("sql", None),
        "go" => ("go", None),
        "java" => ("java", None),
        "kt" | "kts" => ("kt", None),
        "rb" => ("rb", None),
        "lua" => ("lua", None),
        "pl" | "pm" => ("pl", None),
        "awk" => ("awk", None),
        "r" => ("r", None),
        "css" | "scss" | "less" => ("css", None),
        "cmake" => ("cmake", None),
        "mk" => ("makefile", None),
        "asm" | "s" => ("asm", None),
        "ld" => ("ld", None),
        "wat" => ("wat", None),
        "ps1" => ("ps1", None),
        "zig" => ("zig", None),
        "swift" => ("swift", None),
        "cs" => ("cs", None),
        "php" => ("php", None),
        "dart" => ("dart", None),
        "ex" | "exs" => ("ex", None),
        "hs" => ("hs", None),
        "scala" => ("scala", None),
        "jl" => ("jl", None),

        // Data & Structured Config
        "json" | "jsonc" => ("json", None),
        "jsonl" | "ndjson" => ("jsonl", None),
        "csv" => ("csv", None),
        "tsv" => ("tsv", None),
        "yaml" | "yml" => ("yaml", None),
        "toml" => ("toml", None),
        "ini" | "cfg" | "conf" | "properties" => ("ini", None),
        "env" => ("dotenv", None),
        "xml" | "xsd" | "xsl" | "plist" | "kml" | "gpx" => ("xml", None),
        "xlsx" | "xls" | "xlsm" | "xlam" => ("xlsx", None),
        "xlsb" => ("xlsb", None),
        "ods" => ("ods", None),
        "parquet" => ("parquet", None),
        "h5" | "hdf5" | "hdf" => ("hdf5", None),
        "sha256" | "sha512" | "md5" => ("sha256", None),

        // Databases
        "sqlite" | "sqlite3" | "db" => ("sqlite", None),

        // Docs
        "md" | "markdown" | "mdx" => ("md", None),
        "html" | "htm" | "xhtml" => ("html", None),
        "pdf" => ("pdf", None),
        "docx" | "doc" => ("docx", None),
        "pptx" | "ppt" => ("pptx", None),
        "odt" => ("odt", None),
        "odp" => ("odp", None),
        "rtf" => ("rtf", None),
        "epub" => ("epub", None),
        "rst" => ("rst", None),
        "tex" => ("tex", None),
        "txt" | "text" => ("txt", None),

        // Logs
        "log" => ("log", None),

        // Media (Images, Vector, Audio, Video, Fonts)
        "svg" => ("svg", None),
        "png" => ("png", None),
        "jpg" | "jpeg" => ("jpeg", None),
        "gif" => ("gif", None),
        "webp" => ("webp", None),
        "tif" | "tiff" => ("tiff", None),
        "bmp" => ("bmp", None),
        "ico" => ("ico", None),
        "qoi" => ("qoi", None),
        "psd" => ("psd", None),
        "dds" => ("dds", None),
        "hdr" | "exr" => ("hdr", None),
        "ff" => ("ff", None),
        "avif" => ("avif", None),
        "heic" | "heif" => ("heic", None),
        "tga" | "pnm" | "pgm" | "ppm" | "pbm" | "pam" | "jxl" | "jp2" => ("image", None),
        "wav" => ("wav", None),
        "mp3" => ("mp3", None),
        "ogg" | "oga" => ("ogg", None),
        "opus" => ("opus", None),
        "flac" => ("flac", None),
        "m4a" | "aif" | "aiff" => ("m4a", None),
        "aac" => ("aac", None),
        "mid" | "midi" => ("mid", None),
        "mp4" => ("mp4", None),
        "m4v" => ("m4v", None),
        "mkv" => ("mkv", None),
        "webm" => ("webm", None),
        "mov" => ("mov", None),
        "avi" => ("avi", None),
        "mpeg" | "mpg" | "ogv" | "flv" | "wmv" => ("video", None),
        "otf" => ("otf", None),
        "ttf" => ("ttf", None),
        "ttc" | "otc" => ("ttc", None),
        "woff" => ("woff", None),
        "woff2" => ("woff2", None),

        // Archives
        "zip" => ("zip", None),
        "tar" | "tgz" | "tbz" | "tbz2" | "txz" => ("tar", None),
        "gz" | "gzip" => ("gz", None),
        "bz2" => ("bz2", None),
        "xz" => ("xz", None),
        "zst" | "zstd" => ("zst", None),
        "7z" => ("7z", None),
        "rar" => ("rar", None),
        "whl" => ("whl", None),
        "jar" | "war" | "ear" => ("jar", None),
        "deb" | "rpm" | "iso" | "cab" | "ar" | "cpio" | "lz" | "lzma" => ("archive", None),

        // Binary
        "wasm" => ("wasm", None),
        "bin" | "so" | "dylib" | "dll" | "exe" | "o" | "a" | "elf" | "hex" => ("bin", None),

        _ => return None,
    };
    Some(mapped)
}

fn is_known_binary_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "tif"
            | "tiff"
            | "bmp"
            | "ico"
            | "qoi"
            | "psd"
            | "dds"
            | "hdr"
            | "ff"
            | "avif"
            | "heic"
            | "pdf"
            | "zip"
            | "tar"
            | "gz"
            | "bz2"
            | "xz"
            | "zst"
            | "7z"
            | "rar"
            | "whl"
            | "jar"
            | "docx"
            | "xlsx"
            | "xlsb"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "epub"
            | "3mf"
            | "sqlite"
            | "sqlite3"
            | "db"
            | "wasm"
            | "glb"
            | "wav"
            | "mp3"
            | "ogg"
            | "oga"
            | "opus"
            | "flac"
            | "m4a"
            | "aac"
            | "aif"
            | "aiff"
            | "mid"
            | "midi"
            | "mp4"
            | "m4v"
            | "mkv"
            | "webm"
            | "mov"
            | "avi"
            | "mpeg"
            | "mpg"
            | "ogv"
            | "flv"
            | "wmv"
            | "h5"
            | "hdf5"
            | "parquet"
            | "otf"
            | "ttf"
            | "ttc"
            | "woff"
            | "woff2"
            | "bin"
            | "exe"
            | "so"
            | "dylib"
            | "dll"
            | "blend"
            | "fcstd"
            | "dst"
    )
}

fn format_from_mime(media: &str) -> Option<&'static str> {
    let base = media
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if base.is_empty() {
        return None;
    }
    let exact = match base.as_str() {
        "application/pdf" => Some("pdf"),
        "application/x-ipynb+json" => Some("ipynb"),
        "application/json" | "text/json" => Some("json"),
        "application/x-ndjson" | "application/jsonl" | "application/jsonlines" => Some("jsonl"),
        "text/csv" => Some("csv"),
        "text/tab-separated-values" => Some("tsv"),
        "text/markdown" | "text/x-markdown" => Some("md"),
        "text/html" | "application/xhtml+xml" => Some("html"),
        "image/svg+xml" => Some("svg"),
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpeg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/tiff" => Some("tiff"),
        "image/bmp" => Some("bmp"),
        "image/x-icon" | "image/vnd.microsoft.icon" => Some("ico"),
        "image/avif" => Some("avif"),
        "image/heic" | "image/heif" => Some("heic"),
        "application/xml" | "text/xml" => Some("xml"),
        "application/yaml" | "text/yaml" | "text/x-yaml" | "application/x-yaml" => Some("yaml"),
        "application/toml" | "text/x-toml" => Some("toml"),
        "application/zip" => Some("zip"),
        "application/gzip" | "application/x-gzip" => Some("gz"),
        "application/x-tar" => Some("tar"),
        "application/zstd" => Some("zst"),
        "application/x-bzip2" => Some("bz2"),
        "application/x-xz" => Some("xz"),
        "application/x-7z-compressed" => Some("7z"),
        "application/vnd.rar" | "application/x-rar-compressed" => Some("rar"),
        "application/vnd.sqlite3" | "application/x-sqlite3" => Some("sqlite"),
        "application/wasm" => Some("wasm"),
        "application/rtf" | "text/rtf" => Some("rtf"),
        "application/epub+zip" => Some("epub"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => Some("pptx"),
        "application/vnd.oasis.opendocument.text" => Some("odt"),
        "application/vnd.oasis.opendocument.spreadsheet" => Some("ods"),
        "application/vnd.oasis.opendocument.presentation" => Some("odp"),
        "text/x-diff" | "text/x-patch" => Some("diff"),
        "text/x-python" | "application/x-python-code" => Some("py"),
        "text/javascript" | "application/javascript" => Some("js"),
        "text/typescript" | "application/typescript" => Some("ts"),
        "text/x-shellscript" | "application/x-sh" => Some("sh"),
        "text/x-rust" => Some("rs"),
        "text/x-c" | "text/x-csrc" => Some("c"),
        "text/x-c++" | "text/x-c++src" => Some("cpp"),
        "application/sql" | "text/x-sql" => Some("sql"),
        "audio/wav" | "audio/x-wav" => Some("wav"),
        "audio/mpeg" => Some("mp3"),
        "audio/ogg" => Some("ogg"),
        "audio/opus" => Some("opus"),
        "audio/flac" => Some("flac"),
        "audio/mp4" | "audio/x-m4a" => Some("m4a"),
        "audio/aac" | "audio/x-aac" => Some("aac"),
        "audio/midi" | "audio/x-midi" => Some("mid"),
        "video/mp4" => Some("mp4"),
        "video/x-m4v" => Some("m4v"),
        "video/webm" => Some("webm"),
        "video/x-matroska" => Some("mkv"),
        "video/quicktime" => Some("mov"),
        "video/x-msvideo" | "video/avi" => Some("avi"),
        "model/gltf-binary" => Some("glb"),
        "model/gltf+json" => Some("gltf"),
        "model/stl" => Some("stl"),
        "model/step" => Some("step"),
        "model/3mf" => Some("3mf"),
        "font/otf" => Some("otf"),
        "font/ttf" => Some("ttf"),
        "font/woff" => Some("woff"),
        "font/woff2" => Some("woff2"),
        _ => None,
    };
    if exact.is_some() {
        return exact;
    }
    if base.ends_with("+json") {
        return Some("json");
    }
    if base.ends_with("+xml") {
        return Some("xml");
    }
    if base.starts_with("text/") {
        return Some("txt");
    }
    if base.starts_with("image/") {
        return Some("image");
    }
    if base.starts_with("audio/") {
        return Some("wav");
    }
    if base.starts_with("video/") {
        return Some("video");
    }
    None
}

/// Canonical `FormatPresentation` for a normalized `format_id`.
pub fn presentation_for_format(format_id: &str) -> FormatPresentation {
    match format_id {
        // CAM / Gerber
        "gerber" => FormatPresentation {
            tag: "GBR",
            discipline: "CAM/Gerber",
            display_name: "Gerber Artwork",
            color: COLOR_CAM,
        },
        "gbrjob" => FormatPresentation {
            tag: "CAM",
            discipline: "CAM/Gerber",
            display_name: "Gerber Job",
            color: COLOR_CAM,
        },
        "excellon" => FormatPresentation {
            tag: "DRL",
            discipline: "CAM/Gerber",
            display_name: "Excellon Drill",
            color: COLOR_CAM,
        },
        "cam" => FormatPresentation {
            tag: "CAM",
            discipline: "CAM/Gerber",
            display_name: "CAM Manufacturing",
            color: COLOR_CAM,
        },
        "gcode" => FormatPresentation {
            tag: "CNC",
            discipline: "CAM/Gerber",
            display_name: "G-Code Toolpath",
            color: COLOR_CAM,
        },

        // EDA / PCB
        "kicad_pcb" => FormatPresentation {
            tag: "PCB",
            discipline: "EDA/PCB",
            display_name: "KiCad PCB Layout",
            color: COLOR_EDA,
        },
        "kicad_sch" => FormatPresentation {
            tag: "SCH",
            discipline: "EDA/PCB",
            display_name: "KiCad Schematic",
            color: COLOR_EDA,
        },
        "kicad_pro" => FormatPresentation {
            tag: "EDA",
            discipline: "EDA/PCB",
            display_name: "KiCad Project",
            color: COLOR_EDA,
        },
        "kicad_prl" => FormatPresentation {
            tag: "EDA",
            discipline: "EDA/PCB",
            display_name: "KiCad Local Settings",
            color: COLOR_EDA,
        },
        "kicad_mod" => FormatPresentation {
            tag: "MOD",
            discipline: "EDA/PCB",
            display_name: "KiCad Footprint",
            color: COLOR_EDA,
        },
        "kicad_sym" => FormatPresentation {
            tag: "SYM",
            discipline: "EDA/PCB",
            display_name: "KiCad Symbol Library",
            color: COLOR_EDA,
        },
        "kicad_wks" => FormatPresentation {
            tag: "WKS",
            discipline: "EDA/PCB",
            display_name: "KiCad Drawing Sheet",
            color: COLOR_EDA,
        },
        "kicad_lib_table" => FormatPresentation {
            tag: "EDA",
            discipline: "EDA/PCB",
            display_name: "KiCad Library Table",
            color: COLOR_EDA,
        },
        "spice" => FormatPresentation {
            tag: "SPICE",
            discipline: "EDA/PCB",
            display_name: "SPICE Netlist",
            color: COLOR_EDA,
        },
        "net" => FormatPresentation {
            tag: "NET",
            discipline: "EDA/PCB",
            display_name: "Circuit Netlist",
            color: COLOR_EDA,
        },
        "rpt" => FormatPresentation {
            tag: "RPT",
            discipline: "EDA/PCB",
            display_name: "EDA Report",
            color: COLOR_EDA,
        },
        "verilog" => FormatPresentation {
            tag: "HDL",
            discipline: "EDA/PCB",
            display_name: "Verilog / SystemVerilog",
            color: COLOR_EDA,
        },
        "vhdl" => FormatPresentation {
            tag: "VHDL",
            discipline: "EDA/PCB",
            display_name: "VHDL",
            color: COLOR_EDA,
        },
        "vcd" => FormatPresentation {
            tag: "VCD",
            discipline: "EDA/PCB",
            display_name: "Logic Waveform (VCD)",
            color: COLOR_EDA,
        },
        "eda" => FormatPresentation {
            tag: "EDA",
            discipline: "EDA/PCB",
            display_name: "EDA Artifact",
            color: COLOR_EDA,
        },

        // CAD / 3D
        "step" => FormatPresentation {
            tag: "STEP",
            discipline: "CAD/3D",
            display_name: "STEP CAD Model",
            color: COLOR_CAD,
        },
        "iges" => FormatPresentation {
            tag: "IGES",
            discipline: "CAD/3D",
            display_name: "IGES CAD Model",
            color: COLOR_CAD,
        },
        "stl" => FormatPresentation {
            tag: "STL",
            discipline: "CAD/3D",
            display_name: "STL 3D Mesh",
            color: COLOR_CAD,
        },
        "obj" => FormatPresentation {
            tag: "OBJ",
            discipline: "CAD/3D",
            display_name: "Wavefront OBJ Mesh",
            color: COLOR_CAD,
        },
        "glb" => FormatPresentation {
            tag: "GLB",
            discipline: "CAD/3D",
            display_name: "glTF Binary Scene",
            color: COLOR_CAD,
        },
        "gltf" => FormatPresentation {
            tag: "GLTF",
            discipline: "CAD/3D",
            display_name: "glTF 3D Scene",
            color: COLOR_CAD,
        },
        "3mf" => FormatPresentation {
            tag: "3MF",
            discipline: "CAD/3D",
            display_name: "3MF Manufacturing Model",
            color: COLOR_CAD,
        },
        "dxf" => FormatPresentation {
            tag: "DXF",
            discipline: "CAD/3D",
            display_name: "AutoCAD DXF Drawing",
            color: COLOR_CAD,
        },
        "dwg" => FormatPresentation {
            tag: "DWG",
            discipline: "CAD/3D",
            display_name: "AutoCAD DWG Drawing",
            color: COLOR_CAD,
        },
        "scad" => FormatPresentation {
            tag: "SCAD",
            discipline: "CAD/3D",
            display_name: "OpenSCAD Script",
            color: COLOR_CAD,
        },
        "geo" => FormatPresentation {
            tag: "GEO",
            discipline: "CAD/3D",
            display_name: "Gmsh Geometry",
            color: COLOR_CAD,
        },
        "fcstd" => FormatPresentation {
            tag: "CAD",
            discipline: "CAD/3D",
            display_name: "FreeCAD Document",
            color: COLOR_CAD,
        },
        "blend" => FormatPresentation {
            tag: "3D",
            discipline: "CAD/3D",
            display_name: "Blender Scene",
            color: COLOR_CAD,
        },
        "dst" => FormatPresentation {
            tag: "DST",
            discipline: "CAD/3D",
            display_name: "Embroidery Stitch Plan",
            color: COLOR_CAD,
        },

        // Notebooks
        "ipynb" => FormatPresentation {
            tag: "IPYNB",
            discipline: "Notebooks",
            display_name: "Jupyter Notebook",
            color: COLOR_NOTEBOOKS,
        },

        // Diffs
        "diff" => FormatPresentation {
            tag: "DIFF",
            discipline: "Diffs",
            display_name: "Unified Diff",
            color: COLOR_DIFFS,
        },

        // Diagrams
        "dot" => FormatPresentation {
            tag: "DOT",
            discipline: "Diagrams",
            display_name: "Graphviz DOT",
            color: COLOR_DIAGRAMS,
        },
        "mermaid" => FormatPresentation {
            tag: "MMD",
            discipline: "Diagrams",
            display_name: "Mermaid Diagram",
            color: COLOR_DIAGRAMS,
        },
        "plantuml" => FormatPresentation {
            tag: "UML",
            discipline: "Diagrams",
            display_name: "PlantUML Diagram",
            color: COLOR_DIAGRAMS,
        },
        "d2" => FormatPresentation {
            tag: "D2",
            discipline: "Diagrams",
            display_name: "D2 Diagram",
            color: COLOR_DIAGRAMS,
        },

        // Code
        "py" => FormatPresentation {
            tag: "PY",
            discipline: "Code",
            display_name: "Python",
            color: COLOR_CODE,
        },
        "rs" => FormatPresentation {
            tag: "RS",
            discipline: "Code",
            display_name: "Rust",
            color: COLOR_CODE,
        },
        "c" => FormatPresentation {
            tag: "C",
            discipline: "Code",
            display_name: "C Source",
            color: COLOR_CODE,
        },
        "h" => FormatPresentation {
            tag: "H",
            discipline: "Code",
            display_name: "C/C++ Header",
            color: COLOR_CODE,
        },
        "cpp" => FormatPresentation {
            tag: "C++",
            discipline: "Code",
            display_name: "C++ Source",
            color: COLOR_CODE,
        },
        "js" => FormatPresentation {
            tag: "JS",
            discipline: "Code",
            display_name: "JavaScript",
            color: COLOR_CODE,
        },
        "ts" => FormatPresentation {
            tag: "TS",
            discipline: "Code",
            display_name: "TypeScript",
            color: COLOR_CODE,
        },
        "sh" => FormatPresentation {
            tag: "SH",
            discipline: "Code",
            display_name: "Shell Script",
            color: COLOR_CODE,
        },
        "sql" => FormatPresentation {
            tag: "SQL",
            discipline: "Code",
            display_name: "SQL Script",
            color: COLOR_CODE,
        },
        "makefile" => FormatPresentation {
            tag: "MAKE",
            discipline: "Code",
            display_name: "Makefile",
            color: COLOR_CODE,
        },
        "dockerfile" => FormatPresentation {
            tag: "DOCK",
            discipline: "Code",
            display_name: "Dockerfile",
            color: COLOR_CODE,
        },
        "gitignore" => FormatPresentation {
            tag: "GIT",
            discipline: "Code",
            display_name: "Git Config",
            color: COLOR_CODE,
        },
        "wat" => FormatPresentation {
            tag: "WAT",
            discipline: "Code",
            display_name: "WebAssembly Text",
            color: COLOR_CODE,
        },
        "go" | "java" | "kt" | "rb" | "lua" | "pl" | "awk" | "r" | "css" | "cmake" | "asm"
        | "ld" | "ps1" | "zig" | "swift" | "cs" | "php" | "dart" | "ex" | "hs" | "scala"
        | "jl" => FormatPresentation {
            tag: "CODE",
            discipline: "Code",
            display_name: "Source Code",
            color: COLOR_CODE,
        },

        // Data
        "json" => FormatPresentation {
            tag: "JSON",
            discipline: "Data",
            display_name: "JSON",
            color: COLOR_DATA,
        },
        "jsonl" => FormatPresentation {
            tag: "JSONL",
            discipline: "Data",
            display_name: "JSON Lines",
            color: COLOR_DATA,
        },
        "csv" => FormatPresentation {
            tag: "CSV",
            discipline: "Data",
            display_name: "CSV Table",
            color: COLOR_DATA,
        },
        "tsv" => FormatPresentation {
            tag: "TSV",
            discipline: "Data",
            display_name: "TSV Table",
            color: COLOR_DATA,
        },
        "yaml" => FormatPresentation {
            tag: "YAML",
            discipline: "Data",
            display_name: "YAML",
            color: COLOR_DATA,
        },
        "toml" => FormatPresentation {
            tag: "TOML",
            discipline: "Data",
            display_name: "TOML",
            color: COLOR_DATA,
        },
        "ini" => FormatPresentation {
            tag: "INI",
            discipline: "Data",
            display_name: "INI Config",
            color: COLOR_DATA,
        },
        "dotenv" => FormatPresentation {
            tag: "ENV",
            discipline: "Data",
            display_name: "Environment Config",
            color: COLOR_DATA,
        },
        "xml" => FormatPresentation {
            tag: "XML",
            discipline: "Data",
            display_name: "XML",
            color: COLOR_DATA,
        },
        "xlsx" | "xlsb" => FormatPresentation {
            tag: "XLSX",
            discipline: "Data",
            display_name: "Excel Workbook",
            color: COLOR_DATA,
        },
        "ods" => FormatPresentation {
            tag: "ODS",
            discipline: "Data",
            display_name: "OpenDocument Sheet",
            color: COLOR_DATA,
        },
        "parquet" => FormatPresentation {
            tag: "PARQ",
            discipline: "Data",
            display_name: "Apache Parquet",
            color: COLOR_DATA,
        },
        "hdf5" => FormatPresentation {
            tag: "HDF5",
            discipline: "Data",
            display_name: "HDF5 Dataset",
            color: COLOR_DATA,
        },
        "sha256" => FormatPresentation {
            tag: "HASH",
            discipline: "Data",
            display_name: "Checksum File",
            color: COLOR_DATA,
        },

        // Databases
        "sqlite" => FormatPresentation {
            tag: "DB",
            discipline: "Databases",
            display_name: "SQLite Database",
            color: COLOR_DATABASES,
        },

        // Docs
        "md" => FormatPresentation {
            tag: "MD",
            discipline: "Docs",
            display_name: "Markdown",
            color: COLOR_DOCS,
        },
        "html" => FormatPresentation {
            tag: "HTML",
            discipline: "Docs",
            display_name: "HTML Document",
            color: COLOR_DOCS,
        },
        "pdf" => FormatPresentation {
            tag: "PDF",
            discipline: "Docs",
            display_name: "PDF Document",
            color: COLOR_DOCS,
        },
        "docx" => FormatPresentation {
            tag: "DOCX",
            discipline: "Docs",
            display_name: "Word Document",
            color: COLOR_DOCS,
        },
        "pptx" => FormatPresentation {
            tag: "PPTX",
            discipline: "Docs",
            display_name: "Presentation Deck",
            color: COLOR_DOCS,
        },
        "odt" => FormatPresentation {
            tag: "ODT",
            discipline: "Docs",
            display_name: "OpenDocument Text",
            color: COLOR_DOCS,
        },
        "odp" => FormatPresentation {
            tag: "ODP",
            discipline: "Docs",
            display_name: "OpenDocument Slides",
            color: COLOR_DOCS,
        },
        "rtf" => FormatPresentation {
            tag: "RTF",
            discipline: "Docs",
            display_name: "Rich Text Document",
            color: COLOR_DOCS,
        },
        "epub" => FormatPresentation {
            tag: "EPUB",
            discipline: "Docs",
            display_name: "EPUB Book",
            color: COLOR_DOCS,
        },
        "rst" => FormatPresentation {
            tag: "RST",
            discipline: "Docs",
            display_name: "reStructuredText",
            color: COLOR_DOCS,
        },
        "tex" => FormatPresentation {
            tag: "TEX",
            discipline: "Docs",
            display_name: "LaTeX Document",
            color: COLOR_DOCS,
        },
        "license" => FormatPresentation {
            tag: "LIC",
            discipline: "Docs",
            display_name: "License",
            color: COLOR_DOCS,
        },
        "readme" => FormatPresentation {
            tag: "DOC",
            discipline: "Docs",
            display_name: "README",
            color: COLOR_DOCS,
        },
        "txt" => FormatPresentation {
            tag: "TXT",
            discipline: "Docs",
            display_name: "Plain Text",
            color: COLOR_DOCS,
        },

        // Logs
        "log" => FormatPresentation {
            tag: "LOG",
            discipline: "Logs",
            display_name: "Log File",
            color: COLOR_LOGS,
        },

        // Media
        "svg" => FormatPresentation {
            tag: "SVG",
            discipline: "Media",
            display_name: "SVG Vector",
            color: COLOR_MEDIA,
        },
        "png" => FormatPresentation {
            tag: "PNG",
            discipline: "Media",
            display_name: "PNG Image",
            color: COLOR_MEDIA,
        },
        "jpeg" => FormatPresentation {
            tag: "JPG",
            discipline: "Media",
            display_name: "JPEG Image",
            color: COLOR_MEDIA,
        },
        "gif" => FormatPresentation {
            tag: "GIF",
            discipline: "Media",
            display_name: "GIF Image",
            color: COLOR_MEDIA,
        },
        "webp" => FormatPresentation {
            tag: "WEBP",
            discipline: "Media",
            display_name: "WebP Image",
            color: COLOR_MEDIA,
        },
        "tiff" => FormatPresentation {
            tag: "TIFF",
            discipline: "Media",
            display_name: "TIFF Image",
            color: COLOR_MEDIA,
        },
        "bmp" => FormatPresentation {
            tag: "BMP",
            discipline: "Media",
            display_name: "BMP Image",
            color: COLOR_MEDIA,
        },
        "ico" => FormatPresentation {
            tag: "ICO",
            discipline: "Media",
            display_name: "Icon Image",
            color: COLOR_MEDIA,
        },
        "qoi" => FormatPresentation {
            tag: "QOI",
            discipline: "Media",
            display_name: "QOI Image",
            color: COLOR_MEDIA,
        },
        "psd" => FormatPresentation {
            tag: "PSD",
            discipline: "Media",
            display_name: "Photoshop Document",
            color: COLOR_MEDIA,
        },
        "dds" => FormatPresentation {
            tag: "DDS",
            discipline: "Media",
            display_name: "DirectDraw Surface",
            color: COLOR_MEDIA,
        },
        "hdr" => FormatPresentation {
            tag: "HDR",
            discipline: "Media",
            display_name: "Radiance HDR Image",
            color: COLOR_MEDIA,
        },
        "ff" => FormatPresentation {
            tag: "FF",
            discipline: "Media",
            display_name: "Farbfeld Image",
            color: COLOR_MEDIA,
        },
        "avif" => FormatPresentation {
            tag: "AVIF",
            discipline: "Media",
            display_name: "AVIF Image",
            color: COLOR_MEDIA,
        },
        "heic" => FormatPresentation {
            tag: "HEIC",
            discipline: "Media",
            display_name: "HEIC Image",
            color: COLOR_MEDIA,
        },
        "image" => FormatPresentation {
            tag: "IMG",
            discipline: "Media",
            display_name: "Raster Image",
            color: COLOR_MEDIA,
        },
        "wav" => FormatPresentation {
            tag: "WAV",
            discipline: "Media",
            display_name: "WAV Audio",
            color: COLOR_MEDIA,
        },
        "mp3" => FormatPresentation {
            tag: "MP3",
            discipline: "Media",
            display_name: "MP3 Audio",
            color: COLOR_MEDIA,
        },
        "ogg" => FormatPresentation {
            tag: "OGG",
            discipline: "Media",
            display_name: "Ogg Audio",
            color: COLOR_MEDIA,
        },
        "opus" => FormatPresentation {
            tag: "OPUS",
            discipline: "Media",
            display_name: "Opus Audio",
            color: COLOR_MEDIA,
        },
        "flac" => FormatPresentation {
            tag: "FLAC",
            discipline: "Media",
            display_name: "FLAC Audio",
            color: COLOR_MEDIA,
        },
        "m4a" => FormatPresentation {
            tag: "M4A",
            discipline: "Media",
            display_name: "MPEG-4 Audio",
            color: COLOR_MEDIA,
        },
        "aac" => FormatPresentation {
            tag: "AAC",
            discipline: "Media",
            display_name: "AAC Audio",
            color: COLOR_MEDIA,
        },
        "mid" => FormatPresentation {
            tag: "MIDI",
            discipline: "Media",
            display_name: "MIDI Sequence",
            color: COLOR_MEDIA,
        },
        "mp4" => FormatPresentation {
            tag: "MP4",
            discipline: "Media",
            display_name: "MP4 Video",
            color: COLOR_MEDIA,
        },
        "m4v" => FormatPresentation {
            tag: "M4V",
            discipline: "Media",
            display_name: "M4V Video",
            color: COLOR_MEDIA,
        },
        "mkv" => FormatPresentation {
            tag: "MKV",
            discipline: "Media",
            display_name: "Matroska Video",
            color: COLOR_MEDIA,
        },
        "webm" => FormatPresentation {
            tag: "WEBM",
            discipline: "Media",
            display_name: "WebM Video",
            color: COLOR_MEDIA,
        },
        "mov" => FormatPresentation {
            tag: "MOV",
            discipline: "Media",
            display_name: "QuickTime Video",
            color: COLOR_MEDIA,
        },
        "avi" => FormatPresentation {
            tag: "AVI",
            discipline: "Media",
            display_name: "AVI Video",
            color: COLOR_MEDIA,
        },
        "video" => FormatPresentation {
            tag: "VID",
            discipline: "Media",
            display_name: "Video Clip",
            color: COLOR_MEDIA,
        },
        "otf" | "ttf" | "ttc" | "woff" | "woff2" => FormatPresentation {
            tag: "FONT",
            discipline: "Media",
            display_name: "Font Specimen",
            color: COLOR_MEDIA,
        },

        // Archives
        "zip" => FormatPresentation {
            tag: "ZIP",
            discipline: "Archives",
            display_name: "ZIP Archive",
            color: COLOR_ARCHIVES,
        },
        "tar" => FormatPresentation {
            tag: "TAR",
            discipline: "Archives",
            display_name: "TAR Archive",
            color: COLOR_ARCHIVES,
        },
        "gz" => FormatPresentation {
            tag: "GZIP",
            discipline: "Archives",
            display_name: "Gzip Archive",
            color: COLOR_ARCHIVES,
        },
        "bz2" => FormatPresentation {
            tag: "BZ2",
            discipline: "Archives",
            display_name: "Bzip2 Archive",
            color: COLOR_ARCHIVES,
        },
        "xz" => FormatPresentation {
            tag: "XZ",
            discipline: "Archives",
            display_name: "XZ Archive",
            color: COLOR_ARCHIVES,
        },
        "zst" => FormatPresentation {
            tag: "ZSTD",
            discipline: "Archives",
            display_name: "Zstandard Archive",
            color: COLOR_ARCHIVES,
        },
        "7z" => FormatPresentation {
            tag: "7Z",
            discipline: "Archives",
            display_name: "7-Zip Archive",
            color: COLOR_ARCHIVES,
        },
        "rar" => FormatPresentation {
            tag: "RAR",
            discipline: "Archives",
            display_name: "RAR Archive",
            color: COLOR_ARCHIVES,
        },
        "whl" => FormatPresentation {
            tag: "WHL",
            discipline: "Archives",
            display_name: "Python Wheel",
            color: COLOR_ARCHIVES,
        },
        "jar" => FormatPresentation {
            tag: "JAR",
            discipline: "Archives",
            display_name: "Java Archive",
            color: COLOR_ARCHIVES,
        },
        "archive" => FormatPresentation {
            tag: "ARC",
            discipline: "Archives",
            display_name: "Archive Package",
            color: COLOR_ARCHIVES,
        },

        // Binary
        "wasm" => FormatPresentation {
            tag: "WASM",
            discipline: "Binary",
            display_name: "WebAssembly Module",
            color: COLOR_BINARY,
        },
        _ => FormatPresentation {
            tag: "BIN",
            discipline: "Binary",
            display_name: "Binary Data",
            color: COLOR_BINARY,
        },
    }
}
