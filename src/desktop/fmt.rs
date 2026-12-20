//! Shared formatting, truncation, path, ASCII search, hashing, and color helpers
//! for the Persona Studio desktop UI.

use std::borrow::Cow;

/// Standard 64-bit FNV-1a offset basis.
pub const FNV1A_64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// Standard 64-bit FNV-1a prime.
pub const FNV1A_64_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Compact human-readable byte size using conventional binary unit labels
/// (`"0 B"`, `"412 B"`, `"3.4 KB"`, `"12.8 MB"`, `"1.4 GB"`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    const TB: u64 = 1024 * 1024 * 1024 * 1024;
    if bytes >= TB {
        format!("{:.1} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Compact human-readable byte size using IEC binary unit labels
/// (`"0 B"`, `"842 B"`, `"14.2 KiB"`, `"3.40 MiB"`, `"1.20 GiB"`).
pub fn format_bytes_iec(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    const TIB: u64 = 1024 * 1024 * 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else if bytes < GIB {
        format!("{:.2} MiB", bytes as f64 / MIB as f64)
    } else if bytes < TIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{:.2} TiB", bytes as f64 / TIB as f64)
    }
}

/// Formats an unsigned integer with ASCII comma thousands separators (e.g. `12,345`).
pub fn format_count(mut n: u64) -> String {
    // `u64::MAX` has 20 decimal digits and 6 commas (26 ASCII bytes).
    let mut buf = [0_u8; 26];
    let mut pos = buf.len();
    let mut group = 0_u8;
    loop {
        if group == 3 {
            pos -= 1;
            buf[pos] = b',';
            group = 0;
        }
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        group += 1;
        if n == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[pos..])
        .unwrap_or_default()
        .to_owned()
}

/// Formats a comma-separated count paired with its singular or plural noun
/// (e.g. `"1 file"`, `"4 files"`, `"1,234 files"`).
pub fn counted(n: u64, singular: &str, plural: &str) -> String {
    format!(
        "{} {}",
        format_count(n),
        if n == 1 { singular } else { plural }
    )
}

/// Formats a token count compactly for badges and usage dashboards
/// (e.g. `"812"`, `"1.50K"`, `"42.1K"`, `"198.35M"`, `"1.25B"`).
pub fn compact_tokens(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1e6)
    } else if n >= 10_000 {
        format!("{:.1}K", n as f64 / 1e3)
    } else if n >= 1_000 {
        format!("{:.2}K", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

/// Formats an elapsed duration in milliseconds for compact UI badges
/// (e.g. `"<1s"`, `"42ms"`, `"1.4s"`, `"2m 05s"`, `"1h 04m"`).
///
/// `ms == 0` formats as `"<1s"` because second-resolution timestamps report
/// sub-second runs as zero elapsed milliseconds.
pub fn format_elapsed_ms(ms: u64) -> String {
    if ms == 0 {
        "<1s".to_owned()
    } else if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        if ms % 1_000 == 0 {
            format!("{}s", ms / 1_000)
        } else {
            format!("{:.1}s", ms as f64 / 1_000.0)
        }
    } else if ms < 3_600_000 {
        let mins = ms / 60_000;
        let secs = (ms % 60_000) / 1_000;
        format!("{mins}m {secs:02}s")
    } else {
        let hrs = ms / 3_600_000;
        let mins = (ms % 3_600_000) / 60_000;
        format!("{hrs}h {mins:02}m")
    }
}

/// Formats an elapsed duration in whole seconds for compact UI badges
/// (e.g. `"<1s"`, `"42s"`, `"2m"`, `"2m 05s"`, `"1h 04m"`).
pub fn format_elapsed_secs(secs: u64) -> String {
    if secs == 0 {
        "<1s".to_owned()
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem:02}s")
        }
    } else {
        let hrs = secs / 3_600;
        let mins = (secs % 3_600) / 60;
        format!("{hrs}h {mins:02}m")
    }
}

/// Formats a Unix timestamp (seconds) as UTC wall-clock `HH:MM:SS`.
pub fn clock_hms(unix_secs: i64) -> String {
    let day_secs = unix_secs.rem_euclid(86_400);
    let h = day_secs / 3_600;
    let m = (day_secs % 3_600) / 60;
    let s = day_secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// UTF-8 character-safe truncation with a trailing ellipsis (`…`), borrowing `s`
/// without allocating whenever `s` already fits within `max_chars` scalar values.
///
/// The returned string never exceeds `max_chars` Unicode scalar values.
pub fn truncate_chars_cow(s: &str, max_chars: usize) -> Cow<'_, str> {
    if max_chars == 0 {
        return Cow::Borrowed("");
    }
    let mut iter = s.char_indices();
    let keep = max_chars - 1;
    let Some((cut_byte, _)) = iter.nth(keep) else {
        return Cow::Borrowed(s);
    };
    if iter.next().is_none() {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(cut_byte + '…'.len_utf8());
    out.push_str(&s[..cut_byte]);
    out.push('…');
    Cow::Owned(out)
}

/// UTF-8 character-safe truncation with a trailing ellipsis (`…`).
///
/// The returned string never exceeds `max_chars` Unicode scalar values.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    truncate_chars_cow(s, max_chars).into_owned()
}

/// Returns the final path segment (handling both `/` and `\` separators and
/// trimming surrounding whitespace or trailing separators).
pub fn short_path_leaf(path: &str) -> &str {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
}

/// Zero-allocation ASCII case-insensitive substring check.
///
/// Works for any casing of `needle` (does not require pre-lowercasing).
#[inline]
pub fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let nb = needle.as_bytes();
    if nb.is_empty() {
        return true;
    }
    let hb = haystack.as_bytes();
    if nb.len() > hb.len() {
        return false;
    }
    let first = nb[0].to_ascii_lowercase();
    let last_start = hb.len() - nb.len();
    let mut i = 0_usize;
    while i <= last_start {
        if hb[i].to_ascii_lowercase() == first && hb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
            return true;
        }
        i += 1;
    }
    false
}

/// Mixes `bytes` into an existing 64-bit FNV-1a hash accumulator.
#[inline]
pub const fn fnv1a_64_mix(mut hash: u64, bytes: &[u8]) -> u64 {
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(FNV1A_64_PRIME);
        i += 1;
    }
    hash
}

/// Computes the standard 64-bit FNV-1a hash of `bytes`.
#[inline]
pub const fn fnv1a_64(bytes: &[u8]) -> u64 {
    fnv1a_64_mix(FNV1A_64_OFFSET_BASIS, bytes)
}

/// Converts a linear RGB channel value in `[0.0, 1.0]` to an 8-bit sRGB channel
/// using the standard IEC 61966-2-1 transfer function (for OKLCH persona hues).
#[inline]
#[allow(dead_code)]
pub fn linear_to_srgb_u8(v: f32) -> u8 {
    super::theme::linear_to_srgb_u8(v)
}
