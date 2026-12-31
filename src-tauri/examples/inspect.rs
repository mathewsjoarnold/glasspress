//! Inspect a PDF: pages, images, fonts and stream filters.

use glasspress_lib::engine::{CompressOptions, Engine};

fn load(bytes: &[u8]) -> Result<lopdf::Document, String> {
    match lopdf::Document::load_mem(bytes) {
        Ok(d) => Ok(d),
        Err(_) => {
            let tmp = std::env::temp_dir().join("glasspress_inspect_load.pdf");
            std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
            let res = lopdf::Document::load(&tmp).map_err(|e| format!("load error: {e}"));
            let _ = std::fs::remove_file(&tmp);
            res
        }
    }
}

fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "sample.pdf".to_string());
    let bytes = std::fs::read(&path).map_err(|e| e.to_string()).unwrap();
    let doc = match load(&bytes) {
        Ok(d) => d,
        Err(e) => {
            println!("LOAD ERROR: {e}");
            return;
        }
    };
    let engine = Engine::new(doc, bytes, CompressOptions::default());
    println!("pages={} images={} fonts={}", engine.count_pages(), engine.count_assets().0, engine.count_assets().1);
    for (id, obj) in &engine.doc.objects {
        match obj {
            lopdf::Object::Stream(s) => {
                let subtype = s.dict.get(b"Subtype").ok().and_then(|o| match o {
                    lopdf::Object::Name(n) => Some(n.clone()),
                    _ => None,
                });
                let filter = s.dict.get(b"Filter").ok().and_then(|o| match o {
                    lopdf::Object::Name(n) => Some(n.clone()),
                    _ => None,
                });
                let width = s
                    .dict
                    .get(b"Width")
                    .ok()
                    .and_then(|o| match o {
                        lopdf::Object::Integer(i) => Some(*i as u32),
                        _ => None,
                    })
                    .unwrap_or(0);
                let height = s
                    .dict
                    .get(b"Height")
                    .ok()
                    .and_then(|o| match o {
                        lopdf::Object::Integer(i) => Some(*i as u32),
                        _ => None,
                    })
                    .unwrap_or(0);
                println!(
                    "obj {id:?} stream subtype={subtype:?} filter={filter:?} len={} {width}x{height}",
                    s.content.len()
                );
            }
            lopdf::Object::Dictionary(d) => {
                let ty = d.get(b"Type").ok().and_then(|o| match o {
                    lopdf::Object::Name(n) => Some(n.clone()),
                    _ => None,
                });
                println!("obj {id:?} dict type={ty:?}");
            }
            _ => println!("obj {id:?} other"),
        }
    }
}
