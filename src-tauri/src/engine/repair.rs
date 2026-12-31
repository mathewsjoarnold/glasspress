//! GlassPress repair module — opens PDFs whose cross-reference table lopdf's
//! strict parser rejects ("Invalid cross-reference table (invalid start value)"
//! is the classic case: scanner drivers, printer spools, truncated tails and
//! files with a `startxref` pointer past EOF).
//!
//! Two strategies, cheapest first:
//! 1. `fix_startxref` — rewrite the `startxref` pointer to the last valid
//!    `xref` table found anywhere in the file. Keeps the original layout,
//!    incremental history and everything else byte-identical.
//! 2. `rebuild_from_objects` — rescan every `N G obj … endobj` object, find
//!    the `/Type /Catalog` root and emit a fresh linear file with a rebuilt
//!    10-digit xref (a qpdf-style repair). Used when no usable table survives.

use std::collections::BTreeMap;

/// Try to repair broken PDF bytes. `None` when neither strategy produces a
/// candidate — the caller then reports the original load error.
pub fn repair_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 16 {
        return None;
    }
    if let Some(fixed) = fix_startxref(bytes) {
        return Some(fixed);
    }
    rebuild_from_objects(bytes)
}

// ---------------------------------------------------------------- helpers

fn find_slice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn last_slice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len())
        .rev()
        .position(|w| w == needle)
        .map(|p| hay.len() - needle.len() - p)
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len()
        && matches!(bytes[i], b' ' | b'\n' | b'\r' | b'\t' | b'\x0c' | b'\x00')
    {
        i += 1;
    }
    i
}

fn is_delim(c: u8) -> bool {
    c.is_ascii_whitespace() || b"()<>[]{}/%".contains(&c)
}

/// Parse an unsigned integer at/after `i`. Returns the value and the index
/// just past the last digit.
fn parse_u64(bytes: &[u8], i: usize) -> Option<(u64, usize)> {
    let mut j = skip_ws(bytes, i);
    let mut n: u64 = 0;
    let mut any = false;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        n = n.saturating_mul(10).saturating_add((bytes[j] - b'0') as u64);
        any = true;
        j += 1;
    }
    if any {
        Some((n, j))
    } else {
        None
    }
}

/// Does a well-formed `xref` table start at `pos`?
/// PDF spec requires 10-digit offset, space, 5-digit generation, space, f|n.
fn table_at(bytes: &[u8], pos: usize) -> bool {
    if bytes.len() < pos + 24 {
        return false;
    }
    if &bytes[pos..pos + 4] != b"xref" {
        return false;
    }
    // Section header "N M"
    let (_, i) = match parse_u64(bytes, pos + 4) {
        Some(v) => v,
        None => return false,
    };
    let (count, mut i) = match parse_u64(bytes, i) {
        Some(v) => v,
        None => return false,
    };
    if count == 0 {
        return true;
    }
    i = skip_ws(bytes, i);
    // First entry line: 10 digits, space, 5 digits, space, f|n
    if i + 18 <= bytes.len() {
        let e = &bytes[i..i + 18];
        if e[..10].iter().all(|c| c.is_ascii_digit())
            && e[10] == b' '
            && e[11..16].iter().all(|c| c.is_ascii_digit())
            && e[16] == b' '
            && (e[17] == b'f' || e[17] == b'n')
        {
            return true;
        }
    }
    false
}

/// Length of the stream data declared in `dict` (the bytes before `stream`).
fn stream_length(dict: &[u8]) -> Option<usize> {
    let mut p = 0;
    while let Some(rel) = find_slice(&dict[p..], b"/Length") {
        let q = p + rel;
        p = q + 7;
        // Guard against longer names such as /Length1 or /LengthFilter.
        if dict
            .get(q + 7)
            .map(|c| c.is_ascii_alphanumeric() || *c == b'_')
            .unwrap_or(false)
        {
            continue;
        }
        // Check if followed by an indirect reference "N G R" rather than an integer.
        if let Some((v, after_v)) = parse_u64(dict, q + 7) {
            let after_ws = skip_ws(dict, after_v);
            if let Some((_, after_g)) = parse_u64(dict, after_ws) {
                let after_g_ws = skip_ws(dict, after_g);
                if dict.get(after_g_ws) == Some(&b'R') {
                    continue;
                }
            }
            if v > 0 && v <= usize::MAX as u64 {
                return Some(v as usize);
            }
        }
    }
    None
}

