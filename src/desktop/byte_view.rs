use super::{design, input, theme};
use eframe::egui::{self, Color32, FontId, Pos2, Rect, RichText, Stroke, Ui};
use std::{
    collections::HashMap,
    fmt::Write,
    fs::File,
    sync::{Arc, Mutex},
};

const PAGE_BYTES: u64 = 4096;
const WINDOW_4K: usize = 4096;
const WINDOW_16K: usize = 16 * 1024;
const MAX_SEARCH_MATCHES: usize = 4096;
const HEX_ROW_CACHE_CAP: usize = 256;

#[derive(Clone, PartialEq, Eq)]
struct SearchCacheKey {
    search_query: String,
    search_hex: bool,
    window_offset: u64,
    window_size: usize,
}

#[derive(Clone, Default)]
struct SearchCache {
    key: Option<SearchCacheKey>,
    matches: Arc<Vec<usize>>,
    match_len: usize,
    valid: bool,
    capped: bool,
    rev: u64,
}

impl SearchCache {
    fn matches_key(
        &self,
        search_query: &str,
        search_hex: bool,
        window_offset: u64,
        window_size: usize,
    ) -> bool {
        self.key.as_ref().is_some_and(|k| {
            k.search_query == search_query
                && k.search_hex == search_hex
                && k.window_offset == window_offset
                && k.window_size == window_size
        })
    }

