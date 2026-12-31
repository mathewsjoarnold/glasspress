//! GlassPress content-stream optimizer — tokenizes page content streams and
//! re-emits them in compact form, dropping unbalanced Q operators, redundant
//! Tf/gs selections, empty marked-content blocks and trailing stray operands.

use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

use super::{CompressOptions, Report};

fn method(id: &'static str, name: &'static str, stage: u8) -> super::MethodReport {
    super::MethodReport { id, name, stage }
}

/// A content-stream token that carries a value (operand).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Op {
    Num(String),
    Str(Vec<u8>),
    Hex(Vec<u8>),
    Name(Vec<u8>),
    Dict(String),
    Arr(Vec<Op>),
    Raw(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Operand(Op),
    Operator(String),
}

fn is_delim(c: u8) -> bool {
    c.is_ascii_whitespace() || b"()<>[]{}/%".contains(&c)
}

fn is_name_char(c: u8) -> bool {
    !is_delim(c)
}

/// Advance past a literal string starting at `i` (which must point at `(`).
/// Returns the index just after the closing `)`.
fn skip_string(bytes: &[u8], mut i: usize) -> usize {
    i += 1;
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        match bytes[i] {
            b'\\' => {
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    i
}

fn tokenize(bytes: &[u8]) -> Vec<Tok> {
    let mut toks = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        match c {
            b'(' => {
                let end = skip_string(bytes, i);
                let s = if end > i + 1 && bytes.get(end - 1) == Some(&b')') {
                    bytes[i + 1..end - 1].to_vec()
                } else {
                    bytes[i + 1..end.min(bytes.len())].to_vec()
                };
                i = end;
                toks.push(Tok::Operand(Op::Str(s)));
            }
            b'<' if bytes.get(i + 1) == Some(&b'<') => {
                i += 2;
                toks.push(Tok::Operator("<<".to_string()));
            }
            b'>' if bytes.get(i + 1) == Some(&b'>') => {
                i += 2;
                toks.push(Tok::Operator(">>".to_string()));
            }
            b'<' => {
                // hex string
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'>' {
                    i += 1;
                }
                let h = bytes[start..i.min(bytes.len())].to_vec();
                if i < bytes.len() {
                    i += 1;
                }
                toks.push(Tok::Operand(Op::Hex(h)));
            }
            b'/' => {
                i += 1;
                let start = i;
                while i < bytes.len() && is_name_char(bytes[i]) {
                    i += 1;
                }
                toks.push(Tok::Operand(Op::Name(bytes[start..i].to_vec())));
            }
            b'[' => {
                i += 1;
                let start = i;
                let mut depth = 1usize;
                while i < bytes.len() && depth > 0 {
                    match bytes[i] {
                        b'(' => {
                            i = skip_string(bytes, i);
                            continue;
                        }
                        b'<' if bytes.get(i + 1) != Some(&b'<') => {
                            i += 1;
                            while i < bytes.len() && bytes[i] != b'>' {
                                i += 1;
                            }
                            if i < bytes.len() {
                                i += 1;
                            }
                            continue;
                        }
                        b'%' => {
                            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                                i += 1;
                            }
                            continue;
                        }
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                let inner = &bytes[start..i.min(bytes.len())];
                if i < bytes.len() && bytes[i] == b']' {
                    i += 1;
                }
                let mut arr = Vec::new();
                for t in tokenize(inner) {
                    match t {
                        Tok::Operand(op) => arr.push(op),
                        Tok::Operator(name) => arr.push(Op::Dict(name)),
                    }
                }
                toks.push(Tok::Operand(Op::Arr(arr)));
            }
            _ if c.is_ascii_digit() || c == b'.' || c == b'-' || c == b'+' => {
                let mut s = Vec::new();
                let mut seen_dot = c == b'.';
                s.push(c);
                i += 1;
                while i < bytes.len() {
                    let b = bytes[i];
                    if b.is_ascii_digit() {
                        s.push(b);
                        i += 1;
                    } else if b == b'.' && !seen_dot {
                        seen_dot = true;
                        s.push(b);
                        i += 1;
                    } else {
                        break;
                    }
                }
                // Guard against bare sign/dot accidentally eaten as a number
                if s == b"-" || s == b"+" || s == b"." {
                    toks.push(Tok::Operator(String::from_utf8_lossy(&s).to_string()));
                } else {
                    toks.push(Tok::Operand(Op::Num(
                        String::from_utf8_lossy(&s).to_string(),
                    )));
                }
            }
            _ => {
                let mut s = Vec::new();
                while i < bytes.len() && is_name_char(bytes[i]) {
                    s.push(bytes[i]);
                    i += 1;
                }
                if s.is_empty() {
                    i += 1;
                    continue;
                }
                let op = String::from_utf8_lossy(&s).to_string();
                toks.push(Tok::Operator(op.clone()));
                if op == "ID" {
                    // Inline image data: one whitespace byte after `ID`, then
                    // raw bytes up to a whitespace-delimited `EI`.
                    if i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    let start = i;
                    let mut end = bytes.len();
                    let mut j = i;
                    while j + 2 <= bytes.len() {
                        if j > start
                            && bytes[j - 1].is_ascii_whitespace()
                            && &bytes[j..j + 2] == b"EI"
                            && (j + 2 == bytes.len() || is_delim(bytes[j + 2]))
                        {
                            end = j;
                            break;
                        }
                        j += 1;
                    }
                    let end = end.min(bytes.len());
                    toks.push(Tok::Operand(Op::Raw(bytes[start..end].to_vec())));
                    i = (end + 2).min(bytes.len());
                    toks.push(Tok::Operator("EI".to_string()));
                }
            }
        }
    }
    toks
}

/// Parse a token list into (operands, operator) pairs.
fn parse_ops(toks: Vec<Tok>) -> Vec<(Vec<Op>, Option<String>)> {
    let mut ops: Vec<(Vec<Op>, Option<String>)> = Vec::new();
    let mut cur: Vec<Op> = Vec::new();
    for t in toks {
        match t {
            Tok::Operand(op) => cur.push(op),
            Tok::Operator(name) => {
                if name == "<<" || name == ">>" {
                    cur.push(Op::Dict(name));
                } else {
                    ops.push((cur, Some(name)));
                    cur = Vec::new();
                }
            }
        }
    }
    if !cur.is_empty() {
        ops.push((cur, None));
    }
    ops
}

fn write_op(out: &mut Vec<u8>, op: &Op) {
    match op {
        Op::Num(n) => out.extend_from_slice(n.as_bytes()),
        Op::Str(s) => {
            out.push(b'(');
            out.extend_from_slice(s);
            out.push(b')');
        }
        Op::Hex(h) => {
            out.push(b'<');
            out.extend_from_slice(h);
            out.push(b'>');
        }
        Op::Name(n) => {
            out.push(b'/');
            out.extend_from_slice(n);
        }
        Op::Dict(d) => out.extend_from_slice(d.as_bytes()),
        Op::Arr(items) => {
            out.push(b'[');
            for (k, it) in items.iter().enumerate() {
                if k > 0 {
                    out.push(b' ');
                }
                write_op(out, it);
            }
            out.push(b']');
        }
        Op::Raw(raw) => out.extend_from_slice(raw),
    }
}

/// Rebuild bytes from (operands, operator) pairs with minimal separators.
fn build_bytes(ops: &[(Vec<Op>, Option<String>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (operands, op) in ops {
        for (k, o) in operands.iter().enumerate() {
            if k > 0 {
                out.push(b' ');
            }
            write_op(&mut out, o);
        }
        if !operands.is_empty() {
            out.push(b' ');
        }
        if let Some(name) = op {
            out.extend_from_slice(name.as_bytes());
            out.push(b'\n');
        }
    }
    out
}

/// Normalize a numeric token: strip redundant leading/trailing zeros safely.
/// When `round_coords` is true, rounds floats with >2 fractional digits down
/// to 2 decimals (0.01 pt = 0.0035 mm, invisible visually) while preserving
/// 4 decimals on tiny values (|v| < 0.05) such as scale factors.
fn normalize_num(s: &str, round_coords: bool) -> String {
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let core = if let Some((int_p, frac_p)) = rest.split_once('.') {
        if round_coords && frac_p.len() > 2 {
            if let Ok(v) = s.parse::<f64>() {
                if v.abs() < 1e-6 {
                    return "0".to_string();
                }
                let formatted = if v.abs() < 0.05 {
                    format!("{v:.4}")
                } else {
                    format!("{v:.2}")
                };
                return normalize_num(&formatted, false);
            }
        }
        let int_t = int_p.trim_start_matches('0');
        let frac_t = frac_p.trim_end_matches('0');
        if frac_t.is_empty() {
            if int_t.is_empty() {
                "0".to_string()
            } else {
                int_t.to_string()
            }
        } else {
            format!("{int_t}.{frac_t}")
        }
    } else {
        let t = rest.trim_start_matches('0');
        if t.is_empty() {
            "0".to_string()
        } else {
            t.to_string()
        }
    };
    if core == "0" || !neg {
        core
    } else {
        format!("-{core}")
    }
}

#[derive(Default)]
struct Flags {
    removed_ops: bool,
    removed_q: bool,
    removed_tf: bool,
    removed_gs: bool,
    removed_marked: bool,
    removed_trailing: bool,
    normalized: bool,
}

fn transform_ops(
    mut ops: Vec<(Vec<Op>, Option<String>)>,
    opts: &CompressOptions,
) -> (Vec<(Vec<Op>, Option<String>)>, Flags) {
    let mut f = Flags::default();
    let round_coords = opts.enabled("content-normalize-numbers");

    // Trailing stray operands (no operator) are no-ops per the PDF spec.
    if opts.enabled("content-remove-trailing-ops") {
        while matches!(ops.last(), Some((operands, None)) if !operands.is_empty()) {
            ops.pop();
            f.removed_trailing = true;
        }
    }

    // Empty marked-content blocks: BMC/BDC immediately followed by EMC.
    if opts.enabled("content-remove-empty-marked-content") {
        let mut out: Vec<(Vec<Op>, Option<String>)> = Vec::with_capacity(ops.len());
        let mut i = 0usize;
        let mut dropped = false;
        while i < ops.len() {
            let is_open = matches!(ops[i].1.as_deref(), Some("BMC") | Some("BDC"));
            if is_open
                && i + 1 < ops.len()
                && ops[i + 1].1.as_deref() == Some("EMC")
                && ops[i + 1].0.is_empty()
            {
                dropped = true;
                i += 2;
                continue;
            }
            out.push(ops[i].clone());
            i += 1;
        }
        if dropped {
            f.removed_marked = true;
            ops = out;
        }
    }

    let mut out: Vec<(Vec<Op>, Option<String>)> = Vec::with_capacity(ops.len());
    let mut q_depth = 0i32;
    let mut last_font: Option<(Vec<Op>, String)> = None;
    let mut last_gs: Option<(Vec<Op>, String)> = None;
    let mut prev: Option<(Vec<Op>, Option<String>)> = None;

    for (mut operands, op) in ops {
        if opts.enabled("content-normalize-numbers") {
            for o in operands.iter_mut() {
                match o {
                    Op::Num(n) => {
                        let t = normalize_num(n, round_coords);
                        if t != *n {
                            *n = t;
                            f.normalized = true;
                        }
                    }
                    Op::Arr(items) => {
                        for it in items.iter_mut() {
                            if let Op::Num(n) = it {
                                let t = normalize_num(n, round_coords);
                                if t != *n {
                                    *n = t;
                                    f.normalized = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let name = op.clone().unwrap_or_default();

        // Consecutive identical state-setting operators: the second is redundant.
        let is_state_op = matches!(
            name.as_str(),
            "w" | "J" | "j" | "M" | "d" | "ri" | "i" | "Tz" | "TL" | "Ts" | "Tc" | "Tw" | "Tr"
        );
        if is_state_op && opts.enabled("content-remove-duplicate-ops") {
            if let Some((po, pn)) = &prev {
                if pn.as_deref() == Some(name.as_str()) && *po == operands {
                    f.removed_ops = true;
                    continue;
                }
            }
        }
        prev = Some((operands.clone(), op.clone()));

        match name.as_str() {
            "q" => {
                q_depth += 1;
                last_font = None;
                last_gs = None;
                out.push((operands, op));
            }
            "Q" => {
                last_font = None;
                last_gs = None;
                if q_depth > 0 {
                    q_depth -= 1;
                    out.push((operands, op));
                } else if opts.enabled("content-remove-unbalanced-Q") {
                    f.removed_q = true;
                } else {
                    out.push((operands, op));
                }
            }
            "Tf" => {
                let key = (operands.clone(), name.clone());
                if last_font.as_ref() == Some(&key) && opts.enabled("content-remove-redundant-tf") {
                    f.removed_tf = true;
                } else {
                    last_font = Some(key);
                    out.push((operands, op));
                }
            }
            "gs" => {
                let key = (operands.clone(), name.clone());
                if last_gs.as_ref() == Some(&key) && opts.enabled("content-remove-redundant-gs") {
                    f.removed_gs = true;
                } else {
                    last_gs = Some(key);
                    out.push((operands, op));
                }
            }
            _ => {
                out.push((operands, op));
            }
        }
    }
    // Collapse TJ micro-kerning adjustments (|adj| < 25) and merge adjacent
    // strings of the same type (`<0033>-0.99<0044>` → `<00330044>` or `(a)-0.5(b)` → `(ab)`),
    // converting single-element TJ arrays directly to `Tj`.
    let mut tj_collapsed = false;
    let mut merged_out: Vec<(Vec<Op>, Option<String>)> = Vec::with_capacity(out.len());
    for (operands, op) in out {
        if op.as_deref() == Some("TJ") && operands.len() == 1 {
            if let Op::Arr(ref items) = operands[0] {
                if let Some((new_op, changed)) = collapse_tj_array(items) {
                    if changed {
                        tj_collapsed = true;
                        match new_op {
                            TjResult::Single(s) => {
                                merged_out.push((vec![s], Some("Tj".to_string())));
                                continue;
                            }
                            TjResult::Array(a) => {
                                merged_out.push((vec![Op::Arr(a)], Some("TJ".to_string())));
                                continue;
                            }
                        }
                    }
                }
            }
        }
        merged_out.push((operands, op));
    }
    if tj_collapsed {
        f.removed_ops = true;
    }

    (merged_out, f)
}

enum TjResult {
    Single(Op),
    Array(Vec<Op>),
}

/// Drop only imperceptible kerning adjustments (`|adj| < 2`, ~0.02 px at 10pt)
/// inside a `TJ` array and merge consecutive hex or literal strings so text
/// positioning stays 100% crisp with zero overlap.
fn collapse_tj_array(items: &[Op]) -> Option<(TjResult, bool)> {
    let mut out: Vec<Op> = Vec::with_capacity(items.len());
    let mut changed = false;

    for it in items {
        match it {
            Op::Num(n) => {
                if let Ok(v) = n.parse::<f64>() {
                    if v.abs() < 2.0 {
                        changed = true;
                        continue;
                    }
                }
                out.push(it.clone());
            }
            Op::Hex(h) => {
                if let Some(Op::Hex(prev)) = out.last_mut() {
                    if prev.len() % 2 == 0 && h.len() % 2 == 0 {
                        prev.extend_from_slice(h);
                        changed = true;
                        continue;
                    }
                }
                out.push(it.clone());
            }
            Op::Str(s) => {
                if let Some(Op::Str(prev)) = out.last_mut() {
                    prev.extend_from_slice(s);
                    changed = true;
                    continue;
                }
                out.push(it.clone());
            }
            _ => out.push(it.clone()),
        }
    }

    if !changed {
        return None;
    }
    if out.len() == 1 {
        if matches!(out[0], Op::Hex(_) | Op::Str(_)) {
            return Some((TjResult::Single(out.remove(0)), true));
        }
    }
    Some((TjResult::Array(out), true))
}

pub fn optimize_content(doc: &mut Document, report: &mut Report, opts: &CompressOptions) {
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    let pages = super::collect_page_ids(doc);
    let mut wrote_content = false;
    let mut merged = false;
    let mut acc = Flags::default();

    for pid in pages {
        let (ids, is_array) = page_contents_ids(doc, pid);
        if ids.is_empty() {
            continue;
        }
        // Multi-stream arrays are merged when enabled; single-element arrays
        // (`/Contents [ 141 0 R ]`) are always optimized in place!
        let merge = is_array && ids.len() > 1;
        if merge && !opts.enabled("content-merge-contents") {
            continue;
        }

        // Gather the plain (decoded) content of the page.
        let mut original_plain = Vec::new();
        let mut all_ok = true;
        for (k, id) in ids.iter().enumerate() {
            match doc.objects.get(id) {
                Some(Object::Stream(s)) => match s.get_plain_content() {
                    Ok(data) => {
                        if k > 0 {
                            original_plain.push(b'\n');
                        }
                        original_plain.extend_from_slice(&data);
                    }
                    Err(_) => {
                        all_ok = false;
                        break;
                    }
                },
                _ => {
                    all_ok = false;
                    break;
                }
            }
        }
        if !all_ok || original_plain.is_empty() {
            continue;
        }
        let plain_len = original_plain.len();

        let toks = tokenize(&original_plain);
        let ops = parse_ops(toks);
        let (new_ops, f) = transform_ops(ops, opts);
        let new_bytes = build_bytes(&new_ops);

        // Never grow a content stream.
        if new_bytes.len() > plain_len {
            continue;
        }
        if !merge && new_bytes == original_plain {
            continue;
        }

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
        if enc.write_all(&new_bytes).is_err() {
            continue;
        }
        let Ok(compressed) = enc.finish() else {
            continue;
        };

        // Only replace a single content stream if the new compressed payload is strictly smaller.
        if !merge {
            let cur_raw_len = match doc.objects.get(&ids[0]) {
                Some(Object::Stream(s)) => s.content.len(),
                _ => continue,
            };
            if compressed.len() >= cur_raw_len {
                continue;
            }
        }

        if merge {
            let mut dict = Dictionary::new();
            dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
            let stream = Stream::new(dict, compressed);
            let new_id = doc.add_object(stream);
            with_page_dict(doc, pid, |d| {
                d.set("Contents", Object::Reference(new_id));
            });
            merged = true;
        } else {
            let mut written = false;
            if let Some(Object::Stream(s)) = doc.objects.get_mut(&ids[0]) {
                s.dict.remove(b"DecodeParms");
                s.dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
                s.set_content(compressed);
                written = true;
            }
            if !written {
                continue;
            }
        }
        wrote_content = true;
        acc.removed_ops |= f.removed_ops;
        acc.removed_q |= f.removed_q;
        acc.removed_tf |= f.removed_tf;
        acc.removed_gs |= f.removed_gs;
        acc.removed_marked |= f.removed_marked;
        acc.removed_trailing |= f.removed_trailing;
        acc.normalized |= f.normalized;
    }

    if wrote_content {
        report.apply(method("content-minify", "Minify content tokens", 2));
    }
    if merged {
        report.apply(method(
            "content-merge-contents",
            "Merge page content streams",
            2,
        ));
    }
    if acc.removed_ops {
        report.apply(method(
            "content-remove-duplicate-ops",
            "Remove duplicate operators",
            2,
        ));
    }
    if acc.removed_q {
        report.apply(method(
            "content-remove-unbalanced-Q",
            "Remove unbalanced Q operators",
            2,
        ));
    }
    if acc.removed_marked {
        report.apply(method(
            "content-remove-empty-marked-content",
            "Remove empty marked-content blocks",
            2,
        ));
    }
    if acc.removed_tf {
        report.apply(method(
            "content-remove-redundant-tf",
            "Remove redundant Tf operators",
            2,
        ));
    }
    if acc.removed_gs {
        report.apply(method(
            "content-remove-redundant-gs",
            "Remove redundant gs operators",
            2,
        ));
    }
    if acc.removed_trailing {
        report.apply(method(
            "content-remove-trailing-ops",
            "Remove trailing no-op operators",
            2,
        ));
    }
    if acc.normalized {
        report.apply(method(
            "content-normalize-numbers",
            "Normalize numeric tokens",
            2,
        ));
    }
}

fn page_contents_ids(doc: &Document, pid: ObjectId) -> (Vec<ObjectId>, bool) {
    match doc
        .objects
        .get(&pid)
        .and_then(|o| o.as_dict().ok())
        .and_then(|d| d.get(b"Contents").ok())
    {
        Some(Object::Reference(id)) => (vec![*id], false),
        Some(Object::Array(arr)) => {
            let ids = arr
                .iter()
                .filter_map(|o| match o {
                    Object::Reference(id) => Some(*id),
                    _ => None,
                })
                .collect();
            (ids, true)
        }
        _ => (Vec::new(), false),
    }
}

fn with_page_dict<F: FnOnce(&mut Dictionary)>(doc: &mut Document, pid: ObjectId, f: F) {
    if let Some(obj) = doc.objects.get_mut(&pid) {
        if let Ok(d) = obj.as_dict_mut() {
            f(d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::CompressOptions;

    fn default_opts() -> CompressOptions {
        CompressOptions::default()
    }

    #[test]
    fn roundtrip_simple() {
        let src: &[u8] = b"q 1 0 0 1 0 0 cm /Im0 Do Q\n";
        let ops = parse_ops(tokenize(src));
        let out = build_bytes(&ops);
        let ops2 = parse_ops(tokenize(&out));
        assert_eq!(ops, ops2);
    }

    #[test]
    fn removes_duplicate_tf() {
        let src: &[u8] = b"/F1 12 Tf /F1 12 Tf 72 720 Td (Hi) Tj ET";
        let ops = parse_ops(tokenize(src));
        let (out, f) = transform_ops(ops, &default_opts());
        assert!(f.removed_tf);
        let tf = out.iter().filter(|(_o, op)| op.as_deref() == Some("Tf")).count();
        assert_eq!(tf, 1);
    }

    #[test]
    fn removes_unbalanced_q() {
        let src: &[u8] = b"Q 1 2 3";
        let ops = parse_ops(tokenize(src));
        let (out, f) = transform_ops(ops, &default_opts());
        assert!(f.removed_q);
        assert!(out.is_empty());
    }

    #[test]
    fn string_escapes_preserved() {
        let src: &[u8] = b"(a \\( b) Tj";
        let toks = tokenize(src);
        let strs: Vec<&Vec<u8>> = toks
            .iter()
            .filter_map(|t| match t {
                Tok::Operand(Op::Str(s)) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(strs, vec![&b"a \\( b"[..]]);
    }

    #[test]
    fn adjacent_signed_numbers_split_cleanly() {
        let src: &[u8] = b"10-20 00.500 -0.00 249.759995 m";
        let toks = tokenize(src);
        let nums: Vec<String> = toks
            .iter()
            .filter_map(|t| match t {
                Tok::Operand(Op::Num(n)) => Some(normalize_num(n, true)),
                _ => None,
            })
            .collect();
        assert_eq!(nums, vec!["10", "-20", ".5", "0", "249.76"]);
    }
}
