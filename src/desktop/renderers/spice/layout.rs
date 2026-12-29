//! Left-to-right signal-flow layered schematic placement, orthogonal net
//! routing, and net-label collision resolution.

use super::model::{
    CircuitLayout, CompOrientation, ComponentKind, NetKind, PinSide, PlacedComponent,
    PlacedCoupling, PlacedPin, RailStub, RailStubKind, RoutedNet, SpiceComponent, SpiceNet,
    SpiceScope, looks_anonymous_net, normalize_net_key, truncate_chars_cow,
};
use eframe::egui::{Pos2, Rect, Vec2};
use std::collections::{BTreeMap, HashMap, VecDeque};

// ============================================================================
// Left-to-Right Signal-Flow Layered Schematic Layout
// ============================================================================

pub(super) fn compute_circuit_layout(scope: &SpiceScope) -> CircuitLayout {
    let n = scope.components.len();
    if n == 0 {
        return CircuitLayout {
            components: Vec::new(),
            nets: Vec::new(),
            couplings: Vec::new(),
            bounds: Rect::from_min_max(Pos2::ZERO, Pos2::new(600.0, 400.0)),
        };
    }

    // 1. Build signal-flow adjacency between components (excluding Ground & Supply bus rails
    //    so power rails do not collapse all stages into column 1).
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for net in &scope.nets {
        if net.kind.is_bus_rail() || net.pins.len() < 2 {
            continue;
        }
        let comps: Vec<usize> = {
            let mut s: Vec<usize> = net.pins.iter().map(|&(c, _)| c).collect();
            s.sort_unstable();
            s.dedup();
            s
        };
        if comps.len() > 24 {
            // Very high fanout clock/bus net: skip for layering to keep flow readable.
            continue;
        }
        for i in 0..comps.len() {
            for j in (i + 1)..comps.len() {
                adj[comps[i]].push(comps[j]);
                adj[comps[j]].push(comps[i]);
            }
        }
    }

    // Directed coupling edges (primary -> secondary) so transformer coils sit in adjacent layers.
    let mut coupling_next: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut coupling_prev: Vec<Vec<usize>> = vec![Vec::new(); n];
    for k in &scope.couplings {
        for pair in k.comp_indices.windows(2) {
            let a = pair[0];
            let b = pair[1];
            if a != b {
                coupling_next[a].push(b);
                coupling_prev[b].push(a);
            }
        }
    }

    // 2. Seed layer 0 with independent sources (or input-rail / first-port components).
    let mut layer: Vec<Option<usize>> = vec![None; n];
    let mut queue: VecDeque<usize> = VecDeque::new();

    for (i, comp) in scope.components.iter().enumerate() {
        if comp.kind.is_independent_source() {
            layer[i] = Some(0);
            queue.push_back(i);
        }
    }
    if queue.is_empty() {
        for (i, comp) in scope.components.iter().enumerate() {
            let touches_input = comp.pins.iter().any(|p| {
                scope
                    .nets
                    .get(p.net_idx)
                    .is_some_and(|net| net.kind == NetKind::InputRail)
            });
            if touches_input {
                layer[i] = Some(0);
                queue.push_back(i);
            }
        }
    }
    if queue.is_empty() && !scope.ports.is_empty() {
        let first_port = normalize_net_key(&scope.ports[0]);
        for (i, comp) in scope.components.iter().enumerate() {
            if comp.pins.iter().any(|p| {
                scope
                    .nets
                    .get(p.net_idx)
                    .is_some_and(|net| net.key == first_port)
            }) {
                layer[i] = Some(0);
                queue.push_back(i);
            }
        }
    }
    if queue.is_empty() {
        layer[0] = Some(0);
        queue.push_back(0);
    }

    // BFS layering.
    let run_bfs = |layer: &mut Vec<Option<usize>>, queue: &mut VecDeque<usize>| {
        while let Some(u) = queue.pop_front() {
            let lu = layer[u].unwrap_or(0);
            for &v in &coupling_next[u] {
                if layer[v].is_none() {
                    layer[v] = Some(lu + 1);
                    queue.push_back(v);
                }
            }
            for &v in &adj[u] {
                if layer[v].is_none() {
                    // Shunt elements connected only to the same net + GND stay at lu + 1.
                    layer[v] = Some(lu + 1);
                    queue.push_back(v);
                }
            }
        }
    };
    run_bfs(&mut layer, &mut queue);

    // Handle any remaining disconnected components (e.g. secondary side without K or supply decouplers).
    for i in 0..n {
        if layer[i].is_none() {
            let start_col = if scope.components[i].kind.is_independent_source() {
                0
            } else {
                1
            };
            layer[i] = Some(start_col);
            queue.push_back(i);
            run_bfs(&mut layer, &mut queue);
        }
    }

    // Push pure output-load elements (2-pin passives tied to OutputRail + Ground) to rightmost column.
    let current_max_layer = layer.iter().flatten().copied().max().unwrap_or(0);
    if current_max_layer >= 1 {
        for (i, comp) in scope.components.iter().enumerate() {
            if comp.kind.is_passive_two_pin() && comp.pins.len() == 2 {
                let n0 = scope.nets.get(comp.pins[0].net_idx).map(|net| net.kind);
                let n1 = scope.nets.get(comp.pins[1].net_idx).map(|net| net.kind);
                let is_output_load = matches!(
                    (n0, n1),
                    (Some(NetKind::OutputRail), Some(NetKind::Ground))
                        | (Some(NetKind::Ground), Some(NetKind::OutputRail))
                );
                if is_output_load {
                    layer[i] = Some(current_max_layer);
                }
            }
        }
    }

    // Group into columns and compact empty columns.
    let mut col_map: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, l) in layer.iter().enumerate() {
        col_map.entry(l.unwrap_or(0)).or_default().push(i);
    }
    let mut columns: Vec<Vec<usize>> = col_map.into_values().collect();
    let mut comp_col = vec![0usize; n];
    for (ci, col) in columns.iter().enumerate() {
        for &comp_idx in col {
            comp_col[comp_idx] = ci;
        }
    }

    // 3. Row ordering within each column (barycenter crossing minimization).
    if let Some(first_col) = columns.first_mut() {
        first_col.sort_by(|&a, &b| {
            let ka = if scope.components[a].kind.is_independent_source() {
                0u8
            } else {
                1u8
            };
            let kb = if scope.components[b].kind.is_independent_source() {
                0u8
            } else {
                1u8
            };
            ka.cmp(&kb)
                .then_with(|| scope.components[a].refdes.cmp(&scope.components[b].refdes))
        });
    }

    let mut comp_row = vec![0usize; n];
    for (ri, &comp_idx) in columns.first().into_iter().flatten().enumerate() {
        comp_row[comp_idx] = ri;
    }

    for (ci, col) in columns.iter_mut().enumerate().skip(1) {
        let mut scored: Vec<(usize, f32)> = col
            .iter()
            .map(|&u| {
                let mut sum = 0.0_f32;
                let mut weight = 0.0_f32;
                for &p in &coupling_prev[u] {
                    if comp_col[p] < ci {
                        sum += comp_row[p] as f32 * 4.0_f32;
                        weight += 4.0_f32;
                    }
                }
                for &nb in &adj[u] {
                    if comp_col[nb] < ci {
                        sum += comp_row[nb] as f32;
                        weight += 1.0_f32;
                    }
                }
                let bary = if weight > 0.0 {
                    sum / weight
                } else {
                    10_000.0_f32
                };
                (u, bary)
            })
            .collect();
        scored.sort_by(|a, b| {
            a.1.total_cmp(&b.1)
                .then_with(|| scope.components[a.0].refdes.cmp(&scope.components[b.0].refdes))
        });
        *col = scored.into_iter().map(|(u, _)| u).collect();
        for (ri, &comp_idx) in col.iter().enumerate() {
            comp_row[comp_idx] = ri;
        }
    }

    // 4. Determine component orientation & box dimensions.
    let mut orientations: Vec<CompOrientation> = vec![CompOrientation::Horizontal; n];
    let mut sizes: Vec<Vec2> = vec![Vec2::ZERO; n];
    for (i, comp) in scope.components.iter().enumerate() {
        let orient = choose_orientation(comp, &scope.nets);
        orientations[i] = orient;
        sizes[i] = component_box_size(comp, orient, &scope.nets);
    }

    // 5. Assign world coordinates for supply rail header, columns, and ground bus.
    let supply_nets: Vec<usize> = scope
        .nets
        .iter()
        .enumerate()
        .filter(|(_, net)| net.kind == NetKind::Supply && !net.pins.is_empty())
        .map(|(idx, _)| idx)
        .collect();
    let ground_nets: Vec<usize> = scope
        .nets
        .iter()
        .enumerate()
        .filter(|(_, net)| net.kind == NetKind::Ground && !net.pins.is_empty())
        .map(|(idx, _)| idx)
        .collect();

    let supply_rail_spacing = 28.0_f32;
    let body_top_y = if supply_nets.is_empty() {
        48.0_f32
    } else {
        48.0_f32 + (supply_nets.len() as f32) * supply_rail_spacing + 32.0_f32
    };

    let col_gap = 112.0_f32;
    let row_gap = 64.0_f32;
    let mut col_x = vec![0.0_f32; columns.len()];
    let mut col_w = vec![0.0_f32; columns.len()];
    let mut cursor_x = 80.0_f32;
    for (ci, col) in columns.iter().enumerate() {
        let w = col
            .iter()
            .map(|&u| sizes[u].x)
            .fold(110.0_f32, f32::max);
        col_x[ci] = cursor_x;
        col_w[ci] = w;
        cursor_x += w + col_gap;
    }

    let mut placed_by_idx: Vec<Option<PlacedComponent>> = vec![None; n];
    let mut max_bottom_y = body_top_y + 120.0_f32;

    // Vertically center sparser columns relative to the tallest column.
    let col_heights: Vec<f32> = columns
        .iter()
        .map(|col| {
            let sum: f32 = col.iter().map(|&u| sizes[u].y).sum();
            let gaps = col.len().saturating_sub(1) as f32 * row_gap;
            sum + gaps
        })
        .collect();
    let max_col_h = col_heights.iter().copied().fold(120.0_f32, f32::max);

    for (ci, col) in columns.iter().enumerate() {
        let pad_top = ((max_col_h - col_heights[ci]) * 0.5_f32).max(0.0_f32);
        let mut cursor_y = body_top_y + pad_top;
        for &u in col {
            let sz = sizes[u];
            let x = col_x[ci] + (col_w[ci] - sz.x) * 0.5_f32;
            let rect = Rect::from_min_size(Pos2::new(x, cursor_y), sz);
            let comp = &scope.components[u];
            let pins = compute_component_pins(comp, rect, orientations[u], &scope.nets);
            let subckt_header = if comp.kind == ComponentKind::Subcircuit {
                format!("{} · {}", comp.refdes, truncate_chars_cow(&comp.value, 12))
            } else {
                String::new()
            };
            max_bottom_y = max_bottom_y.max(rect.bottom());
            placed_by_idx[u] = Some(PlacedComponent {
                comp_idx: u,
                rect,
                orientation: orientations[u],
                pins,
                subckt_header,
            });
            cursor_y += sz.y + row_gap;
        }
    }

    let placed_components: Vec<PlacedComponent> = placed_by_idx
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            p.unwrap_or_else(|| PlacedComponent {
                comp_idx: i,
                rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 60.0)),
                orientation: CompOrientation::Horizontal,
                pins: Vec::new(),
                subckt_header: String::new(),
            })
        })
        .collect();

    let rail_left = 48.0_f32;
    let rail_right = (cursor_x - col_gap + 44.0_f32).max(rail_left + 260.0_f32);
    let ground_rail_base_y = max_bottom_y + 62.0_f32;

    // 6. Route every net cleanly.
    let mut routed_nets: Vec<RoutedNet> = Vec::with_capacity(scope.nets.len());
    let mut supply_track = 0usize;
    let mut ground_track = 0usize;
    let mut signal_channel = 0usize;

    // Track bottommost/topmost component per column for clean direct bus taps.
    let mut col_top_comp: HashMap<usize, usize> = HashMap::new();
    let mut col_bot_comp: HashMap<usize, usize> = HashMap::new();
    for (ci, col) in columns.iter().enumerate() {
        if let Some(&first) = col.first() {
            col_top_comp.insert(ci, first);
        }
        if let Some(&last) = col.last() {
            col_bot_comp.insert(ci, last);
        }
    }

    for (net_idx, net) in scope.nets.iter().enumerate() {
        if net.pins.is_empty() {
            routed_nets.push(RoutedNet {
                net_idx,
                segments: Vec::new(),
                junctions: Vec::new(),
                stubs: Vec::new(),
                rail_bar: None,
                label_pos: None,
                bounds: None,
            });
            continue;
        }

        let pin_infos: Vec<(usize, Pos2, PinSide)> = net
            .pins
            .iter()
            .filter_map(|&(ci, pi)| {
                placed_components
                    .get(ci)
                    .and_then(|pc| pc.pins.get(pi))
                    .map(|pp| (ci, pp.pos, pp.side))
            })
            .collect();

        match net.kind {
            NetKind::Ground => {
                let rail_y = ground_rail_base_y + (ground_track as f32) * 26.0_f32;
                ground_track += 1;
                let mut segments = Vec::new();
                let mut junctions = Vec::new();
                let mut stubs = Vec::new();
                for &(ci, pos, side) in &pin_infos {
                    let is_bottom_row = col_bot_comp.get(&comp_col[ci]) == Some(&ci);
                    if is_bottom_row && side != PinSide::Top {
                        let drop_x = match side {
                            PinSide::Left => pos.x - 14.0_f32,
                            PinSide::Right => pos.x + 14.0_f32,
                            _ => pos.x,
                        };
                        if (drop_x - pos.x).abs() > 0.5_f32 {
                            segments.push([pos, Pos2::new(drop_x, pos.y)]);
                        }
                        let foot = Pos2::new(drop_x, rail_y);
                        segments.push([Pos2::new(drop_x, pos.y), foot]);
                        junctions.push(foot);
                    } else {
                        let start = match side {
                            PinSide::Left => {
                                let elbow = Pos2::new(pos.x - 12.0_f32, pos.y);
                                segments.push([pos, elbow]);
                                elbow
                            }
                            PinSide::Right => {
                                let elbow = Pos2::new(pos.x + 12.0_f32, pos.y);
                                segments.push([pos, elbow]);
                                elbow
                            }
                            _ => pos,
                        };
                        let end = Pos2::new(start.x, start.y + 18.0_f32);
                        stubs.push(RailStub {
                            pin_pos: start,
                            end_pos: end,
                            kind: RailStubKind::GroundSymbol,
                        });
                    }
                }
                routed_nets.push(RoutedNet {
                    net_idx,
                    segments,
                    junctions,
                    stubs,
                    rail_bar: Some([Pos2::new(rail_left, rail_y), Pos2::new(rail_right, rail_y)]),
                    label_pos: Some(Pos2::new(rail_left + 12.0_f32, rail_y)),
                    bounds: None,
                });
            }
            NetKind::Supply => {
                let rail_y = 48.0_f32 + (supply_track as f32) * supply_rail_spacing;
                supply_track += 1;
                let mut segments = Vec::new();
                let mut junctions = Vec::new();
                let mut stubs = Vec::new();
                for &(ci, pos, side) in &pin_infos {
                    let is_top_row = col_top_comp.get(&comp_col[ci]) == Some(&ci);
                    if is_top_row && side != PinSide::Bottom {
                        let tap_x = match side {
                            PinSide::Left => pos.x - 14.0_f32,
                            PinSide::Right => pos.x + 14.0_f32,
                            _ => pos.x,
                        };
                        if (tap_x - pos.x).abs() > 0.5_f32 {
                            segments.push([pos, Pos2::new(tap_x, pos.y)]);
                        }
                        let head = Pos2::new(tap_x, rail_y);
                        segments.push([Pos2::new(tap_x, pos.y), head]);
                        junctions.push(head);
                    } else {
                        let start = match side {
                            PinSide::Left => {
                                let elbow = Pos2::new(pos.x - 12.0_f32, pos.y);
                                segments.push([pos, elbow]);
                                elbow
                            }
                            PinSide::Right => {
                                let elbow = Pos2::new(pos.x + 12.0_f32, pos.y);
                                segments.push([pos, elbow]);
                                elbow
                            }
                            _ => pos,
                        };
                        let end = Pos2::new(start.x, start.y - 18.0_f32);
                        stubs.push(RailStub {
                            pin_pos: start,
                            end_pos: end,
                            kind: RailStubKind::SupplyTag,
                        });
                    }
                }
                routed_nets.push(RoutedNet {
                    net_idx,
                    segments,
                    junctions,
                    stubs,
                    rail_bar: Some([Pos2::new(rail_left, rail_y), Pos2::new(rail_right, rail_y)]),
                    label_pos: Some(Pos2::new(rail_left + 12.0_f32, rail_y)),
                    bounds: None,
                });
            }
            NetKind::Signal | NetKind::InputRail | NetKind::OutputRail => {
                let channel_slot = signal_channel;
                signal_channel += 1;
                let routed = route_signal_net(net_idx, &pin_infos, channel_slot);
                routed_nets.push(routed);
            }
        }
    }

    // 7. Compute K-transformer magnetic coupling arcs between coupled inductors.
    let mut placed_couplings = Vec::new();
    for (ki, k) in scope.couplings.iter().enumerate() {
        for pair in k.comp_indices.windows(2) {
            let a = pair[0];
            let b = pair[1];
            let (Some(pa), Some(pb)) = (placed_components.get(a), placed_components.get(b)) else {
                continue;
            };
            let ca = pa.rect.center();
            let cb = pb.rect.center();
            let mid = Pos2::new((ca.x + cb.x) * 0.5_f32, (ca.y + cb.y) * 0.5_f32);
            let delta = cb - ca;
            let dist = delta.length().max(1.0_f32);
            let perp = Vec2::new(-delta.y / dist, delta.x / dist);
            // Bow upward (negative y) cleanly above the coils.
            let bow_dir = if perp.y <= 0.0 { perp } else { -perp };
            let bow = (dist * 0.28_f32).clamp(26.0_f32, 64.0_f32);
            let from_pos = Pos2::new(ca.x, pa.rect.top() + 8.0_f32);
            let to_pos = Pos2::new(cb.x, pb.rect.top() + 8.0_f32);
            let control_pos = mid + bow_dir * bow;
            let badge_pos = Pos2::new(
                (from_pos.x + 2.0_f32 * control_pos.x + to_pos.x) * 0.25_f32,
                (from_pos.y + 2.0_f32 * control_pos.y + to_pos.y) * 0.25_f32 - 12.0_f32,
            );
            let mut dot_positions = Vec::new();
            if let Some(p0) = pa.pins.first() {
                dot_positions.push(p0.pos + Vec2::new(6.0_f32, -8.0_f32));
            }
            if let Some(p0) = pb.pins.first() {
                dot_positions.push(p0.pos + Vec2::new(6.0_f32, -8.0_f32));
            }
            let mut k_bounds = Rect::from_two_pos(from_pos, to_pos);
            k_bounds.min.x = k_bounds.min.x.min(control_pos.x).min(badge_pos.x);
            k_bounds.min.y = k_bounds.min.y.min(control_pos.y).min(badge_pos.y);
            k_bounds.max.x = k_bounds.max.x.max(control_pos.x).max(badge_pos.x);
            k_bounds.max.y = k_bounds.max.y.max(control_pos.y).max(badge_pos.y);
            for &dp in &dot_positions {
                k_bounds.min.x = k_bounds.min.x.min(dp.x);
                k_bounds.min.y = k_bounds.min.y.min(dp.y);
                k_bounds.max.x = k_bounds.max.x.max(dp.x);
                k_bounds.max.y = k_bounds.max.y.max(dp.y);
            }
            placed_couplings.push(PlacedCoupling {
                coupling_idx: ki,
                from_pos,
                to_pos,
                control_pos,
                badge_pos,
                dot_positions,
                bounds: k_bounds,
            });
        }
    }

    // 7b. Nudge signal net labels clear of component bodies, refdes/value text,
    //     coupling badges, rail tags, and previously placed net pills.
    resolve_signal_net_label_positions(
        scope,
        &placed_components,
        &placed_couplings,
        &mut routed_nets,
    );

    // 7c. Precompute tight world-space bounding boxes for per-frame frustum culling & hit testing.
    for rn in &mut routed_nets {
        let mut b: Option<Rect> = None;
        if let Some([a, c]) = rn.rail_bar {
            extend_bounds(&mut b, a);
            extend_bounds(&mut b, c);
        }
        for &[a, c] in &rn.segments {
            extend_bounds(&mut b, a);
            extend_bounds(&mut b, c);
        }
        for stub in &rn.stubs {
            extend_bounds(&mut b, stub.pin_pos);
            extend_bounds(&mut b, stub.end_pos);
        }
        for &j in &rn.junctions {
            extend_bounds(&mut b, j);
        }
        if let Some(lp) = rn.label_pos {
            extend_bounds(&mut b, lp);
        }
        rn.bounds = b;
    }

    // 8. Compute enclosing world bounds.
    let mut min_x = rail_left - 24.0_f32;
    let mut max_x = rail_right + 24.0_f32;
    let mut min_y = 20.0_f32;
    let mut max_y = if ground_nets.is_empty() {
        max_bottom_y + 44.0_f32
    } else {
        ground_rail_base_y + (ground_nets.len() as f32) * 26.0_f32 + 28.0_f32
    };

    for pc in &placed_components {
        min_x = min_x.min(pc.rect.left() - 36.0_f32);
        max_x = max_x.max(pc.rect.right() + 36.0_f32);
        min_y = min_y.min(pc.rect.top() - 36.0_f32);
        max_y = max_y.max(pc.rect.bottom() + 40.0_f32);
    }
    for rn in &routed_nets {
        for seg in &rn.segments {
            for pt in seg {
                min_x = min_x.min(pt.x - 24.0_f32);
                max_x = max_x.max(pt.x + 24.0_f32);
                min_y = min_y.min(pt.y - 24.0_f32);
                max_y = max_y.max(pt.y + 24.0_f32);
            }
        }
        for stub in &rn.stubs {
            min_x = min_x.min(stub.end_pos.x - 24.0_f32);
            max_x = max_x.max(stub.end_pos.x + 24.0_f32);
            min_y = min_y.min(stub.end_pos.y - 24.0_f32);
            max_y = max_y.max(stub.end_pos.y + 20.0_f32);
        }
        if let Some(lp) = rn.label_pos {
            let pill_sz = scope
                .nets
                .get(rn.net_idx)
                .map(|n| estimated_net_pill_world_size(&n.name))
                .unwrap_or(Vec2::new(48.0_f32, 26.0_f32));
            min_x = min_x.min(lp.x - pill_sz.x * 0.5_f32 - 12.0_f32);
            max_x = max_x.max(lp.x + pill_sz.x * 0.5_f32 + 12.0_f32);
            min_y = min_y.min(lp.y - pill_sz.y * 0.5_f32 - 12.0_f32);
            max_y = max_y.max(lp.y + pill_sz.y * 0.5_f32 + 12.0_f32);
        }
    }
    for kc in &placed_couplings {
        min_y = min_y.min(kc.badge_pos.y - 24.0_f32);
    }

    CircuitLayout {
        components: placed_components,
        nets: routed_nets,
        couplings: placed_couplings,
        bounds: Rect::from_min_max(Pos2::new(min_x, min_y), Pos2::new(max_x, max_y)),
    }
}

