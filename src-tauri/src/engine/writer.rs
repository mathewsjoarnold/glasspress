//! GlassPress compact PDF 1.5+ writer — packs non-stream indirect objects
//! into Flate-compressed `/Type /ObjStm` object streams and emits a
//! Flate-compressed `/Type /XRef` cross-reference stream with minimal field
//! widths `W [1 w2 w3]`.
//!
//! 100% lossless structural compression (equivalent to `qpdf
//! --object-streams=generate`) in pure Rust.

use flate2::write::ZlibEncoder;
use flate2::Compression;
use lopdf::{Dictionary, Document, Object, ObjectId, Stream, StringFormat};
use std::collections::BTreeMap;
use std::io::Write;

const MAX_OBJECTS_PER_OBJSTM: usize = 200;

/// Serialize `doc` into a compact PDF 1.5+ byte vector with compressed object
/// streams and a compressed cross-reference stream.
pub fn write_compact(doc: &Document, use_objstm: bool, use_xref_stream: bool) -> Option<Vec<u8>> {
    if doc.trailer.get(b"Encrypt").is_ok() {
        return None;
    }

    let mut work = doc.clone();
    // Skip any pre-existing ObjStm / XRef / Linearized objects; we regenerate them.
    work.objects.retain(|_, obj| {
        obj.type_name()
            .map(|n| !matches!(n, "ObjStm" | "XRef" | "Linearized"))
            .unwrap_or(true)
    });
    if work.objects.is_empty() {
        return None;
    }

    // Renumber contiguously so IDs, ObjStm headers, and XRef entries are minimal.
    work.renumber_objects();

    let mut out = Vec::with_capacity(64 * 1024);
    out.extend_from_slice(b"%PDF-1.5\n%\xe2\xe3\xcf\xd3\n");

    // Split objects into stream objects (must stay top-level) and packable non-stream objects.
    let mut top_level: Vec<(ObjectId, Object)> = Vec::new();
    let mut packable: Vec<(ObjectId, Object)> = Vec::new();

    for (&id, obj) in &work.objects {
        let is_stream = matches!(obj, Object::Stream(_));
        let is_gen0 = id.1 == 0;
        let is_root = matches!(work.trailer.get(b"Root"), Ok(Object::Reference(r)) if *r == id);
        if use_objstm && use_xref_stream && !is_stream && is_gen0 && !is_root {
            packable.push((id, obj.clone()));
        } else {
            top_level.push((id, obj.clone()));
        }
    }

    // Cross-reference entry map: obj_num -> XrefEntry
    #[derive(Clone, Copy)]
    enum Entry {
        Free { next: u32, gen: u16 },
        Normal { offset: u64, gen: u16 },
        Compressed { objstm: u32, index: u32 },
    }

    let mut entries: BTreeMap<u32, Entry> = BTreeMap::new();
    let mut max_id: u32 = work.max_id;

    // 1. Write top-level objects (streams, Root, any non-gen0 objects).
    for (id, obj) in &top_level {
        let offset = out.len() as u64;
        write_indirect_object(&mut out, *id, obj);
        entries.insert(
            id.0,
            Entry::Normal {
                offset,
                gen: id.1,
            },
        );
        max_id = max_id.max(id.0);
    }

    // 2. Pack non-stream objects into Flate-compressed `/Type /ObjStm` streams.
    if !packable.is_empty() {
        for chunk in packable.chunks(MAX_OBJECTS_PER_OBJSTM) {
            max_id += 1;
            let objstm_id = (max_id, 0u16);

            let mut header = Vec::with_capacity(chunk.len() * 12);
            let mut body = Vec::with_capacity(chunk.len() * 64);

            for (idx, (id, obj)) in chunk.iter().enumerate() {
                let rel_offset = body.len();
                if idx > 0 {
                    header.push(b' ');
                }
                let _ = write!(header, "{} {}", id.0, rel_offset);
                write_object(&mut body, obj);
                body.push(b'\n');
                entries.insert(
                    id.0,
                    Entry::Compressed {
                        objstm: objstm_id.0,
                        index: idx as u32,
                    },
                );
            }

            let first = header.len() + 1;
            let mut plain = Vec::with_capacity(first + body.len());
            plain.extend_from_slice(&header);
            plain.push(b'\n');
            plain.extend_from_slice(&body);

            let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
            enc.write_all(&plain).ok()?;
            let compressed = enc.finish().ok()?;

            let mut dict = Dictionary::new();
            dict.set("Type", Object::Name(b"ObjStm".to_vec()));
            dict.set("N", Object::Integer(chunk.len() as i64));
            dict.set("First", Object::Integer(first as i64));
            dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
            dict.set("Length", Object::Integer(compressed.len() as i64));

            let offset = out.len() as u64;
            let stream_obj = Object::Stream(Stream::new(dict, compressed));
            write_indirect_object(&mut out, objstm_id, &stream_obj);
            entries.insert(
                objstm_id.0,
                Entry::Normal {
                    offset,
                    gen: 0,
                },
            );
        }
    }

    if !use_xref_stream {
        // Fallback: classic xref table with compact object serialization.
        let size = max_id + 1;
        let xref_start = out.len();
        let _ = writeln!(out, "xref\n0 {size}");
        for num in 0..size {
            match entries.get(&num) {
                Some(Entry::Normal { offset, gen }) => {
                    let _ = writeln!(out, "{offset:010} {gen:05} n ");
                }
                _ => {
                    out.extend_from_slice(b"0000000000 65535 f \n");
                }
            }
        }
        let mut trailer = work.trailer.clone();
        trailer.remove(b"Type");
        trailer.remove(b"W");
        trailer.remove(b"Index");
        trailer.remove(b"Filter");
        trailer.remove(b"Length");
        trailer.remove(b"DecodeParms");
        trailer.remove(b"Prev");
        trailer.set("Size", Object::Integer(size as i64));
        out.extend_from_slice(b"trailer\n");
        write_dict(&mut out, &trailer);
        let _ = write!(out, "\nstartxref\n{xref_start}\n%%EOF\n");
        return Some(out);
    }

    // 3. Emit a Flate-compressed `/Type /XRef` stream with minimal field widths.
    let xref_start = out.len() as u64;
    max_id += 1;
    let xref_id = (max_id, 0u16);
    let size = max_id + 1;
    entries.insert(
        xref_id.0,
        Entry::Normal {
            offset: xref_start,
            gen: 0,
        },
    );

    // Fill free entries (object 0 + any gaps).
    let mut full_entries: Vec<Entry> = Vec::with_capacity(size as usize);
    let mut max_f2: u64 = 0;
    let mut max_f3: u64 = 0;
    for num in 0..size {
        let e = if num == 0 {
            Entry::Free {
                next: 0,
                gen: 65535,
            }
        } else {
            entries.get(&num).copied().unwrap_or(Entry::Free {
                next: 0,
                gen: 65535,
            })
        };
        match e {
            Entry::Free { next, gen } => {
                max_f2 = max_f2.max(next as u64);
                max_f3 = max_f3.max(gen as u64);
            }
            Entry::Normal { offset, gen } => {
                max_f2 = max_f2.max(offset);
                max_f3 = max_f3.max(gen as u64);
            }
            Entry::Compressed { objstm, index } => {
                max_f2 = max_f2.max(objstm as u64);
                max_f3 = max_f3.max(index as u64);
            }
        }
        full_entries.push(e);
    }

    let w1 = 1usize;
    let w2 = min_bytes(max_f2);
    let w3 = min_bytes(max_f3);

    let mut raw_xref = Vec::with_capacity(full_entries.len() * (w1 + w2 + w3));
    for e in &full_entries {
        let (t, f2, f3): (u8, u64, u64) = match *e {
            Entry::Free { next, gen } => (0, next as u64, gen as u64),
            Entry::Normal { offset, gen } => (1, offset, gen as u64),
            Entry::Compressed { objstm, index } => (2, objstm as u64, index as u64),
        };
        raw_xref.push(t);
        push_be(&mut raw_xref, f2, w2);
        push_be(&mut raw_xref, f3, w3);
    }

    let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
    enc.write_all(&raw_xref).ok()?;
    let compressed_xref = enc.finish().ok()?;

    let mut xref_dict = Dictionary::new();
    xref_dict.set("Type", Object::Name(b"XRef".to_vec()));
    xref_dict.set("Size", Object::Integer(size as i64));
    xref_dict.set(
        "W",
        Object::Array(vec![
            Object::Integer(w1 as i64),
            Object::Integer(w2 as i64),
            Object::Integer(w3 as i64),
        ]),
    );
    if let Ok(root) = work.trailer.get(b"Root") {
        xref_dict.set("Root", root.clone());
    }
    if let Ok(info) = work.trailer.get(b"Info") {
        xref_dict.set("Info", info.clone());
    }
    if let Ok(id_entry) = work.trailer.get(b"ID") {
        xref_dict.set("ID", id_entry.clone());
    }

    if compressed_xref.len() + 26 < raw_xref.len() {
        xref_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        xref_dict.set("Length", Object::Integer(compressed_xref.len() as i64));
        write_indirect_object(
            &mut out,
            xref_id,
            &Object::Stream(Stream::new(xref_dict, compressed_xref)),
        );
    } else {
        xref_dict.set("Length", Object::Integer(raw_xref.len() as i64));
        write_indirect_object(
            &mut out,
            xref_id,
            &Object::Stream(Stream::new(xref_dict, raw_xref)),
        );
    }

    let _ = write!(out, "startxref\n{xref_start}\n%%EOF\n");
    Some(out)
}

