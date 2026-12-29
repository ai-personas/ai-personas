use super::*;
use ai_personas::neural::input_files::{CapturedFile, InputFiles};
mod amendment;
mod connection;
mod invitation;
mod resume;
mod resume_all;
pub(super) use resume::RecipientState;

#[derive(Default)]
pub(super) struct SourceFiles {
    picker: super::input_files::Picker,
    files: Vec<CapturedFile>,
}

pub(super) struct SourceEdition {
    reference: String,
    title: String,
    issuer: String,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Action {
    Message,
    Invite,
}

impl Action {
    fn title(self) -> &'static str {
        match self {
            Self::Message => "Write a message",
            Self::Invite => "Invite a persona",
        }
    }
}

struct ModalChrome {
    window_id: &'static str,
    category: &'static str,
    accent: Color32,
    default_w: f32,
    default_h: f32,
}

pub(super) enum Dialog {
    Resume(resume::Form),
    ResumeAll(resume_all::Form),
    Amendment(amendment::Form),
    Agreement(agreements::Form),
    ActivityState {
        work: String,
        expected: String,
        reopen: bool,
        reason: String,
    },
    Activity {
        social: bool,
        text: String,
        edition: Option<SourceEdition>,
        roster: invitation::Roster,
        sources: SourceFiles,
        retry: Option<(String, String)>,
    },
    Participation {
        work: String,
        title: String,
        action: Action,
        person: String,
        text: String,
        reply_to: Option<(String, String)>,
        sources: SourceFiles,
    },
    Persona {
        name: String,
        seed: String,
        provider: String,
    },
    Review(edition_review::Form),
    Settings(Box<connection::Form>),
    Render(super::render::RenderDialog),
}

impl Dialog {
    pub(super) fn activity(social: bool) -> Self {
        Self::Activity {
            social,
            text: String::new(),
            edition: None,
            roster: Default::default(),
            sources: SourceFiles::default(),
            retry: None,
        }
    }

    pub(super) fn from_edition(reference: &str, title: &str, issuer: &str) -> Self {
        let mut dialog = Self::activity(false);
        if let Self::Activity { edition, .. } = &mut dialog {
            *edition = Some(SourceEdition {
                reference: reference.into(),
                title: title.into(),
                issuer: issuer.into(),
            });
        }
        dialog
    }

    pub(super) fn persona(provider: &str) -> Self {
        Self::Persona {
            name: String::new(),
            seed: String::new(),
            provider: provider.into(),
        }
    }

    fn scroll_identity(&self) -> egui::Id {
        let id = egui::Id::new(std::mem::discriminant(self));
        match self {
            Self::Review(form) => id.with(&form.edition),
            Self::Amendment(form) => id.with(form.work()),
            Self::Participation {
                work,
                person,
                action,
                reply_to,
                ..
            } => id.with((work, person, action.title(), reply_to.as_ref().map(|r| &r.0))),
            Self::ActivityState {
                work,
                expected,
                reopen,
                ..
            } => id.with((work, expected, reopen)),
            Self::Activity { edition, .. } => id.with(edition.as_ref().map(|e| &e.reference)),
            Self::Agreement(form) => id.with(form.title()),
            Self::Settings(form) => id.with(form.active_tab),
            _ => id,
        }
    }

    fn title(&self) -> &str {
        match self {
            Self::ActivityState { reopen: true, .. } => "Reopen activity",
            Self::ActivityState { .. } => "End activity",
            Self::Activity { social: true, .. } => "New Evening Tea",
            Self::Activity {
                edition: Some(_), ..
            } => "New brief from edition",
            Self::Activity { .. } => "New task",
            Self::Participation { action, .. } => action.title(),
            Self::Resume(_) => "Review participation",
            Self::ResumeAll(_) => "Resume all personas",
            Self::Persona { .. } => "New persona",
            Self::Review(_) => "Review delivery",
            Self::Amendment(_) => "Amend the brief",
            Self::Agreement(form) => form.title(),
            Self::Settings(_) => "Workspace settings",
            Self::Render(_) => "Render OpenSCAD project",
        }
    }

    fn chrome(&self, app: &App, pal: theme::Palette) -> ModalChrome {
        match self {
            Self::Settings(_) => ModalChrome {
                window_id: "studio-workspace-settings",
                category: "STUDIO",
                accent: theme::ACCENT,
                default_w: 680.0_f32,
                default_h: 660.0_f32,
            },
            Self::Activity { social: true, .. } => ModalChrome {
                window_id: "studio-invitation",
                category: "OFF-DUTY FELLOWSHIP · NO DELIVERABLES",
                accent: Color32::from_rgb(76, 174, 140),
                default_w: 600.0_f32,
                default_h: 632.0_f32,
            },
            Self::Activity {
                edition: Some(_), ..
            } => ModalChrome {
                window_id: "studio-invitation",
                category: "EDITION BRIEF · VERBATIM COMMISSION",
                accent: theme::ACCENT,
                default_w: 600.0_f32,
                default_h: 645.0_f32,
            },
            Self::Activity { .. } => ModalChrome {
                window_id: "studio-invitation",
                category: "VERBATIM COMMISSION · VOLUNTARY ACCEPTANCE",
                accent: theme::ACCENT,
                default_w: 600.0_f32,
                default_h: 632.0_f32,
            },
            Self::Participation {
                action: Action::Message,
                ..
            } => ModalChrome {
                window_id: "studio-message",
                category: "MESSAGE",
                accent: TEAL,
                default_w: 520.0_f32,
                default_h: 460.0_f32,
            },
            Self::Participation {
                action: Action::Invite,
                ..
            } => ModalChrome {
                window_id: "studio-invite",
                category: "INVITATION",
                accent: theme::ACCENT,
                default_w: 540.0_f32,
                default_h: 540.0_f32,
            },
            Self::Resume(_) => ModalChrome {
                window_id: "studio-participation-choice",
                category: "CONTINUATION",
                accent: pal.amber,
                default_w: 520.0_f32,
                default_h: 500.0_f32,
            },
            Self::ResumeAll(_) => ModalChrome {
                window_id: "studio-resume-all",
                category: "CONTINUATION",
                accent: pal.amber,
                default_w: 520.0_f32,
                default_h: 500.0_f32,
            },
            Self::Persona { name, .. } => ModalChrome {
                window_id: "studio-new-persona",
                category: "BIRTH SANCTUM · BEHIND THE CURTAIN",
                accent: app
                    .resolve_new_persona_id(name)
                    .as_deref()
                    .map(persona_color)
                    .unwrap_or(PURPLE),
                default_w: 580.0_f32,
                default_h: 748.0_f32,
            },
            Self::ActivityState { reopen, .. } => ModalChrome {
                window_id: "studio-activity-state",
                category: "LIFECYCLE",
                accent: if *reopen { theme::GREEN } else { theme::CORAL },
                default_w: 510.0_f32,
                default_h: 440.0_f32,
            },
            Self::Review(_) => ModalChrome {
                window_id: "studio-delivery-review",
                category: "DELIVERY",
                accent: theme::GREEN,
                default_w: 540.0_f32,
                default_h: 580.0_f32,
            },
            Self::Amendment(_) => ModalChrome {
                window_id: "studio-amendment",
                category: "BRIEF",
                accent: theme::ACCENT,
                default_w: 540.0_f32,
                default_h: 580.0_f32,
            },
            Self::Agreement(_) => ModalChrome {
                window_id: "studio-agreement",
                category: "AGREEMENT",
                accent: TEAL,
                default_w: 540.0_f32,
                default_h: 580.0_f32,
            },
            Self::Render(_) => ModalChrome {
                window_id: "studio-render",
                category: "RENDER",
                accent: PURPLE,
                default_w: 530.0_f32,
                default_h: 560.0_f32,
            },
        }
    }

    fn is_clean_for_scrim_dismiss(&self) -> bool {
        match self {
            Self::Settings(form) => form.is_clean(),
            Self::Activity { text, sources, .. } => {
                text.trim().is_empty() && sources.files.is_empty() && !sources.picker.busy()
            }
            Self::Participation { text, sources, .. } => {
                text.trim().is_empty() && sources.files.is_empty() && !sources.picker.busy()
            }
            Self::Persona { name, seed, .. } => name.trim().is_empty() && seed.trim().is_empty(),
            Self::ActivityState { reason, .. } => reason.trim().is_empty(),
            Self::Resume(form) => form.is_clean(),
            Self::ResumeAll(form) => form.is_clean(),
            Self::Amendment(_) | Self::Review(_) | Self::Agreement(_) | Self::Render(_) => false,
        }
    }
}

