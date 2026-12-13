//! Zero-dependency Graphite/Paper syntax highlighting, code galley cache, and `code_view`.
use super::content_digest;
use crate::desktop::theme;
use eframe::egui::{self, Align, Color32, CornerRadius, FontId, Stroke, Ui};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

const MAX_CODE_GALLEY_CACHE_ENTRIES: usize = 64;
const MAX_CODE_GALLEY_SINGLE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CODE_GALLEY_TOTAL_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum SyntaxFamily {
    Json,
    HashComments,
    CStyle,
    Markup,
    Markdown,
    SExpr,
    Sql,
    CamTrace,
    Plain,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct SyntaxMode {
    family: SyntaxFamily,
    char_single_quotes: bool,
    is_rust: bool,
}

pub(super) fn ascii_lower_stack<'a>(input: &str, buf: &'a mut [u8; 16]) -> Option<&'a str> {
    let bytes = input.trim().as_bytes();
    if bytes.len() > buf.len() || !bytes.is_ascii() {
        return None;
    }
    for (dst, &src) in buf.iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    std::str::from_utf8(&buf[..bytes.len()]).ok()
}

impl SyntaxMode {
    fn from_language(language: &str) -> Self {
        let mut buf = [0_u8; 16];
        let Some(norm) = ascii_lower_stack(language, &mut buf) else {
            return Self {
                family: SyntaxFamily::Plain,
                char_single_quotes: false,
                is_rust: false,
            };
        };
        let family = match norm {
            "json" | "jsonl" | "geojson" | "kicad_pro" => SyntaxFamily::Json,
            "py" | "python" | "sh" | "bash" | "zsh" | "fish" | "toml" | "yaml" | "yml" | "ini"
            | "cfg" | "conf" | "env" | "makefile" | "mk" | "cmake" | "dockerfile" | "r" | "rb"
            | "pl" | "nix" | "tf" => SyntaxFamily::HashComments,
            "rs" | "rust" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "js" | "jsx"
            | "mjs" | "cjs" | "ts" | "tsx" | "java" | "go" | "cs" | "swift" | "kt" | "zig"
            | "glsl" | "wgsl" | "css" | "scss" | "v" | "sv" | "vh" | "ld" | "s" | "asm" => {
                SyntaxFamily::CStyle
            }
            "html" | "htm" | "xml" | "svg" | "xaml" | "plist" | "kicad_wks" => SyntaxFamily::Markup,
            "md" | "markdown" | "mdx" | "mkd" => SyntaxFamily::Markdown,
            "kicad_sch" | "kicad_pcb" | "kicad_mod" | "kicad_sym" | "lisp" | "scm" | "clj"
            | "sexp" => SyntaxFamily::SExpr,
            "sql" => SyntaxFamily::Sql,
            "gbr" | "ger" | "gerber" | "gtl" | "gbl" | "gts" | "gbs" | "gto" | "gbo" | "gtp"
            | "gbp" | "gko" | "gml" | "gm1" | "drl" | "xln" | "exc" | "vcd" | "spice" | "cir"
            | "sp" | "net" => SyntaxFamily::CamTrace,
            _ => SyntaxFamily::Plain,
        };
        let char_single_quotes = matches!(
            norm,
            "rs" | "rust"
                | "c"
                | "h"
                | "cc"
                | "cpp"
                | "cxx"
                | "hpp"
                | "hh"
                | "java"
                | "go"
                | "cs"
                | "zig"
                | "v"
                | "sv"
                | "vh"
        );
        let is_rust = matches!(norm, "rs" | "rust");
        Self {
            family,
            char_single_quotes,
            is_rust,
        }
    }
}

pub(super) fn language_label_cow(language: &str) -> Cow<'static, str> {
    let mut buf = [0_u8; 16];
    if let Some(norm) = ascii_lower_stack(language, &mut buf) {
        let label = match norm {
            "" | "txt" | "text" => Some("TEXT"),
            "rs" | "rust" => Some("RUST"),
            "py" | "python" => Some("PYTHON"),
            "c" => Some("C"),
            "h" => Some("C HEADER"),
            "cc" | "cpp" | "cxx" => Some("C++"),
            "hpp" | "hh" => Some("C++ HEADER"),
            "js" | "mjs" | "cjs" => Some("JAVASCRIPT"),
            "ts" => Some("TYPESCRIPT"),
            "tsx" => Some("TSX"),
            "jsx" => Some("JSX"),
            "json" | "jsonl" => Some("JSON"),
            "md" | "markdown" | "mkd" => Some("MARKDOWN"),
            "mdx" => Some("MDX"),
            "sh" | "bash" | "zsh" => Some("SHELL"),
            "toml" => Some("TOML"),
            "yaml" | "yml" => Some("YAML"),
            "sql" => Some("SQL"),
            "html" | "htm" => Some("HTML"),
            "xml" => Some("XML"),
            "svg" => Some("SVG"),
            "mermaid" | "mmd" => Some("MERMAID"),
            "dot" | "graphviz" | "gv" => Some("GRAPHVIZ"),
            "csv" => Some("CSV"),
            "tsv" => Some("TSV"),
            "kicad_sch" => Some("KICAD SCH"),
            "kicad_pcb" => Some("KICAD PCB"),
            "kicad_pro" => Some("KICAD PRO"),
            "vcd" => Some("VCD TRACE"),
            "cir" | "sp" | "spice" => Some("SPICE"),
            _ => None,
        };
        if let Some(static_label) = label {
            return Cow::Borrowed(static_label);
        }
    }
    Cow::Owned(
        language
            .trim()
            .chars()
            .take(12)
            .flat_map(char::to_uppercase)
            .collect(),
    )
}

pub(crate) fn language_label(language: &str) -> String {
    language_label_cow(language).into_owned()
}

#[derive(Clone, Copy)]
struct SyntaxColors {
    plain: Color32,
    comment: Color32,
    keyword: Color32,
    string: Color32,
    number: Color32,
    type_or_key: Color32,
    punct: Color32,
}

