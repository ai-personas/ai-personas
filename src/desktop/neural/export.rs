//! The save path is part of the workspace UI so exports also work on desktops
//! without a file-chooser portal. Only the explicit Save action writes files.
use super::*;
use crate::desktop::renderers::probe_path;
use ai_personas::neural::human_requests::HandoffFormat;
use std::io::{Read, Seek, Write};
mod packet;
use packet::Packet;

#[derive(Clone)]
enum Contents {
    Artifact {
        reference: String,
        digest: String,
        metadata_view: bool,
        source: Option<(String, String)>,
        entry: Option<artifacts::ViewedMember>,
        display_path: Option<String>,
        bytes: Option<u64>,
    },
    PackageMember {
        reference: String,
        member: Member,
    },
    Printed {
        source: print_preview::Source,
        document: print_preview::Document,
    },
    Deliveries {
        work: Option<String>,
        label: String,
        editions: Vec<ListedEdition>,
    },
    Package {
        packet: Packet,
        title: String,
        files: Option<usize>,
    },
    ReviewFile(ai_personas::neural::package_review::EvidenceFile),
    Dispatch {
        delivery: String,
        number: usize,
        recipient: String,
        files: usize,
        packet: bool,
    },
    Handoff {
        packet: Packet,
        title: String,
        files: usize,
        format: HandoffFormat,
    },
}

#[derive(Clone)]
struct ListedEdition {
    reference: String,
    digest: String,
    title: String,
}

#[derive(Clone)]
struct Member {
    edition: String,
    path: String,
    digest: String,
    entry: Option<delivery_desk::ZipFile>,
}

impl Member {
    fn save(
        &self,
        root: &std::path::Path,
        reference: &str,
        destination: &std::path::Path,
    ) -> Result<String, String> {
        use ai_personas::neural::human_requests::Materials;
        let db = data::open(root).map_err(|e| e.to_string())?;
        let file = Materials::open(&db, &self.edition)
            .and_then(|edition| edition.read(reference))
            .map_err(|e| e.to_string())?;
        let live = ai_personas::secret_hygiene::collect_live_secrets_for_db(&db, &[]);
        drop(db);
        if file.path != self.path || file.digest != self.digest {
            return Err("The retained file differs from the selected package member.".into());
        }
        if let Some(entry) = &self.entry {
            let mut bytes = Vec::new();
            entry
                .copy_to(&file.bytes, &mut bytes)
                .map_err(|e| e.to_string())?;
            let path_label = format!("{}!{}", file.path, entry.path);
            check_export_bytes("issued ZIP member export", &path_label, &bytes, &live)?;
            save_new_file(destination, &bytes)?;
            Ok(format!(
                "Saved {} from the issued ZIP to {}",
                entry.path,
                destination.display()
            ))
        } else {
            check_export_bytes("package member export", &file.path, &file.bytes, &live)?;
            save_new_file(destination, &file.bytes)?;
            Ok(format!(
                "Saved {} from the selected edition to {}",
                file.path,
                destination.display()
            ))
        }
    }
}

fn check_export_bytes(
    surface: &str,
    path_label: &str,
    bytes: &[u8],
    live: &ai_personas::secret_hygiene::LiveSecretSet,
) -> Result<(), String> {
    let scan = ai_personas::secret_hygiene::scan_bytes(path_label, bytes, live);
    if !scan.is_clean() {
        return Err(scan.format_block_error(
            surface,
            "Remove or redact the flagged secret before exporting this file.",
        ));
    }
    Ok(())
}

fn basename(path: &str) -> &str {
    std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("resource.json")
}

fn save_new_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    save_new_file_with(path, |file| file.write_all(bytes).map_err(|e| e.to_string()))
}

fn save_new_file_with(
    path: &std::path::Path,
    write: impl FnOnce(&mut std::fs::File) -> Result<(), String>,
) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "Invalid export path".to_owned())?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    write(file.as_file_mut())?;
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    file.persist_noclobber(path)
        .map_err(|e| format!("Cannot save {}: {e}", path.display()))?;
    Ok(())
}

fn title_stem(title: &str, fallback: &str) -> String {
    let words: Vec<_> = title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        return fallback.to_owned();
    }
    let stem: String = words.join("-").chars().take(72).collect();
    stem.trim_end_matches('-').to_owned()
}

pub(super) struct Dialog {
    pub serial: u64,
    contents: Contents,
    directory: String,
    name: String,
    focus_on_open: bool,
    busy: bool,
    folder_picker: Option<mpsc::Receiver<Option<PathBuf>>>,
    error: Option<String>,
    reveal_error: bool,
}

impl Dialog {
    pub(super) fn failed(&mut self, error: String) {
        self.busy = false;
        self.error = Some(error);
        self.reveal_error = true;
    }

    fn new(serial: u64, contents: Contents, name: String) -> Self {
        let home = ai_personas::platform::home_dir().unwrap_or_default();
        let downloads = home.join("Downloads");
        Self {
            serial,
            contents,
            directory: if downloads.is_dir() { downloads } else { home }
                .display()
                .to_string(),
            name,
            focus_on_open: true,
            busy: false,
            folder_picker: None,
            error: None,
            reveal_error: false,
        }
    }