// ---------------------------------------------------------------- strategy 1

/// Rewrite `startxref` so it points at the last valid `xref` table.
/// Returns `None` when the pointer already resolves (i.e. this is not the
/// failure we fix).
fn fix_startxref(bytes: &[u8]) -> Option<Vec<u8>> {
    let sx = last_slice(bytes, b"startxref")?;
    if let Some((v, _)) = parse_u64(bytes, sx + 9) {
        if v < bytes.len() as u64 && table_at(bytes, v as usize) {
            return None; // Pointer already valid — not our failure case.
        }
    }
    let mut best: Option<usize> = None;
    let mut p = 0;
    while let Some(rel) = find_slice(&bytes[p..], b"xref") {
        let q = p + rel;
        p = q + 4;
        let before_ok =
            q == 0 || !(bytes[q - 1].is_ascii_alphanumeric() || bytes[q - 1] == b'/');
        let after_ok = bytes
            .get(q + 4)
            .map(|c| c.is_ascii_whitespace())
            .unwrap_or(false);
        if before_ok && after_ok && table_at(bytes, q) {
            best = Some(q);
        }
    }
    let best = best?;
    let mut out = Vec::with_capacity(sx + 64);
    out.extend_from_slice(&bytes[..sx]);
    out.extend_from_slice(b"startxref\n");
    out.extend_from_slice(best.to_string().as_bytes());
    out.extend_from_slice(b"\n%%EOF\n");
    Some(out)
}

// ---------------------------------------------------------------- strategy 2

struct ObjRef {
    num: u32,
    gen: u16,
    body_start: usize,
    body_end: usize,
}

/// Parse `N G obj` at `i`; returns `(num, gen, body_start)` where `body_start`
/// is the index just past the `obj` keyword.
fn try_anchor(bytes: &[u8], mut i: usize) -> Option<(u32, u16, usize)> {
    if i >= bytes.len() || !bytes[i].is_ascii_digit() {
        return None;
    }
    // Require a delimiter / start-of-file before the object number.
    if i > 0 && !is_delim(bytes[i - 1]) {
        return None;
    }
    let mut n: u64 = 0;
    let mut digits = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        n = n.saturating_mul(10).saturating_add((bytes[i] - b'0') as u64);
        digits += 1;
        i += 1;
        if digits > 9 {
            return None; // Overflow guard — binary noise, not an object header.
        }
    }
    if n == 0 || i >= bytes.len() || !bytes[i].is_ascii_whitespace() {
        return None;
    }
    let num = n as u32;
    i = skip_ws(bytes, i);
    let mut g: u64 = 0;
    let mut gdigits = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        g = g.saturating_mul(10).saturating_add((bytes[i] - b'0') as u64);
        gdigits += 1;
        i += 1;
        if gdigits > 5 {
            return None;
        }
    }
    if gdigits == 0 || g > 65535 || i >= bytes.len() || !bytes[i].is_ascii_whitespace() {
        return None;
    }
    let gen = g as u16;
    i = skip_ws(bytes, i);
    if !bytes[i..].starts_with(b"obj") {
        return None;
    }
    let after = i + 3;
    if after < bytes.len() && !is_delim(bytes[after]) {
        return None;
    }
    Some((num, gen, after))
}