impl SyntaxColors {
    fn new(p: theme::Palette, dark: bool) -> Self {
        let bg = p.field;
        let type_seed = if dark {
            Color32::from_rgb(132, 186, 240)
        } else {
            theme::BLUE
        };
        Self {
            plain: p.ink_on(p.text, bg),
            comment: p.ink_on(p.muted, bg),
            keyword: p.ink_on(p.accent, bg),
            string: p.ink_on(theme::GREEN, bg),
            number: p.ink_on(p.amber, bg),
            type_or_key: p.ink_on(type_seed, bg),
            punct: p.ink_on(
                p.muted
                    .lerp_to_gamma(p.text, if dark { 0.30_f32 } else { 0.25_f32 }),
                bg,
            ),
        }
    }
}

fn is_keyword(family: SyntaxFamily, word: &str) -> bool {
    match family {
        SyntaxFamily::Json => matches!(word, "true" | "false" | "null"),
        SyntaxFamily::Sql => {
            let bytes = word.as_bytes();
            if bytes.len() > 8 || !bytes.is_ascii() {
                return false;
            }
            let mut upper = [0_u8; 8];
            for (dst, &src) in upper.iter_mut().zip(bytes) {
                *dst = src.to_ascii_uppercase();
            }
            matches!(
                &upper[..bytes.len()],
                b"SELECT"
                    | b"FROM"
                    | b"WHERE"
                    | b"JOIN"
                    | b"LEFT"
                    | b"RIGHT"
                    | b"INNER"
                    | b"OUTER"
                    | b"ON"
                    | b"AS"
                    | b"CREATE"
                    | b"TABLE"
                    | b"INDEX"
                    | b"INSERT"
                    | b"INTO"
                    | b"VALUES"
                    | b"UPDATE"
                    | b"SET"
                    | b"DELETE"
                    | b"ORDER"
                    | b"GROUP"
                    | b"BY"
                    | b"HAVING"
                    | b"LIMIT"
                    | b"OFFSET"
                    | b"AND"
                    | b"OR"
                    | b"NOT"
                    | b"NULL"
                    | b"IS"
                    | b"IN"
                    | b"DISTINCT"
                    | b"PRIMARY"
                    | b"KEY"
                    | b"BEGIN"
                    | b"COMMIT"
                    | b"PRAGMA"
            )
        }
        SyntaxFamily::HashComments => matches!(
            word,
            "def"
                | "class"
                | "import"
                | "from"
                | "as"
                | "return"
                | "yield"
                | "if"
                | "elif"
                | "else"
                | "for"
                | "while"
                | "in"
                | "not"
                | "and"
                | "or"
                | "with"
                | "try"
                | "except"
                | "finally"
                | "raise"
                | "pass"
                | "break"
                | "continue"
                | "lambda"
                | "async"
                | "await"
                | "True"
                | "False"
                | "None"
                | "true"
                | "false"
                | "null"
                | "then"
                | "fi"
                | "do"
                | "done"
                | "case"
                | "esac"
                | "export"
                | "local"
                | "function"
                | "set"
        ),
        SyntaxFamily::CStyle => matches!(
            word,
            "fn" | "let"
                | "mut"
                | "const"
                | "static"
                | "pub"
                | "struct"
                | "enum"
                | "trait"
                | "impl"
                | "type"
                | "mod"
                | "use"
                | "crate"
                | "super"
                | "self"
                | "Self"
                | "if"
                | "else"
                | "match"
                | "for"
                | "while"
                | "loop"
                | "in"
                | "break"
                | "continue"
                | "return"
                | "async"
                | "await"
                | "where"
                | "unsafe"
                | "extern"
                | "ref"
                | "move"
                | "as"
                | "true"
                | "false"
                | "void"
                | "int"
                | "uint"
                | "char"
                | "short"
                | "long"
                | "float"
                | "double"
                | "signed"
                | "unsigned"
                | "volatile"
                | "typedef"
                | "sizeof"
                | "switch"
                | "case"
                | "default"
                | "do"
                | "inline"
                | "register"
                | "restrict"
                | "bool"
                | "NULL"
                | "nullptr"
                | "class"
                | "public"
                | "private"
                | "protected"
                | "virtual"
                | "override"
                | "template"
                | "namespace"
                | "auto"
                | "new"
                | "delete"
                | "var"
                | "function"
                | "export"
                | "import"
                | "from"
                | "try"
                | "catch"
                | "throw"
                | "finally"
                | "interface"
                | "package"
                | "func"
                | "defer"
                | "go"
                | "chan"
                | "select"
        ),
        _ => false,
    }
}

fn is_primitive_type(word: &str) -> bool {
    matches!(
        word,
        "u8" | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "f32"
            | "f64"
            | "str"
            | "String"
            | "Vec"
            | "Option"
            | "Result"
            | "uint8_t"
            | "uint16_t"
            | "uint32_t"
            | "uint64_t"
            | "int8_t"
            | "int16_t"
            | "int32_t"
            | "int64_t"
            | "size_t"
            | "ssize_t"
            | "uintptr_t"
            | "ptrdiff_t"
            | "bool_t"
    )
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn scan_char_literal(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'\'') {
        return None;
    }
    let i = start + 1;
    let &first = bytes.get(i)?;
    if matches!(first, b'\n' | b'\r' | b'\'') {
        return None;
    }
    if first == b'\\' {
        let mut j = i + 1;
        if j >= bytes.len() || matches!(bytes[j], b'\n' | b'\r') {
            return None;
        }
        if bytes[j] == b'u' && bytes.get(j + 1) == Some(&b'{') {
            j += 2;
            let hex_start = j;
            while j < bytes.len() && (bytes[j].is_ascii_hexdigit() || bytes[j] == b'_') {
                j += 1;
            }
            if j == hex_start || bytes.get(j) != Some(&b'}') {
                return None;
            }
            j += 1;
        } else if bytes[j] == b'x' {
            j += 1;
            for _ in 0..2 {
                if j < bytes.len() && bytes[j].is_ascii_hexdigit() {
                    j += 1;
                } else {
                    return None;
                }
            }
        } else {
            j += if bytes[j] < 128 {
                1
            } else {
                text[j..].chars().next().map_or(1, char::len_utf8)
            };
        }
        (bytes.get(j) == Some(&b'\'')).then_some(j + 1)
    } else {
        let step = if first < 128 {
            1
        } else {
            text[i..].chars().next().map_or(1, char::len_utf8)
        };
        (bytes.get(i + step) == Some(&b'\'')).then_some(i + step + 1)
    }
}

