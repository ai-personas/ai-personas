//! Zero-recursion iterative S-expression parser and KiCad AST combinators.

use std::borrow::Cow;

use super::geom::tessellate_arc_3pt;

const MAX_NESTING_DEPTH: usize = 512;

#[derive(Clone, Debug)]
pub enum Sexpr<'a> {
    Atom(Cow<'a, str>),
    List(Vec<Sexpr<'a>>),
}

impl Drop for Sexpr<'_> {
    fn drop(&mut self) {
        if let Self::List(items) = self {
            if items.is_empty() {
                return;
            }
            let mut stack = std::mem::take(items);
            while let Some(mut node) = stack.pop() {
                if let Self::List(children) = &mut node {
                    stack.append(children);
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ParsedSexpr<'a> {
    pub root: Sexpr<'a>,
    pub had_unclosed_lists: bool,
    pub depth_capped: bool,
}

/// Parse the first root S-expression from `src` without recursion.
///
/// Supports `#` line comments, UTF-8-safe backslash escapes inside quoted
/// strings, and gracefully closes partial lists when input is truncated while
/// recording `had_unclosed_lists` and `depth_capped` flags.
pub fn parse_root<'a>(src: &'a str) -> Option<ParsedSexpr<'a>> {
    parse_root_inner(src, false).ok()
}

/// Parse the first root S-expression from `src` without recursion, returning a
/// descriptive error on empty input, unmatched `)`, or nesting beyond
/// `MAX_NESTING_DEPTH`. Truncated open lists are closed gracefully and flagged
/// via `ParsedSexpr::had_unclosed_lists`.
pub(crate) fn parse_root_checked<'a>(src: &'a str) -> Result<ParsedSexpr<'a>, String> {
    parse_root_inner(src, true)
}

fn parse_root_inner<'a>(src: &'a str, strict: bool) -> Result<ParsedSexpr<'a>, String> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut stack: Vec<Vec<Sexpr<'a>>> = Vec::new();
    let mut root: Option<Sexpr<'a>> = None;
    let mut depth_capped = false;
    let mut had_unclosed_lists = false;

    while i < len {
        // Skip ASCII whitespace and `#` line comments.
        while i < len {
            let b = bytes[i];
            if b.is_ascii_whitespace() {
                i += 1;
            } else if b == b'#' {
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            } else {
                break;
            }
        }
        if i >= len {
            break;
        }

        match bytes[i] {
            b'(' => {
                if stack.len() >= MAX_NESTING_DEPTH {
                    depth_capped = true;
                    if strict {
                        return Err(format!(
                            "KiCad S-expression nesting depth exceeds limit ({MAX_NESTING_DEPTH})."
                        ));
                    }
                    break;
                }
                i += 1;
                stack.push(Vec::new());
            }
            b')' => {
                i += 1;
                if let Some(list) = stack.pop() {
                    let node = Sexpr::List(list);
                    if let Some(parent) = stack.last_mut() {
                        parent.push(node);
                    } else {
                        root = Some(node);
                        break;
                    }
                } else if strict {
                    return Err("Unexpected closing `)` in KiCad S-expression.".to_owned());
                }
            }
            b'"' => {
                let atom = Sexpr::Atom(parse_quoted(src, &mut i));
                if let Some(parent) = stack.last_mut() {
                    parent.push(atom);
                } else {
                    root = Some(atom);
                    break;
                }
            }
            _ => {
                let start = i;
                while i < len {
                    let b = bytes[i];
                    if b.is_ascii_whitespace() || matches!(b, b'(' | b')' | b'"' | b'#') {
                        break;
                    }
                    i += 1;
                }
                let atom = Sexpr::Atom(Cow::Borrowed(&src[start..i]));
                if let Some(parent) = stack.last_mut() {
                    parent.push(atom);
                } else {
                    root = Some(atom);
                    break;
                }
            }
        }
    }

    if root.is_none() {
        if !stack.is_empty() && !depth_capped {
            had_unclosed_lists = true;
        }
        while let Some(list) = stack.pop() {
            let node = Sexpr::List(list);
            if let Some(parent) = stack.last_mut() {
                parent.push(node);
            } else {
                root = Some(node);
            }
        }
    }

    let root = root.ok_or_else(|| "File does not contain a valid KiCad S-expression.".to_owned())?;
    Ok(ParsedSexpr {
        root,
        had_unclosed_lists,
        depth_capped,
    })
}