/// Find `(body_end, next_scan_pos)` for an object whose body starts at `from`.
/// `body_end` points right before `endobj`; `next_scan_pos` points right after
/// `endobj`. Honours stream `/Length` so binary payloads never confuse the scan.
fn find_object_end(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    // Check for `stream` before `endobj` (only for dictionary/stream objects).
    let endobj_rel = find_slice(&bytes[from..], b"endobj");
    if let Some(rel) = find_slice(&bytes[from..], b"stream") {
        let sp = from + rel;
        let before_endobj = endobj_rel.map(|eo| rel < eo).unwrap_or(true);
        let prev_ok = sp > from
            && (bytes[sp - 1] == b'\n' || bytes[sp - 1] == b' ' || bytes[sp - 1] == b'\r' || bytes[sp - 1] == b'>');
        let after_ok = matches!(bytes.get(sp + 6), Some(b'\n' | b'\r'));
        if before_endobj && prev_ok && after_ok {
            if let Some(len) = stream_length(&bytes[from..sp]) {
                let mut data = sp + 6;
                if bytes.get(data) == Some(&b'\r') && bytes.get(data + 1) == Some(&b'\n') {
                    data += 2;
                } else if bytes.get(data) == Some(&b'\n') || bytes.get(data) == Some(&b'\r') {
                    data += 1;
                }
                if let Some(data_end) = data.checked_add(len) {
                    if data_end <= bytes.len() {
                        if let Some(eo) = find_slice(&bytes[data_end..], b"endobj") {
                            let body_end = data_end + eo;
                            return Some((body_end, body_end + 6));
                        }
                    }
                }
            }
            // Indirect or missing /Length: fall back to `endstream` then `endobj`.
            if let Some(es) = find_slice(&bytes[sp + 6..], b"endstream") {
                let es_pos = sp + 6 + es + 9;
                if let Some(eo) = find_slice(&bytes[es_pos..], b"endobj") {
                    let body_end = es_pos + eo;
                    return Some((body_end, body_end + 6));
                }
            }
        }
    }
    endobj_rel.map(|p| (from + p, from + p + 6))
}

fn pdf_version(bytes: &[u8]) -> String {
    if bytes.starts_with(b"%PDF-") {
        let mut s = String::new();
        let mut i = 5;
        while i < bytes.len() && s.len() < 5 {
            let c = bytes[i];
            if c.is_ascii_digit() || c == b'.' {
                s.push(c as char);
                i += 1;
            } else {
                break;
            }
        }
        if !s.is_empty() {
            return s;
        }
    }
    "1.7".to_string()
}

fn is_valid_body_start(c: u8) -> bool {
    matches!(c, b'<' | b'[' | b'(' | b'/' | b'-' | b'+' | b'.' | b't' | b'f' | b'n')
        || c.is_ascii_digit()
}

fn is_catalog_body(body: &[u8]) -> bool {
    let mut p = 0;
    while let Some(rel) = find_slice(&body[p..], b"/Type") {
        let q = p + rel;
        p = q + 5;
        if body
            .get(q + 5)
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false)
        {
            continue;
        }
        let after = skip_ws(body, q + 5);
        if body[after..].starts_with(b"/Catalog") {
            let end = after + 8;
            if end >= body.len() || is_delim(body[end]) {
                return true;
            }
        }
    }
    false
}

