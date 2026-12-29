//! Formatting, color math, and shared UI primitives for the LLM API Tracker console.

use super::super::{
    hardware::{format_remote_accelerator, format_remote_memory, RemoteAcceleratorKind},
    pricing::{BillingMode, ColabLiveSnapshot},
    store::{CallRecord, MetricBucket},
    TrackerController,
};
use crate::desktop::{design, theme};
use eframe::egui::{
    self, pos2, vec2, Color32, CornerRadius, FontId, Rect, RichText, Sense, Stroke, StrokeKind,
    TextWrapMode, Ui,
};

// ───────────────────────────── Formatting Helpers ─────────────────────────────

pub fn compact_tokens(n: u64) -> String {
    crate::desktop::fmt::compact_tokens(n)
}

pub fn fmt_usd(usd: f64) -> String {
    let abs = usd.abs();
    let sign = if usd < -1e-9 { "-" } else { "" };
    if abs >= 1000.0 {
        format!("{sign}${abs:.0}")
    } else if abs >= 10.0 {
        format!("{sign}${abs:.2}")
    } else if abs >= 0.10 {
        format!("{sign}${abs:.3}")
    } else if abs >= 0.0001 {
        format!("{sign}${abs:.4}")
    } else {
        "$0.00".to_owned()
    }
}

pub fn fmt_usd_rate(usd: f64) -> String {
    let abs = usd.abs();
    if abs >= 100.0 {
        format!("${usd:.0}")
    } else if abs >= 0.01 || abs == 0.0 {
        format!("${usd:.2}")
    } else if abs >= 0.001 {
        format!("${usd:.3}")
    } else {
        format!("${usd:.4}")
    }
}

pub(super) fn fmt_tok_s(measured: Option<f64>, effective: Option<f64>) -> Option<String> {
    if let Some(m) = measured.filter(|v| v.is_finite() && *v > 0.0) {
        Some(format!("{m:.1} tok/s"))
    } else {
        effective
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|e| format!("~{e:.1} out/s"))
    }
}

pub fn fmt_usd_short(usd: f64) -> String {
    let abs = usd.abs();
    let sign = if usd < -1e-9 { "-" } else { "" };
    if abs >= 1000.0 {
        format!("{sign}${:.1}K", abs / 1000.0)
    } else if abs >= 0.01 {
        format!("{sign}${abs:.2}")
    } else if abs > 0.0001 {
        format!("{sign}${abs:.3}")
    } else {
        "$0".to_owned()
    }
}

/// Format a positive USD delta cleanly (`$0.031` for `>= $0.01`, `$0.0063` below, `$12.50` at `>= $10`).
pub(super) fn fmt_usd_compact_delta(usd: f64) -> String {
    let abs = usd.abs();
    if abs >= 1000.0 {
        format!("${abs:.0}")
    } else if abs >= 10.0 {
        format!("${abs:.2}")
    } else if abs >= 0.01 {
        format!("${abs:.3}")
    } else if abs >= 0.0001 {
        format!("${abs:.4}")
    } else {
        "<$0.0001".to_owned()
    }
}

pub fn fmt_int(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

pub fn fmt_duration_ms(ms: u64) -> String {
    if ms >= 60_000 {
        format!("{:.1}m", ms as f64 / 60_000.0)
    } else if ms >= 1_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        format!("{ms}ms")
    }
}

pub fn fmt_hours_human(hours: f64) -> String {
    if hours < 1.0 / 60.0 {
        format!("{:.0}s", (hours * 3600.0).max(0.0))
    } else if hours < 1.0 {
        format!("{:.0}m", hours * 60.0)
    } else {
        format!("{hours:.1}h")
    }
}

pub(super) fn fmt_cache_pct(ratio: Option<f64>) -> String {
    ratio
        .map(|v| format!("{:.1}%", v * 100.0))
        .unwrap_or_else(|| "—".to_owned())
}