fn min_bytes(max_val: u64) -> usize {
    if max_val <= 0xFF {
        1
    } else if max_val <= 0xFFFF {
        2
    } else if max_val <= 0xFFFFFF {
        3
    } else if max_val <= 0xFFFF_FFFF {
        4
    } else {
        5
    }
}

fn push_be(out: &mut Vec<u8>, val: u64, width: usize) {
    let bytes = val.to_be_bytes();
    out.extend_from_slice(&bytes[8 - width..]);
}

fn write_indirect_object(out: &mut Vec<u8>, id: ObjectId, obj: &Object) {
    let _ = write!(out, "{} {} obj\n", id.0, id.1);
    write_object(out, obj);
    out.extend_from_slice(b"\nendobj\n");
}

fn write_object(out: &mut Vec<u8>, obj: &Object) {
    match obj {
        Object::Null => out.extend_from_slice(b"null"),
        Object::Boolean(true) => out.extend_from_slice(b"true"),
        Object::Boolean(false) => out.extend_from_slice(b"false"),
        Object::Integer(i) => {
            let _ = write!(out, "{i}");
        }
        Object::Real(f) => {
            let s = format!("{f}");
            // Avoid scientific notation; PDF spec forbids exponent notation.
            if s.contains('e') || s.contains('E') {
                let mut fixed = format!("{f:.6}");
                while fixed.ends_with('0') {
                    fixed.pop();
                }
                if fixed.ends_with('.') {
                    fixed.pop();
                }
                if fixed.is_empty() || fixed == "-0" {
                    out.push(b'0');
                } else {
                    out.extend_from_slice(fixed.as_bytes());
                }
            } else {
                out.extend_from_slice(s.as_bytes());
            }
        }
        Object::Name(name) => write_name(out, name),
        Object::String(bytes, fmt) => write_string(out, bytes, *fmt),
        Object::Array(arr) => {
            out.push(b'[');
            let mut prev_needs_space = false;
            for item in arr {
                let starts_delim = matches!(
                    item,
                    Object::Name(_) | Object::String(_, _) | Object::Array(_) | Object::Dictionary(_)
                );
                if prev_needs_space && !starts_delim {
                    out.push(b' ');
                }
                write_object(out, item);
                prev_needs_space = !matches!(
                    item,
                    Object::String(_, _) | Object::Array(_) | Object::Dictionary(_)
                );
            }
            out.push(b']');
        }
        Object::Dictionary(dict) => write_dict(out, dict),
        Object::Stream(stream) => {
            let mut d = stream.dict.clone();
            d.set("Length", Object::Integer(stream.content.len() as i64));
            write_dict(out, &d);
            out.extend_from_slice(b"\nstream\n");
            out.extend_from_slice(&stream.content);
            out.extend_from_slice(b"\nendstream");
        }
        Object::Reference(id) => {
            let _ = write!(out, "{} {} R", id.0, id.1);
        }
    }
}

