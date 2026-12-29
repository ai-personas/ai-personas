//! A local inspection window. The workspace keeps receiving updates while it is open.
use super::{artifacts::Viewer, design, file_picker::AsyncMultiFilePicker, fmt, renderers, theme};
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Ui};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

const DEFAULT_TITLE: &str = "File viewer - Persona Studio";
const MAX_RETAINED_TEMP_DIRS: usize = 16;

#[derive(Clone)]
struct RequestedFile {
    path: PathBuf,
    _keep_alive: Option<Arc<tempfile::TempDir>>,
}

fn request_id() -> egui::Id {
    egui::Id::new("studio/open-file-viewer")
}

fn request_paths_id() -> egui::Id {
    egui::Id::new("studio/open-file-viewer-paths")
}

pub fn request(ctx: &egui::Context, choose_files: bool) {
    ctx.data_mut(|d| d.insert_temp(request_id(), choose_files));
    ctx.request_repaint();
}

pub fn open_path(ctx: &egui::Context, path: PathBuf) {
    ctx.data_mut(|d| {
        let mut items = d
            .get_temp::<Vec<RequestedFile>>(request_paths_id())
            .unwrap_or_default();
        items.push(RequestedFile {
            path,
            _keep_alive: None,
        });
        d.insert_temp(request_paths_id(), items);
    });
    ctx.request_repaint();
}

pub fn open_temp_path(
    ctx: &egui::Context,
    path: PathBuf,
    keep_alive: Arc<tempfile::TempDir>,
) {
    ctx.data_mut(|d| {
        let mut items = d
            .get_temp::<Vec<RequestedFile>>(request_paths_id())
            .unwrap_or_default();
        items.push(RequestedFile {
            path,
            _keep_alive: Some(keep_alive),
        });
        d.insert_temp(request_paths_id(), items);
    });
    ctx.request_repaint();
}

fn open_shortcut(ctx: &egui::Context) -> bool {
    ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::O))
}

fn dropped(ctx: &egui::Context) -> Vec<PathBuf> {
    ctx.input(|i| {
        i.raw
            .dropped_files
            .iter()
            .filter_map(|f| f.path.clone())
            .collect()
    })
}

pub struct Host {
    app: Box<dyn eframe::App>,
    desk: Option<Desk>,
    gl: Option<Arc<eframe::glow::Context>>,
    visible: bool,
    initial_files: Vec<PathBuf>,
}

impl Host {
    pub fn new(
        app: Box<dyn eframe::App>,
        cc: &eframe::CreationContext<'_>,
        files: Vec<PathBuf>,
    ) -> Self {
        Self {
            app,
            gl: cc.gl.clone(),
            desk: None,
            visible: !files.is_empty(),
            initial_files: files,
        }
    }
}

impl eframe::App for Host {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        design::record_frame_metrics(ctx);
        self.app.update(ctx, frame);
        let action = ctx.data_mut(|d| d.remove_temp::<bool>(request_id()));
        let requested = ctx
            .data_mut(|d| d.remove_temp::<Vec<RequestedFile>>(request_paths_id()))
            .unwrap_or_default();
        let has_requested = !requested.is_empty();
        let mut files = std::mem::take(&mut self.initial_files);
        let mut keep_alive_dirs = Vec::new();
        for item in requested {
            files.push(item.path);
            if let Some(dir) = item._keep_alive {
                keep_alive_dirs.push(dir);
            }
        }
        files.extend(dropped(ctx));
        let choose = open_shortcut(ctx) || action == Some(true);
        let reveal = action.is_some() || choose || has_requested || !files.is_empty();
        self.visible |= reveal;
        if !self.visible {
            return;
        }
        let id = egui::ViewportId::from_hash_of("studio-file-viewer");
        let desk = self
            .desk
            .get_or_insert_with(|| Desk::new(ctx, self.gl.as_ref()));
        desk.retain_temp_dirs(keep_alive_dirs);
        desk.open(files);
        if choose {
            desk.choose(ctx);
        }
        let window = egui::ViewportBuilder::default()
            .with_title(desk.desired_title())
            .with_inner_size([1280.0_f32, 840.0_f32])
            .with_min_inner_size([460.0_f32, 330.0_f32])
            .with_app_id("org.ai-personas.desktop");
        let close = ctx.show_viewport_immediate(id, window, |ctx, _| {
            if reveal {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            desk.open(dropped(ctx));
            if open_shortcut(ctx) {
                desk.choose(ctx);
            }
            desk.ui(ctx);
            ctx.input(|i| i.viewport().close_requested())
        });
        if close {
            self.visible = false;
            if let Some(mut desk) = self.desk.take() {
                desk.viewer.destroy();
            }
            ctx.request_repaint();
        }
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Some(desk) = &mut self.desk {
            desk.viewer.destroy();
        }
        self.app.on_exit(gl);
    }
}

struct OpenFile {
    path: PathBuf,
    size: u64,
}

struct Desk {
    viewer: Viewer,
    files: Vec<OpenFile>,
    selected: Option<PathBuf>,
    shelf_open: bool,
    shelf_toggled_by_user: bool,
    picker: AsyncMultiFilePicker,
    path_field: Option<String>,
    focus_path_field: bool,
    message: Option<String>,
    window_title: String,
    retained_dirs: Vec<Arc<tempfile::TempDir>>,
}

impl Desk {
    fn new(ctx: &egui::Context, gl: Option<&Arc<eframe::glow::Context>>) -> Self {
        let mut viewer = Viewer::new(ctx, gl);
        viewer.set_host_owns_actions(true);
        Self {
            viewer,
            files: vec![],
            selected: None,
            shelf_open: false,
            shelf_toggled_by_user: false,
            picker: AsyncMultiFilePicker::new(),
            path_field: None,
            focus_path_field: false,
            message: None,
            window_title: DEFAULT_TITLE.to_owned(),
            retained_dirs: Vec::new(),
        }
    }

    fn is_temp_dir_referenced(&self, dir: &tempfile::TempDir) -> bool {
        let root = dir.path();
        let canonical = std::fs::canonicalize(root).ok();
        let matches_dir = |path: &Path| {
            path.starts_with(root)
                || canonical
                    .as_deref()
                    .is_some_and(|canon| path.starts_with(canon))
        };
        self.files.iter().any(|entry| matches_dir(&entry.path))
            || self.selected.as_deref().is_some_and(matches_dir)
    }

    fn prune_unreferenced_temp_dirs(&mut self) {
        if self.retained_dirs.len() <= MAX_RETAINED_TEMP_DIRS {
            return;
        }
        let mut idx = 0;
        while self.retained_dirs.len() > MAX_RETAINED_TEMP_DIRS && idx < self.retained_dirs.len() {
            if self.is_temp_dir_referenced(&self.retained_dirs[idx]) {
                idx += 1;
            } else {
                self.retained_dirs.remove(idx);
            }
        }
    }