    fn poll_folder_picker(&mut self) {
        let Some(rx) = &self.folder_picker else {
            return;
        };
        match rx.try_recv() {
            Ok(chosen) => {
                self.folder_picker = None;
                if let Some(dir) = chosen {
                    self.directory = dir.display().to_string();
                    self.error = None;
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.folder_picker = None;
            }
        }
    }

    fn pick_folder(&mut self, ctx: &egui::Context) {
        if self.folder_picker.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let start = PathBuf::from(&self.directory);
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("studio-export-folder".into())
            .spawn(move || {
                let mut picker = rfd::FileDialog::new().set_title("Choose destination folder");
                if start.is_dir() {
                    picker = picker.set_directory(start);
                }
                let _ = tx.send(picker.pick_folder());
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => self.folder_picker = Some(rx),
            Err(reason) => self.failed(format!("Could not open folder picker: {reason}")),
        }
    }
}

impl App {
    pub(super) fn save_print_pdf(
        &mut self,
        source: &print_preview::Source,
        document: &print_preview::Document,
    ) {
        let name = std::path::Path::new(basename(&source.path)).with_extension("pdf");
        self.export_generation += 1;
        self.export_dialog = Some(Dialog::new(
            self.export_generation,
            Contents::Printed {
                source: source.clone(),
                document: document.clone(),
            },
            name.to_string_lossy().into_owned(),
        ));
    }

    pub(super) fn export_package(&mut self, reference: &str, title: &str) {
        self.export_generation += 1;
        let name = title_stem(title, "Delivery");
        let files = self
            .records("deliveries")
            .iter()
            .find(|d| inbox::handle(d) == reference)
            .and_then(|d| d["body"]["artifacts"].as_array())
            .map(Vec::len);
        self.export_dialog = Some(Dialog::new(
            self.export_generation,
            Contents::Package {
                packet: Packet::Delivery(reference.into()),
                title: title.to_owned(),
                files,
            },
            format!("{name}.zip"),
        ));
    }

    pub(super) fn export_closure_files(&mut self, reference: String, source: String, title: &str) {
        self.export_generation += 1;
        let revision = reference.rsplit_once('@').map_or("", |(_, n)| n);
        let name = format!("{}-edition-{revision}.zip", title_stem(title, "Outside-step"));
        let files = self
            .records("human_requests")
            .iter()
            .find(|r| inbox::handle(r) == reference)
            .and_then(|r| r["body"]["artifacts"].as_array())
            .map(Vec::len);
        self.export_dialog = Some(Dialog::new(
            self.export_generation,
            Contents::Package {
                packet: Packet::Record {
                    reference,
                    digest: source.strip_prefix("object:").unwrap_or("").into(),
                },
                title: title.to_owned(),
                files,
            },
            name,
        ));
    }

    pub(super) fn save_dispatch(
        &mut self,
        delivery: &str,
        number: usize,
        recipient: &str,
        files: usize,
        original: Option<&str>,
        packet: bool,
    ) {
        self.export_generation += 1;
        let name = if packet {
            format!("{number:02}-{}-packet.zip", title_stem(recipient, "Dispatch"))
        } else {
            original
                .map(basename)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{number:02}-{}.zip", title_stem(recipient, "Dispatch")))
        };
        self.export_dialog = Some(Dialog::new(
            self.export_generation,
            Contents::Dispatch {
                delivery: delivery.into(),
                number,
                recipient: recipient.into(),
                files,
                packet,
            },
            name,
        ));
    }

    pub(super) fn save_review_file(
        &mut self,
        file: ai_personas::neural::package_review::EvidenceFile,
    ) {
        self.export_generation += 1;
        let name = file.name.clone();
        self.export_dialog = Some(Dialog::new(
            self.export_generation,
            Contents::ReviewFile(file),
            name,
        ));
    }

    pub(super) fn save_delivery_handoff(&mut self, reference: &str, title: &str, files: usize) {
        self.save_handoff(Packet::Delivery(reference.into()), title, files);
    }

    fn save_handoff(&mut self, packet: Packet, title: &str, files: usize) {
        let folder = match &packet {
            Packet::Delivery(_) => format!("{}-handoff", title_stem(title, "Delivery")),
            _ => format!(
                "{}-edition-{}-handoff",
                title_stem(title, "Request"),
                packet.version()
            ),
        };
        self.export_generation += 1;
        self.export_dialog = Some(Dialog::new(
            self.export_generation,
            Contents::Handoff {
                packet,
                title: title.to_owned(),
                files,
                format: HandoffFormat::Zip,
            },
            format!("{folder}.zip"),
        ));
    }

    pub(super) fn save_listed_artifact(
        &mut self,
        reference: &str,
        path: &str,
        blob: &str,
        bytes: Option<u64>,
    ) {
        if reference.is_empty() || blob.is_empty() {
            return;
        }
        let name = basename(path).to_owned();
        self.export_generation += 1;
        self.export_dialog = Some(Dialog::new(
            self.export_generation,
            Contents::Artifact {
                reference: reference.to_owned(),
                digest: blob.to_owned(),
                metadata_view: false,
                source: None,
                entry: None,
                display_path: Some(path.to_owned()),
                bytes,
            },
            name,
        ));
    }

    pub(super) fn save_artifact(&mut self, entry: Option<artifacts::ViewedMember>) {
        if self.selected_reference.is_empty() || self.preview_metadata.is_null() {
            return;
        }
        if let Some(delivery) = self.preview_metadata["package_edition"]
            .as_str()
            .filter(|_| entry.is_none())
        {
            let (delivery, file, path, digest) = (
                delivery.to_owned(),
                self.selected_reference.clone(),
                s(&self.preview_metadata, "path").to_owned(),
                s(&self.preview_metadata, "blob").to_owned(),
            );
            self.save_package_member(&delivery, &file, &path, &digest, None);
            return;
        }
        let path = s(&self.preview_metadata, "path");
        let source = self.preview_metadata["package_edition"]
            .as_str()
            .or_else(|| self.preview_metadata["source_record"].as_str())
            .or_else(|| self.preview_metadata["command_run"].as_str())
            .map(|record| (record.to_owned(), path.to_owned()));
        let file = &self.preview_metadata["preview_file"];
        let metadata_view = self.preview_metadata["view"] == "provider_receipt_metadata";
        if let Some(entry) = entry {
            self.save_viewed_member(
                self.selected_reference.clone(),
                source,
                s(file, "sha256").to_owned(),
                entry,
            );
            return;
        }
        let name = if metadata_view {
            "provider-receipt-metadata.json".to_owned()
        } else {
            basename(s(file, "name")).to_owned()
        };
        let display_path = if !path.is_empty() {
            Some(path.to_owned())
        } else {
            Some(name.clone())
        };
        let bytes = self.preview_metadata["bytes"].as_u64().or_else(|| {
            self.snapshot
                .assets
                .iter()
                .find(|a| a["reference"] == self.selected_reference)
                .and_then(|a| a["size"].as_u64())
        });
        self.export_generation += 1;
        self.export_dialog = Some(Dialog::new(
            self.export_generation,
            Contents::Artifact {
                reference: self.selected_reference.clone(),
                digest: s(file, "sha256").to_owned(),
                metadata_view,
                source,
                entry: None,
                display_path,
                bytes,
            },
            name,
        ));
    }

    pub(super) fn save_viewed_member(
        &mut self,
        reference: String,
        source: Option<(String, String)>,
        digest: String,
        entry: artifacts::ViewedMember,
    ) {
        let name = basename(entry.name()).to_owned();
        self.export_generation += 1;
        self.export_dialog = Some(Dialog::new(
            self.export_generation,
            Contents::Artifact {
                reference,
                digest,
                metadata_view: false,
                source,
                entry: Some(entry),
                display_path: None,
                bytes: None,
            },
            name,
        ));
    }

    pub(super) fn save_package_member(
        &mut self,
        edition: &str,
        reference: &str,
        path: &str,
        digest: &str,
        entry: Option<delivery_desk::ZipFile>,
    ) {
        self.export_generation += 1;
        let name = basename(entry.as_ref().map_or(path, |e| &e.path)).to_owned();
        self.export_dialog = Some(Dialog::new(
            self.export_generation,
            Contents::PackageMember {
                reference: reference.into(),
                member: Member {
                    edition: edition.into(),
                    path: path.into(),
                    digest: digest.into(),
                    entry,
                },
            },
            name,
        ));
    }

    pub(super) fn export_deliveries(&mut self) {
        self.export_generation += 1;
        let work = (!self.work.is_empty()).then(|| self.work.clone());
        let label = work
            .as_deref()
            .map_or_else(|| "All activities in this workspace".into(), |id| self.work_name(id));
        let editions = self
            .records("deliveries")
            .iter()
            .filter(|d| work.as_deref().is_none_or(|w| d["body"]["work"] == w))
            .map(|d| ListedEdition {
                reference: inbox::handle(d),
                digest: s(&d["reference"], "digest").into(),
                title: s(&d["body"], "title").into(),
            })
            .collect();
        self.export_dialog = Some(Dialog::new(
            self.export_generation,
            Contents::Deliveries {
                work,
                label,
                editions,
            },
            format!("personas-delivery-{}", ai_personas::neural::now()),
        ));
    }

    pub(super) fn export_window(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.export_dialog else {
            return;
        };
        dialog.poll_folder_picker();

        let (heading, description, action) = match &dialog.contents {
            Contents::Artifact { entry: Some(_), .. } => (
                "Save archive member",
                "Save the original member bytes, not the enclosing archive or a rendered preview.",
                "Save member",
            ),
            Contents::Artifact {
                metadata_view: true,
                ..
            } => (
                "Save receipt metadata",
                "Save the public receipt view, including its audit and usage.",
                "Save file",
            ),
            Contents::PackageMember { member, .. } if member.entry.is_some() => (
                "Save file from issued ZIP",
                "Save the original bytes of this entry from the selected delivery.",
                "Save file",
            ),
            Contents::PackageMember { .. } => (
                "Save package file",
                "Save this exact issued file to your computer.",
                "Save file",
            ),
            Contents::Artifact { .. } => (
                "Save artifact",
                "Save the exact retained file to your computer.",
                "Save file",
            ),
            Contents::Printed { .. } => (
                "Save print PDF",
                "Save the PDF generated for this preview.",
                "Save PDF",
            ),
            Contents::Deliveries { .. } => (
                "Export deliveries",
                "Each edition gets its own folder. The manifest records its files and reviews. This is not a combined build package.",
                "Export deliveries",
            ),
            Contents::Dispatch { packet: true, .. } => (
                "Save recipient packet",
                "Dispatch.html contains this recipient’s instructions and flags later edition notes without sharing the reports. Files/ holds only the original files on this slip.",
                "Save packet",
            ),
            Contents::Dispatch { files: 1, .. } => (
                "Save dispatch file",
                "This is the original file, not a new ZIP around it.",
                "Save original",
            ),
            Contents::Dispatch { .. } => (
                "Save dispatch files",
                "Only the files on this slip are included, at their issued paths.",
                "Save ZIP",
            ),
            Contents::ReviewFile(_) => (
                "Save reviewer’s file",
                "Save the named evidence from this published finding. It is not a file issued by the delivery owner.",
                "Save original",
            ),
            Contents::Package {
                packet: Packet::Record { .. },
                ..
            } => (
                "Save files at closure",
                "Save a local ZIP of this historical request’s files. This does not take the step, confirm receipt or send a current instruction.",
                "Save ZIP",
            ),
            Contents::Package {
                packet: Packet::Current { .. },
                ..
            } => (
                "Save current request files",
                "Save only the displayed edition’s attachments, without a request sheet. If the request has changed when you save, no ZIP is written.",
                "Save files",
            ),
            Contents::Package {
                packet: Packet::Delivery(_),
                ..
            } => (
                "Save file package",
                "The ZIP contains the selected file revisions with their original names and folders.",
                "Save file",
            ),
            Contents::Handoff {
                packet: Packet::Delivery(_),
                ..
            } => (
                "Save delivery handoff",
                "Send this edition as issued. The sheet separates the issuer’s instructions from reviews and citations verified when you save.",
                "Save handoff",
            ),
            Contents::Handoff {
                packet: Packet::Current { .. },
                ..
            } => (
                "Save request handoff",
                "Take this edition’s instructions and files together. If the current request changes before you save, reopen it to see what changed.",
                "Save handoff",
            ),
            Contents::Handoff {
                packet: Packet::Record { .. },
                ..
            } => (
                "Save packet for the record",
                "Keep the instructions and files from this issue. The sheet records what could be verified about the current request at export.",
                "Save edition",
            ),
        };

        let mut save = false;
        let mut cancel = false;
        let mut browse_folder = false;
        let mut reopen = None;
        let mut open = true;
        design::modal_sheet(
            ctx,
            &mut open,
            design::ModalSheetSpec::new("studio-export", heading)
                .chrome(design::ModalChrome::None)
                .inner_margin(egui::Margin::same(16))
                .viewport_margin(8.0_f32)
                .default_size(egui::vec2(580.0_f32, 460.0_f32))
                .vscroll(true)
                .dismissible(!dialog.busy)
                .escape_while_typing(true),
            |ui| {
                let p = theme::palette(ui);

                // Unified structured `p.panel` summary card across every `Contents` variant.
                render_contents_card(ui, dialog, description, p, p.dark);

                let is_file = !matches!(
                    dialog.contents,
                    Contents::Handoff {
                        format: HandoffFormat::Folder,
                        ..
                    } | Contents::Deliveries { .. }
                );
                let picking_folder = dialog.folder_picker.is_some();
                let can_save = !dialog.busy
                    && !picking_folder
                    && !dialog.directory.trim().is_empty()
                    && !dialog.name.trim().is_empty();

                ui.add_space(12.0_f32);
                ui.add_enabled_ui(!dialog.busy, |ui| {
                    ui.label(design::semibold("Destination folder", 13.0_f32).color(p.text));
                    ui.add_space(2.0_f32);
                    let dir_enter = ui
                        .allocate_ui_with_layout(
                            egui::vec2(ui.available_width(), ui.spacing().interact_size.y),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                if picking_folder {
                                    ui.add_enabled(
                                        false,
                                        egui::Button::new("Choosing…")
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                    );
                                    design::inline_calm_spinner(ui, 13.0_f32, p.accent);
                                } else if ui
                                    .add(
                                        egui::Button::new("Browse…")
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Choose destination folder")
                                    .clicked()
                                {
                                    browse_folder = true;
                                }
                                let dir_edit = ui.add(
                                    egui::TextEdit::singleline(&mut dialog.directory)
                                        .desired_width(ui.available_width().max(60.0_f32)),
                                );
                                dir_edit.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            },
                        )
                        .inner;

                    ui.add_space(8.0_f32);
                    ui.label(
                        design::semibold(
                            if is_file {
                                "File name"
                            } else {
                                "New folder name"
                            },
                            13.0_f32,
                        )
                        .color(p.text),
                    );
                    ui.add_space(2.0_f32);
                    let filename = ui.add(
                        egui::TextEdit::singleline(&mut dialog.name).desired_width(f32::INFINITY),
                    );
                    if std::mem::take(&mut dialog.focus_on_open) {
                        ctx.move_to_top(ui.layer_id());
                        filename.request_focus();
                    }
                    let name_enter =
                        filename.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    if can_save && (dir_enter || name_enter) {
                        save = true;
                    }

                    ui.add_space(6.0_f32);
                    ui.label(
                        RichText::new("Choose a new name if a file or folder already exists.")
                            .size(12.0_f32)
                            .color(p.muted),
                    );
                    ui.add_space(8.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(can_save, theme::primary(action))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            save = true;
                        }
                        if ui
                            .button("Cancel")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            cancel = true;
                        }
                        if can_save {
                            ui.label(
                                RichText::new("Enter to save · Esc to cancel")
                                    .size(11.5_f32)
                                    .color(p.muted),
                            );
                        }
                    });
                });

                if dialog.busy {
                    ui.add_space(8.0_f32);
                    ui.horizontal(|ui| {
                        design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                        ui.label(RichText::new("Saving…").color(p.muted));
                    });
                }

                if let Some(error) = &dialog.error {
                    ui.add_space(8.0_f32);
                    let err_fill = p.wash(theme::CORAL);
                    let err_ink = p.ink_on(theme::CORAL, err_fill);
                    let err_resp = egui::Frame::new()
                        .fill(err_fill)
                        .stroke(Stroke::new(1.0_f32, p.border_for(theme::CORAL)))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(error).size(theme::SMALL_TEXT).color(err_ink),
                                )
                                .wrap(),
                            );
                            if let Contents::Package {
                                packet: Packet::Current { reference, .. },
                                ..
                            }
                            | Contents::Handoff {
                                packet: Packet::Current { reference, .. },
                                ..
                            } = &dialog.contents
                            {
                                ui.add_space(4.0_f32);
                                if ui.link("Back to the request →").clicked() {
                                    reopen = reference
                                        .strip_prefix("human_request:")
                                        .and_then(|r| r.rsplit_once('@'))
                                        .map(|(id, _)| id.to_owned());
                                }
                            }
                        })
                        .response;
                    if std::mem::take(&mut dialog.reveal_error) {
                        err_resp.scroll_to_me(Some(egui::Align::Max));
                    }
                }
            },
        );

        if !open {
            cancel = true;
        }
        if browse_folder {
            dialog.pick_folder(ctx);
        }

        if !cancel
            && !save
            && !dialog.busy
            && !egui::Popup::is_any_open(ctx)
            && dialog.folder_picker.is_none()
            && !dialog.directory.trim().is_empty()
            && !dialog.name.trim().is_empty()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
        {
            save = true;
        }

        if let Some(id) = reopen {
            self.export_dialog = None;
            self.show_human_request(&id);
            self.last_poll = Instant::now() - Duration::from_secs(3);
            return;
        }
        if cancel {
            if let Some(preview) = &mut self.print_preview {
                preview.finish_export(dialog.serial, None);
            }
            self.export_dialog = None;
            return;
        }
        if !save {
            return;
        }
        let name = std::path::Path::new(&dialog.name);
        if name.file_name() != Some(name.as_os_str()) || matches!(dialog.name.as_str(), "." | "..")
        {
            dialog.failed("Enter a name without folder separators.".into());
            return;
        }
        let path = PathBuf::from(&dialog.directory).join(name);
        dialog.busy = true;
        dialog.error = None;
        let serial = dialog.serial;
        let (root, contents, tx, ctx) = (
            self.root.clone(),
            dialog.contents.clone(),
            self.tx.clone(),
            ctx.clone(),
        );
        std::thread::spawn(move || {
            let result = (|| -> Result<String, String> {
                if !path.parent().is_some_and(|parent| parent.is_dir()) {
                    return Err("The destination folder does not exist.".into());
                }
                match contents {
                    Contents::Printed { document, .. } => {
                        save_new_file(&path, &document.pdf)?;
                        return Ok(format!("Saved print PDF to {}", path.display()));
                    }
                    Contents::Dispatch {
                        delivery,
                        number,
                        packet,
                        ..
                    } => {
                        let db = data::open(&root).map_err(|e| e.to_string())?;
                        use ai_personas::neural::human_requests::{
                            export_dispatch, export_dispatch_packet,
                        };
                        let export = if packet {
                            export_dispatch_packet
                        } else {
                            export_dispatch
                        };
                        export(&db, &delivery, number, &path).map_err(|e| e.to_string())?;
                        return Ok(format!("Saved dispatch {number} to {}", path.display()));
                    }
                    Contents::ReviewFile(file) => {
                        let db = data::open(&root).map_err(|e| e.to_string())?;
                        file.save(&db, &path).map_err(|e| e.to_string())?;
                    }
                    Contents::Package { packet, .. } => {
                        let db = data::open(&root).map_err(|e| e.to_string())?;
                        packet.check(&db)?;
                        ai_personas::neural::human_requests::export_package(
                            &db,
                            packet.reference(),
                            &path,
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    Contents::Handoff { packet, format, .. } => {
                        let db = data::open(&root).map_err(|e| e.to_string())?;
                        packet.check(&db)?;
                        ai_personas::neural::human_requests::export_handoff(
                            &db,
                            packet.reference(),
                            &path,
                            format,
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    Contents::PackageMember { reference, member } => {
                        return member.save(&root, &reference, &path);
                    }
                    Contents::Artifact {
                        reference,
                        source,
                        digest,
                        metadata_view,
                        entry,
                        display_path,
                        ..
                    } => {
                        let preview = data::preview_output(&root, &reference, source.as_ref())
                            .map_err(|e| e.to_string())?;
                        if preview.digest != digest
                            || (preview.metadata["view"] == "provider_receipt_metadata")
                                != metadata_view
                        {
                            return Err("The retained contents differ from the preview. Reopen the file before saving.".into());
                        }
                        let live = match data::open(&root) {
                            Ok(db) => {
                                ai_personas::secret_hygiene::collect_live_secrets_for_db(&db, &[])
                            }
                            Err(_) => ai_personas::secret_hygiene::collect_live_secrets(&[]),
                        };
                        if let Some(entry) = entry {
                            let mut staged = tempfile::tempfile().map_err(|e| e.to_string())?;
                            entry.copy_from(
                                preview.directory,
                                preview.path,
                                preview.digest,
                                &mut staged,
                            )?;
                            staged.rewind().map_err(|e| e.to_string())?;
                            let mut bytes = Vec::new();
                            staged.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
                            let path_label = format!(
                                "{}!{}",
                                entry.original(),
                                entry.paths().collect::<Vec<_>>().join("!")
                            );
                            check_export_bytes("archive member export", &path_label, &bytes, &live)?;
                            save_new_file(&path, &bytes)?;
                        } else {
                            let bytes = std::fs::read(&preview.path).map_err(|e| e.to_string())?;
                            let path_label = display_path
                                .as_deref()
                                .filter(|p| !p.is_empty())
                                .or_else(|| {
                                    preview.path.file_name().and_then(|name| name.to_str())
                                })
                                .unwrap_or(&reference);
                            check_export_bytes("artifact export", path_label, &bytes, &live)?;
                            save_new_file(&path, &bytes)?;
                        }
                    }
                    Contents::Deliveries { work, editions, .. } => {
                        let listed = editions
                            .into_iter()
                            .map(|e| (e.reference, e.digest))
                            .collect();
                        let receipt = ai_personas::neural::delivery_export::collection(
                            &root,
                            &path,
                            work.as_deref(),
                            Some(&listed),
                        )
                        .map_err(|e| e.to_string())?;
                        return Ok(format!(
                            "Saved {} to {}",
                            counted(
                                receipt.delivery_count as u64,
                                "issued edition",
                                "issued editions"
                            ),
                            path.display()
                        ));
                    }
                }
                Ok(format!("Saved {}", path.display()))
            })();
            let _ = tx.send(Update::Saved(serial, result));
            ctx.request_repaint();
        });
    }
}

fn render_contents_card(
    ui: &mut Ui,
    dialog: &mut Dialog,
    description: &str,
    p: theme::Palette,
    dark: bool,
) {
    let serial = dialog.serial;
    let busy = dialog.busy;
    let current_name = dialog.name.clone();
    let mut rename_for_format: Option<HandoffFormat> = None;

    let card_resp = egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(7)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 5.0_f32;

            match &mut dialog.contents {
                Contents::Handoff {
                    packet,
                    title,
                    files,
                    format,
                } => {
                    let delivery = matches!(packet, Packet::Delivery(_));
                    let eyebrow_text = match packet {
                        Packet::Delivery(_) => "Persona Studio  /  Outgoing delivery handoff",
                        Packet::Current { .. } => "Persona Studio  /  Field desk handoff",
                        Packet::Record { .. } => "Persona Studio  /  Issue record handoff",
                    };
                    ui.label(design::caption(eyebrow_text, p.muted));
                    let heading_title = if !title.is_empty() {
                        title.clone()
                    } else {
                        match packet {
                            Packet::Current { .. } => {
                                format!("Field desk · edition {}", packet.version())
                            }
                            Packet::Record { .. } => {
                                format!("Issue record · edition {}", packet.version())
                            }
                            Packet::Delivery(_) if *format == HandoffFormat::Zip => {
                                "One file to send".into()
                            }
                            Packet::Delivery(_) => "A folder to open locally".into(),
                        }
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        if *format == HandoffFormat::Zip {
                            let zip_p = probe_path("handoff.zip", Some("application/zip"));
                            design::pill_tag(ui, zip_p.tag, zip_p.color, true, false);
                        } else {
                            design::pill_tag(ui, "FOLDER", theme::ACCENT, true, false);
                        }
                        ui.add(
                            egui::Label::new(
                                design::semibold(&heading_title, 16.5_f32).color(p.text),
                            )
                            .wrap(),
                        )
                        .on_hover_text(packet.reference());
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        design::pill_tag(
                            ui,
                            &format!("Edition {}", packet.version()),
                            TEAL,
                            true,
                            false,
                        );
                        if *files > 0 {
                            ui.label(
                                RichText::new(counted(*files as u64, "attached file", "attached files"))
                                    .monospace()
                                    .size(11.5_f32)
                                    .color(p.muted),
                            );
                        }
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(description).size(12.5_f32).color(p.muted),
                        )
                        .wrap(),
                    );
                    ui.add_space(2.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        theme::glyph(ui, Icon::Files, p.muted);
                        ui.label(
                            design::mono_bold(
                                if delivery {
                                    "Delivery.html"
                                } else {
                                    "Request.html"
                                },
                                12.5_f32,
                            )
                            .color(p.text),
                        );
                        ui.label(
                            RichText::new(if delivery {
                                "Issued terms, findings and later editions to look up"
                            } else {
                                "Requested action and what to return"
                            })
                            .size(12.0_f32)
                            .color(p.muted),
                        );
                    });
                    if *files > 0 {
                        ui.horizontal_wrapped(|ui| {
                            theme::glyph(ui, Icon::Files, p.muted);
                            ui.label(design::mono_bold("Files.zip", 12.5_f32).color(p.text));
                            ui.label(
                                RichText::new(format!(
                                    "{} with original paths and bytes",
                                    counted(*files as u64, "file", "files")
                                ))
                                .size(12.0_f32)
                                .color(p.muted),
                            );
                        });
                    }
                    ui.add_space(4.0_f32);
                    let previous = *format;
                    ui.add_enabled_ui(!busy, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(design::semibold("Save as", 12.5_f32).color(p.text));
                            design::segmented_tabs(
                                ui,
                                ("export-handoff-format", serial),
                                format,
                                &[
                                    (HandoffFormat::Zip, "Shareable ZIP", None),
                                    (HandoffFormat::Folder, "Folder", None),
                                ],
                                None,
                            );
                        });
                    });
                    if *format != previous {
                        rename_for_format = Some(*format);
                    }
                }
                Contents::Dispatch {
                    delivery,
                    number,
                    recipient,
                    files,
                    packet,
                } => {
                    ui.label(design::caption(
                        &format!("Persona Studio  /  Dispatch {number:02}"),
                        p.muted,
                    ));
                    let fmt = if *packet || *files > 1 {
                        probe_path("dispatch.zip", Some("application/zip"))
                    } else {
                        probe_path(&current_name, None)
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        design::pill_tag(ui, fmt.tag, fmt.color, true, false);
                        ui.add(
                            egui::Label::new(
                                design::semibold(recipient.as_str(), 16.5_f32).color(p.text),
                            )
                            .wrap(),
                        )
                        .on_hover_text(delivery.as_str());
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(
                            RichText::new(format!(
                                "{} · Local copy only",
                                counted(*files as u64, "file", "files")
                            ))
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted),
                        )
                        .on_hover_text(delivery.as_str());
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(description).size(12.5_f32).color(p.muted),
                        )
                        .wrap(),
                    );
                }
                Contents::Deliveries {
                    work,
                    label,
                    editions,
                } => {
                    ui.label(design::caption(
                        if work.is_some() {
                            "Issued editions  /  Selected activity"
                        } else {
                            "Issued editions  /  Whole workspace"
                        },
                        p.muted,
                    ));
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        design::pill_tag(ui, "FOLDER", theme::ACCENT, true, false);
                        ui.add(
                            egui::Label::new(
                                design::semibold(widgets::short_text(label, 110), 15.5_f32)
                                    .color(p.text),
                            )
                            .wrap(),
                        )
                        .on_hover_text(work.as_deref().unwrap_or(label.as_str()));
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(description).size(12.5_f32).color(p.muted),
                        )
                        .wrap(),
                    );
                    ui.push_id(("listed-editions", serial), |ui| {
                        ui.collapsing(
                            counted(editions.len() as u64, "issued edition", "issued editions"),
                            |ui| {
                                for edition in editions.iter() {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&edition.title).size(12.5_f32).color(p.text),
                                        )
                                        .wrap(),
                                    )
                                    .on_hover_text(&edition.reference);
                                }
                            },
                        );
                    });
                }
                Contents::Package {
                    packet,
                    title,
                    files,
                } => {
                    let eyebrow_text = match packet {
                        Packet::Delivery(_) => "Delivery package  /  Files archive",
                        Packet::Current { .. } => "Current request  /  Attachments archive",
                        Packet::Record { .. } => "Historical request  /  Closure archive",
                    };
                    ui.label(design::caption(eyebrow_text, p.muted));
                    let zip_p = probe_path("package.zip", Some("application/zip"));
                    let display_title = if !title.is_empty() {
                        title.clone()
                    } else {
                        format!("Edition {}", packet.version())
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        design::pill_tag(ui, zip_p.tag, zip_p.color, true, false);
                        ui.add(
                            egui::Label::new(
                                design::semibold(&display_title, 16.0_f32).color(p.text),
                            )
                            .wrap(),
                        )
                        .on_hover_text(packet.reference());
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        design::pill_tag(
                            ui,
                            &format!("Edition {}", packet.version()),
                            TEAL,
                            true,
                            false,
                        );
                        if let Some(n) = files {
                            ui.label(
                                RichText::new(counted(*n as u64, "file", "files"))
                                    .monospace()
                                    .size(11.5_f32)
                                    .color(p.muted),
                            );
                        }
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(description).size(12.5_f32).color(p.muted),
                        )
                        .wrap(),
                    );
                }
                Contents::PackageMember { reference, member } => {
                    let edition = reference
                        .rsplit_once('@')
                        .map(|(_, n)| n)
                        .unwrap_or(reference.as_str());
                    let target_path = member
                        .entry
                        .as_ref()
                        .map_or(member.path.as_str(), |e| e.path.as_str());
                    let probed = probe_path(target_path, None);
                    ui.label(design::caption(
                        if member.entry.is_some() {
                            "Issued ZIP member  /  Original bytes"
                        } else {
                            "Issued package file  /  Exact revision"
                        },
                        p.muted,
                    ));
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        design::pill_tag(ui, probed.tag, probed.color, true, false);
                        ui.add(
                            egui::Label::new(
                                design::semibold(basename(target_path), 16.0_f32).color(p.text),
                            )
                            .wrap(),
                        )
                        .on_hover_text(format!("{target_path}\n{reference}"));
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        design::pill_tag(ui, &format!("v{edition}"), TEAL, true, false);
                        ui.label(
                            RichText::new(probed.display_name)
                                .size(12.0_f32)
                                .color(p.muted),
                        );
                        if member.entry.is_some() {
                            ui.label(
                                RichText::new(format!("· Inside {}", basename(&member.path)))
                                    .monospace()
                                    .size(11.5_f32)
                                    .color(p.muted),
                            )
                            .on_hover_text(&member.path);
                        }
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(description).size(12.5_f32).color(p.muted),
                        )
                        .wrap(),
                    );
                }
                Contents::Artifact {
                    reference,
                    metadata_view,
                    source,
                    entry,
                    display_path,
                    bytes,
                    ..
                } => {
                    let eyebrow_text = if entry.is_some() {
                        "Archive member  /  Original bytes"
                    } else if *metadata_view {
                        "Provider receipt  /  Public metadata"
                    } else {
                        "Retained artifact  /  Exact revision"
                    };
                    ui.label(design::caption(eyebrow_text, p.muted));
                    let target_path = entry
                        .as_ref()
                        .map(|e| e.name())
                        .or(display_path.as_deref())
                        .unwrap_or(current_name.as_str());
                    let probed = probe_path(target_path, None);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        design::pill_tag(ui, probed.tag, probed.color, true, false);
                        ui.add(
                            egui::Label::new(
                                design::semibold(basename(target_path), 16.0_f32).color(p.text),
                            )
                            .wrap(),
                        )
                        .on_hover_text(format!("{target_path}\n{reference}"));
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        if let Some((_, rev)) = reference.rsplit_once('@') {
                            design::pill_tag(ui, &format!("v{rev}"), TEAL, true, false);
                        }
                        ui.label(
                            RichText::new(probed.display_name)
                                .size(12.0_f32)
                                .color(p.muted),
                        );
                        if let Some(b) = bytes {
                            ui.label(
                                RichText::new(format!("· {}", size(*b)))
                                    .monospace()
                                    .size(11.5_f32)
                                    .color(p.muted),
                            )
                            .on_hover_text(counted(*b, "byte", "bytes"));
                        }
                    });
                    if let Some(entry) = entry {
                        let original = source
                            .as_ref()
                            .map_or(entry.original(), |(_, path)| path.as_str());
                        ui.label(
                            RichText::new(format!("Original archive · {original}"))
                                .size(11.5_f32)
                                .color(p.muted),
                        )
                        .on_hover_text(reference.as_str());
                        let trail = entry.paths().collect::<Vec<_>>().join(" / ");
                        if !trail.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(trail)
                                        .monospace()
                                        .size(11.5_f32)
                                        .color(p.text),
                                )
                                .wrap(),
                            );
                        }
                    } else if target_path.contains('/') {
                        ui.label(
                            RichText::new(target_path)
                                .monospace()
                                .size(11.5_f32)
                                .color(p.muted),
                        );
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(description).size(12.5_f32).color(p.muted),
                        )
                        .wrap(),
                    );
                }
                Contents::ReviewFile(selected) => {
                    let probed = probe_path(&selected.name, None);
                    ui.label(design::caption("Published finding  /  Reviewer evidence", p.muted));
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        design::pill_tag(ui, probed.tag, probed.color, true, false);
                        ui.add(
                            egui::Label::new(
                                design::semibold(&selected.name, 16.0_f32).color(p.text),
                            )
                            .wrap(),
                        )
                        .on_hover_text(format!(
                            "Finding: {}\nObject: {}",
                            selected.finding, selected.object
                        ));
                    });
                    ui.label(
                        RichText::new(probed.display_name)
                            .size(12.0_f32)
                            .color(p.muted),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(description).size(12.5_f32).color(p.muted),
                        )
                        .wrap(),
                    );
                }
                Contents::Printed { source, document } => {
                    let pdf_p = probe_path("document.pdf", Some("application/pdf"));
                    ui.label(design::caption("Print preview  /  Generated PDF", p.muted));
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        design::pill_tag(ui, pdf_p.tag, pdf_p.color, true, false);
                        ui.add(
                            egui::Label::new(
                                design::semibold(basename(&source.path), 16.0_f32).color(p.text),
                            )
                            .wrap(),
                        )
                        .on_hover_text(format!("{}\n{}", source.path, source.reference));
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(
                            RichText::new(format!(
                                "{}  ·  {}",
                                counted(document.pages.into(), "page", "pages"),
                                size(document.pdf.len() as u64)
                            ))
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted),
                        )
                        .on_hover_text(counted(document.pdf.len() as u64, "byte", "bytes"));
                        if let Some(pkg) = &source.package {
                            design::pill_tag(ui, "Issued edition", TEAL, false, false)
                                .on_hover_text(pkg);
                        }
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(description).size(12.5_f32).color(p.muted),
                        )
                        .wrap(),
                    );
                }
            }
        })
        .response;
    design::specimen_card_chrome(ui.painter(), card_resp.rect, 7.0_f32, None, p, dark);

    if let Some(new_fmt) = rename_for_format {
        if new_fmt == HandoffFormat::Folder {
            if let Some(stem) = dialog.name.strip_suffix(".zip") {
                dialog.name = stem.to_owned();
            }
        } else if !dialog.name.ends_with(".zip") {
            dialog.name.push_str(".zip");
        }
    }
}