pub fn fmt_bytes_compact(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Format compact Colab Compute Units burned (`1.7` for `>= 0.1`, `0.04` below).
pub(super) fn fmt_colab_cu_compact(cu: f64) -> String {
    if cu >= 0.1_f64 {
        format!("{cu:.1}")
    } else {
        format!("{cu:.2}")
    }
}

/// Format billed USD while explicitly surfacing any calls with unknown/unreported cost.
/// Never renders `$0.00` when spend is unmeasured/unknown or positive sub-cent (`1e-9 < v < 0.0001`).
pub(super) fn fmt_billed_usd(actual_usd: f64, unreported_cost_calls: u64) -> String {
    let amt = if actual_usd > 1e-9 && actual_usd < 0.0001 {
        "<$0.0001".to_owned()
    } else {
        fmt_usd(actual_usd)
    };
    if unreported_cost_calls == 0 {
        amt
    } else if actual_usd > 1e-9 {
        format!("{amt} + {unreported_cost_calls} unknown")
    } else {
        "unknown".to_owned()
    }
}

pub(super) fn fmt_billed_usd_short(actual_usd: f64, unreported_cost_calls: u64) -> String {
    let amt = if actual_usd > 1e-9 && actual_usd < 0.001 {
        "<$0.001".to_owned()
    } else {
        fmt_usd_short(actual_usd)
    };
    if unreported_cost_calls == 0 {
        amt
    } else if actual_usd > 1e-9 {
        format!("{amt} + {unreported_cost_calls} unknown")
    } else {
        "unknown".to_owned()
    }
}

/// Format actual billed spend with billing-mode-honest labels when zero direct USD spend
/// is reported (never emitting fake `$0.00` for Colab CU, Local, Free tier, OAuth, or Cloud).
pub(super) fn fmt_billed_or_mode(
    actual_usd: f64,
    unreported_cost_calls: u64,
    mode: Option<BillingMode>,
) -> String {
    if unreported_cost_calls == 0 && actual_usd <= 1e-9 {
        match mode {
            Some(BillingMode::ColabCompute) => "Colab CU (no direct USD API)".to_owned(),
            Some(BillingMode::LocalSelfHosted) => "Local (power only)".to_owned(),
            Some(BillingMode::FreeApi) => "Free tier (no API charge)".to_owned(),
            Some(BillingMode::SubscriptionOAuth) => "OAuth plan".to_owned(),
            Some(BillingMode::CloudSelfHosted) => "Cloud instance".to_owned(),
            Some(BillingMode::PayPerToken) => "unknown".to_owned(),
            None => "Unbilled / plan".to_owned(),
        }
    } else {
        fmt_billed_usd(actual_usd, unreported_cost_calls)
    }
}

/// Format token volume while noting any calls whose provider did not report tokens.
pub(super) fn fmt_tokens_with_unknown(total_tokens: u64, unreported_token_calls: u64) -> String {
    if unreported_token_calls == 0 {
        compact_tokens(total_tokens)
    } else if total_tokens > 0 {
        format!(
            "{} + {} unknown",
            compact_tokens(total_tokens),
            unreported_token_calls
        )
    } else {
        "unknown".to_owned()
    }
}

/// Format hypothetical commercial market value honestly when token usage is unreported/unknown,
/// zero-rate (`<= 1e-9`), or sub-cent (`1e-9 < v < 0.0001`) — never emitting fake `~$0.00`.
pub(super) fn fmt_market_equiv_usd(
    market_usd: f64,
    total_tokens: u64,
    unreported_token_calls: u64,
) -> String {
    if unreported_token_calls == 0 {
        if market_usd <= 1e-9 {
            "—".to_owned()
        } else if market_usd < 0.0001 {
            "<$0.0001".to_owned()
        } else {
            format!("~{}", fmt_usd(market_usd))
        }
    } else if total_tokens > 0 && market_usd > 1e-9 {
        if market_usd < 0.0001 {
            format!("<$0.0001 + {unreported_token_calls} unknown")
        } else {
            format!("~{} + {} unknown", fmt_usd(market_usd), unreported_token_calls)
        }
    } else {
        "unknown".to_owned()
    }
}

/// Compact topbar-pill formatting for hypothetical commercial market value
/// (uses `fmt_usd_short`, e.g., `~$7.5K` for `>= $1000`, consistent with compact mode).
pub(super) fn fmt_market_equiv_usd_short(
    market_usd: f64,
    total_tokens: u64,
    unreported_token_calls: u64,
) -> String {
    if unreported_token_calls == 0 {
        if market_usd <= 1e-9 {
            "—".to_owned()
        } else if market_usd < 0.001 {
            "<$0.001".to_owned()
        } else {
            format!("~{}", fmt_usd_short(market_usd))
        }
    } else if total_tokens > 0 && market_usd > 1e-9 {
        if market_usd < 0.001 {
            format!("<$0.001 + {unreported_token_calls} unknown")
        } else {
            format!(
                "~{} + {} unknown",
                fmt_usd_short(market_usd),
                unreported_token_calls
            )
        }
    } else {
        "unknown".to_owned()
    }
}

fn fmt_bytes_tight(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        let t = b / TIB;
        if t >= 100.0 {
            format!("{t:.0}T")
        } else {
            format!("{t:.1}T")
        }
    } else if b >= GIB {
        let g = b / GIB;
        if g >= 100.0 {
            format!("{g:.0}G")
        } else if g >= 10.0 {
            format!("{g:.1}G")
        } else {
            format!("{g:.2}G")
        }
    } else if b >= MIB {
        let m = b / MIB;
        if m >= 999.95 {
            format!("{m:.0}M")
        } else {
            format!("{m:.1}M")
        }
    } else if b >= KIB {
        let k = b / KIB;
        if k >= 999.95 {
            format!("{k:.0}K")
        } else {
            format!("{k:.1}K")
        }
    } else {
        format!("{bytes}B")
    }
}