    fn retain_temp_dirs(&mut self, dirs: Vec<Arc<tempfile::TempDir>>) {
        let new_start = self.retained_dirs.len();
        for dir in dirs {
            if !self
                .retained_dirs
                .iter()
                .any(|existing| Arc::ptr_eq(existing, &dir))
            {
                self.retained_dirs.push(dir);
            }
        }
        if self.retained_dirs.len() > MAX_RETAINED_TEMP_DIRS {
            let mut idx = 0;
            let mut limit = new_start;
            while self.retained_dirs.len() > MAX_RETAINED_TEMP_DIRS && idx < limit {
                if self.is_temp_dir_referenced(&self.retained_dirs[idx]) {
                    idx += 1;
                } else {
                    self.retained_dirs.remove(idx);
                    limit -= 1;
                }
            }
        }
    }

    fn title_for_trail(&self, trail: &[String]) -> String {
        if !trail.is_empty() {
            let parts: Vec<&str> = trail.iter().rev().map(String::as_str).collect();
            return format!("{} - {DEFAULT_TITLE}", parts.join(" - "));
        }
        self.selected
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|name| format!("{} - {DEFAULT_TITLE}", name.to_string_lossy()))
            .unwrap_or_else(|| DEFAULT_TITLE.to_owned())
    }

    fn desired_title(&self) -> String {
        let trail = self.viewer.breadcrumb_trail();
        self.title_for_trail(&trail)
    }

    fn choose(&mut self, ctx: &egui::Context) {
        self.picker.pick_files((), ctx, |d| {
            d.set_title("Open files in Persona Studio")
        });
    }

    fn open(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        self.message = None;
        let was_multi = self.files.len() > 1;
        let mut target = None;
        let mut errors: Vec<String> = Vec::new();
        for path in paths {
            match std::fs::metadata(&path) {
                Ok(m) if m.is_file() => {
                    if let Some(existing) = self.files.iter_mut().find(|entry| entry.path == path) {
                        existing.size = m.len();
                    } else {
                        self.files.push(OpenFile {
                            path: path.clone(),
                            size: m.len(),
                        });
                    }
                    target = Some(path);
                }
                Ok(_) => errors.push(format!(
                    "Choose a regular file. {} is a directory or device.",
                    path.display()
                )),
                Err(e) => errors.push(format!("Could not open {}. {e}", path.display())),
            }
        }
        if !was_multi && self.files.len() > 1 && !self.shelf_toggled_by_user {
            self.shelf_open = true;
        }
        if !errors.is_empty() {
            self.message = Some(if errors.len() == 1 {
                errors.remove(0)
            } else {
                const MAX_SHOWN: usize = 5;
                let mut lines: Vec<String> = errors.iter().take(MAX_SHOWN).cloned().collect();
                if errors.len() > MAX_SHOWN {
                    lines.push(format!(
                        "… and {} more.",
                        errors.len().saturating_sub(MAX_SHOWN)
                    ));
                }
                format!(
                    "{} paths could not be opened:\n{}",
                    errors.len(),
                    lines.join("\n")
                )
            });
        }
        if let Some(path) = target {
            self.select(path);
        }
    }

    fn select(&mut self, path: PathBuf) {
        self.viewer.open_file(path.clone());
        self.selected = Some(path);
    }

    fn remove_file(&mut self, target: &Path) {
        let Some(index) = self
            .files
            .iter()
            .position(|entry| entry.path.as_path() == target)
        else {
            return;
        };
        self.files.remove(index);
        if self.files.len() <= 1 && !self.shelf_toggled_by_user {
            self.shelf_open = false;
        }
        if self.selected.as_deref() == Some(target) {
            if let Some(next) = self
                .files
                .get(index)
                .or_else(|| index.checked_sub(1).and_then(|i| self.files.get(i)))
            {
                let path = next.path.clone();
                self.select(path);
            } else {
                self.selected = None;
                self.viewer.clear_selection();
            }
        }
        self.prune_unreferenced_temp_dirs();
    }

    fn toggle_path_field(&mut self) {
        if self.path_field.is_some() {
            self.path_field = None;
            self.focus_path_field = false;
        } else {
            self.path_field = Some(String::new());
            self.focus_path_field = true;
        }
    }

    fn toggle_shelf(&mut self) {
        self.shelf_open = !self.shelf_open;
        self.shelf_toggled_by_user = true;
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::B)) {
            self.toggle_shelf();
        }
        if self.selected.is_some()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::W))
        {
            if let Some(active) = self.selected.clone() {
                self.remove_file(&active);
            }
        }
        if self.selected.is_some()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::R))
        {
            if let Some(active) = self.selected.clone() {
                if let Ok(meta) = std::fs::metadata(&active) {
                    if let Some(entry) = self.files.iter_mut().find(|e| e.path == active) {
                        entry.size = meta.len();
                    }
                }
            }
            self.viewer.reload_current();
        }
        if self.selected.is_some()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
        {
            self.viewer.focus_find();
        }
        if !egui::Popup::is_any_open(ctx) {
            if self.message.is_some()
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.message = None;
            } else if !ctx.wants_keyboard_input()
                && ctx.input(|i| i.key_pressed(egui::Key::Escape))
            {
                if self.path_field.is_some() {
                    ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                    self.path_field = None;
                    self.focus_path_field = false;
                } else if self.viewer.dismiss_find() {
                    ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                }
            }
        }
    }

    fn ui(&mut self, ctx: &egui::Context) {
        if let Some(((), paths)) = self.picker.poll() {
            self.open(paths);
        }
        self.handle_shortcuts(ctx);
        let trail = self.viewer.breadcrumb_trail();
        let title = self.title_for_trail(&trail);
        if self.window_title != title {
            self.window_title = title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
        let dark = ctx.style().visuals.dark_mode;
        let p = theme::Palette::new(dark);
        let hovered_files = ctx.input(|i| i.raw.hovered_files.clone());
        let active_full_path = self
            .selected
            .as_ref()
            .map(|path| path.display().to_string());
        let active_leaf_name = trail.last().cloned().or_else(|| {
            self.selected
                .as_ref()
                .and_then(|path| path.file_name())
                .map(|n| n.to_string_lossy().into_owned())
        });
        let active_format = active_leaf_name
            .as_deref()
            .map(|name| renderers::probe_path(name, None));
        let active_parent_dir: Option<(String, String)> = self.selected.as_ref().and_then(|path| {
            let parent = path.parent()?;
            let leaf = parent.file_name()?.to_string_lossy().into_owned();
            (!leaf.is_empty()).then(|| (leaf, parent.display().to_string()))
        });
        let active_kind_tip = self.viewer.preview_kind_label().to_owned();
        let shelf_open_now = self.shelf_open;
        let open_file_count = self.files.len();
        let has_selected = self.selected.is_some();
        let can_ext = self.viewer.can_open_external();
        let path_active = self.path_field.is_some();
        let picker_free = !self.picker.is_busy();
        let mut navigate_depth: Option<usize> = None;
        let mut do_toggle_shelf = false;
        let mut do_toggle_path = false;
        let mut do_choose = false;
        let mut toggle_theme = false;
        let mut do_reload = false;
        let mut do_inspect_bytes = false;
        let mut do_external: Option<bool> = None;
        let mut do_close_active = false;
        let mut do_copy_path = false;

        let header_resp = egui::TopBottomPanel::top("file-window-header")
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(p.panel)
                    .inner_margin(Margin::symmetric(10, 4)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().interact_size.y = 24.0_f32;
                ui.spacing_mut().button_padding = egui::vec2(7.0_f32, 2.0_f32);
                egui::Sides::new()
                    .shrink_left()
                    .spacing(8.0_f32)
                    .height(26.0_f32)
                    .show(
                        ui,
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            if shelf_toggle_button(ui, &p, shelf_open_now, open_file_count) {
                                do_toggle_shelf = true;
                            }

                            if let Some(pres) = active_format {
                                let hover = if active_kind_tip.is_empty() {
                                    format!("{} · {}", pres.display_name, pres.discipline)
                                } else {
                                    format!(
                                        "{} · {} ({active_kind_tip})",
                                        pres.display_name, pres.discipline
                                    )
                                };
                                format_micro_pill(ui, &p, pres, &hover);
                            }

                            if !shelf_open_now {
                                if let Some((parent_dir, parent_full)) = &active_parent_dir {
                                    if ui.available_width() >= 180.0_f32 {
                                        let max_parent_w = (ui.available_width() * 0.28_f32)
                                            .clamp(48.0_f32, 160.0_f32);
                                        let shown_parent = theme::elide_filename_to_width(
                                            ui,
                                            parent_dir,
                                            max_parent_w,
                                            |s| RichText::new(s).size(12.5_f32).color(p.muted),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(shown_parent.as_ref())
                                                    .size(12.5_f32)
                                                    .color(p.muted),
                                            )
                                            .selectable(false),
                                        )
                                        .on_hover_text(parent_full);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new("/")
                                                    .size(12.0_f32)
                                                    .color(p.muted.gamma_multiply(0.65_f32)),
                                            )
                                            .selectable(false),
                                        );
                                    }
                                }
                            }

                            if trail.is_empty() {
                                if let Some(name) = &active_leaf_name {
                                    let tip = active_full_path.as_deref().unwrap_or(name.as_str());
                                    let max_w = (ui.available_width() - 2.0_f32).max(24.0_f32);
                                    let shown = theme::elide_filename_to_width(ui, name, max_w, |s| {
                                        design::semibold(s, 13.0_f32).color(p.text)
                                    });
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(shown.as_ref(), 13.0_f32).color(p.text),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(tip);
                                } else {
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold("File viewer", 13.0_f32).color(p.muted),
                                        )
                                        .truncate(),
                                    );
                                }
                            } else {
                                for (i, segment) in trail.iter().enumerate() {
                                    if i > 0 {
                                        ui.label(
                                            RichText::new("/")
                                                .size(12.0_f32)
                                                .color(p.muted),
                                        );
                                    }
                                    let is_last = i + 1 == trail.len();
                                    if is_last {
                                        let tip = active_full_path
                                            .as_deref()
                                            .unwrap_or(segment.as_str());
                                        let max_w = (ui.available_width() - 2.0_f32).max(24.0_f32);
                                        let shown = theme::elide_filename_to_width(
                                            ui,
                                            segment,
                                            max_w,
                                            |s| design::semibold(s, 13.0_f32).color(p.text),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                design::semibold(shown.as_ref(), 13.0_f32)
                                                    .color(p.text),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(tip);
                                    } else {
                                        let link = RichText::new(segment)
                                            .size(12.5_f32)
                                            .color(p.ink_on(p.accent, p.panel));
                                        if ui
                                            .add(
                                                egui::Button::new(link)
                                                    .frame(false)
                                                    .truncate(),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(format!("Return to {segment}"))
                                            .clicked()
                                        {
                                            navigate_depth = Some(i);
                                        }
                                    }
                                }
                            }
                        },
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            // Right-to-left order in Sides right closure -> visual left-to-right:
                            // [Open…]  [By path…]  [⋯]  [Theme]
                            if theme_toggle_button(ui, &p, dark) {
                                toggle_theme = true;
                            }

                            if has_selected {
                                let actions_btn = ui
                                    .add(
                                        egui::Button::new(
                                            design::semibold("⋯", 13.0_f32)
                                                .color(p.ink_on(p.muted, p.header)),
                                        )
                                        .small()
                                        .fill(p.header)
                                        .stroke(Stroke::new(0.85_f32, p.border))
                                        .corner_radius(CornerRadius::same(5))
                                        .min_size(egui::vec2(24.0_f32, 22.0_f32)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("File actions");
                                egui::Popup::from_toggle_button_response(&actions_btn)
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                    .width(210.0_f32)
                                    .show(|ui| {
                                        let reload_label = if cfg!(target_os = "macos") {
                                            "Reload preview (⌘R)"
                                        } else {
                                            "Reload preview (Ctrl+R)"
                                        };
                                        if ui.button(reload_label).clicked() {
                                            do_reload = true;
                                            ui.close();
                                        }
                                        if ui.button("Inspect bytes").clicked() {
                                            do_inspect_bytes = true;
                                            ui.close();
                                        }
                                        if ui.button("Copy full path").clicked() {
                                            do_copy_path = true;
                                            ui.close();
                                        }
                                        ui.separator();
                                        if ui
                                            .add_enabled(
                                                can_ext,
                                                egui::Button::new("Open in external app"),
                                            )
                                            .clicked()
                                        {
                                            do_external = Some(false);
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(can_ext, egui::Button::new("Open with…"))
                                            .clicked()
                                        {
                                            do_external = Some(true);
                                            ui.close();
                                        }
                                        ui.separator();
                                        let close_label = if cfg!(target_os = "macos") {
                                            "Close file (⌘W)"
                                        } else {
                                            "Close file (Ctrl+W)"
                                        };
                                        if ui.button(close_label).clicked() {
                                            do_close_active = true;
                                            ui.close();
                                        }
                                    });
                            }

                            let path_fill = if path_active {
                                p.accent.gamma_multiply(if dark { 0.22_f32 } else { 0.16_f32 })
                            } else {
                                p.header
                            };
                            let path_ink = if path_active {
                                p.ink_on(p.accent, path_fill)
                            } else {
                                p.ink_on(p.text, path_fill)
                            };
                            let path_stroke = if path_active {
                                Stroke::new(1.0_f32, p.accent.gamma_multiply(0.55_f32))
                            } else {
                                Stroke::new(0.85_f32, p.border)
                            };
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("By path…").size(12.0_f32).color(path_ink),
                                    )
                                    .small()
                                    .fill(path_fill)
                                    .stroke(path_stroke)
                                    .corner_radius(CornerRadius::same(5))
                                    .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                    .wrap_mode(egui::TextWrapMode::Extend),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Open a file by path")
                                .clicked()
                            {
                                do_toggle_path = true;
                            }

                            let open_tip = if cfg!(target_os = "macos") {
                                "Open files… (⌘O)"
                            } else {
                                "Open files… (Ctrl+O)"
                            };
                            let (open_fill, open_ink, open_stroke) = if !picker_free {
                                let fill = if dark { p.field } else { p.header };
                                (
                                    fill,
                                    p.ink_on(p.muted, fill),
                                    Stroke::new(0.85_f32, p.hairline),
                                )
                            } else if has_selected {
                                let fill = p.header;
                                (
                                    fill,
                                    p.ink_on(p.text, fill),
                                    Stroke::new(0.85_f32, p.border),
                                )
                            } else if dark {
                                let fill = p.accent;
                                (
                                    fill,
                                    p.ink_on(Color32::from_rgb(35, 29, 26), fill),
                                    Stroke::new(0.85_f32, fill),
                                )
                            } else {
                                let fill = Color32::from_rgb(185, 83, 53);
                                (
                                    fill,
                                    p.ink_on(Color32::from_rgb(255, 253, 248), fill),
                                    Stroke::new(0.85_f32, fill),
                                )
                            };
                            let open_label = if has_selected {
                                design::medium("Open…", 12.0_f32).color(open_ink)
                            } else {
                                design::semibold("Open…", 12.5_f32).color(open_ink)
                            };
                            if ui
                                .add_enabled(
                                    picker_free,
                                    egui::Button::new(open_label)
                                        .small()
                                        .fill(open_fill)
                                        .stroke(open_stroke)
                                        .corner_radius(CornerRadius::same(5))
                                        .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                        .wrap_mode(egui::TextWrapMode::Extend),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(open_tip)
                                .clicked()
                            {
                                do_choose = true;
                            }
                        },
                    );

                if do_toggle_shelf {
                    self.toggle_shelf();
                }
                if do_toggle_path {
                    self.toggle_path_field();
                }
                if do_choose {
                    self.choose(ctx);
                }

                let mut open_path = None;
                let mut cancel_path = false;
                if let Some(value) = &mut self.path_field {
                    ui.add_space(4.0_f32);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(
                            RichText::new("Path")
                                .size(12.0_f32)
                                .color(p.muted),
                        );
                        let avail = ui.available_width().max(60.0_f32);
                        let field_w = (avail - 108.0_f32).clamp(110.0_f32, 540.0_f32).min(avail);
                        let response = ui.add(
                            egui::TextEdit::singleline(value)
                                .hint_text("Enter or paste a file path…")
                                .desired_width(field_w),
                        );
                        if self.focus_path_field {
                            response.request_focus();
                            self.focus_path_field = false;
                        }
                        let enter = response.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let escape = response.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Escape));
                        let can_open = !value.trim().is_empty();
                        if (enter && can_open)
                            || ui
                                .add_enabled(
                                    can_open,
                                    egui::Button::new(RichText::new("Open").size(12.0_f32))
                                        .small(),
                                )
                                .clicked()
                        {
                            open_path = Some(super::helpers::expand(Path::new(value.trim())));
                        }
                        if escape
                            || ui
                                .small_button("×")
                                .on_hover_text("Cancel (Esc)")
                                .clicked()
                        {
                            cancel_path = true;
                        }
                    });
                }
                if cancel_path {
                    self.path_field = None;
                    self.focus_path_field = false;
                } else if let Some(path) = open_path {
                    self.open(vec![path]);
                    if self.message.is_none() {
                        self.path_field = None;
                    }
                }
                if let Some(note) = self.message.clone() {
                    ui.add_space(4.0_f32);
                    egui::Frame::new()
                        .fill(p.field)
                        .stroke(Stroke::new(0.75_f32, p.border))
                        .corner_radius(6)
                        .inner_margin(Margin::symmetric(10, 5))
                        .show(ui, |ui| {
                            egui::Sides::new()
                                .height(20.0_f32)
                                .shrink_left()
                                .spacing(8.0_f32)
                                .show(
                                    ui,
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&note)
                                                    .size(theme::SMALL_TEXT)
                                                    .color(p.ink_on(theme::ACCENT, p.field)),
                                            )
                                            .wrap(),
                                        );
                                    },
                                    |ui| {
                                        if ui
                                            .small_button("Dismiss")
                                            .on_hover_text("Dismiss notice (Esc)")
                                            .clicked()
                                        {
                                            self.message = None;
                                        }
                                    },
                                );
                        });
                }
            });
        // Paint crisp 1px bottom hairline divider under header bar.
        let hr = header_resp.response.rect;
        ctx.layer_painter(header_resp.response.layer_id).line_segment(
            [
                egui::pos2(hr.left(), hr.bottom() - 0.5_f32),
                egui::pos2(hr.right(), hr.bottom() - 0.5_f32),
            ],
            Stroke::new(1.0_f32, p.hairline),
        );

        if toggle_theme {
            theme::apply(ctx, !dark, ctx.zoom_factor());
            ctx.request_repaint();
        }
        if do_reload {
            if let Some(active) = self.selected.clone() {
                if let Ok(meta) = std::fs::metadata(&active) {
                    if let Some(entry) = self.files.iter_mut().find(|e| e.path == active) {
                        entry.size = meta.len();
                    }
                }
            }
            self.viewer.reload_current();
        }
        if do_inspect_bytes {
            self.viewer.inspect_current_bytes();
        }
        if do_copy_path {
            if let Some(full) = active_full_path.or(active_leaf_name) {
                ctx.copy_text(full);
            }
        }
        if let Some(choose_app) = do_external {
            self.viewer.open_current_external(ctx, choose_app);
        }
        if do_close_active {
            if let Some(active) = self.selected.clone() {
                self.remove_file(&active);
            }
        }
        if let Some(depth) = navigate_depth {
            self.viewer.navigate_trail(depth);
        }

        let viewport_w = ctx.content_rect().width();
        if self.shelf_open {
            let max_shelf_w = (viewport_w * 0.36_f32).clamp(180.0_f32, 340.0_f32);
            let min_shelf_w = 172.0_f32.min(max_shelf_w);
            egui::SidePanel::left("file-shelf")
                .resizable(true)
                .default_width(244.0_f32.clamp(min_shelf_w, max_shelf_w))
                .width_range(min_shelf_w..=max_shelf_w)
                .frame(
                    egui::Frame::new()
                        .fill(p.panel)
                        .inner_margin(Margin::symmetric(10, 8)),
                )
                .show(ctx, |ui| {
                    let panel_rect = ui.max_rect();
                    ui.advance_cursor_after_rect(panel_rect);
                    let mut shelf_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt("file-shelf-body")
                            .max_rect(panel_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    shelf_ui.set_clip_rect(panel_rect.intersect(ui.clip_rect()));
                    let ui = &mut shelf_ui;
                    let shelf_count = self.files.len();
                    let mut hide_shelf = false;
                    egui::Sides::new()
                        .height(20.0_f32)
                        .shrink_left()
                        .spacing(6.0_f32)
                        .show(
                            ui,
                            |ui| {
                                ui.label(design::caption(
                                    &format!("Open files · {shelf_count}"),
                                    p.muted,
                                ));
                            },
                            |ui| {
                                let hide_tip = if cfg!(target_os = "macos") {
                                    "Hide file shelf (⌘B)"
                                } else {
                                    "Hide file shelf (Ctrl+B)"
                                };
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("×").size(12.0_f32).color(p.muted),
                                        )
                                        .small()
                                        .frame(false),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(hide_tip)
                                    .clicked()
                                {
                                    hide_shelf = true;
                                }
                            },
                        );
                    if hide_shelf {
                        self.toggle_shelf();
                    }
                    ui.add_space(6.0_f32);
                    if self.files.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Files you open appear here.")
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted),
                            )
                            .wrap(),
                        );
                    }
                    let shelf_hint_h = 26.0_f32;
                    let list_max_h = (ui.available_height() - shelf_hint_h).max(44.0_f32);
                    egui::ScrollArea::vertical()
                        .id_salt("file-shelf-list")
                        .max_height(list_max_h)
                        .auto_shrink([false, false])
                        .show_rows(ui, 44.0_f32, self.files.len(), |ui, row_range| {
                            self.file_list(ui, row_range);
                        });
                    if ui.available_height() >= 20.0_f32 {
                        let sep_rect = ui.available_rect_before_wrap();
                        ui.painter().line_segment(
                            [
                                egui::pos2(sep_rect.left(), sep_rect.top() + 1.0_f32),
                                egui::pos2(sep_rect.right(), sep_rect.top() + 1.0_f32),
                            ],
                            Stroke::new(0.75_f32, p.hairline),
                        );
                        ui.add_space(5.0_f32);
                        let shelf_hint = if cfg!(target_os = "macos") {
                            "Drop files or ⌘O to add"
                        } else {
                            "Drop files or Ctrl+O to add"
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(shelf_hint)
                                    .size(11.0_f32)
                                    .color(p.muted.gamma_multiply(0.80_f32)),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    }
                });
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(p.canvas).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                if self.selected.is_some() {
                    self.viewer.embedded_ui(ui);
                } else {
                    egui::Frame::new()
                        .inner_margin(Margin::same(16))
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("file-desk-empty")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    let avail_w = ui.available_width().max(1.0_f32);
                                    let card_w = avail_w.min(540.0_f32);
                                    let pad = ((ui.available_height() - 250.0_f32) * 0.30_f32)
                                        .clamp(8.0_f32, 110.0_f32);
                                    ui.add_space(pad);
                                    ui.vertical_centered(|ui| {
                                        egui::Frame::new()
                                            .fill(p.panel)
                                            .corner_radius(12)
                                            .stroke(Stroke::new(1.0_f32, p.border))
                                            .inner_margin(Margin::symmetric(24, 24))
                                            .show(ui, |ui| {
                                                let inner_w =
                                                    (card_w - 48.0_f32).max(60.0_f32);
                                                ui.set_max_width(inner_w);
                                                ui.set_min_width(inner_w);
                                                ui.vertical_centered(|ui| {
                                                    static CAPABILITY_TAGS: OnceLock<
                                                        [(&'static str, Color32); 9],
                                                    > = OnceLock::new();
                                                    let capability_tags =
                                                        CAPABILITY_TAGS.get_or_init(|| {
                                                            [
                                                                ("MD", "doc.md"),
                                                                ("PDF", "doc.pdf"),
                                                                ("DIFF", "changes.diff"),
                                                                ("IPYNB", "notebook.ipynb"),
                                                                ("CSV", "table.csv"),
                                                                ("SQLITE", "data.sqlite"),
                                                                ("SVG", "diagram.svg"),
                                                                ("KICAD", "board.kicad_pcb"),
                                                                ("WAV", "audio.wav"),
                                                            ]
                                                            .map(|(label, sample)| {
                                                                (
                                                                    label,
                                                                    renderers::probe_path(
                                                                        sample, None,
                                                                    )
                                                                    .color,
                                                                )
                                                            })
                                                        });
                                                    paint_centered_format_strip(
                                                        ui,
                                                        &p,
                                                        capability_tags.as_slice(),
                                                        inner_w,
                                                    );
                                                    ui.add_space(12.0_f32);
                                                    let heading_size = if avail_w < 420.0_f32 {
                                                        28.0_f32
                                                    } else {
                                                        36.0_f32
                                                    };
                                                    ui.add(
                                                        egui::Label::new(
                                                            design::display(
                                                                "Open a file to inspect",
                                                                heading_size,
                                                            )
                                                            .color(p.text),
                                                        )
                                                        .wrap(),
                                                    );
                                                    ui.add_space(4.0_f32);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(
                                                                "Drop files here or choose them from your computer.",
                                                            )
                                                            .color(p.muted),
                                                        )
                                                        .wrap(),
                                                    );
                                                    ui.add_space(14.0_f32);
                                                    if ui
                                                        .add_enabled(
                                                            !self.picker.is_busy(),
                                                            theme::primary("Choose files…"),
                                                        )
                                                        .clicked()
                                                    {
                                                        self.choose(ctx);
                                                    }
                                                    ui.add_space(10.0_f32);
                                                    let shortcut = if cfg!(target_os = "macos") {
                                                        "⌘O Open · ⌘B Shelf · ⌘W Close · ⌘R Reload · ⌘F Find"
                                                    } else {
                                                        "Ctrl+O Open · Ctrl+B Shelf · Ctrl+W Close · Ctrl+R Reload · Ctrl+F Find"
                                                    };
                                                    ui.label(
                                                        RichText::new(shortcut)
                                                            .monospace()
                                                            .size(theme::SMALL_TEXT)
                                                            .color(p.muted),
                                                    );
                                                });
                                            });
                                    });
                                });
                        });
                }
            });

        // Clean visual drag-and-drop overlay whenever OS files hover over the window.
        if !hovered_files.is_empty() {
            let screen = ctx.content_rect();
            let dark = ctx.style().visuals.dark_mode;
            let scrim = if dark {
                egui::Color32::from_rgba_unmultiplied(16, 18, 21, 178)
            } else {
                egui::Color32::from_rgba_unmultiplied(242, 238, 230, 200)
            };
            let subtitle = if hovered_files.len() == 1 {
                hovered_files[0]
                    .path
                    .as_ref()
                    .and_then(|path| path.file_name())
                    .map(|name| format!("Release to inspect {}", name.to_string_lossy()))
                    .unwrap_or_else(|| "Release to inspect file".to_owned())
            } else {
                format!(
                    "Release to inspect {} files in Persona Studio",
                    hovered_files.len()
                )
            };
            egui::Area::new(egui::Id::new("file-desk-drop-overlay"))
                .order(egui::Order::Foreground)
                .interactable(false)
                .fixed_pos(screen.min)
                .show(ctx, |ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(screen.size(), egui::Sense::hover());
                    let painter = ui.painter();
                    painter.rect_filled(rect, 0, scrim);
                    let inset_rect = rect.shrink(16.0_f32);
                    if inset_rect.width() > 40.0_f32 && inset_rect.height() > 40.0_f32 {
                        painter.rect_stroke(
                            inset_rect,
                            12,
                            egui::Stroke::new(2.0_f32, p.accent.gamma_multiply(0.75_f32)),
                            egui::StrokeKind::Inside,
                        );
                    }
                    let card_w = (rect.width() - 64.0_f32).clamp(240.0_f32, 440.0_f32);
                    let card_h = 156.0_f32;
                    let card_rect =
                        egui::Rect::from_center_size(rect.center(), egui::vec2(card_w, card_h));
                    painter.rect_filled(card_rect, 12, p.panel);
                    painter.rect_stroke(
                        card_rect,
                        12,
                        egui::Stroke::new(1.5_f32, p.accent),
                        egui::StrokeKind::Inside,
                    );
                    let mut detected_tags: Vec<(String, Color32)> = Vec::new();
                    let mut extra_count: usize = 0;
                    for file in &hovered_files {
                        let mime = (!file.mime.is_empty()).then_some(file.mime.as_str());
                        let name = file
                            .path
                            .as_deref()
                            .and_then(|path| path.file_name())
                            .map(|n| n.to_string_lossy())
                            .unwrap_or_default();
                        let pres = renderers::probe_path(name.as_ref(), mime);
                        let tag = if pres.tag == "FILE" {
                            file.path
                                .as_deref()
                                .and_then(|path| path.extension())
                                .map(|e| {
                                    e.to_string_lossy()
                                        .chars()
                                        .filter(|c| c.is_ascii_alphanumeric())
                                        .take(5)
                                        .flat_map(char::to_uppercase)
                                        .collect::<String>()
                                })
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "BIN".to_owned())
                        } else {
                            pres.tag.to_owned()
                        };
                        if !detected_tags.iter().any(|(t, _)| t == &tag) {
                            if detected_tags.len() < 6 {
                                detected_tags.push((tag, pres.color));
                            } else {
                                extra_count += 1;
                            }
                        }
                    }
                    if extra_count > 0 {
                        detected_tags.push((format!("+{extra_count}"), p.muted));
                    }
                    let tag_refs: Vec<(&str, Color32)> = detected_tags
                        .iter()
                        .map(|(t, c)| (t.as_str(), *c))
                        .collect();
                    paint_format_pill_row_centered(
                        ui,
                        painter,
                        &p,
                        &tag_refs,
                        egui::pos2(card_rect.center().x, card_rect.top() + 42.0_f32),
                        (card_rect.width() - 32.0_f32).max(120.0_f32),
                    );
                    let drop_galley = egui::WidgetText::from(design::safe_display(
                        "Drop files to open",
                        24.0_f32,
                        p.text,
                    ))
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Extend),
                        f32::INFINITY,
                        egui::TextStyle::Heading,
                    );
                    painter.galley(
                        egui::pos2(
                            card_rect.center().x - drop_galley.size().x * 0.5_f32,
                            card_rect.top() + 86.0_f32 - drop_galley.size().y * 0.5_f32,
                        ),
                        drop_galley,
                        p.text,
                    );
                    painter.text(
                        egui::pos2(card_rect.center().x, card_rect.top() + 118.0_f32),
                        egui::Align2::CENTER_CENTER,
                        subtitle,
                        egui::FontId::proportional(theme::SMALL_TEXT),
                        p.muted,
                    );
                });
        }
    }

    fn file_list(&mut self, ui: &mut Ui, row_range: std::ops::Range<usize>) {
        let mut choice = None;
        let mut remove = None;
        let p = theme::palette(ui);
        let end = row_range.end.min(self.files.len());
        let start = row_range.start.min(end);
        for entry in &self.files[start..end] {
            let path = &entry.path;
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let selected = self.selected.as_ref() == Some(path);
            let width = ui.available_width().max(100.0_f32);
            let (r, response) =
                ui.allocate_exact_size(egui::vec2(width, 44.0_f32), egui::Sense::click());
            response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::SelectableLabel,
                    true,
                    selected,
                    name.as_ref(),
                )
            });
            let row_hovered = ui.rect_contains_pointer(r);
            let show_close = row_hovered || selected || response.has_focus();
            let close_rect = egui::Rect::from_center_size(
                egui::pos2(r.right() - 16.0_f32, r.center().y),
                egui::Vec2::splat(20.0_f32),
            );
            let close_resp = if show_close {
                let close_tip = if cfg!(target_os = "macos") {
                    "Close file (⌘W)"
                } else {
                    "Close file (Ctrl+W)"
                };
                let resp = ui
                    .interact(
                        close_rect,
                        ui.id().with(("open-file-close", path)),
                        egui::Sense::click(),
                    )
                    .on_hover_text(close_tip)
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        format!("Close {name}"),
                    )
                });
                Some(resp)
            } else {
                None
            };
            let close_hovered = close_resp.as_ref().is_some_and(|c| c.hovered());
            let close_clicked = close_resp.as_ref().is_some_and(|c| c.clicked());

            let painter = ui.painter().with_clip_rect(r.intersect(ui.clip_rect()));
            let row_fill = if selected {
                p.selection
            } else if row_hovered || response.has_focus() {
                p.hover
            } else {
                p.panel
            };
            if row_hovered || response.has_focus() || selected {
                painter.rect_filled(r, 6, row_fill);
            }
            if selected {
                painter.rect_filled(
                    egui::Rect::from_center_size(
                        egui::pos2(r.left() + 1.5_f32, r.center().y),
                        egui::vec2(3.0_f32, 18.0_f32),
                    ),
                    2,
                    p.accent,
                );
            }
            if response.has_focus() {
                painter.rect_stroke(
                    r,
                    6,
                    egui::Stroke::new(1.0_f32, p.accent),
                    egui::StrokeKind::Inside,
                );
            }
            let stamp = egui::Rect::from_center_size(
                egui::pos2(r.left() + 21.0_f32, r.center().y),
                egui::Vec2::splat(26.0_f32),
            );
            design::file_stamp(ui, stamp, name.as_ref());
            let text_left = r.left() + 40.0_f32;
            let right_reserve = if show_close { 32.0_f32 } else { 8.0_f32 };
            let text_w = (r.right() - text_left - right_reserve).max(1.0_f32);
            let display_name = theme::elide_filename_to_width(ui, name.as_ref(), text_w, |s| {
                if selected {
                    design::semibold(s, 13.5_f32)
                } else {
                    RichText::new(s).size(13.5_f32)
                }
            });
            let title_text = if selected {
                design::semibold(display_name.as_ref(), 13.5_f32)
            } else {
                RichText::new(display_name.as_ref()).size(13.5_f32)
            };
            let title_galley = egui::WidgetText::from(title_text).into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                (text_w + 0.5_f32).max(1.0_f32),
                egui::FontSelection::Default,
            );
            let parent_leaf = path
                .parent()
                .and_then(|d| d.file_name())
                .map(|n| n.to_string_lossy());
            let meta = match parent_leaf {
                Some(dir) if !dir.is_empty() => format!("{} · {dir}", size_label(entry.size)),
                _ => size_label(entry.size),
            };
            let meta_galley = egui::WidgetText::from(RichText::new(meta).size(11.5_f32))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Truncate),
                    text_w,
                    egui::TextStyle::Small,
                );
            let title_h = title_galley.size().y;
            let total_h = title_h + 1.0_f32 + meta_galley.size().y;
            let top = r.center().y - total_h * 0.5_f32;
            painter.galley(egui::pos2(text_left, top), title_galley, p.text);
            painter.galley(
                egui::pos2(text_left, top + title_h + 1.0_f32),
                meta_galley,
                p.muted,
            );

            if show_close {
                let close_bg = if close_hovered {
                    p.panel.lerp_to_gamma(p.border, 0.65_f32)
                } else {
                    row_fill
                };
                if close_hovered {
                    painter.rect_filled(close_rect, 4, close_bg);
                }
                let x_col = if close_hovered {
                    p.ink_on(p.accent, close_bg)
                } else {
                    p.ink_on(p.muted, close_bg)
                };
                let c = close_rect.center();
                let d = 3.6_f32;
                let stroke = egui::Stroke::new(1.35_f32, x_col);
                painter.line_segment(
                    [egui::pos2(c.x - d, c.y - d), egui::pos2(c.x + d, c.y + d)],
                    stroke,
                );
                painter.line_segment(
                    [egui::pos2(c.x + d, c.y - d), egui::pos2(c.x - d, c.y + d)],
                    stroke,
                );
            }

            let tooltip = format!("{}\n{}", path.display(), size_label(entry.size));
            let response = response
                .on_hover_text(tooltip)
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            response.context_menu(|ui| {
                if ui.button("Copy full path").clicked() {
                    ui.ctx().copy_text(path.display().to_string());
                    ui.close();
                }
                if ui.button("Remove from open files").clicked() {
                    remove = Some(path.clone());
                    ui.close();
                }
            });
            if close_clicked {
                remove = Some(path.clone());
            } else if response.clicked() && !close_hovered {
                choice = Some(path.clone());
                ui.close_kind(egui::UiKind::Menu);
            }
        }
        if let Some(path) = remove {
            self.remove_file(&path);
        } else if let Some(path) = choice {
            self.select(path);
        }
    }
}

