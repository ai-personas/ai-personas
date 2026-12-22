use super::super::*;
use super::vad::{vad_semantic_hue, VAD_WARM_ROSE};
use super::{
    bezier_bounds, cubic_bezier_point, fast_contract, paint_arc, paint_bezier_arrowhead,
    point_to_bezier_dist_sq, sample_bezier_into, InputView, NetworkNode,
};
use ai_personas::persona_model::Evaluation;

#[derive(Clone, Copy, PartialEq, Eq)]
struct EdgeKey {
    tensor: Tensor,
    row: usize,
    column: usize,
}

fn hash_cathedral_model(model: &ai_personas::persona_model::ModelPackage) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    model.version.hash(&mut h);
    model.persona.hash(&mut h);
    model.contract.hash(&mut h);
    model.predecessor.hash(&mut h);
    model.hidden_units.hash(&mut h);
    model.parameters.len().hash(&mut h);
    for param in &model.parameters {
        (param.tensor as u8).hash(&mut h);
        param.row.hash(&mut h);
        param.column.hash(&mut h);
        param.value.to_bits().hash(&mut h);
    }
    h.finish()
}

struct CachedSynapseGeom {
    tensor: Tensor,
    row: usize,
    column: usize,
    src: NetworkNode,
    dst: NetworkNode,
    channel_known: bool,
    weight: f64,
    ctrl: [egui::Pos2; 4],
    bounds: [f32; 4],
    midpoint: egui::Pos2,
    pts_hi: Vec<egui::Pos2>,
    pts_lo: Vec<egui::Pos2>,
}

struct CachedCathedralGeom {
    model_hash: u64,
    rect_bits: [u32; 4],
    sw_gl: bool,
    hidden_biases: Vec<f64>,
    output_biases: Vec<f64>,
    input_pos: Vec<egui::Pos2>,
    hidden_pos: Vec<egui::Pos2>,
    output_pos: Vec<egui::Pos2>,
    in_out_deg: Vec<usize>,
    hid_in_deg: Vec<usize>,
    hid_out_deg: Vec<usize>,
    max_edge_weight: f64,
    edges: Vec<CachedSynapseGeom>,
}

struct CachedParamRow {
    edge_key: EdgeKey,
    tensor_str: &'static str,
    role: &'static str,
    role_color: Option<Color32>,
    pathway: String,
    coordinate: String,
    search_haystack: String,
    value: f64,
}

struct CachedParamBase {
    model_hash: u64,
    bias_total: usize,
    direct_count: usize,
    hidden_total: usize,
    positive_count: usize,
    negative_count: usize,
    max_abs: f64,
    rows: Vec<CachedParamRow>,
}

#[derive(Clone, Copy, Default)]
struct MatrixCell {
    val: f64,
    known: f64,
}

impl MatrixCell {
    fn has_val(self) -> bool {
        self.val.abs() >= 1e-9_f64
    }

    fn has_known(self) -> bool {
        self.known.abs() >= 1e-9_f64
    }

    fn is_dual(self) -> bool {
        self.has_val() && self.has_known()
    }

    fn dominant(self) -> f64 {
        if self.known.abs() > self.val.abs() {
            self.known
        } else {
            self.val
        }
    }
}

/// Interactive Signed Weight Matrix Heatmap (`12 outputs + H hidden` × `Bias + 18 inputs`)
/// painted with `egui::Painter` using a single O(1) grid interaction covering ALL cells
/// including zeros, row+column crosshair highlights, dual `(val + known)` split indicators,
/// and live hovered column/weight readout. Clicking any cell returns a filter string.
fn paint_parameter_heatmap(
    ui: &mut Ui,
    character: &data::Character,
    contract: &FeatureContract,
    max_abs: f64,
    p: theme::Palette,
) -> Option<String> {
    let dark = p.dark;
    let pos_ink = p.ink(TEAL);
    let neg_ink = p.ink(p.coral);
    let scale = max_abs.max(1e-6_f64);
    let n_in = contract.inputs.len();
    let n_out = contract.outputs.len();
    let n_hid = character.model.hidden_units;

    // Preserve both `value` and `known` channels per (row, col) so dual cells render clearly.
    let mut direct_grid = vec![vec![MatrixCell::default(); n_in + 1]; n_out];
    let mut hidden_in_grid = vec![vec![MatrixCell::default(); n_in + 1]; n_hid];
    let mut hidden_out_grid = vec![vec![MatrixCell::default(); n_hid]; n_out];
    for param in &character.model.parameters {
        match param.tensor {
            Tensor::Bias if param.row < n_out => direct_grid[param.row][0].val = param.value,
            Tensor::Direct if param.row < n_out && param.column / 2 < n_in => {
                let col = 1 + param.column / 2;
                if param.column % 2 == 0 {
                    direct_grid[param.row][col].val = param.value;
                } else {
                    direct_grid[param.row][col].known = param.value;
                }
            }
            Tensor::HiddenBias if param.row < n_hid => {
                hidden_in_grid[param.row][0].val = param.value;
            }
            Tensor::Hidden if param.row < n_hid && param.column / 2 < n_in => {
                let col = 1 + param.column / 2;
                if param.column % 2 == 0 {
                    hidden_in_grid[param.row][col].val = param.value;
                } else {
                    hidden_in_grid[param.row][col].known = param.value;
                }
            }
            Tensor::Output if param.row < n_out && param.column < n_hid => {
                hidden_out_grid[param.row][param.column].val = param.value;
            }
            _ => {}
        }
    }

    let mut picked_filter: Option<String> = None;
    card(ui).inner_margin(10).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            eyebrow(ui, "Enduring climate weights · U, c, b, W, V");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new("Hover any cell · click to filter")
                        .size(10.0_f32)
                        .color(p.muted),
                );
            });
        });
        ui.add_space(4.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0_f32;
            ui.label(RichText::new("■ Positive").size(10.5_f32).color(pos_ink));
            ui.label(RichText::new("■ Negative").size(10.5_f32).color(neg_ink));
            ui.label(RichText::new("□ Zero").size(10.5_f32).color(p.muted));
            ui.label(RichText::new("◢ val+known").size(10.5_f32).color(p.muted))
                .on_hover_text(
                    "Diagonal split cell indicates both value (upper-left) and known-mask (lower-right) channels have nonzero weights.",
                );
        });
        ui.add_space(6.0_f32);

        let cols = n_in + 1 + n_hid;
        let label_w = 46.0_f32;
        let avail_w = ui.available_width().max(220.0_f32);
        let cell = ((avail_w - label_w - 8.0_f32) / cols.max(1) as f32).clamp(10.0_f32, 20.0_f32);
        let header_h = 22.0_f32;
        let section_gap = if n_hid > 0 { 16.0_f32 } else { 0.0_f32 };
        let total_h =
            header_h + (n_out as f32) * cell + section_gap + (n_hid as f32) * cell + 10.0_f32;
        let (rect, grid_resp) =
            ui.allocate_exact_size(egui::vec2(avail_w, total_h), egui::Sense::click());
        let painter = ui.painter_at(rect);
        let well_fill = if dark { p.plinth } else { p.field };
        painter.rect(
            rect,
            7,
            well_fill,
            Stroke::new(1.0_f32, p.border),
            egui::StrokeKind::Inside,
        );

        let grid_x0 = rect.left() + label_w;
        let grid_y0 = rect.top() + header_h;
        let hy0 = grid_y0 + n_out as f32 * cell + section_gap;

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum HeatmapHit {
            Output { r: usize, c: usize },
            Hidden { h: usize, c: usize },
        }
        let hit_at = |pos: egui::Pos2| -> Option<HeatmapHit> {
            let cf = (pos.x - grid_x0) / cell;
            if cf < 0.0_f32 {
                return None;
            }
            let c = cf.floor() as usize;
            let out_bottom = grid_y0 + n_out as f32 * cell;
            if pos.y >= grid_y0 && pos.y < out_bottom && c < cols {
                let r = ((pos.y - grid_y0) / cell).floor() as usize;
                if r < n_out {
                    return Some(HeatmapHit::Output { r, c });
                }
            }
            if n_hid > 0 {
                let hid_bottom = hy0 + n_hid as f32 * cell;
                if pos.y >= hy0 && pos.y < hid_bottom && c <= n_in {
                    let h = ((pos.y - hy0) / cell).floor() as usize;
                    if h < n_hid {
                        return Some(HeatmapHit::Hidden { h, c });
                    }
                }
            }
            None
        };
        let hovered_hit = grid_resp.hover_pos().and_then(hit_at);
        let clicked_hit = grid_resp
            .interact_pointer_pos()
            .filter(|_| grid_resp.clicked())
            .and_then(hit_at);

        let hovered_col = hovered_hit.map(|hit| match hit {
            HeatmapHit::Output { c, .. } | HeatmapHit::Hidden { c, .. } => c,
        });

        // Column header markers (B, Sit, VAD, Hid)
        painter.text(
            egui::pos2(grid_x0 + cell * 0.5_f32, rect.top() + 11.0_f32),
            egui::Align2::CENTER_CENTER,
            "B",
            FontId::monospace(10.0_f32),
            if hovered_col == Some(0) { p.text } else { p.muted },
        );
        painter.text(
            egui::pos2(grid_x0 + cell * 8.0_f32, rect.top() + 11.0_f32),
            egui::Align2::CENTER_CENTER,
            "15 SITUATIONAL",
            FontId::monospace(10.0_f32),
            if hovered_col.is_some_and(|c| (1..=15.min(n_in)).contains(&c)) {
                p.text
            } else {
                p.muted
            },
        );
        if n_in >= 18 {
            painter.text(
                egui::pos2(grid_x0 + cell * 17.5_f32, rect.top() + 11.0_f32),
                egui::Align2::CENTER_CENTER,
                "VAD",
                FontId::monospace(10.0_f32),
                p.ink(VAD_WARM_ROSE),
            );
        }
        if n_hid > 0 {
            let hx = grid_x0 + (n_in + 1) as f32 * cell + (n_hid as f32 * cell) * 0.5_f32;
            painter.text(
                egui::pos2(hx, rect.top() + 11.0_f32),
                egui::Align2::CENTER_CENTER,
                "H",
                FontId::monospace(10.0_f32),
                p.ink(PURPLE),
            );
        }

        // Crosshair column/row highlight band behind cells
        let crosshair_wash = p.text.gamma_multiply(if dark { 0.085_f32 } else { 0.065_f32 });
        if let Some(hit) = hovered_hit {
            match hit {
                HeatmapHit::Output { r, c } => {
                    let row_band = egui::Rect::from_min_size(
                        egui::pos2(grid_x0, grid_y0 + r as f32 * cell),
                        egui::vec2(cols as f32 * cell, cell),
                    );
                    let col_band = egui::Rect::from_min_size(
                        egui::pos2(grid_x0 + c as f32 * cell, grid_y0),
                        egui::vec2(cell, n_out as f32 * cell),
                    );
                    painter.rect_filled(row_band, 2, crosshair_wash);
                    painter.rect_filled(col_band, 2, crosshair_wash);
                    if n_hid > 0 && c <= n_in {
                        let hid_col = egui::Rect::from_min_size(
                            egui::pos2(grid_x0 + c as f32 * cell, hy0),
                            egui::vec2(cell, n_hid as f32 * cell),
                        );
                        painter.rect_filled(hid_col, 2, crosshair_wash.gamma_multiply(0.65_f32));
                    }
                }
                HeatmapHit::Hidden { h, c } => {
                    let row_band = egui::Rect::from_min_size(
                        egui::pos2(grid_x0, hy0 + h as f32 * cell),
                        egui::vec2((n_in + 1) as f32 * cell, cell),
                    );
                    let col_band = egui::Rect::from_min_size(
                        egui::pos2(grid_x0 + c as f32 * cell, hy0),
                        egui::vec2(cell, n_hid as f32 * cell),
                    );
                    painter.rect_filled(row_band, 2, crosshair_wash);
                    painter.rect_filled(col_band, 2, crosshair_wash);
                    let out_col = egui::Rect::from_min_size(
                        egui::pos2(grid_x0 + c as f32 * cell, grid_y0),
                        egui::vec2(cell, n_out as f32 * cell),
                    );
                    painter.rect_filled(out_col, 2, crosshair_wash.gamma_multiply(0.65_f32));
                }
            }
        }

        let cell_color = |val: f64| -> Color32 {
            if val.abs() < 1e-9_f64 {
                if dark {
                    p.canvas.lerp_to_gamma(p.panel, 0.35_f32)
                } else {
                    p.panel
                }
            } else {
                let frac = (val.abs() / scale).clamp(0.16_f64, 1.0_f64) as f32;
                let base = if val >= 0.0_f64 { pos_ink } else { neg_ink };
                base.gamma_multiply(0.22_f32 + 0.72_f32 * frac)
            }
        };

        let paint_matrix_cell = |cr: egui::Rect, mc: MatrixCell, is_hovered: bool| {
            if mc.is_dual() {
                // Upper-left = value weight, lower-right = known-mask weight
                painter.rect_filled(cr, 2, cell_color(mc.val));
                painter.add(egui::Shape::convex_polygon(
                    vec![cr.right_top(), cr.right_bottom(), cr.left_bottom()],
                    cell_color(mc.known),
                    Stroke::NONE,
                ));
                painter.line_segment(
                    [cr.left_bottom(), cr.right_top()],
                    Stroke::new(0.8_f32, well_fill.gamma_multiply(0.90_f32)),
                );
            } else {
                painter.rect_filled(cr, 2, cell_color(mc.dominant()));
                if mc.has_known() && !mc.has_val() {
                    // Subtle corner notch distinguishing pure known-channel weight
                    let r = 2.0_f32;
                    painter.circle_filled(
                        egui::pos2(cr.right() - 2.6_f32, cr.bottom() - 2.6_f32),
                        r,
                        well_fill.gamma_multiply(0.85_f32),
                    );
                }
            }
            if is_hovered {
                painter.rect_stroke(
                    cr,
                    2,
                    Stroke::new(1.3_f32, p.text),
                    egui::StrokeKind::Inside,
                );
            }
        };

        // Direct + Bias + Hidden->Output rows (12 outputs)
        for (r, out_axis) in contract.outputs.iter().enumerate() {
            let y = grid_y0 + r as f32 * cell;
            let row_hov = matches!(hovered_hit, Some(HeatmapHit::Output { r: hr, .. }) if hr == r);
            painter.text(
                egui::pos2(grid_x0 - 4.0_f32, y + cell * 0.5_f32),
                egui::Align2::RIGHT_CENTER,
                widgets::short_axis_label(&out_axis.id),
                FontId::monospace(10.0_f32),
                if row_hov { p.text } else { p.muted },
            );
            for c in 0..cols {
                let x = grid_x0 + c as f32 * cell;
                let cr = egui::Rect::from_min_size(
                    egui::pos2(x + 1.0_f32, y + 1.0_f32),
                    egui::vec2((cell - 2.0_f32).max(2.0_f32), (cell - 2.0_f32).max(2.0_f32)),
                );
                let mc = if c <= n_in {
                    direct_grid[r][c]
                } else {
                    hidden_out_grid[r][c - n_in - 1]
                };
                let is_hov = hovered_hit == Some(HeatmapHit::Output { r, c });
                paint_matrix_cell(cr, mc, is_hov);
            }
        }

        // Hidden unit rows (Input -> Hidden + HiddenBias)
        if n_hid > 0 {
            painter.text(
                egui::pos2(grid_x0, hy0 - 7.0_f32),
                egui::Align2::LEFT_CENTER,
                "INPUT → HIDDEN ReLU",
                FontId::monospace(10.0_f32),
                p.ink(PURPLE),
            );
            for h in 0..n_hid {
                let y = hy0 + h as f32 * cell;
                let h_label = format!("h{}", h + 1);
                let row_hov =
                    matches!(hovered_hit, Some(HeatmapHit::Hidden { h: hh, .. }) if hh == h);
                painter.text(
                    egui::pos2(grid_x0 - 4.0_f32, y + cell * 0.5_f32),
                    egui::Align2::RIGHT_CENTER,
                    &h_label,
                    FontId::monospace(10.0_f32),
                    if row_hov { p.text } else { p.ink(PURPLE) },
                );
                for c in 0..=n_in {
                    let x = grid_x0 + c as f32 * cell;
                    let cr = egui::Rect::from_min_size(
                        egui::pos2(x + 1.0_f32, y + 1.0_f32),
                        egui::vec2((cell - 2.0_f32).max(2.0_f32), (cell - 2.0_f32).max(2.0_f32)),
                    );
                    let mc = hidden_in_grid[h][c];
                    let is_hov = hovered_hit == Some(HeatmapHit::Hidden { h, c });
                    paint_matrix_cell(cr, mc, is_hov);
                }
            }
        }

        let describe_hit = |hit: HeatmapHit| -> (String, String, MatrixCell, String) {
            match hit {
                HeatmapHit::Output { r, c } => {
                    let dst_axis = &contract.outputs[r];
                    let dst = title(&dst_axis.id);
                    if c == 0 {
                        (
                            "Bias".to_owned(),
                            dst,
                            direct_grid[r][0],
                            dst_axis.id.clone(),
                        )
                    } else if c <= n_in {
                        let inp = &contract.inputs[c - 1];
                        (title(&inp.id), dst, direct_grid[r][c], inp.id.clone())
                    } else {
                        let h = c - n_in - 1;
                        (
                            format!("Hidden h{}", h + 1),
                            dst,
                            hidden_out_grid[r][h],
                            format!("h{}", h + 1),
                        )
                    }
                }
                HeatmapHit::Hidden { h, c } => {
                    let h_lbl = format!("h{}", h + 1);
                    let dst = format!("Hidden {h_lbl}");
                    if c == 0 {
                        ("Bias".to_owned(), dst, hidden_in_grid[h][0], h_lbl)
                    } else {
                        let inp = &contract.inputs[c - 1];
                        (title(&inp.id), dst, hidden_in_grid[h][c], inp.id.clone())
                    }
                }
            }
        };

        if let Some(hit) = clicked_hit {
            let (_, _, _, token) = describe_hit(hit);
            picked_filter = Some(token);
        }

        let live_readout = if let Some(hit) = hovered_hit {
            let (src, dst, mc, _) = describe_hit(hit);
            let (tip, readout, tone) = if mc.is_dual() {
                (
                    format!(
                        "{src} → {dst}\nvalue channel: {:+.5}\nknown channel: {:+.5}\nClick to filter table",
                        mc.val, mc.known
                    ),
                    format!("{src} → {dst} · val {:+.3} · known {:+.3}", mc.val, mc.known),
                    if mc.dominant() >= 0.0_f64 { pos_ink } else { neg_ink },
                )
            } else if mc.has_val() {
                (
                    format!("{src} → {dst} = {:+.5}\nClick to filter table", mc.val),
                    format!("{src} → {dst} = {:+.4}", mc.val),
                    if mc.val >= 0.0_f64 { pos_ink } else { neg_ink },
                )
            } else if mc.has_known() {
                (
                    format!(
                        "{src} (known) → {dst} = {:+.5}\nClick to filter table",
                        mc.known
                    ),
                    format!("{src} (known) → {dst} = {:+.4}", mc.known),
                    if mc.known >= 0.0_f64 { pos_ink } else { neg_ink },
                )
            } else {
                (
                    format!("{src} → {dst} = 0.00000 (unwired)\nClick to filter table"),
                    format!("{src} → {dst} = 0 (unwired)"),
                    p.muted,
                )
            };
            grid_resp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tip);
            Some((readout, tone))
        } else {
            None
        };

        ui.add_space(4.0_f32);
        match live_readout {
            Some((text, tone)) => {
                ui.add(
                    egui::Label::new(design::mono_bold(text, 10.5_f32).color(tone))
                        .truncate()
                        .selectable(false),
                );
            }
            None => {
                ui.add(
                    egui::Label::new(
                        RichText::new("Hover any cell (incl. zeros) for column name & signed weight")
                            .monospace()
                            .size(10.0_f32)
                            .color(p.muted),
                    )
                    .truncate()
                    .selectable(false),
                );
            }
        }
    });
    picked_filter
}

