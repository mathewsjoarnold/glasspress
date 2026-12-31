//! GlassPress library — Tauri commands + engine entry point.

pub mod engine;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use base64::Engine as _;
use engine::{CompressOptions, CompressResult, Engine, MethodInfo, PdfInfo};
use serde::Serialize;
use tauri::{Emitter, State};

#[derive(Default)]
struct AppState {
    input: Mutex<Vec<u8>>,
    input_name: Mutex<String>,
    input_path: Mutex<Option<String>>,
    output: Mutex<Option<Vec<u8>>>,
    last_saved_path: Mutex<Option<String>>,
    cancel_flag: Mutex<Option<Arc<AtomicBool>>>,
}

#[derive(Serialize)]
struct OpenedPdf {
    path: String,
    name: String,
    info: PdfInfo,
    input_base64: String,
}

#[derive(Clone, Serialize)]
struct LogEvent {
    level: String,
    message: String,
}

fn emit_log(window: &tauri::WebviewWindow, level: &str, message: &str) {
    let _ = window.emit(
        "glasspress-log",
        LogEvent {
            level: level.to_string(),
            message: message.to_string(),
        },
    );
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            open_pdf_dialog,
            load_pdf,
            load_pdf_bytes,
            save_output_dialog,
            reveal_file,
            compress_pdf,
            build_raster_pdf,
            cancel_compress,
            get_info,
            get_methods
        ])
        .run(tauri::generate_context!())
        .expect("error while running GlassPress");
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn load_via_temp(bytes: &[u8]) -> Result<lopdf::Document, String> {
    let tmp = std::env::temp_dir().join(format!(
        "glasspress_load_{}_{}.pdf",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    let res = lopdf::Document::load(&tmp);
    let _ = std::fs::remove_file(&tmp);
    res.map_err(|e| e.to_string())
}

fn load_document(bytes: &[u8]) -> Result<lopdf::Document, String> {
    if bytes.is_empty() {
        return Err("The file is empty.".to_string());
    }
    let mut doc = match lopdf::Document::load_mem(bytes) {
        Ok(d) => d,
        Err(e) => {
            if let Some(repaired) = engine::repair::repair_bytes(bytes) {
                match lopdf::Document::load_mem(&repaired).or_else(|_| load_via_temp(&repaired)) {
                    Ok(d) => d,
                    Err(second) => load_via_temp(bytes)
                        .map_err(|_| format!("Could not read this PDF: {e} / {second}"))?,
                }
            } else {
                load_via_temp(bytes).map_err(|_| format!("Could not read this PDF: {e}"))?
            }
        }
    };
    if doc.is_encrypted() {
        match doc.decrypt("") {
            Ok(()) => {
                doc.trailer.remove(b"Encrypt");
            }
            Err(_) => {
                return Err(
                    "This PDF is password-protected. GlassPress can only open PDFs that do not require a password."
                        .to_string(),
                )
            }
        }
    }
    Ok(doc)
}

fn prepare_opened(
    bytes: Vec<u8>,
    path_str: String,
    name: String,
) -> Result<(OpenedPdf, Vec<u8>), String> {
    let doc = load_document(&bytes)?;
    let mut info = Engine::new(doc, bytes.clone(), CompressOptions::default()).info();
    info.path = path_str.clone();
    let input_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let opened = OpenedPdf {
        path: path_str,
        name,
        info,
        input_base64,
    };
    Ok((opened, bytes))
}

fn store_opened(state: &AppState, opened: &OpenedPdf, bytes: Vec<u8>) {
    *state.input.lock().unwrap() = bytes;
    *state.input_name.lock().unwrap() = opened.name.clone();
    *state.input_path.lock().unwrap() = if opened.path.is_empty() {
        None
    } else {
        Some(opened.path.clone())
    };
    *state.output.lock().unwrap() = None;
    *state.last_saved_path.lock().unwrap() = None;
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

#[tauri::command]
fn get_methods() -> Vec<MethodInfo> {
    engine::method_catalogue()
}

#[tauri::command]
fn cancel_compress(state: State<'_, AppState>) {
    if let Some(flag) = state.cancel_flag.lock().unwrap().as_ref() {
        flag.store(true, Ordering::Relaxed);
    }
}

#[tauri::command]
async fn open_pdf_dialog(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Option<OpenedPdf>, String> {
    let dialog = rfd::AsyncFileDialog::new()
        .add_filter("PDF files", &["pdf"])
        .set_title("Open PDF")
        .set_parent(&window);
    let Some(handle) = dialog.pick_file().await else {
        return Ok(None);
    };
    let path = handle.path().to_path_buf();
    emit_log(&window, "info", &format!("Loading {}…", path.display()));
    let (opened, bytes) = tauri::async_runtime::spawn_blocking(move || {
        let bytes = std::fs::read(&path).map_err(|e| format!("Could not read file: {e}"))?;
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "document.pdf".to_string());
        let path_str = path.to_string_lossy().to_string();
        prepare_opened(bytes, path_str, name)
    })
    .await
    .map_err(|e| format!("Worker error: {e}"))??;

    emit_log(
        &window,
        "ok",
        &format!(
            "Loaded {} ({:.1} KB · {} pages, {} images, {} fonts)",
            opened.name,
            opened.info.size as f64 / 1024.0,
            opened.info.pages,
            opened.info.images,
            opened.info.fonts
        ),
    );
    store_opened(&state, &opened, bytes);
    Ok(Some(opened))
}

#[tauri::command]
async fn load_pdf(
    window: tauri::WebviewWindow,
    path: String,
    state: State<'_, AppState>,
) -> Result<OpenedPdf, String> {
    emit_log(&window, "info", &format!("Loading {path}…"));
    let p = std::path::PathBuf::from(&path);
    let (opened, bytes) = tauri::async_runtime::spawn_blocking(move || {
        let bytes = std::fs::read(&p).map_err(|e| format!("Could not read file: {e}"))?;
        let name = p
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "document.pdf".to_string());
        let path_str = p.to_string_lossy().to_string();
        prepare_opened(bytes, path_str, name)
    })
    .await
    .map_err(|e| format!("Worker error: {e}"))??;

    emit_log(
        &window,
        "ok",
        &format!(
            "Loaded {} ({:.1} KB · {} pages, {} images, {} fonts)",
            opened.name,
            opened.info.size as f64 / 1024.0,
            opened.info.pages,
            opened.info.images,
            opened.info.fonts
        ),
    );
    store_opened(&state, &opened, bytes);
    Ok(opened)
}

#[tauri::command]
async fn load_pdf_bytes(
    window: tauri::WebviewWindow,
    name: String,
    bytes_b64: String,
    state: State<'_, AppState>,
) -> Result<OpenedPdf, String> {
    emit_log(&window, "info", &format!("Loading {name}…"));
    let (opened, bytes) = tauri::async_runtime::spawn_blocking(move || {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(bytes_b64.trim())
            .map_err(|e| format!("Invalid PDF payload: {e}"))?;
        let safe_name = if name.trim().is_empty() {
            "document.pdf".to_string()
        } else {
            name
        };
        prepare_opened(raw, String::new(), safe_name)
    })
    .await
    .map_err(|e| format!("Worker error: {e}"))??;

    store_opened(&state, &opened, bytes);
    Ok(opened)
}

#[tauri::command]
async fn get_info(state: State<'_, AppState>) -> Result<PdfInfo, String> {
    let bytes = state.input.lock().unwrap().clone();
    if bytes.is_empty() {
        return Err("No PDF loaded.".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let doc = load_document(&bytes)?;
        Ok(Engine::new(doc, bytes, CompressOptions::default()).info())
    })
    .await
    .map_err(|e| format!("Worker error: {e}"))?
}

#[tauri::command]
async fn compress_pdf(
    window: tauri::WebviewWindow,
    options: Option<CompressOptions>,
    state: State<'_, AppState>,
) -> Result<CompressResult, String> {
    let bytes = state.input.lock().unwrap().clone();
    if bytes.is_empty() {
        return Err("No PDF loaded.".to_string());
    }
    let opts = options.unwrap_or_default();
    let cancel = Arc::new(AtomicBool::new(false));
    *state.cancel_flag.lock().unwrap() = Some(cancel.clone());

    let win = window.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        let mut log = |lvl: &str, msg: &str| {
            emit_log(&win, lvl, msg);
        };
        log("info", "Parsing PDF document…");
        let doc = load_document(&bytes)?;
        let mut engine = Engine::new(doc, bytes, opts);
        let result = engine.run_with_progress(&mut log, &cancel)?;
        let out = base64::engine::general_purpose::STANDARD
            .decode(&result.output_bytes_b64)
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((result, out))
    })
    .await
    .map_err(|e| format!("Worker error: {e}"))?;

    *state.cancel_flag.lock().unwrap() = None;

    match res {
        Ok((result, out_bytes)) => {
            *state.output.lock().unwrap() = Some(out_bytes);
            Ok(result)
        }
        Err(e) => {
            emit_log(&window, "warn", &e);
            Err(e)
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RasterPageInput {
    jpeg_b64: String,
    width_pt: f64,
    height_pt: f64,
}

/// Build an ultra-compact PDF from rendered page JPEGs (sent from PDF.js) and
/// iteratively squeeze them with GlassPress's image ladder toward `target_kb`.
#[tauri::command]
async fn build_raster_pdf(
    window: tauri::WebviewWindow,
    pages: Vec<RasterPageInput>,
    target_kb: u32,
    grayscale: bool,
    state: State<'_, AppState>,
) -> Result<CompressResult, String> {
    if pages.is_empty() {
        return Err("No rendered pages supplied.".to_string());
    }
    let orig_len = state.input.lock().unwrap().len() as u64;
    let cancel = Arc::new(AtomicBool::new(false));
    *state.cancel_flag.lock().unwrap() = Some(cancel.clone());

    let win = window.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use image::codecs::jpeg::JpegEncoder;
        use image::ExtendedColorType;
        use lopdf::{Dictionary, Document, Object, Stream};
        use std::io::Write;

        let log = |lvl: &str, msg: &str| emit_log(&win, lvl, msg);
        log(
            "info",
            &format!(
                "No-mercy rasterize · {} page(s) → target {target_kb} KB (grayscale={grayscale})",
                pages.len()
            ),
        );

        struct PagePix {
            w_pt: f64,
            h_pt: f64,
            w: u32,
            h: u32,
            data: Vec<u8>,
            is_gray: bool,
        }
        let mut pix_pages: Vec<PagePix> = Vec::with_capacity(pages.len());
        for p in &pages {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(p.jpeg_b64.trim())
                .map_err(|e| format!("Invalid page JPEG: {e}"))?;
            let img = image::load_from_memory(&raw)
                .map_err(|e| format!("Could not decode rendered page: {e}"))?;
            if grayscale {
                let g = img.to_luma8();
                let (w, h) = g.dimensions();
                pix_pages.push(PagePix {
                    w_pt: p.width_pt,
                    h_pt: p.height_pt,
                    w,
                    h,
                    data: g.into_raw(),
                    is_gray: true,
                });
            } else {
                let rgb = img.to_rgb8();
                let (w, h) = rgb.dimensions();
                pix_pages.push(PagePix {
                    w_pt: p.width_pt,
                    h_pt: p.height_pt,
                    w,
                    h,
                    data: rgb.into_raw(),
                    is_gray: false,
                });
            }
        }

        // Helper: 1-bit monochrome with fast integral-image LOCAL adaptive threshold
        // (keeps white text inside dark blue header bars readable!) + PNG Up predictor
        // row-diffing (shrinks 1-bit text pages ~20–35% further -> MUCH higher DPI under 100 KB!).
        fn encode_1bit_flate_adaptive(gray: &[u8], w: u32, h: u32) -> Option<(Vec<u8>, bool)> {
            let wu = w as usize;
            let hu = h as usize;
            if wu == 0 || hu == 0 || gray.len() < wu * hu {
                return None;
            }

            // Build integral image (wu+1) x (hu+1) for O(1) local mean per pixel.
            let stride_i = wu + 1;
            let mut sat = vec![0u32; stride_i * (hu + 1)];
            for y in 0..hu {
                let mut row_sum = 0u32;
                let g_off = y * wu;
                let s_cur = (y + 1) * stride_i;
                let s_prev = y * stride_i;
                for x in 0..wu {
                    row_sum += gray[g_off + x] as u32;
                    sat[s_cur + x + 1] = sat[s_prev + x + 1] + row_sum;
                }
            }

            let radius: usize = (wu / 48).clamp(5, 14);
            let row_bytes = (wu + 7) / 8;
            let mut packed = vec![0u8; row_bytes * hu];

            for y in 0..hu {
                let y0 = y.saturating_sub(radius);
                let y1 = (y + radius + 1).min(hu);
                let dst_row = &mut packed[y * row_bytes..(y + 1) * row_bytes];
                for x in 0..wu {
                    let x0 = x.saturating_sub(radius);
                    let x1 = (x + radius + 1).min(wu);
                    let area = ((x1 - x0) * (y1 - y0)) as u32;
                    let sum = sat[y1 * stride_i + x1]
                        + sat[y0 * stride_i + x0]
                        - sat[y1 * stride_i + x0]
                        - sat[y0 * stride_i + x1];
                    let local_mean = (sum / area) as i32;
                    let px = gray[y * wu + x] as i32;

                    // On dark shaded bars (local_mean < 120), keep brighter strokes white
                    // so inverted white-on-blue header text stays crisp and legible!
                    let is_white = if local_mean < 115 {
                        px > local_mean + 18
                    } else {
                        px >= local_mean - 14
                    };
                    if is_white {
                        dst_row[x / 8] |= 1 << (7 - (x % 8));
                    }
                }
            }

            // Encode plain 1-bit Flate.
            let mut enc_plain = ZlibEncoder::new(Vec::new(), Compression::best());
            enc_plain.write_all(&packed).ok()?;
            let plain_z = enc_plain.finish().ok()?;

            // Encode 1-bit Flate with PNG Up predictor (Predictor=12, Colors=1, BPC=1, Columns=w).
            let mut up_buf = Vec::with_capacity((row_bytes + 1) * hu);
            for y in 0..hu {
                up_buf.push(2); // Up filter
                let cur = &packed[y * row_bytes..(y + 1) * row_bytes];
                if y == 0 {
                    up_buf.extend_from_slice(cur);
                } else {
                    let prev = &packed[(y - 1) * row_bytes..y * row_bytes];
                    for i in 0..row_bytes {
                        up_buf.push(cur[i].wrapping_sub(prev[i]));
                    }
                }
            }
            let mut enc_up = ZlibEncoder::new(Vec::new(), Compression::best());
            enc_up.write_all(&up_buf).ok()?;
            let up_z = enc_up.finish().ok()?;

            // Account for the ~45 extra bytes of /DecodeParms dict in PDF.
            if up_z.len() + 45 < plain_z.len() {
                Some((up_z, true))
            } else {
                Some((plain_z, false))
            }
        }

        struct EncodedPage {
            w: u32,
            h: u32,
            bytes: Vec<u8>,
            is_gray: bool,
            bpc: i64,
            filter: &'static [u8],
            png_up: bool,
        }

        fn build_pdf_bytes(pix_pages: &[PagePix], encoded: &[EncodedPage]) -> Option<(Document, Vec<u8>)> {
            let mut doc = Document::new();
            let pages_id = doc.new_object_id();
            let mut kids: Vec<Object> = Vec::with_capacity(encoded.len());

            for (i, ep) in encoded.iter().enumerate() {
                let pp = &pix_pages[i];
                let mut img_dict = Dictionary::new();
                img_dict.set("Type", Object::Name(b"XObject".to_vec()));
                img_dict.set("Subtype", Object::Name(b"Image".to_vec()));
                img_dict.set("Width", Object::Integer(ep.w as i64));
                img_dict.set("Height", Object::Integer(ep.h as i64));
                img_dict.set("BitsPerComponent", Object::Integer(ep.bpc));
                img_dict.set(
                    "ColorSpace",
                    Object::Name(if ep.is_gray {
                        b"DeviceGray".to_vec()
                    } else {
                        b"DeviceRGB".to_vec()
                    }),
                );
                img_dict.set("Filter", Object::Name(ep.filter.to_vec()));
                if ep.png_up {
                    let mut dp = Dictionary::new();
                    dp.set("Predictor", Object::Integer(12));
                    dp.set("Colors", Object::Integer(1));
                    dp.set("BitsPerComponent", Object::Integer(ep.bpc));
                    dp.set("Columns", Object::Integer(ep.w as i64));
                    img_dict.set("DecodeParms", Object::Dictionary(dp));
                }
                let img_id = doc.add_object(Stream::new(img_dict, ep.bytes.clone()));

                let content = format!("q {:.1} 0 0 {:.1} 0 0 cm /I Do Q", pp.w_pt, pp.h_pt);
                let content_id = doc.add_object(Stream::new(Dictionary::new(), content.into_bytes()));

                let mut xobj = Dictionary::new();
                xobj.set("I", Object::Reference(img_id));
                let mut res = Dictionary::new();
                res.set("XObject", Object::Dictionary(xobj));

                let mut page_dict = Dictionary::new();
                page_dict.set("Type", Object::Name(b"Page".to_vec()));
                page_dict.set("Parent", Object::Reference(pages_id));
                page_dict.set(
                    "MediaBox",
                    Object::Array(vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Real(pp.w_pt as f32),
                        Object::Real(pp.h_pt as f32),
                    ]),
                );
                page_dict.set("Resources", Object::Dictionary(res));
                page_dict.set("Contents", Object::Reference(content_id));
                let page_id = doc.add_object(Object::Dictionary(page_dict));
                kids.push(Object::Reference(page_id));
            }

            let mut pages_dict = Dictionary::new();
            pages_dict.set("Type", Object::Name(b"Pages".to_vec()));
            pages_dict.set("Count", Object::Integer(kids.len() as i64));
            pages_dict.set("Kids", Object::Array(kids));
            doc.objects.insert(pages_id, Object::Dictionary(pages_dict));

            let mut cat = Dictionary::new();
            cat.set("Type", Object::Name(b"Catalog".to_vec()));
            cat.set("Pages", Object::Reference(pages_id));
            let cat_id = doc.add_object(Object::Dictionary(cat));
            doc.trailer.set("Root", Object::Reference(cat_id));
            doc.trailer.set("Size", Object::Integer(doc.max_id as i64 + 1));

            let bytes = engine::writer::write_compact(&doc, true, true)?;
            Some((doc, bytes))
        }

        let target_bytes = target_kb.max(1) as u64 * 1024;
        let mut best_doc_bytes: Option<(Document, Vec<u8>)> = None;
        let mut best_len: u64 = u64::MAX;
        let mut chosen_desc = String::new();

        // Helper: encode all pages as adaptive 1-bit Flate at a given scale factor.
        let try_1bit_scale = |sc: f64| -> Option<(Document, Vec<u8>)> {
            let mut enc_1bit: Vec<EncodedPage> = Vec::with_capacity(pix_pages.len());
            for pp in &pix_pages {
                let nw = ((pp.w as f64 * sc).round() as u32).max(64);
                let nh = ((pp.h as f64 * sc).round() as u32).max(64);
                let gray = if nw == pp.w && nh == pp.h {
                    pp.data.clone()
                } else {
                    let img = image::GrayImage::from_raw(pp.w, pp.h, pp.data.clone())?;
                    image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle).into_raw()
                };
                let (fl, png_up) = encode_1bit_flate_adaptive(&gray, nw, nh)?;
                enc_1bit.push(EncodedPage {
                    w: nw,
                    h: nh,
                    bytes: fl,
                    is_gray: true,
                    bpc: 1,
                    filter: b"FlateDecode",
                    png_up,
                });
            }
            build_pdf_bytes(&pix_pages, &enc_1bit)
        };

        // 1. Binary-search the HIGHEST possible adaptive 1-bit scale that fits <= target_bytes!
        //    (Fills 96–99.9% of the 100 KB budget instead of overshooting down to 75 KB!)
        if grayscale {
            let mut lo = 0.08f64;
            let mut hi = 1.0f64;
            let mut found_1bit = false;

            // Quick check at 100% first.
            if let Some((d, b)) = try_1bit_scale(1.0) {
                let blen = b.len() as u64;
                log("info", &format!("1-bit adaptive · scale=100% → {:.1} KB", blen as f64 / 1024.0));
                if blen <= target_bytes {
                    best_len = blen;
                    best_doc_bytes = Some((d, b));
                    chosen_desc = "Adaptive 1-bit Flate (100% scale)".to_string();
                    found_1bit = true;
                }
            }

            if !found_1bit {
                let mut best_fit: Option<(f64, Document, Vec<u8>)> = None;
                for _ in 0..8 {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Cancelled.".to_string());
                    }
                    let mid = (lo + hi) * 0.5;
                    if let Some((d, b)) = try_1bit_scale(mid) {
                        let blen = b.len() as u64;
                        log(
                            "info",
                            &format!("1-bit binary search · scale={:.1}% → {:.1} KB", mid * 100.0, blen as f64 / 1024.0),
                        );
                        if blen <= target_bytes {
                            best_fit = Some((mid, d, b));
                            lo = mid; // try sharper!
                        } else {
                            hi = mid; // too big, shrink slightly
                        }
                    } else {
                        hi = mid;
                    }
                    if hi - lo < 0.015 {
                        break;
                    }
                }
                if let Some((sc, d, b)) = best_fit {
                    best_len = b.len() as u64;
                    chosen_desc = format!("Adaptive 1-bit Flate ({:.1}% scale)", sc * 100.0);
                    best_doc_bytes = Some((d, b));
                }
            }
        }

        // 2. Fallback / color mode: also try JPEG ladder if color or if 1-bit didn't fit.
        if best_doc_bytes.is_none() || best_len > target_bytes {
            let scales: &[f64] = &[1.0, 0.80, 0.64, 0.50, 0.40, 0.32, 0.25, 0.19, 0.14, 0.10, 0.08];
            let qualities: &[u8] = &[72, 56, 44, 34, 25, 18, 12, 8, 5, 3, 1];
            let overhead_est = (pages.len() as u64 * 150) + 900;

            'outer: for &sc in scales {
                let resized_pages: Vec<(u32, u32, Vec<u8>)> = pix_pages
                    .iter()
                    .map(|pp| {
                        let nw = ((pp.w as f64 * sc).round() as u32).max(64);
                        let nh = ((pp.h as f64 * sc).round() as u32).max(64);
                        if nw == pp.w && nh == pp.h {
                            (nw, nh, pp.data.clone())
                        } else if pp.is_gray {
                            let img = image::GrayImage::from_raw(pp.w, pp.h, pp.data.clone()).unwrap();
                            (
                                nw,
                                nh,
                                image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle).into_raw(),
                            )
                        } else {
                            let img = image::RgbImage::from_raw(pp.w, pp.h, pp.data.clone()).unwrap();
                            (
                                nw,
                                nh,
                                image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle).into_raw(),
                            )
                        }
                    })
                    .collect();

                for &q in qualities {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Cancelled.".to_string());
                    }
                    let mut cur: Vec<EncodedPage> = Vec::with_capacity(pix_pages.len());
                    let mut total = 0u64;
                    for (i, (nw, nh, data)) in resized_pages.iter().enumerate() {
                        let pp = &pix_pages[i];
                        let mut buf = Vec::new();
                        let mut enc = JpegEncoder::new_with_quality(&mut buf, q);
                        let ct = if pp.is_gray {
                            ExtendedColorType::L8
                        } else {
                            ExtendedColorType::Rgb8
                        };
                        enc.encode(data, *nw, *nh, ct).map_err(|e| e.to_string())?;
                        total += buf.len() as u64;
                        cur.push(EncodedPage {
                            w: *nw,
                            h: *nh,
                            bytes: buf,
                            is_gray: pp.is_gray,
                            bpc: 8,
                            filter: b"DCTDecode",
                            png_up: false,
                        });
                    }
                    let est = total + overhead_est;
                    if est <= target_bytes + 4096 || (sc == *scales.last().unwrap() && q == 1) {
                        if let Some((d, b)) = build_pdf_bytes(&pix_pages, &cur) {
                            let blen = b.len() as u64;
                            log(
                                "info",
                                &format!("JPEG fit · scale={:.0}% q={q} → {:.1} KB", sc * 100.0, blen as f64 / 1024.0),
                            );
                            if blen < best_len {
                                best_len = blen;
                                best_doc_bytes = Some((d, b));
                                chosen_desc = format!("JPEG ({:.0}% scale, q={q})", sc * 100.0);
                            }
                            if blen <= target_bytes {
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }

        let (doc, bytes) = best_doc_bytes.ok_or("Could not build raster PDF.")?;
        let qa = engine::qa::verify(&bytes, &doc);
        let compressed_size = bytes.len() as u64;
        let orig_ref = if orig_len > 0 { orig_len } else { compressed_size };
        let savings_pct = if orig_ref > 0 {
            (orig_ref as f64 - compressed_size as f64) / orig_ref as f64 * 100.0
        } else {
            0.0
        };
        let out_dir = std::env::temp_dir().join("glasspress");
        let _ = std::fs::create_dir_all(&out_dir);
        let out_path = out_dir.join(format!("raster-{}.pdf", std::process::id()));
        let _ = std::fs::write(&out_path, &bytes);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);

        log(
            if compressed_size <= target_bytes { "ok" } else { "warn" },
            &format!(
                "Raster done [{chosen_desc}] · {:.1} KB → {:.1} KB ({:.1}% saved) · QA: {}",
                orig_ref as f64 / 1024.0,
                compressed_size as f64 / 1024.0,
                savings_pct,
                if qa.ok { "PASSED" } else { "ISSUES" }
            ),
        );

        let result = CompressResult {
            original_size: orig_ref,
            compressed_size,
            savings_pct,
            target_bytes,
            hit_target: compressed_size <= target_bytes,
            already_under_target: false,
            pages: pages.len() as u32,
            images: pages.len() as u32,
            fonts: 0,
            images_optimized: pages.len() as u32,
            avg_psnr_db: None,
            min_psnr_db: None,
            used_objstm: true,
            elapsed_ms: 0.0,
            methods: vec![engine::MethodReport {
                id: "image-dpi-cap",
                name: "Hybrid 1-bit / JPEG rasterize to target",
                stage: 7,
            }],
            stages: vec![engine::StageReport {
                name: "No-mercy raster & DPI squeeze",
                bytes_saved: orig_ref as i64 - compressed_size as i64,
                ms: 0.0,
            }],
            qa,
            output_path: out_path.to_string_lossy().to_string(),
            output_bytes_b64: b64,
        };
        Ok::<_, String>((result, bytes))
    })
    .await
    .map_err(|e| format!("Worker error: {e}"))?;

    *state.cancel_flag.lock().unwrap() = None;
    let (result, out_bytes) = res?;
    *state.output.lock().unwrap() = Some(out_bytes);
    Ok(result)
}