fn shelf_toggle_button(ui: &mut Ui, p: &theme::Palette, open: bool, count: usize) -> bool {
    let show_badge = count > 1;
    let badge_text = if show_badge {
        Some(count.to_string())
    } else {
        None
    };
    let badge_galley = badge_text.as_deref().map(|txt| {
        egui::WidgetText::from(design::mono_bold(txt, 11.0_f32)).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
    });
    let width = if let Some(g) = &badge_galley {
        (24.0_f32 + g.size().x + 8.0_f32).ceil()
    } else {
        26.0_f32
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 22.0_f32), egui::Sense::click());
    let shortcut = if cfg!(target_os = "macos") {
        "⌘B"
    } else {
        "Ctrl+B"
    };
    let tip = match (open, count) {
        (true, 0) => format!("Hide file shelf ({shortcut})"),
        (true, 1) => format!("Hide file shelf ({shortcut}) · 1 open file"),
        (true, n) => format!("Hide file shelf ({shortcut}) · {n} open files"),
        (false, 0) => format!("Show file shelf ({shortcut})"),
        (false, 1) => format!("Show file shelf ({shortcut}) · 1 open file"),
        (false, n) => format!("Show file shelf ({shortcut}) · {n} open files"),
    };
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, true, open, "Toggle file shelf")
    });
    let fill = if open {
        p.accent.gamma_multiply(if p.dark { 0.22_f32 } else { 0.16_f32 })
    } else if resp.hovered() || resp.has_focus() {
        p.hover
    } else {
        p.header
    };
    let border = if resp.has_focus() {
        Stroke::new(1.2_f32, p.accent)
    } else if open {
        Stroke::new(1.0_f32, p.accent.gamma_multiply(0.55_f32))
    } else {
        Stroke::new(0.85_f32, p.border)
    };
    let ink = if open {
        p.ink_on(p.accent, fill)
    } else if resp.hovered() {
        p.ink_on(p.text, fill)
    } else {
        p.ink_on(p.muted, fill)
    };
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(5), fill, border, egui::StrokeKind::Inside);

    // Draw crisp 3-bar hamburger glyph on the left side of the button.
    let icon_left = rect.left() + 6.5_f32;
    let icon_right = icon_left + 11.0_f32;
    let cy = rect.center().y;
    let bar_stroke = Stroke::new(1.35_f32, ink);
    for dy in [-3.5_f32, 0.0_f32, 3.5_f32] {
        painter.line_segment(
            [egui::pos2(icon_left, cy + dy), egui::pos2(icon_right, cy + dy)],
            bar_stroke,
        );
    }

    if let Some(galley) = badge_galley {
        let badge_pos = egui::pos2(
            icon_right + 5.0_f32,
            cy - galley.size().y * 0.5_f32,
        );
        painter.galley(badge_pos, galley, ink);
    }

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tip)
        .clicked()
}