    fn ensure(
        &mut self,
        slice: &[u8],
        search_query: &str,
        search_hex: bool,
        window_offset: u64,
    ) {
        let window_size = slice.len();
        if self.matches_key(search_query, search_hex, window_offset, window_size) {
            return;
        }
        let (hits, match_len, valid, capped) = find_matches(slice, search_query, search_hex);
        self.matches = Arc::new(hits);
        self.match_len = match_len;
        self.valid = valid;
        self.capped = capped;
        self.rev = self.rev.wrapping_add(1);
        self.key = Some(SearchCacheKey {
            search_query: search_query.to_owned(),
            search_hex,
            window_offset,
            window_size,
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct HexRowGalleyKey {
    row_addr: u64,
    dark: bool,
    selected_byte: Option<u8>,
    search_rev: u64,
}

#[derive(Default)]
struct HexRowGalleyCache {
    epoch: u64,
    tick: u64,
    entries: HashMap<HexRowGalleyKey, (u64, u8, Arc<egui::Galley>)>,
}

impl HexRowGalleyCache {
    fn sync_epoch(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.entries.clear();
            self.tick = 0;
            self.epoch = epoch;
        }
    }

    fn get(&mut self, key: HexRowGalleyKey, chunk_len: u8) -> Option<Arc<egui::Galley>> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some((last, len, galley)) = self.entries.get_mut(&key) {
            if *len == chunk_len {
                *last = tick;
                return Some(Arc::clone(galley));
            }
        }
        None
    }

    fn insert(&mut self, key: HexRowGalleyKey, chunk_len: u8, galley: Arc<egui::Galley>) {
        if self.entries.len() >= HEX_ROW_CACHE_CAP && !self.entries.contains_key(&key) {
            let mut ticks: Vec<u64> = self.entries.values().map(|(t, _, _)| *t).collect();
            let evict_n = HEX_ROW_CACHE_CAP / 4;
            let (_, nth, _) = ticks.select_nth_unstable(evict_n);
            let cutoff = *nth;
            self.entries.retain(|_, (t, _, _)| *t > cutoff);
            if self.entries.len() >= HEX_ROW_CACHE_CAP {
                self.entries.clear();
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.entries.insert(key, (self.tick, chunk_len, galley));
    }
}

type FooterGalleyKey = (u64, u64, bool, u64);

#[derive(Clone)]
struct ByteUiState {
    file_key: (u64, u64, u64),
    window_16k: bool,
    selected: Option<u64>,
    pending_target: Option<u64>,
    scroll_to_row: Option<usize>,
    goto_input: String,
    goto_error: Option<String>,
    search_query: String,
    search_hex: bool,
    match_index: usize,
    search_cache: SearchCache,
    row_galleys: Arc<Mutex<HexRowGalleyCache>>,
    footer_galley: FooterGalleyCache,
}

type FooterGalleyCache = Arc<Mutex<Option<(FooterGalleyKey, Arc<egui::Galley>)>>>;

impl ByteUiState {
    fn new(file_key: (u64, u64, u64)) -> Self {
        Self {
            file_key,
            window_16k: false,
            selected: Some(0),
            pending_target: None,
            scroll_to_row: None,
            goto_input: String::new(),
            goto_error: None,
            search_query: String::new(),
            search_hex: false,
            match_index: 0,
            search_cache: SearchCache::default(),
            row_galleys: Arc::new(Mutex::new(HexRowGalleyCache::default())),
            footer_galley: Arc::new(Mutex::new(None)),
        }
    }
}

struct ByteWindow {
    length: u64,
    file_key: (u64, u64, u64),
    index: u64,
    bytes: Vec<u8>,
    len_4k: usize,
    len_16k: usize,
    text_4k: String,
    text_16k: String,
}

pub(super) struct Page {
    pub file: Arc<File>,
    pub prefer_text: bool,
    window: ByteWindow,
}

fn parse_offset(input: &str) -> Option<u64> {
    let s = input.trim().trim_start_matches('+').replace('_', "");
    if s.is_empty() {
        return None;
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else if let Some(hex) = s.strip_suffix('h').or_else(|| s.strip_suffix('H')) {
        u64::from_str_radix(hex, 16).ok()
    } else if s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<u64>().ok()
    } else if s.bytes().all(|b| b.is_ascii_hexdigit()) {
        u64::from_str_radix(&s, 16).ok()
    } else {
        None
    }
}

fn parse_hex_needle(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = trimmed.replace([',', ':'], " ");
    let tokens: Vec<&str> = cleaned.split_ascii_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    for token in tokens {
        let hex = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
            .unwrap_or(token);
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        if hex.len() == 1 {
            out.push(u8::from_str_radix(hex, 16).ok()?);
        } else if hex.len() % 2 == 0 {
            for pair in hex.as_bytes().chunks_exact(2) {
                let s = std::str::from_utf8(pair).ok()?;
                out.push(u8::from_str_radix(s, 16).ok()?);
            }
        } else {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

fn find_matches(slice: &[u8], query: &str, hex_mode: bool) -> (Vec<usize>, usize, bool, bool) {
    if query.trim().is_empty() || slice.is_empty() {
        return (Vec::new(), 0, true, false);
    }
    let mut hits = Vec::new();
    let mut capped = false;
    if hex_mode {
        let Some(needle) = parse_hex_needle(query) else {
            return (Vec::new(), 0, false, false);
        };
        let nlen = needle.len();
        if nlen > 0 && nlen <= slice.len() {
            for (pos, win) in slice.windows(nlen).enumerate() {
                if win == needle.as_slice() {
                    if hits.len() >= MAX_SEARCH_MATCHES {
                        capped = true;
                        break;
                    }
                    hits.push(pos);
                }
            }
        }
        (hits, nlen, true, capped)
    } else {
        let needle = query.as_bytes();
        let nlen = needle.len();
        if nlen > 0 && nlen <= slice.len() {
            for (pos, win) in slice.windows(nlen).enumerate() {
                if win.eq_ignore_ascii_case(needle) {
                    if hits.len() >= MAX_SEARCH_MATCHES {
                        capped = true;
                        break;
                    }
                    hits.push(pos);
                }
            }
        }
        (hits, nlen, true, capped)
    }
}

fn format_f32_clean(val: f32) -> String {
    if val.is_nan() {
        "NaN".into()
    } else if val.is_infinite() {
        if val.is_sign_positive() {
            "+inf".into()
        } else {
            "-inf".into()
        }
    } else if val == 0.0_f32 {
        "0".into()
    } else if val.abs() >= 1e6_f32 || val.abs() < 1e-4_f32 {
        format!("{val:.4e}")
    } else {
        let s = format!("{val:.5}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

fn decode_utf8_preview(tail: &[u8]) -> (String, String) {
    let max_len = tail.len().min(4);
    for len in 1..=max_len {
        if let Ok(s) = std::str::from_utf8(&tail[..len]) {
            if let Some(ch) = s.chars().next() {
                let compact = match ch {
                    '\0' => "NUL".to_owned(),
                    '\t' => "TAB".to_owned(),
                    '\n' => "LF".to_owned(),
                    '\r' => "CR".to_owned(),
                    '\x1b' => "ESC".to_owned(),
                    '\x7f' => "DEL".to_owned(),
                    c if c.is_control() => format!("U+{:04X}", c as u32),
                    c => format!("'{c}'"),
                };
                let verbose = format!(
                    "{compact} (U+{:04X}, {} byte{})",
                    ch as u32,
                    len,
                    if len == 1 { "" } else { "s" }
                );
                return (compact, verbose);
            }
        }
    }
    ("—".to_owned(), "Not a valid UTF-8 sequence start".to_owned())
}

fn compact_tab(ui: &mut Ui, active: bool, label: &str, p: theme::Palette) -> egui::Response {
    let fill = if active {
        p.selection
    } else {
        Color32::TRANSPARENT
    };
    let fg = if active {
        p.ink_on(p.accent, fill)
    } else {
        p.muted
    };
    let rt = if active {
        design::semibold(label, 12.0_f32).color(fg)
    } else {
        design::medium(label, 12.0_f32).color(fg)
    };
    ui.add(
        egui::Button::new(rt)
            .small()
            .fill(fill)
            .stroke(if active {
                Stroke::new(0.75_f32, fg.gamma_multiply(0.45_f32))
            } else {
                Stroke::NONE
            })
            .frame_when_inactive(active)
            .corner_radius(4),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn format_hex_dump(base_offset: u64, slice: &[u8]) -> String {
    let mut out = String::with_capacity(slice.len().saturating_mul(4));
    for (row, chunk) in slice.chunks(16).enumerate() {
        let _ = write!(
            out,
            "{:08X}  ",
            base_offset.saturating_add(row.saturating_mul(16) as u64)
        );
        for i in 0..16 {
            if i == 8 {
                out.push(' ');
            }
            if let Some(&b) = chunk.get(i) {
                let _ = write!(out, "{b:02X} ");
            } else {
                out.push_str("   ");
            }
        }
        out.push_str(" |");
        for &b in chunk {
            out.push(if b == b' ' || b.is_ascii_graphic() {
                b as char
            } else {
                '.'
            });
        }
        out.push_str("|\n");
    }
    out
}

fn format_ascii_dump(slice: &[u8]) -> String {
    slice
        .iter()
        .map(|&b| {
            if b == b'\n' || b == b'\r' || b == b'\t' || b == b' ' || b.is_ascii_graphic() {
                b as char
            } else {
                '.'
            }
        })
        .collect()
}

impl Page {
    pub fn read(file: Arc<File>, index: u64) -> Result<Self, String> {
        let meta = file.metadata().map_err(|e| e.to_string())?;
        let length = meta.len();
        let file_key = ai_personas::platform::file_identity_key(&meta);
        let window = ByteWindow::from_file(&file, length, file_key, index)?;
        Ok(Self {
            file,
            prefer_text: false,
            window,
        })
    }

    pub fn ui(&self, ui: &mut Ui, text: &mut bool) -> Option<u64> {
        let state_id = ui.id().with("byte-inspector-state");
        let mut state = ui
            .data(|d| d.get_temp::<ByteUiState>(state_id))
            .filter(|s| s.file_key == self.window.file_key)
            .unwrap_or_else(|| ByteUiState::new(self.window.file_key));
        let requested_page = self.window.ui_with_state(ui, text, &mut state, false);
        ui.data_mut(|d| d.insert_temp(state_id, state));
        requested_page
    }
}

impl ByteWindow {
    fn from_parts(
        length: u64,
        file_key: (u64, u64, u64),
        index: u64,
        bytes: Vec<u8>,
        bom: &[u8],
    ) -> Self {
        let len_4k = bytes.len().min(WINDOW_4K);
        let len_16k = bytes.len().min(WINDOW_16K);
        let text_4k = page_text(&bytes, len_4k, index, bom);
        let text_16k = page_text(&bytes, len_16k, index, bom);
        Self {
            length,
            file_key,
            index,
            bytes,
            len_4k,
            len_16k,
            text_4k,
            text_16k,
        }
    }

    fn from_file(
        file: &File,
        length: u64,
        file_key: (u64, u64, u64),
        index: u64,
    ) -> Result<Self, String> {
        let index = index.min(length.saturating_sub(1) / PAGE_BYTES);
        let offset = index.saturating_mul(PAGE_BYTES);
        let bytes = input::read_at(file, offset, WINDOW_16K + 4)?;
        let head = input::read_at(file, 0, 4)?;
        let bom = &head[..head.len().min(4)];
        Ok(Self::from_parts(length, file_key, index, bytes, bom))
    }

    fn ui_with_state(
        &self,
        ui: &mut Ui,
        text: &mut bool,
        state: &mut ByteUiState,
        wrap_text: bool,
    ) -> Option<u64> {
        let p = theme::palette(ui);

        let active_len = (if state.window_16k {
            self.len_16k
        } else {
            self.len_4k
        })
        .min(self.bytes.len());
        let slice = &self.bytes[..active_len];
        let base_offset = self.index.saturating_mul(PAGE_BYTES);
        let window_end = base_offset.saturating_add(slice.len() as u64);
        let step_pages: u64 = if state.window_16k { 4 } else { 1 };
        let window_bytes: u64 = step_pages.saturating_mul(PAGE_BYTES);
        let max_page_index = self.length.saturating_sub(1) / PAGE_BYTES;
        let total_windows = self.length.div_ceil(window_bytes).max(1);
        let current_window = (self.index / step_pages)
            .saturating_add(1)
            .min(total_windows);

        let mut requested_page: Option<u64> = None;

        // Apply any deferred cross-page "Go to" target once its page arrives.
        if let Some(target) = state.pending_target {
            if target >= base_offset && target < window_end {
                state.pending_target = None;
                state.selected = Some(target);
                if let Some(local) = target
                    .checked_sub(base_offset)
                    .and_then(|d| usize::try_from(d).ok())
                {
                    state.scroll_to_row = Some(local / 16);
                }
            }
        }

        // Ensure selected byte defaults inside the active window when none is in range.
        if !slice.is_empty() {
            let in_window = state
                .selected
                .is_some_and(|off| off >= base_offset && off < window_end);
            if !in_window {
                state.selected = Some(base_offset);
            }
        } else {
            state.selected = None;
        }

        // Compute or reuse cached search matches inside the active window.
        state
            .search_cache
            .ensure(slice, &state.search_query, state.search_hex, base_offset);
        if !state.search_cache.matches.is_empty()
            && state.match_index >= state.search_cache.matches.len()
        {
            state.match_index = 0;
        }
        let show_window_size = self.length > PAGE_BYTES;
        let show_page_nav = show_window_size && total_windows > 1;

        // Single slim 28px frameless hairline bar:
        // [Hex | Text] · ([4K | 16K] · [◀ N/M ▶] when >4 KiB) · [0x… offset] · [Find… Hex/ASCII] · [Copy ▾]
        let avail_bar_w = ui.available_width().max(1.0_f32);
        let bar_resp = ui.scope(|ui| {
            ui.set_width(avail_bar_w);
            ui.spacing_mut().interact_size.y = 22.0_f32;
            ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 2.0_f32);
            ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 3.0_f32);

            let render_copy_menu = |ui: &mut Ui, selected: Option<u64>| {
                ui.menu_button(design::medium("Copy ▾", 12.0_f32).color(p.text), |ui| {
                    if ui
                        .button("Copy Hex dump")
                        .on_hover_text("Copy formatted hex dump of the current window")
                        .clicked()
                    {
                        ui.ctx().copy_text(format_hex_dump(base_offset, slice));
                        ui.close();
                    }
                    if ui
                        .button("Copy ASCII text")
                        .on_hover_text("Copy printable ASCII text of the current window")
                        .clicked()
                    {
                        ui.ctx().copy_text(format_ascii_dump(slice));
                        ui.close();
                    }
                    if let Some(sel) = selected {
                        ui.separator();
                        if ui
                            .button(format!("Copy offset (0x{sel:08X})"))
                            .clicked()
                        {
                            ui.ctx().copy_text(format!("0x{sel:08X}"));
                            ui.close();
                        }
                    }
                });
            };

            let render_left = |ui: &mut Ui,
                               text: &mut bool,
                               state: &mut ByteUiState,
                               requested_page: &mut Option<u64>| {
                if compact_tab(ui, !*text, "Hex", p).clicked() {
                    *text = false;
                }
                if compact_tab(ui, *text, "Text", p).clicked() {
                    *text = true;
                }

                if show_window_size {
                    ui.separator();
                    for (label, is_16k) in [("4K", false), ("16K", true)] {
                        let active = state.window_16k == is_16k;
                        let fill = if active {
                            p.plinth
                        } else {
                            Color32::TRANSPARENT
                        };
                        let fg = if active {
                            p.ink_on(p.accent, fill)
                        } else {
                            p.muted
                        };
                        let win_rt = if active {
                            design::mono_bold(label, 11.5_f32).color(fg)
                        } else {
                            RichText::new(label).monospace().size(11.5_f32).color(fg)
                        };
                        if ui
                            .add(
                                egui::Button::new(win_rt)
                                    .small()
                                    .fill(fill)
                                    .stroke(if active {
                                        Stroke::new(0.75_f32, p.hairline)
                                    } else {
                                        Stroke::NONE
                                    })
                                    .frame_when_inactive(active)
                                    .corner_radius(4),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Bytes displayed per page window (4 KiB / 16 KiB)")
                            .clicked()
                        {
                            state.window_16k = is_16k;
                        }
                    }
                }

                if show_page_nav {
                    ui.separator();
                    // Page navigation: [◀ N/M ▶]
                    let mut target_win = current_window;
                    if ui
                        .add_enabled(
                            self.index > 0,
                            egui::Button::new(RichText::new("◀").size(11.0_f32)).small(),
                        )
                        .on_hover_text("Previous page")
                        .clicked()
                    {
                        state.pending_target = None;
                        *requested_page = Some(self.index.saturating_sub(step_pages));
                    }
                    if ui
                        .add(egui::DragValue::new(&mut target_win).range(1..=total_windows))
                        .on_hover_text("Jump to page window")
                        .changed()
                    {
                        let next_idx = target_win
                            .saturating_sub(1)
                            .saturating_mul(step_pages)
                            .min(max_page_index);
                        if next_idx != self.index {
                            state.pending_target = None;
                            *requested_page = Some(next_idx);
                        }
                    }
                    ui.label(
                        RichText::new(format!("/{total_windows}"))
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted),
                    );
                    if ui
                        .add_enabled(
                            window_end < self.length,
                            egui::Button::new(RichText::new("▶").size(11.0_f32)).small(),
                        )
                        .on_hover_text("Next page")
                        .clicked()
                    {
                        let next_idx = self.index.saturating_add(step_pages).min(max_page_index);
                        if next_idx != self.index {
                            state.pending_target = None;
                            *requested_page = Some(next_idx);
                        }
                    }
                }

                ui.separator();

                // Compact 88px offset input (Enter submits; no separate Go: label or Go button)
                let goto_edit = ui
                    .add(
                        egui::TextEdit::singleline(&mut state.goto_input)
                            .hint_text("0x… offset")
                            .font(FontId::monospace(11.5_f32))
                            .desired_width(88.0_f32),
                    )
                    .on_hover_text("Jump to offset (hex 0x… or decimal) and press Enter");
                if goto_edit.changed() {
                    state.goto_error = None;
                }
                if goto_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    match parse_offset(&state.goto_input) {
                        Some(off) if self.length > 0 => {
                            let clamped = off.min(self.length.saturating_sub(1));
                            state.goto_error = None;
                            let target_idx = (clamped / PAGE_BYTES).min(max_page_index);
                            if clamped >= base_offset && clamped < window_end {
                                state.pending_target = None;
                                state.selected = Some(clamped);
                                if let Some(local) = clamped
                                    .checked_sub(base_offset)
                                    .and_then(|d| usize::try_from(d).ok())
                                {
                                    state.scroll_to_row = Some(local / 16);
                                }
                            } else {
                                state.pending_target = Some(clamped);
                                *requested_page = Some(target_idx);
                            }
                        }
                        Some(_) => {
                            state.goto_error = Some("Empty file".into());
                        }
                        None if state.goto_input.trim().is_empty() => {
                            state.goto_error = None;
                        }
                        None => {
                            state.goto_error = Some("Invalid offset".into());
                        }
                    }
                }
                if let Some(err) = &state.goto_error {
                    ui.label(design::mono_bold("!", 12.0_f32).color(p.ink(theme::ACCENT)))
                        .on_hover_text(err);
                }

                if !*text {
                    ui.separator();
                    let find_w = if avail_bar_w >= 820.0_f32 {
                        136.0_f32
                    } else {
                        108.0_f32
                    };
                    let find_edit = ui.add(
                        egui::TextEdit::singleline(&mut state.search_query)
                            .hint_text(if state.search_hex {
                                "Find hex…"
                            } else {
                                "Find…"
                            })
                            .font(FontId::monospace(11.5_f32))
                            .desired_width(find_w),
                    );
                    if !state.search_query.is_empty()
                        && ui
                            .add(
                                egui::Button::new(RichText::new("×").size(12.0_f32).color(p.muted))
                                    .small()
                                    .frame(false),
                            )
                            .on_hover_text("Clear search")
                            .clicked()
                    {
                        state.search_query.clear();
                        state.match_index = 0;
                    }
                    let mode_fill = if state.search_hex {
                        p.selection
                    } else {
                        p.plinth
                    };
                    let mode_fg = if state.search_hex {
                        p.ink_on(p.accent, mode_fill)
                    } else {
                        p.muted
                    };
                    let mode_rt = if state.search_hex {
                        design::mono_bold("Hex", 11.0_f32).color(mode_fg)
                    } else {
                        RichText::new("ASCII")
                            .monospace()
                            .size(11.0_f32)
                            .color(mode_fg)
                    };
                    if ui
                        .add(
                            egui::Button::new(mode_rt)
                                .small()
                                .fill(mode_fill)
                                .stroke(Stroke::new(0.75_f32, p.hairline))
                                .corner_radius(4),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Switch search mode between ASCII text and Hex bytes")
                        .clicked()
                    {
                        state.search_hex = !state.search_hex;
                        state.match_index = 0;
                    }
                    state.search_cache.ensure(
                        slice,
                        &state.search_query,
                        state.search_hex,
                        base_offset,
                    );
                    if !state.search_cache.matches.is_empty()
                        && state.match_index >= state.search_cache.matches.len()
                    {
                        state.match_index = 0;
                    }
                    let matches_ref = Arc::clone(&state.search_cache.matches);
                    let search_valid = state.search_cache.valid;
                    let search_capped = state.search_cache.capped;
                    if !state.search_query.trim().is_empty() {
                        if !search_valid {
                            ui.label(
                                design::mono_bold("!", 11.5_f32).color(p.ink(theme::ACCENT)),
                            )
                            .on_hover_text("Invalid hex byte pattern");
                        } else if matches_ref.is_empty() {
                            ui.label(
                                RichText::new("0")
                                    .monospace()
                                    .size(11.0_f32)
                                    .color(p.muted),
                            )
                            .on_hover_text("0 matches in current window");
                        } else {
                            let enter_find = find_edit.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            let prev_hit = ui
                                .add(egui::Button::new(RichText::new("◀").size(10.5_f32)).small())
                                .on_hover_text("Previous match")
                                .clicked();
                            let cap_note = if search_capped { "+" } else { "" };
                            ui.label(
                                design::mono_bold(
                                    format!(
                                        "{}/{}{cap_note}",
                                        state.match_index.saturating_add(1),
                                        matches_ref.len()
                                    ),
                                    11.0_f32,
                                )
                                .color(p.ink(p.amber)),
                            );
                            let next_hit = ui
                                .add(egui::Button::new(RichText::new("▶").size(10.5_f32)).small())
                                .on_hover_text("Next match (Enter)")
                                .clicked()
                                || enter_find;
                            if prev_hit {
                                state.match_index = state
                                    .match_index
                                    .checked_sub(1)
                                    .unwrap_or_else(|| matches_ref.len().saturating_sub(1));
                            } else if next_hit {
                                state.match_index =
                                    state.match_index.saturating_add(1) % matches_ref.len();
                            }
                            if prev_hit || next_hit || find_edit.changed() {
                                if let Some(&pos) = matches_ref.get(state.match_index) {
                                    state.pending_target = None;
                                    state.selected =
                                        Some(base_offset.saturating_add(pos as u64));
                                    state.scroll_to_row = Some(pos / 16);
                                }
                            }
                        }
                    }
                }
            };

            let chrome_discount = if !show_window_size {
                180.0_f32
            } else if !show_page_nav {
                110.0_f32
            } else {
                0.0_f32
            };
            let single_row_min_w = (if *text {
                470.0_f32
            } else if !state.search_query.trim().is_empty() {
                720.0_f32
            } else {
                640.0_f32
            } - chrome_discount)
                .max(280.0_f32);
            if avail_bar_w >= single_row_min_w {
                let selected_snapshot = state.selected;
                egui::Sides::new()
                    .height(24.0_f32)
                    .spacing(6.0_f32)
                    .shrink_left()
                    .show(
                        ui,
                        |ui| {
                            render_left(ui, text, &mut *state, &mut requested_page);
                        },
                        |ui| {
                            render_copy_menu(ui, selected_snapshot);
                        },
                    );
            } else {
                ui.horizontal_wrapped(|ui| {
                    render_left(ui, text, &mut *state, &mut requested_page);
                    ui.separator();
                    render_copy_menu(ui, state.selected);
                });
            }
        });
        let bar_rect = bar_resp.response.rect;
        ui.painter().hline(
            bar_rect.x_range(),
            bar_rect.bottom() + 2.0_f32,
            Stroke::new(1.0_f32, p.hairline),
        );
        ui.add_space(4.0_f32);

        // Recompute slice in case the 4K/16K toggle changed inside the toolbar, and ensure cache sync.
        let active_len = (if state.window_16k {
            self.len_16k
        } else {
            self.len_4k
        })
        .min(self.bytes.len());
        let slice = &self.bytes[..active_len];
        let window_end = base_offset.saturating_add(slice.len() as u64);
        state
            .search_cache
            .ensure(slice, &state.search_query, state.search_hex, base_offset);
        let matches = Arc::clone(&state.search_cache.matches);
        let match_len = state.search_cache.match_len;
        let search_rev = state.search_cache.rev;

        // Keyboard arrow nudging in Hex mode when not typing in an input.
        if !*text && !slice.is_empty() && !ui.ctx().wants_keyboard_input() {
            if let Some(sel) = state.selected {
                let last_idx = slice.len().saturating_sub(1);
                let local = usize::try_from(sel.saturating_sub(base_offset))
                    .unwrap_or(last_idx)
                    .min(last_idx);
                let mut next_local: Option<usize> = None;
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft)) {
                    next_local = Some(local.saturating_sub(1));
                } else if ui
                    .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight))
                {
                    next_local = Some(local.saturating_add(1).min(last_idx));
                } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp))
                {
                    next_local = Some(local.saturating_sub(16));
                } else if ui
                    .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown))
                {
                    next_local = Some(local.saturating_add(16).min(last_idx));
                }
                if let Some(nl) = next_local {
                    state.pending_target = None;
                    state.selected = Some(base_offset.saturating_add(nl as u64));
                    state.scroll_to_row = Some(nl / 16);
                }
            }
        }

        // Main content frame with integrated 24px single-line Data Inspector footer in Hex mode
        let show_inspector = !*text && !slice.is_empty();
        let footer_h = if show_inspector { 24.0_f32 } else { 0.0_f32 };
        let main_h = ui.available_height().clamp(160.0_f32, 1600.0_f32);
        let grid_h = (main_h - footer_h).max(110.0_f32);

        egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(8)
            .inner_margin(egui::Margin::symmetric(0, 0))
            .show(ui, |ui| {
                let frame_w = ui.available_width().max(1.0_f32);
                ui.set_min_width(frame_w);
                ui.set_min_height(main_h);
                ui.set_max_height(main_h);
                ui.spacing_mut().item_spacing.y = 0.0_f32;
                if slice.is_empty() {
                    ui.add_space(16.0_f32);
                    ui.horizontal(|ui| {
                        ui.add_space(16.0_f32);
                        ui.weak("Empty file");
                    });
                    return;
                }
                if *text {
                    let body = if state.window_16k {
                        &self.text_16k
                    } else {
                        &self.text_4k
                    };
                    if wrap_text {
                        egui::ScrollArea::vertical()
                            .id_salt(("bytes-text-wrap", self.index, state.window_16k))
                            .max_height(main_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                egui::Frame::new().inner_margin(12).show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(RichText::new(body).monospace())
                                            .wrap()
                                            .selectable(true),
                                    );
                                });
                            });
                    } else {
                        egui::ScrollArea::both()
                            .id_salt(("bytes-text", self.index, state.window_16k))
                            .max_height(main_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                egui::Frame::new().inner_margin(12).show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(RichText::new(body).monospace())
                                            .selectable(true),
                                    );
                                });
                            });
                    }
                } else {
                    ui.allocate_ui_with_layout(
                        egui::vec2(frame_w, grid_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            self.hex_grid(
                                ui,
                                slice,
                                base_offset,
                                grid_h,
                                &matches,
                                match_len,
                                search_rev,
                                &mut *state,
                            );
                        },
                    );
                    if show_inspector {
                        let inspected = state
                            .selected
                            .filter(|&off| off >= base_offset && off < window_end)
                            .unwrap_or(base_offset);
                        self.data_inspector_footer(
                            ui,
                            base_offset,
                            inspected,
                            frame_w,
                            footer_h,
                            &state.footer_galley,
                        );
                    }
                }
            });

        requested_page
    }

    #[allow(clippy::too_many_arguments)]
    fn hex_grid(
        &self,
        ui: &mut Ui,
        slice: &[u8],
        base_offset: u64,
        total_h: f32,
        matches: &[usize],
        match_len: usize,
        search_rev: u64,
        state: &mut ByteUiState,
    ) {
        let dark = ui.visuals().dark_mode;
        let galley_epoch = theme::galley_epoch(ui.ctx());
        let p = theme::palette(ui);
        let mono = FontId::monospace(12.5_f32);
        let mono_bold = FontId::new(12.5_f32, theme::font_mono_bold());
        let header_font = FontId::new(11.5_f32, theme::font_mono_bold());
        let char_w = ui.fonts_mut(|f| f.glyph_width(&mono, '0')).max(6.5_f32);

        let pad_x = 12.0_f32;
        let off_w = char_w * 9.0_f32;
        let sep_w = char_w * 1.4_f32;
        let hex_cell_w = char_w * 2.65_f32;
        let mid_gap = char_w * 0.95_f32;
        let asc_cell_w = char_w * 1.15_f32;

        let x_off = pad_x;
        let x_sep1 = x_off + off_w;
        let x_hex0 = x_sep1 + sep_w;
        let hex_col_x = |col: usize| -> f32 {
            x_hex0 + col as f32 * hex_cell_w + if col >= 8 { mid_gap } else { 0.0_f32 }
        };
        let x_sep2 = hex_col_x(15) + hex_cell_w + char_w * 0.6_f32;
        let x_asc0 = x_sep2 + sep_w;
        let asc_col_x = |col: usize| -> f32 { x_asc0 + col as f32 * asc_cell_w };
        let content_w = (asc_col_x(16) + pad_x).max(ui.available_width());

        let header_h = 26.0_f32;
        let row_h = 21.0_f32;
        let num_rows = slice.len().div_ceil(16);

        let printable_col = p.ink_on(Color32::from_rgb(56, 186, 152), p.panel);
        let ctrl_col = p.ink_on(Color32::from_rgb(224, 154, 86), p.panel);
        let high_col = p.ink_on(Color32::from_rgb(138, 166, 232), p.panel);
        let match_fill = p.amber.gamma_multiply(0.28_f32);
        let hover_fill = p.hover;
        let row_galleys = Arc::clone(&state.row_galleys);

        // Build fast lookup for whether a byte index lies in a search match.
        let is_in_match = |byte_idx: usize| -> bool {
            if match_len == 0 {
                return false;
            }
            let p_idx = matches.partition_point(|&start| start <= byte_idx);
            p_idx
                .checked_sub(1)
                .and_then(|i| matches.get(i))
                .is_some_and(|&start| byte_idx < start.saturating_add(match_len))
        };

        egui::ScrollArea::horizontal()
            .id_salt(("bytes-hex-h", self.index))
            .max_height(total_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0_f32;

                // Sticky column header
                let (hrect, _) =
                    ui.allocate_exact_size(egui::vec2(content_w, header_h), egui::Sense::hover());
                let hp = ui.painter().with_clip_rect(hrect);
                hp.rect_filled(
                    hrect,
                    egui::CornerRadius {
                        nw: 8,
                        ne: 8,
                        sw: 0,
                        se: 0,
                    },
                    p.header,
                );
                hp.hline(hrect.x_range(), hrect.bottom(), Stroke::new(1.0_f32, p.border));
                let hy = hrect.center().y;
                hp.text(
                    Pos2::new(hrect.left() + x_off, hy),
                    egui::Align2::LEFT_CENTER,
                    "Offset",
                    header_font.clone(),
                    p.muted,
                );
                hp.vline(
                    hrect.left() + x_sep1 + sep_w * 0.35_f32,
                    hrect.y_range(),
                    Stroke::new(0.75_f32, p.hairline),
                );
                for col in 0..16 {
                    let cx = hrect.left() + hex_col_x(col) + hex_cell_w * 0.42_f32;
                    hp.text(
                        Pos2::new(cx, hy),
                        egui::Align2::CENTER_CENTER,
                        format!("{col:02X}"),
                        header_font.clone(),
                        if col % 4 == 0 { p.text } else { p.muted },
                    );
                }
                hp.vline(
                    hrect.left() + x_sep2 + sep_w * 0.35_f32,
                    hrect.y_range(),
                    Stroke::new(0.75_f32, p.hairline),
                );
                hp.text(
                    Pos2::new(hrect.left() + x_asc0, hy),
                    egui::Align2::LEFT_CENTER,
                    "ASCII",
                    header_font,
                    p.muted,
                );

                // Virtualized rows
                let body_h = ui
                    .available_height()
                    .min(total_h - header_h)
                    .max(80.0_f32);
                let mut vscroll = egui::ScrollArea::vertical()
                    .id_salt(("bytes-hex-v", self.index, state.window_16k))
                    .max_height(body_h)
                    .auto_shrink([false, false]);
                if let Some(target_row) = state.scroll_to_row.take() {
                    let row_stride = row_h + ui.spacing().item_spacing.y;
                    vscroll = vscroll
                        .vertical_scroll_offset(target_row.saturating_sub(2) as f32 * row_stride);
                }

                vscroll.show_rows(ui, row_h, num_rows, |ui, row_range| {
                    let mut row_cache_guard = row_galleys.lock().ok();
                    if let Some(cache) = row_cache_guard.as_deref_mut() {
                        cache.sync_epoch(galley_epoch);
                    }
                    let dim_byte_col = p.muted_subtle();
                    let sel_ink = p.ink_on(p.accent, p.selection);
                    const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";

                    for row in row_range {
                        let start = row.saturating_mul(16);
                        if start >= slice.len() {
                            break;
                        }
                        let end = start.saturating_add(16).min(slice.len());
                        let chunk = &slice[start..end];
                        let row_abs = base_offset.saturating_add(start as u64);

                        let (rrect, resp) = ui.allocate_exact_size(
                            egui::vec2(content_w, row_h),
                            egui::Sense::click(),
                        );

                        // Hit-test pointer against both Hex and ASCII columns for zero-lag sync!
                        let hit_col = |pos: Pos2| -> Option<usize> {
                            let rx = pos.x - rrect.left();
                            for col in 0..chunk.len() {
                                let hx = hex_col_x(col);
                                if rx >= hx - 1.0_f32 && rx <= hx + hex_cell_w {
                                    return Some(col);
                                }
                                let ax = asc_col_x(col);
                                if rx >= ax && rx <= ax + asc_cell_w {
                                    return Some(col);
                                }
                            }
                            None
                        };

                        let hovered_col = resp.hover_pos().and_then(hit_col);
                        if resp.clicked() {
                            if let Some(col) = resp.interact_pointer_pos().and_then(hit_col) {
                                state.pending_target = None;
                                state.selected = Some(row_abs.saturating_add(col as u64));
                            }
                        }

                        let selected_col = state.selected.and_then(|sel| {
                            sel.checked_sub(row_abs)
                                .and_then(|delta| usize::try_from(delta).ok())
                                .filter(|&col| col < chunk.len())
                        });

                        let rp = ui.painter().with_clip_rect(rrect);
                        let row_bg = if selected_col.is_some() {
                            p.panel.lerp_to_gamma(p.selection, 0.24_f32)
                        } else if row % 2 == 1 {
                            p.field
                        } else {
                            p.panel
                        };
                        rp.rect_filled(rrect, 0.0_f32, row_bg);

                        // Vertical column dividers
                        rp.vline(
                            rrect.left() + x_sep1 + sep_w * 0.35_f32,
                            rrect.y_range(),
                            Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.75_f32)),
                        );
                        rp.vline(
                            rrect.left() + x_sep2 + sep_w * 0.35_f32,
                            rrect.y_range(),
                            Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.75_f32)),
                        );

                        // Cell highlight backgrounds (search matches, hover, selection)
                        for col in 0..chunk.len() {
                            let local_idx = start.saturating_add(col);
                            let is_sel = selected_col == Some(col);
                            let is_hov = hovered_col == Some(col);
                            let is_hit = is_in_match(local_idx);
                            if !(is_hit || is_hov || is_sel) {
                                continue;
                            }
                            let hx = rrect.left() + hex_col_x(col);
                            let hcell = Rect::from_min_max(
                                Pos2::new(hx - 1.5_f32, rrect.top() + 1.5_f32),
                                Pos2::new(hx + hex_cell_w - 2.0_f32, rrect.bottom() - 1.5_f32),
                            );
                            let ax = rrect.left() + asc_col_x(col);
                            let acell = Rect::from_min_max(
                                Pos2::new(ax, rrect.top() + 1.5_f32),
                                Pos2::new(ax + asc_cell_w, rrect.bottom() - 1.5_f32),
                            );
                            if is_hit {
                                rp.rect_filled(hcell, 3.0_f32, match_fill);
                                rp.rect_filled(acell, 2.0_f32, match_fill);
                            }
                            if is_hov && !is_sel {
                                rp.rect_filled(hcell, 3.0_f32, hover_fill);
                                rp.rect_filled(acell, 2.0_f32, hover_fill);
                            }
                            if is_sel {
                                rp.rect_filled(hcell, 3.0_f32, p.selection);
                                rp.rect_stroke(
                                    hcell,
                                    3.0_f32,
                                    Stroke::new(1.0_f32, p.accent),
                                    egui::StrokeKind::Inside,
                                );
                                rp.rect_filled(acell, 2.0_f32, p.selection);
                                rp.rect_stroke(
                                    acell,
                                    2.0_f32,
                                    Stroke::new(1.0_f32, p.accent),
                                    egui::StrokeKind::Inside,
                                );
                            }
                        }

                        let row_key = HexRowGalleyKey {
                            row_addr: row_abs,
                            dark,
                            selected_byte: selected_col.map(|c| c as u8),
                            search_rev,
                        };
                        let chunk_len_u8 = chunk.len() as u8;
                        let cached = row_cache_guard
                            .as_deref_mut()
                            .and_then(|cache| cache.get(row_key, chunk_len_u8));
                        let galley = match cached {
                            Some(g) => g,
                            None => {
                                let mut row_job = egui::text::LayoutJob::default();
                                row_job.wrap.max_width = f32::INFINITY;

                                let off_color = if selected_col.is_some() {
                                    p.ink_on(p.accent, row_bg)
                                } else {
                                    p.muted
                                };
                                let off_str = format!("{row_abs:08X}");
                                row_job.append(
                                    &off_str,
                                    0.0_f32,
                                    egui::TextFormat::simple(
                                        if selected_col.is_some() {
                                            mono_bold.clone()
                                        } else {
                                            mono.clone()
                                        },
                                        off_color,
                                    ),
                                );
                                let mut cur_x = x_off + 8.0_f32 * char_w;
                                let ctrl_asc_col = p.ink_on(ctrl_col, row_bg);
                                let mut asc_entries: [(char, Color32); 16] = [('·', p.muted); 16];

                                for (col, &byte) in chunk.iter().enumerate() {
                                    let is_sel = selected_col == Some(col);
                                    let (hex_color, asc_color, asc_ch) = if byte == 0 {
                                        (dim_byte_col, dim_byte_col, '·')
                                    } else if byte == b' ' || byte.is_ascii_graphic() {
                                        (p.text, printable_col, byte as char)
                                    } else if byte < 0x20 || byte == 0x7F {
                                        (ctrl_col, ctrl_asc_col, '·')
                                    } else {
                                        (high_col, dim_byte_col, '·')
                                    };

                                    let hex_buf = [
                                        HEX_DIGITS[(byte >> 4) as usize],
                                        HEX_DIGITS[(byte & 0x0f) as usize],
                                    ];
                                    let hex_str = std::str::from_utf8(&hex_buf).unwrap_or("00");
                                    let target_hx =
                                        hex_col_x(col) + (hex_cell_w - 3.5_f32) * 0.5_f32 - char_w;
                                    let lead_h = (target_hx - cur_x).max(0.0_f32);
                                    row_job.append(
                                        hex_str,
                                        lead_h,
                                        egui::TextFormat::simple(
                                            if is_sel {
                                                mono_bold.clone()
                                            } else {
                                                mono.clone()
                                            },
                                            if is_sel { sel_ink } else { hex_color },
                                        ),
                                    );
                                    cur_x += lead_h + 2.0_f32 * char_w;
                                    asc_entries[col] =
                                        (asc_ch, if is_sel { sel_ink } else { asc_color });
                                }

                                let mut char_buf = [0u8; 4];
                                for (col, &(asc_ch, asc_col)) in
                                    asc_entries.iter().take(chunk.len()).enumerate()
                                {
                                    let target_ax =
                                        asc_col_x(col) + (asc_cell_w - char_w) * 0.5_f32;
                                    let lead_a = (target_ax - cur_x).max(0.0_f32);
                                    let asc_str = asc_ch.encode_utf8(&mut char_buf);
                                    row_job.append(
                                        asc_str,
                                        lead_a,
                                        egui::TextFormat::simple(
                                            if selected_col == Some(col) {
                                                mono_bold.clone()
                                            } else {
                                                mono.clone()
                                            },
                                            asc_col,
                                        ),
                                    );
                                    cur_x += lead_a + char_w;
                                }

                                let built = ui.fonts_mut(|f| f.layout_job(row_job));
                                if let Some(cache) = row_cache_guard.as_deref_mut() {
                                    cache.insert(row_key, chunk_len_u8, Arc::clone(&built));
                                }
                                built
                            }
                        };

                        let cy = rrect.center().y;
                        rp.galley(
                            Pos2::new(rrect.left() + x_off, cy - galley.size().y * 0.5_f32),
                            galley,
                            p.text,
                        );
                    }
                });
            });
    }

    fn data_inspector_footer(
        &self,
        ui: &mut Ui,
        base_offset: u64,
        selected_offset: u64,
        width: f32,
        height: f32,
        footer_cache: &FooterGalleyCache,
    ) {
        let dark = ui.visuals().dark_mode;
        let galley_epoch = theme::galley_epoch(ui.ctx());
        let p = theme::palette(ui);
        let (frect, resp) =
            ui.allocate_exact_size(egui::vec2(width.max(1.0_f32), height), egui::Sense::click());
        let fp = ui.painter().with_clip_rect(frect);
        fp.rect_filled(
            frect,
            egui::CornerRadius {
                nw: 0,
                ne: 0,
                sw: 8,
                se: 8,
            },
            p.header,
        );
        fp.hline(
            frect.x_range(),
            frect.top(),
            Stroke::new(1.0_f32, p.hairline),
        );

        let Some(local) = selected_offset
            .checked_sub(base_offset)
            .and_then(|delta| usize::try_from(delta).ok())
        else {
            return;
        };
        let tail = self.bytes.get(local..).unwrap_or(&[]);
        if tail.is_empty() {
            return;
        }
        let b0 = tail[0];
        let u16_le = tail.get(0..2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        let u32_le = tail
            .get(0..4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let f32_le = tail
            .get(0..4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]));

        let safe = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx());
        let right_pad = 10.0_f32
            + if safe.bottom_right_width > 0.0_f32 {
                safe.bottom_right_width + 8.0_f32
            } else {
                0.0_f32
            };
        let inner = Rect::from_min_max(
            Pos2::new(frect.left() + 10.0_f32, frect.top()),
            Pos2::new(
                (frect.right() - right_pad).max(frect.left() + 10.0_f32),
                frect.bottom(),
            ),
        );
        let cp = ui.painter().with_clip_rect(inner);
        let cy = frect.center().y;

        let fkey: FooterGalleyKey = (base_offset, selected_offset, dark, galley_epoch);
        let cached = footer_cache
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().filter(|(k, _)| *k == fkey).map(|(_, g)| Arc::clone(g)));
        let galley = match cached {
            Some(g) => g,
            None => {
                let mono = FontId::monospace(11.0_f32);
                let mono_bold = FontId::new(11.0_f32, theme::font_mono_bold());
                let (utf8_short, _) = decode_utf8_preview(tail);
                let sep_col = p.hairline.lerp_to_gamma(p.muted, 0.35_f32);
                let accent_fg = p.ink_on(p.accent, p.header);
                let utf8_fg = p.ink_on(Color32::from_rgb(56, 186, 152), p.header);
                let fmt_lbl = egui::TextFormat::simple(mono.clone(), p.muted);
                let fmt_val = egui::TextFormat::simple(mono_bold.clone(), p.text);
                let fmt_sep = egui::TextFormat::simple(mono, sep_col);

                let mut job = egui::text::LayoutJob::default();
                job.wrap.max_width = f32::INFINITY;
                job.append(
                    &format!("0x{selected_offset:08X}"),
                    0.0_f32,
                    egui::TextFormat::simple(mono_bold.clone(), accent_fg),
                );
                job.append("  │  ", 0.0_f32, fmt_sep.clone());
                job.append("u8 ", 0.0_f32, fmt_lbl.clone());
                job.append(&format!("{b0}"), 0.0_f32, fmt_val.clone());
                job.append(" · i8 ", 0.0_f32, fmt_lbl.clone());
                job.append(&format!("{}", b0 as i8), 0.0_f32, fmt_val.clone());
                if let Some(le) = u16_le {
                    job.append("  │  ", 0.0_f32, fmt_sep.clone());
                    job.append("u16 ", 0.0_f32, fmt_lbl.clone());
                    job.append(&format!("{le}"), 0.0_f32, fmt_val.clone());
                }
                if let Some(le) = u32_le {
                    job.append("  │  ", 0.0_f32, fmt_sep.clone());
                    job.append("u32 ", 0.0_f32, fmt_lbl.clone());
                    job.append(&format!("{le}"), 0.0_f32, fmt_val.clone());
                }
                if let Some(f) = f32_le {
                    job.append("  │  ", 0.0_f32, fmt_sep.clone());
                    job.append("f32 ", 0.0_f32, fmt_lbl.clone());
                    job.append(&format_f32_clean(f), 0.0_f32, fmt_val);
                }
                job.append("  │  ", 0.0_f32, fmt_sep);
                job.append("UTF-8 ", 0.0_f32, fmt_lbl);
                job.append(
                    &utf8_short,
                    0.0_f32,
                    egui::TextFormat::simple(mono_bold, utf8_fg),
                );

                let built = cp.layout_job(job);
                if let Ok(mut guard) = footer_cache.lock() {
                    *guard = Some((fkey, Arc::clone(&built)));
                }
                built
            }
        };
        cp.galley(
            Pos2::new(inner.left(), cy - galley.size().y * 0.5_f32),
            galley,
            p.text,
        );

        let build_summary = || {
            let u16_be = tail.get(0..2).map(|b| u16::from_be_bytes([b[0], b[1]]));
            let u32_be = tail
                .get(0..4)
                .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
            let (_, utf8_verbose) = decode_utf8_preview(tail);
            let mut summary = format!(
                "Offset: 0x{selected_offset:08X} ({selected_offset})\nu8: {b0} · i8: {} · bin: 0b{b0:08b}",
                b0 as i8
            );
            if let (Some(le), Some(be)) = (u16_le, u16_be) {
                let _ = write!(summary, "\nu16: {le} (LE) · {be} (BE)");
            }
            if let (Some(le), Some(be)) = (u32_le, u32_be) {
                let _ = write!(summary, "\nu32: {le} (LE) · {be} (BE)");
            }
            if let Some(f) = f32_le {
                let _ = write!(summary, "\nf32: {} (LE)", format_f32_clean(f));
            }
            let _ = write!(summary, "\nUTF-8: {utf8_verbose}");
            summary
        };

        let resp = resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_ui(|ui| {
                ui.set_max_width(ui.spacing().tooltip_width);
                ui.add(egui::Label::new(format!(
                    "{}\n\nClick to copy decoded inspector values",
                    build_summary()
                )));
            });
        if resp.clicked() {
            ui.ctx().copy_text(build_summary());
        }
    }
}