pub(super) fn fmt_raw_bytes_compact(m: &MetricBucket) -> Option<String> {
    if !m.has_raw_bytes() {
        return None;
    }
    let mut parts = Vec::with_capacity(4);
    if m.prompt_bytes > 0 {
        parts.push(format!("{} pr", fmt_bytes_tight(m.prompt_bytes)));
    }
    if m.request_bytes > 0 {
        parts.push(format!("{} req", fmt_bytes_tight(m.request_bytes)));
    }
    if m.schema_bytes > 0 {
        parts.push(format!("{} sch", fmt_bytes_tight(m.schema_bytes)));
    }
    if m.stream_bytes > 0 {
        parts.push(format!("{} str", fmt_bytes_tight(m.stream_bytes)));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

pub(super) fn fmt_raw_bytes_summary(m: &MetricBucket) -> Option<String> {
    if !m.has_raw_bytes() {
        return None;
    }
    let mut parts = Vec::with_capacity(4);
    if m.prompt_bytes > 0 {
        parts.push(format!("{} prompt", fmt_bytes_compact(m.prompt_bytes)));
    }
    if m.request_bytes > 0 {
        parts.push(format!("{} req", fmt_bytes_compact(m.request_bytes)));
    }
    if m.schema_bytes > 0 {
        parts.push(format!("{} schema", fmt_bytes_compact(m.schema_bytes)));
    }
    if m.stream_bytes > 0 {
        parts.push(format!("{} stream", fmt_bytes_compact(m.stream_bytes)));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

pub(super) fn fmt_call_raw_bytes(c: &CallRecord) -> Option<String> {
    let mut parts = Vec::with_capacity(4);
    if c.prompt_bytes > 0 {
        parts.push(format!("prompt {}", fmt_bytes_compact(c.prompt_bytes)));
    }
    if c.request_bytes > 0 {
        parts.push(format!("req {}", fmt_bytes_compact(c.request_bytes)));
    }
    if c.schema_bytes > 0 {
        parts.push(format!("schema {}", fmt_bytes_compact(c.schema_bytes)));
    }
    if c.stream_bytes > 0 {
        parts.push(format!("stream {}", fmt_bytes_compact(c.stream_bytes)));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

pub(super) fn billed_spend_tag(
    m: &MetricBucket,
    est_label: &'static str,
    fallback_label: &'static str,
) -> &'static str {
    let has_measured =
        m.has_measured_spend() || (m.measured_cost_calls > 0 && !m.has_unknown_cost());
    if has_measured && !m.has_estimated_spend() {
        "Measured"
    } else if m.has_estimated_spend() && !m.has_measured_spend() {
        est_label
    } else if m.has_unknown_cost() && !m.has_measured_spend() && !m.has_estimated_spend() {
        "Cost"
    } else {
        fallback_label
    }
}

pub(super) fn fmt_row_billed(
    m: &MetricBucket,
    mode: Option<BillingMode>,
    est_label: &'static str,
) -> String {
    if m.calls == 0 {
        return "Idle · 0 calls".to_owned();
    }
    if m.actual_billed_usd <= 1e-9 && m.unreported_cost_calls == 0 {
        if m.measured_cost_calls == 0 {
            match mode {
                Some(BillingMode::PayPerToken) => "Billed USD: unknown".to_owned(),
                Some(BillingMode::ColabCompute) => "No direct USD API · Colab CU".to_owned(),
                Some(BillingMode::LocalSelfHosted) => "Local (power only)".to_owned(),
                Some(BillingMode::FreeApi) => "Free tier (no API charge)".to_owned(),
                Some(BillingMode::SubscriptionOAuth) => "OAuth plan".to_owned(),
                Some(BillingMode::CloudSelfHosted) => "Cloud instance".to_owned(),
                None => "Unbilled / plan".to_owned(),
            }
        } else {
            match mode {
                Some(BillingMode::FreeApi) => "Free tier · $0".to_owned(),
                Some(BillingMode::ColabCompute) => "No direct USD API · Colab CU".to_owned(),
                Some(BillingMode::LocalSelfHosted) => "Local (power only)".to_owned(),
                Some(BillingMode::SubscriptionOAuth) => "OAuth plan".to_owned(),
                Some(BillingMode::CloudSelfHosted) => "Cloud instance".to_owned(),
                Some(BillingMode::PayPerToken) => "Measured $0.00".to_owned(),
                None => "No direct USD API".to_owned(),
            }
        }
    } else {
        let tag = billed_spend_tag(m, est_label, "Billed");
        format!(
            "{tag} {}",
            fmt_billed_usd(m.actual_billed_usd, m.unreported_cost_calls)
        )
    }
}

pub(super) fn plural(n: u64, singular: &'static str, plural: &'static str) -> &'static str {
    if n == 1 {
        singular
    } else {
        plural
    }
}

/// True when a call failed due to a Google Colab runtime/bridge disconnect (e.g. HTTP 502)
/// rather than a genuine HTTP 429 rate-limit or quota exhaustion error.
pub(super) fn is_colab_disconnect_call(c: &CallRecord) -> bool {
    c.http_status == Some(502)
        || (c.is_colab_disconnect && c.http_status != Some(429) && !c.is_quota_error)
}

/// True strictly for genuine HTTP 429 rate limits, daily free caps, or quota exhaustion —
/// never matches HTTP 502 / Colab runtime disconnects or local ACP concurrency pacing backoffs.
pub(super) fn is_true_rate_limit_or_quota(c: &CallRecord) -> bool {
    !c.is_local_acp_pacing
        && (c.is_quota_error
            || c.is_daily_free_limit
            || c.http_status == Some(429)
            || (c.is_rate_limit && !is_colab_disconnect_call(c)))
}

/// Format call outcome sub-counts so every non-zero state (including `rehearsals`,
/// local ACP `paced`, Lane C `uncertain`, `abandoned`, and `live`) is explicitly accounted for and always adds up to `m.calls`.
pub(super) fn format_call_subcounts(m: &MetricBucket, compact: bool) -> String {
    let total = m.calls;
    let accepted = m.accepted;
    let rehearsals = m.rehearsals;
    let rejected = m.rejected;
    let failed = m.provider_failed;
    let pacing = m.local_acp_pacing;
    let uncertain = m.uncertain_calls;
    let abandoned = m.abandoned;
    let live = m.in_flight;
    let accounted = accepted
        .saturating_add(rehearsals)
        .saturating_add(rejected)
        .saturating_add(failed)
        .saturating_add(pacing)
        .saturating_add(uncertain)
        .saturating_add(abandoned)
        .saturating_add(live);
    let other = total.saturating_sub(accounted);
    let mut parts: Vec<String> = Vec::with_capacity(8);
    if compact {
        if accepted > 0 || total == 0 {
            parts.push(format!("{accepted} ok"));
        }
        if rehearsals > 0 {
            parts.push(format!(
                "{rehearsals} {}",
                plural(rehearsals, "rehearsal", "rehearsals")
            ));
        }
        if rejected > 0 {
            parts.push(format!("{rejected} rej"));
        }
        if failed > 0 {
            parts.push(format!("{failed} fail"));
        }
        if pacing > 0 {
            parts.push(format!("{pacing} paced"));
        }
        if uncertain > 0 {
            parts.push(format!("{uncertain} uncertain (Lane C)"));
        }
        if abandoned > 0 {
            parts.push(format!("{abandoned} abandoned"));
        }
        if live > 0 {
            parts.push(format!("{live} live"));
        }
        if other > 0 {
            parts.push(format!("{other} other"));
        }
        if parts.is_empty() {
            parts.push("0 calls".to_owned());
        }
        parts.join(", ")
    } else {
        if accepted > 0 || total == 0 {
            parts.push(format!("{accepted} accepted"));
        }
        if rehearsals > 0 {
            parts.push(format!(
                "{rehearsals} {}",
                plural(rehearsals, "rehearsal", "rehearsals")
            ));
        }
        if rejected > 0 {
            parts.push(format!("{rejected} {}", plural(rejected, "retry", "retries")));
        }
        if failed > 0 {
            parts.push(format!("{failed} failed"));
        }
        if pacing > 0 {
            parts.push(format!("{pacing} paced"));
        }
        if uncertain > 0 {
            parts.push(format!("{uncertain} uncertain (Lane C)"));
        }
        if abandoned > 0 {
            parts.push(format!("{abandoned} abandoned"));
        }
        if live > 0 {
            parts.push(format!("{live} live"));
        }
        if other > 0 {
            parts.push(format!("{other} other"));
        }
        if parts.is_empty() {
            parts.push("0 calls".to_owned());
        }
        parts.join(" · ")
    }
}

fn is_t4_gpu(kind: RemoteAcceleratorKind, name: &str) -> bool {
    kind == RemoteAcceleratorKind::NvidiaGpu && name.to_ascii_lowercase().contains("t4")
}

/// Consistent remote accelerator headline (clarifying NVIDIA T4's `15 GB usable / 16 GB GPU`).
pub(super) fn format_colab_accelerator_headline(
    kind: RemoteAcceleratorKind,
    name: &str,
    high_mem: bool,
    memory_gb: Option<f64>,
) -> String {
    if is_t4_gpu(kind, name) {
        if high_mem {
            "NVIDIA T4 High-RAM (15 GB usable / 16 GB GPU)".to_owned()
        } else {
            "NVIDIA T4 (15 GB usable / 16 GB GPU)".to_owned()
        }
    } else {
        format_remote_accelerator(kind, name, high_mem, memory_gb)
    }
}

/// Consistent remote accelerator memory badge (`15 GB usable / 16 GB GPU` on T4).
pub(super) fn format_colab_memory_spec(
    kind: RemoteAcceleratorKind,
    accelerator: &str,
    memory_gb: Option<f64>,
    system_ram_gb: Option<f64>,
) -> String {
    if is_t4_gpu(kind, accelerator) {
        let ram_part = system_ram_gb
            .filter(|r| r.is_finite() && *r > 0.05)
            .map(|r| {
                if (r - r.round()).abs() < 0.05 {
                    format!(" · {r:.0} GB RAM")
                } else {
                    format!(" · {r:.1} GB RAM")
                }
            })
            .unwrap_or_default();
        format!("15 GB usable / 16 GB GPU{ram_part}")
    } else {
        format_remote_memory(kind, memory_gb, system_ram_gb)
    }
}

/// Compact inline pill label for a Colab runtime inside dense single-line call rows.
pub(super) fn format_colab_compact_badge(
    kind: RemoteAcceleratorKind,
    name: &str,
    high_mem: bool,
    engine: Option<&str>,
) -> String {
    let lower = name.trim().to_ascii_lowercase();
    let short_hw = match kind {
        RemoteAcceleratorKind::NvidiaGpu => {
            if lower.contains("h100") {
                "H100".to_owned()
            } else if lower.contains("a100") {
                if high_mem {
                    "A100 80G".to_owned()
                } else {
                    "A100 40G".to_owned()
                }
            } else if lower.contains("g4") || lower.contains("6000") {
                "G4".to_owned()
            } else if !lower.contains("l40") && lower.contains("l4") {
                "L4".to_owned()
            } else if lower.contains("t4") {
                if high_mem {
                    "T4 Hi-RAM".to_owned()
                } else {
                    "T4".to_owned()
                }
            } else if name.trim().is_empty() {
                "Colab GPU".to_owned()
            } else {
                name.trim().to_owned()
            }
        }
        RemoteAcceleratorKind::GoogleTpu => {
            if lower.contains("v6e") {
                "TPU v6e1".to_owned()
            } else if lower.contains("v5e") {
                "TPU v5e1".to_owned()
            } else {
                "Colab TPU".to_owned()
            }
        }
        RemoteAcceleratorKind::CloudCpu => {
            if high_mem {
                "Colab CPU+".to_owned()
            } else {
                "Colab CPU".to_owned()
            }
        }
    };
    match engine.map(str::trim).filter(|e| !e.is_empty()) {
        Some(eng) => format!("{short_hw} · {eng}"),
        None => short_hw,
    }
}

/// Normalize pre-formatted Colab hardware labels from `store.rs` so T4 displays
/// `"15 GB usable / 16 GB GPU"` consistently everywhere.
pub(super) fn normalize_colab_hw_label(label: &str) -> String {
    let lower = label.to_ascii_lowercase();
    if lower.contains("t4") && (lower.contains("vram") || lower.contains("15 gb") || lower.contains("16 gb")) {
        if lower.contains("high-ram") {
            "NVIDIA T4 High-RAM (15 GB usable / 16 GB GPU)".to_owned()
        } else {
            "NVIDIA T4 (15 GB usable / 16 GB GPU)".to_owned()
        }
    } else {
        label.to_owned()
    }
}

// ───────────────────────────── Color & Sigil Helpers ─────────────────────────────

pub(super) fn billing_color(mode: BillingMode, p: theme::Palette) -> Color32 {
    match mode {
        BillingMode::PayPerToken => p.amber,
        BillingMode::FreeApi => p.green,
        BillingMode::SubscriptionOAuth => p.purple,
        BillingMode::LocalSelfHosted => p.teal,
        BillingMode::CloudSelfHosted => p.blue,
        BillingMode::ColabCompute => p.blue,
    }
}

pub(super) fn colab_cu_balance_tone(bal: f64, is_free_plan: bool, p: theme::Palette) -> Color32 {
    if is_free_plan {
        if bal > 0.0 {
            p.blue
        } else {
            p.muted
        }
    } else if bal <= 2.0 {
        p.coral
    } else if bal <= 15.0 {
        p.amber
    } else {
        p.blue
    }
}

pub(super) fn colab_live_status_badge(
    live: &ColabLiveSnapshot,
    p: theme::Palette,
) -> (&'static str, Color32) {
    if !live.cli_available {
        ("Colab CLI not installed", p.amber)
    } else if !live.connected {
        let lower = live.status_summary.to_ascii_lowercase();
        if lower.contains("missing required scope") {
            ("Colab CLI scopes incomplete", p.amber)
        } else if lower.contains("auth error") {
            ("Colab CLI auth error", p.coral)
        } else {
            ("Colab CLI signed out", p.amber)
        }
    } else {
        ("CU balance unavailable", p.muted)
    }
}

/// Honest fallback badge when `ctrl.colab_live` is `None` (never stuck on "Retrieving live…").
pub(super) fn colab_unprobed_status_badge(
    ctrl: &TrackerController,
    p: theme::Palette,
) -> (&'static str, Color32, &'static str) {
    if ctrl.is_colab_probe_in_flight() && ctrl.colab_probe_elapsed_secs() < 8 {
        (
            "Checking Colab CLI…",
            p.muted,
            "Probing `colab whoami` and `colab usage` in the background.",
        )
    } else if !ctrl.is_colab_runtime_running() {
        (
            "Runtime stopped · Plan: Auto",
            p.muted,
            "Google Colab runtime is stopped and no plan tier is selected. Click Refresh to probe live CU balance or pick your tier in Economics → Cloud & Credits.",
        )
    } else {
        (
            "Plan: Auto (CLI unavailable)",
            p.amber,
            "Google Colab CLI did not return a live plan or balance. Click Refresh to retry.",
        )
    }
}

pub(super) fn cache_color(ratio: f64, p: theme::Palette) -> Color32 {
    if ratio >= 0.50 {
        p.green
    } else if ratio >= 0.20 {
        p.teal
    } else if ratio > 0.0 {
        p.amber
    } else {
        p.muted
    }
}

/// Delegate cleanly to the shared Studio OKLCH persona color engine (`neural::persona_color`).
pub(super) fn persona_hue(id: &str) -> Color32 {
    crate::desktop::neural::persona_color(id)
}

pub(super) fn persona_key<'a>(actor: &'a str, label: &'a str) -> &'a str {
    if !actor.is_empty() {
        actor
    } else {
        label
    }
}

pub(super) fn paint_inline_persona_sigil(ui: &mut Ui, id: &str, label: &str, size: f32) -> Color32 {
    let col = persona_hue(id);
    let spec = design::PersonaSigilSpec::seeded(id);
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    design::persona_sigil(ui, rect, label, col, &spec);
    col
}

// ───────────────────────────── Text Clipping ─────────────────────────────

pub(super) fn clip_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

pub(super) fn layout_truncated(
    ui: &Ui,
    text: &str,
    font: FontId,
    color: Color32,
    max_w: f32,
) -> std::sync::Arc<egui::Galley> {
    egui::WidgetText::from(RichText::new(text).font(font).color(color)).into_galley(
        ui,
        Some(TextWrapMode::Truncate),
        max_w.max(0.0),
        egui::FontSelection::Default,
    )
}

// ───────────────────────────── Shared Card, Badge & Layout Primitives ─────────────────────────────

pub(super) fn badge(ui: &mut Ui, text: &str, tone: Color32, p: theme::Palette) -> egui::Response {
    let fill = p
        .panel
        .lerp_to_gamma(tone, if p.dark { 0.17 } else { 0.11 });
    let ink = p.ink_on(tone, fill);
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.8_f32, tone.gamma_multiply(0.45)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(design::mono_bold(text, 11.0_f32).color(ink))
                    .wrap_mode(TextWrapMode::Extend)
                    .selectable(false),
            );
        })
        .response
}

/// Compact interactive semantic chip for Observatory drill-downs (`+ N unmeasured ↗`, `76 retries`, `7 failed`).
pub(super) fn clickable_semantic_chip(
    ui: &mut Ui,
    text: &str,
    tone: Color32,
    hover_text: &str,
    p: theme::Palette,
) -> bool {
    let fill = p
        .panel
        .lerp_to_gamma(tone, if p.dark { 0.20 } else { 0.12 });
    let ink = p.ink_on(tone, fill);
    ui.add(
        egui::Button::new(design::mono_bold(text, 10.5_f32).color(ink))
            .fill(fill)
            .stroke(Stroke::new(0.8_f32, tone.gamma_multiply(0.50)))
            .corner_radius(CornerRadius::same(7))
            .min_size(vec2(0.0, 18.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .on_hover_text(hover_text)
    .clicked()
}

pub(super) fn section_card(p: theme::Palette) -> egui::Frame {
    egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(14, 12))
        .shadow(p.shadow())
}

/// Equalized inner height for the 3 Observatory hero cards:
/// `152px` inner + `22px` (`11px × 2`) vertical instrument-card margin = `174px` outer height.
pub(super) const HERO_CARD_INNER_MIN_H: f32 = 152.0;

pub(super) fn show_section_card<R>(
    ui: &mut Ui,
    p: theme::Palette,
    accent: Option<Color32>,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> egui::InnerResponse<R> {
    let inner = section_card(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add_contents(ui)
    });
    design::specimen_card_chrome(ui.painter(), inner.response.rect, 10.0, accent, p, p.dark);
    inner
}

pub(super) fn show_instrument_card<R>(
    ui: &mut Ui,
    p: theme::Palette,
    accent: Option<Color32>,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> egui::InnerResponse<R> {
    let inner = section_card(p)
        .inner_margin(egui::Margin::symmetric(14, 11))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui)
        });
    design::specimen_card_chrome(ui.painter(), inner.response.rect, 10.0, accent, p, p.dark);
    inner
}

pub(super) fn frameless_link(ui: &mut Ui, text: &str, tone: Color32, p: theme::Palette) -> bool {
    ui.add(
        egui::Button::new(
            RichText::new(text)
                .size(11.0)
                .color(p.ink_on(tone, p.panel)),
        )
        .frame(false),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .clicked()
}

pub(super) type TaggedTabItem<'a, T> = (T, &'a str, Option<(&'a str, Option<Color32>)>);

/// Swiss segmented tab rail matching `design::segmented_tabs` with explicit text badges
/// (e.g. `"2 err"` instead of ambiguous bare `"2"`).
pub(super) fn segmented_tabs_tagged<T: PartialEq + Copy>(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    current: &mut T,
    items: &[TaggedTabItem<'_, T>],
    tone: Option<Color32>,
) -> bool {
    let p = theme::palette(ui);
    let rail_fill = if p.dark { p.plinth } else { p.header };
    let mut changed = false;
    ui.push_id(id, |ui| {
        egui::Frame::new()
            .fill(rail_fill)
            .stroke(Stroke::new(1.0_f32, p.hairline))
            .corner_radius(7)
            .inner_margin(egui::Margin::same(3))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(3.0_f32, 3.0_f32);
                    for &(value, label, tag) in items {
                        let active = *current == value;
                        let label_rich = if active {
                            design::semibold(label, 13.0_f32)
                        } else {
                            design::medium(label, 13.0_f32)
                        };
                        let label_galley = egui::WidgetText::from(label_rich).into_galley(
                            ui,
                            Some(TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                        let tag_galley = tag.map(|(txt, tag_tone)| {
                            (
                                egui::WidgetText::from(RichText::new(txt).monospace().size(10.5_f32))
                                    .into_galley(
                                        ui,
                                        Some(TextWrapMode::Extend),
                                        f32::INFINITY,
                                        egui::FontSelection::Default,
                                    ),
                                tag_tone,
                            )
                        });
                        let pad_x = 10.0_f32;
                        let pad_y = 4.5_f32;
                        let tag_w = tag_galley
                            .as_ref()
                            .map_or(0.0_f32, |(g, _)| g.size().x + 14.0_f32);
                        let total_w = (pad_x * 2.0_f32 + label_galley.size().x + tag_w).ceil();
                        let total_h = (label_galley.size().y + pad_y * 2.0_f32)
                            .max(26.0_f32)
                            .ceil();
                        let (rect, resp) =
                            ui.allocate_exact_size(vec2(total_w, total_h), Sense::click());
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        let hovered = resp.hovered();
                        let focused = resp.has_focus();
                        let (fill, stroke, text_col) = if active {
                            if let Some(accent_tone) = tone {
                                let f = p.wash(accent_tone);
                                let ink = p.ink_on(accent_tone, f);
                                (f, Stroke::new(1.0_f32, p.border_for(accent_tone)), ink)
                            } else {
                                (p.panel, Stroke::new(1.0_f32, p.border), p.text)
                            }
                        } else if hovered {
                            (
                                p.hover.gamma_multiply(0.78_f32),
                                Stroke::NONE,
                                p.text,
                            )
                        } else {
                            (Color32::TRANSPARENT, Stroke::NONE, p.muted)
                        };
                        let painter = ui.painter();
                        if fill != Color32::TRANSPARENT {
                            painter.rect_filled(rect, 5.0_f32, fill);
                        }
                        let final_stroke = if focused {
                            Stroke::new(
                                1.2_f32,
                                tone.map(|t| p.ink(t)).unwrap_or(p.accent),
                            )
                        } else {
                            stroke
                        };
                        if final_stroke != Stroke::NONE {
                            painter.rect_stroke(
                                rect,
                                5.0_f32,
                                final_stroke,
                                StrokeKind::Inside,
                            );
                        }
                        let label_x = rect.left() + pad_x;
                        let label_w = label_galley.size().x;
                        let label_h = label_galley.size().y;
                        painter.galley(
                            pos2(label_x, rect.center().y - label_h * 0.5_f32),
                            label_galley,
                            text_col,
                        );
                        if let Some((cg, tag_tone)) = tag_galley {
                            let badge_w = cg.size().x + 9.0_f32;
                            let badge_h = (cg.size().y + 3.0_f32).min(rect.height() - 6.0_f32);
                            let badge_rect = Rect::from_center_size(
                                pos2(
                                    label_x + label_w + 5.0_f32 + badge_w * 0.5_f32,
                                    rect.center().y,
                                ),
                                vec2(badge_w, badge_h),
                            );
                            let (badge_fill, badge_ink) = if let Some(bt) = tag_tone {
                                let bf = p.panel.lerp_to_gamma(
                                    bt,
                                    if p.dark { 0.24_f32 } else { 0.14_f32 },
                                );
                                (bf, p.ink_on(bt, bf))
                            } else if active {
                                let bf = if let Some(accent_tone) = tone {
                                    p.panel.lerp_to_gamma(
                                        accent_tone,
                                        if p.dark { 0.28_f32 } else { 0.18_f32 },
                                    )
                                } else {
                                    p.header
                                };
                                let bi = if let Some(accent_tone) = tone {
                                    p.ink_on(accent_tone, bf)
                                } else {
                                    p.text
                                };
                                (bf, bi)
                            } else {
                                (p.field, p.muted)
                            };
                            painter.rect_filled(badge_rect, 4.0_f32, badge_fill);
                            let cg_sz = cg.size();
                            painter.galley(
                                pos2(
                                    badge_rect.center().x - cg_sz.x * 0.5_f32,
                                    badge_rect.center().y - cg_sz.y * 0.5_f32,
                                ),
                                cg,
                                badge_ink,
                            );
                        }
                        resp.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                ui.is_enabled(),
                                active,
                                label,
                            )
                        });
                        if resp.clicked() && !active {
                            *current = value;
                            changed = true;
                        }
                    }
                });
            });
    });
    changed
}

