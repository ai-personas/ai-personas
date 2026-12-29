//! Read-only navigation of authored library paths and original archive members.
use super::{design, theme};
use ai_personas::library_folders;
use eframe::egui::{self, pos2, vec2, Color32, Rect, RichText, Sense, Stroke, Ui};
use std::sync::Arc;

#[derive(Default, Clone)]
pub(super) struct Folders {
    pub directory: String,
}
impl Folders {
    /// Returns true when the user changes the location (reset paging).
    pub fn location(&mut self, ui: &mut Ui, root: &str, searching: bool) -> bool {
        let p = theme::palette(ui);
        if searching {
            ui.add(
                egui::Label::new(
                    RichText::new("Search results · all folders")
                        .size(theme::SMALL_TEXT)
                        .color(p.muted_subtle()),
                )
                .wrap(),
            );
            return false;
        }
        let mut go: Option<String> = None;
        if self.directory.is_empty() {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                theme::glyph(ui, theme::Icon::Folder, p.muted);
                ui.add(
                    egui::Label::new(design::semibold(root, 13.5_f32).color(p.text)).truncate(),
                )
                .on_hover_text(root);
            });
            return false;
        }

        let mut segments: Vec<(&str, String)> = Vec::new();
        segments.push((root, String::new()));
        let mut acc = String::new();
        for part in self.directory.split('/').filter(|s| !s.is_empty()) {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(part);
            segments.push((part, acc.clone()));
        }

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0_f32;

            // Quiet `↑ Up` parent-folder control with hairline border at rest.
            let up_galley = egui::WidgetText::from(design::medium("↑ Up", 12.0_f32)).into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            );
            let up_sz = up_galley.size();
            let up_size = vec2(
                (up_sz.x + 12.0_f32).ceil(),
                (up_sz.y + 6.0_f32).max(22.0_f32).ceil(),
            );
            let (up_rect, up_resp) = ui.allocate_exact_size(up_size, Sense::click());
            let up_resp = up_resp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Parent folder");
            let up_active = up_resp.is_pointer_button_down_on();
            let up_hovered = up_resp.hovered() || up_resp.has_focus();
            let up_fill = if up_active {
                p.selection
            } else if up_hovered {
                p.hover
            } else {
                Color32::TRANSPARENT
            };
            let up_surface = if up_fill == Color32::TRANSPARENT {
                p.panel
            } else {
                up_fill
            };
            let up_border = if up_resp.has_focus() {
                p.accent
            } else if up_hovered || up_active {
                p.border
            } else {
                p.hairline
            };
            ui.painter().rect(
                up_rect,
                5.0_f32,
                up_fill,
                Stroke::new(1.0_f32, up_border),
                egui::StrokeKind::Inside,
            );
            ui.painter().galley(
                pos2(
                    up_rect.center().x - up_sz.x * 0.5_f32,
                    up_rect.center().y - up_sz.y * 0.5_f32,
                ),
                up_galley,
                if up_hovered || up_active {
                    p.ink_on(p.text, up_surface)
                } else {
                    p.muted
                },
            );
            up_resp.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "Parent folder")
            });
            if up_resp.clicked() {
                go = Some(
                    self.directory
                        .rsplit_once('/')
                        .map_or("", |pair| pair.0)
                        .to_owned(),
                );
            }

            ui.add_space(3.0_f32);

            // Responsive breadcrumb bar: measure natural widths of `[root, mid..., leaf]`
            // and collapse intermediate ancestors into a compact clickable `…` crumb whenever
            // showing every segment would cramp the active leaf (< 80px) or ancestors (< 48px).
            const CRUMB_GAP: f32 = 2.0_f32;
            const SEP_W: f32 = 8.0_f32;
            const SEP_STRIDE: f32 = SEP_W + CRUMB_GAP * 2.0_f32;
            const PAD_X: f32 = 4.0_f32;
            const ELLIP_PAD_X: f32 = 3.0_f32;
            const ELLIP_MIN_W: f32 = 18.0_f32;
            const LEAF_MIN_W: f32 = 80.0_f32;
            const MID_MIN_W: f32 = 48.0_f32;
            const ROOT_MIN_W: f32 = 54.0_f32;

            ui.spacing_mut().item_spacing.x = CRUMB_GAP;
            let avail_w = ui.available_width().max(0.0_f32);
            let last_idx = segments.len().saturating_sub(1);
            let (leaf_label, _) = &segments[last_idx];
            let leaf_nat_galley = measure_galley(ui, design::semibold(*leaf_label, 12.5_f32));
            let leaf_nat_w = leaf_nat_galley.size().x.ceil();

            let mut ancestors: Vec<AncestorCrumb<'_>> = Vec::new();
            if segments.len() >= 2 {
                let nat_galleys: Vec<Arc<egui::Galley>> = segments[..last_idx]
                    .iter()
                    .map(|(label, _)| measure_galley(ui, design::medium(*label, 12.5_f32)))
                    .collect();
                let nat_ws: Vec<f32> = nat_galleys
                    .iter()
                    .map(|g| (g.size().x + PAD_X * 2.0_f32).ceil())
                    .collect();
                let root_nat_w = nat_ws[0];
                let root_floor = root_nat_w.min(ROOT_MIN_W);
                let leaf_floor = leaf_nat_w.min(LEAF_MIN_W);

                if segments.len() == 2 {
                    // 1 level deep (`Library › leaf`): keep root + leaf unless ultra-narrow.
                    if avail_w >= root_floor + SEP_STRIDE + 24.0_f32 {
                        let usable = (avail_w - SEP_STRIDE).max(0.0_f32);
                        let root_w = root_nat_w
                            .min((usable - leaf_floor).max(root_floor).floor());
                        ancestors.push(AncestorCrumb {
                            label: segments[0].0,
                            target: segments[0].1.clone(),
                            tooltip: "Return to top level".to_owned(),
                            aria_label: segments[0].0.to_owned(),
                            nat_galley: Arc::clone(&nat_galleys[0]),
                            max_w: root_w,
                            pad_x: PAD_X,
                            min_w: 0.0_f32,
                        });
                    }
                } else {
                    // 2+ levels deep: show full trail only when root, every intermediate
                    // ancestor (>= 48px), and the active leaf (>= 80px) all fit cleanly.
                    let full_chevs_w = last_idx as f32 * SEP_STRIDE;
                    let mids_min_w: f32 =
                        nat_ws[1..last_idx].iter().map(|&w| w.min(MID_MIN_W)).sum();
                    let min_uncollapsed_w = root_nat_w + mids_min_w + leaf_floor + full_chevs_w;

                    if min_uncollapsed_w <= avail_w {
                        let mut surplus = (avail_w - min_uncollapsed_w).max(0.0_f32);
                        // Prioritize the active leaf up to its full natural width first.
                        let leaf_extra = (leaf_nat_w - leaf_floor).max(0.0_f32).min(surplus);
                        surplus -= leaf_extra;

                        let mut mid_alloc: Vec<f32> = nat_ws[1..last_idx]
                            .iter()
                            .map(|&w| w.min(MID_MIN_W))
                            .collect();
                        for _ in 0..mid_alloc.len() {
                            if surplus < 1.0_f32 {
                                break;
                            }
                            let needing = mid_alloc
                                .iter()
                                .enumerate()
                                .filter(|&(j, &w)| w < nat_ws[j + 1])
                                .count();
                            if needing == 0 {
                                break;
                            }
                            let share = (surplus / needing as f32).floor();
                            if share < 1.0_f32 {
                                let mut rem = surplus.floor() as usize;
                                for (j, w) in mid_alloc.iter_mut().enumerate().rev() {
                                    if rem == 0 {
                                        break;
                                    }
                                    if *w < nat_ws[j + 1] {
                                        *w += 1.0_f32;
                                        rem -= 1;
                                    }
                                }
                                break;
                            }
                            let mut used = 0.0_f32;
                            for (j, w) in mid_alloc.iter_mut().enumerate() {
                                let need = (nat_ws[j + 1] - *w).max(0.0_f32);
                                let add = need.min(share);
                                *w += add;
                                used += add;
                            }
                            surplus = (surplus - used).max(0.0_f32);
                        }

                        ancestors.push(AncestorCrumb {
                            label: segments[0].0,
                            target: segments[0].1.clone(),
                            tooltip: "Return to top level".to_owned(),
                            aria_label: segments[0].0.to_owned(),
                            nat_galley: Arc::clone(&nat_galleys[0]),
                            max_w: root_nat_w,
                            pad_x: PAD_X,
                            min_w: 0.0_f32,
                        });
                        for (j, &alloc_w) in mid_alloc.iter().enumerate() {
                            let idx = j + 1;
                            let &(seg_label, ref seg_target) = &segments[idx];
                            ancestors.push(AncestorCrumb {
                                label: seg_label,
                                target: seg_target.clone(),
                                tooltip: format!("Open {seg_target}/"),
                                aria_label: seg_label.to_owned(),
                                nat_galley: Arc::clone(&nat_galleys[idx]),
                                max_w: alloc_w,
                                pad_x: PAD_X,
                                min_w: 0.0_f32,
                            });
                        }
                    } else {
                        // Collapse intermediate ancestors `segments[1..last_idx]` into a single
                        // compact clickable `…` crumb jumping to the parent folder.
                        let ellip_galley = measure_galley(ui, design::medium("…", 12.5_f32));
                        let ellip_w = (ellip_galley.size().x + ELLIP_PAD_X * 2.0_f32)
                            .ceil()
                            .max(ELLIP_MIN_W);
                        let parent_target = &segments[last_idx - 1].1;
                        let ellip_tip = if last_idx == 2 {
                            format!("Open {parent_target}/")
                        } else {
                            format!("Collapsed: {parent_target}/\nClick to open {parent_target}/")
                        };

                        if avail_w >= root_floor + ellip_w + SEP_STRIDE * 2.0_f32 + 36.0_f32 {
                            let usable = (avail_w - ellip_w - SEP_STRIDE * 2.0_f32).max(0.0_f32);
                            let root_w = root_nat_w
                                .min((usable - leaf_floor).max(root_floor).floor());
                            ancestors.push(AncestorCrumb {
                                label: segments[0].0,
                                target: segments[0].1.clone(),
                                tooltip: "Return to top level".to_owned(),
                                aria_label: segments[0].0.to_owned(),
                                nat_galley: Arc::clone(&nat_galleys[0]),
                                max_w: root_w,
                                pad_x: PAD_X,
                                min_w: 0.0_f32,
                            });
                            ancestors.push(AncestorCrumb {
                                label: "…",
                                target: parent_target.clone(),
                                tooltip: ellip_tip,
                                aria_label: format!("Open {parent_target}/"),
                                nat_galley: ellip_galley,
                                max_w: ellip_w,
                                pad_x: ELLIP_PAD_X,
                                min_w: ELLIP_MIN_W,
                            });
                        } else if avail_w >= ellip_w + SEP_STRIDE + 24.0_f32 {
                            ancestors.push(AncestorCrumb {
                                label: "…",
                                target: parent_target.clone(),
                                tooltip: ellip_tip,
                                aria_label: format!("Open {parent_target}/"),
                                nat_galley: ellip_galley,
                                max_w: ellip_w,
                                pad_x: ELLIP_PAD_X,
                                min_w: ELLIP_MIN_W,
                            });
                        }
                    }
                }
            }

            for crumb in ancestors {
                paint_ancestor_crumb(ui, p, crumb, &mut go);
                paint_chevron(ui, p, SEP_W);
            }
            paint_leaf_crumb(ui, p, leaf_label, &self.directory, leaf_nat_galley);
        });

        drop(segments);
        if let Some(dir) = go {
            self.directory = dir;
            true
        } else {
            false
        }
    }

    pub fn open_button(&mut self, ui: &mut Ui, name: &str, files: usize) -> bool {
        let p = theme::palette(ui);
        let path = library_folders::child(&self.directory, name);
        let count_text = if files == 1 {
            "1 file".to_owned()
        } else {
            format!("{files} files")
        };
        let hint = format!("{path}/ · {count_text}");

        let row_w = ui.available_width().max(120.0_f32);
        let row_h = 30.0_f32;
        let (rect, mut resp) = ui.allocate_exact_size(vec2(row_w, row_h), Sense::click());
        resp = resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(&hint);
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), &hint)
        });

        let hovered = resp.hovered() || resp.has_focus();
        let active = resp.is_pointer_button_down_on();
        let surface = if active {
            p.selection
        } else if hovered {
            p.hover
        } else {
            p.panel
        };

        let painter = ui.painter();
        if active || hovered {
            painter.rect_filled(rect, 6.0_f32, surface);
        } else {
            painter.line_segment(
                [
                    pos2(rect.left() + 6.0_f32, rect.bottom() - 0.5_f32),
                    pos2(rect.right() - 6.0_f32, rect.bottom() - 0.5_f32),
                ],
                Stroke::new(1.0_f32, p.hairline),
            );
        }
        if resp.has_focus() {
            painter.rect_stroke(
                rect,
                6.0_f32,
                Stroke::new(1.0_f32, p.accent),
                egui::StrokeKind::Inside,
            );
        }

        // Folder glyph inside unified clickable hit area with guaranteed WCAG-AA contrast.
        let icon_rect = Rect::from_center_size(
            pos2(rect.left() + 14.0_f32, rect.center().y),
            vec2(15.0_f32, 15.0_f32),
        );
        let icon_col = p.ink_on(theme::ACCENT, surface);
        theme::paint_icon(painter, icon_rect, theme::Icon::Folder, icon_col);

        // Right-aligned chevron + clean borderless monospace file count.
        let chev_rect = Rect::from_center_size(
            pos2(rect.right() - 12.0_f32, rect.center().y),
            vec2(11.0_f32, 11.0_f32),
        );
        theme::paint_icon(
            painter,
            chev_rect,
            theme::Icon::ChevronRight,
            if hovered || active {
                p.ink_on(p.text, surface)
            } else {
                p.ink_on(p.muted_subtle(), surface)
            },
        );

        let mut text_right = chev_rect.left() - 8.0_f32;
        if row_w >= 140.0_f32 {
            let count_galley =
                egui::WidgetText::from(RichText::new(&count_text).monospace().size(11.0_f32))
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Extend),
                        f32::INFINITY,
                        egui::FontSelection::Default,
                    );
            let cg_sz = count_galley.size();
            let count_right = chev_rect.left() - 8.0_f32;
            let count_left = count_right - cg_sz.x;
            if count_left > icon_rect.right() + 40.0_f32 {
                painter.galley(
                    pos2(count_left, rect.center().y - cg_sz.y * 0.5_f32),
                    count_galley,
                    p.ink_on(p.muted_subtle(), surface),
                );
                text_right = count_left - 10.0_f32;
            }
        }

        let text_left = icon_rect.right() + 8.0_f32;
        let max_name_w = (text_right - text_left).max(24.0_f32);
        let name_galley = egui::WidgetText::from(design::semibold(name, 13.5_f32)).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_name_w,
            egui::FontSelection::Default,
        );
        let ng_h = name_galley.size().y;
        painter.galley(
            pos2(text_left, rect.center().y - ng_h * 0.5_f32),
            name_galley,
            p.ink_on(p.text, surface),
        );

        let enter = resp.clicked();
        if enter {
            self.directory = path;
        }
        enter
    }
}