// A Unicode character crossing a page boundary belongs to the page where it starts.
// The hexadecimal presentation always uses exactly the original page's bytes.
fn page_text(bytes: &[u8], end: usize, page: u64, bom: &[u8]) -> String {
    let end = end.min(bytes.len());
    let little = bom.starts_with(&[0xff, 0xfe]);
    if little || bom.starts_with(&[0xfe, 0xff]) {
        let unit = |b: &[u8]| {
            if little {
                u16::from_le_bytes([b[0], b[1]])
            } else {
                u16::from_be_bytes([b[0], b[1]])
            }
        };
        let mut words: Vec<_> = bytes[..end].chunks_exact(2).map(unit).collect();
        if matches!(words.last(), Some(0xd800..=0xdbff)) {
            if let Some(next) = end
                .checked_add(2)
                .and_then(|next_end| bytes.get(end..next_end))
                .map(unit)
                .filter(|v| (0xdc00..=0xdfff).contains(v))
            {
                words.push(next);
            }
        }
        let skip = usize::from(words.first().is_some_and(|n| {
            (page == 0 && *n == 0xfeff) || (page > 0 && (0xdc00..=0xdfff).contains(n))
        }));
        return String::from_utf16_lossy(&words[skip..]);
    }
    let start = if page == 0 && bom.starts_with(&[0xef, 0xbb, 0xbf]) {
        3
    } else if page > 0 {
        bytes[..end]
            .iter()
            .take(3)
            .take_while(|b| **b & 0xc0 == 0x80)
            .count()
    } else {
        0
    };
    let continuation = bytes[end..]
        .iter()
        .take_while(|b| **b & 0xc0 == 0x80)
        .count();
    let tail_end = end.saturating_add(continuation).min(bytes.len());
    String::from_utf8_lossy(&bytes[start.min(end)..tail_end]).into_owned()
}