#[tauri::command]
async fn save_output_dialog(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let output = state.output.lock().unwrap().clone();
    let Some(output) = output else {
        return Err("Nothing to save yet — compress a PDF first.".to_string());
    };
    let name = state.input_name.lock().unwrap().clone();
    let stem = name
        .rsplit_once('.')
        .map(|(s, _)| s.to_string())
        .unwrap_or_else(|| name.clone());
    let default_name = format!("{stem}-compressed.pdf");
    let source_dir = state
        .input_path
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|p| std::path::Path::new(p).parent().map(|d| d.to_path_buf()));

    let mut dialog = rfd::AsyncFileDialog::new()
        .add_filter("PDF files", &["pdf"])
        .set_title("Save compressed PDF")
        .set_file_name(&default_name)
        .set_parent(&window);
    if let Some(dir) = source_dir {
        dialog = dialog.set_directory(dir);
    }
    let Some(handle) = dialog.save_file().await else {
        return Ok(None);
    };
    let path = handle.path().to_path_buf();
    let path_str = path.to_string_lossy().to_string();
    std::fs::write(&path, &output).map_err(|e| format!("Could not save file: {e}"))?;
    *state.last_saved_path.lock().unwrap() = Some(path_str.clone());
    emit_log(&window, "ok", &format!("Saved compressed PDF to {path_str}"));
    Ok(Some(path_str))
}

#[tauri::command]
fn reveal_file(path: Option<String>, state: State<'_, AppState>) -> Result<(), String> {
    let target = path
        .filter(|p| !p.trim().is_empty())
        .or_else(|| state.last_saved_path.lock().unwrap().clone())
        .ok_or_else(|| "No saved file to reveal yet.".to_string())?;
    let p = std::path::Path::new(&target);
    if !p.exists() {
        return Err("File no longer exists.".to_string());
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg("/select,")
            .arg(&target)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-R", &target])
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(parent) = p.parent() {
            std::process::Command::new("xdg-open")
                .arg(parent)
                .spawn()
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