fn scan_quoted(text: &str, start: usize, quote: u8) -> usize {
    let bytes = text.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            i += if bytes[i] < 128 {
                1
            } else {
                text[i..].chars().next().map_or(1, char::len_utf8)
            };
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        if bytes[i] == b'\n' {
            return i;
        }
        i += if bytes[i] < 128 {
            1
        } else {
            text[i..].chars().next().map_or(1, char::len_utf8)
        };
    }
    bytes.len()
}

fn scan_number(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    if bytes[i] == b'0'
        && matches!(
            bytes.get(i + 1).copied(),
            Some(b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
        )
    {
        i += 2;
        while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
            i += 1;
        }
        return i;
    }
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
        i += 1;
    }
    if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }
    if matches!(bytes.get(i).copied(), Some(b'e' | b'E')) {
        let mut exp = i + 1;
        if matches!(bytes.get(exp).copied(), Some(b'+' | b'-')) {
            exp += 1;
        }
        let digit_start = exp;
        while exp < bytes.len() && (bytes[exp].is_ascii_digit() || bytes[exp] == b'_') {
            exp += 1;
        }
        if exp > digit_start {
            i = exp;
        }
    }
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    i
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenStyle {
    Plain,
    Comment,
    Keyword,
    String,
    Number,
    Type,
    Punct,
    MdHeading,
    MdMarker,
    MdQuote,
}

