//! Generate synthetic test PDFs for the GlassPress engine harness.
//!
//! Usage: cargo run --example gen -- <output.pdf> <small|big>

use flate2::write::ZlibEncoder;
use flate2::Compression;
use lopdf::{Dictionary, Document, Object, Stream};
use std::io::Write;

fn name(s: &str) -> Object {
    Object::Name(s.as_bytes().to_vec())
}

fn integer(n: i64) -> Object {
    Object::Integer(n)
}

fn reference(id: lopdf::ObjectId) -> Object {
    Object::Reference(id)
}

fn build(kind: &str) -> Document {
    let mut doc = Document::new();

    // ---- image stream (FlateDecode of raw RGB samples) ----
    let (w, h) = if kind == "big" {
        (900u32, 600u32)
    } else if kind == "tiny" {
        (8u32, 8u32)
    } else {
        (320u32, 200u32)
    };
    let mut data = vec![0u8; (w as usize) * (h as usize) * 3];
    let mut state: u32 = 123456789;
    for b in data.iter_mut() {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (state >> 24) as u8;
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
    enc.write_all(&data).unwrap();
    let image_content = enc.finish().unwrap();

    let mut image_dict = Dictionary::new();
    image_dict.set("Subtype", name("Image"));
    image_dict.set("Width", w as i64);
    image_dict.set("Height", h as i64);
    image_dict.set("ColorSpace", name("DeviceRGB"));
    image_dict.set("BitsPerComponent", 8i64);
    image_dict.set("Filter", name("FlateDecode"));
    let image_id = doc.add_object(Stream::new(image_dict, image_content));

    // ---- shared content stream ----
    let content: &[u8] = b"q 100 0 0 100 72 720 cm /Im1 Do Q\n";
    let mut content_dict = Dictionary::new();
    content_dict.set("Length", content.len() as i64);
    let content_id = doc.add_object(Stream::new(content_dict, content.to_vec()));

    // ---- resources (single XObject) ----
    let mut xobj = Dictionary::new();
    xobj.set("Im1", reference(image_id));
    let mut res_dict = Dictionary::new();
    res_dict.set("XObject", Object::Dictionary(xobj));
    let res_id = doc.add_object(Object::Dictionary(res_dict));

    // ---- page tree (2 pages, shared content) ----
    let mut pages_dict = Dictionary::new();
    pages_dict.set("Type", name("Pages"));
    pages_dict.set("Kids", Object::Array(Vec::new()));
    pages_dict.set("Count", 2i64);
    let pages_id = doc.add_object(Object::Dictionary(pages_dict));

    let mut kids: Vec<Object> = Vec::new();
    for _ in 0..2 {
        let mut page_dict = Dictionary::new();
        page_dict.set("Type", name("Page"));
        page_dict.set("Parent", reference(pages_id));
        let media_box = Object::Array(vec![integer(0), integer(0), integer(612), integer(792)]);
        page_dict.set("MediaBox", media_box);
        page_dict.set("Resources", reference(res_id));
        page_dict.set("Contents", reference(content_id));
        let page_id = doc.add_object(Object::Dictionary(page_dict));
        kids.push(reference(page_id));
    }
    if let Some(Object::Dictionary(pd)) = doc.objects.get_mut(&pages_id) {
        pd.set("Kids", Object::Array(kids));
    }

    // ---- catalog ----
    let mut cat_dict = Dictionary::new();
    cat_dict.set("Type", name("Catalog"));
    cat_dict.set("Pages", reference(pages_id));
    let cat_id = doc.add_object(Object::Dictionary(cat_dict));

    // ---- trailer ----
    let mut trailer = Dictionary::new();
    trailer.set("Root", reference(cat_id));
    trailer.set("Size", doc.objects.len() as i64);
    doc.trailer = trailer;

    doc
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        println!("usage: gen <output.pdf> <small|big>");
        return;
    }
    let out = &args[1];
    let kind = &args[2];
    let mut doc = build(kind);
    if let Err(e) = doc.save(out) {
        println!("save error: {e}");
        return;
    }
    println!("wrote {out} (kind {kind})");
}