impl App {
    /// Lens 2: Full-Stage `Synaptic Cathedral` (Live Graph | Split Graph + Weights | Parameter Matrix)
    pub(super) fn character_cathedral_lens(
        &mut self,
        ui: &mut Ui,
        _person: &Value,
        character: &data::Character,
        _epoch: u64,
        latest_char_use_decision: Option<&Value>,
    ) {
        let p = theme::palette(ui);
        let hue = self.color(&self.persona);
        let eval_pair = self.evaluation(self.character_input);
        let contract = fast_contract();

        let (cathedral_basis_label, cathedral_basis_tone) = match (&eval_pair, self.character_input)
        {
            (Some((_, false)), _) => ("Climate baseline · all unknown", theme::ACCENT),
            (Some((_, true)), InputView::Recorded) => ("Passing Weather · Recorded", TEAL),
            (Some((_, true)), InputView::Next) => ("Passing Weather · Next", TEAL),
            (Some((_, true)), InputView::Baseline) => ("Climate baseline · all unknown", theme::ACCENT),
            (None, InputView::Recorded) => ("Recorded weather unavailable", p.muted),
            (None, InputView::Next) => ("Next weather unavailable", p.muted),
            (None, InputView::Baseline) => ("Climate baseline · all unknown", theme::ACCENT),
        };
        let topo_label = format!(
            "Weather v → Climate (U,c,b,W,V) · {} → {} ReLU → {} ({} coeff)",
            contract.inputs.len(),
            character.model.hidden_units,
            contract.outputs.len(),
            character.model.parameters.len(),
        );

        // Compact 11.5pt right-aligned mode toggle chips (eliminates stacked tab bar)
        let toggle_chip = |ui: &mut Ui, label: &str, active: bool| -> egui::Response {
            let fill = if active { p.wash(hue) } else { p.field };
            let ink = if active { p.ink_on(hue, fill) } else { p.muted };
            let border = if active { p.border_for(hue) } else { p.hairline };
            let rt = if active {
                design::semibold(label, 11.5_f32).color(ink)
            } else {
                design::medium(label, 11.5_f32).color(ink)
            };
            ui.add(
                egui::Button::new(rt)
                    .fill(fill)
                    .stroke(Stroke::new(1.0_f32, border))
                    .corner_radius(5)
                    .small(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
        };

        let mut next_tab: Option<usize> = None;
        let mut trace_clicked = false;
        let show_hint = self.character_tab != 2;

        if ui.available_width() >= 760.0_f32 {
            let mut left_end_x = ui.cursor().left();
            let mut right_min_x = ui.max_rect().right();
            let row = ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                let basis_r = design::pill_tag(
                    ui,
                    cathedral_basis_label,
                    cathedral_basis_tone,
                    false,
                    true,
                );
                let topo_r = ui.label(
                    RichText::new(&topo_label)
                        .monospace()
                        .size(11.0_f32)
                        .color(p.muted),
                );
                left_end_x = basis_r.rect.right().max(topo_r.rect.right());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                    if latest_char_use_decision.is_some() {
                        let resp = theme::ghost_btn(ui, "Trace decision…").on_hover_text(
                            "Open the 2-pane Decision Paths modal for the latest accepted choice",
                        );
                        right_min_x = right_min_x.min(resp.rect.left());
                        if resp.clicked() {
                            trace_clicked = true;
                        }
                        design::divider_v(ui, 14.0_f32);
                    }
                    let r_mat = toggle_chip(ui, "Matrix", self.character_tab == 2);
                    right_min_x = right_min_x.min(r_mat.rect.left());
                    if r_mat.clicked() {
                        next_tab = Some(2);
                    }
                    let r_spl = toggle_chip(ui, "Split", self.character_tab == 9);
                    right_min_x = right_min_x.min(r_spl.rect.left());
                    if r_spl.clicked() {
                        next_tab = Some(9);
                    }
                    let r_grp = toggle_chip(ui, "Graph", self.character_tab == 1);
                    right_min_x = right_min_x.min(r_grp.rect.left());
                    if r_grp.clicked() {
                        next_tab = Some(1);
                    }
                });
            });
            if show_hint {
                let gap_left = left_end_x + 12.0_f32;
                let gap_right = right_min_x - 12.0_f32;
                let gap_w = gap_right - gap_left;
                if gap_w >= 140.0_f32 {
                    let hint_g = egui::WidgetText::from(
                        RichText::new("Hover any node or wire to trace · click to pin")
                            .size(11.0_f32),
                    )
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Truncate),
                        gap_w,
                        egui::FontSelection::Default,
                    );
                    let hsz = hint_g.size();
                    let min_cx = gap_left + hsz.x * 0.5_f32;
                    let max_cx = (gap_right - hsz.x * 0.5_f32).max(min_cx);
                    let cx = row.response.rect.center().x.clamp(min_cx, max_cx);
                    let cy = row.response.rect.center().y;
                    ui.painter().galley(
                        egui::pos2(cx - hsz.x * 0.5_f32, cy - hsz.y * 0.5_f32),
                        hint_g,
                        p.muted,
                    );
                }
            }
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                design::pill_tag(
                    ui,
                    cathedral_basis_label,
                    cathedral_basis_tone,
                    false,
                    true,
                );
                ui.label(
                    RichText::new(&topo_label)
                        .monospace()
                        .size(11.0_f32)
                        .color(p.muted),
                );
                if toggle_chip(ui, "Graph", self.character_tab == 1).clicked() {
                    next_tab = Some(1);
                }
                if toggle_chip(ui, "Split", self.character_tab == 9).clicked() {
                    next_tab = Some(9);
                }
                if toggle_chip(ui, "Matrix", self.character_tab == 2).clicked() {
                    next_tab = Some(2);
                }
                if latest_char_use_decision.is_some()
                    && theme::ghost_btn(ui, "Trace decision…")
                        .on_hover_text(
                            "Open the 2-pane Decision Paths modal for the latest accepted choice",
                        )
                        .clicked()
                {
                    trace_clicked = true;
                }
            });
        }
        if let Some(tab) = next_tab {
            self.character_tab = tab;
        }
        if trace_clicked {
            if let Some(decision) = latest_char_use_decision {
                self.character_paths.open(ui.ctx(), &self.root, decision);
            }
        }
        ui.add_space(5.0_f32);

        if self.character_tab != 9 {
            let split_hover_id = egui::Id::new((
                "cathedral-split-hover-edge",
                &self.root,
                &self.persona,
                &self.work,
            ));
            ui.data_mut(|d| d.insert_temp::<Option<EdgeKey>>(split_hover_id, None));
        }

        if self.character_tab == 2 {
            self.parameter_table(ui, character);
            return;
        }

        let Some((evaluation, _)) = eval_pair else {
            let mut switch_baseline = false;
            design::state_card(
                ui,
                design::StateKind::Empty,
                "Numerical input unavailable",
                "The selected numerical input is unavailable for this activity.",
                |ui| {
                    if self.character_input != InputView::Baseline
                        && ui.small_button("View Baseline").clicked()
                    {
                        switch_baseline = true;
                    }
                },
            );
            if switch_baseline {
                self.character_input = InputView::Baseline;
                let manual_id = egui::Id::new((
                    "character-input-manual",
                    &self.root,
                    &self.persona,
                    &self.work,
                ));
                ui.data_mut(|d| d.insert_temp(manual_id, InputView::Baseline));
                ui.ctx().request_repaint();
            }
            return;
        };
        if evaluation.model != character.baseline.model {
            if ui
                .link("Open the earlier model used by this appraisal")
                .clicked()
            {
                self.open_resource(ui.ctx(), format!("object:{}", evaluation.model));
            }
            return;
        }

        if self.character_tab == 9 && ui.available_width() >= 960.0_f32 {
            let avail_w = ui.available_width();
            let avail_h = ui.available_height().max(420.0_f32);
            let left_w = (avail_w * 0.61_f32).max(580.0_f32);
            let right_w = (avail_w - left_w - 14.0_f32).max(320.0_f32);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0_f32;
                ui.allocate_ui_with_layout(
                    egui::vec2(left_w, avail_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_width(left_w);
                        egui::ScrollArea::both()
                            .id_salt("character-network-split")
                            .max_height(avail_h)
                            .show(ui, |ui| self.network(ui, character, &evaluation, avail_h));
                    },
                );
                ui.allocate_ui_with_layout(
                    egui::vec2(right_w, avail_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_width(right_w);
                        self.parameter_table_compact(ui, character);
                    },
                );
            });
        } else {
            if self.character_tab == 9 {
                let mut open_matrix = false;
                egui::Frame::new()
                    .fill(p.field)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(
                                    "Side-by-side weights require ≥ 960 px width; showing Live Graph.",
                                )
                                .size(12.0_f32)
                                .color(p.muted),
                            );
                            if ui.small_button("Open Parameter Matrix →").clicked() {
                                open_matrix = true;
                            }
                        });
                    });
                if open_matrix {
                    self.character_tab = 2;
                    return;
                }
                ui.add_space(6.0_f32);
            }
            let avail_h = ui.available_height();
            egui::ScrollArea::both()
                .id_salt("character-network")
                .show(ui, |ui| self.network(ui, character, &evaluation, avail_h));
        }
    }

    fn network(
        &self,
        ui: &mut Ui,
        character: &data::Character,
        evaluation: &Evaluation,
        avail_h: f32,
    ) {
        let contract = fast_contract();
        let palette = theme::palette(ui);
        let dark = palette.dark;
        let sw_gl = design::is_software_gl();
        let pos_ink = palette.ink(TEAL);
        let neg_ink = palette.ink(palette.coral);
        let hidden_ink = palette.ink(PURPLE);
        let person_ink = palette.ink(self.color(&self.persona));
        let vad_rose_ink = palette.ink(VAD_WARM_ROSE);
        let amber_ink = palette.ink(palette.amber);

        let is_vad_axis = |id: &str| matches!(id, "valence" | "arousal" | "dominance");
        let mut sit_indices = Vec::new();
        let mut vad_indices = Vec::new();
        for (i, axis) in contract.inputs.iter().enumerate() {
            if is_vad_axis(&axis.id) {
                vad_indices.push(i);
            } else {
                sit_indices.push(i);
            }
        }

        let input_values: Vec<Option<f64>> = contract
            .inputs
            .iter()
            .map(|axis| {
                evaluation
                    .appraisal
                    .features
                    .get(&axis.id)
                    .and_then(|f| f.value)
                    .filter(|v| v.is_finite())
            })
            .collect();
        let mut input_channels = Vec::with_capacity(contract.inputs.len() * 2);
        for val in &input_values {
            match val {
                Some(v) => {
                    input_channels.push(*v);
                    input_channels.push(1.0_f64);
                }
                None => {
                    input_channels.push(0.0_f64);
                    input_channels.push(0.0_f64);
                }
            }
        }

        let hidden_count = character.model.hidden_units;
        let medallion_r: f32 = if hidden_count > 9 { 18.0_f32 } else { 21.0_f32 };
        let has_both_groups = !sit_indices.is_empty() && !vad_indices.is_empty();
        let in_intervals = (sit_indices.len().saturating_sub(1)
            + vad_indices.len().saturating_sub(1)) as f32;
        let (header_h, footer_h, group_gap, row_step, body_min) = if avail_h >= 460.0_f32 {
            let hh = if avail_h < 560.0_f32 { 64.0_f32 } else { 72.0_f32 };
            let fh = 26.0_f32;
            let gg = if has_both_groups {
                if avail_h < 560.0_f32 { 25.0_f32 } else { 30.0_f32 }
            } else {
                0.0_f32
            };
            let target_body = (avail_h - hh - fh - 4.0_f32).max(340.0_f32);
            let step = if in_intervals > 0.0_f32 {
                ((target_body - gg) / in_intervals).clamp(19.5_f32, 25.5_f32)
            } else {
                25.5_f32
            };
            (hh, fh, gg, step, target_body.min(442.0_f32))
        } else {
            let gg = if has_both_groups { 34.0_f32 } else { 0.0_f32 };
            (76.0_f32, 30.0_f32, gg, 25.5_f32, 442.0_f32)
        };
        let sit_span = sit_indices.len().saturating_sub(1) as f32 * row_step;
        let vad_span = vad_indices.len().saturating_sub(1) as f32 * row_step;
        let input_total_span = sit_span + group_gap + vad_span;
        let hidden_needed = if hidden_count > 0 {
            hidden_count as f32 * (medallion_r * 2.0_f32 + 18.0_f32)
        } else {
            0.0_f32
        };
        let out_step = (row_step * 1.40_f32).clamp(26.0_f32, 36.0_f32);
        let output_needed = contract.outputs.len().saturating_sub(1) as f32 * out_step;
        let body_span = input_total_span
            .max(hidden_needed)
            .max(output_needed)
            .max(body_min);
        let height = header_h + body_span + footer_h;
        let width = ui.available_width().max(540.0_f32);

        let (rect, bg_resp) =
            ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
        let left_inset = (width * 0.24_f32).clamp(148.0_f32, 206.0_f32);
        let right_inset = (width * 0.26_f32).clamp(168.0_f32, 228.0_f32);
        let left = rect.left() + left_inset;
        let right = rect.right() - right_inset;
        let mid = (left + right) * 0.5_f32;
        let top = rect.top() + header_h;

        let input_y0 = top + (body_span - input_total_span).max(0.0_f32) * 0.5_f32;
        let vad_y0 = input_y0 + sit_span + group_gap;

        // Cached Bezier geometry, bounds, sampled polylines, and precomputed node degrees
        let model_hash = hash_cathedral_model(&character.model);
        let rect_bits = [
            rect.min.x.to_bits(),
            rect.min.y.to_bits(),
            rect.max.x.to_bits(),
            rect.max.y.to_bits(),
        ];
        let geom_cache_id = ui.id().with("cathedral-geom-cache");
        let geom: Arc<CachedCathedralGeom> = match ui
            .data(|d| d.get_temp::<Arc<CachedCathedralGeom>>(geom_cache_id))
            .filter(|c| c.model_hash == model_hash && c.rect_bits == rect_bits && c.sw_gl == sw_gl)
        {
            Some(cached) => cached,
            None => {
                let mut hidden_biases = vec![0.0_f64; hidden_count];
                let mut output_biases = vec![0.0_f64; contract.outputs.len()];
                for param in &character.model.parameters {
                    if param.tensor == Tensor::HiddenBias && param.row < hidden_count {
                        hidden_biases[param.row] = param.value;
                    } else if param.tensor == Tensor::Bias && param.row < contract.outputs.len() {
                        output_biases[param.row] = param.value;
                    }
                }
                let mut input_pos = vec![egui::Pos2::ZERO; contract.inputs.len()];
                for (slot, &idx) in sit_indices.iter().enumerate() {
                    input_pos[idx] = egui::pos2(left, input_y0 + slot as f32 * row_step);
                }
                for (slot, &idx) in vad_indices.iter().enumerate() {
                    input_pos[idx] = egui::pos2(left, vad_y0 + slot as f32 * row_step);
                }
                let hidden_pos: Vec<egui::Pos2> = (0..hidden_count)
                    .map(|i| {
                        egui::pos2(
                            mid,
                            top + body_span * (i + 1) as f32 / (hidden_count + 1) as f32,
                        )
                    })
                    .collect();
                let out_top = top + 10.0_f32;
                let out_span = (body_span - 20.0_f32).max(1.0_f32);
                let output_pos: Vec<egui::Pos2> = (0..contract.outputs.len())
                    .map(|i| {
                        egui::pos2(
                            right,
                            out_top
                                + out_span * i as f32
                                    / contract.outputs.len().saturating_sub(1).max(1) as f32,
                        )
                    })
                    .collect();

                let mut edges = Vec::new();
                let mut in_out_deg = vec![0usize; contract.inputs.len()];
                let mut hid_in_deg = vec![0usize; hidden_count];
                let mut hid_out_deg = vec![0usize; hidden_count];
                let mut max_edge_weight = 0.0_f64;
                let arch_y_min = rect.top() + (header_h - 8.0_f32).max(56.0_f32);
                let arch_y_max = rect.bottom() - 26.0_f32;
                let body_center_y = top + body_span * 0.5_f32;
                let lo_steps = if sw_gl { 14 } else { 20 };

                for param in &character.model.parameters {
                    if param.value == 0.0_f64 {
                        continue;
                    }
                    let edge_spec = match param.tensor {
                        Tensor::Hidden => {
                            let in_idx = param.column / 2;
                            let h_idx = param.row;
                            let known = param.column % 2 == 1;
                            if in_idx >= input_pos.len() || h_idx >= hidden_pos.len() {
                                None
                            } else {
                                let a = input_pos[in_idx]
                                    + egui::vec2(8.0_f32, if known { 1.5_f32 } else { -1.5_f32 });
                                let b =
                                    hidden_pos[h_idx] - egui::vec2(medallion_r + 2.0_f32, 0.0_f32);
                                let dx = (b.x - a.x) * 0.48_f32;
                                let ctrl =
                                    [a, egui::pos2(a.x + dx, a.y), egui::pos2(b.x - dx, b.y), b];
                                in_out_deg[in_idx] += 1;
                                hid_in_deg[h_idx] += 1;
                                Some((
                                    NetworkNode::Input(in_idx),
                                    NetworkNode::Hidden(h_idx),
                                    known,
                                    ctrl,
                                ))
                            }
                        }
                        Tensor::Output => {
                            let h_idx = param.column;
                            let out_idx = param.row;
                            if h_idx >= hidden_pos.len() || out_idx >= output_pos.len() {
                                None
                            } else {
                                let a =
                                    hidden_pos[h_idx] + egui::vec2(medallion_r + 2.0_f32, 0.0_f32);
                                let b = output_pos[out_idx] - egui::vec2(8.0_f32, 0.0_f32);
                                let dx = (b.x - a.x) * 0.48_f32;
                                let ctrl =
                                    [a, egui::pos2(a.x + dx, a.y), egui::pos2(b.x - dx, b.y), b];
                                hid_out_deg[h_idx] += 1;
                                Some((
                                    NetworkNode::Hidden(h_idx),
                                    NetworkNode::Output(out_idx),
                                    false,
                                    ctrl,
                                ))
                            }
                        }
                        Tensor::Direct => {
                            let in_idx = param.column / 2;
                            let out_idx = param.row;
                            let known = param.column % 2 == 1;
                            if in_idx >= input_pos.len() || out_idx >= output_pos.len() {
                                None
                            } else {
                                let a = input_pos[in_idx]
                                    + egui::vec2(8.0_f32, if known { 1.5_f32 } else { -1.5_f32 });
                                let b = output_pos[out_idx] - egui::vec2(8.0_f32, 0.0_f32);
                                let avg_y = (a.y + b.y) * 0.5_f32;
                                let arch_dir = if avg_y <= body_center_y {
                                    -1.0_f32
                                } else {
                                    1.0_f32
                                };
                                let lane = ((in_idx * 3 + out_idx) % 4) as f32;
                                // Route Direct (W) bypasses through dedicated upper/lower outer
                                // corridors strictly outside the h1..hN medallion band.
                                let (c1_y, c2_y) = if let (Some(h_first), Some(h_last)) =
                                    (hidden_pos.first(), hidden_pos.last())
                                {
                                    let band_top = h_first.y - medallion_r - 14.0_f32;
                                    let band_bot = h_last.y + medallion_r + 25.0_f32;
                                    if arch_dir < 0.0_f32 {
                                        let corridor_hi = arch_y_min;
                                        let corridor_lo = band_top.max(corridor_hi);
                                        let target_mid = (corridor_lo - lane * 4.5_f32)
                                            .clamp(corridor_hi, corridor_lo);
                                        let needed = (target_mid - 0.25_f32 * avg_y) / 0.75_f32;
                                        let lift = -(32.0_f32 + lane * 8.0_f32);
                                        let end_y = a.y.min(b.y);
                                        let ctrl_min =
                                            ((corridor_hi - 0.25_f32 * end_y) / 0.75_f32)
                                                .min(corridor_hi);
                                        let floor_y = needed.clamp(ctrl_min, corridor_hi);
                                        (
                                            (a.y + lift)
                                                .min(needed)
                                                .clamp(floor_y, corridor_lo),
                                            (b.y + lift)
                                                .min(needed)
                                                .clamp(floor_y, corridor_lo),
                                        )
                                    } else {
                                        let corridor_lo = arch_y_max;
                                        let corridor_hi = band_bot.min(corridor_lo);
                                        let target_mid = (corridor_hi + lane * 4.5_f32)
                                            .clamp(corridor_hi, corridor_lo);
                                        let needed = (target_mid - 0.25_f32 * avg_y) / 0.75_f32;
                                        let lift = 32.0_f32 + lane * 8.0_f32;
                                        // The cubic peaks at most at 0.25*max(a, b) + 0.75*ctrl
                                        // (t = 0.5), so this keeps it above corridor_lo for all t.
                                        let end_y = a.y.max(b.y);
                                        let ctrl_max = (corridor_lo - 0.25_f32 * end_y) / 0.75_f32;
                                        let ctrl_max = ctrl_max.max(corridor_lo);
                                        (
                                            (a.y + lift)
                                                .max(needed)
                                                .clamp(corridor_hi, ctrl_max),
                                            (b.y + lift)
                                                .max(needed)
                                                .clamp(corridor_hi, ctrl_max),
                                        )
                                    }
                                } else {
                                    let lift = (48.0_f32 + lane * 11.0_f32) * arch_dir;
                                    // Order the bounds so a short rect can never make clamp panic.
                                    let arch_lo = arch_y_min.min(arch_y_max);
                                    let arch_hi = arch_y_max.max(arch_y_min);
                                    (
                                        (a.y + lift).clamp(arch_lo, arch_hi),
                                        (b.y + lift).clamp(arch_lo, arch_hi),
                                    )
                                };
                                let dx = (b.x - a.x) * 0.36_f32;
                                let ctrl = [
                                    a,
                                    egui::pos2(a.x + dx, c1_y),
                                    egui::pos2(b.x - dx, c2_y),
                                    b,
                                ];
                                in_out_deg[in_idx] += 1;
                                Some((
                                    NetworkNode::Input(in_idx),
                                    NetworkNode::Output(out_idx),
                                    known,
                                    ctrl,
                                ))
                            }
                        }
                        Tensor::Bias | Tensor::HiddenBias => None,
                    };
                    if let Some((src, dst, channel_known, ctrl)) = edge_spec {
                        max_edge_weight = max_edge_weight.max(param.value.abs());
                        let mut pts_hi = Vec::with_capacity(27);
                        sample_bezier_into(ctrl, 26, &mut pts_hi);
                        let mut pts_lo = Vec::with_capacity(lo_steps + 1);
                        sample_bezier_into(ctrl, lo_steps, &mut pts_lo);
                        edges.push(CachedSynapseGeom {
                            tensor: param.tensor,
                            row: param.row,
                            column: param.column,
                            src,
                            dst,
                            channel_known,
                            weight: param.value,
                            ctrl,
                            bounds: bezier_bounds(ctrl),
                            midpoint: cubic_bezier_point(ctrl, 0.5_f32),
                            pts_hi,
                            pts_lo,
                        });
                    }
                }
                let built = Arc::new(CachedCathedralGeom {
                    model_hash,
                    rect_bits,
                    sw_gl,
                    hidden_biases,
                    output_biases,
                    input_pos,
                    hidden_pos,
                    output_pos,
                    in_out_deg,
                    hid_in_deg,
                    hid_out_deg,
                    max_edge_weight: max_edge_weight.max(1e-6_f64),
                    edges,
                });
                ui.data_mut(|d| d.insert_temp(geom_cache_id, Arc::clone(&built)));
                built
            }
        };

        let hidden_biases = &geom.hidden_biases;
        let output_biases = &geom.output_biases;
        let input_pos = &geom.input_pos;
        let hidden_pos = &geom.hidden_pos;
        let output_pos = &geom.output_pos;
        let edges = &geom.edges;

        // Live per-edge forward signals (O(E) scalar multiplies only)
        let signals: Vec<f64> = edges
            .iter()
            .map(|e| match e.tensor {
                Tensor::Hidden | Tensor::Direct => {
                    e.weight * input_channels.get(e.column).copied().unwrap_or(0.0_f64)
                }
                Tensor::Output => {
                    e.weight * evaluation.hidden.get(e.column).copied().unwrap_or(0.0_f64)
                }
                Tensor::Bias | Tensor::HiddenBias => 0.0_f64,
            })
            .collect();

        // Load & validate pinned node + Split cross-linked wire state
        let pin_id = egui::Id::new((
            "synaptic-cathedral-pin",
            &self.root,
            &self.persona,
            &self.work,
        ));
        let split_hover_id = egui::Id::new((
            "cathedral-split-hover-edge",
            &self.root,
            &self.persona,
            &self.work,
        ));
        let split_pin_id = egui::Id::new((
            "cathedral-split-pin-edge",
            &self.root,
            &self.persona,
            &self.work,
        ));
        let mut pinned = ui
            .data(|d| d.get_temp::<Option<NetworkNode>>(pin_id).flatten())
            .filter(|node| match *node {
                NetworkNode::Input(i) => i < contract.inputs.len(),
                NetworkNode::Hidden(i) => i < hidden_count,
                NetworkNode::Output(i) => i < contract.outputs.len(),
            });
        let split_hover_key =
            ui.data(|d| d.get_temp::<Option<EdgeKey>>(split_hover_id).flatten());
        let mut split_pin_key =
            ui.data(|d| d.get_temp::<Option<EdgeKey>>(split_pin_id).flatten());
        let find_edge_by_key = |k: EdgeKey| -> Option<usize> {
            edges
                .iter()
                .position(|e| e.tensor == k.tensor && e.row == k.row && e.column == k.column)
        };
        let split_hover_edge_idx = split_hover_key.and_then(find_edge_by_key);
        let split_hover_bias_node = split_hover_key.and_then(|k| match k.tensor {
            Tensor::Bias if k.row < contract.outputs.len() => Some(NetworkNode::Output(k.row)),
            Tensor::HiddenBias if k.row < hidden_count => Some(NetworkNode::Hidden(k.row)),
            _ => None,
        });
        let mut split_pin_edge_idx = split_pin_key.and_then(find_edge_by_key);

        // Pre-pass interaction hit boxes with lazy hover tooltips (zero String allocs when not hovered)
        let mut hovered_node: Option<NetworkNode> = None;
        let mut clicked_node: Option<NetworkNode> = None;
        let mut unpin_clicked = false;

        let unpin_rect = if pinned.is_some() || split_pin_edge_idx.is_some() {
            let r = egui::Rect::from_min_max(
                egui::pos2(rect.right() - 210.0_f32, rect.top() + 4.0_f32),
                egui::pos2(rect.right() - 12.0_f32, rect.top() + 21.0_f32),
            );
            let resp = ui
                .interact(r, ui.id().with("cathedral-unpin"), egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let hov = resp.hovered();
            if resp.clicked() {
                unpin_clicked = true;
            }
            if hov {
                resp.on_hover_text("Clear pinned pathway spotlight");
            }
            Some((r, hov))
        } else {
            None
        };

        let input_hit_half = (row_step * 0.45_f32).min(11.0_f32);
        for (i, axis) in contract.inputs.iter().enumerate() {
            let pos = input_pos[i];
            let hit = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 8.0_f32, pos.y - input_hit_half),
                egui::pos2(pos.x + 10.0_f32, pos.y + input_hit_half),
            );
            let resp = ui
                .interact(hit, ui.id().with(("cathedral-input", i)), egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let hov = resp.hovered();
            if hov {
                hovered_node = Some(NetworkNode::Input(i));
            }
            if resp.clicked() {
                clicked_node = Some(NetworkNode::Input(i));
            }
            if hov {
                let outgoing = geom.in_out_deg[i];
                resp.on_hover_text(format!(
                    "{}\n{}\n{}\nUntested Ignorance (0.00, known = 0) ≠ Checked Neutral (0.00, known = 1)\nClick to pin or unpin pathway spotlight",
                    title(&axis.id),
                    axis.meaning,
                    match input_values[i] {
                        Some(v) if v.abs() < 1e-6_f64 => format!(
                            "Checked Neutral: value = 0.0000, known = 1 (explicitly evaluated at zero) · {}",
                            counted(outgoing as u64, "outgoing weight", "outgoing weights")
                        ),
                        Some(v) => format!(
                            "Passing Weather observed: value = {v:+.4}, known = 1 · {}",
                            counted(outgoing as u64, "outgoing weight", "outgoing weights")
                        ),
                        None => format!(
                            "Untested Ignorance: value = 0.0000, known = 0 (omitted input) · {}",
                            counted(outgoing as u64, "outgoing weight", "outgoing weights")
                        ),
                    }
                ));
            }
        }

        for (i, &pos) in hidden_pos.iter().enumerate() {
            let hit = egui::Rect::from_center_size(
                pos,
                egui::Vec2::splat((medallion_r + 6.0_f32) * 2.0_f32),
            );
            let resp = ui
                .interact(hit, ui.id().with(("cathedral-hidden", i)), egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let hov = resp.hovered();
            if hov {
                hovered_node = Some(NetworkNode::Hidden(i));
            }
            if resp.clicked() {
                clicked_node = Some(NetworkNode::Hidden(i));
            }
            if hov {
                let act = evaluation.hidden.get(i).copied().unwrap_or(0.0_f64);
                let bias = hidden_biases.get(i).copied().unwrap_or(0.0_f64);
                let in_count = geom.hid_in_deg[i];
                let out_count = geom.hid_out_deg[i];
                let state_line = if act > 1e-6_f64 {
                    format!("ReLU firing: {act:.4} (bias {bias:+.3})")
                } else {
                    format!("ReLU dormant: 0.0000 (bias {bias:+.3})")
                };
                resp.on_hover_text(format!(
                    "Hidden unit h{}\n{state_line}\n{} → {} \nClick to pin or unpin pathway spotlight",
                    i + 1,
                    counted(in_count as u64, "incoming weight", "incoming weights"),
                    counted(out_count as u64, "outgoing weight", "outgoing weights")
                ));
            }
        }

        for (i, axis) in contract.outputs.iter().enumerate() {
            let pos = output_pos[i];
            let hit = egui::Rect::from_min_max(
                egui::pos2(pos.x - 10.0_f32, pos.y - 12.5_f32),
                egui::pos2(rect.right() - 8.0_f32, pos.y + 12.5_f32),
            );
            let resp = ui
                .interact(hit, ui.id().with(("cathedral-output", i)), egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let hov = resp.hovered();
            if hov {
                hovered_node = Some(NetworkNode::Output(i));
            }
            if resp.clicked() {
                clicked_node = Some(NetworkNode::Output(i));
            }
            if hov {
                let out = evaluation.outputs.get(&axis.id);
                let tip = match out {
                    Some(o) => format!(
                        "{}   {:+.4}\n{}\nBias {:+.4} · direct {:+.4} · interaction {:+.4}\nClick to pin or unpin pathway spotlight",
                        title(&axis.id),
                        o.value,
                        axis.meaning,
                        o.bias,
                        o.direct,
                        o.interaction
                    ),
                    None => format!(
                        "{}\n{}\nClick to pin or unpin pathway spotlight",
                        title(&axis.id),
                        axis.meaning
                    ),
                };
                resp.on_hover_text(tip);
            }
        }

        if unpin_clicked {
            pinned = None;
            split_pin_key = None;
            split_pin_edge_idx = None;
            ui.data_mut(|d| {
                d.insert_temp(pin_id, pinned);
                d.insert_temp(split_pin_id, split_pin_key);
            });
        } else if let Some(node) = clicked_node {
            pinned = if pinned == Some(node) {
                None
            } else {
                Some(node)
            };
            split_pin_key = None;
            split_pin_edge_idx = None;
            let carried_axis_id: Option<String> = pinned.and_then(|pin_node| {
                let out_idx = match pin_node {
                    NetworkNode::Output(o) => Some(o),
                    NetworkNode::Hidden(h) => edges
                        .iter()
                        .enumerate()
                        .filter_map(|(ei, e)| match (e.src, e.dst) {
                            (NetworkNode::Hidden(src_h), NetworkNode::Output(o)) if src_h == h => {
                                Some((o, signals[ei].abs(), e.weight.abs()))
                            }
                            _ => None,
                        })
                        .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.2.total_cmp(&b.2)))
                        .map(|(o, _, _)| o),
                    NetworkNode::Input(in_idx) => {
                        let direct_best = edges
                            .iter()
                            .enumerate()
                            .filter_map(|(ei, e)| match (e.src, e.dst) {
                                (NetworkNode::Input(src_i), NetworkNode::Output(o))
                                    if src_i == in_idx =>
                                {
                                    Some((o, signals[ei].abs(), e.weight.abs()))
                                }
                                _ => None,
                            })
                            .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.2.total_cmp(&b.2)));
                        let linked_hidden: Vec<usize> = edges
                            .iter()
                            .filter_map(|e| match (e.src, e.dst) {
                                (NetworkNode::Input(src_i), NetworkNode::Hidden(h))
                                    if src_i == in_idx =>
                                {
                                    Some(h)
                                }
                                _ => None,
                            })
                            .collect();
                        let hidden_best = edges
                            .iter()
                            .enumerate()
                            .filter_map(|(ei, e)| match (e.src, e.dst) {
                                (NetworkNode::Hidden(h), NetworkNode::Output(o))
                                    if linked_hidden.contains(&h) =>
                                {
                                    Some((o, signals[ei].abs(), e.weight.abs()))
                                }
                                _ => None,
                            })
                            .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.2.total_cmp(&b.2)));
                        direct_best
                            .into_iter()
                            .chain(hidden_best)
                            .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.2.total_cmp(&b.2)))
                            .map(|(o, _, _)| o)
                    }
                }?;
                contract.outputs.get(out_idx).map(|ax| ax.id.clone())
            });
            let stance_focus_id = egui::Id::new((
                "stance-inline-path-axis",
                &self.root,
                &self.persona,
                &self.work,
            ));
            ui.data_mut(|d| {
                d.insert_temp(pin_id, pinned);
                d.insert_temp(split_pin_id, split_pin_key);
                if let Some(axis_id) = carried_axis_id {
                    d.insert_temp(stance_focus_id, axis_id);
                }
            });
        } else if bg_resp.clicked() && (pinned.is_some() || split_pin_edge_idx.is_some()) {
            pinned = None;
            split_pin_key = None;
            split_pin_edge_idx = None;
            ui.data_mut(|d| {
                d.insert_temp(pin_id, pinned);
                d.insert_temp(split_pin_id, split_pin_key);
            });
        }

        let active_focus = hovered_node.or(split_hover_bias_node).or(pinned);

        let node_name = |node: NetworkNode| -> String {
            match node {
                NetworkNode::Input(i) => contract
                    .inputs
                    .get(i)
                    .map(|a| title(&a.id))
                    .unwrap_or_else(|| format!("Input {}", i + 1)),
                NetworkNode::Hidden(i) => format!("Hidden h{}", i + 1),
                NetworkNode::Output(i) => contract
                    .outputs
                    .get(i)
                    .map(|a| title(&a.id))
                    .unwrap_or_else(|| format!("Output {}", i + 1)),
            }
        };

        // Direct synaptic wire hover detection in the open Bezier corridor
        let mut hovered_edge: Option<usize> = None;
        if hovered_node.is_none()
            && unpin_rect.is_none_or(|(_, h)| !h)
            && bg_resp.hovered()
        {
            if let Some(ptr) = ui.input(|i| i.pointer.hover_pos()) {
                if ptr.x > left + 6.0_f32
                    && ptr.x < right - 6.0_f32
                    && ptr.y > rect.top() + 50.0_f32
                    && ptr.y < rect.bottom() - 24.0_f32
                {
                    let mut best_score = f32::INFINITY;
                    const HIT_PAD: f32 = 10.0_f32;
                    for (idx, e) in edges.iter().enumerate() {
                        // O(1) AABB pre-culling before cubic Bezier distance sampling
                        if ptr.x < e.bounds[0] - HIT_PAD
                            || ptr.x > e.bounds[1] + HIT_PAD
                            || ptr.y < e.bounds[2] - HIT_PAD
                            || ptr.y > e.bounds[3] + HIT_PAD
                        {
                            continue;
                        }
                        let d2 = point_to_bezier_dist_sq(ptr, e.ctrl);
                        if d2 <= 81.0_f32 {
                            let live_bonus =
                                if signals[idx].abs() >= 1e-4_f64 { 0.72_f32 } else { 1.0_f32 };
                            let score = d2 * live_bonus;
                            if score < best_score {
                                best_score = score;
                                hovered_edge = Some(idx);
                            }
                        }
                    }
                }
            }
        }
        if let Some(edge_idx) = hovered_edge {
            let e = &edges[edge_idx];
            let sig = signals[edge_idx];
            let tensor_name = match e.tensor {
                Tensor::Hidden => {
                    if e.channel_known {
                        "Input (known mask) → Hidden ReLU"
                    } else {
                        "Input (value) → Hidden ReLU"
                    }
                }
                Tensor::Output => "Hidden ReLU → Inclination output",
                Tensor::Direct => {
                    if e.channel_known {
                        "Direct bypass (known mask) → Inclination"
                    } else {
                        "Direct bypass (value) → Inclination"
                    }
                }
                Tensor::Bias => "Output bias",
                Tensor::HiddenBias => "Hidden bias",
            };
            let sig_note = if sig.abs() >= 1e-4_f64 {
                format!("Live signal contribution: {sig:+.4}")
            } else {
                "Dormant on current appraisal (signal 0.0000)".to_owned()
            };
            let edge_tip = format!(
                "{} → {}\n{tensor_name}\nSigned weight: {:+.4}\n{sig_note}",
                node_name(e.src),
                node_name(e.dst),
                e.weight
            );
            let _ = bg_resp
                .on_hover_cursor(egui::CursorIcon::Crosshair)
                .on_hover_text(edge_tip);
        }

        // Cross-linked wire spotlight from direct hover, Split table row hover, or Split pinned row
        let active_edge: Option<usize> = hovered_edge
            .or(split_hover_edge_idx)
            .or(if hovered_node.is_none() && split_hover_bias_node.is_none() && pinned.is_none() {
                split_pin_edge_idx
            } else {
                None
            });
        let has_spotlight = active_focus.is_some() || active_edge.is_some();

        // Compute 2-hop spotlight membership for edges and nodes
        let mut focus_hidden = vec![false; hidden_count];
        match active_focus {
            Some(NetworkNode::Input(in_idx)) => {
                for e in edges {
                    if e.src == NetworkNode::Input(in_idx) {
                        if let NetworkNode::Hidden(h) = e.dst {
                            if h < focus_hidden.len() {
                                focus_hidden[h] = true;
                            }
                        }
                    }
                }
            }
            Some(NetworkNode::Output(out_idx)) => {
                for e in edges {
                    if e.dst == NetworkNode::Output(out_idx) {
                        if let NetworkNode::Hidden(h) = e.src {
                            if h < focus_hidden.len() {
                                focus_hidden[h] = true;
                            }
                        }
                    }
                }
            }
            Some(NetworkNode::Hidden(h_idx)) => {
                if h_idx < focus_hidden.len() {
                    focus_hidden[h_idx] = true;
                }
            }
            None => {}
        }

        let edge_direct_hit = |idx: usize, e: &CachedSynapseGeom| -> bool {
            if let Some(h_idx) = active_edge {
                return idx == h_idx;
            }
            match active_focus {
                Some(node) => e.src == node || e.dst == node,
                None => false,
            }
        };
        let edge_in_spotlight = |idx: usize, e: &CachedSynapseGeom| -> bool {
            if let Some(h_idx) = active_edge {
                return idx == h_idx;
            }
            match active_focus {
                None => true,
                Some(NetworkNode::Input(in_idx)) => {
                    e.src == NetworkNode::Input(in_idx)
                        || matches!(e.src, NetworkNode::Hidden(h) if focus_hidden.get(h).copied().unwrap_or(false))
                }
                Some(NetworkNode::Hidden(h_idx)) => {
                    e.src == NetworkNode::Hidden(h_idx) || e.dst == NetworkNode::Hidden(h_idx)
                }
                Some(NetworkNode::Output(out_idx)) => {
                    e.dst == NetworkNode::Output(out_idx)
                        || matches!(e.dst, NetworkNode::Hidden(h) if focus_hidden.get(h).copied().unwrap_or(false))
                }
            }
        };
        // Precompute spotlighted node set ONCE per frame (O(E) total instead of O(N×E) scans).
        let mut spotlight_nodes: std::collections::HashSet<NetworkNode> =
            std::collections::HashSet::new();
        if let Some(h_idx) = active_edge {
            let e = &edges[h_idx];
            spotlight_nodes.insert(e.src);
            spotlight_nodes.insert(e.dst);
        } else if let Some(focus) = active_focus {
            spotlight_nodes.insert(focus);
            for (idx, e) in edges.iter().enumerate() {
                if edge_in_spotlight(idx, e) {
                    spotlight_nodes.insert(e.src);
                    spotlight_nodes.insert(e.dst);
                }
            }
        }
        let node_in_spotlight = |node: NetworkNode| -> bool {
            !has_spotlight || spotlight_nodes.contains(&node)
        };

        // Build live Causal Focus HUD telemetry for the Cathedral toolbar (raw hue for ink_on)
        let focus_hud: Option<(String, Color32)> = if let Some(edge_idx) = active_edge {
            let e = &edges[edge_idx];
            let sig = signals[edge_idx];
            let col = if e.weight >= 0.0_f64 { TEAL } else { theme::ACCENT };
            let sig_part = if sig.abs() >= 0.005_f64 {
                format!(" → sig {sig:+.2}")
            } else {
                " · dormant".to_owned()
            };
            Some((
                format!(
                    "SYNAPSE: {} → {} · w{:+.2}{}{sig_part}",
                    excerpt(&node_name(e.src), 16),
                    excerpt(&node_name(e.dst), 16),
                    e.weight,
                    if e.channel_known { "k" } else { "" },
                ),
                col,
            ))
        } else {
            match active_focus {
                Some(NetworkNode::Input(i)) => {
                    let out_cnt = geom.in_out_deg[i];
                    let peak_sig = edges
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| e.src == NetworkNode::Input(i))
                        .map(|(ei, _)| signals[ei])
                        .max_by(|a, b| a.abs().total_cmp(&b.abs()))
                        .unwrap_or(0.0_f64);
                    let val_txt = input_values
                        .get(i)
                        .copied()
                        .flatten()
                        .map_or_else(|| "unknown".to_owned(), |v| format!("{v:+.2}"));
                    let peak_txt = if peak_sig.abs() >= 0.01_f64 {
                        format!(" · peak {:+.2}", peak_sig)
                    } else {
                        String::new()
                    };
                    let col = if contract
                        .inputs
                        .get(i)
                        .is_some_and(|a| is_vad_axis(&a.id))
                    {
                        VAD_WARM_ROSE
                    } else {
                        TEAL
                    };
                    Some((
                        format!(
                            "FOCUS: {} ({val_txt}) · {out_cnt} out{peak_txt}",
                            excerpt(&node_name(NetworkNode::Input(i)), 18)
                        ),
                        col,
                    ))
                }
                Some(NetworkNode::Hidden(h)) => {
                    let act = evaluation.hidden.get(h).copied().unwrap_or(0.0_f64);
                    let bias = hidden_biases.get(h).copied().unwrap_or(0.0_f64);
                    let in_cnt = geom.hid_in_deg[h];
                    let out_cnt = geom.hid_out_deg[h];
                    Some((
                        format!(
                            "FOCUS: h{} (ReLU {act:.2} · bias {bias:+.2}) · {in_cnt} in → {out_cnt} out",
                            h + 1
                        ),
                        PURPLE,
                    ))
                }
                Some(NetworkNode::Output(o)) => {
                    let out_opt = contract
                        .outputs
                        .get(o)
                        .and_then(|ax| evaluation.outputs.get(&ax.id));
                    match out_opt {
                        Some(out) => {
                            let col = if out.value >= 0.0_f64 {
                                self.color(&self.persona)
                            } else {
                                theme::ACCENT
                            };
                            Some((
                                format!(
                                    "FOCUS: {} ({:+.2}) · bias {:+.2} · dir {:+.2} · hid {:+.2}",
                                    excerpt(&node_name(NetworkNode::Output(o)), 16),
                                    out.value,
                                    out.bias,
                                    out.direct,
                                    out.interaction
                                ),
                                col,
                            ))
                        }
                        None => None,
                    }
                }
                None => None,
            }
        };

        // --- PAINTING LAYER 1: Recessed Cathedral Well, Column Guides & Input Group Framing ---
        let p = ui.painter_at(rect);
        let well_fill = if dark { palette.plinth } else { palette.field };
        p.rect(
            rect,
            9,
            well_fill,
            Stroke::new(1.0_f32, palette.border),
            egui::StrokeKind::Inside,
        );
        p.line_segment(
            [
                egui::pos2(rect.left() + 8.0_f32, rect.top() + 1.0_f32),
                egui::pos2(rect.right() - 8.0_f32, rect.top() + 1.0_f32),
            ],
            Stroke::new(1.0_f32, palette.specular),
        );

        // Minimal floating focus HUD pill (only rendered when spotlighting/hovering; trace hint lives in toolbar)
        let hud_right = if unpin_rect.is_some() {
            rect.right() - 218.0_f32
        } else {
            rect.right() - 14.0_f32
        };
        let hud_avail = hud_right - (rect.left() + 14.0_f32);
        if let Some((hud_text, hud_raw_hue)) = &focus_hud {
            if hud_avail >= 100.0_f32 {
                let hud_tint = palette.ink(*hud_raw_hue);
                let hud_fill = hud_tint.gamma_multiply(if dark { 0.14_f32 } else { 0.09_f32 });
                let hud_text_col = palette.ink_on(*hud_raw_hue, hud_fill);
                let hud_g = egui::WidgetText::from(
                    RichText::new(hud_text.as_str()).monospace().size(10.0_f32),
                )
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Truncate),
                    (hud_avail - 16.0_f32).max(40.0_f32),
                    egui::FontSelection::Default,
                );
                let hud_sz = hud_g.size();
                let hud_w = (hud_sz.x + 16.0_f32).min(hud_avail);
                let hud_rect = egui::Rect::from_min_max(
                    egui::pos2(hud_right - hud_w, rect.top() + 4.0_f32),
                    egui::pos2(hud_right, rect.top() + 21.0_f32),
                );
                p.rect(
                    hud_rect,
                    5,
                    hud_fill,
                    Stroke::new(0.85_f32, hud_tint.gamma_multiply(0.50_f32)),
                    egui::StrokeKind::Inside,
                );
                p.galley(
                    egui::pos2(
                        hud_rect.center().x - hud_sz.x * 0.5_f32,
                        hud_rect.center().y - hud_sz.y * 0.5_f32,
                    ),
                    hud_g,
                    hud_text_col,
                );
            }
        }

        let rail_stroke = Stroke::new(
            0.75_f32,
            palette
                .hairline
                .gamma_multiply(if dark { 0.55_f32 } else { 0.70_f32 }),
        );
        let rail_top = rect.top() + (header_h - 14.0_f32).max(48.0_f32);
        let rail_bot = rect.bottom() - footer_h + 2.0_f32;
        for x in [left, right] {
            p.line_segment(
                [egui::pos2(x, rail_top), egui::pos2(x, rail_bot)],
                rail_stroke,
            );
        }
        // Omit phantom center vertical rail when hidden_units == 0 (direct linear network)
        if hidden_count > 0 {
            p.line_segment(
                [
                    egui::pos2(mid, rail_top),
                    egui::pos2(mid, rail_bot),
                ],
                rail_stroke,
            );
        }

        // Column headers (galley-truncated to stay inside responsive column insets)
        let hdr_row1_y = rect.top() + if header_h < 70.0_f32 { 27.0_f32 } else { 30.0_f32 };
        let hdr_row2_y = rect.top() + if header_h < 70.0_f32 { 40.0_f32 } else { 43.5_f32 };
        let active_hidden_count = (0..hidden_count)
            .filter(|&i| evaluation.hidden.get(i).copied().unwrap_or(0.0_f64) > 1e-6_f64)
            .count();
        let left_hdr_w = (left_inset - 18.0_f32).max(60.0_f32);
        let left_hdr_g = egui::WidgetText::from(
            RichText::new("PASSING WEATHER · v, VAD").monospace().size(10.5_f32),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            left_hdr_w,
            egui::FontSelection::Default,
        );
        let lh_sz = left_hdr_g.size();
        p.galley(
            egui::pos2(left - 8.0_f32 - lh_sz.x, hdr_row1_y - lh_sz.y * 0.5_f32),
            left_hdr_g,
            palette.muted,
        );
        // Painter-drawn vector port legend (zero corrupted Unicode glyphs!)
        {
            let leg_font = FontId::monospace(9.5_f32);
            let leg_col = palette.muted;
            let mut rx = left - 8.0_f32;
            // Right-to-left: [dashed circle] k=0  [bullseye] k=1  [solid dot] val
            let g_k0 = p.layout_no_wrap("k=0".to_owned(), leg_font.clone(), leg_col);
            let w_k0 = g_k0.size().x;
            p.galley(egui::pos2(rx - w_k0, hdr_row2_y - g_k0.size().y * 0.5_f32), g_k0, leg_col);
            rx -= w_k0 + 5.5_f32;
            widgets::paint_dashed_circle(
                &p,
                egui::pos2(rx, hdr_row2_y),
                2.8_f32,
                Stroke::new(0.95_f32, leg_col),
                6,
            );
            rx -= 10.0_f32;

            let g_k1 = p.layout_no_wrap("k=1".to_owned(), leg_font.clone(), leg_col);
            let w_k1 = g_k1.size().x;
            p.galley(egui::pos2(rx - w_k1, hdr_row2_y - g_k1.size().y * 0.5_f32), g_k1, leg_col);
            rx -= w_k1 + 5.5_f32;
            let k1_c = egui::pos2(rx, hdr_row2_y);
            p.circle_stroke(k1_c, 3.0_f32, Stroke::new(1.25_f32, pos_ink));
            p.circle_filled(k1_c, 1.25_f32, pos_ink);
            rx -= 10.0_f32;

            let g_val = p.layout_no_wrap("val".to_owned(), leg_font, leg_col);
            let w_val = g_val.size().x;
            if rx - w_val - 9.0_f32 >= rect.left() + 8.0_f32 {
                p.galley(
                    egui::pos2(rx - w_val, hdr_row2_y - g_val.size().y * 0.5_f32),
                    g_val,
                    leg_col,
                );
                rx -= w_val + 5.5_f32;
                p.circle_filled(egui::pos2(rx, hdr_row2_y), 2.8_f32, pos_ink);
            }
        }
        p.text(
            egui::pos2(mid, hdr_row1_y),
            egui::Align2::CENTER_CENTER,
            "CLIMATE · U, c (ReLU)",
            FontId::monospace(10.5_f32),
            palette.muted,
        );
        p.text(
            egui::pos2(mid, hdr_row2_y),
            egui::Align2::CENTER_CENTER,
            if hidden_count == 0 {
                "direct linear only".to_owned()
            } else {
                format!("{active_hidden_count}/{hidden_count} firing")
            },
            FontId::monospace(10.0_f32),
            if active_hidden_count > 0 {
                hidden_ink
            } else {
                palette.muted
            },
        );
        let right_hdr_w = (right_inset - 22.0_f32).max(60.0_f32);
        let right_hdr_g = egui::WidgetText::from(
            RichText::new("INCLINATIONS · tanh")
                .monospace()
                .size(10.5_f32),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            right_hdr_w,
            egui::FontSelection::Default,
        );
        let rh_sz = right_hdr_g.size();
        p.galley(
            egui::pos2(right + 12.0_f32, hdr_row1_y - rh_sz.y * 0.5_f32),
            right_hdr_g,
            palette.muted,
        );
        p.text(
            egui::pos2(right + 12.0_f32, hdr_row2_y),
            egui::Align2::LEFT_CENTER,
            "−1 … +1 output · b bias",
            FontId::proportional(10.0_f32),
            palette.muted,
        );

        // Situational vs AFFECT · VAD grouping headers (SITUATIONAL sits cleanly below port legend and above Uncertainty)
        if !sit_indices.is_empty() {
            let sit_hdr_y = (input_y0 - (row_step * 0.58_f32).min(15.0_f32)).max(rail_top + 4.0_f32);
            p.text(
                egui::pos2(rect.left() + 14.0_f32, sit_hdr_y),
                egui::Align2::LEFT_CENTER,
                "SITUATIONAL",
                FontId::monospace(9.8_f32),
                palette.muted,
            );
        }
        if !vad_indices.is_empty() {
            let divider_y = vad_y0 - group_gap * 0.65_f32;
            p.line_segment(
                [
                    egui::pos2(rect.left() + 12.0_f32, divider_y),
                    egui::pos2(left + 6.0_f32, divider_y),
                ],
                Stroke::new(0.85_f32, palette.hairline),
            );
            p.text(
                egui::pos2(rect.left() + 14.0_f32, vad_y0 - group_gap * 0.36_f32),
                egui::Align2::LEFT_CENTER,
                "AFFECT · VAD",
                FontId::monospace(9.8_f32),
                vad_rose_ink,
            );
            let vad_top_y = vad_y0 - 5.0_f32;
            let vad_bot_y = vad_y0 + vad_span + 5.0_f32;
            p.line_segment(
                [
                    egui::pos2(rect.left() + 10.0_f32, vad_top_y),
                    egui::pos2(rect.left() + 10.0_f32, vad_bot_y),
                ],
                Stroke::new(2.0_f32, vad_rose_ink.gamma_multiply(0.65_f32)),
            );
        }

        // --- PAINTING LAYER 2 & 3: Cached Curved Synaptic Bezier Pathways (dimmed back, spotlighted front) ---
        let paint_synapse = |idx: usize, e: &CachedSynapseGeom, spotlight: bool| {
            let base_col = if e.weight >= 0.0_f64 { pos_ink } else { neg_ink };
            let sig_mag = signals[idx].abs();
            let is_live = sig_mag >= 1e-4_f64;
            let base_w = 0.85_f32 + (e.weight.abs() as f32 * 1.25_f32).min(2.1_f32);
            let direct_hit = edge_direct_hit(idx, e);

            if has_spotlight && !spotlight {
                let dim_alpha = if e.tensor == Tensor::Direct {
                    if dark { 0.045_f32 } else { 0.055_f32 }
                } else if dark {
                    0.055_f32
                } else {
                    0.072_f32
                };
                let dim_stroke = Stroke::new(0.75_f32, base_col.gamma_multiply(dim_alpha));
                if e.channel_known {
                    p.extend(egui::Shape::dashed_line(&e.pts_lo, dim_stroke, 4.0_f32, 3.5_f32));
                } else {
                    p.add(egui::Shape::line(e.pts_lo.clone(), dim_stroke));
                }
                return;
            }

            let energy = if is_live {
                (sig_mag as f32 / 0.55_f32).clamp(0.22_f32, 1.0_f32)
            } else {
                0.0_f32
            };

            let alpha = if has_spotlight {
                if direct_hit {
                    if is_live {
                        0.76_f32 + 0.24_f32 * energy
                    } else if dark {
                        0.62_f32
                    } else {
                        0.68_f32
                    }
                } else if is_live {
                    if dark {
                        0.52_f32 + 0.30_f32 * energy
                    } else {
                        0.62_f32 + 0.24_f32 * energy
                    }
                } else if dark {
                    0.34_f32
                } else {
                    0.62_f32
                }
            } else if is_live {
                let floor = if dark {
                    if e.tensor == Tensor::Direct {
                        0.44_f32
                    } else {
                        0.50_f32
                    }
                } else if e.tensor == Tensor::Direct {
                    0.62_f32
                } else {
                    0.66_f32
                };
                floor + (0.94_f32 - floor) * energy
            } else {
                // Power-curve dormant alpha so weak fibers recede cleanly while hero weights pop (+w teal vs −w coral)
                let w_norm = (e.weight.abs() / geom.max_edge_weight).clamp(0.0_f64, 1.0_f64) as f32;
                let mag = w_norm.powf(1.35_f32);
                let base_alpha = if dark {
                    0.14_f32 + 0.56_f32 * mag
                } else {
                    0.65_f32 + 0.23_f32 * mag
                };
                if e.tensor == Tensor::Direct {
                    base_alpha * if dark { 0.92_f32 } else { 0.96_f32 }
                } else {
                    base_alpha
                }
            };

            let stroke_w = if direct_hit {
                base_w + 0.75_f32
            } else if is_live {
                base_w + 0.35_f32 * energy
            } else {
                base_w * 0.90_f32
            };

            let pts = if sw_gl && !(has_spotlight && direct_hit) {
                &e.pts_lo
            } else {
                &e.pts_hi
            };

            // Skip glow pass on non-spotlight edges when running under software GL
            let allow_glow = !sw_gl || (has_spotlight && (spotlight || direct_hit));
            if allow_glow && (is_live || direct_hit) {
                let glow_alpha = if direct_hit {
                    if dark { 0.24_f32 } else { 0.15_f32 }
                } else {
                    (if dark { 0.17_f32 } else { 0.10_f32 }) * energy
                };
                let glow_stroke =
                    Stroke::new(stroke_w + 3.2_f32, base_col.gamma_multiply(glow_alpha));
                if e.channel_known {
                    p.extend(egui::Shape::dashed_line(pts, glow_stroke, 5.5_f32, 3.5_f32));
                } else {
                    p.add(egui::Shape::line(pts.clone(), glow_stroke));
                }
            }
            let wire_stroke = Stroke::new(stroke_w, base_col.gamma_multiply(alpha));
            if e.channel_known {
                p.extend(egui::Shape::dashed_line(pts, wire_stroke, 5.5_f32, 3.5_f32));
            } else {
                p.add(egui::Shape::line(pts.clone(), wire_stroke));
            }

            // Directional signal arrowhead & port anchor rings on directly spotlighted causal fibers
            if has_spotlight && direct_hit {
                paint_bezier_arrowhead(
                    &p,
                    e.ctrl,
                    0.67_f32,
                    if is_live { 6.4_f32 } else { 5.2_f32 },
                    base_col.gamma_multiply(alpha),
                );
                let anchor_col = base_col.gamma_multiply(if is_live { 0.88_f32 } else { 0.55_f32 });
                p.circle_stroke(e.ctrl[0], 2.5_f32, Stroke::new(1.0_f32, anchor_col));
                p.circle_stroke(e.ctrl[3], 2.5_f32, Stroke::new(1.0_f32, anchor_col));
            }

            // Live midpoint signal pip
            if sig_mag >= 0.01_f64 {
                let pip_r = 1.9_f32 + 1.3_f32 * energy;
                p.circle_filled(
                    e.midpoint,
                    pip_r * 2.0_f32,
                    base_col.gamma_multiply(if dark { 0.28_f32 } else { 0.18_f32 }),
                );
                p.circle_filled(e.midpoint, pip_r, base_col);
                p.circle_filled(
                    e.midpoint,
                    (pip_r * 0.42_f32).max(0.8_f32),
                    if dark {
                        Color32::from_rgb(252, 249, 242)
                    } else {
                        palette.panel
                    },
                );
            }
        };

        // Pass 1: Non-spotlight edges (or bypass curves first when unfocused)
        for (idx, e) in edges.iter().enumerate() {
            let in_spot = edge_in_spotlight(idx, e);
            if has_spotlight {
                if !in_spot {
                    paint_synapse(idx, e, false);
                }
            } else if e.tensor == Tensor::Direct {
                paint_synapse(idx, e, true);
            }
        }
        // Pass 2: Spotlight edges (or Hidden/Output curves on top when unfocused)
        for (idx, e) in edges.iter().enumerate() {
            let in_spot = edge_in_spotlight(idx, e);
            if has_spotlight {
                if in_spot && !edge_direct_hit(idx, e) {
                    paint_synapse(idx, e, true);
                }
            } else if e.tensor != Tensor::Direct {
                paint_synapse(idx, e, true);
            }
        }
        // Pass 3: Directly incident spotlight edges on top
        if has_spotlight {
            for (idx, e) in edges.iter().enumerate() {
                if edge_direct_hit(idx, e) {
                    paint_synapse(idx, e, true);
                }
            }
        }

        // --- PAINTING LAYER 4A: Input Nodes (Situational + AFFECT · VAD) ---
        for (i, axis) in contract.inputs.iter().enumerate() {
            let pos = input_pos[i];
            let node = NetworkNode::Input(i);
            let focused = node_in_spotlight(node);
            let is_primary = active_focus == Some(node);
            let is_pinned = pinned == Some(node);
            let val = input_values[i];
            let is_vad = is_vad_axis(&axis.id);

            if is_primary || is_pinned {
                let row_rect = egui::Rect::from_min_max(
                    egui::pos2(rect.left() + 14.0_f32, pos.y - 10.0_f32),
                    egui::pos2(pos.x + 10.0_f32, pos.y + 10.0_f32),
                );
                let hi_col = if is_pinned { amber_ink } else { pos_ink };
                p.rect(
                    row_rect,
                    5,
                    hi_col.gamma_multiply(if dark { 0.14_f32 } else { 0.10_f32 }),
                    Stroke::new(0.9_f32, hi_col.gamma_multiply(0.55_f32)),
                    egui::StrokeKind::Inside,
                );
            }

            let is_checked_neutral = val.is_some_and(|v| v.abs() < 1e-6_f64);
            let port_color = match val {
                Some(_) if is_checked_neutral => pos_ink,
                Some(v) if is_vad => palette.ink(vad_semantic_hue(&axis.id, v)),
                Some(v) if v >= 0.0_f64 => pos_ink,
                Some(_) => neg_ink,
                None => palette.muted.gamma_multiply(if focused { 0.80_f32 } else { 0.42_f32 }),
            };
            let port_col_eff = if has_spotlight && !focused {
                port_color.gamma_multiply(0.35_f32)
            } else {
                port_color
            };

            // Value port & Known-mask port:
            // When k=0 and unhovered, paint a single clean centered hollow dashed ring (no Figure-8 stack).
            // Split into side-by-side (x - 4, x + 4) val + known ports when k=1 or hovered/pinned.
            if val.is_some() || is_primary || is_pinned {
                let val_port = pos - egui::vec2(4.0_f32, 0.0_f32);
                let known_port = pos + egui::vec2(4.0_f32, 0.0_f32);
                if val.is_some() {
                    if focused {
                        p.circle_filled(
                            val_port,
                            4.8_f32,
                            port_col_eff.gamma_multiply(if dark { 0.25_f32 } else { 0.16_f32 }),
                        );
                    }
                    p.circle_filled(val_port, 2.8_f32, port_col_eff);
                    if is_checked_neutral {
                        // Checked Neutral (0.00, known=1): high-contrast outer ring + crisp inner dot
                        p.circle_filled(
                            known_port,
                            4.5_f32,
                            port_col_eff.gamma_multiply(if dark { 0.22_f32 } else { 0.14_f32 }),
                        );
                        p.circle_filled(known_port, 3.0_f32, palette.panel);
                        p.circle_stroke(known_port, 3.0_f32, Stroke::new(1.65_f32, port_col_eff));
                        p.circle_filled(known_port, 1.25_f32, port_col_eff);
                    } else {
                        p.circle_filled(known_port, 2.6_f32, port_col_eff.gamma_multiply(0.36_f32));
                        p.circle_stroke(known_port, 2.6_f32, Stroke::new(1.3_f32, port_col_eff));
                    }
                } else {
                    // Hovered/pinned Untested Ignorance (k=0): side-by-side hollow dashed val + known ports
                    p.circle_filled(val_port, 2.7_f32, well_fill);
                    widgets::paint_dashed_circle(
                        &p,
                        val_port,
                        2.7_f32,
                        Stroke::new(0.95_f32, port_col_eff),
                        6,
                    );
                    p.circle_filled(known_port, 2.6_f32, well_fill);
                    widgets::paint_dashed_circle(
                        &p,
                        known_port,
                        2.6_f32,
                        Stroke::new(0.95_f32, port_col_eff),
                        6,
                    );
                }
            } else {
                // Resting Untested Ignorance (0.00, known=0): single clean centered hollow dashed circle
                p.circle_filled(pos, 3.2_f32, well_fill);
                widgets::paint_dashed_circle(
                    &p,
                    pos,
                    3.2_f32,
                    Stroke::new(1.0_f32, port_col_eff),
                    8,
                );
            }

            let label_col = if is_primary {
                palette.text
            } else if has_spotlight && !focused {
                palette.muted.gamma_multiply(0.45_f32)
            } else if val.is_some() {
                palette.text
            } else {
                palette.muted
            };
            let name_right = if let Some(v) = val {
                let val_txt_col = if has_spotlight && !focused {
                    palette.muted.gamma_multiply(0.45_f32)
                } else {
                    port_color
                };
                if is_checked_neutral {
                    p.text(
                        pos - egui::vec2(12.0_f32, 0.0_f32),
                        egui::Align2::RIGHT_CENTER,
                        "0.00 · k=1",
                        FontId::monospace(9.5_f32),
                        val_txt_col,
                    );
                    pos.x - 68.0_f32
                } else {
                    p.text(
                        pos - egui::vec2(12.0_f32, 0.0_f32),
                        egui::Align2::RIGHT_CENTER,
                        format!("{v:+.2}"),
                        FontId::monospace(10.0_f32),
                        val_txt_col,
                    );
                    pos.x - 50.0_f32
                }
            } else {
                p.text(
                    pos - egui::vec2(12.0_f32, 0.0_f32),
                    egui::Align2::RIGHT_CENTER,
                    "k=0",
                    FontId::monospace(9.0_f32),
                    if has_spotlight && !focused {
                        palette.muted.gamma_multiply(0.38_f32)
                    } else if dark {
                        palette.muted.gamma_multiply(0.68_f32)
                    } else {
                        palette.muted_subtle()
                    },
                );
                pos.x - 36.0_f32
            };
            let min_label_x = rect.left() + 16.0_f32;
            let max_in_label_w = (name_right - min_label_x).max(32.0_f32);
            let in_galley = egui::WidgetText::from(RichText::new(title(&axis.id)).size(11.5_f32))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Truncate),
                    max_in_label_w,
                    egui::FontSelection::Default,
                );
            let in_sz = in_galley.size();
            p.galley(
                egui::pos2(name_right - in_sz.x, pos.y - in_sz.y * 0.5_f32),
                in_galley,
                label_col,
            );
        }

        // --- PAINTING LAYER 4B: Glowing ReLU Hidden-Unit Medallions (3 halos + 270° arc vs dashed dormant) ---
        let start_arc = 135.0_f32.to_radians();
        let sweep_270 = 270.0_f32.to_radians();
        for (i, &pos) in hidden_pos.iter().enumerate() {
            let node = NetworkNode::Hidden(i);
            let focused = node_in_spotlight(node);
            let is_primary = active_focus == Some(node);
            let is_pinned = pinned == Some(node);
            let dimmed = has_spotlight && !focused;
            let act = evaluation.hidden.get(i).copied().unwrap_or(0.0_f64);
            let firing = act > 1e-6_f64;

            if firing {
                let act_frac = ((act / 1.5_f64).min(1.0_f64)).max(0.08_f64) as f32;
                let halo_scale = if dimmed {
                    0.28_f32
                } else if is_primary {
                    1.25_f32
                } else {
                    1.0_f32
                };
                // 3 concentric luminous halos
                p.circle_filled(
                    pos,
                    medallion_r + 11.5_f32,
                    hidden_ink.gamma_multiply((if dark { 0.08_f32 } else { 0.05_f32 }) * halo_scale),
                );
                p.circle_filled(
                    pos,
                    medallion_r + 6.5_f32,
                    hidden_ink.gamma_multiply((if dark { 0.14_f32 } else { 0.09_f32 }) * halo_scale),
                );
                p.circle_filled(
                    pos,
                    medallion_r + 2.8_f32,
                    hidden_ink.gamma_multiply((if dark { 0.24_f32 } else { 0.16_f32 }) * halo_scale),
                );

                // Recessed glowing medallion body
                let med_fill = palette.panel.lerp_to_gamma(
                    hidden_ink,
                    if dimmed {
                        0.04_f32
                    } else if dark {
                        0.13_f32
                    } else {
                        0.08_f32
                    },
                );
                p.circle_filled(pos, medallion_r, med_fill);
                p.circle_stroke(
                    pos,
                    medallion_r,
                    Stroke::new(
                        1.0_f32,
                        hidden_ink.gamma_multiply(if dimmed { 0.25_f32 } else { 0.45_f32 }),
                    ),
                );

                // 270° background track + swept radial activation arc
                let arc_r = medallion_r - 2.0_f32;
                let track_col = if dark {
                    palette.border.gamma_multiply(0.65_f32)
                } else {
                    palette.border.lerp_to_gamma(palette.muted, 0.58_f32)
                };
                paint_arc(
                    &p,
                    pos,
                    arc_r,
                    start_arc,
                    start_arc + sweep_270,
                    Stroke::new(2.2_f32, track_col),
                    24,
                );
                let end_arc = start_arc + sweep_270 * act_frac;
                let arc_col = hidden_ink.gamma_multiply(if dimmed { 0.35_f32 } else { 1.0_f32 });
                paint_arc(
                    &p,
                    pos,
                    arc_r,
                    start_arc,
                    end_arc,
                    Stroke::new(4.6_f32, arc_col.gamma_multiply(0.24_f32)),
                    22,
                );
                paint_arc(&p, pos, arc_r, start_arc, end_arc, Stroke::new(2.4_f32, arc_col), 22);
                let tip = pos + egui::vec2(end_arc.cos() * arc_r, end_arc.sin() * arc_r);
                p.circle_filled(tip, 2.3_f32, arc_col);

                p.text(
                    pos - egui::vec2(0.0_f32, 5.0_f32),
                    egui::Align2::CENTER_CENTER,
                    format!("h{}", i + 1),
                    FontId::monospace(11.5_f32),
                    if dimmed {
                        palette.muted.gamma_multiply(0.45_f32)
                    } else {
                        palette.text
                    },
                );
                p.text(
                    pos + egui::vec2(0.0_f32, 6.5_f32),
                    egui::Align2::CENTER_CENTER,
                    format!("{act:.2}"),
                    FontId::monospace(10.0_f32),
                    arc_col,
                );
            } else {
                // Dormant ReLU unit: quiet recessed disc + dashed ring
                let dormant_fill = palette.field.lerp_to_gamma(palette.panel, 0.45_f32);
                p.circle_filled(pos, medallion_r, dormant_fill);
                widgets::paint_dashed_circle(
                    &p,
                    pos,
                    medallion_r,
                    Stroke::new(
                        if is_primary { 1.5_f32 } else { 1.25_f32 },
                        palette.muted.gamma_multiply(if dimmed {
                            0.25_f32
                        } else if is_primary {
                            0.90_f32
                        } else if dark {
                            0.55_f32
                        } else {
                            0.72_f32
                        }),
                    ),
                    14,
                );
                let dormant_txt =
                    palette.muted.gamma_multiply(if dimmed { 0.45_f32 } else { 1.0_f32 });
                p.text(
                    pos - egui::vec2(0.0_f32, 5.0_f32),
                    egui::Align2::CENTER_CENTER,
                    format!("h{}", i + 1),
                    FontId::monospace(11.0_f32),
                    dormant_txt,
                );
                p.text(
                    pos + egui::vec2(0.0_f32, 6.5_f32),
                    egui::Align2::CENTER_CENTER,
                    "0.00",
                    FontId::monospace(10.0_f32),
                    dormant_txt,
                );
            }

            if is_pinned {
                p.circle_stroke(
                    pos,
                    medallion_r + 4.5_f32,
                    Stroke::new(1.4_f32, amber_ink),
                );
            } else if is_primary {
                p.circle_stroke(
                    pos,
                    medallion_r + 3.5_f32,
                    Stroke::new(1.2_f32, hidden_ink),
                );
            }

            // Hidden bias `c` micro-tag beneath medallion when nonzero so resting ReLU thresholds are visible
            let h_bias = hidden_biases.get(i).copied().unwrap_or(0.0_f64);
            if h_bias.is_finite() && h_bias.abs() >= 1e-4_f64 {
                let tag_text = format!("c {h_bias:+.2}");
                let tag_center = egui::pos2(pos.x, pos.y + medallion_r + 10.5_f32);
                let tag_bg = Color32::from_rgba_unmultiplied(
                    palette.panel.r(),
                    palette.panel.g(),
                    palette.panel.b(),
                    224,
                );
                let tag_txt_col = if dimmed {
                    palette.muted.gamma_multiply(0.45_f32)
                } else if is_primary || is_pinned {
                    if h_bias >= 0.0_f64 { pos_ink } else { neg_ink }
                } else {
                    palette.ink_on(palette.muted, tag_bg)
                };
                let tag_g = p.layout_no_wrap(tag_text, FontId::monospace(9.2_f32), tag_txt_col);
                let tag_sz = tag_g.size();
                let tag_rect = egui::Rect::from_center_size(
                    tag_center,
                    egui::vec2(tag_sz.x + 8.0_f32, tag_sz.y + 2.0_f32),
                );
                p.rect(
                    tag_rect,
                    3,
                    tag_bg,
                    Stroke::new(
                        0.7_f32,
                        palette.hairline.gamma_multiply(if dimmed { 0.35_f32 } else { 0.85_f32 }),
                    ),
                    egui::StrokeKind::Inside,
                );
                p.galley(
                    egui::pos2(
                        tag_center.x - tag_sz.x * 0.5_f32,
                        tag_center.y - tag_sz.y * 0.5_f32,
                    ),
                    tag_g,
                    tag_txt_col,
                );
            }
        }

        // --- PAINTING LAYER 4C: Polarity Output Orbs + 42px Micro-Bars ---
        for (i, axis) in contract.outputs.iter().enumerate() {
            let pos = output_pos[i];
            let node = NetworkNode::Output(i);
            let focused = node_in_spotlight(node);
            let is_primary = active_focus == Some(node);
            let is_pinned = pinned == Some(node);
            let dimmed = has_spotlight && !focused;
            let value = evaluation
                .outputs
                .get(&axis.id)
                .map(|o| o.value)
                .filter(|v| v.is_finite())
                .unwrap_or(0.0_f64);
            let mag = value.abs().clamp(0.0_f64, 1.0_f64) as f32;
            let base_orb = if value >= 0.0_f64 { person_ink } else { neg_ink };
            let orb_ink = if dimmed {
                base_orb.gamma_multiply(0.38_f32)
            } else {
                base_orb
            };

            if is_primary || is_pinned {
                let row_rect = egui::Rect::from_min_max(
                    egui::pos2(pos.x - 10.0_f32, pos.y - 11.5_f32),
                    egui::pos2(rect.right() - 10.0_f32, pos.y + 11.5_f32),
                );
                let hi_col = if is_pinned { amber_ink } else { base_orb };
                p.rect(
                    row_rect,
                    5,
                    hi_col.gamma_multiply(if dark { 0.14_f32 } else { 0.10_f32 }),
                    Stroke::new(0.9_f32, hi_col.gamma_multiply(0.55_f32)),
                    egui::StrokeKind::Inside,
                );
            }

            // Polarity output orb with magnitude-scaled luminous halo
            let orb_r = 4.2_f32 + 1.8_f32 * mag;
            if !dimmed {
                p.circle_filled(
                    pos,
                    orb_r + 3.2_f32 + 2.0_f32 * mag,
                    orb_ink.gamma_multiply(if dark { 0.25_f32 } else { 0.15_f32 }),
                );
            }
            p.circle_filled(pos, orb_r, orb_ink);
            p.circle_filled(
                pos,
                1.5_f32,
                if dark {
                    Color32::from_rgb(252, 249, 242)
                } else {
                    palette.panel
                },
            );
            if is_primary || is_pinned {
                p.circle_stroke(
                    pos,
                    orb_r + 2.4_f32,
                    Stroke::new(1.2_f32, if is_pinned { amber_ink } else { base_orb }),
                );
            }

            // Galley-truncated output label + monospace readout + responsive bipolar micro-bar + bias b tick/readout
            let bias = evaluation
                .outputs
                .get(&axis.id)
                .map(|o| o.bias)
                .filter(|v| v.is_finite())
                .unwrap_or_else(|| output_biases.get(i).copied().unwrap_or(0.0_f64));
            let has_bias = bias.is_finite() && bias.abs() >= 1e-4_f64;
            let bar_right = rect.right() - 14.0_f32;
            let bar_w = if right_inset >= 190.0_f32 {
                44.0_f32
            } else {
                38.0_f32
            };
            let bar_left = bar_right - bar_w;
            let val_galley = egui::WidgetText::from(
                RichText::new(format!("{value:+.2}"))
                    .monospace()
                    .size(10.2_f32),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            );
            let val_sz = val_galley.size();
            let val_x = bar_left - 6.0_f32 - val_sz.x;
            p.galley(
                egui::pos2(val_x, pos.y - val_sz.y * 0.5_f32),
                val_galley,
                orb_ink,
            );

            let out_label_x = pos.x + 12.0_f32;
            let max_out_label_w = (val_x - 6.0_f32 - out_label_x).max(32.0_f32);
            let out_label_col = if dimmed {
                palette.muted.gamma_multiply(0.45_f32)
            } else if is_primary {
                base_orb
            } else {
                palette.text
            };
            let out_galley = egui::WidgetText::from(RichText::new(title(&axis.id)).size(11.5_f32))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Truncate),
                    max_out_label_w,
                    egui::FontSelection::Default,
                );
            let out_sz = out_galley.size();
            p.galley(
                egui::pos2(out_label_x, pos.y - out_sz.y * 0.5_f32),
                out_galley,
                out_label_col,
            );

            let bar_rect = if has_bias {
                egui::Rect::from_min_max(
                    egui::pos2(bar_left, pos.y - 7.0_f32),
                    egui::pos2(bar_right, pos.y - 1.4_f32),
                )
            } else {
                egui::Rect::from_min_max(
                    egui::pos2(bar_left, pos.y - 3.2_f32),
                    egui::pos2(bar_right, pos.y + 3.2_f32),
                )
            };
            let bar_mid = bar_rect.center().x;
            let bar_end = bar_mid + (value.clamp(-1.0_f64, 1.0_f64) as f32) * (bar_w * 0.5_f32);
            if dark {
                p.rect_filled(bar_rect, 2, palette.header);
            } else {
                p.rect(
                    bar_rect,
                    2,
                    palette.plinth,
                    Stroke::new(
                        0.8_f32,
                        palette.border.lerp_to_gamma(palette.muted, 0.58_f32),
                    ),
                    egui::StrokeKind::Inside,
                );
            }
            p.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(bar_mid.min(bar_end), bar_rect.top()),
                    egui::pos2(bar_mid.max(bar_end), bar_rect.bottom()),
                ),
                2,
                orb_ink,
            );
            p.line_segment(
                [
                    egui::pos2(bar_mid, bar_rect.top() - 1.0_f32),
                    egui::pos2(bar_mid, bar_rect.bottom() + 1.0_f32),
                ],
                Stroke::new(
                    1.0_f32,
                    palette.muted.gamma_multiply(if dimmed { 0.35_f32 } else { 0.80_f32 }),
                ),
            );
            if has_bias {
                let bias_tick_x =
                    bar_mid + (bias.tanh().clamp(-1.0_f64, 1.0_f64) as f32) * (bar_w * 0.5_f32);
                let tick_col = if dimmed {
                    amber_ink.gamma_multiply(0.35_f32)
                } else {
                    amber_ink
                };
                p.line_segment(
                    [
                        egui::pos2(bias_tick_x, bar_rect.top() - 1.4_f32),
                        egui::pos2(bias_tick_x, bar_rect.bottom() + 1.4_f32),
                    ],
                    Stroke::new(1.4_f32, tick_col),
                );
                let b_txt_col = if dimmed {
                    palette.muted.gamma_multiply(0.42_f32)
                } else if is_primary || is_pinned {
                    amber_ink
                } else {
                    palette.ink_on(palette.muted, well_fill)
                };
                p.text(
                    egui::pos2(bar_right, pos.y + 0.5_f32),
                    egui::Align2::RIGHT_TOP,
                    format!("b {bias:+.2}"),
                    FontId::monospace(8.8_f32),
                    b_txt_col,
                );
            }
        }

        // --- PAINTING LAYER 5: Spotlight Midpoint Weight + Signal Pills (topmost, collision-nudged) ---
        if has_spotlight {
            let mut pill_edges: Vec<(usize, &CachedSynapseGeom)> = if let Some(edge_idx) = active_edge {
                vec![(edge_idx, &edges[edge_idx])]
            } else {
                let mut list: Vec<(usize, &CachedSynapseGeom)> = edges
                    .iter()
                    .enumerate()
                    .filter(|(idx, e)| edge_direct_hit(*idx, e))
                    .collect();
                if list.len() < 4 {
                    for (idx, e) in edges.iter().enumerate() {
                        if edge_in_spotlight(idx, e) && !edge_direct_hit(idx, e) {
                            list.push((idx, e));
                        }
                    }
                }
                list
            };
            pill_edges.sort_by(|&(ia, a), &(ib, b)| {
                (signals[ib].abs() >= 1e-4_f64)
                    .cmp(&(signals[ia].abs() >= 1e-4_f64))
                    .then_with(|| signals[ib].abs().total_cmp(&signals[ia].abs()))
                    .then_with(|| b.weight.abs().total_cmp(&a.weight.abs()))
            });
            pill_edges.truncate(10);

            let pill_bg = Color32::from_rgba_unmultiplied(
                palette.panel.r(),
                palette.panel.g(),
                palette.panel.b(),
                238,
            );
            let mut placed: Vec<(egui::Pos2, f32)> = Vec::with_capacity(pill_edges.len());
            for (ei, e) in pill_edges {
                let sig = signals[ei];
                let raw_col = if e.weight >= 0.0_f64 { TEAL } else { palette.coral };
                let col_border = if e.weight >= 0.0_f64 { pos_ink } else { neg_ink };
                let col_text = palette.ink_on(raw_col, pill_bg);
                let is_live = sig.abs() >= 0.01_f64;
                let k_suf = if e.channel_known { "k" } else { "" };
                let text = if is_live {
                    format!("w{:+.2}{k_suf} · {sig:+.2}", e.weight)
                } else {
                    format!("w{:+.2}{k_suf}", e.weight)
                };
                let pill_w = (text.chars().count() as f32 * 6.1_f32 + 12.0_f32).max(46.0_f32);
                let x_min = left + pill_w * 0.5_f32 + 8.0_f32;
                let x_max = (right - pill_w * 0.5_f32 - 8.0_f32).max(x_min);
                let mut pos = egui::pos2(e.midpoint.x.clamp(x_min, x_max), e.midpoint.y);
                for _ in 0..5 {
                    let mut bumped = false;
                    for &(prev_pos, prev_w) in &placed {
                        let min_dx = (pill_w + prev_w) * 0.5_f32 + 4.0_f32;
                        if (pos.x - prev_pos.x).abs() < min_dx
                            && (pos.y - prev_pos.y).abs() < 17.5_f32
                        {
                            pos.y += if pos.y >= prev_pos.y {
                                18.0_f32
                            } else {
                                -18.0_f32
                            };
                            let lo = rect.top() + 62.0_f32;
                            let hi = (rect.bottom() - 32.0_f32).max(lo);
                            pos.y = pos.y.clamp(lo, hi);
                            bumped = true;
                        }
                    }
                    if !bumped {
                        break;
                    }
                }
                placed.push((pos, pill_w));

                let pill_rect = egui::Rect::from_center_size(pos, egui::vec2(pill_w, 17.0_f32));
                p.rect(
                    pill_rect,
                    4,
                    pill_bg,
                    Stroke::new(
                        if is_live { 1.15_f32 } else { 0.85_f32 },
                        col_border.gamma_multiply(if is_live { 0.90_f32 } else { 0.55_f32 }),
                    ),
                    egui::StrokeKind::Inside,
                );
                p.text(
                    pill_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    text,
                    FontId::monospace(10.0_f32),
                    col_text,
                );
            }
        }

        // --- PAINTING LAYER 6: Top-Right Pin Indicator Chip ---
        let pin_label_opt: Option<String> = if let Some(pin_node) = pinned {
            Some(match pin_node {
                NetworkNode::Input(i) => contract
                    .inputs
                    .get(i)
                    .map(|a| title(&a.id))
                    .unwrap_or_else(|| format!("Input {}", i + 1)),
                NetworkNode::Hidden(i) => format!("Hidden h{}", i + 1),
                NetworkNode::Output(i) => contract
                    .outputs
                    .get(i)
                    .map(|a| title(&a.id))
                    .unwrap_or_else(|| format!("Output {}", i + 1)),
            })
        } else {
            split_pin_edge_idx.map(|ei| {
                let e = &edges[ei];
                format!(
                    "{} → {}",
                    excerpt(&node_name(e.src), 10),
                    excerpt(&node_name(e.dst), 10)
                )
            })
        };
        if let (Some(pin_label), Some((chip_rect, chip_hovered))) = (pin_label_opt, unpin_rect) {
            let chip_fill = amber_ink.gamma_multiply(if chip_hovered { 0.22_f32 } else { 0.14_f32 });
            let chip_text_col = palette.ink_on(palette.amber, chip_fill);
            let chip_g = egui::WidgetText::from(
                RichText::new(format!("× Pinned: {pin_label}"))
                    .monospace()
                    .size(10.0_f32),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                (chip_rect.width() - 12.0_f32).max(40.0_f32),
                egui::FontSelection::Default,
            );
            let chip_sz = chip_g.size();
            p.rect(
                chip_rect,
                6,
                chip_fill,
                Stroke::new(0.95_f32, amber_ink.gamma_multiply(0.65_f32)),
                egui::StrokeKind::Inside,
            );
            p.galley(
                egui::pos2(
                    chip_rect.center().x - chip_sz.x * 0.5_f32,
                    chip_rect.center().y - chip_sz.y * 0.5_f32,
                ),
                chip_g,
                chip_text_col,
            );
        }

        // --- PAINTING LAYER 7: Compact 1-line Graph Legend (— +w  — −w  ┄ known  ● live) ---
        let legend_sep_y = rect.bottom() - 22.0_f32;
        let legend_y = rect.bottom() - 11.0_f32;
        p.line_segment(
            [
                egui::pos2(rect.left() + 12.0_f32, legend_sep_y),
                egui::pos2(rect.right() - 12.0_f32, legend_sep_y),
            ],
            Stroke::new(0.7_f32, palette.hairline.gamma_multiply(0.75_f32)),
        );
        let leg_font = FontId::monospace(9.5_f32);
        let leg_muted = palette.ink_on(palette.muted, well_fill);
        let mut lx = (rect.center().x - 134.0_f32).max(rect.left() + 16.0_f32);
        // — +w
        p.line_segment(
            [egui::pos2(lx, legend_y), egui::pos2(lx + 14.0_f32, legend_y)],
            Stroke::new(1.8_f32, pos_ink),
        );
        p.text(
            egui::pos2(lx + 18.0_f32, legend_y),
            egui::Align2::LEFT_CENTER,
            "+w",
            leg_font.clone(),
            pos_ink,
        );
        lx += 52.0_f32;
        // — −w
        p.line_segment(
            [egui::pos2(lx, legend_y), egui::pos2(lx + 14.0_f32, legend_y)],
            Stroke::new(1.8_f32, neg_ink),
        );
        p.text(
            egui::pos2(lx + 18.0_f32, legend_y),
            egui::Align2::LEFT_CENTER,
            "−w",
            leg_font.clone(),
            neg_ink,
        );
        lx += 52.0_f32;
        // ┄ known
        p.extend(egui::Shape::dashed_line(
            &[egui::pos2(lx, legend_y), egui::pos2(lx + 16.0_f32, legend_y)],
            Stroke::new(1.4_f32, leg_muted),
            3.5_f32,
            2.5_f32,
        ));
        p.text(
            egui::pos2(lx + 20.0_f32, legend_y),
            egui::Align2::LEFT_CENTER,
            "known",
            leg_font.clone(),
            leg_muted,
        );
        lx += 78.0_f32;
        // ● live
        let dot_c = egui::pos2(lx + 4.0_f32, legend_y);
        p.circle_filled(dot_c, 4.2_f32, pos_ink.gamma_multiply(0.24_f32));
        p.circle_filled(dot_c, 2.3_f32, pos_ink);
        p.text(
            egui::pos2(lx + 12.0_f32, legend_y),
            egui::Align2::LEFT_CENTER,
            "live",
            leg_font,
            leg_muted,
        );
    }

    fn parameter_table_compact(&mut self, ui: &mut Ui, character: &data::Character) {
        self.parameter_table_inner(ui, character, false);
    }

    fn parameter_table(&mut self, ui: &mut Ui, character: &data::Character) {
        self.parameter_table_inner(ui, character, true);
    }

    fn parameter_table_inner(
        &mut self,
        ui: &mut Ui,
        character: &data::Character,
        show_heatmap: bool,
    ) {
        let p = theme::palette(ui);
        let dark = p.dark;
        let contract = fast_contract();
        let pos_ink = p.ink(TEAL);
        let neg_ink = p.ink(p.coral);
        let amber_ink = p.ink(p.amber);

        // Memoize base parameter rows & summary counts per model hash (zero per-frame string allocs!)
        let model_hash = hash_cathedral_model(&character.model);
        let param_cache_id = ui.id().with("cathedral-param-rows-cache");
        let cached_base: Arc<CachedParamBase> = match ui
            .data(|d| d.get_temp::<Arc<CachedParamBase>>(param_cache_id))
            .filter(|c| c.model_hash == model_hash)
        {
            Some(hit) => hit,
            None => {
                let mut output_bias = 0usize;
                let mut hidden_bias = 0usize;
                let mut direct_count = 0usize;
                let mut hidden_in_count = 0usize;
                let mut hidden_out_count = 0usize;
                let mut positive_count = 0usize;
                let mut negative_count = 0usize;
                let mut max_abs = 0.0_f64;

                let output_name = |row: usize| {
                    contract
                        .outputs
                        .get(row)
                        .map(|a| title(&a.id))
                        .unwrap_or_else(|| format!("Output {}", row + 1))
                };
                let input_name = |col: usize| {
                    let axis = contract
                        .inputs
                        .get(col / 2)
                        .map(|a| title(&a.id))
                        .unwrap_or_else(|| format!("Input {}", col / 2 + 1));
                    let channel = if col % 2 == 0 { "value" } else { "known" };
                    (axis, channel)
                };

                let mut rows = Vec::with_capacity(character.model.parameters.len());
                for param in &character.model.parameters {
                    match param.tensor {
                        Tensor::Bias => output_bias += 1,
                        Tensor::HiddenBias => hidden_bias += 1,
                        Tensor::Direct => direct_count += 1,
                        Tensor::Hidden => hidden_in_count += 1,
                        Tensor::Output => hidden_out_count += 1,
                    }
                    if param.value >= 0.0_f64 {
                        positive_count += 1;
                    } else {
                        negative_count += 1;
                    }
                    max_abs = max_abs.max(param.value.abs());

                    let (tensor_str, role, role_color) = match param.tensor {
                        Tensor::Bias => ("bias", "Bias", None),
                        Tensor::Direct => ("direct", "Input → Output", Some(TEAL)),
                        Tensor::Hidden => ("hidden", "Input → Hidden", Some(PURPLE)),
                        Tensor::HiddenBias => ("hidden_bias", "Hidden bias", None),
                        Tensor::Output => ("output", "Hidden → Output", Some(theme::BLUE)),
                    };
                    let raw_target =
                        if matches!(param.tensor, Tensor::Hidden | Tensor::HiddenBias) {
                            format!("h{}", param.row + 1)
                        } else {
                            contract
                                .outputs
                                .get(param.row)
                                .map(|a| a.id.clone())
                                .unwrap_or_else(|| format!("output_{}", param.row))
                        };
                    let raw_from = match param.tensor {
                        Tensor::Bias | Tensor::HiddenBias => "constant".into(),
                        Tensor::Output => format!("h{}", param.column + 1),
                        _ => format!(
                            "{} / {}",
                            contract
                                .inputs
                                .get(param.column / 2)
                                .map(|a| a.id.as_str())
                                .unwrap_or("input"),
                            if param.column % 2 == 0 {
                                "value"
                            } else {
                                "known"
                            }
                        ),
                    };
                    let pathway = match param.tensor {
                        Tensor::Bias => format!("Bias → {}", output_name(param.row)),
                        Tensor::HiddenBias => format!("Bias → Hidden h{}", param.row + 1),
                        Tensor::Direct => {
                            let (inp, ch) = input_name(param.column);
                            format!("{inp} ({ch}) → {}", output_name(param.row))
                        }
                        Tensor::Hidden => {
                            let (inp, ch) = input_name(param.column);
                            format!("{inp} ({ch}) → Hidden h{}", param.row + 1)
                        }
                        Tensor::Output => {
                            format!("Hidden h{} → {}", param.column + 1, output_name(param.row))
                        }
                    };
                    let coordinate = format!("{tensor_str}[{},{}]", param.row, param.column);
                    let search_haystack =
                        format!("{coordinate} {raw_target} {raw_from} {pathway} {role}")
                            .to_lowercase();
                    rows.push(CachedParamRow {
                        edge_key: EdgeKey {
                            tensor: param.tensor,
                            row: param.row,
                            column: param.column,
                        },
                        tensor_str,
                        role,
                        role_color,
                        pathway,
                        coordinate,
                        search_haystack,
                        value: param.value,
                    });
                }
                let built = Arc::new(CachedParamBase {
                    model_hash,
                    bias_total: output_bias + hidden_bias,
                    direct_count,
                    hidden_total: hidden_in_count + hidden_out_count,
                    positive_count,
                    negative_count,
                    max_abs,
                    rows,
                });
                ui.data_mut(|d| d.insert_temp(param_cache_id, Arc::clone(&built)));
                built
            }
        };

        let bias_total = cached_base.bias_total;
        let direct_count = cached_base.direct_count;
        let hidden_total = cached_base.hidden_total;
        let positive_count = cached_base.positive_count;
        let negative_count = cached_base.negative_count;
        let max_abs = cached_base.max_abs;

        fn tensor_display(t: &str) -> &str {
            match t {
                "" => "All tensors",
                "bias" => "Output bias",
                "direct" => "Direct (Input → Output)",
                "hidden" => "Hidden (Input → Hidden)",
                "hidden_bias" => "Hidden bias",
                "output" => "Hidden → Output",
                other => other,
            }
        }

        // Compact Summary + Filter Bar (atomic +pos/−neg group prevents orphan wrap in narrow Split sidebar)
        card(ui)
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                let bar_w = ui.available_width();
                ui.set_min_width(bar_w);
                ui.horizontal_wrapped(|ui| {
                    let row_right = ui.max_rect().right();
                    eyebrow(ui, "Stored coefficients");
                    theme::badge(ui, &format!("Bias · {bias_total}"), p.muted);
                    theme::badge(ui, &format!("Direct · {direct_count}"), TEAL);
                    theme::badge(ui, &format!("Hidden · {hidden_total}"), PURPLE);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        ui.label(
                            design::mono_bold(format!("+{positive_count}"), 12.0_f32)
                                .color(pos_ink),
                        )
                        .on_hover_text("Non-negative stored coefficients");
                        ui.label(
                            design::mono_bold(format!("−{negative_count}"), 12.0_f32)
                                .color(neg_ink),
                        )
                        .on_hover_text("Negative stored coefficients");
                    });
                    let search_w = if show_heatmap {
                        320.0_f32.min((bar_w - 16.0_f32).max(180.0_f32))
                    } else {
                        210.0_f32.min((bar_w - 16.0_f32).max(160.0_f32))
                    };
                    let search_hint = if show_heatmap && search_w >= 260.0_f32 {
                        "Filter axis, hidden unit, or coordinate…"
                    } else {
                        "Filter axis or unit…"
                    };
                    if (row_right - ui.cursor().left()) < search_w + 16.0_f32 {
                        ui.end_row();
                    } else {
                        ui.separator();
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.parameter_filter)
                            .hint_text(search_hint)
                            .desired_width(search_w),
                    );
                    egui::ComboBox::from_id_salt((
                        "tensor-filter",
                        if show_heatmap { "full" } else { "compact" },
                    ))
                    .selected_text(tensor_display(&self.tensor_filter))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.tensor_filter, String::new(), "All tensors");
                        for name in ["bias", "direct", "hidden", "hidden_bias", "output"] {
                            ui.selectable_value(
                                &mut self.tensor_filter,
                                name.into(),
                                tensor_display(name),
                            );
                        }
                    });
                    if (!self.parameter_filter.is_empty() || !self.tensor_filter.is_empty())
                        && ui.small_button("Clear").clicked()
                    {
                        self.parameter_filter.clear();
                        self.tensor_filter.clear();
                    }
                });
            });
        ui.add_space(7.0_f32);

        let query = self.parameter_filter.to_lowercase();
        let filtered_indices: Vec<usize> = cached_base
            .rows
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| {
                if (!self.tensor_filter.is_empty() && self.tensor_filter != row.tensor_str)
                    || (!query.is_empty() && !row.search_haystack.contains(&query))
                {
                    None
                } else {
                    Some(idx)
                }
            })
            .collect();

        fn left_cell(ui: &mut Ui, width: f32, widget: egui::Label) {
            ui.allocate_ui_with_layout(
                egui::vec2(width, 22.0_f32),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(width);
                    ui.set_max_width(width);
                    ui.add(widget)
                },
            );
        }

        // Cross-link Split table row hover/click to highlight/pin that wire on the Graph
        let pin_id = egui::Id::new((
            "synaptic-cathedral-pin",
            &self.root,
            &self.persona,
            &self.work,
        ));
        let split_hover_id = egui::Id::new((
            "cathedral-split-hover-edge",
            &self.root,
            &self.persona,
            &self.work,
        ));
        let split_pin_id = egui::Id::new((
            "cathedral-split-pin-edge",
            &self.root,
            &self.persona,
            &self.work,
        ));
        let prev_split_hover = if !show_heatmap {
            ui.data(|d| d.get_temp::<Option<EdgeKey>>(split_hover_id).flatten())
        } else {
            None
        };
        let pinned_edge = if !show_heatmap {
            ui.data(|d| d.get_temp::<Option<EdgeKey>>(split_pin_id).flatten())
        } else {
            None
        };
        let pinned_node = if !show_heatmap {
            ui.data(|d| d.get_temp::<Option<NetworkNode>>(pin_id).flatten())
        } else {
            None
        };
        let mut next_split_hover: Option<EdgeKey> = None;
        let mut clicked_split_key: Option<EdgeKey> = None;

        let total_params = cached_base.rows.len();
        let scale = max_abs.max(1e-6_f64);
        let mut render_ledger = |ui: &mut Ui, scroll_h: f32| {
            ui.horizontal(|ui| {
                ui.small(format!(
                    "{} of {}",
                    filtered_indices.len(),
                    counted(
                        total_params as u64,
                        "stored coefficient",
                        "stored coefficients"
                    )
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(if show_heatmap {
                            "Unspecified coordinates are 0"
                        } else {
                            "Hover/click row to trace on Graph"
                        })
                        .size(10.5_f32)
                        .color(p.muted),
                    );
                });
            });
            ui.add_space(4.0_f32);
            if filtered_indices.is_empty() {
                card(ui).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.weak("No stored coefficients match this filter.");
                });
                return;
            }
            let available = ui.available_width().max(320.0_f32);
            let show_coord = available >= 480.0_f32;
            let role_width = if show_coord { 104.0_f32 } else { 86.0_f32 };
            let coord_width = if show_coord {
                (available * 0.21_f32).clamp(108.0_f32, 148.0_f32)
            } else {
                0.0_f32
            };
            let value_width = if show_coord { 126.0_f32 } else { 104.0_f32 };
            let spacing_budget = if show_coord { 36.0_f32 } else { 26.0_f32 };
            let pathway_width =
                (available - role_width - coord_width - value_width - spacing_budget).max(110.0_f32);

            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(4, 0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        left_cell(
                            ui,
                            role_width,
                            egui::Label::new(design::semibold("Tensor", 12.0_f32).color(p.text)),
                        );
                        left_cell(
                            ui,
                            pathway_width,
                            egui::Label::new(
                                design::semibold("Named pathway", 12.0_f32).color(p.text),
                            ),
                        );
                        if show_coord {
                            left_cell(
                                ui,
                                coord_width,
                                egui::Label::new(
                                    design::semibold("Coordinate", 12.0_f32).color(p.text),
                                ),
                            );
                        }
                        ui.allocate_ui_with_layout(
                            egui::vec2(value_width, 22.0_f32),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.set_min_width(value_width);
                                ui.set_max_width(value_width);
                                ui.label(design::semibold("Weight", 12.0_f32).color(p.text));
                            },
                        );
                    });
                });
            ui.separator();

            egui::ScrollArea::vertical()
                .id_salt((
                    "parameter-rows",
                    if show_heatmap { "full" } else { "compact" },
                ))
                .max_height((scroll_h - 46.0_f32).max(180.0_f32))
                .show_rows(ui, 28.0_f32, filtered_indices.len(), |ui, range| {
                    for i in range {
                        let row_idx = filtered_indices[i];
                        let row = &cached_base.rows[row_idx];
                        let is_pinned_row = !show_heatmap
                            && (pinned_edge == Some(row.edge_key)
                                || (row.edge_key.tensor == Tensor::Bias
                                    && pinned_node == Some(NetworkNode::Output(row.edge_key.row)))
                                || (row.edge_key.tensor == Tensor::HiddenBias
                                    && pinned_node == Some(NetworkNode::Hidden(row.edge_key.row))));
                        let background = if is_pinned_row {
                            amber_ink.gamma_multiply(if dark { 0.16_f32 } else { 0.11_f32 })
                        } else if i % 2 == 0 {
                            p.field
                        } else {
                            Color32::TRANSPARENT
                        };
                        let border = if is_pinned_row {
                            Stroke::new(0.95_f32, amber_ink.gamma_multiply(0.70_f32))
                        } else {
                            Stroke::NONE
                        };
                        let tint = if row.value >= 0.0_f64 { pos_ink } else { neg_ink };
                        let frame_resp = egui::Frame::new()
                            .fill(background)
                            .stroke(border)
                            .corner_radius(4)
                            .inner_margin(egui::Margin::symmetric(4, 2))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    left_cell(
                                        ui,
                                        role_width,
                                        egui::Label::new(
                                            design::semibold(row.role, 11.5_f32).color(
                                                row.role_color
                                                    .map_or(p.muted, |c| p.ink(c)),
                                            ),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                    left_cell(
                                        ui,
                                        pathway_width,
                                        egui::Label::new(RichText::new(&row.pathway).size(12.5_f32))
                                            .truncate()
                                            .selectable(false),
                                    );
                                    if show_coord {
                                        left_cell(
                                            ui,
                                            coord_width,
                                            egui::Label::new(
                                                RichText::new(&row.coordinate)
                                                    .monospace()
                                                    .size(11.0_f32)
                                                    .color(p.muted),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        );
                                    }
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(value_width, 22.0_f32),
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.set_min_width(value_width);
                                            ui.set_max_width(value_width);
                                            ui.add(
                                                egui::Label::new(
                                                    design::mono_bold(
                                                        format!("{:+.4}", row.value),
                                                        12.0_f32,
                                                    )
                                                    .color(tint),
                                                )
                                                .selectable(false),
                                            );
                                            let bar_w = if show_coord { 42.0_f32 } else { 28.0_f32 };
                                            let (bar_rect, _) = ui.allocate_exact_size(
                                                egui::vec2(bar_w, 7.0_f32),
                                                egui::Sense::hover(),
                                            );
                                            let mid = bar_rect.center().x;
                                            let frac = (row.value / scale).clamp(-1.0_f64, 1.0_f64)
                                                as f32;
                                            let end = mid + frac * (bar_rect.width() * 0.5_f32);
                                            if dark {
                                                ui.painter().rect_filled(bar_rect, 2, p.header);
                                            } else {
                                                ui.painter().rect(
                                                    bar_rect,
                                                    2,
                                                    p.plinth,
                                                    Stroke::new(
                                                        0.8_f32,
                                                        p.border.lerp_to_gamma(p.muted, 0.58_f32),
                                                    ),
                                                    egui::StrokeKind::Inside,
                                                );
                                            }
                                            ui.painter().rect_filled(
                                                egui::Rect::from_min_max(
                                                    egui::pos2(mid.min(end), bar_rect.top()),
                                                    egui::pos2(mid.max(end), bar_rect.bottom()),
                                                ),
                                                2,
                                                tint,
                                            );
                                            ui.painter().line_segment(
                                                [
                                                    egui::pos2(mid, bar_rect.top() - 1.0_f32),
                                                    egui::pos2(mid, bar_rect.bottom() + 1.0_f32),
                                                ],
                                                Stroke::new(1.0_f32, p.muted),
                                            );
                                        },
                                    );
                                });
                            })
                            .response;
                        let sense = if show_heatmap {
                            egui::Sense::hover()
                        } else {
                            egui::Sense::click()
                        };
                        let mut row_hit = ui.interact(
                            frame_resp.rect,
                            ui.id().with(("param-row-hit", row_idx)),
                            sense,
                        );
                        if !show_heatmap {
                            row_hit = row_hit.on_hover_cursor(egui::CursorIcon::PointingHand);
                        }
                        let hov = row_hit.hovered();
                        if !show_heatmap && row_hit.clicked() {
                            clicked_split_key = Some(row.edge_key);
                        }
                        if hov {
                            if !show_heatmap {
                                next_split_hover = Some(row.edge_key);
                            }
                            if !is_pinned_row {
                                ui.painter().rect_stroke(
                                    frame_resp.rect,
                                    4,
                                    Stroke::new(0.85_f32, tint.gamma_multiply(0.55_f32)),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            let suffix = if show_heatmap {
                                ""
                            } else if is_pinned_row {
                                "\nClick to unpin from Graph"
                            } else {
                                "\nClick to pin wire on Graph"
                            };
                            row_hit.on_hover_text(format!(
                                "{}\n{}\nWeight: {:+.6}{suffix}",
                                row.pathway, row.coordinate, row.value
                            ));
                        }
                    }
                });
        };

        let avail_w = ui.available_width();
        let avail_h = ui.available_height().max(320.0_f32);
        let mut heatmap_filter: Option<String> = None;

        if show_heatmap && avail_w >= 880.0_f32 {
            let left_w = (avail_w * 0.57_f32).max(500.0_f32);
            let right_w = (avail_w - left_w - 14.0_f32).max(320.0_f32);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0_f32;
                ui.allocate_ui_with_layout(
                    egui::vec2(left_w, avail_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_width(left_w);
                        render_ledger(ui, avail_h);
                    },
                );
                ui.allocate_ui_with_layout(
                    egui::vec2(right_w, avail_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_width(right_w);
                        egui::ScrollArea::vertical()
                            .id_salt("parameter-heatmap-scroll")
                            .max_height(avail_h)
                            .show(ui, |ui| {
                                heatmap_filter =
                                    paint_parameter_heatmap(ui, character, contract, max_abs, p);
                            });
                    },
                );
            });
        } else {
            render_ledger(ui, avail_h);
        }

        if !show_heatmap {
            if let Some(key) = clicked_split_key {
                match key.tensor {
                    Tensor::Direct | Tensor::Hidden | Tensor::Output => {
                        let next_pin = if pinned_edge == Some(key) {
                            None
                        } else {
                            Some(key)
                        };
                        ui.data_mut(|d| {
                            d.insert_temp(split_pin_id, next_pin);
                            d.insert_temp::<Option<NetworkNode>>(pin_id, None);
                        });
                    }
                    Tensor::Bias => {
                        let target = NetworkNode::Output(key.row);
                        let next_node = if pinned_node == Some(target) {
                            None
                        } else {
                            Some(target)
                        };
                        ui.data_mut(|d| {
                            d.insert_temp(pin_id, next_node);
                            d.insert_temp::<Option<EdgeKey>>(split_pin_id, None);
                        });
                    }
                    Tensor::HiddenBias => {
                        let target = NetworkNode::Hidden(key.row);
                        let next_node = if pinned_node == Some(target) {
                            None
                        } else {
                            Some(target)
                        };
                        ui.data_mut(|d| {
                            d.insert_temp(pin_id, next_node);
                            d.insert_temp::<Option<EdgeKey>>(split_pin_id, None);
                        });
                    }
                }
                ui.ctx().request_repaint();
            }
            if next_split_hover != prev_split_hover {
                ui.data_mut(|d| d.insert_temp(split_hover_id, next_split_hover));
                ui.ctx().request_repaint();
            }
        }

        if let Some(tok) = heatmap_filter {
            self.parameter_filter = tok;
        }
    }
}