fn highlight_markdown_inline(
    bytes: &[u8],
    start: usize,
    end: usize,
    base_style: TokenStyle,
    push_span: &mut impl FnMut(usize, usize, TokenStyle),
) {
    let mut i = start;
    let mut plain_start = start;
    while i < end {
        if bytes[i] == b'`' {
            let tick_start = i;
            while i < end && bytes[i] == b'`' {
                i += 1;
            }
            let tick_len = i - tick_start;
            let mut j = i;
            let mut close_end = None;
            while j < end {
                if bytes[j] == b'`' {
                    let run_start = j;
                    while j < end && bytes[j] == b'`' {
                        j += 1;
                    }
                    if j - run_start == tick_len {
                        close_end = Some(j);
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            if let Some(span_end) = close_end {
                push_span(plain_start, tick_start, base_style);
                push_span(tick_start, span_end, TokenStyle::String);
                i = span_end;
                plain_start = span_end;
            }
        } else {
            i += 1;
        }
    }
    push_span(plain_start, end, base_style);
}

fn is_markdown_thematic_break(bytes: &[u8], start: usize, end: usize) -> bool {
    if start >= end {
        return false;
    }
    let ch = bytes[start];
    if !matches!(ch, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0_usize;
    for &b in &bytes[start..end] {
        if b == ch {
            count += 1;
        } else if !matches!(b, b' ' | b'\t') {
            return false;
        }
    }
    count >= 3
}

fn highlight_markdown_spans(
    bytes: &[u8],
    push_span: &mut impl FnMut(usize, usize, TokenStyle),
) {
    let len = bytes.len();
    let mut line_start = 0_usize;
    let mut in_fence: Option<(u8, usize)> = None;

    while line_start < len {
        let mut line_end = line_start;
        while line_end < len && bytes[line_end] != b'\n' {
            line_end += 1;
        }
        let content_end = if line_end > line_start && bytes[line_end - 1] == b'\r' {
            line_end - 1
        } else {
            line_end
        };
        let next_line_start = if line_end < len { line_end + 1 } else { len };

        let mut space_end = line_start;
        while space_end < content_end && bytes[space_end] == b' ' {
            space_end += 1;
        }
        let indent_spaces = space_end - line_start;
        let mut ws_end = space_end;
        while ws_end < content_end && matches!(bytes[ws_end], b' ' | b'\t') {
            ws_end += 1;
        }

        if let Some((fence_ch, fence_len)) = in_fence {
            let mut closes_fence = false;
            if indent_spaces <= 3 && space_end < content_end && bytes[space_end] == fence_ch {
                let mut run_end = space_end;
                while run_end < content_end && bytes[run_end] == fence_ch {
                    run_end += 1;
                }
                if run_end - space_end >= fence_len
                    && bytes[run_end..content_end]
                        .iter()
                        .all(|&b| matches!(b, b' ' | b'\t'))
                {
                    closes_fence = true;
                }
            }
            if closes_fence {
                push_span(line_start, space_end, TokenStyle::Plain);
                push_span(space_end, content_end, TokenStyle::Type);
                in_fence = None;
            } else {
                push_span(line_start, content_end, TokenStyle::Plain);
            }
        } else if indent_spaces <= 3
            && space_end < content_end
            && matches!(bytes[space_end], b'`' | b'~')
        {
            let fence_ch = bytes[space_end];
            let mut run_end = space_end;
            while run_end < content_end && bytes[run_end] == fence_ch {
                run_end += 1;
            }
            let run_len = run_end - space_end;
            let valid_fence = run_len >= 3
                && (fence_ch == b'~' || !bytes[run_end..content_end].contains(&b'`'));
            if valid_fence {
                push_span(line_start, space_end, TokenStyle::Plain);
                push_span(space_end, content_end, TokenStyle::Type);
                in_fence = Some((fence_ch, run_len));
            } else {
                highlight_markdown_inline(
                    bytes,
                    line_start,
                    content_end,
                    TokenStyle::Plain,
                    push_span,
                );
            }
        } else if indent_spaces <= 3 && space_end < content_end && bytes[space_end] == b'#' {
            let mut hash_end = space_end;
            while hash_end < content_end && bytes[hash_end] == b'#' {
                hash_end += 1;
            }
            let hashes = hash_end - space_end;
            if (1..=6).contains(&hashes)
                && (hash_end == content_end || matches!(bytes[hash_end], b' ' | b'\t'))
            {
                push_span(line_start, space_end, TokenStyle::Plain);
                push_span(space_end, content_end, TokenStyle::MdHeading);
            } else {
                highlight_markdown_inline(
                    bytes,
                    line_start,
                    content_end,
                    TokenStyle::Plain,
                    push_span,
                );
            }
        } else if indent_spaces <= 3 && is_markdown_thematic_break(bytes, space_end, content_end) {
            push_span(line_start, space_end, TokenStyle::Plain);
            push_span(space_end, content_end, TokenStyle::MdMarker);
        } else if indent_spaces <= 3 && space_end < content_end && bytes[space_end] == b'>' {
            let mut p_idx = line_start;
            while p_idx < content_end {
                let ws0 = p_idx;
                while p_idx < content_end && matches!(bytes[p_idx], b' ' | b'\t') {
                    p_idx += 1;
                }
                if p_idx < content_end && bytes[p_idx] == b'>' {
                    push_span(ws0, p_idx, TokenStyle::Plain);
                    push_span(p_idx, p_idx + 1, TokenStyle::MdMarker);
                    p_idx += 1;
                } else {
                    p_idx = ws0;
                    break;
                }
            }
            highlight_markdown_inline(bytes, p_idx, content_end, TokenStyle::MdQuote, push_span);
        } else if ws_end < content_end
            && matches!(bytes[ws_end], b'-' | b'*' | b'+')
            && ws_end + 1 < content_end
            && matches!(bytes[ws_end + 1], b' ' | b'\t')
        {
            push_span(line_start, ws_end, TokenStyle::Plain);
            push_span(ws_end, ws_end + 1, TokenStyle::MdMarker);
            let mut rest = ws_end + 1;
            let mut after_sp = rest;
            while after_sp < content_end && matches!(bytes[after_sp], b' ' | b'\t') {
                after_sp += 1;
            }
            if after_sp + 3 <= content_end
                && bytes[after_sp] == b'['
                && matches!(bytes[after_sp + 1], b' ' | b'x' | b'X')
                && bytes[after_sp + 2] == b']'
                && (after_sp + 3 == content_end || matches!(bytes[after_sp + 3], b' ' | b'\t'))
            {
                push_span(rest, after_sp, TokenStyle::Plain);
                push_span(after_sp, after_sp + 3, TokenStyle::MdMarker);
                rest = after_sp + 3;
            }
            highlight_markdown_inline(bytes, rest, content_end, TokenStyle::Plain, push_span);
        } else if ws_end < content_end && bytes[ws_end].is_ascii_digit() {
            let mut d_end = ws_end;
            while d_end < content_end && bytes[d_end].is_ascii_digit() && d_end - ws_end < 10 {
                d_end += 1;
            }
            if d_end > ws_end
                && d_end - ws_end <= 9
                && d_end + 1 < content_end
                && matches!(bytes[d_end], b'.' | b')')
                && matches!(bytes[d_end + 1], b' ' | b'\t')
            {
                push_span(line_start, ws_end, TokenStyle::Plain);
                push_span(ws_end, d_end + 1, TokenStyle::MdMarker);
                highlight_markdown_inline(
                    bytes,
                    d_end + 1,
                    content_end,
                    TokenStyle::Plain,
                    push_span,
                );
            } else {
                highlight_markdown_inline(
                    bytes,
                    line_start,
                    content_end,
                    TokenStyle::Plain,
                    push_span,
                );
            }
        } else {
            highlight_markdown_inline(
                bytes,
                line_start,
                content_end,
                TokenStyle::Plain,
                push_span,
            );
        }

        if content_end < next_line_start {
            push_span(content_end, next_line_start, TokenStyle::Plain);
        }
        line_start = next_line_start;
    }
}

fn highlight_code_job(
    text: &str,
    mode: SyntaxMode,
    p: theme::Palette,
    dark: bool,
    max_width: f32,
    mono_size: f32,
) -> egui::text::LayoutJob {
    let family = mode.family;
    let colors = SyntaxColors::new(p, dark);
    let font = FontId::monospace(mono_size);
    let bold_font = FontId::new(mono_size, theme::font_mono_bold());
    let make_fmt = |font_id: FontId, color: Color32, italics: bool| egui::TextFormat {
        font_id,
        color,
        italics,
        ..Default::default()
    };
    let md_heading_color = p.ink(p.accent);
    let md_quote_color = p.ink_on(
        p.text
            .lerp_to_gamma(p.muted, if dark { 0.24_f32 } else { 0.22_f32 }),
        p.field,
    );
    let formats = [
        make_fmt(font.clone(), colors.plain, false),
        make_fmt(font.clone(), colors.comment, true),
        make_fmt(bold_font.clone(), colors.keyword, false),
        make_fmt(font.clone(), colors.string, false),
        make_fmt(font.clone(), colors.number, false),
        make_fmt(font.clone(), colors.type_or_key, false),
        make_fmt(font.clone(), colors.punct, false),
        make_fmt(bold_font, md_heading_color, false),
        make_fmt(font.clone(), colors.keyword, false),
        make_fmt(font, md_quote_color, false),
    ];

    let mut sections: Vec<egui::text::LayoutSection> =
        Vec::with_capacity((text.len() / 16).clamp(1, 4096));
    let mut last_style: Option<TokenStyle> = None;
    let mut push_span = |start: usize, end: usize, style: TokenStyle| {
        if start >= end {
            return;
        }
        if last_style == Some(style) {
            if let Some(prev) = sections.last_mut() {
                if prev.byte_range.end == start {
                    prev.byte_range.end = end;
                    return;
                }
            }
        }
        sections.push(egui::text::LayoutSection {
            leading_space: 0.0_f32,
            byte_range: start..end,
            format: formats[style as usize].clone(),
        });
        last_style = Some(style);
    };

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = if family == SyntaxFamily::Markdown {
        highlight_markdown_spans(bytes, &mut push_span);
        len
    } else {
        0_usize
    };
    let mut in_block_comment = false;
    let mut in_xml_comment = false;
    let mut at_line_start = true;
    let mut after_open_paren = false;

    while i < len {
        if in_block_comment {
            let start = i;
            while i < len {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    in_block_comment = false;
                    break;
                }
                if bytes[i] < 128 {
                    i += 1;
                } else {
                    i += text[i..].chars().next().map_or(1, char::len_utf8);
                }
            }
            push_span(start, i, TokenStyle::Comment);
            at_line_start = text[start..i].ends_with('\n');
            continue;
        }
        if in_xml_comment {
            let start = i;
            while i < len {
                if bytes[i..].starts_with(b"-->") {
                    i += 3;
                    in_xml_comment = false;
                    break;
                }
                if bytes[i] < 128 {
                    i += 1;
                } else {
                    i += text[i..].chars().next().map_or(1, char::len_utf8);
                }
            }
            push_span(start, i, TokenStyle::Comment);
            at_line_start = text[start..i].ends_with('\n');
            continue;
        }

        let b = bytes[i];
        if b >= 128 {
            let start = i;
            while i < len && bytes[i] >= 128 {
                i += text[i..].chars().next().map_or(1, char::len_utf8);
            }
            push_span(start, i, TokenStyle::Plain);
            at_line_start = false;
            after_open_paren = false;
            continue;
        }

        if b == b'\n' {
            push_span(i, i + 1, TokenStyle::Plain);
            i += 1;
            at_line_start = true;
            after_open_paren = false;
            continue;
        }
        if b == b' ' || b == b'\t' || b == b'\r' {
            let start = i;
            while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r') {
                i += 1;
            }
            push_span(start, i, TokenStyle::Plain);
            continue;
        }

        // Comments by language family
        if family == SyntaxFamily::CStyle && b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            let start = i;
            while i < len && bytes[i] != b'\n' {
                i += if bytes[i] < 128 {
                    1
                } else {
                    text[i..].chars().next().map_or(1, char::len_utf8)
                };
            }
            push_span(start, i, TokenStyle::Comment);
            at_line_start = false;
            continue;
        }
        if family == SyntaxFamily::CStyle && b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            in_block_comment = true;
            let start = i;
            i += 2;
            while i < len {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    in_block_comment = false;
                    break;
                }
                i += if bytes[i] < 128 {
                    1
                } else {
                    text[i..].chars().next().map_or(1, char::len_utf8)
                };
            }
            push_span(start, i, TokenStyle::Comment);
            at_line_start = text[start..i].ends_with('\n');
            continue;
        }
        if (family == SyntaxFamily::HashComments && b == b'#')
            || (family == SyntaxFamily::SExpr && b == b';')
            || (family == SyntaxFamily::Sql && b == b'-' && bytes.get(i + 1) == Some(&b'-'))
            || (family == SyntaxFamily::Plain && at_line_start && b == b'#')
            || (family == SyntaxFamily::CamTrace
                && ((at_line_start && b == b'*') || bytes[i..].starts_with(b"G04")))
        {
            let start = i;
            while i < len && bytes[i] != b'\n' {
                i += if bytes[i] < 128 {
                    1
                } else {
                    text[i..].chars().next().map_or(1, char::len_utf8)
                };
            }
            push_span(start, i, TokenStyle::Comment);
            at_line_start = false;
            continue;
        }
        if family == SyntaxFamily::Markup && bytes[i..].starts_with(b"<!--") {
            in_xml_comment = true;
            let start = i;
            i += 4;
            while i < len {
                if bytes[i..].starts_with(b"-->") {
                    i += 3;
                    in_xml_comment = false;
                    break;
                }
                i += if bytes[i] < 128 {
                    1
                } else {
                    text[i..].chars().next().map_or(1, char::len_utf8)
                };
            }
            push_span(start, i, TokenStyle::Comment);
            at_line_start = text[start..i].ends_with('\n');
            continue;
        }

        // Preprocessor / Rust attribute / TOML section / VCD directive
        if family == SyntaxFamily::CStyle && at_line_start && b == b'#' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'!')) {
                i += 1;
            }
            push_span(start, i, TokenStyle::Type);
            at_line_start = false;
            continue;
        }
        if family == SyntaxFamily::HashComments && at_line_start && b == b'[' {
            let start = i;
            while i < len && bytes[i] != b'\n' && bytes[i] != b']' {
                i += if bytes[i] < 128 {
                    1
                } else {
                    text[i..].chars().next().map_or(1, char::len_utf8)
                };
            }
            if i < len && bytes[i] == b']' {
                i += 1;
            }
            push_span(start, i, TokenStyle::Type);
            at_line_start = false;
            continue;
        }
        if family == SyntaxFamily::CamTrace && (b == b'$' || b == b'%') {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            push_span(start, i, TokenStyle::Type);
            at_line_start = false;
            continue;
        }

        // Markup tags
        if family == SyntaxFamily::Markup && b == b'<' {
            let start = i;
            i += 1;
            if matches!(bytes.get(i).copied(), Some(b'/' | b'!' | b'?')) {
                i += 1;
            }
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':'))
            {
                i += 1;
            }
            push_span(start, i, TokenStyle::Type);
            at_line_start = false;
            continue;
        }

        // Quoted strings, char literals, and Rust lifetimes/labels
        if b == b'"' {
            let start = i;
            let end = scan_quoted(text, start, b);
            i = end;
            let is_json_key = family == SyntaxFamily::Json && {
                let mut look = end;
                while look < len && matches!(bytes[look], b' ' | b'\t') {
                    look += 1;
                }
                bytes.get(look) == Some(&b':')
            };
            push_span(
                start,
                end,
                if is_json_key {
                    TokenStyle::Type
                } else {
                    TokenStyle::String
                },
            );
            at_line_start = false;
            after_open_paren = false;
            continue;
        }
        if b == b'\'' && family != SyntaxFamily::Plain {
            if mode.char_single_quotes {
                if let Some(end) = scan_char_literal(text, i) {
                    push_span(i, end, TokenStyle::String);
                    i = end;
                    at_line_start = false;
                    after_open_paren = false;
                    continue;
                }
                if mode.is_rust && bytes.get(i + 1).is_some_and(|&c| is_ident_start(c)) {
                    let start = i;
                    i += 2;
                    while i < len && is_ident_cont(bytes[i]) {
                        i += 1;
                    }
                    push_span(start, i, TokenStyle::Type);
                    at_line_start = false;
                    after_open_paren = false;
                    continue;
                }
                push_span(i, i + 1, TokenStyle::Punct);
                i += 1;
                at_line_start = false;
                after_open_paren = false;
                continue;
            }
            let start = i;
            let end = scan_quoted(text, start, b);
            i = end;
            push_span(start, end, TokenStyle::String);
            at_line_start = false;
            after_open_paren = false;
            continue;
        }

        // Numeric literals
        if b.is_ascii_digit()
            || (b == b'-'
                && matches!(family, SyntaxFamily::Json | SyntaxFamily::SExpr | SyntaxFamily::CamTrace)
                && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            let start = i;
            if b == b'-' {
                i += 1;
            }
            let end = scan_number(bytes, i);
            i = end;
            push_span(start, end, TokenStyle::Number);
            at_line_start = false;
            after_open_paren = false;
            continue;
        }

        // Identifiers, keywords, keys, and types
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len
                && (is_ident_cont(bytes[i])
                    || (matches!(family, SyntaxFamily::SExpr | SyntaxFamily::HashComments)
                        && bytes[i] == b'-'))
            {
                i += 1;
            }
            let word = &text[start..i];
            let mut look = i;
            while look < len && matches!(bytes[look], b' ' | b'\t') {
                look += 1;
            }
            let is_mapping_key = family == SyntaxFamily::HashComments
                && at_line_start
                && matches!(bytes.get(look).copied(), Some(b':' | b'='));
            let is_pascal_type = family == SyntaxFamily::CStyle
                && word.len() >= 2
                && word.as_bytes()[0].is_ascii_uppercase()
                && word.as_bytes().iter().any(u8::is_ascii_lowercase);
            let is_macro = family == SyntaxFamily::CStyle && bytes.get(i) == Some(&b'!');
            let style = if is_keyword(family, word) {
                TokenStyle::Keyword
            } else if after_open_paren && family == SyntaxFamily::SExpr {
                TokenStyle::Type
            } else if is_mapping_key
                || is_primitive_type(word)
                || is_pascal_type
                || is_macro
                || (family == SyntaxFamily::Markup && bytes.get(look) == Some(&b'='))
            {
                TokenStyle::Type
            } else {
                TokenStyle::Plain
            };
            push_span(start, i, style);
            at_line_start = false;
            after_open_paren = false;
            continue;
        }

        // Punctuation & operators
        let start = i;
        after_open_paren = b == b'(';
        i += 1;
        while i < len
            && bytes[i] < 128
            && !bytes[i].is_ascii_alphanumeric()
            && !matches!(
                bytes[i],
                b' ' | b'\t'
                    | b'\r'
                    | b'\n'
                    | b'"'
                    | b'\''
                    | b'_'
                    | b'/'
                    | b'#'
                    | b'<'
                    | b'('
                    | b';'
                    | b'-'
            )
        {
            i += 1;
        }
        push_span(start, i, TokenStyle::Punct);
        at_line_start = false;
    }

    let mut job = egui::text::LayoutJob {
        text: text.to_owned(),
        sections,
        halign: Align::LEFT,
        ..Default::default()
    };
    job.wrap.max_width = max_width;
    job
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct CodeGalleyKey {
    text_digest: u64,
    text_len: usize,
    syntax: SyntaxMode,
    dark: bool,
    wrap_width_px: u32,
    font_size_bits: u32,
    pixels_per_point_bits: u32,
    first_line: usize,
}

