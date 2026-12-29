use super::model::{
    GraphLayout, GraphModel, GraphNode, LayoutDir, NodeShape, PieLayout, PieModel, PlacedCluster,
    PlacedEdge, PlacedNode, SeqLayout, SeqNote, SeqNotePlacement, SequenceModel, TaskStatus,
    TimelineLayout, TimelineModel, TimelineSectionBand,
};
use super::MIN_ZOOM;
use eframe::egui::{self, Pos2, Rect, Vec2};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Layered Sugiyama-style Layout Engine (with cycle breaking & grid fallback)
// ---------------------------------------------------------------------------

fn wrap_node_label(label: &str, max_chars: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for raw_line in label.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut current = String::new();
        for word in trimmed.split_whitespace() {
            let clean_word = if word.chars().count() > max_chars {
                let truncated: String = word.chars().take(max_chars.saturating_sub(1)).collect();
                format!("{truncated}…")
            } else {
                word.to_owned()
            };
            if current.is_empty() {
                current = clean_word;
            } else if current.chars().count() + 1 + clean_word.chars().count() <= max_chars {
                current.push(' ');
                current.push_str(&clean_word);
            } else {
                lines.push(current);
                current = clean_word;
                if lines.len() >= 3 {
                    break;
                }
            }
        }
        if !current.is_empty() && lines.len() < 4 {
            lines.push(current);
        }
        if lines.len() >= 4 {
            break;
        }
    }
    if lines.is_empty() {
        lines.push("•".into());
    }
    lines
}

fn measure_node(node: &GraphNode) -> (Vec2, Vec<String>) {
    let lines = wrap_node_label(&node.label, 20);
    let max_chars = lines.iter().map(|l| l.chars().count()).max().unwrap_or(1);
    let base_w = (max_chars as f32 * 7.8_f32 + 32.0_f32).clamp(96.0_f32, 224.0_f32);
    let base_h = (lines.len() as f32 * 16.5_f32 + 22.0_f32).clamp(40.0_f32, 98.0_f32);
    let size = match node.shape {
        NodeShape::Diamond => egui::vec2(
            (base_w * 1.28_f32).min(256.0_f32),
            (base_h * 1.46_f32).min(126.0_f32),
        ),
        NodeShape::Circle => {
            let d = base_w.max(base_h).clamp(56.0_f32, 120.0_f32);
            egui::vec2(d, d)
        }
        NodeShape::Stadium => egui::vec2(base_w + 18.0_f32, base_h),
        NodeShape::Box | NodeShape::Rounded => egui::vec2(base_w, base_h),
    };
    (size, lines)
}

