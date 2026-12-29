use super::detect::{strip_mermaid_comment, GraphBuilder};
use super::model::{
    EdgeStyle, GraphModel, LayoutDir, NodeShape, PieModel, PieSlice, TaskStatus, TimelineItem,
    TimelineModel,
};
use super::parse_mermaid::{clean_mermaid_label, parse_mermaid_direction};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Additional Mermaid Parsers: pie, gantt, timeline, mindmap, gitGraph
// ---------------------------------------------------------------------------

pub(super) fn parse_mermaid_pie(
    header: &str,
    lines: &[&str],
    fm_title: Option<String>,
) -> Result<PieModel, String> {
    let header_low = header.to_ascii_lowercase();
    let show_data = header_low.contains("showdata");
    let mut title = fm_title;
    if let Some(t_pos) = header_low.find("title ") {
        let t = clean_mermaid_label(&header[t_pos + 6..]);
        if !t.is_empty() {
            title = Some(t);
        }
    }

    let mut slices = Vec::new();
    for raw in lines {
        let line = strip_mermaid_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("title ") || lower.starts_with("title:") {
            let t = clean_mermaid_label(line[5..].trim_start_matches(':'));
            if !t.is_empty() {
                title = Some(t);
            }
            continue;
        }
        if lower.starts_with("acctitle") || lower.starts_with("accdescr") {
            continue;
        }
        if let Some((lbl_raw, val_raw)) = line.rsplit_once(':') {
            let label = clean_mermaid_label(lbl_raw);
            let val_str = val_raw.trim().trim_end_matches(';');
            if let Ok(val) = val_str.parse::<f64>() {
                if val.is_finite() && val > 0.0 && !label.is_empty() {
                    slices.push(PieSlice { label, value: val });
                }
            }
        }
    }

    if slices.is_empty() {
        return Err("Pie diagram contains no positive slices.".into());
    }
    Ok(PieModel {
        title,
        show_data,
        slices,
    })
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let doy = (153 * ((m + if m > 2 { -3 } else { 9 }) as u64) + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

const MAX_GANTT_DURATION_DAYS: f32 = 36_500.0_f32;
const MIN_GANTT_DAY: f32 = -719_000.0_f32;
const MAX_GANTT_DAY: f32 = 3_650_000.0_f32;

struct RawGanttItem {
    section_idx: usize,
    label: String,
    detail: Option<String>,
    start: f32,
    duration: f32,
    status: TaskStatus,
    range_text: String,
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z.clamp(-365_000_000, 365_000_000) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (y + i64::from(m <= 2), m, d)
}

fn parse_iso_date_days(token: &str) -> Option<f32> {
    let date_part = token.trim().split(['T', ' ']).next()?;
    let sep = if date_part.contains('-') {
        '-'
    } else if date_part.contains('/') {
        '/'
    } else {
        return None;
    };
    let mut parts = date_part.split(sep);
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || !(1900..=2999).contains(&y) {
        return None;
    }
    Some(days_from_civil(y, m, d) as f32)
}

fn parse_gantt_duration(token: &str) -> Option<f32> {
    let t = token.trim();
    if t.is_empty() {
        return None;
    }
    let last = t.chars().last()?;
    let (num_s, mult) = match last {
        'd' | 'D' => (&t[..t.len() - 1], 1.0_f32),
        'w' | 'W' => (&t[..t.len() - 1], 7.0_f32),
        'h' | 'H' => (&t[..t.len() - 1], 1.0_f32 / 24.0_f32),
        'm' => (&t[..t.len() - 1], 1.0_f32 / 1440.0_f32),
        'M' => (&t[..t.len() - 1], 30.0_f32),
        c if c.is_ascii_digit() => (t, 1.0_f32),
        _ => return None,
    };
    let val: f32 = num_s.trim().parse().ok()?;
    let scaled = val * mult;
    (val.is_finite() && scaled.is_finite())
        .then_some(scaled.clamp(0.0_f32, MAX_GANTT_DURATION_DAYS))
}

pub(super) fn parse_mermaid_gantt(lines: &[&str], fm_title: Option<String>) -> Result<TimelineModel, String> {
    let mut title = fm_title;
    let mut sections: Vec<String> = Vec::new();
    let mut cur_section: Option<usize> = None;
    let mut task_times: HashMap<String, (f32, f32)> = HashMap::new();
    let mut raw_items: Vec<RawGanttItem> = Vec::new();
    let mut prev_end = 0.0_f32;
    let mut saw_dates = false;

    for raw in lines {
        let line = strip_mermaid_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("title ") || lower.starts_with("title:") {
            let t = clean_mermaid_label(line[5..].trim_start_matches(':'));
            if !t.is_empty() {
                title = Some(t);
            }
            continue;
        }
        if lower.starts_with("dateformat")
            || lower.starts_with("axisformat")
            || lower.starts_with("tickinterval")
            || lower.starts_with("excludes")
            || lower.starts_with("includes")
            || lower.starts_with("todaymarker")
            || lower.starts_with("weekday")
            || lower.starts_with("weekend")
            || lower.starts_with("click ")
            || lower.starts_with("acctitle")
            || lower.starts_with("accdescr")
        {
            continue;
        }
        if lower.starts_with("section ") {
            let name = clean_mermaid_label(&line[8..]);
            let sec_name = if name.is_empty() {
                format!("Section {}", sections.len() + 1)
            } else {
                name
            };
            let idx = sections.len();
            sections.push(sec_name);
            cur_section = Some(idx);
            continue;
        }
        let Some((task_raw, meta_raw)) = line.split_once(':') else {
            continue;
        };
        let label = clean_mermaid_label(task_raw);
        if label.is_empty() {
            continue;
        }
        let section_idx = match cur_section {
            Some(i) => i,
            None => {
                sections.push("Schedule".to_owned());
                cur_section = Some(0);
                0
            }
        };

        let mut status = TaskStatus::Normal;
        let mut task_id: Option<String> = None;
        let mut start_opt: Option<f32> = None;
        let mut end_opt: Option<f32> = None;
        let mut dur_opt: Option<f32> = None;
        let mut raw_tokens: Vec<String> = Vec::new();

        for part in meta_raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let plow = part.to_ascii_lowercase();
            match plow.as_str() {
                "done" => {
                    if status != TaskStatus::Crit && status != TaskStatus::Milestone {
                        status = TaskStatus::Done;
                    }
                    continue;
                }
                "active" => {
                    if status != TaskStatus::Crit && status != TaskStatus::Milestone {
                        status = TaskStatus::Active;
                    }
                    continue;
                }
                "crit" => {
                    if status != TaskStatus::Milestone {
                        status = TaskStatus::Crit;
                    }
                    continue;
                }
                "milestone" => {
                    status = TaskStatus::Milestone;
                    continue;
                }
                "vert" => continue,
                _ => {}
            }
            if let Some(after_rest) = plow.strip_prefix("after ") {
                let mut latest = None::<f32>;
                for dep in after_rest.split_whitespace() {
                    if let Some(&(_, dep_end)) = task_times.get(dep) {
                        latest = Some(latest.map_or(dep_end, |cur| cur.max(dep_end)));
                    }
                }
                start_opt = Some(latest.unwrap_or(prev_end));
                raw_tokens.push(part.to_owned());
                continue;
            }
            if let Some(until_rest) = plow.strip_prefix("until ") {
                if let Some(dep) = until_rest.split_whitespace().next() {
                    if let Some(&(dep_start, _)) = task_times.get(dep) {
                        end_opt = Some(dep_start);
                    }
                }
                raw_tokens.push(part.to_owned());
                continue;
            }
            if let Some(days) = parse_iso_date_days(part) {
                saw_dates = true;
                if start_opt.is_none() {
                    start_opt = Some(days);
                } else {
                    end_opt = Some(days);
                }
                raw_tokens.push(part.to_owned());
                continue;
            }
            if let Some(dur) = parse_gantt_duration(part) {
                dur_opt = Some(dur);
                raw_tokens.push(part.to_owned());
                continue;
            }
            if task_id.is_none() && !part.contains(' ') {
                task_id = Some(part.to_ascii_lowercase());
            }
        }

        let raw_start = start_opt.unwrap_or(prev_end);
        let start = if raw_start.is_finite() {
            raw_start.clamp(MIN_GANTT_DAY, MAX_GANTT_DAY)
        } else {
            0.0_f32
        };
        let raw_duration = if status == TaskStatus::Milestone {
            0.0_f32
        } else if let Some(end_day) = end_opt {
            (end_day - start).clamp(0.5_f32, MAX_GANTT_DURATION_DAYS)
        } else {
            dur_opt.unwrap_or(3.0_f32).clamp(0.25_f32, MAX_GANTT_DURATION_DAYS)
        };
        let duration = if raw_duration.is_finite() {
            raw_duration
        } else {
            3.0_f32
        };
        let end = (start + duration).clamp(MIN_GANTT_DAY, MAX_GANTT_DAY);
        prev_end = end;
        if let Some(ref tid) = task_id {
            task_times.insert(tid.clone(), (start, end));
        }
        let range_text = raw_tokens.join(" · ");
        raw_items.push(RawGanttItem {
            section_idx,
            label,
            detail: task_id,
            start,
            duration,
            status,
            range_text,
        });
    }

    if raw_items.is_empty() {
        return Err("Gantt diagram contains no tasks.".into());
    }

    let min_start = raw_items
        .iter()
        .map(|it| it.start)
        .fold(f32::INFINITY, f32::min);
    let max_end = raw_items
        .iter()
        .map(|it| it.start + it.duration.max(0.5_f32))
        .fold(f32::NEG_INFINITY, f32::max);
    let raw_span = max_end - min_start;
    let span = if raw_span.is_finite() {
        raw_span.clamp(1.0_f32, MAX_GANTT_DAY - MIN_GANTT_DAY)
    } else {
        1.0_f32
    };

    let items: Vec<TimelineItem> = raw_items
        .into_iter()
        .map(|it| TimelineItem {
            section_idx: it.section_idx,
            label: it.label,
            detail: it.detail,
            start: (it.start - min_start).clamp(0.0_f32, span),
            duration: it.duration,
            status: it.status,
            range_text: it.range_text,
        })
        .collect();

    let tick_count = 6usize;
    let mut axis_ticks = Vec::with_capacity(tick_count + 1);
    for i in 0..=tick_count {
        let frac = i as f32 / tick_count as f32;
        let offset = frac * span;
        let lbl = if saw_dates {
            let day = (min_start + offset).round() as i64;
            let (y, m, d) = civil_from_days(day);
            if span > 180.0_f32 {
                format!("{y:04}-{m:02}")
            } else {
                format!("{m:02}-{d:02}")
            }
        } else {
            format!("D{}", offset.round() as i32)
        };
        axis_ticks.push((offset, lbl));
    }

    Ok(TimelineModel {
        title,
        is_gantt: true,
        sections,
        items,
        axis_ticks,
        span,
    })
}

pub(super) fn parse_mermaid_timeline(
    lines: &[&str],
    fm_title: Option<String>,
) -> Result<TimelineModel, String> {
    let mut title = fm_title;
    let mut sections: Vec<String> = Vec::new();
    let mut cur_section: Option<usize> = None;
    let mut period_slots: Vec<String> = Vec::new();
    let mut items: Vec<TimelineItem> = Vec::new();

    for raw in lines {
        let line = strip_mermaid_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("title ") || lower.starts_with("title:") {
            let t = clean_mermaid_label(line[5..].trim_start_matches(':'));
            if !t.is_empty() {
                title = Some(t);
            }
            continue;
        }
        if lower.starts_with("acctitle") || lower.starts_with("accdescr") {
            continue;
        }
        if lower.starts_with("section ") {
            let name = clean_mermaid_label(&line[8..]);
            let sec_name = if name.is_empty() {
                format!("Era {}", sections.len() + 1)
            } else {
                name
            };
            let idx = sections.len();
            sections.push(sec_name);
            cur_section = Some(idx);
            continue;
        }

        let section_idx = match cur_section {
            Some(i) => i,
            None => {
                sections.push("Timeline".to_owned());
                cur_section = Some(0);
                0
            }
        };

        if let Some(cont) = line.strip_prefix(':') {
            // Continuation event on the most recent period
            let slot_idx = period_slots.len().saturating_sub(1);
            let period_lbl = period_slots
                .get(slot_idx)
                .cloned()
                .unwrap_or_else(|| format!("T{}", slot_idx + 1));
            for ev in cont.split(':').map(clean_mermaid_label).filter(|s| !s.is_empty()) {
                items.push(TimelineItem {
                    section_idx,
                    label: ev,
                    detail: Some(period_lbl.clone()),
                    start: slot_idx as f32,
                    duration: 0.88_f32,
                    status: TaskStatus::Normal,
                    range_text: period_lbl.clone(),
                });
            }
        } else if let Some((period_raw, events_raw)) = line.split_once(':') {
            let period_lbl = clean_mermaid_label(period_raw);
            if period_lbl.is_empty() {
                continue;
            }
            let slot_idx = period_slots.len();
            period_slots.push(period_lbl.clone());
            let mut pushed_any = false;
            for ev in events_raw
                .split(':')
                .map(clean_mermaid_label)
                .filter(|s| !s.is_empty())
            {
                items.push(TimelineItem {
                    section_idx,
                    label: ev,
                    detail: Some(period_lbl.clone()),
                    start: slot_idx as f32,
                    duration: 0.88_f32,
                    status: TaskStatus::Normal,
                    range_text: period_lbl.clone(),
                });
                pushed_any = true;
            }
            if !pushed_any {
                items.push(TimelineItem {
                    section_idx,
                    label: period_lbl.clone(),
                    detail: None,
                    start: slot_idx as f32,
                    duration: 0.88_f32,
                    status: TaskStatus::Milestone,
                    range_text: period_lbl,
                });
            }
        } else {
            let period_lbl = clean_mermaid_label(line);
            if !period_lbl.is_empty() {
                let slot_idx = period_slots.len();
                period_slots.push(period_lbl.clone());
                items.push(TimelineItem {
                    section_idx,
                    label: period_lbl.clone(),
                    detail: None,
                    start: slot_idx as f32,
                    duration: 0.88_f32,
                    status: TaskStatus::Normal,
                    range_text: period_lbl,
                });
            }
        }
    }

    if items.is_empty() {
        return Err("Timeline diagram contains no events.".into());
    }

    let span = (period_slots.len().max(1)) as f32;
    let axis_ticks: Vec<(f32, String)> = period_slots
        .into_iter()
        .enumerate()
        .map(|(idx, lbl)| (idx as f32 + 0.44_f32, lbl))
        .collect();

    Ok(TimelineModel {
        title,
        is_gantt: false,
        sections,
        items,
        axis_ticks,
        span,
    })
}

fn parse_mindmap_node_text(raw: &str, is_root: bool) -> (String, NodeShape) {
    let s = raw.trim();
    // Strip optional prefix ID before shape delimiters (`root((Mindmap))`)
    let shape_pos = s.find(['[', '(', '{', ')']);
    let candidate = if let Some(pos) = shape_pos {
        let rest = &s[pos..];
        if (rest.starts_with("(((") && rest.ends_with(")))"))
            || (rest.starts_with("((") && rest.ends_with("))"))
            || (rest.starts_with("([") && rest.ends_with("])"))
            || (rest.starts_with("{{") && rest.ends_with("}}"))
            || (rest.starts_with("))") && rest.ends_with("(("))
            || (rest.starts_with(')') && rest.ends_with('(') && rest.len() > 2)
            || (rest.starts_with('[') && rest.ends_with(']'))
            || (rest.starts_with('(') && rest.ends_with(')'))
        {
            rest
        } else {
            s
        }
    } else {
        s
    };

    let (inner, shape) = if let Some(x) = candidate
        .strip_prefix("(((")
        .and_then(|r| r.strip_suffix(")))"))
    {
        (x, NodeShape::Circle)
    } else if let Some(x) = candidate
        .strip_prefix("((")
        .and_then(|r| r.strip_suffix("))"))
    {
        (x, NodeShape::Circle)
    } else if let Some(x) = candidate
        .strip_prefix("([")
        .and_then(|r| r.strip_suffix("])"))
    {
        (x, NodeShape::Stadium)
    } else if let Some(x) = candidate
        .strip_prefix("{{")
        .and_then(|r| r.strip_suffix("}}"))
    {
        (x, NodeShape::Diamond)
    } else if let Some(x) = candidate
        .strip_prefix("))")
        .and_then(|r| r.strip_suffix("(("))
    {
        (x, NodeShape::Diamond)
    } else if let Some(x) = candidate
        .strip_prefix(')')
        .and_then(|r| r.strip_suffix('('))
    {
        (x, NodeShape::Stadium)
    } else if let Some(x) = candidate
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
    {
        (x, NodeShape::Box)
    } else if let Some(x) = candidate
        .strip_prefix('(')
        .and_then(|r| r.strip_suffix(')'))
    {
        (x, NodeShape::Rounded)
    } else {
        (
            s,
            if is_root {
                NodeShape::Stadium
            } else {
                NodeShape::Rounded
            },
        )
    };
    (clean_mermaid_label(inner), shape)
}

pub(super) fn parse_mermaid_mindmap(lines: &[&str], fm_title: Option<String>) -> Result<GraphModel, String> {
    let mut builder = GraphBuilder::new();
    builder.title = fm_title;
    builder.default_dir = LayoutDir::LR;

    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut seq_id = 0usize;

    for raw in lines {
        let uncommented = strip_mermaid_comment(raw);
        let trimmed = uncommented.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("::icon(")
            || trimmed.starts_with(":::")
        {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("acctitle") || lower.starts_with("accdescr") {
            continue;
        }
        let indent: usize = uncommented
            .chars()
            .take_while(|c| c.is_whitespace())
            .map(|c| if c == '\t' { 4 } else { 1 })
            .sum();

        let is_root = stack.is_empty();
        let (label, shape) = parse_mindmap_node_text(trimmed, is_root);
        if label.is_empty() {
            continue;
        }

        while stack.last().is_some_and(|&(prev_ind, _)| prev_ind >= indent) {
            stack.pop();
        }
        let id = format!("mm_{seq_id}");
        seq_id += 1;
        if let Some(idx) = builder.ensure_node(&id, Some(label), Some(shape), None) {
            if let Some(&(_, parent_idx)) = stack.last() {
                builder.add_edge(parent_idx, idx, None, EdgeStyle::Solid, false, false);
            }
            stack.push((indent, idx));
        }
    }

    builder.finish()
}

fn extract_git_kv(line: &str, key: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let pat = format!("{key}:");
    let pos = lower.find(&pat)?;
    let rest = line[pos + pat.len()..].trim_start();
    if let Some(after_q) = rest.strip_prefix('"') {
        let end = after_q.find('"').unwrap_or(after_q.len());
        return Some(after_q[..end].trim().to_owned());
    }
    if let Some(after_q) = rest.strip_prefix('\'') {
        let end = after_q.find('\'').unwrap_or(after_q.len());
        return Some(after_q[..end].trim().to_owned());
    }
    let val = rest.split_whitespace().next()?.trim_matches(['"', '\'', ';']);
    (!val.is_empty()).then(|| val.to_owned())
}

pub(super) fn parse_mermaid_gitgraph(
    header: &str,
    lines: &[&str],
    fm_title: Option<String>,
) -> Result<GraphModel, String> {
    let mut builder = GraphBuilder::new();
    builder.title = fm_title;
    builder.default_dir = parse_mermaid_direction(header).unwrap_or(LayoutDir::LR);

    let main_cluster = builder.add_cluster("main".to_owned());
    let mut branch_clusters: HashMap<String, Option<usize>> = HashMap::new();
    branch_clusters.insert("main".to_owned(), main_cluster);
    let mut branch_heads: HashMap<String, Option<usize>> = HashMap::new();
    branch_heads.insert("main".to_owned(), None);
    let mut commit_ids: HashMap<String, usize> = HashMap::new();
    let mut current_branch = "main".to_owned();
    let mut commit_counter = 0usize;

    let ensure_branch = |name: &str,
                         builder: &mut GraphBuilder,
                         branch_clusters: &mut HashMap<String, Option<usize>>,
                         branch_heads: &mut HashMap<String, Option<usize>>,
                         seed_head: Option<usize>|
     -> Option<usize> {
        if let Some(&cid) = branch_clusters.get(name) {
            return cid;
        }
        let cid = builder.add_cluster(name.to_owned());
        branch_clusters.insert(name.to_owned(), cid);
        branch_heads.entry(name.to_owned()).or_insert(seed_head);
        cid
    };

    for raw in lines {
        let line = strip_mermaid_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("title ") || lower.starts_with("title:") {
            let t = clean_mermaid_label(line[5..].trim_start_matches(':'));
            if !t.is_empty() {
                builder.title = Some(t);
            }
            continue;
        }
        if lower.starts_with("branch ") {
            let name = line[7..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(['"', '\'']);
            if !name.is_empty() {
                let cur_head = branch_heads.get(&current_branch).copied().flatten();
                ensure_branch(
                    name,
                    &mut builder,
                    &mut branch_clusters,
                    &mut branch_heads,
                    cur_head,
                );
                current_branch = name.to_owned();
            }
            continue;
        }
        if lower.starts_with("checkout ") || lower.starts_with("switch ") {
            let rest = if lower.starts_with("checkout ") {
                &line[9..]
            } else {
                &line[7..]
            };
            let name = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(['"', '\'']);
            if !name.is_empty() {
                let cur_head = branch_heads.get(&current_branch).copied().flatten();
                ensure_branch(
                    name,
                    &mut builder,
                    &mut branch_clusters,
                    &mut branch_heads,
                    cur_head,
                );
                current_branch = name.to_owned();
            }
            continue;
        }
        if lower == "commit" || lower.starts_with("commit ") {
            commit_counter += 1;
            let cid = ensure_branch(
                &current_branch,
                &mut builder,
                &mut branch_clusters,
                &mut branch_heads,
                None,
            );
            let commit_id = extract_git_kv(line, "id").or_else(|| {
                // Support shorthand `commit "Message"`
                let after = line.get(6..).unwrap_or("").trim();
                after
                    .strip_prefix('"')
                    .and_then(|r| r.strip_suffix('"'))
                    .map(str::to_owned)
            });
            let tag = extract_git_kv(line, "tag");
            let ctype = extract_git_kv(line, "type")
                .map(|s| s.to_ascii_uppercase())
                .unwrap_or_default();
            let base_lbl = commit_id
                .clone()
                .unwrap_or_else(|| format!("c{commit_counter}"));
            let label = match &tag {
                Some(t) => format!("{base_lbl}\n[{t}]"),
                None => base_lbl.clone(),
            };
            let shape = match ctype.as_str() {
                "HIGHLIGHT" => NodeShape::Diamond,
                "REVERSE" => NodeShape::Box,
                _ if tag.is_some() => NodeShape::Stadium,
                _ => NodeShape::Circle,
            };
            let node_key = format!("git_{commit_counter}");
            if let Some(idx) = builder.ensure_node(&node_key, Some(label), Some(shape), cid) {
                let mut detail = format!("branch: {current_branch}");
                if let Some(t) = &tag {
                    detail.push_str(&format!("\ntag: {t}"));
                }
                if !ctype.is_empty() {
                    detail.push_str(&format!("\ntype: {ctype}"));
                }
                builder.nodes[idx].detail = Some(detail);
                if let Some(ref custom_id) = commit_id {
                    commit_ids.insert(custom_id.clone(), idx);
                }
                if let Some(prev) = branch_heads.get(&current_branch).copied().flatten() {
                    let style = if current_branch == "main" || current_branch == "master" {
                        EdgeStyle::Thick
                    } else {
                        EdgeStyle::Solid
                    };
                    builder.add_edge(prev, idx, None, style, true, false);
                }
                branch_heads.insert(current_branch.clone(), Some(idx));
            }
            continue;
        }
        if lower.starts_with("merge ") {
            let other = line[6..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(['"', '\'']);
            if other.is_empty() {
                continue;
            }
            commit_counter += 1;
            let cid = ensure_branch(
                &current_branch,
                &mut builder,
                &mut branch_clusters,
                &mut branch_heads,
                None,
            );
            let custom_id = extract_git_kv(line, "id");
            let tag = extract_git_kv(line, "tag");
            let base_lbl = custom_id
                .clone()
                .unwrap_or_else(|| format!("merge {other}"));
            let label = match &tag {
                Some(t) => format!("{base_lbl}\n[{t}]"),
                None => base_lbl,
            };
            let node_key = format!("git_{commit_counter}");
            if let Some(idx) =
                builder.ensure_node(&node_key, Some(label), Some(NodeShape::Diamond), cid)
            {
                builder.nodes[idx].detail = Some(format!("merge {other} → {current_branch}"));
                if let Some(ref cid_s) = custom_id {
                    commit_ids.insert(cid_s.clone(), idx);
                }
                if let Some(prev) = branch_heads.get(&current_branch).copied().flatten() {
                    let style = if current_branch == "main" || current_branch == "master" {
                        EdgeStyle::Thick
                    } else {
                        EdgeStyle::Solid
                    };
                    builder.add_edge(prev, idx, None, style, true, false);
                }
                if let Some(other_head) = branch_heads.get(other).copied().flatten() {
                    builder.add_edge(
                        other_head,
                        idx,
                        Some(other.to_owned()),
                        EdgeStyle::Dashed,
                        true,
                        false,
                    );
                }
                branch_heads.insert(current_branch.clone(), Some(idx));
            }
            continue;
        }
        if lower.starts_with("cherry-pick ") {
            commit_counter += 1;
            let cid = ensure_branch(
                &current_branch,
                &mut builder,
                &mut branch_clusters,
                &mut branch_heads,
                None,
            );
            let src_id = extract_git_kv(line, "id").unwrap_or_default();
            let tag = extract_git_kv(line, "tag");
            let base_lbl = if src_id.is_empty() {
                format!("cherry-pick c{commit_counter}")
            } else {
                format!("pick {src_id}")
            };
            let label = match &tag {
                Some(t) => format!("{base_lbl}\n[{t}]"),
                None => base_lbl,
            };
            let node_key = format!("git_{commit_counter}");
            if let Some(idx) =
                builder.ensure_node(&node_key, Some(label), Some(NodeShape::Stadium), cid)
            {
                if let Some(prev) = branch_heads.get(&current_branch).copied().flatten() {
                    builder.add_edge(prev, idx, None, EdgeStyle::Solid, true, false);
                }
                if let Some(&src_idx) = commit_ids.get(&src_id) {
                    builder.add_edge(
                        src_idx,
                        idx,
                        Some("cherry-pick".into()),
                        EdgeStyle::Dashed,
                        true,
                        false,
                    );
                }
                branch_heads.insert(current_branch.clone(), Some(idx));
            }
        }
    }

    builder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_gantt_handles_extreme_durations_without_overflow() {
        assert_eq!(parse_gantt_duration("1e38M"), None);
        let clamped = parse_gantt_duration("1e20d").expect("finite duration clamps cleanly");
        assert!(clamped.is_finite() && clamped <= MAX_GANTT_DURATION_DAYS);

        let lines = [
            "dateFormat YYYY-MM-DD",
            "section Plan",
            "Huge : 2025-01-01, 1e38M",
            "Clamped : 2025-01-01, 1e20d",
        ];
        let model = parse_mermaid_gantt(&lines, None).expect("gantt should parse safely");
        assert!(model.span.is_finite() && model.span >= 1.0);
        assert_eq!(model.items.len(), 2);
        for item in &model.items {
            assert!(item.start.is_finite() && item.duration.is_finite());
        }
    }
}