/// Rescan every object and emit a fresh file with a rebuilt 10-digit xref.
fn rebuild_from_objects(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut objs: BTreeMap<u32, ObjRef> = BTreeMap::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match try_anchor(bytes, i) {
            Some((num, gen, body_start)) => {
                let mut advanced = false;
                let first = skip_ws(bytes, body_start);
                if let Some(&fc) = bytes.get(first) {
                    if is_valid_body_start(fc) {
                        if let Some((body_end, next_pos)) = find_object_end(bytes, body_start) {
                            // Keep the latest generation/definition for duplicate object numbers.
                            objs.insert(
                                num,
                                ObjRef {
                                    num,
                                    gen,
                                    body_start: first,
                                    body_end,
                                },
                            );
                            i = next_pos;
                            advanced = true;
                        }
                    }
                }
                if !advanced {
                    i = body_start.max(i + 1);
                }
            }
            None => i += 1,
        }
    }
    if objs.is_empty() {
        return None;
    }
    let max_num = *objs.keys().max()?;

    // Root: an object dictionary that declares /Type /Catalog.
    let root_num = objs
        .values()
        .find(|o| is_catalog_body(&bytes[o.body_start..o.body_end]))?;

    let version = pdf_version(bytes);
    let mut out = Vec::with_capacity(bytes.len() + 4096);
    out.extend_from_slice(format!("%PDF-{version}\n%% rebuilt by GlassPress\n").as_bytes());

    let mut offsets: Vec<Option<(usize, u16)>> = vec![None; max_num as usize + 1];
    for o in objs.values() {
        offsets[o.num as usize] = Some((out.len(), o.gen));
        out.extend_from_slice(format!("{} {} obj\n", o.num, o.gen).as_bytes());
        let body = &bytes[o.body_start..o.body_end];
        out.extend_from_slice(body);
        if !body.ends_with(b"\n") {
            out.push(b'\n');
        }
        out.extend_from_slice(b"endobj\n");
    }

    let xref_pos = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", max_num as usize + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for num in 1..=max_num as usize {
        match offsets[num] {
            Some((off, gen)) => {
                out.extend_from_slice(format!("{:010} {:05} n \n", off, gen).as_bytes());
            }
            None => out.extend_from_slice(b"0000000000 65535 f \n"),
        }
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root {} {} R >>\n",
            max_num as usize + 1,
            root_num.num,
            root_num.gen
        )
        .as_bytes(),
    );
    out.extend_from_slice(format!("startxref\n{}\n%%EOF\n", xref_pos).as_bytes());
    Some(out)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a tiny valid one-page PDF with correct 10-digit xref offsets.
    fn simple_pdf() -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = Vec::new();
        let bodies: [&[u8]; 3] = [
            b"<</Type/Catalog/Pages 2 0 R>>",
            b"<</Type/Pages/Kids[3 0 R]/Count 1>>",
            b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]>>",
        ];
        for (i, body) in bodies.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_pos = out.len();
        out.extend_from_slice(b"xref\n0 4\n0000000000 65535 f \n");
        for off in &offsets {
            out.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
        }
        out.extend_from_slice(b"trailer\n<< /Size 4 /Root 1 0 R >>\n");
        out.extend_from_slice(b"startxref\n");
        out.extend_from_slice(xref_pos.to_string().as_bytes());
        out.extend_from_slice(b"\n%%EOF\n");
        out
    }

    #[test]
    fn simple_pdf_is_valid() {
        let bytes = simple_pdf();
        let doc = lopdf::Document::load_mem(&bytes).expect("simple pdf should load");
        assert_eq!(doc.get_pages().len(), 1);
    }

    #[test]
    fn fixes_startxref_past_eof() {
        let mut bytes = simple_pdf();
        // Corrupt: replace startxref value with a pointer past EOF.
        let sx = last_slice(&bytes, b"startxref").unwrap();
        let val_start = sx + 10;
        let val_end = val_start
            + bytes[val_start..]
                .iter()
                .position(|c| !c.is_ascii_digit())
                .unwrap();
        bytes.splice(val_start..val_end, b"9999999".iter().copied());
        let err = lopdf::Document::load_mem(&bytes).unwrap_err();
        assert!(format!("{err:?}").contains("Xref"), "{err:?}");

        let fixed = repair_bytes(&bytes).expect("pointer fix should apply");
        let doc = lopdf::Document::load_mem(&fixed).expect("repaired pdf should load");
        assert_eq!(doc.get_pages().len(), 1);
    }

    #[test]
    fn rebuilds_when_tables_are_gone() {
        let bytes = simple_pdf();
        // Corrupt: chop the xref + trailer + startxref entirely.
        let cut = find_slice(&bytes, b"xref\n0 4").unwrap();
        let broken = bytes[..cut].to_vec();
        assert!(lopdf::Document::load_mem(&broken).is_err());

        let repaired = repair_bytes(&broken).expect("rebuild should apply");
        let doc = lopdf::Document::load_mem(&repaired).expect("rebuilt pdf should load");
        assert_eq!(doc.get_pages().len(), 1);
    }

    #[test]
    fn rebuilds_non_dict_indirect_objects() {
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        out.extend_from_slice(b"1 0 obj\n<</Type/Catalog/Pages 2 0 R>>\nendobj\n");
        out.extend_from_slice(b"2 0 obj\n<</Type/Pages/Kids[3 0 R]/Count 1>>\nendobj\n");
        out.extend_from_slice(b"3 0 obj\n<</Type/Page/Parent 2 0 R/MediaBox 4 0 R>>\nendobj\n");
        out.extend_from_slice(b"4 0 obj\n[0 0 612 792]\nendobj\n");
        let repaired = rebuild_from_objects(&out).expect("rebuild should succeed");
        let doc = lopdf::Document::load_mem(&repaired).expect("rebuilt pdf should load");
        assert_eq!(doc.get_pages().len(), 1);
        assert!(doc.objects.contains_key(&(4, 0)));
    }

    #[test]
    fn healthy_pdf_needs_no_pointer_fix() {
        let bytes = simple_pdf();
        assert!(fix_startxref(&bytes).is_none());
    }
}
