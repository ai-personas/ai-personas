//! Controls for reading a rendered page or multi-sheet specimen.
//! The source and renderer never see the view transform.
use super::{design, theme};
use eframe::egui::{self, Color32, Painter, Rect, RichText, TextureId, Ui, Vec2};

// Keep fine printed lines visible when a large raster shrinks to fit the desk.
pub(super) const SAMPLING: egui::TextureOptions = egui::TextureOptions {
    mipmap_mode: Some(egui::TextureFilter::Linear),
    ..egui::TextureOptions::LINEAR
};

/// One-based page index (not the page label printed on the sheet).
pub(super) fn navigation(ui: &mut Ui, page: &mut usize, count: Option<usize>, jump: &mut String) {
    controls_with_unit(ui, page, count, jump, "Page");
}

/// One-based navigation controls parameterized by unit noun (e.g. `"Page"`, `"Sheet"`, `"Slide"`).
pub(super) fn controls_with_unit(
    ui: &mut Ui,
    page: &mut usize,
    count: Option<usize>,
    jump: &mut String,
    unit: &str,
) {
    let p = theme::palette(ui);
    let unit_trimmed = unit.trim();
    let unit_title = if unit_trimmed.is_empty() {
        "Page"
    } else {
        unit_trimmed
    };
    let unit_lower = unit_title.to_ascii_lowercase();
    let unit_plural_lower = pluralize(&unit_lower);
    let unit_plural_title = pluralize(unit_title);

    let Some(count) = count else {
        ui.label(
            design::mono_bold(
                format!("{unit_title} {}", format_count(*page)),
                theme::SMALL_TEXT,
            )
            .color(p.muted),
        );
        return;
    };
    if count == 0 {
        ui.label(
            RichText::new(format!("No {unit_plural_lower}"))
                .size(theme::SMALL_TEXT)
                .color(p.muted),
        );
        return;
    }

    *page = (*page).clamp(1, count);

    if count == 1 && *page == 1 {
        egui::Frame::new()
            .fill(p.plinth)
            .stroke(egui::Stroke::new(0.75_f32, p.hairline))
            .corner_radius(5)
            .inner_margin(egui::Margin::symmetric(7, 2))
            .show(ui, |ui| {
                ui.label(
                    design::mono_bold(format!("{unit_title} 1 / 1"), 11.5_f32).color(p.muted),
                )
                .on_hover_text(format!("Single-{unit_lower} document"));
            });
        return;
    }

    // Keyboard paging when no text input has focus and no popup is open.
    if !ui.ctx().wants_keyboard_input() && !egui::Popup::is_any_open(ui.ctx()) {
        let prev_key = ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, egui::Key::PageUp)
                || i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft)
        });
        let next_key = if prev_key {
            false
        } else {
            ui.input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::PageDown)
                    || i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight)
            })
        };
        let home_key = if prev_key || next_key {
            false
        } else {
            ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Home))
        };
        let end_key = if prev_key || next_key || home_key {
            false
        } else {
            ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::End))
        };
        if prev_key && *page > 1 {
            *page -= 1;
        } else if next_key && *page < count {
            *page += 1;
        } else if home_key {
            *page = 1;
        } else if end_key {
            *page = count;
        }
    }

    if ui
        .add_enabled(
            *page > 1,
            egui::Button::new(RichText::new("‹").size(14.0_f32))
                .small()
                .frame_when_inactive(false),
        )
        .on_hover_text(format!("Previous {unit_lower} (← / PageUp)"))
        .clicked()
    {
        *page -= 1;
    }
    let choose = ui
        .add(
            egui::Button::new(
                design::mono_bold(
                    format!("{} / {} ▾", format_count(*page), format_count(count)),
                    11.5_f32,
                )
                .color(p.text),
            )
            .small()
            .frame_when_inactive(false),
        )
        .on_hover_text(format!(
            "Go to a {unit_lower} ({unit_title} {} of {}). Count the first {unit_lower} as 1.",
            format_count(*page),
            format_count(count)
        ));
    if choose.clicked() {
        jump.clear();
    }
    let popup_width =
        188.0_f32.min((ui.ctx().content_rect().width() - 24.0_f32).max(120.0_f32));
    egui::Popup::from_toggle_button_response(&choose)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .width(popup_width)
        .show(|ui| {
            ui.vertical(|ui| {
                let label = ui.label(
                    design::semibold(format!("Go to {unit_lower}"), theme::SMALL_TEXT)
                        .color(p.text),
                );
                ui.label(
                    RichText::new(format!("{unit_plural_title} 1–{}", format_count(count)))
                        .monospace()
                        .size(11.5_f32)
                        .color(p.muted),
                );
                let entry = ui
                    .add(
                        egui::TextEdit::singleline(jump)
                            .hint_text(format!("1–{count}"))
                            .char_limit(24)
                            .desired_width(ui.available_width()),
                    )
                    .labelled_by(label.id);
                if choose.clicked() {
                    entry.request_focus();
                }
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                    ui.close();
                    return;
                }
                let number = jump
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=count).contains(n));
                if number.is_none() && !jump.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "Enter a whole {unit_lower} number from 1 to {}.",
                                format_count(count)
                            ))
                            .size(theme::SMALL_TEXT)
                            .color(p.ink(theme::ACCENT)),
                        )
                        .wrap(),
                    );
                }
                let enter = entry.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            number.is_some(),
                            egui::Button::new(design::semibold(
                                format!("Open {unit_lower}"),
                                theme::SMALL_TEXT,
                            ))
                            .small(),
                        )
                        .clicked()
                        || enter
                    {
                        if let Some(target) = number {
                            *page = target;
                            jump.clear();
                            ui.close();
                        } else {
                            entry.request_focus();
                        }
                    }
                    if ui
                        .add_enabled(
                            *page > 1,
                            egui::Button::new(design::medium("First", theme::SMALL_TEXT)).small(),
                        )
                        .on_hover_text(format!("Jump to {unit_lower} 1 (Home)"))
                        .clicked()
                    {
                        *page = 1;
                        jump.clear();
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            *page < count,
                            egui::Button::new(design::medium("Last", theme::SMALL_TEXT)).small(),
                        )
                        .on_hover_text(format!("Jump to {unit_lower} {} (End)", format_count(count)))
                        .clicked()
                    {
                        *page = count;
                        jump.clear();
                        ui.close();
                    }
                });
            })
        });
    if ui
        .add_enabled(
            *page < count,
            egui::Button::new(RichText::new("›").size(14.0_f32))
                .small()
                .frame_when_inactive(false),
        )
        .on_hover_text(format!("Next {unit_lower} (→ / PageDown)"))
        .clicked()
    {
        *page += 1;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum Orientation {
    #[default]
    Original,
    Right,
    Half,
    Left,
}

impl Orientation {
    pub fn rotate_cw(self) -> Self {
        match self {
            Self::Original => Self::Right,
            Self::Right => Self::Half,
            Self::Half => Self::Left,
            Self::Left => Self::Original,
        }
    }

    pub fn rotate_ccw(self) -> Self {
        match self {
            Self::Original => Self::Left,
            Self::Left => Self::Half,
            Self::Half => Self::Right,
            Self::Right => Self::Original,
        }
    }

    pub fn degrees(self) -> u16 {
        match self {
            Self::Original => 0,
            Self::Right => 90,
            Self::Half => 180,
            Self::Left => 270,
        }
    }

    fn short_label(self) -> &'static str {
        match self {
            Self::Original => "0°",
            Self::Right => "90°",
            Self::Half => "180°",
            Self::Left => "270°",
        }
    }

    pub fn control(&mut self, ui: &mut Ui) -> bool {
        let before = *self;
        let p = theme::palette(ui);

        if !ui.ctx().wants_keyboard_input() && !egui::Popup::is_any_open(ui.ctx()) {
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::R)) {
                *self = self.rotate_ccw();
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::R)) {
                *self = self.rotate_cw();
            }
        }

        if ui
            .add(
                egui::Button::new(RichText::new("⟲").size(theme::SMALL_TEXT).color(p.text))
                    .small()
                    .frame_when_inactive(false),
            )
            .on_hover_text("Rotate 90° counter-clockwise (Shift+R). Turns the view, not the file.")
            .clicked()
        {
            *self = self.rotate_ccw();
        }
        if ui
            .add(
                egui::Button::new(RichText::new("⟳").size(theme::SMALL_TEXT).color(p.text))
                    .small()
                    .frame_when_inactive(false),
            )
            .on_hover_text("Rotate 90° clockwise (R). Turns the view, not the file.")
            .clicked()
        {
            *self = self.rotate_cw();
        }
        if *self != Self::Original {
            let fg = p.ink_on(p.accent, p.selection);
            if ui
                .add(
                    egui::Button::new(design::mono_bold(self.short_label(), 11.5_f32).color(fg))
                    .small()
                    .fill(p.selection)
                    .stroke(egui::Stroke::new(0.75_f32, p.accent.gamma_multiply(0.45_f32)))
                    .corner_radius(4),
                )
                .on_hover_text("Reset view orientation to original (0°)")
                .clicked()
            {
                *self = Self::Original;
            }
        }

        *self != before
    }

    pub fn size(self, pixels: Vec2) -> Vec2 {
        match self {
            Self::Right | Self::Left => egui::vec2(pixels.y, pixels.x),
            Self::Original | Self::Half => pixels,
        }
    }

    /// `bounds` is already fitted to the turned size. Map its four corners back
    /// to the source texture without resampling, copying pixels, or mirroring.
    pub fn paint(self, painter: &Painter, texture: TextureId, bounds: Rect) {
        if !bounds.width().is_finite()
            || !bounds.height().is_finite()
            || bounds.width() <= 0.0_f32
            || bounds.height() <= 0.0_f32
        {
            return;
        }
        let uv = Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0_f32, 1.0_f32));
        let mut mesh = egui::Mesh::with_texture(texture);
        mesh.add_rect_with_uv(bounds, uv, Color32::WHITE);
        for v in &mut mesh.vertices {
            let (x, y) = (v.uv.x, v.uv.y);
            v.uv = match self {
                Self::Original => v.uv,
                Self::Right => egui::pos2(y, 1.0_f32 - x),
                Self::Half => egui::pos2(1.0_f32 - x, 1.0_f32 - y),
                Self::Left => egui::pos2(1.0_f32 - y, x),
            };
        }
        painter.add(mesh);
    }
}

fn pluralize(word: &str) -> String {
    if word.ends_with('s') || word.ends_with('x') || word.ends_with('z') {
        format!("{word}es")
    } else if let Some(stem) = word.strip_suffix('y') {
        if !stem.ends_with(['a', 'e', 'i', 'o', 'u']) {
            return format!("{stem}ies");
        }
        format!("{word}s")
    } else {
        format!("{word}s")
    }
}

fn format_count(n: usize) -> String {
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