fn format_micro_pill(
    ui: &mut Ui,
    p: &theme::Palette,
    pres: renderers::FormatPresentation,
    hover: &str,
) {
    let fill = pres
        .color
        .gamma_multiply(if p.dark { 0.16_f32 } else { 0.12_f32 });
    let ink = p.ink_on(pres.color, fill);
    let border = pres.color.gamma_multiply(0.40_f32);
    let galley = egui::WidgetText::from(design::mono_bold(pres.tag, 11.0_f32).color(ink))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Monospace,
        );
    let width = (galley.size().x + 12.0_f32).ceil().max(26.0_f32);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 22.0_f32), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            CornerRadius::same(5),
            fill,
            Stroke::new(0.85_f32, border),
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(
            rect.center().x - galley.size().x * 0.5_f32,
            rect.center().y - galley.size().y * 0.5_f32,
        );
        painter.galley(text_pos, galley, ink);
    }
    resp.on_hover_text(hover);
}

fn theme_toggle_button(ui: &mut Ui, p: &theme::Palette, dark: bool) -> bool {
    let (label, tip, swatch_fill, swatch_ring) = if dark {
        (
            "Graphite",
            "Theme: Graphite Dark — click to switch to Paper Light",
            Color32::from_rgb(38, 40, 44),
            Color32::from_rgb(235, 155, 111),
        )
    } else {
        (
            "Paper",
            "Theme: Paper Light — click to switch to Graphite Dark",
            Color32::from_rgb(252, 249, 242),
            Color32::from_rgb(144, 63, 41),
        )
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(24.0_f32, 22.0_f32), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            format!("Switch theme (current: {label})"),
        )
    });
    let fill = if resp.hovered() || resp.has_focus() {
        p.hover
    } else {
        p.header
    };
    let border = if resp.has_focus() {
        Stroke::new(1.2_f32, p.accent)
    } else if resp.hovered() {
        Stroke::new(1.0_f32, p.muted)
    } else {
        Stroke::new(0.85_f32, p.border)
    };
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(5), fill, border, egui::StrokeKind::Inside);
    let c = rect.center();
    painter.circle_filled(c, 5.2_f32, swatch_fill);
    painter.circle_stroke(c, 5.2_f32, Stroke::new(1.3_f32, swatch_ring));
    // Half-disk specular accent to evoke dark/light polarity cleanly at small size.
    let dot_col = if dark {
        swatch_ring
    } else {
        Color32::from_rgb(144, 63, 41)
    };
    painter.circle_filled(egui::pos2(c.x + 1.6_f32, c.y - 1.2_f32), 1.6_f32, dot_col);

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tip)
        .clicked()
}

