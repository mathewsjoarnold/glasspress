//! GlassPress QA — structural verification of the compressed output:
//! header/footer sanity, object re-parse, catalog reachability, page-tree
//! integrity, stream decode, and page-count match against the source document.

use lopdf::{Document, Object};
use serde::Serialize;
use std::io::Read;

/// Result of a QA pass.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QaReport {
    pub checks: Vec<QaCheck>,
    pub ok: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QaCheck {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

pub fn verify(bytes: &[u8], original: &Document) -> QaReport {
    let mut checks = Vec::new();

    // 1. Header magic
    checks.push(QaCheck {
        name: "Header magic %PDF-",
        ok: bytes.starts_with(b"%PDF-"),
        detail: String::from_utf8_lossy(&bytes[..bytes.len().min(8)]).to_string(),
    });

    // 2. EOF / trailer marker
    let tail = &bytes[bytes.len().saturating_sub(1024)..];
    let has_eof = tail.windows(5).any(|w| w == b"%%EOF");
    checks.push(QaCheck {
        name: "Trailer present",
        ok: has_eof,
        detail: "EOF section scanned".to_string(),
    });

    // 3. Re-parse the compressed bytes
    match Document::load_mem(bytes) {
        Ok(doc) => {
            checks.push(QaCheck {
                name: "Re-parse document",
                ok: true,
                detail: format!("{} objects", doc.objects.len()),
            });

            // 4. Catalog reachable
            let root = match doc.trailer.get(b"Root") {
                Ok(Object::Reference(id)) => Some(*id),
                _ => None,
            };
            let mut catalog_ok = false;
            if let Some(cid) = root {
                if let Some(obj) = doc.objects.get(&cid) {
                    if let Ok(dict) = obj.as_dict() {
                        if let Ok(Object::Name(n)) = dict.get(b"Type") {
                            catalog_ok = n.as_slice() == b"Catalog";
                        }
                    }
                }
            }
            checks.push(QaCheck {
                name: "Catalog reachable",
                ok: catalog_ok,
                detail: format!("root {:?}", root),
            });

            // 5. Page count matches the source document
            let pages = count_pages(&doc);
            let original_pages = count_pages(original);
            checks.push(QaCheck {
                name: "Page count matches original",
                ok: pages == original_pages,
                detail: format!("{} vs {}", pages, original_pages),
            });

            // 6. Streams decode
            let mut checked = 0usize;
            let mut bad = 0usize;
            for (_, obj) in doc.objects.iter() {
                let Object::Stream(s) = obj else { continue };
                let filters: Vec<Vec<u8>> = match s.dict.get(b"Filter") {
                    Ok(Object::Name(n)) => vec![n.clone()],
                    Ok(Object::Array(arr)) => arr
                        .iter()
                        .filter_map(|o| match o {
                            Object::Name(n) => Some(n.clone()),
                            _ => None,
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                if filters.is_empty() {
                    continue;
                }
                checked += 1;
                let ok = if filters.len() == 1 && filters[0].as_slice() == b"FlateDecode" {
                    let mut sink = Vec::new();
                    flate2::read::ZlibDecoder::new(s.content.as_slice())
                        .read_to_end(&mut sink)
                        .is_ok()
                } else if filters.len() == 1 && filters[0].as_slice() == b"DCTDecode" {
                    s.content.starts_with(&[0xFF, 0xD8])
                } else {
                    true
                };
                if !ok {
                    bad += 1;
                }
            }
            checks.push(QaCheck {
                name: "All streams decode",
                ok: bad == 0,
                detail: if bad == 0 {
                    format!("{checked} stream(s) verified")
                } else {
                    format!("{bad} of {checked} stream(s) failed")
                },
            });

            // 7. Page content references resolve
            let mut missing_refs = 0usize;
            for pid in super::collect_page_ids(&doc) {
                if let Some(Object::Dictionary(d)) = doc.objects.get(&pid) {
                    match d.get(b"Contents") {
                        Ok(Object::Reference(rid)) if !doc.objects.contains_key(rid) => {
                            missing_refs += 1;
                        }
                        Ok(Object::Array(arr)) => {
                            for item in arr {
                                if let Object::Reference(rid) = item {
                                    if !doc.objects.contains_key(rid) {
                                        missing_refs += 1;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            checks.push(QaCheck {
                name: "Page contents intact",
                ok: missing_refs == 0,
                detail: if missing_refs == 0 {
                    "all references valid".to_string()
                } else {
                    format!("{missing_refs} dangling ref(s)")
                },
            });
        }
        Err(e) => {
            checks.push(QaCheck {
                name: "Re-parse document",
                ok: false,
                detail: e.to_string(),
            });
        }
    }

    let ok = checks.iter().all(|c| c.ok);
    QaReport { checks, ok }
}

fn count_pages(doc: &Document) -> u32 {
    super::collect_page_ids(doc).len() as u32
}