fn choose_orientation(comp: &SpiceComponent, nets: &[SpiceNet]) -> CompOrientation {
    match comp.kind {
        ComponentKind::VoltageSource(_) | ComponentKind::CurrentSource(_) => {
            CompOrientation::Vertical
        }
        ComponentKind::Resistor
        | ComponentKind::Capacitor
        | ComponentKind::Inductor
        | ComponentKind::Diode => {
            if comp.pins.len() == 2 {
                let k0 = nets.get(comp.pins[0].net_idx).map(|n| n.kind);
                let k1 = nets.get(comp.pins[1].net_idx).map(|n| n.kind);
                let is_shunt_rail = matches!(
                    (k0, k1),
                    (Some(NetKind::Ground), _)
                        | (_, Some(NetKind::Ground))
                        | (Some(NetKind::Supply), _)
                        | (_, Some(NetKind::Supply))
                );
                if is_shunt_rail {
                    return CompOrientation::Vertical;
                }
            }
            CompOrientation::Horizontal
        }
        _ => CompOrientation::Horizontal,
    }
}

fn component_box_size(
    comp: &SpiceComponent,
    orientation: CompOrientation,
    nets: &[SpiceNet],
) -> Vec2 {
    match comp.kind {
        ComponentKind::Subcircuit => {
            let mut side_pins = 0usize;
            for p in &comp.pins {
                let kind = nets.get(p.net_idx).map(|n| n.kind);
                if !matches!(kind, Some(NetKind::Ground | NetKind::Supply)) {
                    side_pins += 1;
                }
            }
            let per_side = side_pins.div_ceil(2).max(2);
            Vec2::new(148.0_f32, 46.0_f32 + (per_side as f32) * 22.0_f32)
        }
        ComponentKind::Bjt { .. } | ComponentKind::Mosfet { .. } | ComponentKind::Jfet { .. } => {
            Vec2::new(112.0_f32, 86.0_f32)
        }
        ComponentKind::ControlledVoltage { .. }
        | ComponentKind::ControlledCurrent { .. }
        | ComponentKind::Switch { .. } => Vec2::new(124.0_f32, 80.0_f32),
        ComponentKind::VoltageSource(_) | ComponentKind::CurrentSource(_) => {
            Vec2::new(98.0_f32, 92.0_f32)
        }
        _ => match orientation {
            CompOrientation::Horizontal => Vec2::new(116.0_f32, 62.0_f32),
            CompOrientation::Vertical => Vec2::new(94.0_f32, 96.0_f32),
        },
    }
}

