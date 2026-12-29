//! SPICE netlist line unfolding, tokenization, directive & element parsers.

use super::layout::compute_circuit_layout;
use super::model::{
    CircuitLayout, ComponentKind, NetKind, PinConnection, SimDirective, SimKind, SourceWaveform,
    SpiceComponent, SpiceCoupling, SpiceModel, SpiceNet, SpiceNetlist, SpiceParam, SpiceScope,
    normalize_net_key, truncate_chars,
};
use eframe::egui::{Pos2, Rect};
use std::collections::HashMap;

// ============================================================================
// SPICE Parser
// ============================================================================

struct ScopeBuilder {
    name: String,
    ports: Vec<String>,
    components: Vec<SpiceComponent>,
    couplings: Vec<SpiceCoupling>,
    net_map: HashMap<String, usize>,
    nets: Vec<SpiceNet>,
}

impl ScopeBuilder {
    fn new(name: impl Into<String>, ports: Vec<String>) -> Self {
        Self {
            name: name.into(),
            ports,
            components: Vec::new(),
            couplings: Vec::new(),
            net_map: HashMap::new(),
            nets: Vec::new(),
        }
    }

    fn intern_net(&mut self, raw_name: &str) -> usize {
        let clean = raw_name.trim();
        let display = if clean.is_empty() { "0" } else { clean };
        let key = normalize_net_key(display);
        if let Some(&idx) = self.net_map.get(&key) {
            return idx;
        }
        let kind = classify_net(&key);
        let rail_label = if kind == NetKind::Ground {
            format!("⏚ {display}")
        } else {
            display.to_owned()
        };
        let idx = self.nets.len();
        self.net_map.insert(key.clone(), idx);
        self.nets.push(SpiceNet {
            key,
            name: display.to_owned(),
            rail_label,
            kind,
            pins: Vec::new(),
        });
        idx
    }

    fn finish(mut self, models: &[SpiceModel], subckt_ports: &HashMap<String, Vec<String>>) -> SpiceScope {
        let model_kinds: HashMap<String, String> = models
            .iter()
            .map(|m| (m.name.to_ascii_uppercase(), m.kind.to_ascii_uppercase()))
            .collect();

        // Refine active device polarity from `.model` definitions and subcircuit pin names.
        for comp in &mut self.components {
            if let Some(mref) = &comp.model_ref {
                let mkey = mref.to_ascii_uppercase();
                if let Some(mkind) = model_kinds.get(&mkey) {
                    match &mut comp.kind {
                        ComponentKind::Bjt { is_pnp } => {
                            if mkind.contains("PNP") {
                                *is_pnp = true;
                            } else if mkind.contains("NPN") {
                                *is_pnp = false;
                            }
                        }
                        ComponentKind::Mosfet { is_pmos } => {
                            if mkind.starts_with("PMOS") || mkind.contains("PMOS") {
                                *is_pmos = true;
                            } else if mkind.starts_with("NMOS") || mkind.contains("NMOS") {
                                *is_pmos = false;
                            }
                        }
                        ComponentKind::Jfet { is_pjfet } => {
                            if mkind.starts_with("PJF") {
                                *is_pjfet = true;
                            } else if mkind.starts_with("NJF") {
                                *is_pjfet = false;
                            }
                        }
                        _ => {}
                    }
                }
                if comp.kind == ComponentKind::Subcircuit {
                    if let Some(ports) = subckt_ports.get(&mkey) {
                        for (pin, port_name) in comp.pins.iter_mut().zip(ports.iter()) {
                            pin.pin_label = port_name.clone();
                        }
                    }
                }
            }
        }

        // Populate net pin lists.
        for (ci, comp) in self.components.iter().enumerate() {
            for (pi, pin) in comp.pins.iter().enumerate() {
                if let Some(net) = self.nets.get_mut(pin.net_idx) {
                    net.pins.push((ci, pi));
                }
            }
        }

        // Resolve K-transformer inductor references.
        let ref_to_idx: HashMap<String, usize> = self
            .components
            .iter()
            .enumerate()
            .map(|(idx, c)| (c.refdes.to_ascii_uppercase(), idx))
            .collect();
        for k in &mut self.couplings {
            k.comp_indices = k
                .inductors
                .iter()
                .filter_map(|name| ref_to_idx.get(&name.to_ascii_uppercase()).copied())
                .collect();
        }

        let mut sorted_net_indices: Vec<usize> = (0..self.nets.len()).collect();
        sorted_net_indices.sort_by(|&a, &b| {
            let rank = |k: NetKind| match k {
                NetKind::Supply => 0u8,
                NetKind::Ground => 1u8,
                NetKind::InputRail => 2u8,
                NetKind::OutputRail => 3u8,
                NetKind::Signal => 4u8,
            };
            rank(self.nets[a].kind)
                .cmp(&rank(self.nets[b].kind))
                .then_with(|| self.nets[a].name.cmp(&self.nets[b].name))
        });

        let mut scope = SpiceScope {
            name: self.name,
            ports: self.ports,
            components: self.components,
            couplings: self.couplings,
            nets: self.nets,
            sorted_net_indices,
            layout: CircuitLayout {
                components: Vec::new(),
                nets: Vec::new(),
                couplings: Vec::new(),
                bounds: Rect::from_min_max(Pos2::ZERO, Pos2::new(600.0, 400.0)),
            },
        };
        scope.layout = compute_circuit_layout(&scope);
        scope
    }
}