fn parse_quoted<'a>(src: &'a str, i: &mut usize) -> Cow<'a, str> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    // Skip opening quote.
    *i += 1;
    let start = *i;

    // Fast borrowed path while no escape sequence is seen.
    while *i < len {
        match bytes[*i] {
            b'"' => {
                let slice = &src[start..*i];
                *i += 1;
                return Cow::Borrowed(slice);
            }
            b'\\' => break,
            _ => *i += 1,
        }
    }

    if *i >= len {
        return Cow::Borrowed(&src[start..len]);
    }

    // Escape path: copy prefix and decode UTF-8-safe backslash escapes.
    let mut out = String::from(&src[start..*i]);
    while *i < len {
        match bytes[*i] {
            b'"' => {
                *i += 1;
                break;
            }
            b'\\' => {
                *i += 1;
                if *i >= len {
                    break;
                }
                if let Some(ch) = src[*i..].chars().next() {
                    match ch {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        other => out.push(other),
                    }
                    *i += ch.len_utf8();
                }
            }
            _ => {
                let seg_start = *i;
                while *i < len && bytes[*i] != b'"' && bytes[*i] != b'\\' {
                    *i += 1;
                }
                out.push_str(&src[seg_start..*i]);
            }
        }
    }

    Cow::Owned(out)
}

impl<'a> Sexpr<'a> {
    pub fn as_atom(&self) -> Option<&str> {
        match self {
            Self::Atom(s) => Some(s.as_ref()),
            Self::List(_) => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Sexpr<'a>]> {
        match self {
            Self::List(items) => Some(items.as_slice()),
            Self::Atom(_) => None,
        }
    }

    /// Return the argument elements of a list node (everything after the leading tag).
    pub(crate) fn args(&self) -> &[Sexpr<'a>] {
        self.as_list().and_then(|l| l.get(1..)).unwrap_or(&[])
    }

    /// Join all atom arguments after the leading tag using `sep`.
    pub(crate) fn join_arg_atoms(&self, sep: &str) -> String {
        let mut out = String::new();
        let mut first = true;
        for atom in self.args().iter().filter_map(Self::as_atom) {
            if !first {
                out.push_str(sep);
            }
            first = false;
            out.push_str(atom);
        }
        out
    }

    pub fn tag(&self) -> Option<&str> {
        self.as_list()?.first()?.as_atom()
    }

    pub fn atom_at(&self, idx: usize) -> Option<&str> {
        self.as_list()?.get(idx)?.as_atom()
    }

    pub fn f64_at(&self, idx: usize) -> Option<f64> {
        self.atom_at(idx)?
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
    }

    pub fn i32_at(&self, idx: usize) -> Option<i32> {
        self.atom_at(idx)?.parse::<i32>().ok()
    }

    pub fn usize_at(&self, idx: usize) -> Option<usize> {
        self.atom_at(idx)?.parse::<usize>().ok()
    }

    pub fn children_by_tag<'b>(&'b self, tag: &'b str) -> impl Iterator<Item = &'b Sexpr<'a>> {
        self.as_list()
            .into_iter()
            .flatten()
            .filter(move |child| child.tag() == Some(tag))
    }