#[derive(Clone)]
struct CodeGalleyEntry {
    galley: Arc<egui::Galley>,
    line_count: usize,
    stamp: u64,
}

#[derive(Clone, Default)]
struct CodeGalleyCache {
    clock: u64,
    total_text_bytes: usize,
    max_texture_side: usize,
    text_alpha_from_coverage: Option<egui::epaint::AlphaFromCoverage>,
    max_fill_ratio: f32,
    max_atlas_height: usize,
    families_ptr_hash: u64,
    last_pass_nr: u64,
    last_viewport_id: Option<egui::ViewportId>,
    last_ppp_bits: u32,
    last_digit_uv: Option<([u16; 2], [u16; 2])>,
    last_digit_galley: Option<Arc<egui::Galley>>,
    entries: HashMap<CodeGalleyKey, CodeGalleyEntry>,
}

fn font_families_identity(defs: &egui::FontDefinitions) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    defs.families.len().hash(&mut hasher);
    for (family, names) in &defs.families {
        family.hash(&mut hasher);
        names.len().hash(&mut hasher);
        (names.as_ptr() as usize).hash(&mut hasher);
        for name in names {
            (name.as_ptr() as usize).hash(&mut hasher);
            name.len().hash(&mut hasher);
        }
    }
    hasher.finish()
}