// Same submission, same receipt. Changes to the terms, verdict or other
// submitted contents are a new intent, even while the form stays open.
fn request_key(
    prefix: &str,
    command: &Command,
    prior: &mut Option<(String, String)>,
) -> ai_personas::neural::Result<String> {
    let hash = ai_personas::store::sha256_bytes(&serde_json::to_vec(command)?);
    if let Some((_, key)) = prior.as_ref().filter(|(old, _)| old == &hash) {
        return Ok(key.clone());
    }
    let key = ai_personas::neural::id(prefix)?;
    *prior = Some((hash, key.clone()));
    Ok(key)
}

const SUBMIT_SHORTCUT: egui::KeyboardShortcut =
    egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::Enter);
const SETTINGS_SUBMITTING_LABEL_ID: &str = "studio-settings-submitting-label";

fn consume_submit_shortcut(ui: &Ui, app: &App, enabled: bool) -> bool {
    enabled
        && ui.is_enabled()
        && !app.workspace_find.open
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.ctx().memory(|m| m.top_modal_layer().is_none())
        && ui.input_mut(|i| i.consume_shortcut(&SUBMIT_SHORTCUT))
}

fn placeholder_color(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(112, 117, 128)
    } else {
        Color32::from_rgb(104, 98, 88)
    }
}

fn multiline(ui: &mut Ui, value: &mut String, hint: &str) -> egui::Response {
    let dark = ui.visuals().dark_mode;
    ui.add(
        egui::TextEdit::multiline(value)
            .hint_text(RichText::new(hint).color(placeholder_color(dark)))
            .desired_rows(4)
            .desired_width(f32::INFINITY),
    )
}

/// Human operator emblem strictly using `Icon::People` inside a studio squircle housing.
fn human_crest(ui: &mut Ui, size: f32) {
    let p = theme::palette(ui);
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    let radius = (size * 0.24_f32).round().clamp(3.0_f32, 8.0_f32) as u8;
    ui.painter().rect_filled(rect, radius, p.header);
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(0.85_f32, p.border),
        egui::StrokeKind::Inside,
    );
    theme::paint_icon(
        ui.painter(),
        rect.shrink((size * 0.22_f32).max(2.5_f32)),
        Icon::People,
        p.ink_on(p.muted, p.header),
    );
}

/// Resolve the human-readable transport profile label for a persona's provider settings.
fn provider_route_label(settings: &Value) -> Option<&'static str> {
    settings["evidence"]["transport_profile"]
        .as_str()
        .and_then(crate::desktop::providers::transport_label)
        .or_else(|| {
            serde_json::from_value::<ai_personas::provider::AccessMode>(settings["mode"].clone())
                .ok()
                .and_then(|mode| crate::desktop::providers::transport_label(mode.profile()))
        })
}

/// Editorial form field label in real Inter SemiBold sized cleanly beneath the 22px display header.
fn form_label(ui: &mut Ui, text: &str) -> egui::Response {
    let p = theme::palette(ui);
    ui.label(design::semibold(text, 13.5_f32).color(p.text))
}

/// Crisp tracked monospace micro-badge with calibrated opaque surface wash and WCAG AA ink.
fn modal_pill(ui: &mut Ui, text: &str, tone: Color32) {
    let p = theme::palette(ui);
    let fill = p.wash(tone);
    let ink = p.ink_on(tone, fill);
    let border = p.border_for(tone);
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, border))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .corner_radius(4)
        .show(ui, |ui| {
            ui.label(
                design::mono_bold(text, 11.0_f32)
                    .extra_letter_spacing(0.35_f32)
                    .color(ink),
            );
        });
}

/// Frameless editorial context callout with a crisp left accent rule (no nested box chrome).
fn editorial_quote(ui: &mut Ui, accent: Color32, body: impl FnOnce(&mut Ui)) {
    let p = theme::palette(ui);
    let resp = egui::Frame::new()
        .fill(Color32::TRANSPARENT)
        .inner_margin(egui::Margin {
            left: 12,
            right: 2,
            top: 2,
            bottom: 2,
        })
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 14.0_f32).max(1.0_f32));
            body(ui);
        })
        .response;
    let r = resp.rect;
    if r.height() > 2.0_f32 {
        let bar = egui::Rect::from_min_max(
            egui::pos2(r.left() + 1.0_f32, r.top() + 2.0_f32),
            egui::pos2(r.left() + 3.5_f32, r.bottom() - 2.0_f32),
        );
        ui.painter()
            .rect_filled(bar, 1.5_f32, p.ink_on(accent, p.panel));
    }
}

/// Tinted inline alert / warning strip with opaque surface wash and guaranteed WCAG AA contrast.
fn modal_notice(ui: &mut Ui, tone: Color32, text: &str) {
    let p = theme::palette(ui);
    let fill = p.wash(tone);
    let ink = p.ink_on(tone, fill);
    let border = p.border_for(tone);
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.8_f32, border))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add(
                egui::Label::new(
                    RichText::new(text)
                        .size(theme::SMALL_TEXT)
                        .color(ink),
                )
                .wrap(),
            );
        });
}

fn dialog_contents(
    ui: &mut Ui,
    scroll: bool,
    identity: egui::Id,
    fresh: bool,
    max_height: f32,
    show: impl FnOnce(&mut Ui),
) {
    if scroll {
        let clamped_max_h = max_height.max(72.0_f32);
        let mut area = egui::ScrollArea::vertical().id_salt(identity);
        if fresh {
            area = area.vertical_scroll_offset(0.0_f32);
        }
        area.max_height(clamped_max_h)
            .min_scrolled_height(clamped_max_h.min(64.0_f32))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                show(ui);
                ui.add_space(6.0_f32);
            });
    } else {
        show(ui);
    }
}

impl App {
    pub(super) fn open_workspace_settings(&mut self) {
        if self.dialog.is_none() {
            self.dialog = Some(Dialog::Settings(Box::new(connection::Form::new(self))));
        } else if !matches!(self.dialog, Some(Dialog::Settings(_))) {
            self.notice = "Close the current form before opening settings. To keep the draft, open another operator desk from the command palette (⌘K).".into();
        }
    }

    /// Deterministically resolve the exact persona handle (`^[a-z0-9][a-z0-9_-]*$`)
    /// sent to `Command::AddPersona`, disambiguating collisions with existing persona
    /// heads (active or retired) so crystal geometry, hue, and `@handle` match 100%
    /// before and after birth.
    fn resolve_new_persona_id(&self, raw_name: &str) -> Option<String> {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let existing: std::collections::HashSet<&str> = self
            .records("personas")
            .iter()
            .filter_map(|r| r["body"]["id"].as_str())
            .filter(|id| !id.is_empty())
            .collect();
        let slug = crate::desktop::start::slugify_persona_name(trimmed);
        let base = if slug.is_empty() {
            let mut hash: u32 = 0x811c_9dc5;
            for b in trimmed.as_bytes() {
                hash ^= u32::from(*b);
                hash = hash.wrapping_mul(0x0100_0193);
            }
            format!("persona-{hash:06x}")
        } else if matches!(slug.as_str(), "user" | "system" | "all") {
            format!("{slug}-persona")
        } else {
            slug
        };
        if !existing.contains(base.as_str()) {
            return Some(base);
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{base}-{n}");
            if !existing.contains(candidate.as_str()) {
                return Some(candidate);
            }
            n += 1;
        }
    }

    pub(super) fn resume_all_button(&self, ui: &mut Ui) -> bool {
        let open = self
            .records("work")
            .iter()
            .any(|r| r["body"]["id"] == self.work && r["body"]["phase"] == "open");
        let available = open && resume::any_available(self);
        ui.add_enabled(
            available && !self.busy && self.dialog.is_none(),
            egui::Button::new("Resume all…"),
        )
        .on_hover_text(
            "Review everyone waiting or stopped in this activity before requesting new decisions.",
        )
        .on_disabled_hover_text(if available {
            "Finish the current action or close its form first."
        } else {
            "No waiting or stopped participants are available to resume in this activity."
        })
        .clicked()
    }

    pub(super) fn review_resume_all(&mut self) {
        self.error = None;
        self.dialog = Some(Dialog::ResumeAll(resume_all::Form::open(self)));
    }

    pub(super) fn resume_dialog(&self) -> Dialog {
        Dialog::Resume(resume::Form::new(self))
    }

    pub(super) fn review_continuation(&mut self, choice: resume::Choice) -> bool {
        if self.dialog.is_some() || self.busy {
            return false;
        }
        if let Some(form) = resume::Form::review(self, choice) {
            self.error = None;
            self.dialog = Some(Dialog::Resume(form));
            true
        } else {
            self.notice = "The selected participation changed. Nothing was requested.".into();
            false
        }
    }

    pub(super) fn amend_brief(&mut self) {
        if let Some(form) = amendment::Form::open(self) {
            self.dialog = Some(Dialog::Amendment(form));
            self.error = None;
        } else {
            self.error = Some("No current open brief is available for this activity.".into());
        }
    }