fn compute_component_pins(
    comp: &SpiceComponent,
    rect: Rect,
    orientation: CompOrientation,
    nets: &[SpiceNet],
) -> Vec<PlacedPin> {
    let mut out = Vec::with_capacity(comp.pins.len());
    match comp.kind {
        ComponentKind::VoltageSource(_)
        | ComponentKind::CurrentSource(_)
        | ComponentKind::Resistor
        | ComponentKind::Capacitor
        | ComponentKind::Inductor
        | ComponentKind::Diode => {
            if comp.pins.len() >= 2 {
                if orientation == CompOrientation::Vertical {
                    // Put Ground on bottom or Supply on top when applicable.
                    let k0 = nets.get(comp.pins[0].net_idx).map(|n| n.kind);
                    let k1 = nets.get(comp.pins[1].net_idx).map(|n| n.kind);
                    let flip = matches!(k0, Some(NetKind::Ground))
                        || matches!(k1, Some(NetKind::Supply)) && !matches!(k0, Some(NetKind::Supply));
                    let (p0_pos, p0_side, p1_pos, p1_side) = if flip {
                        (
                            Pos2::new(rect.center().x, rect.bottom()),
                            PinSide::Bottom,
                            Pos2::new(rect.center().x, rect.top()),
                            PinSide::Top,
                        )
                    } else {
                        (
                            Pos2::new(rect.center().x, rect.top()),
                            PinSide::Top,
                            Pos2::new(rect.center().x, rect.bottom()),
                            PinSide::Bottom,
                        )
                    };
                    out.push(PlacedPin {
                        pin_idx: 0,
                        net_idx: comp.pins[0].net_idx,
                        pos: p0_pos,
                        side: p0_side,
                    });
                    out.push(PlacedPin {
                        pin_idx: 1,
                        net_idx: comp.pins[1].net_idx,
                        pos: p1_pos,
                        side: p1_side,
                    });
                } else {
                    out.push(PlacedPin {
                        pin_idx: 0,
                        net_idx: comp.pins[0].net_idx,
                        pos: Pos2::new(rect.left(), rect.center().y),
                        side: PinSide::Left,
                    });
                    out.push(PlacedPin {
                        pin_idx: 1,
                        net_idx: comp.pins[1].net_idx,
                        pos: Pos2::new(rect.right(), rect.center().y),
                        side: PinSide::Right,
                    });
                }
            }
        }
        ComponentKind::Bjt { .. } | ComponentKind::Mosfet { .. } | ComponentKind::Jfet { .. } => {
            // Pin 0 = C/D (top-right), Pin 1 = B/G (left), Pin 2 = E/S (bottom-right), Pin 3 = B/S (right-center)
            if let Some(p0) = comp.pins.first() {
                out.push(PlacedPin {
                    pin_idx: 0,
                    net_idx: p0.net_idx,
                    pos: Pos2::new(rect.right() - 22.0_f32, rect.top()),
                    side: PinSide::Top,
                });
            }
            if let Some(p1) = comp.pins.get(1) {
                out.push(PlacedPin {
                    pin_idx: 1,
                    net_idx: p1.net_idx,
                    pos: Pos2::new(rect.left(), rect.center().y),
                    side: PinSide::Left,
                });
            }
            if let Some(p2) = comp.pins.get(2) {
                out.push(PlacedPin {
                    pin_idx: 2,
                    net_idx: p2.net_idx,
                    pos: Pos2::new(rect.right() - 22.0_f32, rect.bottom()),
                    side: PinSide::Bottom,
                });
            }
            if let Some(p3) = comp.pins.get(3) {
                out.push(PlacedPin {
                    pin_idx: 3,
                    net_idx: p3.net_idx,
                    pos: Pos2::new(rect.right(), rect.center().y),
                    side: PinSide::Right,
                });
            }
        }
        ComponentKind::ControlledVoltage { .. }
        | ComponentKind::ControlledCurrent { .. }
        | ComponentKind::Switch { .. } => {
            if comp.pins.len() >= 4 {
                // Output pins on right, control pins on left
                out.push(PlacedPin {
                    pin_idx: 0,
                    net_idx: comp.pins[0].net_idx,
                    pos: Pos2::new(rect.right(), rect.top() + rect.height() * 0.28_f32),
                    side: PinSide::Right,
                });
                out.push(PlacedPin {
                    pin_idx: 1,
                    net_idx: comp.pins[1].net_idx,
                    pos: Pos2::new(rect.right(), rect.top() + rect.height() * 0.72_f32),
                    side: PinSide::Right,
                });
                out.push(PlacedPin {
                    pin_idx: 2,
                    net_idx: comp.pins[2].net_idx,
                    pos: Pos2::new(rect.left(), rect.top() + rect.height() * 0.28_f32),
                    side: PinSide::Left,
                });
                out.push(PlacedPin {
                    pin_idx: 3,
                    net_idx: comp.pins[3].net_idx,
                    pos: Pos2::new(rect.left(), rect.top() + rect.height() * 0.72_f32),
                    side: PinSide::Left,
                });
            } else if comp.pins.len() >= 2 {
                out.push(PlacedPin {
                    pin_idx: 0,
                    net_idx: comp.pins[0].net_idx,
                    pos: Pos2::new(rect.left(), rect.center().y),
                    side: PinSide::Left,
                });
                out.push(PlacedPin {
                    pin_idx: 1,
                    net_idx: comp.pins[1].net_idx,
                    pos: Pos2::new(rect.right(), rect.center().y),
                    side: PinSide::Right,
                });
            }
        }
        ComponentKind::Subcircuit => {
            let mut top_idx = Vec::new();
            let mut bot_idx = Vec::new();
            let mut sig_idx = Vec::new();
            for (pi, pin) in comp.pins.iter().enumerate() {
                match nets.get(pin.net_idx).map(|n| n.kind) {
                    Some(NetKind::Supply) => top_idx.push(pi),
                    Some(NetKind::Ground) => bot_idx.push(pi),
                    _ => sig_idx.push(pi),
                }
            }
            let left_count = sig_idx.len().div_ceil(2);
            let left_pins = &sig_idx[..left_count.min(sig_idx.len())];
            let right_pins = &sig_idx[left_count.min(sig_idx.len())..];

            let mut map: HashMap<usize, PlacedPin> = HashMap::new();
            for (k, &pi) in top_idx.iter().enumerate() {
                let frac = (k as f32 + 1.0_f32) / (top_idx.len() as f32 + 1.0_f32);
                map.insert(
                    pi,
                    PlacedPin {
                        pin_idx: pi,
                        net_idx: comp.pins[pi].net_idx,
                        pos: Pos2::new(rect.left() + rect.width() * frac, rect.top()),
                        side: PinSide::Top,
                    },
                );
            }
            for (k, &pi) in bot_idx.iter().enumerate() {
                let frac = (k as f32 + 1.0_f32) / (bot_idx.len() as f32 + 1.0_f32);
                map.insert(
                    pi,
                    PlacedPin {
                        pin_idx: pi,
                        net_idx: comp.pins[pi].net_idx,
                        pos: Pos2::new(rect.left() + rect.width() * frac, rect.bottom()),
                        side: PinSide::Bottom,
                    },
                );
            }
            let body_top = rect.top() + 26.0_f32;
            let body_h = (rect.height() - 34.0_f32).max(20.0_f32);
            for (k, &pi) in left_pins.iter().enumerate() {
                let frac = (k as f32 + 0.5_f32) / (left_pins.len().max(1) as f32);
                map.insert(
                    pi,
                    PlacedPin {
                        pin_idx: pi,
                        net_idx: comp.pins[pi].net_idx,
                        pos: Pos2::new(rect.left(), body_top + body_h * frac),
                        side: PinSide::Left,
                    },
                );
            }
            for (k, &pi) in right_pins.iter().enumerate() {
                let frac = (k as f32 + 0.5_f32) / (right_pins.len().max(1) as f32);
                map.insert(
                    pi,
                    PlacedPin {
                        pin_idx: pi,
                        net_idx: comp.pins[pi].net_idx,
                        pos: Pos2::new(rect.right(), body_top + body_h * frac),
                        side: PinSide::Right,
                    },
                );
            }
            for pi in 0..comp.pins.len() {
                if let Some(pp) = map.remove(&pi) {
                    out.push(pp);
                }
            }
        }
    }
    out
}