fn classify_net(key: &str) -> NetKind {
    if key == "0"
        || key == "GND"
        || key == "VSS"
        || key == "AGND"
        || key == "PGND"
        || key == "DGND"
        || key == "SGND"
        || key == "COM"
        || key == "EARTH"
        || key.starts_with("GND_")
        || key.starts_with("VSS_")
        || key.starts_with("AGND")
        || key.starts_with("PGND")
    {
        return NetKind::Ground;
    }
    if key == "VIN" || key == "V_IN" || key == "SIG_IN" {
        return NetKind::InputRail;
    }
    if key == "VOUT" || key == "V_OUT" || key == "SIG_OUT" {
        return NetKind::OutputRail;
    }
    if matches!(
        key,
        "VCC"
            | "VDD"
            | "VBUS"
            | "VEE"
            | "VBAT"
            | "VSYS"
            | "AVDD"
            | "DVDD"
            | "PVDD"
            | "AVCC"
            | "DVCC"
            | "V+"
            | "V-"
            | "VP"
            | "VN"
            | "+12V"
            | "+5V"
            | "+3V3"
            | "+3.3V"
            | "+15V"
            | "+24V"
            | "+1V8"
            | "+1.8V"
            | "-12V"
            | "-5V"
            | "-15V"
            | "12V"
            | "5V"
            | "3V3"
            | "3.3V"
            | "24V"
    ) || key.starts_with("VCC")
        || key.starts_with("VDD")
        || key.starts_with("VBUS")
        || key.starts_with('+')
    {
        return NetKind::Supply;
    }
    NetKind::Signal
}

fn strip_inline_comment(line: &str) -> &str {
    let mut paren_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '(' if !in_single && !in_double => paren_depth = paren_depth.saturating_add(1),
            ')' if !in_single && !in_double => paren_depth = paren_depth.saturating_sub(1),
            '{' if !in_single && !in_double => brace_depth = brace_depth.saturating_add(1),
            '}' if !in_single && !in_double => brace_depth = brace_depth.saturating_sub(1),
            ';' if !in_single && !in_double && paren_depth == 0 && brace_depth == 0 => {
                return &line[..idx];
            }
            _ => {}
        }
    }
    line
}