    fn can_address(&self, work: &str, action: Action, id: &str) -> bool {
        if action == Action::Invite
            && self.records("personas").iter().any(|r| {
                let body = &r["body"];
                s(body, "id") == id
                    && (s(body, "lifecycle") == "retired" || body["retired"] == true)
            })
        {
            return false;
        }
        let member = self
            .records("participation")
            .iter()
            .map(|r| &r["body"])
            .find(|p| p["work"] == work && p["persona"] == id);
        match action {
            Action::Invite => member.is_none_or(|p| {
                p["declined"] == true
                    || p["departure"].is_string()
                    || p["departure"].is_object()
                    || p["closed_by_activity"].is_string()
            }),
            Action::Message => member.is_some_and(|p| {
                p["declined"] != true
                    && !p["departure"].is_string()
                    && !p["departure"].is_object()
                    && !p["closed_by_activity"].is_string()
            }),
        }
    }

    pub(super) fn participation_dialog(&self, action: Action) -> Dialog {
        // Pick a starting address once. A live refresh may disable the draft,
        // but must not decide that its text or attachments are for somebody else.
        let person = self
            .records("personas")
            .iter()
            .map(|r| s(&r["body"], "id"))
            .filter(|id| self.can_address(&self.work, action, id))
            .min_by_key(|id| *id != self.persona)
            .unwrap_or_default()
            .to_owned();
        Dialog::Participation {
            work: self.work.clone(),
            title: self.task_title().into(),
            action,
            person,
            text: String::new(),
            reply_to: None,
            sources: SourceFiles::default(),
        }
    }

    pub(super) fn review_controls(&mut self, ui: &mut Ui, reference: &str, title: &str) {
        let basis = &self.snapshot.status["delivery_mandates"][reference];
        if basis["same_revision"] == false {
            ui.small("The brief changed after this delivery.")
                .on_hover_text(format!(
                    "Delivered under {}\nCurrent brief {}",
                    s(basis, "delivered_under"),
                    s(basis, "current_brief")
                ));
        }
        let review = &self.snapshot.status["delivery_reviews"][reference];
        if edition_review::summary(ui, review) {
            let reason = s(review, "reason");
            if !reason.trim().is_empty() {
                document::message_markdown(ui, reason);
            }
        } else {
            ui.small("No operator review recorded");
        }
        let history = if review["decision_count"].as_u64().unwrap_or(0) > 0 {
            "Decisions & findings…"
        } else {
            "Package findings…"
        };
        if ui.small_button(history).clicked() {
            self.package_reviews
                .open(ui.ctx(), &self.root, &self.work, Some(reference));
        }
        if ui.small_button("Review delivery…").clicked() {
            if let Some(form) = edition_review::Form::open(self, reference, title) {
                self.error = None;
                self.dialog = Some(Dialog::Review(form));
            } else {
                self.error =
                    Some("The issuing or current brief is unavailable for this edition.".into());
            }
        }
    }

    pub(super) fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.dialog.take() else {
            self.dialog_scroll_identity = None;
            return;
        };
        if let Dialog::Activity { social, roster, .. } = &mut draft {
            roster.ensure_initialized(self, *social);
        }
        if !self.submitting_dialog {
            ctx.data_mut(|d| {
                d.remove_temp::<&'static str>(egui::Id::new(SETTINGS_SUBMITTING_LABEL_ID));
            });
        }
        let scroll_identity = draft.scroll_identity();
        let fresh = self.dialog_scroll_identity != Some(scroll_identity);
        self.dialog_scroll_identity = Some(scroll_identity);
        let mut open = true;
        let mut close_clicked = false;
        let mut command = None;
        let mut resume_batch: Vec<Command> = Vec::new();
        let mut start_workspace = false;

        let pal = theme::Palette::new(ctx.style().visuals.dark_mode);
        let chrome = draft.chrome(self, pal);
        const MODAL_FRAME_MARGIN: i8 = 16;
        let frame_pad = f32::from(MODAL_FRAME_MARGIN) * 2.0_f32 + 2.0_f32;
        let bounds = ctx.content_rect();
        let invitation = matches!(draft, Dialog::Activity { .. });
        let invite_participation = matches!(
            draft,
            Dialog::Participation {
                action: Action::Invite,
                ..
            }
        );
        let is_settings = matches!(draft, Dialog::Settings(_));
        let show_invitation_address_bar = match &draft {
            Dialog::Activity { roster, .. } => {
                !roster.selected.is_empty() || self.records("personas").len() > 8
            }
            _ => false,
        };
        let max_w = (bounds.width() - 28.0_f32).max(1.0_f32);
        let max_outer_h = (bounds.height() - 48.0_f32)
            .max(360.0_f32)
            .min((bounds.height() - 16.0_f32).max(160.0_f32));
        let max_content_h = (max_outer_h - frame_pad).max(96.0_f32);
        let settings_colab_action = matches!(
            &draft,
            Dialog::Settings(form) if form.has_colab_action_required()
        );
        let persona_studio_held = matches!(draft, Dialog::Persona { .. })
            && self.records("controls").iter().any(|c| {
                matches!(s(c, "scope"), "global" | "admission") && c["state"] != "running"
            });
        let footer_reserve = 64.0_f32
            + if show_invitation_address_bar {
                64.0_f32
            } else if invitation || invite_participation {
                32.0_f32
            } else {
                0.0_f32
            }
            + if self.submitting_dialog { 32.0_f32 } else { 0.0_f32 }
            + if self.error.is_some() { 64.0_f32 } else { 0.0_f32 }
            + if settings_colab_action { 58.0_f32 } else { 0.0_f32 }
            + if persona_studio_held { 58.0_f32 } else { 0.0_f32 };
        let header_reserve = if is_settings { 104.0_f32 } else { 66.0_f32 };
        let scroll_max_h = (max_content_h - header_reserve - footer_reserve).max(72.0_f32);

        let title: String = if max_w < 360.0_f32 {
            match &draft {
                Dialog::Settings(_) => "Settings",
                Dialog::Resume(_) => "Participation",
                Dialog::ResumeAll(_) => "Resume all",
                Dialog::Review(_) => "Review",
                Dialog::Agreement(_) => "Agreement",
                Dialog::Activity { social: true, .. } => "Evening Tea",
                Dialog::Participation {
                    action: Action::Message,
                    ..
                } => "Message",
                Dialog::Amendment(_) => "Amend brief",
                Dialog::Participation {
                    action: Action::Invite,
                    ..
                } => "Invite",
                Dialog::Activity {
                    edition: Some(_), ..
                } => "New brief",
                Dialog::Render(_) => "Render project",
                _ => draft.title(),
            }
        } else {
            draft.title()
        }
        .to_owned();

        struct FooterState {
            primary_label: Option<String>,
            primary_enabled: bool,
            primary_danger: bool,
            primary_tone: Option<Color32>,
            primary_hover: Option<String>,
            primary_disabled_hover: Option<String>,
            colab_action_required: Option<String>,
            secondary_label: Option<&'static str>,
            secondary_enabled: bool,
            shortcut_hint: Option<&'static str>,
            shortcut_submit: bool,
            invitation_detail: Option<&'static str>,
            invitation_detail_held: bool,
            invitation_can_start: bool,
            cancel_label: &'static str,
        }
        let mut footer = FooterState {
            primary_label: None,
            primary_enabled: false,
            primary_danger: false,
            primary_tone: None,
            primary_hover: None,
            primary_disabled_hover: None,
            colab_action_required: None,
            secondary_label: None,
            secondary_enabled: false,
            shortcut_hint: None,
            shortcut_submit: false,
            invitation_detail: None,
            invitation_detail_held: false,
            invitation_can_start: false,
            cancel_label: "Cancel",
        };

        let operator_desk_open = ctx.memory(|m| {
            let desk_layer =
                egui::LayerId::new(egui::Order::Foreground, egui::Id::new("operator-desk"));
            m.areas()
                .visible_layer_ids()
                .into_iter()
                .any(|layer| layer == desk_layer)
        });
        let allow_scrim =
            draft.is_clean_for_scrim_dismiss() && !self.workspace_find.open && !operator_desk_open;
        let allow_escape = !self.workspace_find.open && !operator_desk_open;
        let mut spec = design::ModalSheetSpec::new(chrome.window_id, title.as_str())
            .subtitle(chrome.category)
            .surface(design::ModalSurface::Panel)
            .accent(chrome.accent)
            .inner_margin(egui::Margin::same(MODAL_FRAME_MARGIN))
            .default_size(egui::vec2(chrome.default_w, chrome.default_h))
            .min_size(egui::vec2(1.0_f32, 1.0_f32))
            .max_size(egui::vec2(max_w, max_content_h))
            .dismissible(!self.busy)
            .close_on_scrim(allow_scrim)
            .close_on_escape(allow_escape)
            .escape_while_typing(true);
        spec.order = egui::Order::Foreground;
        spec.resizable = false;