pub(super) fn compute_graph_layout(model: &GraphModel, dir: LayoutDir) -> GraphLayout {
    let n = model.nodes.len();
    let mut node_sizes = Vec::with_capacity(n);
    let mut node_lines = Vec::with_capacity(n);
    for node in &model.nodes {
        let (sz, lines) = measure_node(node);
        node_sizes.push(sz);
        node_lines.push(lines);
    }

    // 1. Cycle breaking via deterministic DFS.
    let mut out_edges: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
    let mut in_deg = vec![0usize; n];
    for (ei, e) in model.edges.iter().enumerate() {
        if e.from < n && e.to < n {
            out_edges[e.from].push((e.to, ei));
            in_deg[e.to] += 1;
        }
    }
    let mut back_edge = vec![false; model.edges.len()];
    let mut color = vec![0u8; n]; // 0 = unvisited, 1 = visiting, 2 = done
    let mut roots: Vec<usize> = (0..n).filter(|&i| in_deg[i] == 0).collect();
    for (i, &deg) in in_deg.iter().enumerate() {
        if deg > 0 {
            roots.push(i);
        }
    }
    for start in roots {
        if color[start] != 0 {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        color[start] = 1;
        while let Some((u, next_idx)) = stack.pop() {
            if next_idx < out_edges[u].len() {
                stack.push((u, next_idx + 1));
                let (v, ei) = out_edges[u][next_idx];
                if u == v || color[v] == 1 {
                    back_edge[ei] = true;
                } else if color[v] == 0 {
                    color[v] = 1;
                    stack.push((v, 0));
                }
            } else {
                color[u] = 2;
            }
        }
    }

    // 2. Topological longest-path rank assignment (with clean grid fallback for edgeless clouds).
    let dag_edges: Vec<(usize, usize)> = model
        .edges
        .iter()
        .enumerate()
        .filter(|(ei, e)| !back_edge[*ei] && e.from != e.to && e.from < n && e.to < n)
        .map(|(_, e)| (e.from, e.to))
        .collect();

    let mut ranks: Vec<Vec<usize>>;
    if dag_edges.is_empty() && n > 4 {
        // Balanced grid fallback for edgeless node sets.
        let cols = (n as f32).sqrt().ceil().max(1.0_f32) as usize;
        let rows = n.div_ceil(cols);
        ranks = vec![Vec::new(); rows];
        for i in 0..n {
            ranks[i / cols].push(i);
        }
    } else {
        let mut dag_out: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut dag_in = vec![0usize; n];
        for &(u, v) in &dag_edges {
            dag_out[u].push(v);
            dag_in[v] += 1;
        }
        let mut queue: std::collections::VecDeque<usize> = (0..n).filter(|&i| dag_in[i] == 0).collect();
        let mut node_rank = vec![0usize; n];
        while let Some(u) = queue.pop_front() {
            for &v in &dag_out[u] {
                node_rank[v] = node_rank[v].max(node_rank[u] + 1);
                dag_in[v] = dag_in[v].saturating_sub(1);
                if dag_in[v] == 0 {
                    queue.push_back(v);
                }
            }
        }
        let max_rank = node_rank.iter().copied().max().unwrap_or(0);
        ranks = vec![Vec::new(); max_rank + 1];
        for (i, &r) in node_rank.iter().enumerate() {
            ranks[r].push(i);
        }

        // Initial sort inside each rank groups cluster members together cleanly.
        for layer in &mut ranks {
            layer.sort_by_key(|&u| (model.nodes[u].cluster.unwrap_or(usize::MAX), u));
        }

        // 3. Barycenter crossing minimization (4 forward + backward sweeps).
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
        for &(u, v) in &dag_edges {
            succs[u].push(v);
            preds[v].push(u);
        }
        let mut pos_in_rank = vec![0usize; n];
        for _sweep in 0..4 {
            for layer in &ranks {
                for (p, &u) in layer.iter().enumerate() {
                    pos_in_rank[u] = p;
                }
            }
            // Forward pass
            for (r, rank_nodes) in ranks.iter_mut().enumerate().skip(1) {
                let mut scored: Vec<(usize, f32, usize)> = rank_nodes
                    .iter()
                    .enumerate()
                    .map(|(cur_p, &u)| {
                        let mut sum = 0.0_f32;
                        let mut cnt = 0usize;
                        for &p in &preds[u] {
                            if node_rank[p] + 1 == r {
                                sum += pos_in_rank[p] as f32;
                                cnt += 1;
                            }
                        }
                        let bary = if cnt > 0 {
                            sum / cnt as f32
                        } else {
                            cur_p as f32
                        };
                        (u, bary, cur_p)
                    })
                    .collect();
                scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
                *rank_nodes = scored.into_iter().map(|(u, _, _)| u).collect();
                for (p, &u) in rank_nodes.iter().enumerate() {
                    pos_in_rank[u] = p;
                }
            }
            // Backward pass
            for r in (0..ranks.len().saturating_sub(1)).rev() {
                let mut scored: Vec<(usize, f32, usize)> = ranks[r]
                    .iter()
                    .enumerate()
                    .map(|(cur_p, &u)| {
                        let mut sum = 0.0_f32;
                        let mut cnt = 0usize;
                        for &s in &succs[u] {
                            if node_rank[s] == r + 1 {
                                sum += pos_in_rank[s] as f32;
                                cnt += 1;
                            }
                        }
                        let bary = if cnt > 0 {
                            sum / cnt as f32
                        } else {
                            cur_p as f32
                        };
                        (u, bary, cur_p)
                    })
                    .collect();
                scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
                ranks[r] = scored.into_iter().map(|(u, _, _)| u).collect();
                for (p, &u) in ranks[r].iter().enumerate() {
                    pos_in_rank[u] = p;
                }
            }
        }
        // Keep cluster members contiguous inside each rank and consistently ordered
        // across ranks so cluster containers never interleave or cross in 2D.
        if !model.clusters.is_empty() {
            let mut cluster_pos_sum = vec![0.0_f32; model.clusters.len()];
            let mut cluster_pos_cnt = vec![0usize; model.clusters.len()];
            for layer in &ranks {
                let denom = layer.len().max(1) as f32;
                for (p, &u) in layer.iter().enumerate() {
                    if let Some(cid) = model.nodes[u].cluster {
                        cluster_pos_sum[cid] += (p as f32 + 0.5_f32) / denom;
                        cluster_pos_cnt[cid] += 1;
                    }
                }
            }
            let cluster_avg: Vec<f32> = cluster_pos_sum
                .iter()
                .zip(cluster_pos_cnt.iter())
                .map(|(&s, &c)| if c > 0 { s / c as f32 } else { 0.5_f32 })
                .collect();

            for layer in &mut ranks {
                let denom = layer.len().max(1) as f32;
                let mut keyed: Vec<(usize, f32, usize, usize)> = layer
                    .iter()
                    .enumerate()
                    .map(|(p, &u)| {
                        let norm_p = (p as f32 + 0.5_f32) / denom;
                        let (key, cid_key) = match model.nodes[u].cluster {
                            Some(cid) => (cluster_avg[cid], cid),
                            None => (norm_p, usize::MAX),
                        };
                        (u, key, cid_key, p)
                    })
                    .collect();
                keyed.sort_by(|a, b| {
                    a.1.total_cmp(&b.1)
                        .then_with(|| a.2.cmp(&b.2))
                        .then_with(|| a.3.cmp(&b.3))
                });
                *layer = keyed.into_iter().map(|(u, _, _, _)| u).collect();
            }
        }
    }

    let mut node_rank_of = vec![0usize; n];
    for (ri, layer) in ranks.iter().enumerate() {
        for &u in layer {
            if u < n {
                node_rank_of[u] = ri;
            }
        }
    }

    // 4. Coordinate placement for TB/BT or LR/RL with generous cluster & edge breathing room.
    const CLUSTER_PAD_X: f32 = 22.0_f32;
    const CLUSTER_PAD_TOP: f32 = 34.0_f32;
    const CLUSTER_PAD_BOTTOM: f32 = 20.0_f32;
    const CLUSTER_MIN_GUTTER: f32 = 16.0_f32;

    let horiz = dir.is_horizontal();
    let reversed = dir.is_reversed();

    let base_rank_gap = if horiz { 88.0_f32 } else { 84.0_f32 };
    let cluster_rank_gap = if horiz { 106.0_f32 } else { 102.0_f32 };
    let base_node_gap = 42.0_f32;
    let cluster_cross_gap = if horiz {
        76.0_f32 // bottom (20) + top header (34) + 22 gutter
    } else {
        68.0_f32 // right (22) + left (22) + 24 gutter
    };
    let gap_between = |a: usize, b: usize| -> f32 {
        let ca = model.nodes[a].cluster;
        let cb = model.nodes[b].cluster;
        if ca != cb && (ca.is_some() || cb.is_some()) {
            cluster_cross_gap
        } else {
            base_node_gap
        }
    };

    let mut rects = vec![Rect::NOTHING; n];
    let mut primary_cursor = 0.0_f32;
    for (ri, layer) in ranks.iter().enumerate() {
        if layer.is_empty() {
            continue;
        }
        let layer_depth = layer
            .iter()
            .map(|&u| if horiz { node_sizes[u].x } else { node_sizes[u].y })
            .fold(0.0_f32, f32::max);
        let mut total_cross: f32 = layer
            .iter()
            .map(|&u| if horiz { node_sizes[u].y } else { node_sizes[u].x })
            .sum();
        for k in 1..layer.len() {
            total_cross += gap_between(layer[k - 1], layer[k]);
        }
        let mut cross_cursor = -total_cross * 0.5_f32;
        for (li, &u) in layer.iter().enumerate() {
            if li > 0 {
                cross_cursor += gap_between(layer[li - 1], u);
            }
            let sz = node_sizes[u];
            let center = if horiz {
                egui::pos2(
                    primary_cursor + layer_depth * 0.5_f32,
                    cross_cursor + sz.y * 0.5_f32,
                )
            } else {
                egui::pos2(
                    cross_cursor + sz.x * 0.5_f32,
                    primary_cursor + layer_depth * 0.5_f32,
                )
            };
            rects[u] = Rect::from_center_size(center, sz);
            cross_cursor += if horiz { sz.y } else { sz.x };
        }

        let crosses_cluster_boundary = !model.clusters.is_empty() && {
            let cur_has = layer.iter().any(|&u| model.nodes[u].cluster.is_some());
            let next_opt = ranks.get(ri + 1);
            let next_has = next_opt
                .is_some_and(|next| next.iter().any(|&u| model.nodes[u].cluster.is_some()));
            let share_any = next_opt.is_some_and(|next| {
                layer.iter().any(|&u| {
                    model.nodes[u]
                        .cluster
                        .is_some_and(|cu| next.iter().any(|&v| model.nodes[v].cluster == Some(cu)))
                })
            });
            (cur_has || next_has) && !share_any
        };
        primary_cursor += layer_depth
            + if crosses_cluster_boundary {
                cluster_rank_gap
            } else {
                base_rank_gap
            };
    }

    // Reverse primary axis coordinates for RL (right-to-left) and BT (bottom-to-top) layouts.
    if reversed {
        let mut min_p = f32::INFINITY;
        let mut max_p = f32::NEG_INFINITY;
        for r in &rects {
            if r.is_positive() {
                if horiz {
                    min_p = min_p.min(r.left());
                    max_p = max_p.max(r.right());
                } else {
                    min_p = min_p.min(r.top());
                    max_p = max_p.max(r.bottom());
                }
            }
        }
        if min_p.is_finite() && max_p.is_finite() {
            let sum_p = min_p + max_p;
            for r in &mut rects {
                if r.is_positive() {
                    let c = r.center();
                    let sz = r.size();
                    let new_c = if horiz {
                        egui::pos2(sum_p - c.x, c.y)
                    } else {
                        egui::pos2(c.x, sum_p - c.y)
                    };
                    *r = Rect::from_center_size(new_c, sz);
                }
            }
        }
    }

    // 5. Cluster bounding boxes + guaranteed non-overlap separation pass.
    let cluster_rect_of = |cid: usize, node_rects: &[Rect]| -> Option<Rect> {
        let mut b = Rect::NOTHING;
        for &m in &model.clusters[cid].members {
            if m < node_rects.len() {
                b = b.union(node_rects[m]);
            }
        }
        b.is_positive().then(|| {
            Rect::from_min_max(
                egui::pos2(b.left() - CLUSTER_PAD_X, b.top() - CLUSTER_PAD_TOP),
                egui::pos2(b.right() + CLUSTER_PAD_X, b.bottom() + CLUSTER_PAD_BOTTOM),
            )
        })
    };

    if model.clusters.len() >= 2 {
        let mut cluster_order: Vec<(usize, f32)> = (0..model.clusters.len())
            .filter_map(|cid| {
                cluster_rect_of(cid, &rects).map(|r| {
                    let cross_center = if horiz { r.center().y } else { r.center().x };
                    (cid, cross_center)
                })
            })
            .collect();
        cluster_order.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

        for _pass in 0..2 {
            for i in 0..cluster_order.len() {
                let ca = cluster_order[i].0;
                for &(cb, _) in &cluster_order[(i + 1)..] {
                    let (Some(ra), Some(rb)) =
                        (cluster_rect_of(ca, &rects), cluster_rect_of(cb, &rects))
                    else {
                        continue;
                    };
                    let delta = if horiz {
                        let primary_overlap = ra.left() < rb.right() + CLUSTER_MIN_GUTTER
                            && rb.left() < ra.right() + CLUSTER_MIN_GUTTER;
                        let cross_overlap = rb.top() < ra.bottom() + CLUSTER_MIN_GUTTER
                            && ra.top() < rb.bottom() + CLUSTER_MIN_GUTTER;
                        if primary_overlap && cross_overlap {
                            let shift = (ra.bottom() + CLUSTER_MIN_GUTTER) - rb.top();
                            (shift > 0.0_f32).then_some(egui::vec2(0.0_f32, shift))
                        } else {
                            None
                        }
                    } else {
                        let primary_overlap = ra.top() < rb.bottom() + CLUSTER_MIN_GUTTER
                            && rb.top() < ra.bottom() + CLUSTER_MIN_GUTTER;
                        let cross_overlap = rb.left() < ra.right() + CLUSTER_MIN_GUTTER
                            && ra.left() < rb.right() + CLUSTER_MIN_GUTTER;
                        if primary_overlap && cross_overlap {
                            let shift = (ra.right() + CLUSTER_MIN_GUTTER) - rb.left();
                            (shift > 0.0_f32).then_some(egui::vec2(shift, 0.0_f32))
                        } else {
                            None
                        }
                    };
                    if let Some(dvec) = delta {
                        let mut to_shift = vec![false; n];
                        for &m in &model.clusters[cb].members {
                            if m < n {
                                to_shift[m] = true;
                            }
                        }
                        for layer in &ranks {
                            if let Some(first_idx) = layer.iter().position(|&u| to_shift[u]) {
                                for &u in &layer[first_idx..] {
                                    if model.nodes[u].cluster != Some(ca) {
                                        to_shift[u] = true;
                                    }
                                }
                            }
                        }
                        for (u, shifted) in to_shift.into_iter().enumerate() {
                            if shifted {
                                let r = rects[u];
                                rects[u] = Rect::from_min_max(r.min + dvec, r.max + dvec);
                            }
                        }
                    }
                }
            }
        }
    }

    let placed_nodes: Vec<PlacedNode> = (0..n)
        .map(|i| PlacedNode {
            rect: rects[i],
            lines: node_lines[i].clone(),
        })
        .collect();

    let mut placed_clusters = Vec::new();
    for ci in 0..model.clusters.len() {
        if let Some(padded) = cluster_rect_of(ci, &rects) {
            placed_clusters.push(PlacedCluster {
                cluster_idx: ci,
                rect: padded,
            });
        }
    }

    // 6. Edge curve routing (sampled cubic Beziers for clean solid/dashed/thick rendering).
    // Bypass edges skipping intermediate ranks (`rank_diff > 1`) arc cleanly outside
    // intermediate nodes in alternating lanes so curves and labels are never occluded.
    let mut pair_counts: HashMap<(usize, usize), usize> = HashMap::new();
    let mut pair_seen: HashMap<(usize, usize), usize> = HashMap::new();
    for e in &model.edges {
        let key = (e.from.min(e.to), e.from.max(e.to));
        *pair_counts.entry(key).or_insert(0) += 1;
    }

    let mut bypass_count = 0usize;
    let mut pos_lane_count = 0usize;
    let mut neg_lane_count = 0usize;
    let mut placed_edges = Vec::with_capacity(model.edges.len());
    for (ei, e) in model.edges.iter().enumerate() {
        if e.from >= n || e.to >= n {
            continue;
        }
        let r_from = rects[e.from];
        let r_to = rects[e.to];
        let rank_from = node_rank_of[e.from];
        let rank_to = node_rank_of[e.to];
        let rank_diff = rank_from.abs_diff(rank_to);
        let key = (e.from.min(e.to), e.from.max(e.to));
        let total_parallel = *pair_counts.get(&key).unwrap_or(&1);
        let slot = *pair_seen.entry(key).and_modify(|v| *v += 1).or_insert(0);
        let parallel_offset = if total_parallel > 1 {
            (slot as f32 - (total_parallel - 1) as f32 * 0.5_f32) * 24.0_f32
        } else {
            0.0_f32
        };

        let mut inter_bounds = Rect::NOTHING;
        if rank_diff > 1 {
            let min_r = rank_from.min(rank_to);
            let max_r = rank_from.max(rank_to);
            for r in (min_r + 1)..max_r {
                if let Some(layer) = ranks.get(r) {
                    for &u in layer {
                        if u < n {
                            inter_bounds = inter_bounds.union(rects[u]);
                        }
                    }
                }
            }
        }
        let hits_intermediate = |c0: Pos2, c1: Pos2, c2: Pos2, c3: Pos2| -> bool {
            if rank_diff <= 1 {
                return false;
            }
            let min_r = rank_from.min(rank_to);
            let max_r = rank_from.max(rank_to);
            for s in 1..20usize {
                let t = s as f32 / 20.0_f32;
                let pt = eval_cubic(c0, c1, c2, c3, t);
                for r in (min_r + 1)..max_r {
                    if let Some(layer) = ranks.get(r) {
                        for &u in layer {
                            if u < n && rects[u].expand(10.0_f32).contains(pt) {
                                return true;
                            }
                        }
                    }
                }
            }
            false
        };

        let (p0, p1, p2, p3) = if e.from == e.to {
            // Self-loop curving cleanly out the right side.
            let loop_w = 48.0_f32 + parallel_offset.abs();
            let a = egui::pos2(r_from.right(), r_from.center().y - r_from.height() * 0.22_f32);
            let b = egui::pos2(r_from.right(), r_from.center().y + r_from.height() * 0.22_f32);
            (
                a,
                a + egui::vec2(loop_w, -26.0_f32),
                b + egui::vec2(loop_w, 26.0_f32),
                b,
            )
        } else {
            if !horiz {
                let forward = if !reversed {
                    r_to.center().y >= r_from.center().y - 2.0_f32
                } else {
                    r_to.center().y <= r_from.center().y + 2.0_f32
                };
                if forward && rank_diff > 1 {
                    let side = if bypass_count.is_multiple_of(2) {
                        1.0_f32
                    } else {
                        -1.0_f32
                    };
                    bypass_count += 1;
                    let lane_idx = if side > 0.0_f32 {
                        let idx = pos_lane_count;
                        pos_lane_count += 1;
                        idx
                    } else {
                        let idx = neg_lane_count;
                        neg_lane_count += 1;
                        idx
                    };
                    let clearance = 38.0_f32
                        + ((rank_diff - 1) as f32 * 16.0_f32).min(64.0_f32)
                        + lane_idx as f32 * 26.0_f32
                        + parallel_offset.abs();
                    let (start, end, apex_x) = if side > 0.0_f32 {
                        let s = egui::pos2(r_from.right(), r_from.center().y);
                        let t = egui::pos2(r_to.right(), r_to.center().y);
                        let edge_x = if inter_bounds.is_positive() {
                            inter_bounds.right().max(s.x).max(t.x)
                        } else {
                            s.x.max(t.x)
                        };
                        (s, t, edge_x + clearance)
                    } else {
                        let s = egui::pos2(r_from.left(), r_from.center().y);
                        let t = egui::pos2(r_to.left(), r_to.center().y);
                        let edge_x = if inter_bounds.is_positive() {
                            inter_bounds.left().min(s.x).min(t.x)
                        } else {
                            s.x.min(t.x)
                        };
                        (s, t, edge_x - clearance)
                    };
                    let avg_x = (start.x + end.x) * 0.5_f32;
                    let mut ctrl_x = avg_x + (apex_x - avg_x) / 0.75_f32;
                    for _ in 0..4 {
                        let c1 = egui::pos2(ctrl_x, start.y);
                        let c2 = egui::pos2(ctrl_x, end.y);
                        if !hits_intermediate(start, c1, c2, end) {
                            break;
                        }
                        ctrl_x += side * 28.0_f32;
                    }
                    (
                        start,
                        egui::pos2(ctrl_x, start.y),
                        egui::pos2(ctrl_x, end.y),
                        end,
                    )
                } else if forward {
                    let (start, end, sign_y) = if !reversed {
                        (
                            egui::pos2(r_from.center().x, r_from.bottom()),
                            egui::pos2(r_to.center().x, r_to.top()),
                            1.0_f32,
                        )
                    } else {
                        (
                            egui::pos2(r_from.center().x, r_from.top()),
                            egui::pos2(r_to.center().x, r_to.bottom()),
                            -1.0_f32,
                        )
                    };
                    let dy = ((end.y - start.y).abs() * 0.48_f32).clamp(24.0_f32, 95.0_f32);
                    (
                        start,
                        egui::pos2(start.x + parallel_offset, start.y + sign_y * dy),
                        egui::pos2(end.x + parallel_offset, end.y - sign_y * dy),
                        end,
                    )
                } else {
                    let lane_idx = pos_lane_count;
                    pos_lane_count += 1;
                    let clearance = 38.0_f32
                        + (rank_diff.saturating_sub(1) as f32 * 14.0_f32).min(56.0_f32)
                        + lane_idx as f32 * 24.0_f32
                        + parallel_offset.abs();
                    let start = egui::pos2(r_from.right(), r_from.center().y);
                    let end = egui::pos2(r_to.right(), r_to.center().y);
                    let edge_x = if inter_bounds.is_positive() {
                        inter_bounds.right().max(start.x).max(end.x)
                    } else {
                        start.x.max(end.x)
                    };
                    let apex_x = edge_x + clearance;
                    let avg_x = (start.x + end.x) * 0.5_f32;
                    let mut ctrl_x = avg_x + (apex_x - avg_x) / 0.75_f32;
                    for _ in 0..4 {
                        let c1 = egui::pos2(ctrl_x, start.y);
                        let c2 = egui::pos2(ctrl_x, end.y);
                        if !hits_intermediate(start, c1, c2, end) {
                            break;
                        }
                        ctrl_x += 28.0_f32;
                    }
                    (
                        start,
                        egui::pos2(ctrl_x, start.y),
                        egui::pos2(ctrl_x, end.y),
                        end,
                    )
                }
            } else {
                let forward = if !reversed {
                    r_to.center().x >= r_from.center().x - 2.0_f32
                } else {
                    r_to.center().x <= r_from.center().x + 2.0_f32
                };
                if forward && rank_diff > 1 {
                    let side = if bypass_count.is_multiple_of(2) {
                        1.0_f32
                    } else {
                        -1.0_f32
                    };
                    bypass_count += 1;
                    let lane_idx = if side > 0.0_f32 {
                        let idx = pos_lane_count;
                        pos_lane_count += 1;
                        idx
                    } else {
                        let idx = neg_lane_count;
                        neg_lane_count += 1;
                        idx
                    };
                    let clearance = 34.0_f32
                        + ((rank_diff - 1) as f32 * 14.0_f32).min(56.0_f32)
                        + lane_idx as f32 * 24.0_f32
                        + parallel_offset.abs();
                    let (start, end, apex_y) = if side > 0.0_f32 {
                        let s = egui::pos2(r_from.center().x, r_from.bottom());
                        let t = egui::pos2(r_to.center().x, r_to.bottom());
                        let edge_y = if inter_bounds.is_positive() {
                            inter_bounds.bottom().max(s.y).max(t.y)
                        } else {
                            s.y.max(t.y)
                        };
                        (s, t, edge_y + clearance)
                    } else {
                        let s = egui::pos2(r_from.center().x, r_from.top());
                        let t = egui::pos2(r_to.center().x, r_to.top());
                        let edge_y = if inter_bounds.is_positive() {
                            inter_bounds.top().min(s.y).min(t.y)
                        } else {
                            s.y.min(t.y)
                        };
                        (s, t, edge_y - clearance)
                    };
                    let avg_y = (start.y + end.y) * 0.5_f32;
                    let mut ctrl_y = avg_y + (apex_y - avg_y) / 0.75_f32;
                    for _ in 0..4 {
                        let c1 = egui::pos2(start.x, ctrl_y);
                        let c2 = egui::pos2(end.x, ctrl_y);
                        if !hits_intermediate(start, c1, c2, end) {
                            break;
                        }
                        ctrl_y += side * 26.0_f32;
                    }
                    (
                        start,
                        egui::pos2(start.x, ctrl_y),
                        egui::pos2(end.x, ctrl_y),
                        end,
                    )
                } else if forward {
                    let (start, end, sign_x) = if !reversed {
                        (
                            egui::pos2(r_from.right(), r_from.center().y),
                            egui::pos2(r_to.left(), r_to.center().y),
                            1.0_f32,
                        )
                    } else {
                        (
                            egui::pos2(r_from.left(), r_from.center().y),
                            egui::pos2(r_to.right(), r_to.center().y),
                            -1.0_f32,
                        )
                    };
                    let dx = ((end.x - start.x).abs() * 0.48_f32).clamp(24.0_f32, 95.0_f32);
                    (
                        start,
                        egui::pos2(start.x + sign_x * dx, start.y + parallel_offset),
                        egui::pos2(end.x - sign_x * dx, end.y + parallel_offset),
                        end,
                    )
                } else {
                    let lane_idx = pos_lane_count;
                    pos_lane_count += 1;
                    let clearance = 36.0_f32
                        + (rank_diff.saturating_sub(1) as f32 * 14.0_f32).min(56.0_f32)
                        + lane_idx as f32 * 24.0_f32
                        + parallel_offset.abs();
                    let start = egui::pos2(r_from.center().x, r_from.bottom());
                    let end = egui::pos2(r_to.center().x, r_to.bottom());
                    let edge_y = if inter_bounds.is_positive() {
                        inter_bounds.bottom().max(start.y).max(end.y)
                    } else {
                        start.y.max(end.y)
                    };
                    let apex_y = edge_y + clearance;
                    let avg_y = (start.y + end.y) * 0.5_f32;
                    let mut ctrl_y = avg_y + (apex_y - avg_y) / 0.75_f32;
                    for _ in 0..4 {
                        let c1 = egui::pos2(start.x, ctrl_y);
                        let c2 = egui::pos2(end.x, ctrl_y);
                        if !hits_intermediate(start, c1, c2, end) {
                            break;
                        }
                        ctrl_y += 26.0_f32;
                    }
                    (
                        start,
                        egui::pos2(start.x, ctrl_y),
                        egui::pos2(end.x, ctrl_y),
                        end,
                    )
                }
            }
        };

        let samples = 20usize;
        let mut pts = Vec::with_capacity(samples + 1);
        for s in 0..=samples {
            let t = s as f32 / samples as f32;
            pts.push(eval_cubic(p0, p1, p2, p3, t));
        }
        let label_pos = eval_cubic(p0, p1, p2, p3, 0.5_f32);
        let arrow_dir = (pts[samples] - pts[samples - 1]).normalized();
        let start_dir = (pts[0] - pts[1]).normalized();
        placed_edges.push(PlacedEdge {
            edge_idx: ei,
            points: pts,
            label_pos,
            arrow_tip: p3,
            arrow_dir,
            start_tip: p0,
            start_dir,
        });
    }

    let mut bounds = Rect::NOTHING;
    for pn in &placed_nodes {
        bounds = bounds.union(pn.rect);
    }
    for pc in &placed_clusters {
        bounds = bounds.union(pc.rect);
    }
    for pe in &placed_edges {
        for &pt in &pe.points {
            bounds.extend_with(pt);
        }
    }
    if !bounds.is_positive() {
        bounds = Rect::from_center_size(Pos2::ZERO, egui::vec2(200.0_f32, 120.0_f32));
    }
    bounds = bounds.expand(44.0_f32);

    GraphLayout {
        nodes: placed_nodes,
        clusters: placed_clusters,
        edges: placed_edges,
        bounds,
    }
}

fn eval_cubic(p0: Pos2, p1: Pos2, p2: Pos2, p3: Pos2, t: f32) -> Pos2 {
    let u = 1.0_f32 - t;
    let uu = u * u;
    let tt = t * t;
    let uuu = uu * u;
    let ttt = tt * t;
    egui::pos2(
        uuu * p0.x + 3.0_f32 * uu * t * p1.x + 3.0_f32 * u * tt * p2.x + ttt * p3.x,
        uuu * p0.y + 3.0_f32 * uu * t * p1.y + 3.0_f32 * u * tt * p2.y + ttt * p3.y,
    )
}

pub(super) fn compute_sequence_layout(seq: &SequenceModel) -> SeqLayout {
    let count = seq.participants.len().max(1);
    let pitch = 184.0_f32;
    let box_h = 38.0_f32;
    let mut participant_x = Vec::with_capacity(count);
    let mut header_rects = Vec::with_capacity(count);

    for (i, part) in seq.participants.iter().enumerate() {
        let cx = i as f32 * pitch;
        participant_x.push(cx);
        let w = (part.label.chars().count() as f32 * 7.8_f32 + 32.0_f32).clamp(96.0_f32, 162.0_f32);
        header_rects.push(Rect::from_center_size(
            egui::pos2(cx, box_h * 0.5_f32),
            egui::vec2(w, box_h),
        ));
    }

    let lifeline_top = box_h;
    let row_step = 50.0_f32;
    let mut cursor_y = lifeline_top + 38.0_f32;

    // Assign dedicated vertical slots for notes and add band header/footer headroom so
    // band borders, band labels, message labels, and notes never collide.
    let mut row_y = vec![0.0_f32; seq.messages.len()];
    let mut note_rects = vec![Rect::NOTHING; seq.notes.len()];

    let place_note = |note: &SeqNote, ny: f32| -> Rect {
        let lines: Vec<&str> = note.text.lines().collect();
        let max_chars = lines
            .iter()
            .map(|l| l.chars().count())
            .max()
            .unwrap_or(1)
            .clamp(4, 34);
        let nw = (max_chars as f32 * 6.8_f32 + 24.0_f32).clamp(76.0_f32, 240.0_f32);
        let nh = (lines.len().max(1) as f32 * 14.0_f32 + 12.0_f32).clamp(24.0_f32, 72.0_f32);
        let x_from = participant_x.get(note.from).copied().unwrap_or(0.0_f32);
        let x_to = participant_x.get(note.to).copied().unwrap_or(x_from);
        let center_x = match note.placement {
            SeqNotePlacement::LeftOf => x_from - nw * 0.5_f32 - 16.0_f32,
            SeqNotePlacement::RightOf => x_from + nw * 0.5_f32 + 16.0_f32,
            SeqNotePlacement::Over => (x_from + x_to) * 0.5_f32,
        };
        let span_w = if note.placement == SeqNotePlacement::Over && note.from != note.to {
            nw.max((x_to - x_from).abs() + 48.0_f32)
        } else {
            nw
        };
        Rect::from_center_size(egui::pos2(center_x, ny), egui::vec2(span_w, nh))
    };

    for (mi, (row_slot, msg)) in row_y.iter_mut().zip(seq.messages.iter()).enumerate() {
        // Place any notes attached immediately before message `mi`
        for (ni, note) in seq.notes.iter().enumerate() {
            if note.row == mi {
                let nr = place_note(note, cursor_y);
                cursor_y += nr.height() * 0.5_f32 + 24.0_f32;
                note_rects[ni] = nr;
            }
        }
        let bands_starting = seq
            .bands
            .iter()
            .filter(|b| b.start_row == mi)
            .count();
        if bands_starting > 0 {
            cursor_y += 22.0_f32 * bands_starting as f32;
        }
        *row_slot = cursor_y;
        let is_self = msg.from == msg.to;
        let bands_ending = seq
            .bands
            .iter()
            .filter(|b| b.end_row == mi)
            .count();
        cursor_y += if is_self { row_step + 12.0_f32 } else { row_step }
            + (bands_ending as f32 * 14.0_f32);
    }

    // Trailing notes after the final message
    for (ni, note) in seq.notes.iter().enumerate() {
        if note.row >= seq.messages.len() {
            let nr = place_note(note, cursor_y);
            cursor_y += nr.height() * 0.5_f32 + 24.0_f32;
            note_rects[ni] = nr;
        }
    }

    let lifeline_bottom = if seq.messages.is_empty() && seq.notes.is_empty() {
        lifeline_top + 120.0_f32
    } else {
        cursor_y + 14.0_f32
    };

    let footer_rects: Vec<Rect> = header_rects
        .iter()
        .map(|hr| {
            Rect::from_center_size(
                egui::pos2(hr.center().x, lifeline_bottom + box_h * 0.5_f32),
                hr.size(),
            )
        })
        .collect();

    // Compute exact band rects respecting nesting depth and participant header bounds.
    let base_left_x = header_rects
        .iter()
        .map(|r| r.left())
        .fold(f32::INFINITY, f32::min)
        .min(participant_x.first().copied().unwrap_or(0.0_f32) - 56.0_f32)
        - 16.0_f32;
    let base_right_x = header_rects
        .iter()
        .map(|r| r.right())
        .fold(f32::NEG_INFINITY, f32::max)
        .max(participant_x.last().copied().unwrap_or(160.0_f32) + 56.0_f32)
        + 16.0_f32;

    let mut band_rects = Vec::with_capacity(seq.bands.len());
    for (bi, band) in seq.bands.iter().enumerate() {
        if let (Some(&y0), Some(&y1)) = (row_y.get(band.start_row), row_y.get(band.end_row)) {
            let mut inner_depth = 0usize;
            for (oi, other) in seq.bands.iter().enumerate() {
                if oi != bi
                    && other.start_row >= band.start_row
                    && other.end_row <= band.end_row
                    && (other.start_row > band.start_row || other.end_row < band.end_row)
                {
                    inner_depth += 1;
                }
            }
            let pad_x = inner_depth as f32 * 10.0_f32;
            let top_pad = 30.0_f32 + inner_depth as f32 * 16.0_f32;
            let bot_pad = 18.0_f32 + inner_depth as f32 * 10.0_f32;
            let top_y = (y0 - top_pad).max(lifeline_top + 6.0_f32);
            let bot_y = (y1 + bot_pad).min(lifeline_bottom - 6.0_f32);
            band_rects.push(Rect::from_min_max(
                egui::pos2(base_left_x - pad_x, top_y),
                egui::pos2(base_right_x + pad_x, bot_y.max(top_y + 24.0_f32)),
            ));
        } else {
            band_rects.push(Rect::NOTHING);
        }
    }

    let mut bounds = Rect::NOTHING;
    for r in header_rects
        .iter()
        .chain(footer_rects.iter())
        .chain(band_rects.iter())
        .chain(note_rects.iter())
    {
        if r.is_positive() {
            bounds = bounds.union(*r);
        }
    }
    // Include self-message right loops & labels in bounds so rightmost self-calls never clip.
    for (mi, msg) in seq.messages.iter().enumerate() {
        if msg.from == msg.to {
            if let (Some(&px), Some(&py)) = (participant_x.get(msg.from), row_y.get(mi)) {
                let lbl_est = (msg.label.chars().count() as f32 * 6.5_f32).min(180.0_f32);
                bounds.extend_with(egui::pos2(px + 56.0_f32 + lbl_est, py + 14.0_f32));
            }
        }
    }
    if !bounds.is_positive() {
        bounds = Rect::from_min_size(Pos2::ZERO, egui::vec2(300.0_f32, 200.0_f32));
    }
    bounds = bounds.expand(48.0_f32);

    SeqLayout {
        participant_x,
        header_rects,
        footer_rects,
        lifeline_top,
        lifeline_bottom,
        row_y,
        band_rects,
        note_rects,
        bounds,
    }
}

pub(super) fn compute_pie_layout(pie: &PieModel) -> PieLayout {
    let radius = 128.0_f32;
    let center = egui::pos2(0.0_f32, 0.0_f32);
    let total: f64 = pie.slices.iter().map(|s| s.value).sum::<f64>().max(1e-9);
    let mut slice_angles = Vec::with_capacity(pie.slices.len());
    let mut cur = -std::f32::consts::FRAC_PI_2;
    for s in &pie.slices {
        let sweep = ((s.value / total) as f32) * std::f32::consts::TAU;
        slice_angles.push((cur, cur + sweep));
        cur += sweep;
    }

    let legend_x = radius + 46.0_f32;
    let row_h = 26.0_f32;
    let total_legend_h = pie.slices.len() as f32 * row_h;
    let legend_top = -total_legend_h * 0.5_f32;
    let max_lbl_chars = pie
        .slices
        .iter()
        .map(|s| s.label.chars().count())
        .max()
        .unwrap_or(8)
        .clamp(8, 32);
    let legend_w = (max_lbl_chars as f32 * 7.2_f32 + 110.0_f32).clamp(170.0_f32, 340.0_f32);

    let mut legend_rects = Vec::with_capacity(pie.slices.len());
    for i in 0..pie.slices.len() {
        let top = legend_top + i as f32 * row_h;
        legend_rects.push(Rect::from_min_size(
            egui::pos2(legend_x, top),
            egui::vec2(legend_w, row_h - 4.0_f32),
        ));
    }

    let mut bounds = Rect::from_center_size(center, egui::vec2(radius * 2.0_f32, radius * 2.0_f32));
    for lr in &legend_rects {
        bounds = bounds.union(*lr);
    }
    bounds = bounds.expand(44.0_f32);

    PieLayout {
        center,
        radius,
        slice_angles,
        legend_rects,
        bounds,
    }
}

pub(super) fn compute_timeline_layout(tl: &TimelineModel) -> TimelineLayout {
    let label_col_w = 186.0_f32;
    let track_w = (tl.axis_ticks.len().max(5) as f32 * 96.0_f32).clamp(480.0_f32, 860.0_f32);
    let track_left = label_col_w;
    let track_right = track_left + track_w;
    let axis_y = 26.0_f32;
    let row_h = 34.0_f32;
    let section_hdr_h = 24.0_f32;
    let bar_h = 20.0_f32;

    let mut cursor_y = axis_y + 14.0_f32;
    let mut section_bands = Vec::new();
    let mut item_rects = vec![Rect::NOTHING; tl.items.len()];
    let mut row_rects = vec![Rect::NOTHING; tl.items.len()];
    let span = tl.span.max(1.0_f32);

    let x_for = |t: f32| -> f32 { track_left + (t / span).clamp(0.0_f32, 1.0_f32) * track_w };

    for (sec_idx, _sec_name) in tl.sections.iter().enumerate() {
        let sec_items: Vec<usize> = tl
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.section_idx == sec_idx)
            .map(|(i, _)| i)
            .collect();
        if sec_items.is_empty() {
            continue;
        }
        let band_top = cursor_y;
        cursor_y += section_hdr_h;
        for item_idx in sec_items {
            let it = &tl.items[item_idx];
            let r_top = cursor_y;
            let row_rect = Rect::from_min_max(
                egui::pos2(0.0_f32, r_top),
                egui::pos2(track_right + 24.0_f32, r_top + row_h),
            );
            row_rects[item_idx] = row_rect;

            let x0 = x_for(it.start);
            let x1 = if it.status == TaskStatus::Milestone || it.duration <= 0.01_f32 {
                x0 + 18.0_f32
            } else {
                x_for(it.start + it.duration).max(x0 + 18.0_f32)
            };
            let cy = r_top + row_h * 0.5_f32;
            item_rects[item_idx] = if it.status == TaskStatus::Milestone {
                Rect::from_center_size(egui::pos2(x0, cy), egui::vec2(18.0_f32, 18.0_f32))
            } else {
                Rect::from_min_max(
                    egui::pos2(x0, cy - bar_h * 0.5_f32),
                    egui::pos2(x1, cy + bar_h * 0.5_f32),
                )
            };
            cursor_y += row_h;
        }
        let band_bot = cursor_y + 4.0_f32;
        section_bands.push(TimelineSectionBand {
            section_idx: sec_idx,
            rect: Rect::from_min_max(
                egui::pos2(0.0_f32, band_top),
                egui::pos2(track_right + 24.0_f32, band_bot),
            ),
        });
        cursor_y += 10.0_f32;
    }

    let tick_x: Vec<(f32, String)> = tl
        .axis_ticks
        .iter()
        .map(|(off, lbl)| (x_for(*off), lbl.clone()))
        .collect();

    let bounds = Rect::from_min_max(
        egui::pos2(-24.0_f32, -16.0_f32),
        egui::pos2(track_right + 64.0_f32, cursor_y.max(120.0_f32) + 24.0_f32),
    );

    TimelineLayout {
        axis_y,
        track_left,
        track_right,
        section_bands,
        item_rects,
        row_rects,
        tick_x,
        bounds,
    }
}

pub(super) fn compute_fit_scale(viewport: Rect, bounds: Rect) -> f32 {
    ((viewport.width() - 28.0_f32).max(40.0_f32) / bounds.width().max(1.0_f32))
        .min((viewport.height() - 28.0_f32).max(40.0_f32) / bounds.height().max(1.0_f32))
        .clamp(MIN_ZOOM, 1.35_f32)
}