// ---------------------------------------------------------------------------
// First-class `RendererRegistry` wrapper for rich Hex inspector (`builtin.hex`)
// ---------------------------------------------------------------------------

pub(crate) fn hex_renderer() -> Arc<dyn crate::desktop::renderers::FileRenderer> {
    renderer_adapter::hex_renderer()
}

mod renderer_adapter {
    use super::{
        find_matches, format_hex_dump, parse_hex_needle, ByteUiState, ByteWindow, PAGE_BYTES,
        WINDOW_16K,
    };
    use crate::desktop::{
        renderers::{
            FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
            RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
        },
        theme,
    };
    use eframe::egui::{self, RichText, Ui};
    use std::{
        fs::File,
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc,
        },
    };

    static NEXT_MEMORY_KEY: AtomicU64 = AtomicU64::new(1);

    pub(super) fn hex_renderer() -> Arc<dyn FileRenderer> {
        Arc::new(HexRenderer::new())
    }

    enum ByteSource {
        Memory {
            bytes: Arc<[u8]>,
            key: (u64, u64, u64),
        },
        File {
            file: Arc<File>,
            length: u64,
            key: (u64, u64, u64),
        },
    }

    impl ByteSource {
        fn read_window(&self, index: u64) -> Result<ByteWindow, String> {
            match self {
                Self::Memory { bytes, key } => {
                    let length = bytes.len() as u64;
                    let clamped = index.min(length.saturating_sub(1) / PAGE_BYTES);
                    let start = usize::try_from(clamped.saturating_mul(PAGE_BYTES))
                        .unwrap_or(bytes.len())
                        .min(bytes.len());
                    let end = start.saturating_add(WINDOW_16K + 4).min(bytes.len());
                    let slice = bytes[start..end].to_vec();
                    let bom = &bytes[..bytes.len().min(4)];
                    Ok(ByteWindow::from_parts(length, *key, clamped, slice, bom))
                }
                Self::File { file, length, key } => {
                    let current_len = file.metadata().map(|m| m.len()).unwrap_or(*length);
                    ByteWindow::from_file(file, current_len, *key, index)
                }
            }
        }
    }

    struct HexRenderer {
        descriptor: RendererDescriptor,
    }

    impl HexRenderer {
        fn new() -> Self {
            Self {
                descriptor: RendererDescriptor::builtin(
                    "builtin.hex",
                    "Hex",
                    RendererGroup::Binary,
                    10,
                    None,
                    true,
                    "Paged hexadecimal, ASCII/UTF-8, offset jump, byte search, and live data inspector",
                ),
            }
        }
    }

    impl FileRenderer for HexRenderer {
        fn descriptor(&self) -> &RendererDescriptor {
            &self.descriptor
        }

        fn score(&self, _probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
            Some(10)
        }

        fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
            let source = if let Some(buf) = &input.bytes {
                let id = NEXT_MEMORY_KEY.fetch_add(1, Ordering::Relaxed);
                ByteSource::Memory {
                    bytes: Arc::clone(buf),
                    key: (0, id, buf.len() as u64),
                }
            } else if let Some(path) = &input.path {
                let file = ai_personas::platform::open_nonblocking_read(path)
                    .map_err(|e| format!("Could not open file for hex view: {e}"))?;
                let meta = file
                    .metadata()
                    .map_err(|e| format!("Could not read file metadata: {e}"))?;
                if !meta.is_file() {
                    return Err("Select a regular file.".into());
                }
                let length = meta.len();
                let key = ai_personas::platform::file_identity_key(&meta);
                ByteSource::File {
                    file: Arc::new(file),
                    length,
                    key,
                }
            } else {
                return Err("No file path or byte buffer available for Hex view.".into());
            };

            let window = source.read_window(0)?;
            let state = ByteUiState::new(window.file_key);
            Ok(Box::new(HexRenderedView {
                source,
                window,
                state,
                text_mode: false,
                wrap_text: false,
                load_error: None,
            }))
        }
    }

    struct HexRenderedView {
        source: ByteSource,
        window: ByteWindow,
        state: ByteUiState,
        text_mode: bool,
        wrap_text: bool,
        load_error: Option<String>,
    }

    impl HexRenderedView {
        fn active_slice(&self) -> &[u8] {
            let len = (if self.state.window_16k {
                self.window.len_16k
            } else {
                self.window.len_4k
            })
            .min(self.window.bytes.len());
            &self.window.bytes[..len]
        }

        fn active_text(&self) -> &str {
            if self.state.window_16k {
                &self.window.text_16k
            } else {
                &self.window.text_4k
            }
        }

        fn base_offset(&self) -> u64 {
            self.window.index.saturating_mul(PAGE_BYTES)
        }

        fn ensure_search_cache(&mut self) {
            let base = self.base_offset();
            let len = (if self.state.window_16k {
                self.window.len_16k
            } else {
                self.window.len_4k
            })
            .min(self.window.bytes.len());
            let slice = &self.window.bytes[..len];
            self.state.search_cache.ensure(
                slice,
                &self.state.search_query,
                self.state.search_hex,
                base,
            );
        }

        fn cached_matches(&self) -> (Arc<Vec<usize>>, bool, bool) {
            let slice = self.active_slice();
            let base = self.base_offset();
            if self.state.search_cache.matches_key(
                &self.state.search_query,
                self.state.search_hex,
                base,
                slice.len(),
            ) {
                (
                    Arc::clone(&self.state.search_cache.matches),
                    self.state.search_cache.valid,
                    self.state.search_cache.capped,
                )
            } else {
                let (hits, _, valid, capped) =
                    find_matches(slice, &self.state.search_query, self.state.search_hex);
                (Arc::new(hits), valid, capped)
            }
        }

        fn step_match(&mut self, forward: bool) {
            self.ensure_search_cache();
            let matches = Arc::clone(&self.state.search_cache.matches);
            let valid = self.state.search_cache.valid;
            if !valid || matches.is_empty() {
                self.state.match_index = 0;
                return;
            }
            let cur = self.state.match_index.min(matches.len() - 1);
            self.state.match_index = if forward {
                (cur + 1) % matches.len()
            } else if cur == 0 {
                matches.len() - 1
            } else {
                cur - 1
            };
            if let Some(&pos) = matches.get(self.state.match_index) {
                self.state.pending_target = None;
                self.state.selected = Some(self.base_offset().saturating_add(pos as u64));
                self.state.scroll_to_row = Some(pos / 16);
            }
        }
    }

    impl RenderedView for HexRenderedView {
        fn renderer_id(&self) -> &str {
            "builtin.hex"
        }

        fn label(&self) -> &str {
            "Hex"
        }

        fn capabilities(&self) -> ViewCapabilities {
            ViewCapabilities {
                searchable: true,
                copyable: true,
                zoomable: false,
                wrappable: true,
            }
        }

        fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
            match cmd {
                ViewCommand::Find(query) => {
                    if self.state.search_query != query {
                        self.state.search_query = query;
                        self.state.match_index = 0;
                        let trimmed = self.state.search_query.trim();
                        if (trimmed.starts_with("0x") || trimmed.starts_with("0X"))
                            && parse_hex_needle(trimmed).is_some()
                        {
                            self.state.search_hex = true;
                        }
                        self.ensure_search_cache();
                        if self.state.search_cache.valid {
                            if let Some(&pos) = self.state.search_cache.matches.first() {
                                self.state.pending_target = None;
                                self.state.selected =
                                    Some(self.base_offset().saturating_add(pos as u64));
                                self.state.scroll_to_row = Some(pos / 16);
                            }
                        }
                    }
                }
                ViewCommand::Copy => {
                    let payload = if self.text_mode {
                        self.active_text().to_owned()
                    } else {
                        format_hex_dump(self.base_offset(), self.active_slice())
                    };
                    ctx.copy_text(payload);
                }
                ViewCommand::ToggleWrap => {
                    self.wrap_text = !self.wrap_text;
                }
                ViewCommand::ResetZoom => {}
            }
        }

        fn find_next(&mut self) {
            self.step_match(true);
        }

        fn find_prev(&mut self) {
            self.step_match(false);
        }

        fn find_status(&self) -> Option<(usize, usize)> {
            if self.state.search_query.trim().is_empty() {
                return None;
            }
            let (matches, valid, _) = self.cached_matches();
            if !valid || matches.is_empty() {
                Some((0, 0))
            } else {
                let cur = self.state.match_index.min(matches.len() - 1) + 1;
                Some((cur, matches.len()))
            }
        }

        fn find_matches_capped(&self) -> bool {
            if self.state.search_query.trim().is_empty() {
                return false;
            }
            let (_, valid, capped) = self.cached_matches();
            valid && capped
        }

        fn metadata_chips(&self) -> Vec<MetadataChip> {
            let step_pages: u64 = if self.state.window_16k { 4 } else { 1 };
            let window_bytes: u64 = step_pages.saturating_mul(PAGE_BYTES);
            let total_windows = self.window.length.div_ceil(window_bytes).max(1);
            let current_window = (self.window.index / step_pages)
                .saturating_add(1)
                .min(total_windows);
            let mut chips = vec![
                MetadataChip::plain(format!("Page {current_window} / {total_windows}")),
                MetadataChip::plain(if self.state.window_16k {
                    "16 KiB/page"
                } else {
                    "4 KiB/page"
                }),
                MetadataChip::plain("16 B/row"),
            ];
            if !self.state.search_query.trim().is_empty() {
                let (matches, valid, capped) = self.cached_matches();
                let count = if valid { matches.len() } else { 0 };
                let suffix = if valid && capped { "+" } else { "" };
                chips.push(MetadataChip::tinted(
                    format!(
                        "{count}{suffix} {} (this page)",
                        if count == 1 && !capped {
                            "match"
                        } else {
                            "matches"
                        }
                    ),
                    if count > 0 {
                        theme::GREEN
                    } else {
                        theme::ACCENT
                    },
                ));
            }
            chips
        }

        fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
            if let Some(err) = &self.load_error {
                let p = theme::palette(ui);
                ui.label(
                    RichText::new(err)
                        .size(theme::SMALL_TEXT)
                        .color(p.ink(theme::ACCENT)),
                );
                ui.add_space(4.0_f32);
            }
            if let Some(next_page) = self.window.ui_with_state(
                ui,
                &mut self.text_mode,
                &mut self.state,
                self.wrap_text,
            ) {
                match self.source.read_window(next_page) {
                    Ok(win) => {
                        self.window = win;
                        self.ensure_search_cache();
                        self.load_error = None;
                        ui.ctx().request_repaint();
                    }
                    Err(err) => {
                        self.load_error = Some(err);
                    }
                }
            }
        }
    }
}