fn unfold_spice_lines(source: &str, fallback_title: &str) -> (String, Vec<String>) {
    let mut title: Option<String> = None;
    let mut logical: Vec<String> = Vec::new();
    let mut raw_iter = source.lines().peekable();

    // First non-empty line is traditionally the SPICE title card unless it's a dot directive.
    while let Some(first) = raw_iter.peek().copied() {
        let trimmed = first.trim();
        if trimmed.is_empty() {
            raw_iter.next();
            continue;
        }
        if trimmed.starts_with('.') {
            title = Some(fallback_title.to_owned());
        } else {
            let cleaned = trimmed.trim_start_matches('*').trim();
            title = Some(if cleaned.is_empty() {
                fallback_title.to_owned()
            } else {
                cleaned.to_owned()
            });
            raw_iter.next();
        }
        break;
    }

    for raw in raw_iter {
        let t = raw.trim_start();
        if t.is_empty() || t.starts_with('*') {
            continue;
        }
        let uncommented = strip_inline_comment(t).trim();
        if uncommented.is_empty() {
            continue;
        }
        if let Some(cont) = uncommented.strip_prefix('+') {
            let rest = cont.trim();
            if !rest.is_empty() {
                if let Some(prev) = logical.last_mut() {
                    prev.push(' ');
                    prev.push_str(rest);
                }
            }
        } else {
            logical.push(uncommented.to_owned());
        }
    }

    (
        title.unwrap_or_else(|| fallback_title.to_owned()),
        logical,
    )
}

fn tokenize_spice_line(line: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut paren_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    for ch in line.chars() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                cur.push(ch);
            }
            '"' if !in_single => {
                in_double = !in_double;
                cur.push(ch);
            }
            '(' if !in_single && !in_double => {
                paren_depth = paren_depth.saturating_add(1);
                cur.push(ch);
            }
            ')' if !in_single && !in_double => {
                paren_depth = paren_depth.saturating_sub(1);
                cur.push(ch);
            }
            '{' if !in_single && !in_double => {
                brace_depth = brace_depth.saturating_add(1);
                cur.push(ch);
            }
            '}' if !in_single && !in_double => {
                brace_depth = brace_depth.saturating_sub(1);
                cur.push(ch);
            }
            c if (c.is_ascii_whitespace() || c == ',')
                && !in_single
                && !in_double
                && paren_depth == 0
                && brace_depth == 0 =>
            {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }

    // Merge detached `(` expressions (e.g. `SIN (0 5 1k)` -> `SIN(0 5 1k)`)
    // and detached `key = val` triplets -> `key=val`.
    let mut merged: Vec<String> = Vec::with_capacity(tokens.len());
    let mut i = 0usize;
    while i < tokens.len() {
        if i + 2 < tokens.len() && tokens[i + 1] == "=" {
            merged.push(format!("{}={}", tokens[i], tokens[i + 2]));
            i += 3;
            continue;
        }
        if i + 1 < tokens.len() && tokens[i + 1].starts_with('(') {
            let prev_up = tokens[i].to_ascii_uppercase();
            if matches!(
                prev_up.as_str(),
                "SIN" | "PULSE" | "PWL" | "EXP" | "SFFM" | "AM" | "VALUE" | "TABLE"
            ) {
                merged.push(format!("{}{}", tokens[i], tokens[i + 1]));
                i += 2;
                continue;
            }
        }
        merged.push(tokens[i].clone());
        i += 1;
    }
    merged
}