struct AncestorCrumb<'a> {
    label: &'a str,
    target: String,
    tooltip: String,
    aria_label: String,
    nat_galley: Arc<egui::Galley>,
    max_w: f32,
    pad_x: f32,
    min_w: f32,
}

fn measure_galley(ui: &Ui, text: RichText) -> Arc<egui::Galley> {
    egui::WidgetText::from(text).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    )
}

fn paint_ancestor_crumb(
    ui: &mut Ui,
    p: theme::Palette,
    crumb: AncestorCrumb<'_>,
    go: &mut Option<String>,
) {
    const PAD_Y: f32 = 2.5_f32;
    const MIN_H: f32 = 22.0_f32;
    let avail = ui.available_width().max(0.0_f32);
    let max_outer = crumb.max_w.min(avail);
    if max_outer < 1.0_f32 {
        return;
    }
    let max_text_w = (max_outer - crumb.pad_x * 2.0_f32).max(0.0_f32);
    let galley = if crumb.nat_galley.size().x <= max_text_w {
        crumb.nat_galley
    } else {
        egui::WidgetText::from(design::medium(crumb.label, 12.5_f32)).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_text_w,
            egui::FontSelection::Default,
        )
    };
    let g_sz = galley.size();
    let seg_w = (g_sz.x + crumb.pad_x * 2.0_f32)
        .ceil()
        .max(crumb.min_w)
        .min(max_outer);
    let seg_size = vec2(seg_w, (g_sz.y + PAD_Y * 2.0_f32).max(MIN_H).ceil());
    let (seg_rect, seg_resp) = ui.allocate_exact_size(seg_size, Sense::click());
    let seg_resp = seg_resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(crumb.tooltip);
    let hovered = seg_resp.hovered() || seg_resp.has_focus();
    if hovered {
        ui.painter().rect_filled(seg_rect, 4.0_f32, p.hover);
    }
    if seg_resp.has_focus() {
        ui.painter().rect_stroke(
            seg_rect,
            4.0_f32,
            Stroke::new(1.0_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    let text_x = if g_sz.x + crumb.pad_x * 2.0_f32 <= seg_rect.width() {
        seg_rect.center().x - g_sz.x * 0.5_f32
    } else {
        seg_rect.left() + crumb.pad_x
    };
    ui.painter()
        .with_clip_rect(seg_rect.intersect(ui.clip_rect()))
        .galley(
            pos2(text_x, seg_rect.center().y - g_sz.y * 0.5_f32),
            galley,
            if hovered {
                p.ink_on(p.text, p.hover)
            } else {
                p.muted
            },
        );
    seg_resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            crumb.aria_label.as_str(),
        )
    });
    if seg_resp.clicked() {
        *go = Some(crumb.target);
    }
}