pub(super) fn responsive_grid_4(ui: &mut Ui, count: usize, mut render: impl FnMut(&mut Ui, usize)) {
    let avail = ui.available_width();
    let cols = if avail >= 860.0 {
        4
    } else if avail >= 480.0 {
        2
    } else {
        1
    };
    if cols == 1 {
        for idx in 0..count {
            render(ui, idx);
            if idx + 1 < count {
                ui.add_space(6.0);
            }
        }
    } else {
        let mut idx = 0;
        while idx < count {
            let row_end = (idx + cols).min(count);
            ui.columns(cols, |columns| {
                for (c, item_idx) in (idx..row_end).enumerate() {
                    render(&mut columns[c], item_idx);
                }
            });
            idx = row_end;
            if idx < count {
                ui.add_space(6.0);
            }
        }
    }
}

pub(super) fn responsive_two_col(
    ui: &mut Ui,
    min_two_col_width: f32,
    left: impl FnOnce(&mut Ui),
    right: impl FnOnce(&mut Ui),
) {
    if ui.available_width() >= min_two_col_width {
        ui.columns(2, |cols| {
            left(&mut cols[0]);
            right(&mut cols[1]);
        });
    } else {
        left(ui);
        ui.add_space(8.0);
        right(ui);
    }
}

pub(super) fn responsive_two_col_mut<T, R>(
    ui: &mut Ui,
    state: &mut T,
    min_two_col_width: f32,
    left: impl FnOnce(&mut Ui, &mut T) -> R,
    right: impl FnOnce(&mut Ui, &mut T) -> R,
) -> (R, R) {
    if ui.available_width() >= min_two_col_width {
        ui.columns(2, |cols| {
            let l = left(&mut cols[0], state);
            let r = right(&mut cols[1], state);
            (l, r)
        })
    } else {
        let l = left(ui, state);
        ui.add_space(8.0);
        let r = right(ui, state);
        (l, r)
    }
}