fn pin_lead_out(pos: Pos2, side: PinSide, len: f32) -> Pos2 {
    match side {
        PinSide::Left => Pos2::new(pos.x - len, pos.y),
        PinSide::Right => Pos2::new(pos.x + len, pos.y),
        PinSide::Top => Pos2::new(pos.x, pos.y - len),
        PinSide::Bottom => Pos2::new(pos.x, pos.y + len),
    }
}

fn route_signal_net(
    net_idx: usize,
    pins: &[(usize, Pos2, PinSide)],
    channel_slot: usize,
) -> RoutedNet {
    if pins.is_empty() {
        return RoutedNet {
            net_idx,
            segments: Vec::new(),
            junctions: Vec::new(),
            stubs: Vec::new(),
            rail_bar: None,
            label_pos: None,
            bounds: None,
        };
    }
    if pins.len() == 1 {
        let (_, pos, side) = pins[0];
        let tip = pin_lead_out(pos, side, 20.0_f32);
        return RoutedNet {
            net_idx,
            segments: vec![[pos, tip]],
            junctions: Vec::new(),
            stubs: Vec::new(),
            rail_bar: None,
            label_pos: Some(tip),
            bounds: None,
        };
    }

    let channel_nudge = ((channel_slot % 7) as f32 - 3.0_f32) * 8.0_f32;
    let lead_len = 14.0_f32;

    if pins.len() == 2 {
        let (_, p0, s0) = pins[0];
        let (_, p1, s1) = pins[1];
        let a = pin_lead_out(p0, s0, lead_len);
        let b = pin_lead_out(p1, s1, lead_len);
        let mut segments = vec![[p0, a], [p1, b]];

        if (a.y - b.y).abs() < 2.0_f32 {
            segments.push([a, b]);
            let label = Pos2::new((a.x + b.x) * 0.5_f32, a.y - 9.0_f32);
            return RoutedNet {
                net_idx,
                segments,
                junctions: Vec::new(),
                stubs: Vec::new(),
                rail_bar: None,
                label_pos: Some(label),
                bounds: None,
            };
        }

        let mid_x = (a.x + b.x) * 0.5_f32 + channel_nudge;
        let c0 = Pos2::new(mid_x, a.y);
        let c1 = Pos2::new(mid_x, b.y);
        segments.push([a, c0]);
        segments.push([c0, c1]);
        segments.push([c1, b]);
        let label = Pos2::new(mid_x, (a.y + b.y) * 0.5_f32);
        return RoutedNet {
            net_idx,
            segments,
            junctions: Vec::new(),
            stubs: Vec::new(),
            rail_bar: None,
            label_pos: Some(label),
            bounds: None,
        };
    }

    // 3+ pin signal net: compute clean vertical trunk channel + orthogonal branches + junction dots.
    let mut leads: Vec<Pos2> = Vec::with_capacity(pins.len());
    let mut segments = Vec::new();
    let mut sum_x = 0.0_f32;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for &(_, pos, side) in pins {
        let lead = pin_lead_out(pos, side, lead_len);
        segments.push([pos, lead]);
        sum_x += lead.x;
        min_y = min_y.min(lead.y);
        max_y = max_y.max(lead.y);
        leads.push(lead);
    }

    let trunk_x = sum_x / (leads.len() as f32) + channel_nudge;
    if (max_y - min_y).abs() < 2.0_f32 {
        let min_x = leads.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
        let max_x = leads.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
        let y = min_y;
        segments.push([Pos2::new(min_x, y), Pos2::new(max_x, y)]);
        let junctions: Vec<Pos2> = leads
            .iter()
            .copied()
            .filter(|p| (p.x - min_x).abs() > 2.0_f32 && (p.x - max_x).abs() > 2.0_f32)
            .collect();
        return RoutedNet {
            net_idx,
            segments,
            junctions,
            stubs: Vec::new(),
            rail_bar: None,
            label_pos: Some(Pos2::new((min_x + max_x) * 0.5_f32, y - 9.0_f32)),
            bounds: None,
        };
    }

    segments.push([Pos2::new(trunk_x, min_y), Pos2::new(trunk_x, max_y)]);
    let mut junctions = Vec::new();
    for lead in &leads {
        let tap = Pos2::new(trunk_x, lead.y);
        segments.push([*lead, tap]);
        if (lead.y - min_y).abs() > 1.5_f32 && (lead.y - max_y).abs() > 1.5_f32 {
            junctions.push(tap);
        }
    }
    // Also add junction dots if multiple pins share the exact same y endpoint on the trunk.
    for endpoint_y in [min_y, max_y] {
        let count = leads
            .iter()
            .filter(|p| (p.y - endpoint_y).abs() <= 1.5_f32)
            .count();
        if count >= 2 {
            junctions.push(Pos2::new(trunk_x, endpoint_y));
        }
    }

    RoutedNet {
        net_idx,
        segments,
        junctions,
        stubs: Vec::new(),
        rail_bar: None,
        label_pos: Some(Pos2::new(trunk_x, (min_y + max_y) * 0.5_f32)),
        bounds: None,
    }
}

