//! GlassPress font optimizer — pure-Rust embedded font size reduction.
//!
//! 1. **Dead SFNT table stripping**: Office / Word / LibreOffice / Chrome PDFs
//!    routinely embed 100–900 KB of unused OpenType layout, signature, bitmap,
//!    and metadata tables (`GPOS`, `GSUB`, `GDEF`, `DSIG`, `EBDT`, `EBLC`,
//!    `meta`, `hdmx`, `LTSH`, `VDMX`, etc.) inside `FontFile2` streams.
//!    PDF renderers position glyphs directly from the content stream and never
//!    use these tables — stripping them is 100% visually lossless.
//! 2. **Space-only embedded font replacement**: Word/Office PDFs often embed
//!    an entire 130+ KB font (like `Calibri`) solely for ASCII space (`32`).
//!    Replacing its descriptor's font stream while preserving `/Widths` saves
//!    100% of the embedded font bytes with zero visual change.
//! 3. **Hinting table stripping** (aggressive pass when still above target):
//!    drops `cvt `, `fpgm`, `prep`, `gasp` bytecode hints.
//! 4. **Deprecated descriptor stream cleanup**: drops `/CIDSet` and `/CharSet`
//!    when safe.

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use lopdf::{Document, Object, ObjectId};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};

use super::{CompressOptions, Report};

fn method(id: &'static str, name: &'static str, stage: u8) -> super::MethodReport {
    super::MethodReport { id, name, stage }
}

/// Non-rendering SFNT tables that PDF viewers (PDF.js, Acrobat, Chrome, Edge,
/// Preview) never consult when drawing PDF glyph codes.
const SAFE_DROP_TABLES: &[[u8; 4]] = &[
    *b"GPOS", *b"GSUB", *b"GDEF", *b"JSTF", *b"BASE", *b"MATH", *b"DSIG", *b"EBLC", *b"EBDT",
    *b"CBDT", *b"CBLC", *b"sbix", *b"meta", *b"hdmx", *b"LTSH", *b"VDMX", *b"PCLT", *b"STAT",
    *b"SVG ", *b"COLR", *b"CPAL", *b"kern", *b"MERG", *b"morx", *b"mort", *b"feat", *b"prop",
    *b"opbd", *b"lcar", *b"bsln", *b"ankr", *b"just",
];

/// Hinting/grid-fitting tables dropped only when aggressive optimization is
/// needed (still preserves exact outlines and character spacing).
const HINT_DROP_TABLES: &[[u8; 4]] = &[*b"cvt ", *b"fpgm", *b"prep", *b"gasp"];

#[derive(Default, Clone, Debug)]
pub struct FontOptStats {
    pub bytes_saved: i64,
    pub tables_stripped_fonts: u32,
    pub space_only_dropped: u32,
    pub cidset_dropped: u32,
    pub hints_stripped: u32,
}

/// Run font optimizations on `doc`. When `strip_hints` is true, also drops
/// TrueType bytecode hinting programs (`cvt `, `fpgm`, `prep`, `gasp`).
pub fn optimize_fonts<F: FnMut(&str, &str)>(
    doc: &mut Document,
    report: &mut Report,
    opts: &CompressOptions,
    strip_hints: bool,
    log: &mut F,
) -> FontOptStats {
    let mut stats = FontOptStats::default();

    // 1. Space-only embedded font optimization (100% lossless).
    if opts.enabled("font-remove-embedded-unused") {
        let saved = drop_space_only_fonts(doc, log);
        if saved > 0 {
            stats.bytes_saved += saved;
            stats.space_only_dropped += 1;
            report.apply(method(
                "font-remove-embedded-unused",
                "Drop space-only / unused embedded fonts",
                8,
            ));
        }
    }

    // 2. Drop deprecated /CIDSet & /CharSet entries when enabled.
    if opts.enabled("font-remove-cidset") {
        let mut desc_ids: Vec<ObjectId> = Vec::new();
        for (&id, obj) in &doc.objects {
            if let Object::Dictionary(d) = obj {
                let is_desc = matches!(d.get(b"Type"), Ok(Object::Name(n)) if n.as_slice() == b"FontDescriptor");
                if is_desc && d.get(b"CIDSet").is_ok() {
                    desc_ids.push(id);
                }
            }
        }
        for id in desc_ids {
            if let Some(Object::Dictionary(d)) = doc.objects.get_mut(&id) {
                if d.remove(b"CIDSet").is_some() {
                    stats.cidset_dropped += 1;
                }
            }
        }
        if stats.cidset_dropped > 0 {
            report.apply(method("font-remove-cidset", "Remove /CIDSet", 8));
        }
    }

    // 3. Strip dead OpenType / signature / bitmap tables from FontFile2 SFNT streams.
    if opts.enabled("font-subset-ttf")
        || opts.enabled("font-remove-hints")
        || opts.enabled("font-remove-glyph-hints")
    {
        let mut font_file_ids: HashSet<ObjectId> = HashSet::new();
        fn collect_font_files(obj: &Object, out: &mut HashSet<ObjectId>, depth: u32) {
            if depth > 16 {
                return;
            }
            match obj {
                Object::Dictionary(d) => {
                    if let Ok(Object::Reference(ff_id)) = d.get(b"FontFile2") {
                        out.insert(*ff_id);
                    }
                    for (_, v) in d.iter() {
                        collect_font_files(v, out, depth + 1);
                    }
                }
                Object::Array(arr) => {
                    for v in arr {
                        collect_font_files(v, out, depth + 1);
                    }
                }
                _ => {}
            }
        }
        for (&id, obj) in &doc.objects {
            collect_font_files(obj, &mut font_file_ids, 0);
            if let Object::Stream(s) = obj {
                if s.dict.get(b"Length1").is_ok()
                    && !matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n.as_slice() == b"Image")
                {
                    font_file_ids.insert(id);
                }
            }
        }

        let mut ids: Vec<ObjectId> = font_file_ids.into_iter().collect();
        ids.sort();
        for ff_id in ids {
            let (orig_compressed_len, is_flate, raw_ttf) = match doc.objects.get(&ff_id) {
                Some(Object::Stream(s)) => {
                    let is_fl = matches!(s.dict.get(b"Filter"), Ok(Object::Name(n)) if n.as_slice() == b"FlateDecode");
                    let is_unfiltered = s.dict.get(b"Filter").is_err();
                    if !is_fl && !is_unfiltered {
                        log(
                            "info",
                            &format!("SFNT #{}: skip filter {:?}", ff_id.0, s.dict.get(b"Filter")),
                        );
                        continue;
                    }
                    let decoded = if is_fl {
                        let mut out = Vec::new();
                        if let Err(err) =
                            ZlibDecoder::new(s.content.as_slice()).read_to_end(&mut out)
                        {
                            log("info", &format!("SFNT #{}: zlib err {err}", ff_id.0));
                            continue;
                        }
                        out
                    } else {
                        s.content.clone()
                    };
                    (s.content.len(), is_fl, decoded)
                }
                other => {
                    log(
                        "info",
                        &format!("SFNT #{}: not stream ({:?})", ff_id.0, other.is_some()),
                    );
                    continue;
                }
            };

            let allow_hints = strip_hints && opts.enabled("font-remove-glyph-hints");
            let Some((new_ttf, removed_tags)) = strip_sfnt_tables(&raw_ttf, allow_hints) else {
                log(
                    "info",
                    &format!(
                        "SFNT #{}: strip_sfnt_tables returned None (len={})",
                        ff_id.0,
                        raw_ttf.len()
                    ),
                );
                continue;
            };
            if removed_tags.is_empty() && !allow_hints {
                continue;
            }

            let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
            if enc.write_all(&new_ttf).is_err() {
                continue;
            }
            let Ok(new_compressed) = enc.finish() else {
                continue;
            };

            if new_compressed.len() < orig_compressed_len
                || (!is_flate && new_compressed.len() < raw_ttf.len())
            {
                let saved = orig_compressed_len as i64 - new_compressed.len() as i64;
                if let Some(Object::Stream(s)) = doc.objects.get_mut(&ff_id) {
                    s.dict.set("Length1", Object::Integer(new_ttf.len() as i64));
                    s.dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
                    s.dict.remove(b"DecodeParms");
                    s.set_content(new_compressed);
                }
                stats.bytes_saved += saved.max(0);
                stats.tables_stripped_fonts += 1;
                if allow_hints {
                    stats.hints_stripped += 1;
                }
                log(
                    "ok",
                    &format!(
                        "Font #{}: stripped {} table(s) [{}] (-{:.1} KB)",
                        ff_id.0,
                        removed_tags.len(),
                        removed_tags.join(","),
                        saved as f64 / 1024.0
                    ),
                );
                report.apply(method(
                    "font-subset-ttf",
                    "Strip dead OpenType/SFNT font tables",
                    8,
                ));
                if allow_hints {
                    report.apply(method(
                        "font-remove-glyph-hints",
                        "Remove glyph hinting tables",
                        8,
                    ));
                }
            }
        }
    }

    // 4. GID-preserving glyph subsetting + per-glyph hinting instruction strip
    //    for Identity-H CIDFontType2 fonts (when enabled).
    if opts.enabled("font-subset-ttf") {
        let sub_saved = subset_identity_h_fonts(doc, report, log, strip_hints);
        stats.bytes_saved += sub_saved;
    }

    // 5. Strip per-glyph TrueType bytecode hints inside `glyf` on ALL FontFile2
    //    streams when aggressive hint stripping is requested.
    if strip_hints && opts.enabled("font-remove-glyph-hints") {
        let gh_saved = strip_all_glyf_hints_and_name(doc, report, log);
        stats.bytes_saved += gh_saved;
    }

    stats
}

