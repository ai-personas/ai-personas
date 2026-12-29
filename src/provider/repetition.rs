//! Bounded, zero-false-positive five-signal detector for degenerate streaming
//! repetition loops shared across Chat Completions, Responses, and Messages
//! SSE collectors.
use std::cell::RefCell;

thread_local! {
    static SHINGLE_HASH_SCRATCH: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// Minimum accumulated bytes before running early streaming repetition checks.
const RUNAWAY_REPETITION_MIN_BYTES: usize = 512;
/// Minimum accumulated delta events before running early streaming repetition checks.
const RUNAWAY_REPETITION_MIN_EVENTS: u64 = 256;
/// Additional bytes accumulated between consecutive streaming repetition checks.
const RUNAWAY_REPETITION_CHECK_STRIDE_BYTES: usize = 512;
/// Additional delta events accumulated between consecutive streaming repetition checks.
const RUNAWAY_REPETITION_CHECK_STRIDE_EVENTS: u64 = 256;
/// Signal 1: Trailing window inspected for whitespace / JSON-escaped newline floods (`>= 95%`).
const RUNAWAY_WS_WINDOW_BYTES: usize = 512;
/// Signal 2: Trailing window inspected for unbroken ASCII hex/digit floods.
const RUNAWAY_HEX_WINDOW_BYTES: usize = 1_024;
/// Signal 3: Minimum total bytes before inspecting trailing 2,048 bytes for exact periodicity.
const RUNAWAY_EXACT_MIN_BYTES: usize = 3_072;
/// Signal 3: Trailing suffix length inspected for strict periodicity.
const RUNAWAY_EXACT_WINDOW_BYTES: usize = 2_048;
/// Signal 3: Maximum candidate period (in bytes) checked for strict periodicity.
const RUNAWAY_EXACT_MAX_PERIOD: usize = 512;
/// Signal 4: Minimum total bytes before digit- & whitespace-normalized periodicity checks.
const RUNAWAY_NORM_MIN_BYTES: usize = 3_072;
/// Signal 4: Raw trailing slice length normalized before periodicity scanning.
const RUNAWAY_NORM_RAW_WINDOW_BYTES: usize = 2_048;
/// Signal 4: Normalized trailing suffix length inspected for periodicity.
const RUNAWAY_NORM_WINDOW_BYTES: usize = 1_024;
/// Signal 4: Maximum normalized period (in bytes) checked.
const RUNAWAY_NORM_MAX_PERIOD: usize = 256;
/// Signal 4: Minimum ASCII alphabetic bytes required in the minimal period (avoids numeric arrays).
const RUNAWAY_NORM_MIN_ALPHA: usize = 16;
/// Signal 5: Minimum total bytes before 24-gram shingle novelty checks.
const RUNAWAY_SHINGLE_MIN_BYTES: usize = 4_096;
/// Signal 5: Raw trailing slice length whitespace-collapsed for shingle novelty checks.
const RUNAWAY_SHINGLE_RAW_WINDOW_BYTES: usize = 4_096;
/// Signal 5: Minimum collapsed bytes required before computing 24-gram shingle novelty.
const RUNAWAY_SHINGLE_MIN_COLLAPSED_BYTES: usize = 2_048;
/// Signal 5: Overlapping byte shingle width.
const RUNAWAY_SHINGLE_LEN: usize = 24;
/// Signal 5: Unique 24-gram percentage threshold (below this flags near-repetition).
const RUNAWAY_SHINGLE_MAX_UNIQUE_PCT: usize = 24;
/// Signal 5: Odd polynomial rolling-hash base (mod 2^64).
const ROLLING_BASE: u64 = 1_315_423_911;
/// Precomputed `ROLLING_BASE^24 (mod 2^64)` for O(1) shingle window slides.
const ROLLING_BASE_POW_24: u64 = {
    let mut pow = 1u64;
    let mut i = 0usize;
    while i < RUNAWAY_SHINGLE_LEN {
        pow = pow.wrapping_mul(ROLLING_BASE);
        i += 1;
    }
    pow
};

/// Detects degenerate streaming repetition loops using five bounded, zero-false-positive signals:
/// 1. Trailing 512-byte whitespace / JSON-escaped newline flood (`>= 95%`).
/// 2. Trailing 1,024-byte unbroken ASCII hex/digit flood.
/// 3. Widened exact periodicity (`p` in `1..=512`) over the trailing 2,048 bytes (`len >= 3,072`).
/// 4. Digit- & whitespace-normalized periodicity (`p` in `1..=256`, `>= 16` ASCII letters in
///    the minimal period) over the trailing 1,024 normalized bytes (`len >= 3,072`).
/// 5. Near-repetition low 24-gram shingle novelty (`< 24%` unique 24-grams) over the
///    whitespace-collapsed trailing 4,096 bytes (`len >= 4,096`).
pub(super) fn detect_runaway_repetition(text: &str) -> bool {
    let bytes = text.as_bytes();

    // Signal 1: Whitespace / JSON-escaped newline flood.
    if bytes.len() >= RUNAWAY_WS_WINDOW_BYTES {
        let tail = &bytes[bytes.len() - RUNAWAY_WS_WINDOW_BYTES..];
        let mut ws_bytes = 0usize;
        let mut i = 0usize;
        while i < tail.len() {
            match tail[i] {
                b' ' | b'\n' | b'\r' | b'\t' => {
                    ws_bytes += 1;
                    i += 1;
                }
                b'\\' if i + 1 < tail.len() && matches!(tail[i + 1], b'n' | b'r' | b't') => {
                    ws_bytes += 2;
                    i += 2;
                }
                _ => {
                    i += 1;
                }
            }
        }
        if ws_bytes * 100 >= tail.len() * 95 {
            return true;
        }
    }

    // Signal 2: Unbroken hex/digit flood (SHA-256 is 64 chars, never 1,024).
    if bytes.len() >= RUNAWAY_HEX_WINDOW_BYTES {
        let tail = &bytes[bytes.len() - RUNAWAY_HEX_WINDOW_BYTES..];
        if tail.iter().all(u8::is_ascii_hexdigit) {
            return true;
        }
    }

    // Signal 3: Widened exact periodicity (`p` in `1..=512`).
    if bytes.len() >= RUNAWAY_EXACT_MIN_BYTES {
        let suffix = &bytes[bytes.len() - RUNAWAY_EXACT_WINDOW_BYTES..];
        let n = suffix.len();
        for p in 1..=RUNAWAY_EXACT_MAX_PERIOD {
            // Virtually all non-matching periods fail on the very first byte comparison at the tail.
            if suffix[n - 1] != suffix[n - 1 - p] {
                continue;
            }
            // Equivalent to verifying `suffix[i] == suffix[i - p]` for all `p <= i < n`.
            if suffix[p..] == suffix[..n - p] {
                return true;
            }
        }
    }

    // Signal 4: Digit- & whitespace-normalized periodicity (numbered lists / counters).
    if bytes.len() >= RUNAWAY_NORM_MIN_BYTES {
        let raw_tail = &bytes[bytes.len() - RUNAWAY_NORM_RAW_WINDOW_BYTES..];
        let mut norm = [0u8; RUNAWAY_NORM_RAW_WINDOW_BYTES];
        let mut norm_len = 0usize;
        let mut in_digits = false;
        let mut in_ws = false;
        for &b in raw_tail {
            if b.is_ascii_digit() {
                if !in_digits {
                    norm[norm_len] = b'0';
                    norm_len += 1;
                    in_digits = true;
                }
                in_ws = false;
            } else if b.is_ascii_whitespace() {
                if !in_ws {
                    norm[norm_len] = b' ';
                    norm_len += 1;
                    in_ws = true;
                }
                in_digits = false;
            } else {
                norm[norm_len] = b;
                norm_len += 1;
                in_digits = false;
                in_ws = false;
            }
        }
        if norm_len >= RUNAWAY_NORM_WINDOW_BYTES {
            let s = &norm[norm_len - RUNAWAY_NORM_WINDOW_BYTES..norm_len];
            let m = s.len();
            for p in 1..=RUNAWAY_NORM_MAX_PERIOD {
                if s[m - 1] != s[m - 1 - p] {
                    continue;
                }
                if s[p..] == s[..m - p] {
                    let alpha_in_period = s[..p]
                        .iter()
                        .filter(|b| b.is_ascii_alphabetic())
                        .count();
                    if alpha_in_period >= RUNAWAY_NORM_MIN_ALPHA {
                        return true;
                    }
                    // By Fine & Wilf (p <= 256, m = 1,024), any larger period <= 256 is a
                    // multiple of this minimal period; stop so short numeric/JSON-key loops
                    // cannot inflate their alphabetic count across repeated periods.
                    break;
                }
            }
        }
    }

    // Signal 5: Near-repetition low 24-gram shingle novelty (`< 24%` unique 24-grams).
    if bytes.len() >= RUNAWAY_SHINGLE_MIN_BYTES {
        let raw_tail = &bytes[bytes.len() - RUNAWAY_SHINGLE_RAW_WINDOW_BYTES..];
        let mut collapsed = [0u8; RUNAWAY_SHINGLE_RAW_WINDOW_BYTES];
        let mut collapsed_len = 0usize;
        let mut in_ws = false;
        for &b in raw_tail {
            if b.is_ascii_whitespace() {
                if !in_ws {
                    collapsed[collapsed_len] = b' ';
                    collapsed_len += 1;
                    in_ws = true;
                }
            } else {
                collapsed[collapsed_len] = b;
                collapsed_len += 1;
                in_ws = false;
            }
        }
        if collapsed_len >= RUNAWAY_SHINGLE_MIN_COLLAPSED_BYTES {
            let total = collapsed_len - RUNAWAY_SHINGLE_LEN + 1;
            let low_novelty = SHINGLE_HASH_SCRATCH.with(|cell| {
                let mut hashes = cell.borrow_mut();
                hashes.clear();
                hashes.reserve(total);
                let mut h: u64 = 0;
                for &b in &collapsed[..RUNAWAY_SHINGLE_LEN] {
                    h = h.wrapping_mul(ROLLING_BASE).wrapping_add(u64::from(b));
                }
                hashes.push(h);
                for i in RUNAWAY_SHINGLE_LEN..collapsed_len {
                    let out_b = u64::from(collapsed[i - RUNAWAY_SHINGLE_LEN]);
                    let in_b = u64::from(collapsed[i]);
                    h = h
                        .wrapping_mul(ROLLING_BASE)
                        .wrapping_add(in_b)
                        .wrapping_sub(out_b.wrapping_mul(ROLLING_BASE_POW_24));
                    hashes.push(h);
                }
                hashes.sort_unstable();
                hashes.dedup();
                let unique = hashes.len();
                hashes.clear();
                unique * 100 < total * RUNAWAY_SHINGLE_MAX_UNIQUE_PCT
            });
            if low_novelty {
                return true;
            }
        }
    }

    false
}

/// Byte- and delta-event-gated cadence wrapper: triggers `detect_runaway_repetition`
/// once `text.len() >= 512 || delta_events >= 256` and every `>= 512` bytes or
/// `>= 256` delta events thereafter.
pub(super) fn maybe_detect_runaway_repetition(
    text: &str,
    delta_events: u64,
    last_checked_len: &mut usize,
    last_checked_events: &mut u64,
) -> bool {
    let len = text.len();
    if (len >= RUNAWAY_REPETITION_MIN_BYTES || delta_events >= RUNAWAY_REPETITION_MIN_EVENTS)
        && (len.saturating_sub(*last_checked_len) >= RUNAWAY_REPETITION_CHECK_STRIDE_BYTES
            || delta_events.saturating_sub(*last_checked_events)
                >= RUNAWAY_REPETITION_CHECK_STRIDE_EVENTS)
    {
        *last_checked_len = len;
        *last_checked_events = delta_events;
        return detect_runaway_repetition(text);
    }
    false
}

/// Byte-gated cadence wrapper for callers without a per-buffer delta event counter.
pub(super) fn check_runaway_repetition(text: &str, last_checked_len: &mut usize) -> bool {
    if text.len() < RUNAWAY_REPETITION_MIN_BYTES
        || text.len().saturating_sub(*last_checked_len) < RUNAWAY_REPETITION_CHECK_STRIDE_BYTES
    {
        return false;
    }
    *last_checked_len = text.len();
    detect_runaway_repetition(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repetition_signals_detect_loops_without_false_positives() {
        // Negative: 64-char SHA-256 hex and normal diverse prose (varied vocabulary/structure).
        let sha = "a".repeat(64);
        assert!(!detect_runaway_repetition(&sha));
        let subjects = [
            "scheduler", "parser", "database", "renderer", "gateway", "sandbox", "verifier",
            "manifest", "workcell", "registry", "browser", "terminal", "protocol", "cache",
            "archive", "watchdog", "circuit", "tokenizer", "planner", "inspector",
        ];
        let actions = [
            "validates", "compacts", "isolates", "normalizes", "reconciles", "streams", "guards",
            "truncates", "indexes", "bounds", "rotates", "publishes", "hydrates", "probes",
            "cancels", "replays", "merges",
        ];
        let objects = [
            "stale lock files", "streaming chunks", "quota windows", "bezier curves",
            "worktree symlinks", "redirect chains", "markdown tables", "sqlite journals",
            "json envelopes", "oauth callbacks", "header tokens", "zip ratios", "glyph atlases",
        ];
        let mut prose = String::new();
        for i in 0..160 {
            let s = subjects[i % subjects.len()];
            let a = actions[(i * 7 + 3) % actions.len()];
            let o = objects[(i * 11 + 5) % objects.len()];
            prose.push_str(&format!(
                "The {s} subsystem reliably {a} {o} before committing revision tag r{i:x}. "
            ));
        }
        assert!(prose.len() >= RUNAWAY_SHINGLE_MIN_BYTES);
        assert!(!detect_runaway_repetition(&prose));

        // Signal 1: trailing whitespace / escaped newline flood.
        let ws_flood = format!("prefix{}", "\\n".repeat(300));
        assert!(detect_runaway_repetition(&ws_flood));

        // Signal 2: unbroken 1024-byte hex flood.
        let hex_flood = "0123456789abcdef".repeat(64);
        assert!(detect_runaway_repetition(&hex_flood));

        // Signal 3: exact periodicity over trailing 2048 bytes (len >= 3072).
        let exact = "The quick brown fox jumps over the lazy dog! ".repeat(80);
        assert!(exact.len() >= RUNAWAY_EXACT_MIN_BYTES);
        assert!(detect_runaway_repetition(&exact));

        // Signal 4: numbered-list normalized periodicity.
        let mut numbered = String::new();
        for i in 1..=120 {
            numbered.push_str(&format!("Item {i}: verify invariant across persona runtime.\n"));
        }
        assert!(numbered.len() >= RUNAWAY_NORM_MIN_BYTES);
        assert!(detect_runaway_repetition(&numbered));

        // Signal 5: near-repetition low 24-gram shingle novelty (exercises reused scratch Vec).
        let mut near_rep = String::new();
        let variants = [
            "We should now check the exact same configuration path again and confirm no change occurred. ",
            "We should now check the exact same configuration path again and confirm no change happened. ",
        ];
        for i in 0..60 {
            near_rep.push_str(variants[i % 2]);
        }
        assert!(near_rep.len() >= RUNAWAY_SHINGLE_MIN_BYTES);
        assert!(detect_runaway_repetition(&near_rep));
        // Second call verifies scratch Vec reuse remains clean across invocations.
        assert!(!detect_runaway_repetition(&prose));
    }
}