pub(super) fn legend_dot(ui: &mut Ui, label: &str, col: Color32, p: theme::Palette) {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(11.0), p.muted);
    let w = (13.0 + galley.size().x).ceil();
    let h = galley.size().y.max(14.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    ui.painter()
        .circle_filled(pos2(rect.left() + 3.5, rect.center().y), 3.0, col);
    ui.painter().galley(
        pos2(rect.left() + 11.0, rect.center().y - galley.size().y * 0.5),
        galley,
        p.muted,
    );
}

pub(super) fn legend_line(ui: &mut Ui, label: &str, col: Color32, p: theme::Palette) {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(11.0), p.muted);
    let w = (18.0 + galley.size().x).ceil();
    let h = galley.size().y.max(14.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let cy = rect.center().y;
    ui.painter().line_segment(
        [pos2(rect.left() + 1.0, cy), pos2(rect.left() + 13.0, cy)],
        Stroke::new(2.0_f32, col),
    );
    ui.painter().galley(
        pos2(rect.left() + 16.0, cy - galley.size().y * 0.5),
        galley,
        p.muted,
    );
}

pub(super) fn mini_metric_bar(
    ui: &mut Ui,
    tokens: u64,
    max_tokens: u64,
    cache_ratio: Option<f64>,
    caption: &str,
    p: theme::Palette,
) {
    let w = ui.available_width().max(80.0);
    let (rect, bar_resp) = ui.allocate_exact_size(vec2(w, 6.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(3), p.plinth);
    let share = (tokens as f64 / max_tokens.max(1) as f64).clamp(0.0, 1.0);
    let frac = share as f32;
    if frac > 0.0 {
        let total_w = (rect.width() * frac).max(3.0);
        let full_bar = Rect::from_min_size(rect.min, vec2(total_w, rect.height()));
        ui.painter()
            .rect_filled(full_bar, CornerRadius::same(3), p.teal);
        if let Some(cr) = cache_ratio {
            let cached_w = (total_w * cr as f32).min(total_w);
            if cached_w >= 2.0 {
                let c_bar = Rect::from_min_size(rect.min, vec2(cached_w, rect.height()));
                ui.painter()
                    .rect_filled(c_bar, CornerRadius::same(3), p.green);
            }
        }
    }
    bar_resp.on_hover_ui(|ui| {
        ui.label(
            RichText::new(format!(
                "{} tokens ({:.1}% of peak row)",
                fmt_int(tokens),
                share * 100.0
            ))
            .monospace()
            .size(11.0),
        );
        if let Some(cr) = cache_ratio {
            ui.label(
                RichText::new(format!(
                    "Green = cached prompt ({:.1}%) · Teal = uncached & reply",
                    cr * 100.0
                ))
                .size(11.0)
                .color(p.muted),
            );
        } else {
            ui.label(
                RichText::new("Teal = total tokens (prompt cache not reported)")
                    .size(11.0)
                    .color(p.muted),
            );
        }
    });
    ui.add_space(3.0);
    ui.horizontal(|ui| {
        if ui.available_width() >= 420.0 {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if cache_ratio.is_some() {
                    legend_dot(ui, "Uncached", p.teal, p);
                    legend_dot(ui, "Cached", p.green, p);
                } else {
                    legend_dot(ui, "Tokens", p.teal, p);
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(caption).size(11.0).color(p.muted))
                            .truncate()
                            .show_tooltip_when_elided(false),
                    )
                    .on_hover_text(caption);
                });
            });
        } else {
            ui.add(
                egui::Label::new(RichText::new(caption).size(11.0).color(p.muted))
                    .truncate()
                    .show_tooltip_when_elided(false),
            )
            .on_hover_text(caption);
        }
    });
}