fn strip_all_glyf_hints_and_name<F: FnMut(&str, &str)>(
    doc: &mut Document,
    report: &mut Report,
    log: &mut F,
) -> i64 {
    let mut ff_ids: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter_map(|(&id, obj)| match obj {
            Object::Stream(s)
                if s.dict.get(b"Length1").is_ok()
                    && !matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n.as_slice() == b"Image") =>
            {
                Some(id)
            }
            _ => None,
        })
        .collect();
    ff_ids.sort();

    let mut total_saved = 0i64;
    for ff_id in ff_ids {
        let (orig_len, raw_ttf) = match doc.objects.get(&ff_id) {
            Some(Object::Stream(s)) => {
                if !matches!(s.dict.get(b"Filter"), Ok(Object::Name(n)) if n.as_slice() == b"FlateDecode")
                {
                    continue;
                }
                let mut out = Vec::new();
                if ZlibDecoder::new(s.content.as_slice())
                    .read_to_end(&mut out)
                    .is_err()
                {
                    continue;
                }
                (s.content.len(), out)
            }
            _ => continue,
        };
        let Some((new_ttf, bytes_removed)) = strip_glyf_instructions_and_name(&raw_ttf) else {
            continue;
        };
        if bytes_removed == 0 {
            continue;
        }
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
        if enc.write_all(&new_ttf).is_err() {
            continue;
        }
        let Ok(compressed) = enc.finish() else {
            continue;
        };
        if compressed.len() < orig_len {
            let saved = orig_len as i64 - compressed.len() as i64;
            if let Some(Object::Stream(s)) = doc.objects.get_mut(&ff_id) {
                s.dict.set("Length1", Object::Integer(new_ttf.len() as i64));
                s.set_content(compressed);
            }
            total_saved += saved;
            log(
                "ok",
                &format!(
                    "Font #{}: stripped glyph bytecode hints & name bloat (-{:.1} KB)",
                    ff_id.0,
                    saved as f64 / 1024.0
                ),
            );
            report.apply(method(
                "font-remove-glyph-hints",
                "Remove per-glyph bytecode hints",
                8,
            ));
        }
    }
    total_saved
}

/// Parse a `/ToUnicode` CMap stream (`beginbfchar` / `beginbfrange`), handling
/// both multi-line and single-line CMaps cleanly.
fn parse_tounicode_cmap(data: &[u8]) -> HashMap<u16, char> {
    let mut map = HashMap::new();
    let text = String::from_utf8_lossy(data);

    // 1. beginbfchar ... endbfchar (works across single-line or multi-line blocks)
    let mut rest = text.as_ref();
    while let Some(pos) = rest.find("beginbfchar") {
        let after = &rest[pos + "beginbfchar".len()..];
        let Some(end_pos) = after.find("endbfchar") else {
            break;
        };
        let block = &after[..end_pos];
        let hexes = extract_angle_hexes(block);
        for pair in hexes.chunks_exact(2) {
            if let (Some(k), Some(ch)) = (parse_u16_hex(&pair[0]), parse_unicode_hex(&pair[1])) {
                map.insert(k, ch);
            }
        }
        rest = &after[end_pos + "endbfchar".len()..];
    }

    // 2. beginbfrange ... endbfrange
    let mut rest = text.as_ref();
    while let Some(pos) = rest.find("beginbfrange") {
        let after = &rest[pos + "beginbfrange".len()..];
        let Some(end_pos) = after.find("endbfrange") else {
            break;
        };
        let block = &after[..end_pos];
        let hexes = extract_angle_hexes(block);
        if !block.contains('[') {
            for triple in hexes.chunks_exact(3) {
                if let (Some(start), Some(end), Some(dst_ch)) = (
                    parse_u16_hex(&triple[0]),
                    parse_u16_hex(&triple[1]),
                    parse_unicode_hex(&triple[2]),
                ) {
                    let base_u = dst_ch as u32;
                    for code in start..=end {
                        if let Some(c) = char::from_u32(base_u + (code - start) as u32) {
                            map.insert(code, c);
                        }
                    }
                }
            }
        }
        rest = &after[end_pos + "endbfrange".len()..];
    }
    map
}

fn extract_angle_hexes(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(a) = rest.find('<') {
        let after = &rest[a + 1..];
        if let Some(b) = after.find('>') {
            out.push(after[..b].trim().to_string());
            rest = &after[b + 1..];
        } else {
            break;
        }
    }
    out
}

fn parse_u16_hex(h: &str) -> Option<u16> {
    let clean: String = h.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.is_empty() || clean.len() > 4 {
        return None;
    }
    u16::from_str_radix(&clean, 16).ok()
}

fn parse_unicode_hex(h: &str) -> Option<char> {
    let clean: String = h.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() == 4 {
        let u = u16::from_str_radix(&clean, 16).ok()?;
        char::from_u32(u as u32)
    } else {
        None
    }
}

/// Map a printable Unicode char to its single-byte WinAnsi code if representable.
fn unicode_to_winansi(c: char) -> Option<u8> {
    match c {
        ' '..='~' => Some(c as u8),
        '\u{00A0}' => Some(0x20),
        '\u{F0B7}' | '\u{2022}' => Some(0x95), // bullet
        '\u{2018}' => Some(0x91),
        '\u{2019}' => Some(0x92),
        '\u{201C}' => Some(0x93),
        '\u{201D}' => Some(0x94),
        '\u{2013}' => Some(0x96),
        '\u{2014}' => Some(0x97),
        '\u{2026}' => Some(0x85),
        '\u{20AC}' => Some(0x80),
        '\u{00A9}' => Some(0xA9),
        '\u{00AE}' => Some(0xAE),
        '\u{00B0}' => Some(0xB0),
        '\u{00B7}' => Some(0xB7),
        '\u{00D7}' => Some(0xD7),
        '\u{00F7}' => Some(0xF7),
        '\u{00E0}'..='\u{00FF}' | '\u{00C0}'..='\u{00DF}' => Some(c as u8),
        _ => None,
    }
}

fn pick_base14(flags: i64, base_name: &[u8]) -> &'static [u8] {
    let name_l = String::from_utf8_lossy(base_name).to_lowercase();
    let is_mono = (flags & 1) != 0 || name_l.contains("mono") || name_l.contains("courier") || name_l.contains("consol");
    let is_serif = (flags & 2) != 0 || name_l.contains("times") || name_l.contains("serif") || name_l.contains("cambria") || name_l.contains("georgia");
    let is_italic = (flags & 64) != 0 || name_l.contains("italic") || name_l.contains("oblique");
    let is_bold = name_l.contains("bold") || name_l.contains("black") || name_l.contains("heavy") || name_l.contains("semibold");

    if is_mono {
        match (is_bold, is_italic) {
            (true, true) => b"Courier-BoldOblique",
            (true, false) => b"Courier-Bold",
            (false, true) => b"Courier-Oblique",
            (false, false) => b"Courier",
        }
    } else if is_serif {
        match (is_bold, is_italic) {
            (true, true) => b"Times-BoldItalic",
            (true, false) => b"Times-Bold",
            (false, true) => b"Times-Italic",
            (false, false) => b"Times-Roman",
        }
    } else {
        match (is_bold, is_italic) {
            (true, true) => b"Helvetica-BoldOblique",
            (true, false) => b"Helvetica-Bold",
            (false, true) => b"Helvetica-Oblique",
            (false, false) => b"Helvetica",
        }
    }
}