        let mut active_scroll_identity = scroll_identity;
        design::modal_sheet(ctx, &mut open, spec, |ui| {
                let p = theme::palette(ui);

                let tab_changed = if let Dialog::Settings(form) = &mut draft {
                    form.show_tabs(ui)
                } else {
                    false
                };
                if tab_changed {
                    active_scroll_identity = draft.scroll_identity();
                }
                let body_fresh = fresh || tab_changed;

                let body_max_h = (ui.available_height()
                    - footer_reserve
                    - ui.spacing().item_spacing.y
                    - 4.0_f32)
                    .min(scroll_max_h)
                    .max(72.0_f32);
                dialog_contents(ui, true, active_scroll_identity, body_fresh, body_max_h, |ui| {
                    if let Dialog::Settings(form) = &mut draft {
                        let outcome = form.show_body(ui, ctx, self);
                        command = outcome.immediate_command;
                        if command.is_some() {
                            start_workspace = outcome.start_workspace;
                        }
                        if let Some(archive) = outcome.backup_path {
                            self.command(
                                ctx,
                                Command::Backup {
                                    archive,
                                    allow_secrets: false,
                                },
                            );
                        }
                        let settings_shortcut = consume_submit_shortcut(
                            ui,
                            self,
                            outcome.primary_label.is_some() && outcome.primary_enabled,
                        );
                        footer.primary_label = outcome.primary_label;
                        footer.primary_enabled = outcome.primary_enabled;
                        footer.primary_hover = outcome.primary_hover;
                        footer.primary_disabled_hover = outcome.primary_disabled_hover;
                        footer.colab_action_required = outcome.colab_action_required;
                        if footer.primary_label.is_some() {
                            footer.shortcut_hint = Some("to apply");
                            footer.shortcut_submit = settings_shortcut;
                        }
                        footer.cancel_label = "Close";
                    } else {
                        ui.add_enabled_ui(!self.busy, |ui| match &mut draft {
                        Dialog::Activity {
                            social,
                            text,
                            roster,
                            sources,
                            edition,
                            ..
                        } => {
                            let inv = invitation::show_body(
                                self,
                                ui,
                                social,
                                text,
                                roster,
                                sources,
                                edition.as_ref(),
                                fresh,
                            );
                            footer.primary_label = Some(inv.action.to_owned());
                            footer.primary_enabled = inv.eligible;
                            footer.primary_tone = inv.primary_tone;
                            footer.primary_disabled_hover =
                                inv.disabled_hover.map(str::to_owned);
                            footer.secondary_label =
                                inv.can_start.then_some("Save without starting");
                            footer.secondary_enabled = inv.eligible;
                            footer.shortcut_hint = Some("to submit");
                            footer.shortcut_submit = inv.shortcut_submit;
                            footer.invitation_detail = Some(inv.detail);
                            footer.invitation_detail_held = inv.detail_is_held;
                            footer.invitation_can_start = inv.can_start;
                        }
                        Dialog::Persona {
                            name,
                            seed,
                            provider,
                        } => {
                            let trimmed_name = name.trim();
                            let resolved_id = self.resolve_new_persona_id(trimmed_name);
                            let preview_key = resolved_id.as_deref().unwrap_or("new-persona");
                            let preview_hue = resolved_id
                                .as_deref()
                                .map(persona_color)
                                .unwrap_or(PURPLE);
                            let has_provider_before = self
                                .records("personas")
                                .iter()
                                .any(|p| p["body"]["id"] == *provider);
                            let shortcut_submit = consume_submit_shortcut(
                                ui,
                                self,
                                !trimmed_name.is_empty()
                                    && !seed.trim().is_empty()
                                    && has_provider_before,
                            );
                            let matched_preset = crate::desktop::start::preset_for_profile(seed);
                            let p = theme::palette(ui);
                            let dark = ui.visuals().dark_mode;
                            let hue_ink = p.ink_on(preview_hue, p.panel);

                            // Live Optical Astrolabe Birth Sanctum Stage
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 14.0_f32;
                                let (sig_rect, sig_resp) = ui.allocate_exact_size(
                                    egui::Vec2::splat(64.0_f32),
                                    egui::Sense::hover(),
                                );
                                let mut spec = design::PersonaSigilSpec::seeded(preview_key);
                                spec.housing = design::SigilHousing::Medallion;
                                spec.compass_ring = false;
                                spec.epoch = 0;
                                design::persona_sigil(
                                    ui,
                                    sig_rect,
                                    preview_key,
                                    preview_hue,
                                    &spec,
                                );
                                sig_resp.on_hover_text(
                                    "Live Optical Astrolabe sigil · exact handle and crystal committed at birth, evolving across character epochs",
                                );
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 3.0_f32;
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 7.0_f32;
                                        ui.label(design::caption(
                                            "Live astrolabe sigil",
                                            p.muted_subtle(),
                                        ));
                                        if let Some(ref handle) = resolved_id {
                                            ui.label(
                                                design::mono_bold(
                                                    format!("@{handle}"),
                                                    11.0_f32,
                                                )
                                                .color(hue_ink),
                                            );
                                        }
                                    });
                                    let display_name = if trimmed_name.is_empty() {
                                        design::italic("Untitled persona", theme::HEADING_TEXT)
                                            .color(p.muted_subtle())
                                    } else {
                                        design::semibold(trimmed_name, theme::HEADING_TEXT)
                                            .color(hue_ink)
                                    };
                                    ui.add(egui::Label::new(display_name).truncate());
                                    let trait_line = if let Some(preset) = matched_preset {
                                        format!(
                                            "{} · ↑ {} · ↓ {}",
                                            preset.temperament, preset.drives, preset.restraints
                                        )
                                    } else {
                                        "Deterministic E0 seed crystal · exact @handle & hue preserved at birth"
                                            .to_owned()
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(trait_line)
                                                .size(12.0_f32)
                                                .color(p.muted_subtle()),
                                        )
                                        .wrap(),
                                    );
                                });
                            });

                            // 3-Beat Curtain of Birth Ribbon (E0 -> E1 Forge Compass -> E1 Adopt & Retire Seed)
                            ui.add_space(8.0_f32);
                            let ribbon_bg = if dark {
                                p.plinth.lerp_to_gamma(Color32::from_rgb(24, 21, 28), 0.50_f32)
                            } else {
                                p.field
                            };
                            egui::Frame::new()
                                .fill(ribbon_bg)
                                .stroke(Stroke::new(0.85_f32, p.border_for(preview_hue)))
                                .corner_radius(7)
                                .inner_margin(egui::Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                                        modal_pill(ui, "E0 Curtain Closed", preview_hue);
                                        ui.label(
                                            RichText::new("→")
                                                .size(11.5_f32)
                                                .color(p.muted_subtle()),
                                        );
                                        modal_pill(ui, "E1 Forge Compass", PURPLE);
                                        ui.label(
                                            RichText::new("→")
                                                .size(11.5_f32)
                                                .color(p.muted_subtle()),
                                        );
                                        modal_pill(ui, "E1 Adopt & Retire Seed", p.amber);
                                    });
                                });

                            ui.add_space(10.0_f32);
                            design::divider_h(ui);
                            ui.add_space(10.0_f32);

                            // Editorial name field with baseline-locked "Start from temperament ▾" menu
                            let mut name_label_id = None;
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let menu_label = if let Some(preset) = matched_preset {
                                            format!("Temperament: {} ▾", preset.name)
                                        } else {
                                            "Start from temperament ▾".to_owned()
                                        };
                                        ui.menu_button(
                                            design::medium(menu_label, 12.5_f32)
                                                .color(p.muted),
                                            |ui| {
                                                ui.with_layout(
                                                    egui::Layout::top_down(egui::Align::LEFT),
                                                    |ui| {
                                                        ui.set_min_width(270.0_f32);
                                                        design::quiet_section_label(
                                                            ui,
                                                            "Built-in temperaments",
                                                        );
                                                        ui.add_space(4.0_f32);
                                                        for preset in
                                                            crate::desktop::start::TEMPERAMENT_PRESETS
                                                        {
                                                            let selected = matched_preset
                                                                .is_some_and(|m| {
                                                                    m.name == preset.name
                                                                });
                                                            let slug = crate::desktop::start::slugify_persona_name(
                                                                preset.name,
                                                            );
                                                            let hue = persona_color(&slug);
                                                            let preset_ink = p.ink(hue);
                                                            let mut picked = false;
                                                            ui.horizontal(|ui| {
                                                                ui.spacing_mut().item_spacing.x =
                                                                    7.0_f32;
                                                                let (sr, sr_resp) = ui
                                                                    .allocate_exact_size(
                                                                        egui::Vec2::splat(20.0_f32),
                                                                        egui::Sense::click(),
                                                                    );
                                                                let spec =
                                                                    design::PersonaSigilSpec::seeded(
                                                                        &slug,
                                                                    );
                                                                design::persona_sigil(
                                                                    ui, sr, &slug, hue, &spec,
                                                                );
                                                                let entry = if selected {
                                                                    format!(
                                                                        "✓ {} · {}",
                                                                        preset.name,
                                                                        preset.temperament
                                                                    )
                                                                } else {
                                                                    format!(
                                                                        "{} · {}",
                                                                        preset.name,
                                                                        preset.temperament
                                                                    )
                                                                };
                                                                let resp = ui
                                                                    .selectable_label(
                                                                        selected,
                                                                        design::semibold(
                                                                            entry,
                                                                            13.0_f32,
                                                                        )
                                                                        .color(if selected {
                                                                            p.text
                                                                        } else {
                                                                            preset_ink
                                                                        }),
                                                                    )
                                                                    .on_hover_cursor(
                                                                        egui::CursorIcon::PointingHand,
                                                                    )
                                                                    .on_hover_text(preset.traits);
                                                                if sr_resp
                                                                    .on_hover_cursor(
                                                                        egui::CursorIcon::PointingHand,
                                                                    )
                                                                    .clicked()
                                                                    || resp.clicked()
                                                                {
                                                                    picked = true;
                                                                }
                                                            });
                                                            if picked {
                                                                *name = preset.name.to_owned();
                                                                *seed = preset.profile.to_owned();
                                                                ui.close();
                                                            }
                                                        }
                                                    },
                                                );
                                            },
                                        );
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                name_label_id =
                                                    Some(form_label(ui, "Persona name").id);
                                            },
                                        );
                                    },
                                );
                            });
                            let mut name_resp = ui.add(
                                egui::TextEdit::singleline(name)
                                    .hint_text(
                                        RichText::new("Name this persona…")
                                            .color(placeholder_color(dark)),
                                    )
                                    .desired_width(f32::INFINITY),
                            );
                            if let Some(id) = name_label_id {
                                name_resp = name_resp.labelled_by(id);
                            }
                            if fresh {
                                name_resp.request_focus();
                            }

                            ui.add_space(8.0_f32);
                            let char_label = form_label(
                                ui,
                                "Attributed Seed Portrait (E0 · retired after E1 adoption)",
                            );
                            ui.add(
                                egui::TextEdit::multiline(seed)
                                    .hint_text(
                                        RichText::new(
                                            "Author contrastive OCEAN + VAD drives AND restraints (what they push on, what they hold back on). No job titles or fake memories — retired to archive once Epoch 1 (E1) is adopted…",
                                        )
                                        .color(placeholder_color(dark)),
                                    )
                                    .desired_rows(4)
                                    .desired_width(f32::INFINITY),
                            )
                            .labelled_by(char_label.id);
                            ui.add_space(3.0_f32);
                            ui.label(
                                RichText::new(
                                    "Private birth room · seed is retired to archive after Epoch 1 (E1) adoption and never injected as a hidden prompt.",
                                )
                                .size(11.5_f32)
                                .color(p.muted_subtle()),
                            );

                            ui.add_space(8.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(
                                                "Private 18→12 compass · zero weights copied",
                                            )
                                            .size(11.5_f32)
                                            .color(p.muted_subtle()),
                                        );
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                form_label(ui, "Shared reasoning engine");
                                            },
                                        );
                                    },
                                );
                            });
                            let has_provider = self.choose_person(ui, provider, None, |_| true);
                            if let Some(person) = self
                                .records("personas")
                                .iter()
                                .find(|p| p["body"]["id"] == *provider)
                            {
                                let settings = &person["body"]["provider"];
                                let model = s(settings, "model");
                                let effort = s(settings, "effort");
                                let route = provider_route_label(settings).unwrap_or("");
                                if !model.is_empty() || !effort.is_empty() || !route.is_empty() {
                                    let p = theme::palette(ui);
                                    ui.add_space(5.0_f32);
                                    egui::Frame::new()
                                        .fill(p.field)
                                        .stroke(Stroke::new(0.85_f32, p.hairline))
                                        .corner_radius(6)
                                        .inner_margin(egui::Margin::symmetric(9, 6))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing =
                                                    egui::vec2(7.0_f32, 4.0_f32);
                                                if !model.is_empty() {
                                                    modal_pill(ui, model, TEAL);
                                                }
                                                if !effort.is_empty() {
                                                    let effort_label = if effort == "default" {
                                                        "default".to_owned()
                                                    } else {
                                                        format!("{effort} reasoning")
                                                    };
                                                    modal_pill(ui, &effort_label, p.amber);
                                                }
                                                if !route.is_empty() {
                                                    ui.label(
                                                        RichText::new(route)
                                                            .size(12.0_f32)
                                                            .color(p.muted_subtle()),
                                                    );
                                                }
                                            });
                                        });
                                }
                            }
                            ui.add_space(6.0_f32);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "New personas enter the studio quietly — they are not invited to any room or activity until you or a colleague invite them.",
                                    )
                                    .size(12.0_f32)
                                    .color(theme::palette(ui).muted_subtle()),
                                )
                                .wrap(),
                            );
                            footer.primary_label = Some("Create persona".to_owned());
                            footer.primary_enabled =
                                !name.trim().is_empty() && !seed.trim().is_empty() && has_provider;
                            footer.primary_disabled_hover = if name.trim().is_empty()
                                || seed.trim().is_empty()
                            {
                                Some("Enter a persona name and E0 seed portrait first.".to_owned())
                            } else if !has_provider {
                                Some("Select a shared reasoning engine profile.".to_owned())
                            } else {
                                None
                            };
                            footer.shortcut_hint = Some("to submit");
                            footer.shortcut_submit = shortcut_submit;
                            if persona_studio_held {
                                footer.invitation_detail = Some(
                                    "Studio scheduling is paused — creating this persona records their E0 seed behind the curtain without waking the runner until you resume.",
                                );
                                footer.invitation_detail_held = true;
                            }
                        }
                        Dialog::ActivityState {
                            work,
                            expected,
                            reopen,
                            reason,
                        } => {
                            let activity_name = self.work_name(work);
                            let tone = if *reopen {
                                theme::GREEN
                            } else {
                                theme::CORAL
                            };
                            editorial_quote(ui, tone, |ui| {
                                let p = theme::palette(ui);
                                if !activity_name.is_empty() && activity_name != *work {
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(
                                                document::excerpt(&activity_name, 96),
                                                14.5_f32,
                                            )
                                            .color(p.text),
                                        )
                                        .wrap(),
                                    )
                                    .on_hover_text(&activity_name);
                                    ui.add_space(3.0_f32);
                                }
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(if *reopen {
                                            "Reopening allows fresh invitations. Each participant chooses whether to return."
                                        } else {
                                            "Ending this activity closes participation and releases unfinished outcomes. The closure records remaining duties and outstanding effects."
                                        })
                                        .size(theme::SMALL_TEXT)
                                        .color(p.muted),
                                    )
                                    .wrap(),
                                );
                                if !expected.trim().is_empty() {
                                    let basis = expected
                                        .rsplit_once('@')
                                        .map(|(_, rev)| rev.trim())
                                        .filter(|rev| !rev.is_empty())
                                        .map_or_else(
                                            || "current brief".to_owned(),
                                            |rev| format!("brief {rev}"),
                                        );
                                    ui.add_space(4.0_f32);
                                    ui.horizontal_wrapped(|ui| {
                                        modal_pill(ui, &basis, tone);
                                    })
                                    .response
                                    .on_hover_text(expected.as_str());
                                }
                            });
                            if !*reopen {
                                ui.add_space(6.0_f32);
                                self.responsibilities.closing_outside(ui, work);
                            }
                            ui.add_space(8.0_f32);
                            design::divider_h(ui);
                            ui.add_space(8.0_f32);
                            let reason_label = form_label(ui, "Reason");
                            let shortcut_submit =
                                consume_submit_shortcut(ui, self, !reason.trim().is_empty());
                            let reason_resp = multiline(ui, reason, "Reason for this change…")
                                .labelled_by(reason_label.id);
                            if fresh {
                                reason_resp.request_focus();
                            }
                            footer.primary_label = Some(
                                if *reopen {
                                    "Reopen activity"
                                } else {
                                    "End activity"
                                }
                                .to_owned(),
                            );
                            footer.primary_enabled = !reason.trim().is_empty();
                            footer.primary_danger = !*reopen;
                            footer.shortcut_hint = Some("to submit");
                            footer.shortcut_submit = shortcut_submit;
                        }
                        Dialog::Participation {
                            work,
                            title,
                            action,
                            person,
                            text,
                            reply_to,
                            sources,
                        } => {
                            let p = theme::palette(ui);
                            ui.add(
                                egui::Label::new(
                                    design::semibold(document::excerpt(title.as_str(), 96), 14.5_f32)
                                        .color(p.text),
                                )
                                .wrap(),
                            )
                            .on_hover_text(title.as_str());
                            ui.add_space(3.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                human_crest(ui, 18.0_f32);
                                ui.label(
                                    RichText::new(format!("Writing as {}", self.operator))
                                        .size(theme::SMALL_TEXT)
                                        .color(p.muted_subtle()),
                                );
                            });
                            ui.add_space(8.0_f32);
                            design::divider_h(ui);
                            ui.add_space(8.0_f32);
                            if *action == Action::Invite {
                                let mut joined: Vec<&str> = Vec::new();
                                let mut invited: Vec<&str> = Vec::new();
                                for row in self.records("participation") {
                                    let body = &row["body"];
                                    if body["work"] == *work
                                        && body["declined"] != true
                                        && !body["departure"].is_string()
                                        && !body["departure"].is_object()
                                        && !body["closed_by_activity"].is_string()
                                    {
                                        let pid = s(body, "persona");
                                        if !pid.is_empty() {
                                            if body["accepted"] == true {
                                                if !joined.contains(&pid) {
                                                    joined.push(pid);
                                                }
                                            } else if !invited.contains(&pid)
                                                && !joined.contains(&pid)
                                            {
                                                invited.push(pid);
                                            }
                                        }
                                    }
                                }
                                let show_roster_line = |ui: &mut Ui, heading: &str, ids: &[&str]| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                                        ui.label(
                                            RichText::new(heading)
                                                .size(12.0_f32)
                                                .color(p.muted_subtle()),
                                        );
                                        for (i, &mid) in ids.iter().enumerate() {
                                            let sep = if i + 1 < ids.len() { "," } else { "" };
                                            ui.label(
                                                design::medium(
                                                    format!("{}{sep}", self.label(mid)),
                                                    12.0_f32,
                                                )
                                                .color(p.ink_on(persona_color(mid), p.panel)),
                                            );
                                        }
                                    });
                                };
                                if !joined.is_empty() {
                                    show_roster_line(ui, "In the room:", &joined);
                                }
                                if !invited.is_empty() {
                                    show_roster_line(ui, "Invited (awaiting response):", &invited);
                                }
                                if !joined.is_empty() || !invited.is_empty() {
                                    ui.add_space(6.0_f32);
                                }
                                form_label(ui, "Persona to invite");
                                ui.add_space(5.0_f32);
                                let address_valid =
                                    self.choose_invite_person_chips(ui, person, work);
                                ui.add_space(10.0_f32);
                                design::divider_h(ui);
                                ui.add_space(8.0_f32);

                                let note_label = form_label(ui, "Proposed scope / invitation note");
                                ui.add_space(2.0_f32);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Tell them what to examine or contribute. They will inspect the brief and choose freely whether to accept or decline.",
                                        )
                                        .size(12.0_f32)
                                        .color(p.muted),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(5.0_f32);

                                let can_submit_shortcut =
                                    !text.trim().is_empty() && address_valid && !person.is_empty();
                                let shortcut_submit =
                                    consume_submit_shortcut(ui, self, can_submit_shortcut);
                                let msg_resp = multiline(
                                    ui,
                                    text,
                                    "What would you like to invite them to consider?",
                                )
                                .labelled_by(note_label.id);
                                if fresh {
                                    msg_resp.request_focus();
                                }

                                ui.add_space(6.0_f32);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 5.0_f32);
                                    const STARTERS: [(&str, &str); 3] = [
                                        (
                                            "Review & verify current work",
                                            "Please inspect the current work and share an independent review or verification if this fits your perspective.",
                                        ),
                                        (
                                            "Explore an independent angle",
                                            "Please examine the brief and explore an independent angle or alternative approach if it interests you.",
                                        ),
                                        (
                                            "Join the Evening Tea conversation",
                                            "Would you like to join the Evening Tea conversation and share your perspective?",
                                        ),
                                    ];
                                    for (chip_label, starter_note) in STARTERS {
                                        let active = text.trim() == starter_note;
                                        let fill =
                                            if active { p.wash(theme::ACCENT) } else { p.field };
                                        let ink = if active {
                                            p.ink_on(theme::ACCENT, fill)
                                        } else {
                                            p.muted
                                        };
                                        let stroke = if active {
                                            Stroke::new(1.0_f32, p.border_for(theme::ACCENT))
                                        } else {
                                            Stroke::new(0.8_f32, p.hairline)
                                        };
                                        let btn = egui::Button::new(
                                            design::medium(chip_label, 12.0_f32).color(ink),
                                        )
                                        .fill(fill)
                                        .stroke(stroke)
                                        .corner_radius(12);
                                        if ui
                                            .add(btn)
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(starter_note)
                                            .clicked()
                                        {
                                            *text = starter_note.to_owned();
                                        }
                                    }
                                });

                                let inv_status = invitation::single_invite_status(self, work, person);
                                let enabled =
                                    !text.trim().is_empty() && address_valid && !person.is_empty();
                                footer.primary_label = Some(inv_status.action.to_owned());
                                footer.primary_enabled = enabled;
                                footer.primary_disabled_hover =
                                    if !address_valid || person.is_empty() {
                                        Some("Select an eligible persona to invite.".to_owned())
                                    } else if text.trim().is_empty() {
                                        Some(
                                            "Write a brief scoping note describing what you'd like them to consider."
                                                .to_owned(),
                                        )
                                    } else {
                                        None
                                    };
                                footer.secondary_label =
                                    inv_status.can_start.then_some("Invite without starting");
                                footer.secondary_enabled = enabled;
                                footer.shortcut_hint = Some("to send");
                                footer.shortcut_submit = shortcut_submit;
                                footer.invitation_detail = Some(inv_status.detail);
                                footer.invitation_can_start = inv_status.can_start;
                            } else {
                                let mut address_valid = true;
                                if let Some((_, quote)) = reply_to.as_ref() {
                                    let p = theme::palette(ui);
                                    let recipient_label = self.label(person);
                                    let is_ai = self.is_persona(person);
                                    let quote_accent = if is_ai {
                                        persona_color(person)
                                    } else {
                                        TEAL
                                    };
                                    let recipient_color = if is_ai {
                                        p.ink_on(quote_accent, p.panel)
                                    } else {
                                        p.text
                                    };
                                    editorial_quote(ui, quote_accent, |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing.x = 7.0_f32;
                                            if is_ai {
                                                let (sig_rect, _) = ui.allocate_exact_size(
                                                    egui::Vec2::splat(22.0_f32),
                                                    egui::Sense::hover(),
                                                );
                                                self.paint_persona_sigil(
                                                    ui,
                                                    sig_rect,
                                                    person,
                                                    Some(work.as_str()),
                                                );
                                            } else {
                                                human_crest(ui, 22.0_f32);
                                            }
                                            ui.label(
                                                RichText::new("Replying to")
                                                    .size(theme::SMALL_TEXT)
                                                    .color(p.muted_subtle()),
                                            );
                                            ui.label(
                                                design::semibold(recipient_label, 13.5_f32)
                                                    .color(recipient_color),
                                            );
                                        });
                                        if !quote.trim().is_empty() {
                                            ui.add_space(4.0_f32);
                                            ui.add(
                                                egui::Label::new(
                                                    design::italic(
                                                        document::excerpt(quote.as_str(), 220),
                                                        theme::SMALL_TEXT,
                                                    )
                                                    .color(p.muted),
                                                )
                                                .wrap(),
                                            );
                                        }
                                    });
                                } else {
                                    design::quiet_section_label(ui, "Recipient persona");
                                    ui.add_space(3.0_f32);
                                    address_valid = self.choose_person(
                                        ui,
                                        person,
                                        Some(work.as_str()),
                                        |id| self.can_address(work, *action, id),
                                    );
                                }
                                ui.add_space(8.0_f32);
                                let can_submit_shortcut = !sources.picker.busy()
                                    && (!text.trim().is_empty() || !sources.files.is_empty())
                                    && address_valid
                                    && !person.is_empty();
                                let shortcut_submit =
                                    consume_submit_shortcut(ui, self, can_submit_shortcut);
                                let msg_resp =
                                    multiline(ui, text, "Write a message or attach a file…");
                                if fresh {
                                    msg_resp.request_focus();
                                }
                                sources.picker.show(ui, &mut sources.files);
                                let enabled = !sources.picker.busy()
                                    && (!text.trim().is_empty() || !sources.files.is_empty())
                                    && address_valid
                                    && !person.is_empty();
                                footer.primary_label = Some("Send message".to_owned());
                                footer.primary_enabled = enabled;
                                footer.shortcut_hint = Some("to send");
                                footer.shortcut_submit = shortcut_submit;
                            }
                        }
                        Dialog::Review(form) => command = form.show(ui, self),
                        Dialog::Amendment(form) => {
                            let st = form.show_body(ui, self, fresh);
                            footer.primary_label = Some("Save amendment".to_owned());
                            footer.primary_enabled = st.ready;
                            footer.shortcut_hint = Some("to submit");
                            footer.shortcut_submit = st.shortcut_submit;
                        }
                        Dialog::Resume(form) => {
                            let st = form.show_body(ui, self, fresh);
                            if st.has_target {
                                footer.primary_label = Some("Request decision".to_owned());
                                footer.primary_enabled = st.can_submit;
                                footer.shortcut_hint = Some("to submit");
                                footer.shortcut_submit = st.shortcut_submit;
                            } else {
                                footer.cancel_label = "Close";
                            }
                        }
                        Dialog::ResumeAll(form) => {
                            let st = form.show_body(ui, self, fresh);
                            if let Some(confirm) = st.confirm_label {
                                footer.primary_label = Some(confirm);
                                footer.primary_enabled = st.can_submit;
                                footer.shortcut_hint = Some("to submit");
                                footer.shortcut_submit = st.shortcut_submit;
                            } else {
                                footer.cancel_label = "Close";
                            }
                        }
                        Dialog::Agreement(form) => command = form.show(ui, self),
                        Dialog::Settings(_) => {}
                        Dialog::Render(form) => command = form.show(ui, self),
                        });
                    }
                });

                // Calm pinned bottom footer so status, errors, and submit actions never scroll off-screen.
                ui.add_space(4.0_f32);
                design::divider_h(ui);
                ui.add_space(6.0_f32);
                if let Dialog::Activity { roster, .. } = &mut draft {
                    let has_many_personas = self.records("personas").len() > 8;
                    if !roster.selected.is_empty() || has_many_personas {
                        ui.add_enabled_ui(!self.busy, |ui| {
                            roster.address_line(ui, self, has_many_personas);
                        });
                    }
                }
                if let Some(detail) = footer.invitation_detail {
                    if footer.invitation_detail_held {
                        modal_notice(ui, theme::ACCENT, detail);
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new(detail)
                                    .size(12.0_f32)
                                    .color(p.muted_subtle()),
                            )
                            .wrap(),
                        );
                    }
                    ui.add_space(5.0_f32);
                } else if matches!(draft, Dialog::Activity { .. }) {
                    ui.add_space(5.0_f32);
                }
                if self.submitting_dialog {
                    ui.scope(|ui| {
                        ui.spacing_mut().interact_size.y = 18.0_f32;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0_f32;
                            design::inline_calm_spinner(ui, 13.0_f32, p.accent);
                            let submitting_text = match &draft {
                                Dialog::Render(_) => "Running compiler…",
                                Dialog::Settings(_) => ctx
                                    .data(|d| {
                                        d.get_temp::<&'static str>(egui::Id::new(
                                            SETTINGS_SUBMITTING_LABEL_ID,
                                        ))
                                    })
                                    .unwrap_or("Applying connection…"),
                                _ => "Saving…",
                            };
                            ui.label(
                                RichText::new(submitting_text)
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted),
                            );
                        });
                    });
                    ui.add_space(5.0_f32);
                }
                if let Some(error) = &self.error {
                    modal_notice(ui, theme::CORAL, error.as_str());
                    ui.add_space(6.0_f32);
                }
                if let Some(msg) = footer.colab_action_required.as_deref() {
                    let fill = p.wash(theme::CORAL);
                    let ink = p.ink_on(theme::CORAL, fill);
                    egui::Frame::new()
                        .fill(fill)
                        .stroke(Stroke::new(0.9_f32, p.border_for(theme::CORAL)))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(9, 6))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 4.0_f32);
                                modal_pill(ui, "ACTION NEEDED", theme::CORAL);
                                ui.add(
                                    egui::Label::new(
                                        design::semibold(msg, theme::SMALL_TEXT).color(ink),
                                    )
                                    .wrap(),
                                )
                                .on_hover_text(msg);
                            });
                        });
                    ui.add_space(6.0_f32);
                }
                let mut primary_clicked = false;
                let mut secondary_clicked = false;
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 7.0_f32;
                        if let Some(label) = footer.primary_label.as_deref() {
                            let enabled = !self.busy && footer.primary_enabled;
                            ui.add_enabled_ui(enabled, |ui| {
                                let mut resp = if footer.primary_danger {
                                    theme::danger_btn(ui, label)
                                } else if let Some(tone) = footer.primary_tone {
                                    let (btn_text, btn_fill, btn_stroke) = if p.dark {
                                        (
                                            Color32::from_rgb(15, 25, 22),
                                            tone,
                                            tone.gamma_multiply(1.15_f32),
                                        )
                                    } else {
                                        let light_text = Color32::from_rgb(252, 252, 250);
                                        let fill = p.ink_on(tone, light_text);
                                        (
                                            light_text,
                                            fill,
                                            fill.lerp_to_gamma(Color32::BLACK, 0.22_f32),
                                        )
                                    };
                                    let btn = egui::Button::new(
                                        design::semibold(label, theme::BUTTON_TEXT).color(btn_text),
                                    )
                                    .fill(btn_fill)
                                    .stroke(Stroke::new(1.0_f32, btn_stroke))
                                    .corner_radius(7)
                                    .min_size(egui::vec2(0.0_f32, theme::CONTROL_H));
                                    ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand)
                                } else {
                                    theme::primary_btn(ui, label)
                                };
                                if let Some(tip) = footer.primary_hover.as_deref() {
                                    resp = resp.on_hover_text(tip);
                                }
                                let disabled_tip = if self.busy {
                                    Some("Please wait for the current operation to finish.")
                                } else {
                                    footer.primary_disabled_hover.as_deref()
                                };
                                if let Some(disabled_tip) = disabled_tip {
                                    resp = resp.on_disabled_hover_text(disabled_tip);
                                }
                                if resp.clicked() {
                                    primary_clicked = true;
                                }
                            });
                        }
                        if let Some(sec) = footer.secondary_label {
                            let enabled = !self.busy && footer.secondary_enabled;
                            let mut resp = ui.add_enabled(
                                enabled,
                                egui::Button::new(design::medium(sec, theme::BUTTON_TEXT)),
                            );
                            if enabled {
                                resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                            }
                            if resp.clicked() {
                                secondary_clicked = true;
                            }
                        }
                        ui.add_enabled_ui(!self.busy, |ui| {
                            if theme::ghost_btn(ui, footer.cancel_label)
                                .on_disabled_hover_text(
                                    "Please wait for the current operation to finish.",
                                )
                                .clicked()
                            {
                                close_clicked = true;
                            }
                        });
                        if let Some(hint) = footer.shortcut_hint {
                            if ui.available_width() >= 90.0_f32 {
                                ui.with_layout(
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                                        let key_str = if cfg!(target_os = "macos") {
                                            "⌘↵"
                                        } else {
                                            "Ctrl+↵"
                                        };
                                        design::paint_keycap(ui, key_str, p);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(hint)
                                                    .size(11.5_f32)
                                                    .color(p.muted_subtle()),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                            }
                        }
                    });
                });

                if !self.busy && (footer.shortcut_submit || primary_clicked || secondary_clicked) {
                    match &mut draft {
                        Dialog::Activity {
                            social,
                            text,
                            roster,
                            sources,
                            edition,
                            ..
                        } => {
                            start_workspace = if secondary_clicked {
                                false
                            } else {
                                footer.invitation_can_start
                            };
                            let invite = roster.selected.iter().cloned().collect();
                            command = Some(if *social {
                                Command::Social {
                                    topic: text.clone(),
                                    invite,
                                    files: InputFiles::from(sources.files.clone()),
                                }
                            } else {
                                Command::Request {
                                    need: text.clone(),
                                    from_edition: edition
                                        .as_ref()
                                        .map(|source| source.reference.clone()),
                                    invite,
                                    files: InputFiles::from(sources.files.clone()),
                                }
                            });
                        }
                        Dialog::Persona {
                            name,
                            seed,
                            provider,
                        } => {
                            let resolved_id = self.resolve_new_persona_id(name);
                            command = Some(Command::AddPersona {
                                id: resolved_id,
                                label: name.trim().to_owned(),
                                seed: seed.clone(),
                                provider_from: provider.clone(),
                            });
                        }
                        Dialog::ActivityState {
                            work,
                            expected,
                            reopen,
                            reason,
                        } => {
                            command = Some(if *reopen {
                                Command::Reopen {
                                    work: work.clone(),
                                    reason: reason.clone(),
                                    expected: Some(expected.clone()),
                                }
                            } else {
                                Command::Dissolve {
                                    work: work.clone(),
                                    reason: reason.clone(),
                                    expected: Some(expected.clone()),
                                }
                            });
                        }
                        Dialog::Participation {
                            work,
                            action,
                            person,
                            text,
                            reply_to,
                            sources,
                            ..
                        } => {
                            if *action == Action::Invite {
                                start_workspace = if secondary_clicked {
                                    false
                                } else {
                                    footer.invitation_can_start
                                };
                            }
                            command = Some(match action {
                                Action::Message => Command::Message {
                                    work: work.clone(),
                                    persona: person.clone(),
                                    text: text.clone(),
                                    reply_to: reply_to
                                        .as_ref()
                                        .map(|(reference, _)| reference.clone()),
                                    delivery: None,
                                    files: InputFiles::from(sources.files.clone()),
                                },
                                Action::Invite => Command::Invite {
                                    work: work.clone(),
                                    persona: person.clone(),
                                    reason: text.clone(),
                                },
                            });
                        }
                        Dialog::Amendment(form) => command = Some(form.build_command()),
                        Dialog::Resume(form) => {
                            start_workspace = form.start_runner_now;
                            command = form.build_command();
                        }
                        Dialog::ResumeAll(form) => {
                            start_workspace = form.start_runner_now;
                            let mut cmds = form.build_commands();
                            if cmds.len() == 1 {
                                command = cmds.pop();
                            } else if cmds.len() > 1 {
                                resume_batch = cmds;
                            }
                        }
                        Dialog::Settings(form) => {
                            command = form.submit_primary(ctx, self);
                            if command.is_some() {
                                start_workspace = form.take_resume_workspace_after_colab();
                            }
                        }
                        Dialog::Review(_) | Dialog::Agreement(_) | Dialog::Render(_) => {}
                    }
                }
            });

        if !self.busy && close_clicked {
            open = false;
        }
        if open {
            let request = if let Some(submission) = &command {
                if let Dialog::Agreement(form) = &mut draft {
                    match form.request_id() {
                        Ok(id) => Some(id),
                        Err(error) => {
                            self.error = Some(error.to_string());
                            command = None;
                            None
                        }
                    }
                } else {
                    let intent = match &mut draft {
                        Dialog::Activity { retry, .. } => Some(("invitation", retry)),
                        Dialog::Review(form) => Some(("delivery-review", &mut form.retry)),
                        Dialog::Amendment(form) => Some(("amendment", &mut form.retry)),
                        _ => None,
                    };
                    if let Some((prefix, retry)) = intent {
                        match request_key(prefix, submission, retry) {
                            Ok(id) => Some(id),
                            Err(e) => {
                                self.error = Some(e.to_string());
                                command = None;
                                None
                            }
                        }
                    } else {
                        None
                    }
                }
            } else {
                None
            };
            if matches!(draft, Dialog::Settings(_)) {
                if let Some(cmd) = &command {
                    let label = match cmd {
                        Command::ConnectLocalLlm { .. } => "Starting Local LLM…",
                        Command::ConnectColab { .. } => "Connecting Google Colab…",
                        Command::Configure { .. } => "Updating persona model…",
                        _ => "Applying connection…",
                    };
                    ctx.data_mut(|d| {
                        d.insert_temp(egui::Id::new(SETTINGS_SUBMITTING_LABEL_ID), label);
                    });
                }
            }
            self.dialog_scroll_identity = Some(active_scroll_identity);
            self.dialog = Some(draft);
            if let Some(command) = command {
                self.submitting_dialog = true;
                self.dispatch(ctx, command, request, start_workspace);
            } else if !resume_batch.is_empty() {
                self.submitting_dialog = true;
                self.dispatch_resume_batch(ctx, resume_batch, start_workspace);
            }
        } else {
            self.dialog_scroll_identity = None;
            if matches!(draft, Dialog::Settings(_)) {
                self.save_layout();
            }
            ctx.request_repaint();
        }
    }

    fn choose_invite_person_chips(&self, ui: &mut Ui, person: &mut String, work: &str) -> bool {
        let p = theme::palette(ui);
        let choices: Vec<&Value> = self
            .records("personas")
            .iter()
            .map(|r| &r["body"])
            .filter(|body| {
                let id = s(body, "id");
                !id.is_empty() && self.can_address(work, Action::Invite, id)
            })
            .collect();
        if choices.is_empty() {
            ui.label(
                RichText::new("All active studio personas are already invited to or participating in this room.")
                    .size(theme::SMALL_TEXT)
                    .color(p.muted_subtle()),
            );
            if !person.is_empty() {
                ui.add_space(4.0_f32);
                modal_notice(
                    ui,
                    ui.visuals().warn_fg_color,
                    "This persona is no longer eligible. The draft has not been redirected.",
                );
            }
            return false;
        }

        let mut tag_buf = String::new();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 7.0_f32);
            let max_chip_w = ui.available_width().max(120.0_f32);
            for choice in &choices {
                let id = s(choice, "id");
                let chosen = *person == id;
                let resp = invitation::persona_select_chip(
                    ui,
                    self,
                    choice,
                    chosen,
                    true,
                    max_chip_w,
                    &mut tag_buf,
                );
                if resp.clicked() {
                    *person = id.to_owned();
                }
            }
        });

        let eligible = !person.is_empty() && choices.iter().any(|c| s(c, "id") == person.as_str());
        if !eligible && !person.is_empty() {
            ui.add_space(4.0_f32);
            modal_notice(
                ui,
                ui.visuals().warn_fg_color,
                "This persona is no longer eligible. The draft has not been redirected.",
            );
        }
        eligible
    }

    fn choose_person(
        &self,
        ui: &mut Ui,
        person: &mut String,
        work_filter: Option<&str>,
        include: impl Fn(&str) -> bool,
    ) -> bool {
        let choices: Vec<_> = self
            .records("personas")
            .iter()
            .map(|r| &r["body"])
            .filter(|p| include(s(p, "id")))
            .collect();
        let p = theme::palette(ui);
        let selected_is_persona = !person.is_empty() && self.is_persona(person);
        // Wrap persona sigil + ComboBox inside one unified selector container so the sigil
        // never floats outside the left edge of the field.
        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(8, 3))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                    if selected_is_persona {
                        let (sig_rect, _) = ui.allocate_exact_size(
                            egui::Vec2::splat(22.0_f32),
                            egui::Sense::hover(),
                        );
                        self.paint_persona_sigil(ui, sig_rect, person, work_filter);
                    }
                    let combo_width = ui.available_width().max(120.0_f32);
                    ui.scope(|ui| {
                        let v = &mut ui.visuals_mut().widgets;
                        v.inactive.weak_bg_fill = Color32::TRANSPARENT;
                        v.inactive.bg_fill = Color32::TRANSPARENT;
                        v.inactive.bg_stroke = Stroke::NONE;
                        v.hovered.bg_stroke = Stroke::NONE;
                        v.active.bg_stroke = Stroke::NONE;
                        v.open.bg_stroke = Stroke::NONE;
                        egui::ComboBox::from_id_salt("dialog-person")
                            .width(combo_width)
                            .truncate()
                            .selected_text(if person.is_empty() {
                                if choices.is_empty() {
                                    "No eligible personas"
                                } else {
                                    "Choose a persona…"
                                }
                            } else {
                                self.label(person)
                            })
                            .show_ui(ui, |ui| {
                                let pal = theme::palette(ui);
                                for choice in &choices {
                                    let id = s(choice, "id");
                                    let label = s(choice, "label");
                                    let epoch = choice["epoch"].as_u64().unwrap_or(0);
                                    let selected = *person == id;
                                    let ink = pal.ink(persona_color(id));
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                                        let (sig_rect, sig_resp) = ui.allocate_exact_size(
                                            egui::Vec2::splat(20.0_f32),
                                            egui::Sense::click(),
                                        );
                                        self.paint_persona_sigil(ui, sig_rect, id, work_filter);
                                        let label_resp = ui.selectable_label(
                                            selected,
                                            design::semibold(label, 13.5_f32)
                                                .color(if selected { pal.text } else { ink }),
                                        );
                                        if epoch > 0 {
                                            modal_pill(ui, &format!("E{epoch}"), ink);
                                        }
                                        if sig_resp
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            *person = id.to_owned();
                                            ui.close();
                                        } else if label_resp.clicked() {
                                            *person = id.to_owned();
                                        }
                                    });
                                }
                            });
                    });
                });
            });
        let eligible = choices.iter().any(|p| p["id"] == *person);
        if !eligible && !person.is_empty() {
            ui.add_space(4.0_f32);
            modal_notice(
                ui,
                ui.visuals().warn_fg_color,
                "This persona is no longer eligible. The draft has not been redirected.",
            );
        }
        eligible
    }
}