pub(super) fn decimal_digits(mut n: usize) -> usize {
    let mut digits = 1_usize;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

fn code_galley_cache_id() -> egui::Id {
    egui::Id::new("studio/document/code_galley_cache")
}

impl CodeGalleyCache {
    #[allow(clippy::too_many_arguments)]
    fn sync_atlas(
        &mut self,
        max_texture_side: usize,
        alpha_mode: egui::epaint::AlphaFromCoverage,
        fill_ratio: f32,
        atlas_height: usize,
        families_ptr_hash: u64,
        pass_nr: u64,
        viewport_id: egui::ViewportId,
        ppp_bits: u32,
        digit_galley: &Arc<egui::Galley>,
    ) {
        let digit_uv = digit_galley
            .rows
            .first()
            .and_then(|r| r.glyphs.first())
            .map(|g| (g.uv_rect.min, g.uv_rect.max));
        let same_ppp = self.last_ppp_bits == ppp_bits;
        let consecutive_pass = self.last_viewport_id == Some(viewport_id)
            && (pass_nr == self.last_pass_nr || pass_nr == self.last_pass_nr.wrapping_add(1));
        let probe_reallocated = same_ppp
            && consecutive_pass
            && self
                .last_digit_galley
                .as_ref()
                .is_some_and(|prev| !Arc::ptr_eq(prev, digit_galley));
        let atlas_reset = self.text_alpha_from_coverage != Some(alpha_mode)
            || self.max_texture_side != max_texture_side
            || self.families_ptr_hash != families_ptr_hash
            || fill_ratio + 1e-6_f32 < self.max_fill_ratio
            || atlas_height < self.max_atlas_height
            || (same_ppp && self.last_digit_uv.is_some() && self.last_digit_uv != digit_uv)
            || probe_reallocated;
        if atlas_reset {
            self.entries.clear();
            self.total_text_bytes = 0;
            self.max_fill_ratio = fill_ratio;
            self.max_atlas_height = atlas_height;
        } else {
            self.max_fill_ratio = self.max_fill_ratio.max(fill_ratio);
            self.max_atlas_height = self.max_atlas_height.max(atlas_height);
        }
        self.max_texture_side = max_texture_side;
        self.text_alpha_from_coverage = Some(alpha_mode);
        self.families_ptr_hash = families_ptr_hash;
        self.last_pass_nr = pass_nr;
        self.last_viewport_id = Some(viewport_id);
        self.last_ppp_bits = ppp_bits;
        self.last_digit_uv = digit_uv;
        self.last_digit_galley = Some(Arc::clone(digit_galley));
    }

    fn get(&mut self, key: CodeGalleyKey, display_text: &str) -> Option<(Arc<egui::Galley>, usize)> {
        let entry = self.entries.get_mut(&key)?;
        if entry.galley.job.text.as_str() != display_text {
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        entry.stamp = self.clock;
        Some((Arc::clone(&entry.galley), entry.line_count))
    }

    fn insert(
        &mut self,
        key: CodeGalleyKey,
        galley: Arc<egui::Galley>,
        line_count: usize,
        post_fill_ratio: f32,
        post_atlas_height: usize,
    ) {
        self.max_fill_ratio = self.max_fill_ratio.max(post_fill_ratio);
        self.max_atlas_height = self.max_atlas_height.max(post_atlas_height);
        let new_bytes = galley.job.text.len();
        if new_bytes > MAX_CODE_GALLEY_SINGLE_BYTES {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_text_bytes = self
                .total_text_bytes
                .saturating_sub(prev.galley.job.text.len());
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_CODE_GALLEY_CACHE_ENTRIES
                || self.total_text_bytes.saturating_add(new_bytes) > MAX_CODE_GALLEY_TOTAL_BYTES)
        {
            let Some(&oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.stamp)
                .map(|(k, _)| k)
            else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest_key) {
                self.total_text_bytes = self
                    .total_text_bytes
                    .saturating_sub(evicted.galley.job.text.len());
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.total_text_bytes = self.total_text_bytes.saturating_add(new_bytes);
        self.entries.insert(
            key,
            CodeGalleyEntry {
                galley,
                line_count,
                stamp: self.clock,
            },
        );
    }
}

/// Precision source/code surface with an aligned non-selectable line-number gutter
/// and zero-dependency Graphite/Paper WCAG AA syntax tinting.
pub(crate) fn code_view(
    ui: &mut Ui,
    text: &str,
    language: &str,
    wrap: bool,
    start_line: usize,
) {
    let mono_size = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Monospace)
        .map(|f| f.size)
        .filter(|s| s.is_finite() && *s > 0.0_f32)
        .unwrap_or(theme::MONO_TEXT);
    code_view_sized(
        ui,
        text,
        language,
        wrap,
        start_line,
        mono_size,
        CornerRadius {
            nw: 0,
            ne: 0,
            sw: 5,
            se: 0,
        },
    );
}

pub(super) fn code_view_sized(
    ui: &mut Ui,
    text: &str,
    language: &str,
    wrap: bool,
    start_line: usize,
    mono_size: f32,
    gutter_corners: CornerRadius,
) {
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let display_text = text
        .strip_suffix('\n')
        .map(|s| s.strip_suffix('\r').unwrap_or(s))
        .unwrap_or(text);
    let first_line = start_line.max(1);
    let mono_font = FontId::monospace(mono_size);
    let (digit_galley, max_texture_side, fill_ratio, atlas_height, families_ptr_hash) =
        ui.fonts_mut(|fonts| {
            let max_texture_side = fonts.max_texture_side();
            let families_ptr_hash = font_families_identity(fonts.definitions());
            let digit_galley =
                fonts.layout_no_wrap("0".to_owned(), mono_font.clone(), Color32::WHITE);
            let fill_ratio = fonts.font_atlas_fill_ratio();
            let atlas_height = fonts.font_image_size()[1];
            (
                digit_galley,
                max_texture_side,
                fill_ratio,
                atlas_height,
                families_ptr_hash,
            )
        });
    let digit_w = digit_galley.size().x.max(7.5_f32);
    let syntax = SyntaxMode::from_language(language);
    let text_digest = content_digest(display_text);
    let alpha_mode = ui.visuals().text_alpha_from_coverage;
    let pass_nr = ui.ctx().cumulative_pass_nr();
    let viewport_id = ui.ctx().viewport_id();
    let ppp_bits = ui.ctx().pixels_per_point().to_bits();
    let font_size_bits = mono_font.size.to_bits();

    let (line_count_known, wrap_width_px) = if wrap {
        let line_count = display_text.as_bytes().iter().filter(|&&b| b == b'\n').count() + 1;
        let max_line = first_line.saturating_add(line_count.saturating_sub(1));
        let digits = decimal_digits(max_line).max(2);
        let gutter_w = ((digits as f32) * digit_w + 18.0_f32).max(38.0_f32);
        let code_max_w = (ui.available_width() - gutter_w - 14.0_f32).max(140.0_f32);
        let bucket_px = if code_max_w.is_finite() {
            code_max_w.round().clamp(1.0_f32, (u32::MAX - 1) as f32) as u32
        } else {
            u32::MAX
        };
        (Some(line_count), bucket_px)
    } else {
        (None, u32::MAX)
    };

    let cache_key = CodeGalleyKey {
        text_digest,
        text_len: display_text.len(),
        syntax,
        dark,
        wrap_width_px,
        font_size_bits,
        pixels_per_point_bits: ppp_bits,
        first_line,
    };

    let cached = ui.ctx().data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<CodeGalleyCache>(code_galley_cache_id());
        cache.sync_atlas(
            max_texture_side,
            alpha_mode,
            fill_ratio,
            atlas_height,
            families_ptr_hash,
            pass_nr,
            viewport_id,
            ppp_bits,
            &digit_galley,
        );
        cache.get(cache_key, display_text)
    });

    let (galley, line_count) = if let Some(hit) = cached {
        hit
    } else {
        let line_count = line_count_known.unwrap_or_else(|| {
            display_text.as_bytes().iter().filter(|&&b| b == b'\n').count() + 1
        });
        let max_width = if wrap_width_px == u32::MAX {
            f32::INFINITY
        } else {
            wrap_width_px as f32
        };
        let job = highlight_code_job(display_text, syntax, p, dark, max_width, mono_size);
        let (galley, post_fill_ratio, post_atlas_height) = ui.fonts_mut(|fonts| {
            let galley = fonts.layout_job(job);
            (
                galley,
                fonts.font_atlas_fill_ratio(),
                fonts.font_image_size()[1],
            )
        });
        ui.ctx().data_mut(|data| {
            let cache = data.get_temp_mut_or_default::<CodeGalleyCache>(code_galley_cache_id());
            cache.insert(
                cache_key,
                Arc::clone(&galley),
                line_count,
                post_fill_ratio,
                post_atlas_height,
            );
        });
        (galley, line_count)
    };

    let max_line = first_line.saturating_add(line_count.saturating_sub(1));
    let digits = decimal_digits(max_line).max(2);
    let gutter_w = ((digits as f32) * digit_w + 18.0_f32).max(38.0_f32);
    let min_line_h = (mono_size * 1.15_f32).max(12.0_f32);
    let content_h = galley.size().y.max(min_line_h);
    let gutter_bg = if dark {
        p.plinth
    } else {
        p.header.lerp_to_gamma(p.field, 0.48_f32)
    };
    let gutter_fg = p.ink_on(
        p.muted
            .lerp_to_gamma(gutter_bg, if dark { 0.14_f32 } else { 0.08_f32 }),
        gutter_bg,
    );
    let wrap_dot_fg = gutter_bg.lerp_to_gamma(
        p.ink_on(p.muted, gutter_bg),
        if dark { 0.62_f32 } else { 0.65_f32 },
    );

    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
        let (gutter_rect, _) = ui.allocate_exact_size(
            egui::vec2(gutter_w, content_h + 8.0_f32),
            egui::Sense::hover(),
        );
        ui.painter()
            .rect_filled(gutter_rect, gutter_corners, gutter_bg);
        ui.painter().line_segment(
            [
                egui::pos2(gutter_rect.right() - 0.5_f32, gutter_rect.top()),
                egui::pos2(gutter_rect.right() - 0.5_f32, gutter_rect.bottom()),
            ],
            Stroke::new(1.0_f32, p.hairline),
        );
        ui.add_space(9.0_f32);
        let code_resp = ui
            .vertical(|ui| {
                ui.add_space(4.0_f32);
                let resp = ui.add(egui::Label::new(Arc::clone(&galley)).selectable(true));
                ui.add_space(4.0_f32);
                resp
            })
            .inner;

        let clip = ui.clip_rect().intersect(gutter_rect);
        if clip.height() > 0.0_f32 {
            let gutter_painter = ui.painter().with_clip_rect(clip);
            let mut line_no = first_line;
            let mut is_new_source_line = true;
            for placed in &galley.rows {
                let row_top = code_resp.rect.top() + placed.pos.y;
                if row_top > clip.bottom() + 4.0_f32 {
                    break;
                }
                let row_bottom = row_top + placed.size.y;
                if row_bottom >= clip.top() - 4.0_f32 {
                    let (label_str, fg) = if is_new_source_line {
                        (line_no.to_string(), gutter_fg)
                    } else {
                        ("·".to_owned(), wrap_dot_fg)
                    };
                    gutter_painter.text(
                        egui::pos2(gutter_rect.right() - 8.0_f32, row_top),
                        egui::Align2::RIGHT_TOP,
                        label_str,
                        mono_font.clone(),
                        fg,
                    );
                }
                if placed.ends_with_newline {
                    line_no += 1;
                    is_new_source_line = true;
                } else {
                    is_new_source_line = false;
                }
            }
        }
    });
}

pub fn code(ui: &mut Ui, text: &str, language: &str) {
    code_view(ui, text, language, false, 1);
}