    pub fn child_by_tag(&self, tag: &str) -> Option<&Sexpr<'a>> {
        self.as_list()?
            .iter()
            .find(|child| child.tag() == Some(tag))
    }

    /// Return the full slice of the first child list whose tag equals `tag`.
    pub(crate) fn child_list_by_tag(&self, tag: &str) -> Option<&[Sexpr<'a>]> {
        self.as_list()?.iter().skip(1).find_map(|item| {
            let list = item.as_list()?;
            (list.first().and_then(Self::as_atom) == Some(tag)).then_some(list)
        })
    }

    /// Return the argument slice (elements after the tag) of the first child list matching `tag`.
    pub(crate) fn child_args_by_tag(&self, tag: &str) -> Option<&[Sexpr<'a>]> {
        self.child_list_by_tag(tag)
            .map(|l| l.get(1..).unwrap_or(&[]))
    }

    pub fn child_atom(&self, tag: &str) -> Option<&str> {
        self.child_by_tag(tag)?.atom_at(1)
    }

    pub fn child_f64(&self, tag: &str) -> Option<f64> {
        self.child_by_tag(tag)?.f64_at(1)
    }

    pub fn child_xy(&self, tag: &str) -> Option<[f64; 2]> {
        let child = self.child_by_tag(tag)?;
        Some([child.f64_at(1)?, child.f64_at(2)?])
    }

    pub fn child_at(&self) -> Option<(f64, f64, f64)> {
        let child = self.child_by_tag("at")?;
        let x = child.f64_at(1)?;
        let y = child.f64_at(2)?;
        let deg = child.f64_at(3).unwrap_or(0.0);
        Some((x, y, deg))
    }

    /// Collect points from `(pts (xy x y) ...)` and any embedded
    /// `(arc (start ...) (mid ...) (end ...))` entries. Accepts either a `(pts ...)`
    /// node directly or a parent node containing a `(pts ...)` child.
    pub fn collect_pts(&self) -> Vec<[f64; 2]> {
        let pts_node = if self.tag() == Some("pts") {
            self
        } else if let Some(child) = self.child_by_tag("pts") {
            child
        } else {
            return Vec::new();
        };

        let Some(items) = pts_node.as_list() else {
            return Vec::new();
        };

        let mut out = Vec::with_capacity(items.len().saturating_sub(1));
        for child in items.iter().skip(1) {
            match child.tag() {
                Some("xy") => {
                    if let (Some(x), Some(y)) = (child.f64_at(1), child.f64_at(2)) {
                        out.push([x, y]);
                    }
                }
                Some("arc") => {
                    if let (Some(start), Some(mid), Some(end)) = (
                        child.child_xy("start"),
                        child.child_xy("mid"),
                        child.child_xy("end"),
                    ) {
                        for pt in tessellate_arc_3pt(start, mid, end, 24) {
                            let duplicate = out.last().is_some_and(|prev| {
                                (prev[0] - pt[0]).abs() <= 1e-9 && (prev[1] - pt[1]).abs() <= 1e-9
                            });
                            if !duplicate {
                                out.push(pt);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Check whether a boolean flag is enabled, handling both KiCad 6/7 bare
    /// atoms (`hide`) and KiCad 8/9 lists (`(hide yes)`).
    pub fn has_flag(&self, name: &str) -> bool {
        let Some(items) = self.as_list() else {
            return false;
        };
        for child in items.iter().skip(1) {
            match child {
                Self::Atom(atom) if atom.as_ref() == name => return true,
                Self::List(sub) if sub.first().and_then(Self::as_atom) == Some(name) => {
                    return match sub.get(1).and_then(Self::as_atom) {
                        None => true,
                        Some(val) => {
                            val.eq_ignore_ascii_case("yes")
                                || val.eq_ignore_ascii_case("true")
                                || val == "1"
                        }
                    };
                }
                _ => {}
            }
        }
        false
    }

    /// Extract a named property value from `(property "Key" "Val" ...)` or
    /// legacy `(fp_text key "Val" ...)`.
    pub fn extract_property(&self, key: &str) -> Option<&str> {
        for prop in self.children_by_tag("property") {
            if prop.atom_at(1) == Some(key) {
                return prop.atom_at(2);
            }
        }
        for prop in self.children_by_tag("property") {
            if prop
                .atom_at(1)
                .is_some_and(|k| k.eq_ignore_ascii_case(key))
            {
                return prop.atom_at(2);
            }
        }
        for fp_text in self.children_by_tag("fp_text") {
            if fp_text
                .atom_at(1)
                .is_some_and(|k| k.eq_ignore_ascii_case(key))
            {
                return fp_text.atom_at(2);
            }
        }
        None
    }

    /// Extract the unique identifier from `(uuid ...)` or legacy `(tstamp ...)`.
    pub fn extract_uuid(&self) -> Option<&str> {
        self.child_atom("uuid").or_else(|| self.child_atom("tstamp"))
    }
}