pub(super) fn parse_spice_netlist(source: &str, display_name: &str) -> Result<SpiceNetlist, String> {
    let (title, logical_lines) = unfold_spice_lines(source, display_name);
    let mut top = ScopeBuilder::new("Top-Level", Vec::new());
    let mut subckt_builders: Vec<ScopeBuilder> = Vec::new();
    let mut active_subckt: Option<ScopeBuilder> = None;
    let mut models: Vec<SpiceModel> = Vec::new();
    let mut sim_directives: Vec<SimDirective> = Vec::new();
    let mut params: Vec<SpiceParam> = Vec::new();
    let mut in_control = false;

    for line in &logical_lines {
        let lower = line.to_ascii_lowercase();
        if in_control {
            if lower == ".endc" || lower.starts_with(".endc ") {
                in_control = false;
            } else if lower.starts_with("tran ") {
                sim_directives.push(SimDirective {
                    kind: SimKind::Tran,
                    raw_line: format!(".{line}"),
                });
            } else if lower.starts_with("ac ") {
                sim_directives.push(SimDirective {
                    kind: SimKind::Ac,
                    raw_line: format!(".{line}"),
                });
            } else if lower.starts_with("dc ") {
                sim_directives.push(SimDirective {
                    kind: SimKind::Dc,
                    raw_line: format!(".{line}"),
                });
            } else if lower == "op" || lower.starts_with("op ") {
                sim_directives.push(SimDirective {
                    kind: SimKind::Op,
                    raw_line: format!(".{line}"),
                });
            }
            continue;
        }

        if lower.starts_with('.') {
            let tokens = tokenize_spice_line(line);
            let Some(cmd) = tokens.first().map(|s| s.to_ascii_lowercase()) else {
                continue;
            };
            match cmd.as_str() {
                ".control" => {
                    in_control = true;
                }
                ".end" if active_subckt.is_none() => {
                    break;
                }
                ".subckt" => {
                    if let Some(prev) = active_subckt.take() {
                        subckt_builders.push(prev);
                    }
                    if let Some(sub_name) = tokens.get(1) {
                        let mut ports = Vec::new();
                        for tok in tokens.iter().skip(2) {
                            let up = tok.to_ascii_uppercase();
                            if up == "PARAMS:" || tok.contains('=') {
                                break;
                            }
                            ports.push(tok.clone());
                        }
                        active_subckt = Some(ScopeBuilder::new(sub_name.clone(), ports));
                    }
                }
                ".ends" => {
                    if let Some(sub) = active_subckt.take() {
                        subckt_builders.push(sub);
                    }
                }
                ".model" if tokens.len() >= 3 => {
                    let mname = tokens[1].clone();
                    let raw_kind = tokens[2].clone();
                    let (mkind, inline_params) = if let Some(idx) = raw_kind.find('(') {
                        (
                            raw_kind[..idx].to_owned(),
                            raw_kind[idx..].trim_matches(['(', ')']).to_owned(),
                        )
                    } else {
                        (raw_kind, String::new())
                    };
                    let mut rest_parts = Vec::new();
                    if !inline_params.is_empty() {
                        rest_parts.push(inline_params);
                    }
                    for tok in tokens.iter().skip(3) {
                        rest_parts.push(tok.trim_matches(['(', ')']).to_owned());
                    }
                    models.push(SpiceModel {
                        name: mname,
                        kind: mkind,
                        params: rest_parts.join(" "),
                    });
                }
                ".tran" => sim_directives.push(SimDirective {
                    kind: SimKind::Tran,
                    raw_line: line.clone(),
                }),
                ".ac" => sim_directives.push(SimDirective {
                    kind: SimKind::Ac,
                    raw_line: line.clone(),
                }),
                ".dc" => sim_directives.push(SimDirective {
                    kind: SimKind::Dc,
                    raw_line: line.clone(),
                }),
                ".op" => sim_directives.push(SimDirective {
                    kind: SimKind::Op,
                    raw_line: line.clone(),
                }),
                ".meas" | ".measure" => sim_directives.push(SimDirective {
                    kind: SimKind::Meas,
                    raw_line: line.clone(),
                }),
                ".param" | ".parameter" => {
                    for tok in tokens.iter().skip(1) {
                        if let Some((k, v)) = tok.split_once('=') {
                            params.push(SpiceParam {
                                name: k.trim().to_owned(),
                                value: v.trim().to_owned(),
                            });
                        }
                    }
                }
                _ => {}
            }
            continue;
        }

        let target = active_subckt.as_mut().unwrap_or(&mut top);
        parse_element_line(line, target);
    }

    if let Some(sub) = active_subckt.take() {
        subckt_builders.push(sub);
    }

    let subckt_ports: HashMap<String, Vec<String>> = subckt_builders
        .iter()
        .map(|s| (s.name.to_ascii_uppercase(), s.ports.clone()))
        .collect();

    let mut scopes: Vec<SpiceScope> = Vec::new();
    let top_scope = top.finish(&models, &subckt_ports);
    let top_has_elements = !top_scope.components.is_empty();
    if top_has_elements || subckt_builders.is_empty() {
        scopes.push(top_scope);
    }
    for sb in subckt_builders {
        let finished = sb.finish(&models, &subckt_ports);
        if !finished.components.is_empty() {
            scopes.push(finished);
        }
    }

    let total_components: usize = scopes.iter().map(|s| s.components.len()).sum();
    if total_components == 0 && models.is_empty() && sim_directives.is_empty() {
        return Err("No SPICE circuit elements or directives found in file.".into());
    }
    if scopes.is_empty() {
        return Err("SPICE netlist contains no renderable circuit elements.".into());
    }

    Ok(SpiceNetlist {
        title,
        scopes,
        active_scope: 0,
        models,
        sim_directives,
        params,
    })
}