/// Extreme vector-preserving compression: converts embedded `Type0` `Identity-H`
/// fonts whose used glyphs all map cleanly to WinAnsi via `/ToUnicode` into
/// built-in **Standard-14 Type1 fonts** (`0 bytes` embedded!), rewriting every
/// 2-byte `<XXXX>` glyph string in content streams to 1-byte literal `(ASCII)`.
/// Text stays 100% vector, infinite DPI, searchable, and selectable!
pub fn convert_tounicode_fonts_to_base14<F: FnMut(&str, &str)>(
    doc: &mut Document,
    report: &mut Report,
    log: &mut F,
) -> u32 {
    // 1. Find eligible Type0 Identity-H fonts with /ToUnicode CMaps.
    struct FontConv {
        font_id: ObjectId,
        cmap: HashMap<u16, u8>,
        base14: &'static [u8],
    }

    let mut eligible: HashMap<ObjectId, FontConv> = HashMap::new();
    let mut font_ids: Vec<ObjectId> = doc.objects.keys().copied().collect();
    font_ids.sort();

    for fid in font_ids {
        let Some(Object::Dictionary(fd)) = doc.objects.get(&fid) else {
            continue;
        };
        if !matches!(fd.get(b"Type"), Ok(Object::Name(n)) if n.as_slice() == b"Font")
            || !matches!(fd.get(b"Subtype"), Ok(Object::Name(n)) if n.as_slice() == b"Type0")
            || !matches!(fd.get(b"Encoding"), Ok(Object::Name(n)) if n.as_slice() == b"Identity-H")
        {
            continue;
        }
        let Ok(Object::Reference(tu_id)) = fd.get(b"ToUnicode") else {
            continue;
        };
        let Some(Object::Stream(tu_stream)) = doc.objects.get(tu_id) else {
            continue;
        };
        let Ok(tu_plain) = tu_stream.get_plain_content() else {
            continue;
        };
        let umap = parse_tounicode_cmap(&tu_plain);
        if umap.is_empty() {
            continue;
        }
        let mut wmap: HashMap<u16, u8> = HashMap::new();
        for (k, ch) in umap {
            if let Some(b) = unicode_to_winansi(ch) {
                wmap.insert(k, b);
            }
        }
        if wmap.is_empty() {
            continue;
        }

        // Pull Flags / StemV / FontName from descendant FontDescriptor (ref or inline).
        let mut flags = 0i64;
        let mut base_name = fd
            .get(b"BaseFont")
            .ok()
            .and_then(|o| o.as_name().ok())
            .unwrap_or(b"Helvetica")
            .to_vec();
        if let Ok(arr_obj) = fd.get(b"DescendantFonts") {
            let desc_arr = match arr_obj {
                Object::Array(a) => Some(a),
                Object::Reference(rid) => doc.objects.get(rid).and_then(|o| o.as_array().ok()),
                _ => None,
            };
            if let Some(arr) = desc_arr {
                let cid_opt = match arr.first() {
                    Some(Object::Dictionary(d)) => Some(d),
                    Some(Object::Reference(cid)) => doc.objects.get(cid).and_then(|o| o.as_dict().ok()),
                    _ => None,
                };
                if let Some(cid_d) = cid_opt {
                    let fdesc_opt = match cid_d.get(b"FontDescriptor") {
                        Ok(Object::Dictionary(d)) => Some(d),
                        Ok(Object::Reference(did)) => doc.objects.get(did).and_then(|o| o.as_dict().ok()),
                        _ => None,
                    };
                    if let Some(fdesc) = fdesc_opt {
                        flags = fdesc.get(b"Flags").ok().and_then(|o| o.as_i64().ok()).unwrap_or(0);
                        if let Ok(Object::Integer(stem_v)) = fdesc.get(b"StemV") {
                            if *stem_v >= 110 && !String::from_utf8_lossy(&base_name).to_lowercase().contains("bold") {
                                base_name.extend_from_slice(b"-Bold");
                            }
                        }
                    }
                }
            }
        }

        eligible.insert(
            fid,
            FontConv {
                font_id: fid,
                cmap: wmap,
                base14: pick_base14(flags, &base_name),
            },
        );
    }

    if eligible.is_empty() {
        return 0;
    }

    // 2. Verify EVERY used glyph ID across ALL content streams for each font maps to WinAnsi.
    let mut all_ok: HashMap<ObjectId, bool> = eligible.keys().map(|&id| (id, true)).collect();
    let mut pages = super::collect_page_ids(doc);
    pages.sort();

    // Collect every content stream id and its resource font map.
    let mut stream_font_maps: Vec<(ObjectId, HashMap<Vec<u8>, ObjectId>)> = Vec::new();
    for pid in &pages {
        let Some(res) = resolve_page_res(doc, *pid) else {
            continue;
        };
        let mut fmap: HashMap<Vec<u8>, ObjectId> = HashMap::new();
        let font_dict = match res.get(b"Font") {
            Ok(Object::Dictionary(d)) => Some(d),
            Ok(Object::Reference(rid)) => doc.objects.get(rid).and_then(|o| o.as_dict().ok()),
            _ => None,
        };
        if let Some(fd) = font_dict {
            for (name, val) in fd.iter() {
                if let Object::Reference(fid) = val {
                    if eligible.contains_key(fid) {
                        fmap.insert(name.clone(), *fid);
                    }
                }
            }
        }
        if fmap.is_empty() {
            continue;
        }
        let Some(pd) = doc.objects.get(pid).and_then(|o| o.as_dict().ok()) else {
            continue;
        };
        let cids: Vec<ObjectId> = match pd.get(b"Contents") {
            Ok(Object::Reference(id)) => vec![*id],
            Ok(Object::Array(arr)) => arr
                .iter()
                .filter_map(|o| match o {
                    Object::Reference(id) => Some(*id),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        for cid in cids {
            if let Some(Object::Stream(s)) = doc.objects.get(&cid) {
                if let Ok(plain) = s.get_plain_content() {
                    let mut used: HashMap<ObjectId, HashSet<u16>> = HashMap::new();
                    scan_used_gids(&plain, &fmap, &mut used);
                    for (fid, gids) in used {
                        if let Some(conv) = eligible.get(&fid) {
                            if gids.iter().any(|g| !conv.cmap.contains_key(g)) {
                                all_ok.insert(fid, false);
                            }
                        }
                    }
                }
            }
            stream_font_maps.push((cid, fmap.clone()));
        }
    }

    let convertible: HashSet<ObjectId> = all_ok
        .into_iter()
        .filter_map(|(id, ok)| if ok { Some(id) } else { None })
        .collect();
    if convertible.is_empty() {
        return 0;
    }

    // 3. Rewrite content streams: convert 2-byte `<XXXX>` → 1-byte `(ASCII)` for converted fonts!
    for (cid, fmap) in &stream_font_maps {
        let local_fmap: HashMap<Vec<u8>, &HashMap<u16, u8>> = fmap
            .iter()
            .filter_map(|(name, fid)| {
                if convertible.contains(fid) {
                    eligible.get(fid).map(|c| (name.clone(), &c.cmap))
                } else {
                    None
                }
            })
            .collect();
        if local_fmap.is_empty() {
            continue;
        }
        let plain = match doc.objects.get(cid) {
            Some(Object::Stream(s)) => match s.get_plain_content() {
                Ok(p) => p,
                Err(_) => continue,
            },
            _ => continue,
        };
        let rewritten = rewrite_gid_strings_to_winansi(&plain, &local_fmap);
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
        if enc.write_all(&rewritten).is_err() {
            continue;
        }
        let Ok(compressed) = enc.finish() else {
            continue;
        };
        if let Some(Object::Stream(s)) = doc.objects.get_mut(cid) {
            s.dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
            s.dict.remove(b"DecodeParms");
            s.set_content(compressed);
        }
    }

    // 4. Replace converted font dictionaries with clean zero-byte Base-14 Type1 fonts!
    let mut converted_count = 0u32;
    let mut conv_ids: Vec<ObjectId> = convertible.into_iter().collect();
    conv_ids.sort();
    for fid in conv_ids {
        let Some(conv) = eligible.get(&fid) else {
            continue;
        };
        let mut new_dict = lopdf::Dictionary::new();
        new_dict.set("Type", Object::Name(b"Font".to_vec()));
        new_dict.set("Subtype", Object::Name(b"Type1".to_vec()));
        new_dict.set("BaseFont", Object::Name(conv.base14.to_vec()));
        new_dict.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
        doc.objects.insert(conv.font_id, Object::Dictionary(new_dict));
        converted_count += 1;
        log(
            "ok",
            &format!(
                "Font #{}: ToUnicode → Base-14 /{} (0 B embedded!)",
                fid.0,
                String::from_utf8_lossy(conv.base14)
            ),
        );
    }

    if converted_count > 0 {
        report.apply(method(
            "font-remove-embedded-cidfonts",
            "Re-encode CIDFonts to Standard-14 Base fonts",
            8,
        ));
    }
    converted_count
}

fn rewrite_gid_strings_to_winansi(
    bytes: &[u8],
    fmap: &HashMap<Vec<u8>, &HashMap<u16, u8>>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut active: Option<&HashMap<u16, u8>> = None;
    let mut stack: Vec<Option<&HashMap<u16, u8>>> = Vec::new();
    let mut last_name: Option<Vec<u8>> = None;

    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            out.push(c);
            i += 1;
            continue;
        }
        if c == b'%' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            out.extend_from_slice(&bytes[start..i]);
            continue;
        }
        if c == b'/' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !b"()<>[]{}/%".contains(&bytes[i])
            {
                i += 1;
            }
            last_name = Some(bytes[start + 1..i].to_vec());
            out.extend_from_slice(&bytes[start..i]);
            continue;
        }
        if c == b'<' && bytes.get(i + 1) != Some(&b'<') {
            let start = i;
            let (raw, next) = parse_hex_string(bytes, i);
            i = next;
            if let Some(cmap) = active {
                if raw.len() % 2 == 0 {
                    let mut ascii = Vec::with_capacity(raw.len() / 2);
                    let mut ok = true;
                    for pair in raw.chunks_exact(2) {
                        let g = u16::from_be_bytes([pair[0], pair[1]]);
                        if let Some(&b) = cmap.get(&g) {
                            ascii.push(b);
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        out.push(b'(');
                        for b in ascii {
                            match b {
                                b'\\' | b'(' | b')' => {
                                    out.push(b'\\');
                                    out.push(b);
                                }
                                _ => out.push(b),
                            }
                        }
                        out.push(b')');
                        continue;
                    }
                }
            }
            out.extend_from_slice(&bytes[start..next]);
            continue;
        }
        if c == b'(' {
            let start = i;
            let (raw, next) = parse_literal_string(bytes, i);
            i = next;
            if let Some(cmap) = active {
                if raw.len() % 2 == 0 {
                    let mut ascii = Vec::with_capacity(raw.len() / 2);
                    let mut ok = true;
                    for pair in raw.chunks_exact(2) {
                        let g = u16::from_be_bytes([pair[0], pair[1]]);
                        if let Some(&b) = cmap.get(&g) {
                            ascii.push(b);
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        out.push(b'(');
                        for b in ascii {
                            match b {
                                b'\\' | b'(' | b')' => {
                                    out.push(b'\\');
                                    out.push(b);
                                }
                                _ => out.push(b),
                            }
                        }
                        out.push(b')');
                        continue;
                    }
                }
            }
            out.extend_from_slice(&bytes[start..next]);
            continue;
        }
        if b"()<>[]{}".contains(&c) {
            out.push(c);
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !b"()<>[]{}/%".contains(&bytes[i])
        {
            i += 1;
        }
        let tok = &bytes[start..i];
        out.extend_from_slice(tok);
        match tok {
            b"q" => stack.push(active),
            b"Q" => {
                if let Some(prev) = stack.pop() {
                    active = prev;
                }
            }
            b"Tf" => {
                if let Some(name) = last_name.take() {
                    active = fmap.get(&name).copied();
                }
            }
            _ => {}
        }
    }
    out
}

/// Remove per-glyph hinting bytecode instructions from `glyf` (simple and
/// composite glyphs) and clear verbose metadata strings in `name`.
pub fn strip_glyf_instructions_and_name(data: &[u8]) -> Option<(Vec<u8>, usize)> {
    if data.len() < 12 {
        return None;
    }
    let sfnt_ver = &data[0..4];
    if sfnt_ver != [0x00, 0x01, 0x00, 0x00] && sfnt_ver != b"true" {
        return None;
    }
    let num_tables = u16::from_be_bytes([data[4], data[5]]) as usize;
    if num_tables == 0 || data.len() < 12 + num_tables * 16 {
        return None;
    }

    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(num_tables);
    let mut head_idx = None;
    let mut maxp_idx = None;
    let mut loca_idx = None;
    let mut glyf_idx = None;
    let mut name_idx = None;

    for i in 0..num_tables {
        let off = 12 + i * 16;
        let tag = [data[off], data[off + 1], data[off + 2], data[off + 3]];
        let t_off = u32::from_be_bytes([data[off + 8], data[off + 9], data[off + 10], data[off + 11]]) as usize;
        let t_len = u32::from_be_bytes([data[off + 12], data[off + 13], data[off + 14], data[off + 15]]) as usize;
        let t_end = t_off.checked_add(t_len)?;
        if t_end > data.len() {
            return None;
        }
        match &tag {
            b"head" => head_idx = Some(i),
            b"maxp" => maxp_idx = Some(i),
            b"loca" => loca_idx = Some(i),
            b"glyf" => glyf_idx = Some(i),
            b"name" => name_idx = Some(i),
            _ => {}
        }
        tables.push((tag, data[t_off..t_end].to_vec()));
    }

    let mut removed_bytes = 0usize;

    // 1. Strip per-glyph bytecode instructions inside `glyf`
    if let (Some(hi), Some(mi), Some(li), Some(gi)) = (head_idx, maxp_idx, loca_idx, glyf_idx) {
        let head = &tables[hi].1;
        let maxp = &tables[mi].1;
        if head.len() >= 52 && maxp.len() >= 6 {
            let loc_fmt = i16::from_be_bytes([head[50], head[51]]);
            let num_glyphs = u16::from_be_bytes([maxp[4], maxp[5]]) as usize;
            let loca = &tables[li].1;
            let mut offsets = Vec::with_capacity(num_glyphs + 1);
            let loca_ok = if loc_fmt == 0 && loca.len() >= (num_glyphs + 1) * 2 {
                for g in 0..=num_glyphs {
                    offsets.push(u16::from_be_bytes([loca[g * 2], loca[g * 2 + 1]]) as usize * 2);
                }
                true
            } else if loc_fmt == 1 && loca.len() >= (num_glyphs + 1) * 4 {
                for g in 0..=num_glyphs {
                    let o = g * 4;
                    offsets.push(u32::from_be_bytes([loca[o], loca[o + 1], loca[o + 2], loca[o + 3]]) as usize);
                }
                true
            } else {
                false
            };

            if loca_ok && num_glyphs > 0 {
                let glyf = &tables[gi].1;
                let mut new_glyf = Vec::with_capacity(glyf.len());
                let mut new_offsets = Vec::with_capacity(num_glyphs + 1);

                for g in 0..num_glyphs {
                    new_offsets.push(new_glyf.len());
                    let s = offsets[g];
                    let e = offsets[g + 1];
                    if e <= s || e > glyf.len() || e - s < 10 {
                        continue;
                    }
                    let slice = &glyf[s..e];
                    let n_contours = i16::from_be_bytes([slice[0], slice[1]]);
                    if n_contours >= 0 {
                        // Simple glyph
                        let hdr_end = 10 + (n_contours as usize) * 2;
                        if hdr_end + 2 <= slice.len() {
                            let instr_len = u16::from_be_bytes([slice[hdr_end], slice[hdr_end + 1]]) as usize;
                            let after_instr = hdr_end + 2 + instr_len;
                            if instr_len > 0 && after_instr <= slice.len() {
                                new_glyf.extend_from_slice(&slice[..hdr_end]);
                                new_glyf.extend_from_slice(&[0, 0]); // instructionLength = 0
                                new_glyf.extend_from_slice(&slice[after_instr..]);
                                removed_bytes += instr_len;
                            } else {
                                new_glyf.extend_from_slice(slice);
                            }
                        } else {
                            new_glyf.extend_from_slice(slice);
                        }
                    } else {
                        // Composite glyph: clear WE_HAVE_INSTRUCTIONS (0x0100) and drop trailing instructions.
                        let mut p = 10usize;
                        let mut comp_end = slice.len();
                        let mut out_comp = slice[..10].to_vec();
                        let mut valid = true;
                        loop {
                            if p + 4 > slice.len() {
                                valid = false;
                                break;
                            }
                            let mut flags = u16::from_be_bytes([slice[p], slice[p + 1]]);
                            flags &= !0x0100; // clear WE_HAVE_INSTRUCTIONS
                            out_comp.extend_from_slice(&flags.to_be_bytes());
                            out_comp.extend_from_slice(&slice[p + 2..p + 4]);
                            p += 4;
                            let extra = (if flags & 0x0001 != 0 { 4 } else { 2 })
                                + (if flags & 0x0008 != 0 {
                                    2
                                } else if flags & 0x0040 != 0 {
                                    4
                                } else if flags & 0x0080 != 0 {
                                    8
                                } else {
                                    0
                                });
                            if p + extra > slice.len() {
                                valid = false;
                                break;
                            }
                            out_comp.extend_from_slice(&slice[p..p + extra]);
                            p += extra;
                            if flags & 0x0020 == 0 {
                                comp_end = p;
                                break;
                            }
                        }
                        if valid && comp_end < slice.len() {
                            removed_bytes += slice.len() - comp_end;
                            new_glyf.extend_from_slice(&out_comp);
                        } else {
                            new_glyf.extend_from_slice(slice);
                        }
                    }
                    while new_glyf.len() % 2 != 0 {
                        new_glyf.push(0);
                    }
                }
                new_offsets.push(new_glyf.len());

                let use_long = new_glyf.len() > (u16::MAX as usize * 2) || loc_fmt == 1;
                let mut new_loca = Vec::with_capacity((num_glyphs + 1) * if use_long { 4 } else { 2 });
                if use_long {
                    for o in new_offsets {
                        new_loca.extend_from_slice(&(o as u32).to_be_bytes());
                    }
                    tables[hi].1[50..52].copy_from_slice(&1i16.to_be_bytes());
                } else {
                    for o in new_offsets {
                        new_loca.extend_from_slice(&((o / 2) as u16).to_be_bytes());
                    }
                    tables[hi].1[50..52].copy_from_slice(&0i16.to_be_bytes());
                }
                tables[gi].1 = new_glyf;
                tables[li].1 = new_loca;
            }
        }
    }

    // 2. Replace verbose `name` table (license essays, trademarks, 12 KB of strings)
    //    with a valid minimal empty format-0 `name` table (6 bytes!).
    if let Some(ni) = name_idx {
        if tables[ni].1.len() > 64 {
            removed_bytes += tables[ni].1.len() - 6;
            tables[ni].1 = vec![0, 0, 0, 0, 0, 6]; // format=0, count=0, stringOffset=6
        }
    }

    if removed_bytes == 0 {
        return None;
    }

    tables.sort_by_key(|(tag, _)| *tag);
    let new_num = tables.len() as u16;
    let mut max_pow2 = 1u16;
    let mut entry_sel = 0u16;
    while (max_pow2 << 1) <= new_num {
        max_pow2 <<= 1;
        entry_sel += 1;
    }
    let search_range = max_pow2 * 16;
    let range_shift = new_num * 16 - search_range;

    let header_len = 12 + tables.len() * 16;
    let mut out = Vec::new();
    out.extend_from_slice(sfnt_ver);
    out.extend_from_slice(&new_num.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_sel.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());
    out.resize(header_len, 0);

    let mut head_offset = None;
    for (idx, (tag, body)) in tables.iter().enumerate() {
        let cur_off = out.len();
        if tag == b"head" {
            head_offset = Some(cur_off);
        }
        out.extend_from_slice(body);
        if tag == b"head" && body.len() >= 12 {
            out[cur_off + 8..cur_off + 12].fill(0);
        }
        let pad = (4 - (body.len() % 4)) % 4;
        for _ in 0..pad {
            out.push(0);
        }
        let csum = calc_checksum(&out[cur_off..cur_off + body.len() + pad]);
        let d = 12 + idx * 16;
        out[d..d + 4].copy_from_slice(tag);
        out[d + 4..d + 8].copy_from_slice(&csum.to_be_bytes());
        out[d + 8..d + 12].copy_from_slice(&(cur_off as u32).to_be_bytes());
        out[d + 12..d + 16].copy_from_slice(&(body.len() as u32).to_be_bytes());
    }
    if let Some(hoff) = head_offset {
        if hoff + 12 <= out.len() {
            let adj = 0xB1B0_AFBAu32.wrapping_sub(calc_checksum(&out));
            out[hoff + 8..hoff + 12].copy_from_slice(&adj.to_be_bytes());
        }
    }

    Some((out, removed_bytes))
}

/// Zero out unused glyph outlines in `glyf`/`loca`/`hmtx` for `Type0` fonts
/// using `/Encoding /Identity-H` and `/CIDFontType2` (preserving exact GIDs so
/// `/W`, `/ToUnicode`, text selection, and rendering stay 100% identical!).
fn subset_identity_h_fonts<F: FnMut(&str, &str)>(
    doc: &mut Document,
    report: &mut Report,
    log: &mut F,
    _strip_hints: bool,
) -> i64 {
    // 1. Collect all Type0 -> Identity-H -> CIDFontType2 -> FontFile2 mappings.
    let mut font_to_ff: HashMap<ObjectId, ObjectId> = HashMap::new();
    let mut eligible_ffs: HashSet<ObjectId> = HashSet::new();
    let mut all_ff_refs: HashMap<ObjectId, usize> = HashMap::new();

    for (&fid, obj) in &doc.objects {
        let Object::Dictionary(fd) = obj else {
            continue;
        };
        if !matches!(fd.get(b"Type"), Ok(Object::Name(n)) if n.as_slice() == b"Font") {
            continue;
        }
        // Track non-Type0 direct fontfile references so shared fonts are never subset unsafely.
        if let Ok(Object::Reference(did)) = fd.get(b"FontDescriptor") {
            if let Some(Object::Dictionary(desc)) = doc.objects.get(did) {
                if let Ok(Object::Reference(ff)) = desc.get(b"FontFile2") {
                    *all_ff_refs.entry(*ff).or_insert(0) += 1;
                }
            }
        }
        let is_type0 =
            matches!(fd.get(b"Subtype"), Ok(Object::Name(n)) if n.as_slice() == b"Type0");
        let is_id_h =
            matches!(fd.get(b"Encoding"), Ok(Object::Name(n)) if n.as_slice() == b"Identity-H");
        if !is_type0 || !is_id_h {
            continue;
        }
        let desc_arr = match fd.get(b"DescendantFonts") {
            Ok(Object::Array(a)) => a.clone(),
            Ok(Object::Reference(rid)) => match doc.objects.get(rid) {
                Some(Object::Array(a)) => a.clone(),
                _ => continue,
            },
            _ => continue,
        };
        let cid_dict_opt = match desc_arr.first() {
            Some(Object::Reference(cid_id)) => {
                doc.objects.get(cid_id).and_then(|o| o.as_dict().ok())
            }
            Some(Object::Dictionary(d)) => Some(d),
            _ => None,
        };
        let Some(cid_dict) = cid_dict_opt else {
            continue;
        };
        let is_cid_tt = matches!(cid_dict.get(b"Subtype"), Ok(Object::Name(n)) if n.as_slice() == b"CIDFontType2");
        if !is_cid_tt {
            continue;
        }
        let cid_map_ok = match cid_dict.get(b"CIDToGIDMap") {
            Ok(Object::Name(n)) => n.as_slice() == b"Identity",
            Err(_) => true, // default for CIDFontType2
            _ => false,
        };
        if !cid_map_ok {
            continue;
        }
        let desc_opt = match cid_dict.get(b"FontDescriptor") {
            Ok(Object::Reference(desc_id)) => {
                doc.objects.get(desc_id).and_then(|o| o.as_dict().ok())
            }
            Ok(Object::Dictionary(d)) => Some(d),
            _ => None,
        };
        let Some(desc) = desc_opt else {
            continue;
        };
        let Ok(Object::Reference(ff_id)) = desc.get(b"FontFile2") else {
            continue;
        };
        *all_ff_refs.entry(*ff_id).or_insert(0) += 1;
        font_to_ff.insert(fid, *ff_id);
        eligible_ffs.insert(*ff_id);
    }

    if font_to_ff.is_empty() {
        return 0;
    }

    // Never subset a FontFile2 that is also shared with a non-Identity-H font.
    let mut ff_id_counts: HashMap<ObjectId, usize> = HashMap::new();
    for &ff in font_to_ff.values() {
        *ff_id_counts.entry(ff).or_insert(0) += 1;
    }
    eligible_ffs.retain(|ff| {
        all_ff_refs.get(ff).copied().unwrap_or(0) == ff_id_counts.get(ff).copied().unwrap_or(0)
    });
    if eligible_ffs.is_empty() {
        return 0;
    }

    // 2. Scan all pages (and Form XObjects / AP streams) to collect used 2-byte GIDs per FontFile2.
    let mut used_gids: HashMap<ObjectId, HashSet<u16>> = HashMap::new();
    for &ff in &eligible_ffs {
        let mut s = HashSet::new();
        s.insert(0u16); // always keep .notdef
        used_gids.insert(ff, s);
    }

    let mut pages = super::collect_page_ids(doc);
    pages.sort();
    for pid in pages {
        let res = resolve_page_res(doc, pid);
        let mut font_map: HashMap<Vec<u8>, ObjectId> = HashMap::new();
        if let Some(ref rd) = res {
            extract_font_map(doc, rd, &font_to_ff, &mut font_map);
        }
        let content = collect_page_stream_bytes(doc, pid);
        if !content.is_empty() && !font_map.is_empty() {
            scan_used_gids(&content, &font_map, &mut used_gids);
        }
        // Also scan Form XObjects referenced from this page's resources.
        if let Some(ref rd) = res {
            scan_form_xobjects_gids(doc, rd, &font_to_ff, &font_map, &mut used_gids, 0);
        }
    }

    // 3. Zero out unused glyphs inside each eligible FontFile2 SFNT stream.
    let mut total_saved = 0i64;
    let mut ff_list: Vec<ObjectId> = eligible_ffs.into_iter().collect();
    ff_list.sort();

    for ff_id in ff_list {
        let Some(used) = used_gids.get(&ff_id) else {
            continue;
        };
        if used.len() <= 1 {
            // Only .notdef recorded — be safe and skip (might be drawn via an unscanned path).
            continue;
        }
        let (orig_len, raw_ttf) = match doc.objects.get(&ff_id) {
            Some(Object::Stream(s)) => {
                let is_fl = matches!(s.dict.get(b"Filter"), Ok(Object::Name(n)) if n.as_slice() == b"FlateDecode");
                if !is_fl {
                    continue;
                }
                let mut out = Vec::new();
                if ZlibDecoder::new(s.content.as_slice())
                    .read_to_end(&mut out)
                    .is_err()
                {
                    continue;
                }
                (s.content.len(), out)
            }
            _ => continue,
        };

        let Some((sub_ttf, kept_count, total_glyphs)) = zero_unused_sfnt_glyphs(&raw_ttf, used)
        else {
            continue;
        };
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
        if enc.write_all(&sub_ttf).is_err() {
            continue;
        }
        let Ok(compressed) = enc.finish() else {
            continue;
        };
        if compressed.len() < orig_len {
            let saved = orig_len as i64 - compressed.len() as i64;
            if let Some(Object::Stream(s)) = doc.objects.get_mut(&ff_id) {
                s.dict.set("Length1", Object::Integer(sub_ttf.len() as i64));
                s.set_content(compressed);
            }
            total_saved += saved;
            log(
                "ok",
                &format!(
                    "Subset font #{}: kept {kept_count}/{total_glyphs} glyphs (-{:.1} KB)",
                    ff_id.0,
                    saved as f64 / 1024.0
                ),
            );
            report.apply(method(
                "font-subset-ttf",
                "Subset unused TrueType glyphs",
                8,
            ));
        }
    }

    total_saved
}

fn resolve_page_res(doc: &Document, pid: ObjectId) -> Option<lopdf::Dictionary> {
    let mut cur = Some(pid);
    for _ in 0..32 {
        let cid = cur?;
        let d = doc.objects.get(&cid).and_then(|o| o.as_dict().ok())?;
        match d.get(b"Resources") {
            Ok(Object::Reference(rid)) => {
                return doc.objects.get(rid).and_then(|o| o.as_dict().ok()).cloned();
            }
            Ok(Object::Dictionary(rd)) => return Some(rd.clone()),
            _ => {}
        }
        cur = match d.get(b"Parent") {
            Ok(Object::Reference(p)) => Some(*p),
            _ => None,
        };
    }
    None
}

fn extract_font_map(
    doc: &Document,
    res: &lopdf::Dictionary,
    font_to_ff: &HashMap<ObjectId, ObjectId>,
    out: &mut HashMap<Vec<u8>, ObjectId>,
) {
    let font_dict = match res.get(b"Font") {
        Ok(Object::Dictionary(d)) => Some(d),
        Ok(Object::Reference(rid)) => doc.objects.get(rid).and_then(|o| o.as_dict().ok()),
        _ => None,
    };
    let Some(fd) = font_dict else { return };
    for (name, val) in fd.iter() {
        if let Object::Reference(fid) = val {
            if let Some(&ff_id) = font_to_ff.get(fid) {
                out.insert(name.clone(), ff_id);
            }
        }
    }
}

fn collect_page_stream_bytes(doc: &Document, pid: ObjectId) -> Vec<u8> {
    let mut out = Vec::new();
    let Some(d) = doc.objects.get(&pid).and_then(|o| o.as_dict().ok()) else {
        return out;
    };
    match d.get(b"Contents") {
        Ok(Object::Reference(id)) => {
            if let Some(Object::Stream(s)) = doc.objects.get(id) {
                if let Ok(p) = s.get_plain_content() {
                    out.extend_from_slice(&p);
                }
            }
        }
        Ok(Object::Array(arr)) => {
            for item in arr {
                if let Object::Reference(id) = item {
                    if let Some(Object::Stream(s)) = doc.objects.get(id) {
                        if let Ok(p) = s.get_plain_content() {
                            out.extend_from_slice(&p);
                            out.push(b'\n');
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn scan_form_xobjects_gids(
    doc: &Document,
    res: &lopdf::Dictionary,
    font_to_ff: &HashMap<ObjectId, ObjectId>,
    parent_map: &HashMap<Vec<u8>, ObjectId>,
    used_gids: &mut HashMap<ObjectId, HashSet<u16>>,
    depth: u32,
) {
    if depth > 4 {
        return;
    }
    let xobjs = match res.get(b"XObject") {
        Ok(Object::Dictionary(d)) => Some(d),
        Ok(Object::Reference(rid)) => doc.objects.get(rid).and_then(|o| o.as_dict().ok()),
        _ => None,
    };
    let Some(xo) = xobjs else { return };
    for (_, v) in xo.iter() {
        let Object::Reference(sid) = v else { continue };
        let Some(Object::Stream(s)) = doc.objects.get(sid) else {
            continue;
        };
        if !matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n.as_slice() == b"Form") {
            continue;
        }
        let mut local_map = parent_map.clone();
        let sub_res = match s.dict.get(b"Resources") {
            Ok(Object::Dictionary(d)) => Some(d.clone()),
            Ok(Object::Reference(rid)) => {
                doc.objects.get(rid).and_then(|o| o.as_dict().ok()).cloned()
            }
            _ => None,
        };
        if let Some(ref rd) = sub_res {
            extract_font_map(doc, rd, font_to_ff, &mut local_map);
        }
        if let Ok(data) = s.get_plain_content() {
            scan_used_gids(&data, &local_map, used_gids);
        }
        if let Some(ref rd) = sub_res {
            scan_form_xobjects_gids(doc, rd, font_to_ff, &local_map, used_gids, depth + 1);
        }
    }
}

/// Scan a decoded PDF content stream tracking `/Fn Tf` and extracting 2-byte
/// big-endian glyph IDs from `Tj`, `TJ`, `'`, `"` string operands.
fn scan_used_gids(
    bytes: &[u8],
    font_map: &HashMap<Vec<u8>, ObjectId>,
    used_gids: &mut HashMap<ObjectId, HashSet<u16>>,
) {
    let mut active_ff: Option<ObjectId> = None;
    let mut ff_stack: Vec<Option<ObjectId>> = Vec::new();
    let mut last_name: Option<Vec<u8>> = None;
    let mut pending_strs: Vec<Vec<u8>> = Vec::new();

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
        if c == b'/' {
            i += 1;
            let start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !b"()<>[]{}/%".contains(&bytes[i])
            {
                i += 1;
            }
            last_name = Some(bytes[start..i].to_vec());
            continue;
        }
        if c == b'(' {
            let (raw, next) = parse_literal_string(bytes, i);
            i = next;
            pending_strs.push(raw);
            continue;
        }
        if c == b'<' && bytes.get(i + 1) != Some(&b'<') {
            let (raw, next) = parse_hex_string(bytes, i);
            i = next;
            pending_strs.push(raw);
            continue;
        }
        if c == b'[' || c == b']' || c == b'{' || c == b'}' {
            i += 1;
            continue;
        }
        if c == b'<' && bytes.get(i + 1) == Some(&b'<') {
            i += 2;
            continue;
        }
        if c == b'>' && bytes.get(i + 1) == Some(&b'>') {
            i += 2;
            continue;
        }
        if c.is_ascii_digit() || c == b'-' || c == b'+' || c == b'.' {
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !b"()<>[]{}/%".contains(&bytes[i])
        {
            i += 1;
        }
        if i == start {
            i += 1;
            continue;
        }
        let op = &bytes[start..i];
        match op {
            b"q" => ff_stack.push(active_ff),
            b"Q" => {
                if let Some(prev) = ff_stack.pop() {
                    active_ff = prev;
                }
            }
            b"Tf" => {
                if let Some(name) = last_name.take() {
                    active_ff = font_map.get(&name).copied();
                }
                pending_strs.clear();
            }
            b"Tj" | b"TJ" | b"'" | b"\"" => {
                if let Some(ff) = active_ff {
                    if let Some(set) = used_gids.get_mut(&ff) {
                        for s in &pending_strs {
                            for pair in s.chunks_exact(2) {
                                set.insert(u16::from_be_bytes([pair[0], pair[1]]));
                            }
                        }
                    }
                }
                pending_strs.clear();
            }
            _ => {
                if !pending_strs.is_empty() && op != b"Tm" && op != b"Td" && op != b"TD" {
                    pending_strs.clear();
                }
            }
        }
    }
}

fn parse_hex_string(bytes: &[u8], mut i: usize) -> (Vec<u8>, usize) {
    i += 1; // skip '<'
    let mut nibbles = Vec::new();
    while i < bytes.len() && bytes[i] != b'>' {
        if let Some(d) = (bytes[i] as char).to_digit(16) {
            nibbles.push(d as u8);
        }
        i += 1;
    }
    if i < bytes.len() {
        i += 1;
    }
    if nibbles.len() % 2 == 1 {
        nibbles.push(0);
    }
    let out = nibbles
        .chunks_exact(2)
        .map(|p| (p[0] << 4) | p[1])
        .collect();
    (out, i)
}

fn parse_literal_string(bytes: &[u8], mut i: usize) -> (Vec<u8>, usize) {
    i += 1; // skip '('
    let mut depth = 1usize;
    let mut out = Vec::new();
    while i < bytes.len() && depth > 0 {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            i += 1;
            let esc = bytes[i];
            match esc {
                b'n' => {
                    out.push(b'\n');
                    i += 1;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 1;
                }
                b't' => {
                    out.push(b'\t');
                    i += 1;
                }
                b'b' => {
                    out.push(8);
                    i += 1;
                }
                b'f' => {
                    out.push(12);
                    i += 1;
                }
                b'(' | b')' | b'\\' => {
                    out.push(esc);
                    i += 1;
                }
                b'\r' => {
                    i += 1;
                    if bytes.get(i) == Some(&b'\n') {
                        i += 1;
                    }
                }
                b'\n' => i += 1,
                b'0'..=b'7' => {
                    let mut val = (esc - b'0') as u32;
                    i += 1;
                    for _ in 0..2 {
                        if let Some(&d) = bytes.get(i) {
                            if (b'0'..=b'7').contains(&d) {
                                val = val * 8 + (d - b'0') as u32;
                                i += 1;
                            } else {
                                break;
                            }
                        }
                    }
                    out.push((val & 0xFF) as u8);
                }
                _ => {
                    out.push(esc);
                    i += 1;
                }
            }
            continue;
        }
        if b == b'(' {
            depth += 1;
            out.push(b);
        } else if b == b')' {
            depth -= 1;
            if depth > 0 {
                out.push(b);
            }
        } else {
            out.push(b);
        }
        i += 1;
    }
    (out, i)
}

/// Rebuild a TrueType SFNT keeping the exact same `numGlyphs` and GID indices,
/// dropping outline bytes of unused glyphs from `glyf` (collapsing their `loca`
/// entries to length 0) and zeroing unused `hmtx` metrics.
pub fn zero_unused_sfnt_glyphs(
    data: &[u8],
    used: &HashSet<u16>,
) -> Option<(Vec<u8>, usize, usize)> {
    if data.len() < 12 {
        return None;
    }
    let sfnt_ver = &data[0..4];
    if sfnt_ver != [0x00, 0x01, 0x00, 0x00] && sfnt_ver != b"true" {
        return None;
    }
    let num_tables = u16::from_be_bytes([data[4], data[5]]) as usize;
    if num_tables == 0 || data.len() < 12 + num_tables * 16 {
        return None;
    }

    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(num_tables);
    let mut head_idx = None;
    let mut maxp_idx = None;
    let mut loca_idx = None;
    let mut glyf_idx = None;
    let mut hhea_idx = None;
    let mut hmtx_idx = None;

    for i in 0..num_tables {
        let off = 12 + i * 16;
        let tag = [data[off], data[off + 1], data[off + 2], data[off + 3]];
        let t_off =
            u32::from_be_bytes([data[off + 8], data[off + 9], data[off + 10], data[off + 11]])
                as usize;
        let t_len = u32::from_be_bytes([
            data[off + 12],
            data[off + 13],
            data[off + 14],
            data[off + 15],
        ]) as usize;
        let t_end = t_off.checked_add(t_len)?;
        if t_end > data.len() {
            return None;
        }
        match &tag {
            b"head" => head_idx = Some(i),
            b"maxp" => maxp_idx = Some(i),
            b"loca" => loca_idx = Some(i),
            b"glyf" => glyf_idx = Some(i),
            b"hhea" => hhea_idx = Some(i),
            b"hmtx" => hmtx_idx = Some(i),
            _ => {}
        }
        tables.push((tag, data[t_off..t_end].to_vec()));
    }

    let (hi, mi, li, gi) = (head_idx?, maxp_idx?, loca_idx?, glyf_idx?);
    let head = &tables[hi].1;
    let maxp = &tables[mi].1;
    if head.len() < 52 || maxp.len() < 6 {
        return None;
    }
    let index_to_loc_format = i16::from_be_bytes([head[50], head[51]]);
    let num_glyphs = u16::from_be_bytes([maxp[4], maxp[5]]) as usize;
    if num_glyphs == 0 {
        return None;
    }

    let loca_bytes = &tables[li].1;
    let mut offsets: Vec<usize> = Vec::with_capacity(num_glyphs + 1);
    if index_to_loc_format == 0 {
        if loca_bytes.len() < (num_glyphs + 1) * 2 {
            return None;
        }
        for g in 0..=num_glyphs {
            let v = u16::from_be_bytes([loca_bytes[g * 2], loca_bytes[g * 2 + 1]]) as usize * 2;
            offsets.push(v);
        }
    } else if index_to_loc_format == 1 {
        if loca_bytes.len() < (num_glyphs + 1) * 4 {
            return None;
        }
        for g in 0..=num_glyphs {
            let o = g * 4;
            let v = u32::from_be_bytes([
                loca_bytes[o],
                loca_bytes[o + 1],
                loca_bytes[o + 2],
                loca_bytes[o + 3],
            ]) as usize;
            offsets.push(v);
        }
    } else {
        return None;
    }

    let glyf_bytes = &tables[gi].1;
    // Expand `used` with composite glyph components (BFS).
    let mut keep: HashSet<u16> = used
        .iter()
        .copied()
        .filter(|&g| (g as usize) < num_glyphs)
        .collect();
    keep.insert(0);
    let mut stack: Vec<u16> = keep.iter().copied().collect();
    while let Some(gid) = stack.pop() {
        let g = gid as usize;
        let s = offsets[g];
        let e = offsets[g + 1];
        if e <= s || e > glyf_bytes.len() || e - s < 10 {
            continue;
        }
        let n_contours = i16::from_be_bytes([glyf_bytes[s], glyf_bytes[s + 1]]);
        if n_contours >= 0 {
            continue;
        }
        // Composite glyph: parse component records starting at offset +10.
        let mut p = s + 10;
        loop {
            if p + 4 > e {
                break;
            }
            let flags = u16::from_be_bytes([glyf_bytes[p], glyf_bytes[p + 1]]);
            let comp_gid = u16::from_be_bytes([glyf_bytes[p + 2], glyf_bytes[p + 3]]);
            p += 4;
            if (comp_gid as usize) < num_glyphs && keep.insert(comp_gid) {
                stack.push(comp_gid);
            }
            p += if flags & 0x0001 != 0 { 4 } else { 2 }; // ARG_1_AND_2_ARE_WORDS
            if flags & 0x0008 != 0 {
                p += 2; // WE_HAVE_A_SCALE
            } else if flags & 0x0040 != 0 {
                p += 4; // WE_HAVE_AN_X_AND_Y_SCALE
            } else if flags & 0x0080 != 0 {
                p += 8; // WE_HAVE_A_TWO_BY_TWO
            }
            if flags & 0x0020 == 0 {
                break; // MORE_COMPONENTS
            }
        }
    }

    if keep.len() >= num_glyphs {
        return None;
    }

    // Rebuild `glyf` and `loca` preserving every GID index.
    let mut new_glyf = Vec::with_capacity(glyf_bytes.len() / 2);
    let mut new_offsets: Vec<usize> = Vec::with_capacity(num_glyphs + 1);
    for g in 0..num_glyphs {
        new_offsets.push(new_glyf.len());
        if keep.contains(&(g as u16)) {
            let s = offsets[g];
            let e = offsets[g + 1];
            if e > s && e <= glyf_bytes.len() {
                new_glyf.extend_from_slice(&glyf_bytes[s..e]);
                while new_glyf.len() % 2 != 0 {
                    new_glyf.push(0);
                }
            }
        }
    }
    new_offsets.push(new_glyf.len());

    let use_long = new_glyf.len() > (u16::MAX as usize * 2) || index_to_loc_format == 1;
    let mut new_loca = Vec::with_capacity((num_glyphs + 1) * if use_long { 4 } else { 2 });
    if use_long {
        for o in new_offsets {
            new_loca.extend_from_slice(&(o as u32).to_be_bytes());
        }
        tables[hi].1[50..52].copy_from_slice(&1i16.to_be_bytes());
    } else {
        for o in new_offsets {
            new_loca.extend_from_slice(&((o / 2) as u16).to_be_bytes());
        }
        tables[hi].1[50..52].copy_from_slice(&0i16.to_be_bytes());
    }
    tables[gi].1 = new_glyf;
    tables[li].1 = new_loca;

    // Zero unused `hmtx` advanceWidth/lsb entries (keeps table length valid, compresses to ~0 B).
    if let (Some(hhi), Some(hmi)) = (hhea_idx, hmtx_idx) {
        if tables[hhi].1.len() >= 36 {
            let num_h_metrics = u16::from_be_bytes([tables[hhi].1[34], tables[hhi].1[35]]) as usize;
            let hmtx = &mut tables[hmi].1;
            for g in 0..num_glyphs {
                if keep.contains(&(g as u16)) {
                    continue;
                }
                if g < num_h_metrics {
                    let off = g * 4;
                    if off + 4 <= hmtx.len() {
                        hmtx[off..off + 4].fill(0);
                    }
                } else {
                    let off = num_h_metrics * 4 + (g - num_h_metrics) * 2;
                    if off + 2 <= hmtx.len() {
                        hmtx[off..off + 2].fill(0);
                    }
                }
            }
        }
    }

    // Reassemble SFNT with valid table checksums and `head.checkSumAdjustment`.
    tables.sort_by_key(|(tag, _)| *tag);
    let new_num = tables.len() as u16;
    let mut max_pow2 = 1u16;
    let mut entry_sel = 0u16;
    while (max_pow2 << 1) <= new_num {
        max_pow2 <<= 1;
        entry_sel += 1;
    }
    let search_range = max_pow2 * 16;
    let range_shift = new_num * 16 - search_range;

    let header_len = 12 + tables.len() * 16;
    let mut out = Vec::new();
    out.extend_from_slice(sfnt_ver);
    out.extend_from_slice(&new_num.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_sel.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());
    out.resize(header_len, 0);

    let mut head_offset = None;
    for (idx, (tag, body)) in tables.iter().enumerate() {
        let cur_off = out.len();
        if tag == b"head" {
            head_offset = Some(cur_off);
        }
        out.extend_from_slice(body);
        if tag == b"head" && body.len() >= 12 {
            out[cur_off + 8..cur_off + 12].fill(0);
        }
        let pad = (4 - (body.len() % 4)) % 4;
        for _ in 0..pad {
            out.push(0);
        }
        let csum = calc_checksum(&out[cur_off..cur_off + body.len() + pad]);
        let d = 12 + idx * 16;
        out[d..d + 4].copy_from_slice(tag);
        out[d + 4..d + 8].copy_from_slice(&csum.to_be_bytes());
        out[d + 8..d + 12].copy_from_slice(&(cur_off as u32).to_be_bytes());
        out[d + 12..d + 16].copy_from_slice(&(body.len() as u32).to_be_bytes());
    }
    if let Some(hoff) = head_offset {
        if hoff + 12 <= out.len() {
            let adj = 0xB1B0_AFBAu32.wrapping_sub(calc_checksum(&out));
            out[hoff + 8..hoff + 12].copy_from_slice(&adj.to_be_bytes());
        }
    }

    Some((out, keep.len(), num_glyphs))
}

/// Replace embedded font programs on simple fonts that ONLY contain space (`32`).
/// Counts descriptor/fontfile sharing so we never affect a multi-character font.
fn drop_space_only_fonts<F: FnMut(&str, &str)>(doc: &mut Document, log: &mut F) -> i64 {
    // Map FontFile object id -> how many fonts reference it (via FontDescriptor).
    let mut ff_refcount: HashMap<ObjectId, usize> = HashMap::new();
    let mut candidates: Vec<(ObjectId, ObjectId, ObjectId)> = Vec::new(); // (font_id, desc_id, ff_id)

    for (&fid, obj) in &doc.objects {
        let Object::Dictionary(fd) = obj else {
            continue;
        };
        if !matches!(fd.get(b"Type"), Ok(Object::Name(n)) if n.as_slice() == b"Font") {
            continue;
        }
        let Ok(Object::Reference(desc_id)) = fd.get(b"FontDescriptor") else {
            continue;
        };
        let Some(Object::Dictionary(desc)) = doc.objects.get(desc_id) else {
            continue;
        };
        let ff_ref = desc
            .get(b"FontFile2")
            .or_else(|_| desc.get(b"FontFile"))
            .or_else(|_| desc.get(b"FontFile3"))
            .ok();
        let Some(Object::Reference(ff_id)) = ff_ref else {
            continue;
        };
        *ff_refcount.entry(*ff_id).or_insert(0) += 1;

        let is_simple = matches!(
            fd.get(b"Subtype"),
            Ok(Object::Name(n)) if n.as_slice() == b"TrueType" || n.as_slice() == b"Type1"
        );
        let first_char = fd.get(b"FirstChar").ok().and_then(|o| o.as_i64().ok());
        let last_char = fd.get(b"LastChar").ok().and_then(|o| o.as_i64().ok());
        if is_simple && first_char == Some(32) && last_char == Some(32) {
            candidates.push((fid, *desc_id, *ff_id));
        }
    }

    let mut total_saved = 0i64;
    for (fid, desc_id, ff_id) in candidates {
        if ff_refcount.get(&ff_id).copied().unwrap_or(0) != 1 {
            continue;
        }
        let ff_len = match doc.objects.get(&ff_id) {
            Some(Object::Stream(s)) => s.content.len() as i64,
            _ => continue,
        };
        if let Some(Object::Dictionary(desc)) = doc.objects.get_mut(&desc_id) {
            desc.remove(b"FontFile2");
            desc.remove(b"FontFile");
            desc.remove(b"FontFile3");
            desc.set("FontName", Object::Name(b"Helvetica".to_vec()));
        }
        if let Some(Object::Dictionary(font)) = doc.objects.get_mut(&fid) {
            font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        }
        doc.objects.remove(&ff_id);
        total_saved += ff_len;
        log(
            "ok",
            &format!(
                "Font #{fid:?}: space-only embedded font replaced with Base-14 (-{:.1} KB)",
                ff_len as f64 / 1024.0
            ),
        );
    }

    total_saved
}

/// Strip dead tables from a TrueType/OpenType SFNT binary and rebuild valid
/// table directory + checksums + `head.checkSumAdjustment`.
pub fn strip_sfnt_tables(data: &[u8], strip_hints: bool) -> Option<(Vec<u8>, Vec<String>)> {
    if data.len() < 12 {
        return None;
    }
    let sfnt_ver = &data[0..4];
    // TrueType (`00 01 00 00` or `true`) or OpenType (`OTTO`).
    if sfnt_ver != [0x00, 0x01, 0x00, 0x00] && sfnt_ver != b"true" && sfnt_ver != b"OTTO" {
        return None;
    }
    let num_tables = u16::from_be_bytes([data[4], data[5]]) as usize;
    if num_tables == 0 || data.len() < 12 + num_tables * 16 {
        return None;
    }

    struct Table<'a> {
        tag: [u8; 4],
        bytes: &'a [u8],
    }

    let mut kept: Vec<Table<'_>> = Vec::with_capacity(num_tables);
    let mut removed: Vec<String> = Vec::new();

    for i in 0..num_tables {
        let off = 12 + i * 16;
        let tag: [u8; 4] = [data[off], data[off + 1], data[off + 2], data[off + 3]];
        let t_off =
            u32::from_be_bytes([data[off + 8], data[off + 9], data[off + 10], data[off + 11]])
                as usize;
        let t_len = u32::from_be_bytes([
            data[off + 12],
            data[off + 13],
            data[off + 14],
            data[off + 15],
        ]) as usize;
        let t_end = t_off.checked_add(t_len)?;
        if t_end > data.len() {
            return None;
        }

        let drop_safe = SAFE_DROP_TABLES.iter().any(|d| d == &tag);
        let drop_hint = strip_hints && HINT_DROP_TABLES.iter().any(|d| d == &tag);
        if drop_safe || drop_hint {
            removed.push(String::from_utf8_lossy(&tag).trim().to_string());
        } else {
            kept.push(Table {
                tag,
                bytes: &data[t_off..t_end],
            });
        }
    }

    if removed.is_empty() || kept.is_empty() {
        return None;
    }

    // Keep table directory sorted by tag per SFNT spec.
    kept.sort_by_key(|t| t.tag);

    let new_num = kept.len() as u16;
    let mut max_pow2 = 1u16;
    let mut entry_sel = 0u16;
    while (max_pow2 << 1) <= new_num {
        max_pow2 <<= 1;
        entry_sel += 1;
    }
    let search_range = max_pow2 * 16;
    let range_shift = new_num * 16 - search_range;

    let header_len = 12 + kept.len() * 16;
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(sfnt_ver);
    out.extend_from_slice(&new_num.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_sel.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());
    // Reserve table directory entries
    out.resize(header_len, 0);

    let mut head_offset: Option<usize> = None;
    for (idx, tbl) in kept.iter().enumerate() {
        let cur_off = out.len();
        if &tbl.tag == b"head" {
            head_offset = Some(cur_off);
        }
        out.extend_from_slice(tbl.bytes);
        // If this is `head`, zero checkSumAdjustment (offset +8..+12) before computing checksums.
        if &tbl.tag == b"head" && tbl.bytes.len() >= 12 {
            out[cur_off + 8..cur_off + 12].fill(0);
            // Clear hinting flag bit (flags offset +16..+18) when hints were stripped.
            if strip_hints && tbl.bytes.len() >= 18 {
                let mut flags = u16::from_be_bytes([out[cur_off + 16], out[cur_off + 17]]);
                flags &= !(1 << 2 | 1 << 3);
                out[cur_off + 16..cur_off + 18].copy_from_slice(&flags.to_be_bytes());
            }
        }
        let pad = (4 - (tbl.bytes.len() % 4)) % 4;
        for _ in 0..pad {
            out.push(0);
        }
        let padded_slice = &out[cur_off..cur_off + tbl.bytes.len() + pad];
        let csum = calc_checksum(padded_slice);

        let dir_off = 12 + idx * 16;
        out[dir_off..dir_off + 4].copy_from_slice(&tbl.tag);
        out[dir_off + 4..dir_off + 8].copy_from_slice(&csum.to_be_bytes());
        out[dir_off + 8..dir_off + 12].copy_from_slice(&(cur_off as u32).to_be_bytes());
        out[dir_off + 12..dir_off + 16].copy_from_slice(&(tbl.bytes.len() as u32).to_be_bytes());
    }

    // Recompute head.checkSumAdjustment = 0xB1B0AFBA - sum(entire font).
    if let Some(hoff) = head_offset {
        if hoff + 12 <= out.len() {
            let total = calc_checksum(&out);
            let adj = 0xB1B0_AFBAu32.wrapping_sub(total);
            out[hoff + 8..hoff + 12].copy_from_slice(&adj.to_be_bytes());
        }
    }

    Some((out, removed))
}

fn calc_checksum(bytes: &[u8]) -> u32 {
    let mut sum: u32 = 0;
    let mut chunks = bytes.chunks_exact(4);
    for c in &mut chunks {
        sum = sum.wrapping_add(u32::from_be_bytes([c[0], c[1], c[2], c[3]]));
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut last = [0u8; 4];
        last[..rem.len()].copy_from_slice(rem);
        sum = sum.wrapping_add(u32::from_be_bytes(last));
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_fake_sfnt() -> Vec<u8> {
        let tables: [([u8; 4], &[u8]); 3] = [
            (*b"GPOS", &[1u8; 200]),
            (*b"DSIG", &[2u8; 64]),
            (*b"head", &[0u8; 54]),
        ];
        let num = tables.len() as u16;
        let mut out = Vec::new();
        out.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        out.extend_from_slice(&num.to_be_bytes());
        out.extend_from_slice(&32u16.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&16u16.to_be_bytes());
        out.resize(12 + tables.len() * 16, 0);
        for (idx, (tag, body)) in tables.iter().enumerate() {
            let off = out.len();
            out.extend_from_slice(body);
            while out.len() % 4 != 0 {
                out.push(0);
            }
            let d = 12 + idx * 16;
            out[d..d + 4].copy_from_slice(tag);
            out[d + 8..d + 12].copy_from_slice(&(off as u32).to_be_bytes());
            out[d + 12..d + 16].copy_from_slice(&(body.len() as u32).to_be_bytes());
        }
        out
    }

    #[test]
    fn strips_gpos_and_dsig_keeping_head() {
        let sfnt = build_fake_sfnt();
        let (stripped, removed) = strip_sfnt_tables(&sfnt, false).expect("should strip");
        assert!(stripped.len() < sfnt.len());
        assert!(removed.contains(&"GPOS".to_string()));
        assert!(removed.contains(&"DSIG".to_string()));
        let new_num = u16::from_be_bytes([stripped[4], stripped[5]]);
        assert_eq!(new_num, 1);
        assert_eq!(&stripped[12..16], b"head");
    }
}