fn paint_format_pill_row_centered(
    ui: &Ui,
    painter: &egui::Painter,
    p: &theme::Palette,
    tags: &[(&str, Color32)],
    center: egui::Pos2,
    max_width: f32,
) {
    if tags.is_empty() {
        return;
    }
    let gap = 5.0_f32;
    let pad_x = 6.0_f32;
    let pill_h = 20.0_f32;
    let mut items: Vec<(Arc<egui::Galley>, Color32, f32)> = Vec::with_capacity(tags.len());
    let mut total_w = 0.0_f32;
    for &(label, hue) in tags {
        let galley = egui::WidgetText::from(design::mono_bold(label, 10.5_f32)).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Monospace,
        );
        let w = (galley.size().x + pad_x * 2.0_f32).ceil();
        let next_w = if items.is_empty() { w } else { total_w + gap + w };
        if !items.is_empty() && next_w > max_width {
            break;
        }
        total_w = next_w;
        items.push((galley, hue, w));
    }
    let mut x = center.x - total_w * 0.5_f32;
    let top = center.y - pill_h * 0.5_f32;
    for (galley, hue, w) in items {
        let rect = egui::Rect::from_min_size(egui::pos2(x, top), egui::vec2(w, pill_h));
        let fill = hue.gamma_multiply(if p.dark { 0.18_f32 } else { 0.13_f32 });
        let border = hue.gamma_multiply(0.42_f32);
        let ink = p.ink_on(hue, fill);
        painter.rect(
            rect,
            CornerRadius::same(4),
            fill,
            Stroke::new(0.85_f32, border),
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(
            rect.center().x - galley.size().x * 0.5_f32,
            rect.center().y - galley.size().y * 0.5_f32,
        );
        painter.galley(text_pos, galley, ink);
        x += w + gap;
    }
}