fn detect_source_waveform(tokens: &[String]) -> SourceWaveform {
    for tok in tokens {
        let up = tok.to_ascii_uppercase();
        if up.starts_with("SIN") {
            return SourceWaveform::Sin;
        }
        if up.starts_with("PULSE") || up.starts_with("PWL") {
            return SourceWaveform::Pulse;
        }
        if up == "AC" || up.starts_with("AC(") {
            return SourceWaveform::Ac;
        }
        if up == "DC" {
            return SourceWaveform::Dc;
        }
    }
    SourceWaveform::Dc
}

fn compact_source_value(tokens: &[String]) -> String {
    if tokens.is_empty() {
        return "0".to_owned();
    }
    let joined = tokens.join(" ");
    if joined.len() <= 20 {
        return joined;
    }
    // Extract concise primary descriptor for canvas display.
    let first_up = tokens[0].to_ascii_uppercase();
    if first_up == "DC" && tokens.len() >= 2 {
        return format!("DC {}", tokens[1]);
    }
    if first_up.starts_with("SIN(") {
        return "SIN(…)".to_owned();
    }
    if first_up.starts_with("PULSE(") {
        return "PULSE(…)".to_owned();
    }
    if first_up.starts_with("PWL(") {
        return "PWL(…)".to_owned();
    }
    truncate_chars(&joined, 18)
}