fn paint_chevron(ui: &mut Ui, p: theme::Palette, sep_w: f32) {
    let (sep_rect, _) = ui.allocate_exact_size(vec2(sep_w, 16.0_f32), Sense::hover());
    theme::paint_icon(
        ui.painter(),
        Rect::from_center_size(sep_rect.center(), vec2(9.0_f32, 9.0_f32)),
        theme::Icon::ChevronRight,
        p.muted_subtle(),
    );
}

fn paint_leaf_crumb(
    ui: &mut Ui,
    p: theme::Palette,
    label: &str,
    full_path: &str,
    nat_galley: Arc<egui::Galley>,
) {
    const PAD_Y: f32 = 2.5_f32;
    const MIN_H: f32 = 22.0_f32;
    let avail = ui.available_width().max(0.0_f32);
    if avail < 1.0_f32 {
        return;
    }
    let galley = if nat_galley.size().x <= avail {
        nat_galley
    } else {
        egui::WidgetText::from(design::semibold(label, 12.5_f32)).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            avail,
            egui::FontSelection::Default,
        )
    };
    let g_sz = galley.size();
    let leaf_size = vec2(
        g_sz.x.ceil().min(avail),
        (g_sz.y + PAD_Y * 2.0_f32).max(MIN_H).ceil(),
    );
    let (leaf_rect, leaf_resp) = ui.allocate_exact_size(leaf_size, Sense::hover());
    ui.painter()
        .with_clip_rect(leaf_rect.intersect(ui.clip_rect()))
        .galley(
            pos2(leaf_rect.left(), leaf_rect.center().y - g_sz.y * 0.5_f32),
            galley,
            p.text,
        );
    leaf_resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Label, ui.is_enabled(), label)
    });
    leaf_resp.on_hover_text(full_path);
}