fn estimated_net_pill_world_size(name: &str) -> Vec2 {
    let chars = name.chars().count().clamp(1, 18) as f32;
    Vec2::new(chars * 8.0_f32 + 20.0_f32, 26.0_f32)
}

fn rect_overlap_area(a: Rect, b: Rect) -> f32 {
    let inter = a.intersect(b);
    if inter.is_positive() {
        inter.width() * inter.height()
    } else {
        0.0_f32
    }
}

fn rect_clearance(a: Rect, b: Rect) -> f32 {
    let dx = (a.left() - b.right()).max(b.left() - a.right()).max(0.0_f32);
    let dy = (a.top() - b.bottom()).max(b.top() - a.bottom()).max(0.0_f32);
    dx.hypot(dy)
}

const MAX_EXHAUSTIVE_LABEL_COMPONENTS: usize = 512;
const MAX_EXHAUSTIVE_LABEL_OBSTACLES: usize = 256;

fn resolve_signal_net_label_positions(
    scope: &SpiceScope,
    placed_components: &[PlacedComponent],
    placed_couplings: &[PlacedCoupling],
    routed_nets: &mut [RoutedNet],
) {
    if placed_components.len() > MAX_EXHAUSTIVE_LABEL_COMPONENTS {
        return;
    }
    let mut obstacles: Vec<Rect> = Vec::with_capacity(placed_components.len() * 3 + placed_couplings.len() + 8);
    let mut comp_centers: Vec<Pos2> = Vec::with_capacity(placed_components.len());

    // Keep-out regions for every component body + its refdes (top) and value/model (bottom) labels.
    for pc in placed_components {
        comp_centers.push(pc.rect.center());
        obstacles.push(pc.rect.expand2(Vec2::new(8.0_f32, 6.0_f32)));

        if let Some(comp) = scope.components.get(pc.comp_idx) {
            if comp.kind != ComponentKind::Subcircuit {
                let cx = pc.rect.center().x;
                let ref_chars = comp.refdes.chars().count().clamp(1, 18) as f32;
                let ref_w = (ref_chars * 8.4_f32 + 12.0_f32).max(pc.rect.width() * 0.65_f32);
                obstacles.push(Rect::from_min_max(
                    Pos2::new(cx - ref_w * 0.5_f32, pc.rect.top() - 28.0_f32),
                    Pos2::new(cx + ref_w * 0.5_f32, pc.rect.top() + 2.0_f32),
                ));

                if !comp.value.is_empty() {
                    let val_chars = comp.value.chars().count().clamp(1, 18) as f32;
                    let val_w = (val_chars * 7.8_f32 + 16.0_f32).max(pc.rect.width() * 0.65_f32);
                    obstacles.push(Rect::from_min_max(
                        Pos2::new(cx - val_w * 0.5_f32, pc.rect.bottom() - 2.0_f32),
                        Pos2::new(cx + val_w * 0.5_f32, pc.rect.bottom() + 28.0_f32),
                    ));
                }
            }
        }
    }

    // Keep-out regions for K-transformer coupling badges.
    for kc in placed_couplings {
        let badge_sz = scope
            .couplings
            .get(kc.coupling_idx)
            .map(|k| estimated_net_pill_world_size(&k.badge_label))
            .unwrap_or(Vec2::new(92.0_f32, 26.0_f32));
        obstacles.push(Rect::from_center_size(kc.badge_pos, badge_sz));
    }

    // Keep-out regions for bus rail pills and local ground/supply stubs.
    for rn in routed_nets.iter() {
        let net_name = scope
            .nets
            .get(rn.net_idx)
            .map(|n| n.name.as_str())
            .unwrap_or("");
        if rn.rail_bar.is_some() {
            if let Some(lp) = rn.label_pos {
                let tag_sz = estimated_net_pill_world_size(&format!("⏚ {net_name}"));
                obstacles.push(Rect::from_center_size(lp, tag_sz));
            }
        }
        for stub in &rn.stubs {
            match stub.kind {
                RailStubKind::GroundSymbol => {
                    obstacles.push(Rect::from_min_max(
                        Pos2::new(stub.end_pos.x - 14.0_f32, stub.pin_pos.y.min(stub.end_pos.y)),
                        Pos2::new(stub.end_pos.x + 14.0_f32, stub.end_pos.y + 16.0_f32),
                    ));
                }
                RailStubKind::SupplyTag => {
                    let tag_sz = estimated_net_pill_world_size(net_name);
                    obstacles.push(Rect::from_center_size(
                        Pos2::new(stub.end_pos.x, stub.end_pos.y - 12.0_f32),
                        tag_sz,
                    ));
                }
            }
        }
    }

    if obstacles.len() > MAX_EXHAUSTIVE_LABEL_OBSTACLES {
        return;
    }

    // Place named signal nets first so they claim the cleanest open wire spans,
    // followed by anonymous nets (e.g. N001) so selected/hovered nets stay clear too.
    let mut order: Vec<usize> = routed_nets
        .iter()
        .enumerate()
        .filter(|(_, rn)| rn.rail_bar.is_none() && rn.label_pos.is_some())
        .map(|(idx, _)| idx)
        .collect();
    order.sort_by_key(|&ri| {
        let is_anon = scope
            .nets
            .get(routed_nets[ri].net_idx)
            .is_some_and(|n| looks_anonymous_net(&n.name));
        (is_anon, ri)
    });

    let mut placed_pill_rects: Vec<Rect> = Vec::with_capacity(order.len());
    const COMPASS: [(f32, f32); 8] = [
        (1.0, 0.0),
        (-1.0, 0.0),
        (0.0, -1.0),
        (0.0, 1.0),
        (0.707, -0.707),
        (-0.707, -0.707),
        (0.707, 0.707),
        (-0.707, 0.707),
    ];

    for ri in order {
        let Some(anchor) = routed_nets[ri].label_pos else {
            continue;
        };
        let net_name = scope
            .nets
            .get(routed_nets[ri].net_idx)
            .map(|n| n.name.as_str())
            .unwrap_or("");
        let pill_size = estimated_net_pill_world_size(net_name);

        let mut candidates: Vec<(Pos2, f32)> = Vec::with_capacity(64);
        candidates.push((anchor, 0.0_f32));

        // Sample points along each routed segment of this net (skipping tiny pin stubs).
        for &[a, b] in &routed_nets[ri].segments {
            let len = a.distance(b);
            if len < 14.0_f32 {
                continue;
            }
            let steps = (((len - 16.0_f32).max(0.0_f32) / 42.0_f32).ceil() as usize).clamp(1, 11);
            let is_horiz = (a.y - b.y).abs() <= 1.0_f32;
            let is_vert = (a.x - b.x).abs() <= 1.0_f32;
            for si in 0..steps {
                let t = if steps == 1 {
                    0.5_f32
                } else {
                    0.14_f32 + 0.72_f32 * (si as f32 / (steps - 1) as f32)
                };
                let pt = Pos2::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t);
                if is_horiz {
                    candidates.push((Pos2::new(pt.x, pt.y - 13.0_f32), 1.5_f32));
                    candidates.push((Pos2::new(pt.x, pt.y + 13.0_f32), 2.5_f32));
                    candidates.push((pt, 4.5_f32));
                } else if is_vert {
                    candidates.push((pt, 1.0_f32));
                    candidates.push((Pos2::new(pt.x + pill_size.x * 0.5_f32 + 7.0_f32, pt.y), 3.0_f32));
                    candidates.push((Pos2::new(pt.x - pill_size.x * 0.5_f32 - 7.0_f32, pt.y), 3.0_f32));
                } else {
                    candidates.push((pt, 2.0_f32));
                }
            }
        }

        // Direct escape candidates just outside any obstacle intersecting the default anchor.
        let anchor_rect = Rect::from_center_size(anchor, pill_size);
        let hw = pill_size.x * 0.5_f32 + 6.0_f32;
        let hh = pill_size.y * 0.5_f32 + 6.0_f32;
        for &obs in obstacles.iter().chain(placed_pill_rects.iter()) {
            if obs.intersects(anchor_rect) {
                candidates.push((Pos2::new(obs.right() + hw, anchor.y), 5.5_f32));
                candidates.push((Pos2::new(obs.left() - hw, anchor.y), 5.5_f32));
                candidates.push((Pos2::new(anchor.x, obs.top() - hh), 6.0_f32));
                candidates.push((Pos2::new(anchor.x, obs.bottom() + hh), 6.0_f32));
                candidates.push((Pos2::new(obs.right() + hw, obs.top() - hh), 7.5_f32));
                candidates.push((Pos2::new(obs.right() + hw, obs.bottom() + hh), 7.5_f32));
                candidates.push((Pos2::new(obs.left() - hw, obs.top() - hh), 7.5_f32));
                candidates.push((Pos2::new(obs.left() - hw, obs.bottom() + hh), 7.5_f32));
            }
        }

        // Radial fallback offsets around the anchor for dense neighborhoods.
        for radius in [26.0_f32, 46.0_f32, 68.0_f32, 96.0_f32] {
            for (ux, uy) in COMPASS {
                candidates.push((
                    Pos2::new(anchor.x + ux * radius * 1.35_f32, anchor.y + uy * radius),
                    9.0_f32,
                ));
            }
        }

        let mut best_pos = anchor;
        let mut best_score = f32::INFINITY;

        for (pos, base_penalty) in candidates {
            let cand_rect = Rect::from_center_size(pos, pill_size);

            let mut comp_overlap = 0.0_f32;
            let mut min_obs_clearance = f32::INFINITY;
            for &obs in &obstacles {
                let area = rect_overlap_area(cand_rect, obs);
                if area > 0.0_f32 {
                    comp_overlap += area;
                    min_obs_clearance = 0.0_f32;
                } else {
                    min_obs_clearance = min_obs_clearance.min(rect_clearance(cand_rect, obs));
                }
            }

            let mut pill_overlap = 0.0_f32;
            for &pr in &placed_pill_rects {
                pill_overlap += rect_overlap_area(cand_rect, pr);
            }

            let wire_dist = routed_nets[ri]
                .segments
                .iter()
                .map(|&[a, b]| dist_point_to_segment(pos, a, b))
                .fold(f32::INFINITY, f32::min);
            let wire_dist = if wire_dist.is_finite() { wire_dist } else { 0.0_f32 };
            let anchor_dist = pos.distance(anchor);

            let score = if comp_overlap > 0.0_f32 || pill_overlap > 0.0_f32 {
                1_000_000.0_f32
                    + comp_overlap * 40.0_f32
                    + pill_overlap * 25.0_f32
                    + wire_dist * 4.0_f32
                    + anchor_dist * 0.5_f32
            } else {
                let min_center_dist = comp_centers
                    .iter()
                    .map(|&c| pos.distance(c))
                    .fold(f32::INFINITY, f32::min);
                let center_penalty = if min_center_dist.is_finite() {
                    140.0_f32 / min_center_dist.max(24.0_f32)
                } else {
                    0.0_f32
                };
                let clearance_penalty = if min_obs_clearance < 10.0_f32 {
                    (10.0_f32 - min_obs_clearance) * 1.2_f32
                } else {
                    0.0_f32
                };
                let junction_penalty = if routed_nets[ri]
                    .junctions
                    .iter()
                    .any(|&j| cand_rect.expand(2.0_f32).contains(j))
                {
                    8.0_f32
                } else {
                    0.0_f32
                };
                base_penalty
                    + wire_dist * 2.5_f32
                    + anchor_dist * 0.16_f32
                    + clearance_penalty
                    + center_penalty
                    + junction_penalty
            };

            if score < best_score {
                best_score = score;
                best_pos = pos;
            }
        }

        routed_nets[ri].label_pos = Some(best_pos);
        placed_pill_rects.push(Rect::from_center_size(best_pos, pill_size));
    }
}

fn extend_bounds(bounds: &mut Option<Rect>, pt: Pos2) {
    if let Some(r) = bounds {
        r.min.x = r.min.x.min(pt.x);
        r.min.y = r.min.y.min(pt.y);
        r.max.x = r.max.x.max(pt.x);
        r.max.y = r.max.y.max(pt.y);
    } else {
        *bounds = Some(Rect::from_min_max(pt, pt));
    }
}

pub(super) fn dist_sq_point_to_segment(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let len_sq = ab.length_sq();
    if len_sq < 1e-6_f32 {
        return p.distance_sq(a);
    }
    let t = ((p - a).dot(ab) / len_sq).clamp(0.0_f32, 1.0_f32);
    let proj = a + ab * t;
    p.distance_sq(proj)
}

fn dist_point_to_segment(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    dist_sq_point_to_segment(p, a, b).sqrt()
}