fn parse_element_line(line: &str, scope: &mut ScopeBuilder) {
    let tokens = tokenize_spice_line(line);
    if tokens.len() < 3 {
        return;
    }
    let refdes = tokens[0].clone();
    let Some(first_ch) = refdes.chars().next().map(|c| c.to_ascii_uppercase()) else {
        return;
    };

    match first_ch {
        'K' if tokens.len() >= 4 => {
            // Coupled inductors: `K1 L1 L2 [L3 ...] 0.99`
            let k_val = tokens.last().cloned().unwrap_or_default();
            let inductors: Vec<String> = tokens[1..tokens.len().saturating_sub(1)].to_vec();
            let badge_label = format!("{refdes} · k={k_val}");
            scope.couplings.push(SpiceCoupling {
                refdes,
                inductors,
                comp_indices: Vec::new(),
                k_value: k_val,
                badge_label,
                raw_line: line.to_owned(),
            });
        }
        'R' | 'C' | 'L' => {
            if tokens.len() < 4 {
                return;
            }
            let n1 = scope.intern_net(&tokens[1]);
            let n2 = scope.intern_net(&tokens[2]);
            let kind = match first_ch {
                'R' => ComponentKind::Resistor,
                'C' => ComponentKind::Capacitor,
                _ => ComponentKind::Inductor,
            };
            let value = tokens[3].clone();
            let extra_params = tokens[4..].to_vec();
            scope.components.push(SpiceComponent {
                refdes,
                kind,
                pins: vec![
                    PinConnection {
                        pin_label: "1".into(),
                        net_idx: n1,
                    },
                    PinConnection {
                        pin_label: "2".into(),
                        net_idx: n2,
                    },
                ],
                value,
                model_ref: None,
                extra_params,
                raw_line: line.to_owned(),
            });
        }
        'D' => {
            if tokens.len() < 4 {
                return;
            }
            let anode = scope.intern_net(&tokens[1]);
            let cathode = scope.intern_net(&tokens[2]);
            let model = tokens[3].clone();
            let extra_params = tokens[4..].to_vec();
            scope.components.push(SpiceComponent {
                refdes,
                kind: ComponentKind::Diode,
                pins: vec![
                    PinConnection {
                        pin_label: "A".into(),
                        net_idx: anode,
                    },
                    PinConnection {
                        pin_label: "K".into(),
                        net_idx: cathode,
                    },
                ],
                value: model.clone(),
                model_ref: Some(model),
                extra_params,
                raw_line: line.to_owned(),
            });
        }
        'V' | 'I' => {
            if tokens.len() < 3 {
                return;
            }
            let np = scope.intern_net(&tokens[1]);
            let nm = scope.intern_net(&tokens[2]);
            let rest = &tokens[3..];
            let wf = detect_source_waveform(rest);
            let value = compact_source_value(rest);
            let full_spec = if rest.is_empty() {
                Vec::new()
            } else {
                vec![rest.join(" ")]
            };
            let kind = if first_ch == 'V' {
                ComponentKind::VoltageSource(wf)
            } else {
                ComponentKind::CurrentSource(wf)
            };
            scope.components.push(SpiceComponent {
                refdes,
                kind,
                pins: vec![
                    PinConnection {
                        pin_label: "+".into(),
                        net_idx: np,
                    },
                    PinConnection {
                        pin_label: "−".into(),
                        net_idx: nm,
                    },
                ],
                value,
                model_ref: None,
                extra_params: full_spec,
                raw_line: line.to_owned(),
            });
        }
        'Q' => {
            // BJT: `Q1 nc nb ne [ns] model [params...]`
            let positional = count_positional_tokens(&tokens[1..]);
            if positional < 4 {
                return;
            }
            let has_substrate = positional >= 5;
            let nc = scope.intern_net(&tokens[1]);
            let nb = scope.intern_net(&tokens[2]);
            let ne = scope.intern_net(&tokens[3]);
            let mut pins = vec![
                PinConnection {
                    pin_label: "C".into(),
                    net_idx: nc,
                },
                PinConnection {
                    pin_label: "B".into(),
                    net_idx: nb,
                },
                PinConnection {
                    pin_label: "E".into(),
                    net_idx: ne,
                },
            ];
            let model_idx = if has_substrate {
                let ns = scope.intern_net(&tokens[4]);
                pins.push(PinConnection {
                    pin_label: "S".into(),
                    net_idx: ns,
                });
                5
            } else {
                4
            };
            let model = tokens.get(model_idx).cloned().unwrap_or_default();
            let is_pnp = model.to_ascii_uppercase().contains("PNP")
                || model.to_ascii_uppercase().starts_with("2N3906")
                || model.to_ascii_uppercase().starts_with("2N2907")
                || model.to_ascii_uppercase().starts_with("BC55");
            let extra_params = tokens.get(model_idx + 1..).unwrap_or(&[]).to_vec();
            scope.components.push(SpiceComponent {
                refdes,
                kind: ComponentKind::Bjt { is_pnp },
                pins,
                value: model.clone(),
                model_ref: Some(model),
                extra_params,
                raw_line: line.to_owned(),
            });
        }
        'M' => {
            // MOSFET: `M1 nd ng ns [nb] model [L=... W=...]`
            let positional = count_positional_tokens(&tokens[1..]);
            if positional < 4 {
                return;
            }
            let has_bulk = positional >= 5;
            let nd = scope.intern_net(&tokens[1]);
            let ng = scope.intern_net(&tokens[2]);
            let ns = scope.intern_net(&tokens[3]);
            let mut pins = vec![
                PinConnection {
                    pin_label: "D".into(),
                    net_idx: nd,
                },
                PinConnection {
                    pin_label: "G".into(),
                    net_idx: ng,
                },
                PinConnection {
                    pin_label: "S".into(),
                    net_idx: ns,
                },
            ];
            let model_idx = if has_bulk {
                let nb = scope.intern_net(&tokens[4]);
                pins.push(PinConnection {
                    pin_label: "B".into(),
                    net_idx: nb,
                });
                5
            } else {
                4
            };
            let model = tokens.get(model_idx).cloned().unwrap_or_default();
            let up = model.to_ascii_uppercase();
            let is_pmos = up.contains("PMOS")
                || up.contains("PFET")
                || up.contains("PCH")
                || up.starts_with("IRF9")
                || up.starts_with("BSS84")
                || up.starts_with("PM_");
            let extra_params = tokens.get(model_idx + 1..).unwrap_or(&[]).to_vec();
            scope.components.push(SpiceComponent {
                refdes,
                kind: ComponentKind::Mosfet { is_pmos },
                pins,
                value: model.clone(),
                model_ref: Some(model),
                extra_params,
                raw_line: line.to_owned(),
            });
        }
        'J' => {
            // JFET: `J1 nd ng ns model [params...]`
            if tokens.len() < 5 {
                return;
            }
            let nd = scope.intern_net(&tokens[1]);
            let ng = scope.intern_net(&tokens[2]);
            let ns = scope.intern_net(&tokens[3]);
            let model = tokens[4].clone();
            let up = model.to_ascii_uppercase();
            let is_pjfet = up.contains("PJF") || up.contains("PJFET");
            let extra_params = tokens[5..].to_vec();
            scope.components.push(SpiceComponent {
                refdes,
                kind: ComponentKind::Jfet { is_pjfet },
                pins: vec![
                    PinConnection {
                        pin_label: "D".into(),
                        net_idx: nd,
                    },
                    PinConnection {
                        pin_label: "G".into(),
                        net_idx: ng,
                    },
                    PinConnection {
                        pin_label: "S".into(),
                        net_idx: ns,
                    },
                ],
                value: model.clone(),
                model_ref: Some(model),
                extra_params,
                raw_line: line.to_owned(),
            });
        }
        'E' | 'G' => {
            // VCVS / VCCS: `E1 n+ n- nc+ nc- gain` or behavioral `E1 n+ n- VALUE={...}`
            if tokens.len() < 4 {
                return;
            }
            let np = scope.intern_net(&tokens[1]);
            let nm = scope.intern_net(&tokens[2]);
            let is_behavioral = tokens[3].contains('=')
                || tokens[3].to_ascii_uppercase().starts_with("VALUE")
                || tokens[3].to_ascii_uppercase().starts_with("TABLE")
                || tokens.len() < 6;
            let (pins, value, extra) = if is_behavioral {
                (
                    vec![
                        PinConnection {
                            pin_label: "+".into(),
                            net_idx: np,
                        },
                        PinConnection {
                            pin_label: "−".into(),
                            net_idx: nm,
                        },
                    ],
                    truncate_chars(&tokens[3..].join(" "), 18),
                    tokens[3..].to_vec(),
                )
            } else {
                let ncp = scope.intern_net(&tokens[3]);
                let ncm = scope.intern_net(&tokens[4]);
                (
                    vec![
                        PinConnection {
                            pin_label: "+".into(),
                            net_idx: np,
                        },
                        PinConnection {
                            pin_label: "−".into(),
                            net_idx: nm,
                        },
                        PinConnection {
                            pin_label: "c+".into(),
                            net_idx: ncp,
                        },
                        PinConnection {
                            pin_label: "c−".into(),
                            net_idx: ncm,
                        },
                    ],
                    tokens[5].clone(),
                    tokens[6..].to_vec(),
                )
            };
            let kind = if first_ch == 'E' {
                ComponentKind::ControlledVoltage {
                    current_sensed: false,
                }
            } else {
                ComponentKind::ControlledCurrent {
                    current_sensed: false,
                }
            };
            scope.components.push(SpiceComponent {
                refdes,
                kind,
                pins,
                value,
                model_ref: None,
                extra_params: extra,
                raw_line: line.to_owned(),
            });
        }
        'F' | 'H' => {
            // CCCS / CCVS: `F1 n+ n- Vcontrol gain`
            if tokens.len() < 5 {
                return;
            }
            let np = scope.intern_net(&tokens[1]);
            let nm = scope.intern_net(&tokens[2]);
            let ctrl = tokens[3].clone();
            let gain = tokens[4].clone();
            let kind = if first_ch == 'H' {
                ComponentKind::ControlledVoltage {
                    current_sensed: true,
                }
            } else {
                ComponentKind::ControlledCurrent {
                    current_sensed: true,
                }
            };
            let mut extra = vec![format!("sense={ctrl}")];
            extra.extend_from_slice(&tokens[5..]);
            scope.components.push(SpiceComponent {
                refdes,
                kind,
                pins: vec![
                    PinConnection {
                        pin_label: "+".into(),
                        net_idx: np,
                    },
                    PinConnection {
                        pin_label: "−".into(),
                        net_idx: nm,
                    },
                ],
                value: format!("{gain}·I({ctrl})"),
                model_ref: None,
                extra_params: extra,
                raw_line: line.to_owned(),
            });
        }
        'S' => {
            // Voltage-controlled switch: `S1 n+ n- nc+ nc- model`
            if tokens.len() < 6 {
                return;
            }
            let np = scope.intern_net(&tokens[1]);
            let nm = scope.intern_net(&tokens[2]);
            let ncp = scope.intern_net(&tokens[3]);
            let ncm = scope.intern_net(&tokens[4]);
            let model = tokens[5].clone();
            let extra = tokens[6..].to_vec();
            scope.components.push(SpiceComponent {
                refdes,
                kind: ComponentKind::Switch {
                    current_controlled: false,
                },
                pins: vec![
                    PinConnection {
                        pin_label: "+".into(),
                        net_idx: np,
                    },
                    PinConnection {
                        pin_label: "−".into(),
                        net_idx: nm,
                    },
                    PinConnection {
                        pin_label: "c+".into(),
                        net_idx: ncp,
                    },
                    PinConnection {
                        pin_label: "c−".into(),
                        net_idx: ncm,
                    },
                ],
                value: model.clone(),
                model_ref: Some(model),
                extra_params: extra,
                raw_line: line.to_owned(),
            });
        }
        'W' => {
            // Current-controlled switch: `W1 n+ n- Vcontrol model`
            if tokens.len() < 5 {
                return;
            }
            let np = scope.intern_net(&tokens[1]);
            let nm = scope.intern_net(&tokens[2]);
            let ctrl = tokens[3].clone();
            let model = tokens[4].clone();
            let mut extra = vec![format!("sense={ctrl}")];
            extra.extend_from_slice(&tokens[5..]);
            scope.components.push(SpiceComponent {
                refdes,
                kind: ComponentKind::Switch {
                    current_controlled: true,
                },
                pins: vec![
                    PinConnection {
                        pin_label: "+".into(),
                        net_idx: np,
                    },
                    PinConnection {
                        pin_label: "−".into(),
                        net_idx: nm,
                    },
                ],
                value: model.clone(),
                model_ref: Some(model),
                extra_params: extra,
                raw_line: line.to_owned(),
            });
        }
        'X' => {
            // Subcircuit IC instance: `X1 n1 n2 ... nk subckt_name [PARAMS: k=v ...]`
            let positional = count_positional_tokens(&tokens[1..]);
            if positional < 2 {
                return;
            }
            let sub_idx = positional; // tokens[0] is Xname, tokens[1..sub_idx] are nodes, tokens[sub_idx] is subckt
            let subckt_name = tokens[sub_idx].clone();
            let mut pins = Vec::with_capacity(positional.saturating_sub(1));
            for (i, node_tok) in tokens[1..sub_idx].iter().enumerate() {
                let net_idx = scope.intern_net(node_tok);
                pins.push(PinConnection {
                    pin_label: format!("P{}", i + 1),
                    net_idx,
                });
            }
            let extra_params: Vec<String> = tokens
                .get(sub_idx + 1..)
                .unwrap_or(&[])
                .iter()
                .filter(|t| !t.eq_ignore_ascii_case("PARAMS:"))
                .cloned()
                .collect();
            scope.components.push(SpiceComponent {
                refdes,
                kind: ComponentKind::Subcircuit,
                pins,
                value: subckt_name.clone(),
                model_ref: Some(subckt_name),
                extra_params,
                raw_line: line.to_owned(),
            });
        }
        _ => {}
    }
}

fn count_positional_tokens(tokens: &[String]) -> usize {
    let mut count = 0usize;
    for tok in tokens {
        if tok.contains('=') || tok.eq_ignore_ascii_case("PARAMS:") {
            break;
        }
        count += 1;
    }
    count
}
