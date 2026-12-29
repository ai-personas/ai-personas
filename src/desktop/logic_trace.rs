//! A data-only reader for digital Value Change Dump files. Keep assignments in
//! file order: two records at the same tick need not describe the same state.
use super::native_preview::Cancellation;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, str::SplitAsciiWhitespace};

#[path = "logic_trace/view.rs"]
mod view;
pub(super) use view::View;
pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_RECORDS: usize = 131_072;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Radix {
    #[default]
    Hex,
    Bin,
    Dec,
}

impl Radix {
    fn label(self) -> &'static str {
        match self {
            Self::Bin => "Bin",
            Self::Hex => "Hex",
            Self::Dec => "Dec",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BitClass {
    Unrecorded,
    Unknown,
    HighZ,
    Zero,
    One,
    Bus,
}

fn classify_bits(bits: &str, width: usize) -> BitClass {
    if bits.is_empty() || bits == "not recorded" {
        return BitClass::Unrecorded;
    }
    if bits.bytes().any(|b| b == b'x' || b == b'X') {
        return BitClass::Unknown;
    }
    if bits.bytes().any(|b| b == b'z' || b == b'Z') {
        return BitClass::HighZ;
    }
    if width <= 1 {
        if bits.as_bytes().first() == Some(&b'1') {
            BitClass::One
        } else {
            BitClass::Zero
        }
    } else {
        BitClass::Bus
    }
}

fn format_bits(bits: &str, width: usize, radix: Radix) -> String {
    if bits.is_empty() || bits == "not recorded" {
        return "—".into();
    }
    if width <= 1 {
        return bits.to_ascii_uppercase();
    }
    match radix {
        Radix::Bin => {
            let n = bits.len();
            let mut out = String::with_capacity(n + n / 4 + 2);
            out.push_str("0b");
            for (i, ch) in bits.chars().enumerate() {
                if i > 0 && (n - i).is_multiple_of(4) {
                    out.push('_');
                }
                out.push(ch);
            }
            out
        }
        Radix::Hex => {
            let rem = bits.len() % 4;
            let pad = if rem == 0 { 0 } else { 4 - rem };
            let lead = match bits.as_bytes()[0] {
                b'x' | b'X' => b'x',
                b'z' | b'Z' => b'z',
                _ => b'0',
            };
            let mut padded = Vec::with_capacity(bits.len() + pad);
            for _ in 0..pad {
                padded.push(lead);
            }
            padded.extend_from_slice(bits.as_bytes());
            let mut out = String::with_capacity(2 + padded.len() / 4);
            out.push_str("0x");
            for nibble in padded.chunks_exact(4) {
                if nibble.iter().any(|&b| b == b'x' || b == b'X') {
                    out.push('X');
                } else if nibble.iter().any(|&b| b == b'z' || b == b'Z') {
                    out.push('Z');
                } else {
                    let mut val = 0u8;
                    for &b in nibble {
                        val = (val << 1) | u8::from(b == b'1');
                    }
                    let ch = if val < 10 {
                        (b'0' + val) as char
                    } else {
                        (b'A' + (val - 10)) as char
                    };
                    out.push(ch);
                }
            }
            out
        }
        Radix::Dec => {
            if bits.bytes().any(|b| b == b'x' || b == b'X') {
                return "X".into();
            }
            if bits.bytes().any(|b| b == b'z' || b == b'Z') {
                return "Z".into();
            }
            if bits.len() <= 128 {
                let mut val = 0u128;
                for b in bits.bytes() {
                    val = (val << 1) | u128::from(b == b'1');
                }
                val.to_string()
            } else {
                let mut digits = vec![0u8];
                for b in bits.bytes() {
                    let mut carry = u8::from(b == b'1');
                    for d in &mut digits {
                        let v = (*d << 1) + carry;
                        *d = v % 10;
                        carry = v / 10;
                    }
                    if carry > 0 {
                        digits.push(carry);
                    }
                }
                digits
                    .into_iter()
                    .rev()
                    .map(|d| (b'0' + d) as char)
                    .collect()
            }
        }
    }
}

struct Declaration {
    scope: String,
    leaf: String,
    path: String,
    kind: String,
    signal: usize,
}
struct Signal {
    code: String,
    width: usize,
    primary: usize,
    records: Vec<usize>,
}
struct Record {
    tick: u64,
    signal: usize,
    value: Box<str>,
}
pub(super) struct Trace {
    declarations: Vec<Declaration>,
    signals: Vec<Signal>,
    records: Vec<Record>,
    scale: Option<(u8, &'static str)>,
    last_tick: u64,
    digest: String,
    source: String,
}

type Words<'a> = SplitAsciiWhitespace<'a>;
fn word<'a>(w: &mut Words<'a>) -> Result<&'a str, String> {
    w.next().ok_or_else(|| "Truncated VCD statement.".into())
}
fn end(w: &mut Words<'_>) -> Result<(), String> {
    if word(w)? != "$end" {
        return Err("Expected a VCD $end delimiter.".into());
    }
    Ok(())
}
fn name<'a>(w: &mut Words<'a>) -> Result<&'a str, String> {
    let s = word(w)?;
    if s.len() > 256 || !s.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("Unsupported or oversized VCD identifier.".into());
    }
    Ok(s)
}
fn scale(w: &mut Words<'_>) -> Result<(u8, &'static str), String> {
    let first = word(w)?;
    let (n, unit) = first.split_at(first.bytes().take_while(u8::is_ascii_digit).count());
    let n = match n {
        "1" => 1,
        "10" => 10,
        "100" => 100,
        _ => return Err("Invalid VCD timescale multiplier.".into()),
    };
    let unit = match if unit.is_empty() { word(w)? } else { unit } {
        "s" => "s",
        "ms" => "ms",
        "us" => "µs",
        "ns" => "ns",
        "ps" => "ps",
        "fs" => "fs",
        _ => return Err("Unknown VCD timescale unit.".into()),
    };
    end(w)?;
    Ok((n, unit))
}
fn suffix(w: &mut Words<'_>) -> Result<String, String> {
    let mut range = String::new();
    loop {
        let s = word(w)?;
        if s == "$end" {
            break;
        }
        if range.len() + s.len() > 64 {
            return Err("Oversized VCD reference range.".into());
        }
        range.push_str(s);
    }
    if !range.is_empty() {
        let inside = range
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or("");
        if inside.split(':').count() > 2 || !inside.split(':').all(|s| s.parse::<i64>().is_ok()) {
            return Err("Unsupported VCD reference range.".into());
        }
    }
    Ok(range)
}
impl Trace {
    pub(super) fn read(bytes: &[u8], cancel: &Cancellation) -> Result<Self, String> {
        if bytes.len() > MAX_BYTES {
            return Err("VCD timing preview limit: 8 MiB.".into());
        }
        let text = std::str::from_utf8(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
            .map_err(|_| "Cannot decode the VCD text.")?;
        let mut w = text.split_ascii_whitespace();
        let mut declarations = Vec::new();
        let mut signals: Vec<Signal> = Vec::new();
        let mut records = Vec::new();
        let mut ids: HashMap<&str, usize> = HashMap::new();
        let mut scopes = Vec::new();
        let mut timescale = None;
        let mut tick = 0;
        let mut definitions = true;
        let mut dump = false;
        while let Some(s) = w.next() {
            if cancel.is_cancelled() {
                return Err("Preview cancelled.".into());
            }
            if s == "$comment" || (definitions && matches!(s, "$date" | "$version")) {
                if !w.any(|s| s == "$end") {
                    return Err("Unterminated VCD declaration or comment.".into());
                }
            } else if definitions {
                match s {
                    "$scope" => {
                        if scopes.len() == 32 {
                            return Err("VCD preview limit: 32 nested scopes.".into());
                        }
                        let _kind = name(&mut w)?;
                        scopes.push(name(&mut w)?);
                        end(&mut w)?;
                    }
                    "$upscope" => {
                        scopes.pop().ok_or("Unexpected VCD $upscope.")?;
                        end(&mut w)?;
                    }
                    "$timescale" if timescale.is_none() => timescale = Some(scale(&mut w)?),
                    "$var" => {
                        if declarations.len() == 4096 {
                            return Err("VCD preview limit: 4,096 declarations.".into());
                        }
                        let kind = word(&mut w)?;
                        if !matches!(
                            kind,
                            "wire"
                                | "reg"
                                | "logic"
                                | "integer"
                                | "time"
                                | "parameter"
                                | "bit"
                                | "tri"
                                | "tri0"
                                | "tri1"
                                | "triand"
                                | "trior"
                                | "trireg"
                                | "wand"
                                | "wor"
                                | "supply0"
                                | "supply1"
                        ) {
                            return Err("This VCD contains an unsupported variable type; only digital state is displayed.".into());
                        }
                        let width = word(&mut w)?
                            .parse::<usize>()
                            .map_err(|_| "Invalid VCD variable width.")?;
                        if !(1..=256).contains(&width) {
                            return Err(
                                "VCD preview supports digital widths from 1 to 256 bits.".into()
                            );
                        }
                        let code = name(&mut w)?;
                        let local = name(&mut w)?;
                        let range = suffix(&mut w)?;
                        let scope = scopes.join(".");
                        let mut leaf = String::with_capacity(local.len() + range.len());
                        leaf.push_str(local);
                        leaf.push_str(&range);
                        let mut path = scope.clone();
                        if !path.is_empty() {
                            path.push('.');
                        }
                        path.push_str(&leaf);
                        if path.len() > 1024 {
                            return Err("VCD signal path exceeds the preview limit.".into());
                        }
                        let signal = *ids.entry(code).or_insert_with(|| {
                            signals.push(Signal {
                                code: code.into(),
                                width,
                                primary: declarations.len(),
                                records: Vec::new(),
                            });
                            signals.len() - 1
                        });
                        if signals[signal].width != width {
                            return Err("VCD aliases have inconsistent widths.".into());
                        }
                        declarations.push(Declaration {
                            scope,
                            leaf,
                            path,
                            kind: kind.into(),
                            signal,
                        });
                    }
                    "$enddefinitions" if scopes.is_empty() => {
                        end(&mut w)?;
                        definitions = false;
                    }
                    _ => return Err("Unsupported or out-of-order VCD declaration.".into()),
                }
            } else if let Some(time) = s.strip_prefix('#') {
                let next = time.parse::<u64>().map_err(|_| "Invalid VCD timestamp.")?;
                if dump || !time.bytes().all(|b| b.is_ascii_digit()) || next < tick {
                    return Err("Invalid or decreasing VCD timestamp.".into());
                }
                tick = next;
            } else if matches!(s, "$dumpvars" | "$dumpall") && !dump {
                dump = true;
            } else if s == "$end" && dump {
                dump = false;
            } else {
                // Do not bridge a recording gap or silently discard unsupported values.
                let (code, value, scalar) = match s.as_bytes()[0] {
                    b'b' | b'B' => (word(&mut w)?, &s[1..], false),
                    b'0' | b'1' | b'x' | b'X' | b'z' | b'Z' => (&s[1..], &s[..1], true),
                    _ => {
                        return Err(
                            "Unsupported VCD value or dump directive; no partial timing shown."
                                .into(),
                        )
                    }
                };
                let signal = *ids
                    .get(code)
                    .ok_or("VCD assignment uses an undeclared identifier.")?;
                let sig = &mut signals[signal];
                if value.is_empty()
                    || value.len() > sig.width
                    || (scalar && sig.width != 1)
                    || !value
                        .bytes()
                        .all(|b| matches!(b.to_ascii_lowercase(), b'0' | b'1' | b'x' | b'z'))
                {
                    return Err("Invalid or over-width VCD logic value.".into());
                }
                if records.len() == MAX_RECORDS {
                    return Err("VCD preview limit: 131,072 assignments.".into());
                }
                sig.records.push(records.len());
                records.push(Record {
                    tick,
                    signal,
                    value: value.to_ascii_lowercase().into_boxed_str(),
                });
            }
        }
        if definitions || dump || declarations.is_empty() {
            return Err("Unfinished or missing VCD declarations or dump block.".into());
        }
        Ok(Self {
            declarations,
            signals,
            records,
            scale: timescale,
            last_tick: tick,
            digest: format!("{:x}", Sha256::digest(bytes)),
            source: text.to_owned(),
        })
    }

    fn first_tick(&self) -> u64 {
        self.records.first().map_or(0, |r| r.tick)
    }

    fn time(&self, ticks: i128) -> String {
        let (n, unit) = self.scale.unwrap_or((1, "ticks"));
        format!("{} {unit}", ticks * i128::from(n))
    }

    fn time_delta(&self, start_tick: u64, stop_tick: u64) -> String {
        self.time(i128::from(stop_tick) - i128::from(start_tick))
    }

    fn value(&self, row: usize) -> String {
        let r = &self.records[row];
        let lead = match r.value.as_bytes()[0] {
            b'x' => "x",
            b'z' => "z",
            _ => "0",
        };
        lead.repeat(self.signals[r.signal].width - r.value.len()) + &r.value
    }

    fn state(&self, signal: usize, before_row: usize) -> String {
        let rows = &self.signals[signal].records;
        let end = rows.partition_point(|r| *r < before_row);
        if end == 0 {
            "not recorded".into()
        } else {
            self.value(rows[end - 1])
        }
    }

    fn state_row_at_tick(&self, signal: usize, tick: u64) -> Option<usize> {
        let rows = &self.signals[signal].records;
        let pos = rows.partition_point(|&r| self.records[r].tick <= tick);
        if pos == 0 {
            None
        } else {
            Some(rows[pos - 1])
        }
    }

    fn state_at_tick(&self, signal: usize, tick: u64) -> String {
        match self.state_row_at_tick(signal, tick) {
            Some(row) => self.value(row),
            None => "not recorded".into(),
        }
    }

    fn prev_edge(&self, signal: usize, tick: u64) -> Option<usize> {
        let rows = &self.signals[signal].records;
        let pos = rows.partition_point(|&r| self.records[r].tick < tick);
        if pos == 0 {
            None
        } else {
            Some(rows[pos - 1])
        }
    }

    fn next_edge(&self, signal: usize, tick: u64) -> Option<usize> {
        let rows = &self.signals[signal].records;
        let pos = rows.partition_point(|&r| self.records[r].tick <= tick);
        rows.get(pos).copied()
    }

    fn record_at_tick(&self, tick: u64) -> Option<usize> {
        if self.records.is_empty() {
            return None;
        }
        let pos = self.records.partition_point(|r| r.tick <= tick);
        Some(pos.saturating_sub(1))
    }

    fn assignment(&self, row: usize) -> String {
        let r = &self.records[row];
        let sig = &self.signals[r.signal];
        format!(
            "#{} · {} · {} [{}]: {} → {}",
            row + 1,
            self.time(r.tick.into()),
            self.declarations[sig.primary].path,
            sig.code,
            self.state(r.signal, row),
            self.value(row)
        )
    }

    fn interval(&self, start: usize, stop: usize) -> String {
        self.time(i128::from(self.records[stop].tick) - i128::from(self.records[start].tick))
    }

    fn report_with_ticks(
        &self,
        file: &str,
        row: usize,
        cursor_tick: u64,
        reference: Option<usize>,
        ref_tick: Option<u64>,
        radix: Radix,
    ) -> String {
        let mut out = format!(
            "{file}\nSHA-256: {}\nVCD · {} · Radix: {}\nCursor time: {}\n",
            self.digest,
            self.scale.map_or_else(
                || "timescale not declared".to_owned(),
                |_| format!("1 tick = {}", self.time(1))
            ),
            radix.label(),
            self.time(cursor_tick.into()),
        );
        if row < self.records.len() {
            out.push_str(&format!("Cursor record: {}\n", self.assignment(row)));
        }
        if let Some(rt) = ref_tick {
            out.push_str(&format!(
                "Reference time: {}\nΔt (Cursor − Reference): {}\n",
                self.time(rt.into()),
                self.time_delta(rt, cursor_tick)
            ));
            if let Some(a) = reference.filter(|&a| a < self.records.len()) {
                out.push_str(&format!("Reference record: {}\n", self.assignment(a)));
            }
        } else if let Some(a) = reference.filter(|&a| a < self.records.len() && row < self.records.len()) {
            out.push_str(&format!(
                "Reference: {}\nCursor − reference: {}\n",
                self.assignment(a),
                self.interval(a, row)
            ));
        }
        out
    }
}