fn write_dict(out: &mut Vec<u8>, dict: &Dictionary) {
    out.extend_from_slice(b"<<");
    for (key, value) in dict.iter() {
        write_name(out, key);
        if !matches!(
            value,
            Object::Name(_) | Object::String(_, _) | Object::Array(_) | Object::Dictionary(_)
        ) {
            out.push(b' ');
        }
        write_object(out, value);
    }
    out.extend_from_slice(b">>");
}

fn write_name(out: &mut Vec<u8>, name: &[u8]) {
    out.push(b'/');
    for &b in name {
        if b < 0x21 || b > 0x7E || b"()<>[]{}/%#".contains(&b) {
            let _ = write!(out, "#{b:02X}");
        } else {
            out.push(b);
        }
    }
}

fn write_string(out: &mut Vec<u8>, bytes: &[u8], fmt: StringFormat) {
    match fmt {
        StringFormat::Hexadecimal => {
            out.push(b'<');
            for &b in bytes {
                let _ = write!(out, "{b:02X}");
            }
            out.push(b'>');
        }
        StringFormat::Literal => {
            out.push(b'(');
            for &b in bytes {
                match b {
                    b'\\' => out.extend_from_slice(b"\\\\"),
                    b'(' => out.extend_from_slice(b"\\("),
                    b')' => out.extend_from_slice(b"\\)"),
                    b'\r' => out.extend_from_slice(b"\\r"),
                    b'\n' => out.extend_from_slice(b"\\n"),
                    _ => out.push(b),
                }
            }
            out.push(b')');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_writer_roundtrips_via_lopdf() {
        let mut doc = Document::new();
        let mut content_dict = Dictionary::new();
        content_dict.set("Length", 12i64);
        let content_id = doc.add_object(Stream::new(content_dict, b"q Q q Q q Q\n".to_vec()));
        let pages_id = doc.new_object_id();
        let page_id = doc.add_object(Dictionary::from_iter(vec![
            ("Type", Object::Name(b"Page".to_vec())),
            ("Parent", Object::Reference(pages_id)),
            (
                "MediaBox",
                Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
            ),
            ("Contents", Object::Reference(content_id)),
        ]));
        doc.objects.insert(
            pages_id,
            Object::Dictionary(Dictionary::from_iter(vec![
                ("Type", Object::Name(b"Pages".to_vec())),
                ("Kids", Object::Array(vec![Object::Reference(page_id)])),
                ("Count", Object::Integer(1)),
            ])),
        );
        let cat_id = doc.add_object(Dictionary::from_iter(vec![
            ("Type", Object::Name(b"Catalog".to_vec())),
            ("Pages", Object::Reference(pages_id)),
        ]));
        doc.trailer.set("Root", Object::Reference(cat_id));
        doc.trailer.set("Size", Object::Integer(doc.max_id as i64 + 1));

        let bytes = write_compact(&doc, true, true).expect("compact write should succeed");
        assert!(bytes.windows(7).any(|w| w == b"/ObjStm"));
        assert!(bytes.windows(5).any(|w| w == b"/XRef"));

        let parsed = Document::load_mem(&bytes).expect("lopdf should parse compact PDF 1.5");
        assert_eq!(parsed.get_pages().len(), 1);
    }
}