fn paint_centered_format_strip(
    ui: &mut Ui,
    p: &theme::Palette,
    tags: &[(&str, Color32)],
    max_width: f32,
) {
    if tags.is_empty() {
        return;
    }
    let gap_x = 5.0_f32;
    let gap_y = 5.0_f32;
    let pad_x = 5.5_f32;
    let pill_h = 20.0_f32;
    let mut rows: Vec<Vec<(Arc<egui::Galley>, Color32, f32)>> = vec![Vec::new()];
    let mut row_widths: Vec<f32> = vec![0.0_f32];
    for &(label, hue) in tags {
        let galley = egui::WidgetText::from(design::mono_bold(label, 10.0_f32)).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Monospace,
        );
        let w = (galley.size().x + pad_x * 2.0_f32).ceil();
        let cur_w = *row_widths.last().unwrap_or(&0.0_f32);
        let needed = if cur_w > 0.0_f32 { cur_w + gap_x + w } else { w };
        if cur_w > 0.0_f32 && needed > max_width {
            rows.push(vec![(galley, hue, w)]);
            row_widths.push(w);
        } else {
            if let Some(last) = rows.last_mut() {
                last.push((galley, hue, w));
            }
            if let Some(last_w) = row_widths.last_mut() {
                *last_w = needed;
            }
        }
    }
    let total_h = rows.len() as f32 * pill_h + rows.len().saturating_sub(1) as f32 * gap_y;
    let (strip_rect, _) =
        ui.allocate_exact_size(egui::vec2(max_width, total_h), egui::Sense::hover());
    let painter = ui.painter().with_clip_rect(strip_rect.intersect(ui.clip_rect()));
    for (row_idx, (row, row_w)) in rows.into_iter().zip(row_widths).enumerate() {
        let mut x = strip_rect.center().x - row_w * 0.5_f32;
        let y = strip_rect.top() + row_idx as f32 * (pill_h + gap_y);
        for (galley, hue, w) in row {
            let rect = egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, pill_h));
            let fill = hue.gamma_multiply(if p.dark { 0.16_f32 } else { 0.11_f32 });
            let border = hue.gamma_multiply(0.38_f32);
            let ink = p.ink_on(hue, fill);
            painter.rect(
                rect,
                CornerRadius::same(4),
                fill,
                Stroke::new(0.85_f32, border),
                egui::StrokeKind::Inside,
            );
            let text_pos = egui::pos2(
                rect.center().x - galley.size().x * 0.5_f32,
                rect.center().y - galley.size().y * 0.5_f32,
            );
            painter.galley(text_pos, galley, ink);
            x += w + gap_x;
        }
    }
}

fn size_label(size: u64) -> String {
    fmt::format_bytes(size)
}
