//! GlassPress image engine — pre-decodes images once (zero repeated decode
//! overhead), detects achromatic scans, handles PNG/TIFF predictors, computes
//! effective rendered DPI, uses fast high-quality resizing, skips intermediate
//! full-PDF re-serialization, and computes PSNR only once on the final output.

use image::codecs::jpeg::JpegEncoder;
use image::imageops::{resize, FilterType};
use image::{ExtendedColorType, GrayImage, RgbImage};
use lopdf::{Dictionary, Document, Object, ObjectId};
use std::collections::HashMap;
use std::io::Read;
use std::time::Instant;

use super::{CompressOptions, OriginalImage, Report};

const F_DCT: &[u8] = b"DCTDecode";
const F_FLATE: &[u8] = b"FlateDecode";

fn method(id: &'static str, name: &'static str, stage: u8) -> super::MethodReport {
    super::MethodReport { id, name, stage }
}

/// Decoded image pixels in either 1-channel Gray8 or 3-channel RGB8.
#[derive(Clone)]
pub enum PixelBuf {
    Gray(Vec<u8>),
    Rgb(Vec<u8>),
}

impl PixelBuf {
    pub fn is_gray(&self) -> bool {
        matches!(self, PixelBuf::Gray(_))
    }

    pub fn as_slice(&self) -> &[u8] {
        match self {
            PixelBuf::Gray(v) | PixelBuf::Rgb(v) => v,
        }
    }

    pub fn channels(&self) -> usize {
        match self {
            PixelBuf::Gray(_) => 1,
            PixelBuf::Rgb(_) => 3,
        }
    }

    /// Fast achromatic check: samples up to 2048 pixels first to reject colored
    /// photos instantly, then verifies full buffer before converting to Gray8.
    pub fn into_gray_if_achromatic(self, max_delta: u8) -> (Self, bool) {
        match self {
            PixelBuf::Gray(_) => (self, false),
            PixelBuf::Rgb(ref rgb) => {
                let total_px = rgb.len() / 3;
                if total_px == 0 {
                    return (self, false);
                }
                let stride = (total_px / 2048).max(1);
                for px in rgb.chunks_exact(3).step_by(stride) {
                    if px[0].abs_diff(px[1]) > max_delta
                        || px[1].abs_diff(px[2]) > max_delta
                        || px[0].abs_diff(px[2]) > max_delta
                    {
                        return (self, false);
                    }
                }
                for px in rgb.chunks_exact(3) {
                    if px[0].abs_diff(px[1]) > max_delta
                        || px[1].abs_diff(px[2]) > max_delta
                        || px[0].abs_diff(px[2]) > max_delta
                    {
                        return (self, false);
                    }
                }
                let mut g = Vec::with_capacity(total_px);
                for px in rgb.chunks_exact(3) {
                    let luma = (0.299 * px[0] as f32
                        + 0.587 * px[1] as f32
                        + 0.114 * px[2] as f32)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    g.push(luma);
                }
                (PixelBuf::Gray(g), true)
            }
        }
    }
}

/// Pre-decoded image entry cached across all ladder passes so every giant
/// JPEG/Flate image is decoded, grayscale-checked, and classified **once**.
pub struct DecodedImage {
    pub id: ObjectId,
    pub orig_w: u32,
    pub orig_h: u32,
    pub was_dct: bool,
    pub is_cmyk: bool,
    pub converted_gray: bool,
    pub high_contrast: bool,
    pub buf: PixelBuf,
    /// Cached resized buffer from the most recent larger `max_dim` to avoid
    /// repeatedly resampling from a huge 2480x3508+ source when possible.
    pub last_w: u32,
    pub last_h: u32,
    pub last_buf: Option<PixelBuf>,
}

/// Remove fully opaque FlateDecode `/SMask` streams (100% lossless).
pub fn strip_opaque_smasks(doc: &mut Document, report: &mut Report) -> u32 {
    let mut targets: Vec<(ObjectId, ObjectId)> = Vec::new();
    for (&id, obj) in &doc.objects {
        if let Object::Stream(s) = obj {
            let is_image = matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n.as_slice() == b"Image");
            if !is_image {
                continue;
            }
            if let Ok(Object::Reference(sm_id)) = s.dict.get(b"SMask") {
                targets.push((id, *sm_id));
            }
        }
    }

    let mut dropped = 0u32;
    for (img_id, sm_id) in targets {
        let opaque = match doc.objects.get(&sm_id) {
            Some(Object::Stream(sm)) => is_all_opaque(sm),
            _ => false,
        };
        if opaque {
            if let Some(Object::Stream(s)) = doc.objects.get_mut(&img_id) {
                s.dict.remove(b"SMask");
                dropped += 1;
            }
        }
    }
    if dropped > 0 {
        report.apply(method("image-alpha-strip", "Remove opaque soft masks", 7));
    }
    dropped
}

fn is_all_opaque(sm: &lopdf::Stream) -> bool {
    if int_of(&sm.dict, b"BitsPerComponent").unwrap_or(8) != 8 {
        return false;
    }
    let filter = filter_name(&sm.dict);
    let raw = if filter.is_empty() {
        sm.content.clone()
    } else if filter.as_slice() == F_FLATE {
        let mut out = Vec::new();
        let mut dec = flate2::read::ZlibDecoder::new(sm.content.as_slice());
        if dec.read_to_end(&mut out).is_err() {
            return false;
        }
        if let Some(pred) = predictor_params(&sm.dict) {
            let w = int_of(&sm.dict, b"Width").unwrap_or(0) as usize;
            let cols = pred.columns.unwrap_or(w);
            let colors = pred.colors.unwrap_or(1);
            match undo_predictor(&out, pred.predictor, cols, colors, 8) {
                Some(u) => u,
                None => return false,
            }
        } else {
            out
        }
    } else {
        return false;
    };
    !raw.is_empty() && raw.iter().all(|&b| b == 255)
}

/// Estimate the maximum rendered bounding box (width_pt, height_pt) for each
/// Image XObject across all pages so we can cap unnecessary resolution.
pub fn compute_rendered_sizes(doc: &Document) -> HashMap<ObjectId, (f64, f64)> {
    let mut max_sizes: HashMap<ObjectId, (f64, f64)> = HashMap::new();
    for pid in super::collect_page_ids(doc) {
        let Some(page_dict) = doc.objects.get(&pid).and_then(|o| o.as_dict().ok()) else {
            continue;
        };
        let Some(res) = resolve_page_resources(doc, pid) else {
            continue;
        };
        let Ok(Object::Dictionary(xobjs)) = res.get(b"XObject") else {
            continue;
        };
        let mut name_to_id: HashMap<Vec<u8>, ObjectId> = HashMap::new();
        for (name, val) in xobjs.iter() {
            if let Object::Reference(oid) = val {
                name_to_id.insert(name.clone(), *oid);
            }
        }
        if name_to_id.is_empty() {
            continue;
        }

        let mut content = Vec::new();
        match page_dict.get(b"Contents") {
            Ok(Object::Reference(cid)) => {
                if let Some(Object::Stream(s)) = doc.objects.get(cid) {
                    if let Ok(d) = s.get_plain_content() {
                        content.extend_from_slice(&d);
                    }
                }
            }
            Ok(Object::Array(arr)) => {
                for item in arr {
                    if let Object::Reference(cid) = item {
                        if let Some(Object::Stream(s)) = doc.objects.get(cid) {
                            if let Ok(d) = s.get_plain_content() {
                                content.extend_from_slice(&d);
                                content.push(b'\n');
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if !content.is_empty() {
            walk_ctm_for_images(&content, &name_to_id, &mut max_sizes);
        }
    }
    max_sizes
}

fn resolve_page_resources(doc: &Document, pid: ObjectId) -> Option<Dictionary> {
    let mut cur = Some(pid);
    let mut depth = 0;
    while let Some(cid) = cur {
        if depth > 32 {
            break;
        }
        depth += 1;
        let dict = doc.objects.get(&cid).and_then(|o| o.as_dict().ok())?;
        match dict.get(b"Resources") {
            Ok(Object::Reference(rid)) => {
                return doc.objects.get(rid).and_then(|o| o.as_dict().ok()).cloned();
            }
            Ok(Object::Dictionary(rd)) => return Some(rd.clone()),
            _ => {}
        }
        cur = match dict.get(b"Parent") {
            Ok(Object::Reference(p)) => Some(*p),
            _ => None,
        };
    }
    None
}

fn mat_mul(m1: [f64; 6], m2: [f64; 6]) -> [f64; 6] {
    [
        m1[0] * m2[0] + m1[1] * m2[2],
        m1[0] * m2[1] + m1[1] * m2[3],
        m1[2] * m2[0] + m1[3] * m2[2],
        m1[2] * m2[1] + m1[3] * m2[3],
        m1[4] * m2[0] + m1[5] * m2[2] + m2[4],
        m1[4] * m2[1] + m1[5] * m2[3] + m2[5],
    ]
}

fn walk_ctm_for_images(
    content: &[u8],
    name_to_id: &HashMap<Vec<u8>, ObjectId>,
    max_sizes: &mut HashMap<ObjectId, (f64, f64)>,
) {
    let mut ctm_stack: Vec<[f64; 6]> = vec![[1.0, 0.0, 0.0, 1.0, 0.0, 0.0]];
    let mut num_buf: Vec<f64> = Vec::new();
    let mut last_name: Option<Vec<u8>> = None;

    let mut i = 0usize;
    while i < content.len() {
        let c = content[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'%' {
            while i < content.len() && content[i] != b'\n' && content[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if c == b'(' {
            i += 1;
            let mut depth = 1;
            while i < content.len() && depth > 0 {
                if content[i] == b'\\' {
                    i = (i + 2).min(content.len());
                    continue;
                }
                if content[i] == b'(' {
                    depth += 1;
                } else if content[i] == b')' {
                    depth -= 1;
                }
                i += 1;
            }
            num_buf.clear();
            last_name = None;
            continue;
        }
        if c == b'/' {
            i += 1;
            let start = i;
            while i < content.len()
                && !content[i].is_ascii_whitespace()
                && !b"()<>[]{}/%".contains(&content[i])
            {
                i += 1;
            }
            last_name = Some(content[start..i].to_vec());
            continue;
        }
        if c.is_ascii_digit() || c == b'-' || c == b'+' || c == b'.' {
            let start = i;
            let mut seen_dot = c == b'.';
            i += 1;
            while i < content.len() {
                let b = content[i];
                if b.is_ascii_digit() {
                    i += 1;
                } else if b == b'.' && !seen_dot {
                    seen_dot = true;
                    i += 1;
                } else {
                    break;
                }
            }
            if let Ok(v) = std::str::from_utf8(&content[start..i])
                .unwrap_or("")
                .parse::<f64>()
            {
                num_buf.push(v);
                if num_buf.len() > 16 {
                    num_buf.clear();
                }
            }
            continue;
        }
        let start = i;
        while i < content.len()
            && !content[i].is_ascii_whitespace()
            && !b"()<>[]{}/%".contains(&content[i])
        {
            i += 1;
        }
        if i == start {
            // Skip delimiter bytes (<, >, [, ], {, }, )) so we can never stall.
            i += 1;
            continue;
        }
        let op = &content[start..i];
        match op {
            b"q" => {
                let top = *ctm_stack.last().unwrap_or(&[1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
                ctm_stack.push(top);
                num_buf.clear();
                last_name = None;
            }
            b"Q" => {
                if ctm_stack.len() > 1 {
                    ctm_stack.pop();
                }
                num_buf.clear();
                last_name = None;
            }
            b"cm" => {
                if num_buf.len() >= 6 {
                    let n = num_buf.len();
                    let m = [
                        num_buf[n - 6],
                        num_buf[n - 5],
                        num_buf[n - 4],
                        num_buf[n - 3],
                        num_buf[n - 2],
                        num_buf[n - 1],
                    ];
                    if let Some(cur) = ctm_stack.last_mut() {
                        *cur = mat_mul(m, *cur);
                    }
                }
                num_buf.clear();
                last_name = None;
            }
            b"Do" => {
                if let Some(name) = last_name.take() {
                    if let Some(&oid) = name_to_id.get(&name) {
                        let ctm = *ctm_stack.last().unwrap_or(&[1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
                        let draw_w = (ctm[0] * ctm[0] + ctm[1] * ctm[1]).sqrt();
                        let draw_h = (ctm[2] * ctm[2] + ctm[3] * ctm[3]).sqrt();
                        if draw_w > 1.0 && draw_h > 1.0 {
                            let e = max_sizes.entry(oid).or_insert((0.0, 0.0));
                            e.0 = e.0.max(draw_w);
                            e.1 = e.1.max(draw_h);
                        }
                    }
                }
                num_buf.clear();
            }
            _ => {
                num_buf.clear();
                last_name = None;
            }
        }
    }
}

/// Decode all eligible images ONCE into a reusable cache.
pub fn decode_all_images<F: FnMut(&str, &str)>(
    doc: &Document,
    originals: &HashMap<ObjectId, OriginalImage>,
    opts: &CompressOptions,
    log: &mut F,
) -> Vec<DecodedImage> {
    let mut ids: Vec<ObjectId> = originals.keys().copied().collect();
    ids.sort();
    let mut out = Vec::new();

    for id in ids {
        let Some(orig) = originals.get(&id) else {
            continue;
        };
        let od = &orig.dict;
        let width = int_of(od, b"Width").unwrap_or(0) as u32;
        let height = int_of(od, b"Height").unwrap_or(0) as u32;
        if width == 0 || height == 0 {
            continue;
        }
        if matches!(od.get(b"ImageMask"), Ok(Object::Boolean(true))) {
            continue;
        }
        if int_of(od, b"BitsPerComponent").unwrap_or(8) != 8 {
            continue;
        }

        let filter = filter_name(od);
        let cs = od.get(b"ColorSpace").ok();
        let cs_name: Option<Vec<u8>> = match cs {
            Some(Object::Name(n)) => Some(n.clone()),
            _ => None,
        };
        if cs_name.is_none() && !matches!(cs, Some(Object::Array(_))) {
            continue;
        }

        if opts.enabled("image-indexed-passthrough") {
            if let Some(n) = &cs_name {
                if n.as_slice() == b"Indexed" || n.as_slice() == b"I" || n.as_slice() == b"Pattern"
                {
                    log("info", &format!("Skip image {:?} ({width}×{height}): indexed/pattern", id.0));
                    continue;
                }
            }
            if let Some(Object::Array(arr)) = cs {
                if matches!(arr.first(), Some(Object::Name(n)) if n.as_slice() == b"Indexed") {
                    log("info", &format!("Skip image {:?} ({width}×{height}): indexed", id.0));
                    continue;
                }
            }
        }

        let cs_n = cs_name.as_deref();
        let mut channels: u32 = if cs_n == Some(&b"DeviceRGB"[..])
            || cs_n == Some(&b"RGB"[..])
            || cs_n == Some(&b"CalRGB"[..])
        {
            3
        } else if cs_n == Some(&b"DeviceGray"[..])
            || cs_n == Some(&b"CalGray"[..])
            || cs_n == Some(&b"G"[..])
        {
            1
        } else if cs_n == Some(&b"DeviceCMYK"[..]) || cs_n == Some(&b"CMYK"[..]) {
            4
        } else {
            0
        };
        if channels == 0 {
            if let Some(Object::Array(arr)) = cs {
                match arr.first() {
                    Some(Object::Name(n)) if n.as_slice() == b"ICCBased" => {
                        if let Some(Object::Reference(r)) = arr.get(1) {
                            if let Some(Object::Stream(icc)) = doc.objects.get(r) {
                                channels = int_of(&icc.dict, b"N").unwrap_or(0) as u32;
                            }
                        }
                    }
                    Some(Object::Name(n)) if n.as_slice() == b"CalGray" => channels = 1,
                    Some(Object::Name(n)) if n.as_slice() == b"CalRGB" => channels = 3,
                    _ => {}
                }
            }
        }
        if channels == 0 || channels > 4 {
            continue;
        }
        if has_non_default_decode(od, channels) {
            log("info", &format!("Skip image {:?}: custom /Decode polarity", id.0));
            continue;
        }

        let t = Instant::now();
        let (orig_w, orig_h, decoded_buf, was_dct) = if filter.as_slice() == F_DCT {
            let Some((w, h, buf)) = decode_jpeg(&orig.content, channels == 1) else {
                log("warn", &format!("Could not decode JPEG image {:?}", id.0));
                continue;
            };
            (w, h, buf, true)
        } else if filter.as_slice() == F_FLATE || filter.is_empty() {
            if !opts.enabled("image-raw-to-jpeg") {
                continue;
            }
            let Some(buf) = decode_raw_or_flate(od, &orig.content, &filter, width, height, channels)
            else {
                log("warn", &format!("Could not decode Flate image {:?}", id.0));
                continue;
            };
            (width, height, buf, false)
        } else {
            log(
                "info",
                &format!(
                    "Skip image {:?}: unsupported filter {}",
                    id.0,
                    String::from_utf8_lossy(&filter)
                ),
            );
            continue;
        };

        let (work_buf, converted_gray) = if opts.grayscale_detect && !decoded_buf.is_gray() {
            decoded_buf.into_gray_if_achromatic(4)
        } else {
            (decoded_buf, false)
        };
        let high_contrast = is_high_contrast_doc(&work_buf);
        let fmt_label = if was_dct { "JPEG" } else { "Flate/Raw" };
        let mode_label = if converted_gray {
            "RGB→Gray"
        } else if work_buf.is_gray() {
            "Gray"
        } else {
            "RGB"
        };
        log(
            "info",
            &format!(
                "Decoded img #{} · {orig_w}×{orig_h} {fmt_label} {mode_label} ({:.1} KB in {:.0} ms)",
                id.0,
                orig.content.len() as f64 / 1024.0,
                t.elapsed().as_secs_f64() * 1000.0
            ),
        );

        out.push(DecodedImage {
            id,
            orig_w,
            orig_h,
            was_dct,
            is_cmyk: channels == 4,
            converted_gray,
            high_contrast,
            buf: work_buf,
            last_w: orig_w,
            last_h: orig_h,
            last_buf: None,
        });
    }

    out
}

/// Summary metrics returned by an image compression pass.
#[derive(Default, Clone, Debug)]
pub struct ImagePassStats {
    pub attempted: bool,
    pub changed_count: u32,
    pub bytes_delta: i64,
}

/// Run one fast image ladder pass using pre-decoded cached images.
/// Returns `bytes_delta` (negative = bytes saved!) so the caller does NOT have
/// to serialize the whole PDF just to check progress.
pub fn recompress_cached_pass(
    doc: &mut Document,
    report: &mut Report,
    opts: &CompressOptions,
    quality: u32,
    max_dim: u32,
    cache: &mut [DecodedImage],
    rendered_sizes: &HashMap<ObjectId, (f64, f64)>,
    target_dpi: f64,
    try_flate_lossless: bool,
) -> ImagePassStats {
    let mut stats = ImagePassStats::default();

    for img in cache.iter_mut() {
        let cur_len = match doc.objects.get(&img.id) {
            Some(Object::Stream(s)) => s.content.len(),
            _ => continue,
        };
        stats.attempted = true;

        let mut img_max_dim = max_dim;
        if opts.smart_dpi && opts.enabled("image-dpi-cap") {
            if let Some(&(draw_w_pt, draw_h_pt)) = rendered_sizes.get(&img.id) {
                let target_px_w = ((draw_w_pt / 72.0) * target_dpi).round() as u32;
                let target_px_h = ((draw_h_pt / 72.0) * target_dpi).round() as u32;
                let dpi_cap = target_px_w.max(target_px_h).max(64);
                img_max_dim = img_max_dim.min(dpi_cap);
            }
        }

        // Compute target dimensions cleanly.
        let (nw, nh) = target_dims(img.orig_w, img.orig_h, img_max_dim);

        // Reuse cached resized buffer when dimensions match (huge win on quality-only steps!).
        let resized_buf: PixelBuf = if nw == img.orig_w && nh == img.orig_h {
            img.buf.clone()
        } else if img.last_w == nw && img.last_h == nh && img.last_buf.is_some() {
            img.last_buf.as_ref().unwrap().clone()
        } else {
            // Fast bilinear (Triangle) resize: ~8x faster than Lanczos3, crisp on docs/photos.
            let b = resize_buf(img.orig_w, img.orig_h, &img.buf, nw, nh);
            img.last_w = nw;
            img.last_h = nh;
            img.last_buf = Some(b.clone());
            b
        };

        let img_quality = if opts.enabled("image-smart-quality") && img.high_contrast {
            quality.saturating_add(4).min(96)
        } else {
            quality
        };

        let Some(jpg) = encode_jpeg(nw, nh, &resized_buf, img_quality) else {
            continue;
        };

        // Try lossless FlateDecode (or unfiltered raw on ultra-tiny slices) even for
        // DCTDecode JPEGs when pixels <= 4096 — eliminates ~620 bytes of JPEG header overhead!
        let is_micro = nw * nh <= 4096;
        let best_flate = if (try_flate_lossless && !img.was_dct && nw * nh <= 400_000) || (try_flate_lossless && is_micro) {
            encode_flate_up(nw, nh, &resized_buf)
        } else {
            None
        };
        let best_raw = if try_flate_lossless && nw * nh <= 64 {
            Some(resized_buf.as_slice().to_vec())
        } else {
            None
        };

        let mut chosen_bytes = jpg;
        let mut chosen_filter: &[u8] = b"DCTDecode";
        if let Some(fl) = best_flate {
            if fl.len() <= chosen_bytes.len() {
                chosen_bytes = fl;
                chosen_filter = b"FlateDecode";
            }
        }
        if let Some(raw) = best_raw {
            if raw.len() < chosen_bytes.len() {
                chosen_bytes = raw;
                chosen_filter = b"";
            }
        }

        if chosen_bytes.len() < cur_len {
            let delta = chosen_bytes.len() as i64 - cur_len as i64;
            stats.bytes_delta += delta;
            stats.changed_count += 1;

            let cs_out = if resized_buf.is_gray() {
                b"DeviceGray".to_vec()
            } else {
                b"DeviceRGB".to_vec()
            };
            let colors_out = resized_buf.channels() as i64;

            if let Some(Object::Stream(s)) = doc.objects.get_mut(&img.id) {
                s.dict.set("Width", Object::Integer(nw as i64));
                s.dict.set("Height", Object::Integer(nh as i64));
                s.dict.set("BitsPerComponent", Object::Integer(8));
                s.dict.set("ColorSpace", Object::Name(cs_out));
                s.dict.remove(b"Decode");
                s.dict.remove(b"Intent");
                if chosen_filter.is_empty() {
                    s.dict.remove(b"Filter");
                    s.dict.remove(b"DecodeParms");
                } else {
                    s.dict.set("Filter", Object::Name(chosen_filter.to_vec()));
                    if chosen_filter == b"FlateDecode" {
                        let mut dp = Dictionary::new();
                        dp.set("Predictor", Object::Integer(12));
                        dp.set("Colors", Object::Integer(colors_out));
                        dp.set("BitsPerComponent", Object::Integer(8));
                        dp.set("Columns", Object::Integer(nw as i64));
                        s.dict.set("DecodeParms", Object::Dictionary(dp));
                    } else {
                        s.dict.remove(b"DecodeParms");
                    }
                }
                s.set_content(chosen_bytes);
            }

            if img.was_dct {
                report.apply(method("image-recompress-jpeg", "Re-encode JPEG images", 7));
            } else {
                report.apply(method("image-raw-to-jpeg", "Convert raw images to JPEG", 7));
            }
            if nw < img.orig_w || nh < img.orig_h {
                report.apply(method("image-downsample", "Downsample oversized images", 7));
                if opts.smart_dpi && opts.enabled("image-dpi-cap") {
                    report.apply(method("image-dpi-cap", "Cap image DPI", 7));
                }
            }
            if img.is_cmyk {
                report.apply(method("image-cmyk-to-rgb", "Convert CMYK images to RGB", 7));
            }
            if img.converted_gray {
                report.apply(method(
                    "image-smart-quality",
                    "Per-image quality & grayscale optimization",
                    7,
                ));
            }
        }
    }

    stats
}

/// Compute average and minimum PSNR ONCE at the end on the final accepted images.
pub fn compute_final_psnr(doc: &Document, cache: &[DecodedImage]) -> (Option<f64>, Option<f64>) {
    let mut sum = 0.0f64;
    let mut count = 0u32;
    let mut min_p = f64::INFINITY;
    for img in cache {
        let Some(Object::Stream(s)) = doc.objects.get(&img.id) else {
            continue;
        };
        let filter = filter_name(&s.dict);
        let w = int_of(&s.dict, b"Width").unwrap_or(0) as u32;
        let h = int_of(&s.dict, b"Height").unwrap_or(0) as u32;
        if w == 0 || h == 0 {
            continue;
        }
        let psnr = if filter.as_slice() == F_DCT {
            let ref_buf = if w == img.orig_w && h == img.orig_h {
                &img.buf
            } else if img.last_w == w && img.last_h == h {
                match img.last_buf.as_ref() {
                    Some(b) => b,
                    None => continue,
                }
            } else {
                continue;
            };
            compute_psnr(ref_buf, &s.content, w, h)
        } else {
            99.0
        };
        if psnr.is_finite() {
            sum += psnr;
            count += 1;
            min_p = min_p.min(psnr);
        }
    }
    let avg = if count > 0 {
        Some((sum / count as f64 * 10.0).round() / 10.0)
    } else {
        None
    };
    let min_v = if min_p.is_finite() {
        Some((min_p * 10.0).round() / 10.0)
    } else {
        None
    };
    (avg, min_v)
}

// ---------------------------------------------------------------- helpers

fn target_dims(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    if w <= max_dim && h <= max_dim {
        return (w, h);
    }
    let scale = (max_dim as f64 / w.max(h).max(1) as f64).min(1.0);
    let nw = ((w as f64 * scale).round() as u32).max(1);
    let nh = ((h as f64 * scale).round() as u32).max(1);
    (nw, nh)
}

fn int_of(dict: &Dictionary, key: &[u8]) -> Option<i64> {
    match dict.get(key) {
        Ok(Object::Integer(i)) => Some(*i),
        _ => None,
    }
}

fn filter_name(dict: &Dictionary) -> Vec<u8> {
    match dict.get(b"Filter") {
        Ok(Object::Name(n)) => n.clone(),
        Ok(Object::Array(arr)) => match arr.first() {
            Some(Object::Name(n)) => n.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn has_non_default_decode(dict: &Dictionary, channels: u32) -> bool {
    let Ok(Object::Array(arr)) = dict.get(b"Decode") else {
        return false;
    };
    if arr.len() != (channels as usize) * 2 {
        return true;
    }
    for (i, item) in arr.iter().enumerate() {
        let v = match item {
            Object::Integer(x) => *x as f64,
            Object::Real(x) => *x as f64,
            _ => return true,
        };
        let expected = if i % 2 == 0 { 0.0 } else { 1.0 };
        if (v - expected).abs() > 1e-4 {
            return true;
        }
    }
    false
}

struct PredictorParams {
    predictor: i64,
    colors: Option<usize>,
    columns: Option<usize>,
}

fn predictor_params(dict: &Dictionary) -> Option<PredictorParams> {
    let dp = match dict.get(b"DecodeParms") {
        Ok(Object::Dictionary(d)) => d,
        Ok(Object::Array(arr)) => match arr.first() {
            Some(Object::Dictionary(d)) => d,
            _ => return None,
        },
        _ => return None,
    };
    let pred = int_of(dp, b"Predictor").unwrap_or(1);
    if pred <= 1 {
        return None;
    }
    Some(PredictorParams {
        predictor: pred,
        colors: int_of(dp, b"Colors").map(|v| v.max(1) as usize),
        columns: int_of(dp, b"Columns").map(|v| v.max(1) as usize),
    })
}

fn undo_predictor(
    data: &[u8],
    predictor: i64,
    columns: usize,
    colors: usize,
    bpc: usize,
) -> Option<Vec<u8>> {
    if bpc != 8 {
        return None;
    }
    let bpp = colors.max(1);
    let row_bytes = columns.checked_mul(bpp)?;
    if row_bytes == 0 {
        return None;
    }

    if predictor == 2 {
        let mut out = data.to_vec();
        for row in out.chunks_exact_mut(row_bytes) {
            for x in bpp..row_bytes {
                row[x] = row[x].wrapping_add(row[x - bpp]);
            }
        }
        return Some(out);
    }

    if (10..=15).contains(&predictor) {
        let stride = row_bytes + 1;
        if data.len() < stride || data.len() % stride != 0 {
            return None;
        }
        let rows = data.len() / stride;
        let mut out = vec![0u8; rows * row_bytes];
        for r in 0..rows {
            let filter_type = data[r * stride];
            let src = &data[r * stride + 1..(r + 1) * stride];
            let dst_start = r * row_bytes;
            let (prev_slice, cur_slice) = out.split_at_mut(dst_start);
            let dst = &mut cur_slice[..row_bytes];
            let prev = if r > 0 {
                Some(&prev_slice[dst_start - row_bytes..dst_start])
            } else {
                None
            };
            match filter_type {
                0 => dst.copy_from_slice(src),
                1 => {
                    for x in 0..row_bytes {
                        let left = if x >= bpp { dst[x - bpp] } else { 0 };
                        dst[x] = src[x].wrapping_add(left);
                    }
                }
                2 => {
                    for x in 0..row_bytes {
                        let up = prev.map(|p| p[x]).unwrap_or(0);
                        dst[x] = src[x].wrapping_add(up);
                    }
                }
                3 => {
                    for x in 0..row_bytes {
                        let left = if x >= bpp { dst[x - bpp] as u16 } else { 0 };
                        let up = prev.map(|p| p[x] as u16).unwrap_or(0);
                        dst[x] = src[x].wrapping_add(((left + up) / 2) as u8);
                    }
                }
                4 => {
                    for x in 0..row_bytes {
                        let a = if x >= bpp { dst[x - bpp] } else { 0 };
                        let b = prev.map(|p| p[x]).unwrap_or(0);
                        let c = if x >= bpp {
                            prev.map(|p| p[x - bpp]).unwrap_or(0)
                        } else {
                            0
                        };
                        dst[x] = src[x].wrapping_add(paeth(a, b, c));
                    }
                }
                _ => return None,
            }
        }
        return Some(out);
    }

    None
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let ai = a as i32;
    let bi = b as i32;
    let ci = c as i32;
    let p = ai + bi - ci;
    let pa = (p - ai).abs();
    let pb = (p - bi).abs();
    let pc = (p - ci).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn decode_raw_or_flate(
    od: &Dictionary,
    content: &[u8],
    filter: &[u8],
    width: u32,
    height: u32,
    channels: u32,
) -> Option<PixelBuf> {
    let mut raw: Vec<u8> = if filter.is_empty() {
        content.to_vec()
    } else {
        let mut out = Vec::new();
        let mut dec = flate2::read::ZlibDecoder::new(content);
        dec.read_to_end(&mut out).ok()?;
        out
    };

    if let Some(pred) = predictor_params(od) {
        let cols = pred.columns.unwrap_or(width as usize);
        let colors = pred.colors.unwrap_or(channels as usize);
        raw = undo_predictor(&raw, pred.predictor, cols, colors, 8)?;
    }

    let pixels = (width as usize) * (height as usize);
    if raw.len() < pixels * channels as usize {
        return None;
    }

    match channels {
        1 => Some(PixelBuf::Gray(raw[..pixels].to_vec())),
        3 => Some(PixelBuf::Rgb(raw[..pixels * 3].to_vec())),
        4 => {
            let mut rgb = Vec::with_capacity(pixels * 3);
            for px in raw[..pixels * 4].chunks_exact(4) {
                let c = px[0] as f32 / 255.0;
                let m = px[1] as f32 / 255.0;
                let y = px[2] as f32 / 255.0;
                let k = px[3] as f32 / 255.0;
                rgb.push((255.0 * (1.0 - c) * (1.0 - k)).round() as u8);
                rgb.push((255.0 * (1.0 - m) * (1.0 - k)).round() as u8);
                rgb.push((255.0 * (1.0 - y) * (1.0 - k)).round() as u8);
            }
            Some(PixelBuf::Rgb(rgb))
        }
        _ => None,
    }
}

fn decode_jpeg(bytes: &[u8], prefer_gray: bool) -> Option<(u32, u32, PixelBuf)> {
    let img = image::load_from_memory(bytes).ok()?;
    if prefer_gray {
        let gray = img.to_luma8();
        let (w, h) = gray.dimensions();
        if w == 0 || h == 0 {
            return None;
        }
        Some((w, h, PixelBuf::Gray(gray.into_raw())))
    } else {
        let rgb = img.to_rgb8();
        let (w, h) = rgb.dimensions();
        if w == 0 || h == 0 {
            return None;
        }
        Some((w, h, PixelBuf::Rgb(rgb.into_raw())))
    }
}

fn resize_buf(w: u32, h: u32, buf: &PixelBuf, nw: u32, nh: u32) -> PixelBuf {
    match buf {
        PixelBuf::Gray(v) => {
            if let Some(img) = GrayImage::from_raw(w, h, v.clone()) {
                PixelBuf::Gray(resize(&img, nw, nh, FilterType::Triangle).into_raw())
            } else {
                PixelBuf::Gray(v.clone())
            }
        }
        PixelBuf::Rgb(v) => {
            if let Some(img) = RgbImage::from_raw(w, h, v.clone()) {
                PixelBuf::Rgb(resize(&img, nw, nh, FilterType::Triangle).into_raw())
            } else {
                PixelBuf::Rgb(v.clone())
            }
        }
    }
}

fn encode_jpeg(w: u32, h: u32, buf: &PixelBuf, quality: u32) -> Option<Vec<u8>> {
    let q = quality.clamp(1, 100) as u8;
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, q);
    match buf {
        PixelBuf::Gray(v) => {
            if v.len() < (w as usize) * (h as usize) {
                return None;
            }
            encoder.encode(v, w, h, ExtendedColorType::L8).ok()?;
        }
        PixelBuf::Rgb(v) => {
            if v.len() < (w as usize) * (h as usize) * 3 {
                return None;
            }
            encoder.encode(v, w, h, ExtendedColorType::Rgb8).ok()?;
        }
    }
    Some(out)
}

fn encode_flate_up(w: u32, h: u32, buf: &PixelBuf) -> Option<Vec<u8>> {
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    let ch = buf.channels();
    let row_bytes = (w as usize) * ch;
    let data = buf.as_slice();
    if data.len() < row_bytes * (h as usize) {
        return None;
    }
    let mut filtered = Vec::with_capacity((row_bytes + 1) * (h as usize));
    for r in 0..(h as usize) {
        filtered.push(2);
        let row = &data[r * row_bytes..(r + 1) * row_bytes];
        if r == 0 {
            filtered.extend_from_slice(row);
        } else {
            let prev = &data[(r - 1) * row_bytes..r * row_bytes];
            for x in 0..row_bytes {
                filtered.push(row[x].wrapping_sub(prev[x]));
            }
        }
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&filtered).ok()?;
    enc.finish().ok()
}

fn is_high_contrast_doc(buf: &PixelBuf) -> bool {
    let data = buf.as_slice();
    if data.len() < 64 {
        return false;
    }
    let ch = buf.channels();
    let total = data.len() / ch;
    let step = (total / 1024).max(1);
    let mut extremes = 0usize;
    let mut sampled = 0usize;
    for idx in (0..total).step_by(step) {
        let luma = if ch == 1 {
            data[idx]
        } else {
            let i = idx * 3;
            ((data[i] as u16 + data[i + 1] as u16 + data[i + 2] as u16) / 3) as u8
        };
        if luma <= 28 || luma >= 228 {
            extremes += 1;
        }
        sampled += 1;
    }
    sampled > 0 && (extremes as f64 / sampled as f64) > 0.72
}

fn compute_psnr(orig: &PixelBuf, jpg: &[u8], w: u32, h: u32) -> f64 {
    let Some((dw, dh, dec)) = decode_jpeg(jpg, orig.is_gray()) else {
        return f64::NAN;
    };
    if dw != w || dh != h {
        return f64::NAN;
    }
    let a = orig.as_slice();
    let b = dec.as_slice();
    let len = a.len().min(b.len());
    if len == 0 {
        return f64::NAN;
    }
    let mut mse = 0.0f64;
    for i in 0..len {
        let d = a[i] as f64 - b[i] as f64;
        mse += d * d;
    }
    mse /= len as f64;
    if mse < 1e-6 {
        return 99.0;
    }
    10.0 * ((255.0f64 * 255.0) / mse).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn achromatic_rgb_converts_to_gray() {
        let rgb = vec![10, 10, 10, 200, 201, 199, 50, 50, 52];
        let (buf, converted) = PixelBuf::Rgb(rgb).into_gray_if_achromatic(4);
        assert!(converted);
        assert!(buf.is_gray());
        assert_eq!(buf.as_slice().len(), 3);
    }

    #[test]
    fn colored_rgb_stays_rgb() {
        let rgb = vec![255, 0, 0, 0, 255, 0];
        let (buf, converted) = PixelBuf::Rgb(rgb).into_gray_if_achromatic(4);
        assert!(!converted);
        assert!(!buf.is_gray());
    }

    #[test]
    fn png_up_predictor_roundtrip() {
        let orig = vec![10u8, 20, 30, 15, 25, 35, 100, 120, 140];
        let buf = PixelBuf::Gray(orig.clone());
        let compressed = encode_flate_up(3, 3, &buf).expect("encode flate up");
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(compressed.as_slice())
            .read_to_end(&mut raw)
            .unwrap();
        let decoded = undo_predictor(&raw, 12, 3, 1, 8).expect("undo predictor");
        assert_eq!(decoded, orig);
    }

    #[test]
    fn non_default_decode_array_detected() {
        let mut d = Dictionary::new();
        d.set("Decode", Object::Array(vec![1.into(), 0.into()]));
        assert!(has_non_default_decode(&d, 1));
        d.set("Decode", Object::Array(vec![0.into(), 1.into()]));
        assert!(!has_non_default_decode(&d, 1));
    }

    #[test]
    fn walk_ctm_handles_delimiters_without_hanging() {
        let mut map = HashMap::new();
        map.insert(b"Im0".to_vec(), (1, 0));
        let mut out = HashMap::new();
        let content = b"q 100 0 0 200 0 0 cm [1 2] <ABCD> << /A 1 >> {} /Im0 Do Q";
        walk_ctm_for_images(content, &map, &mut out);
        assert_eq!(out.get(&(1, 0)), Some(&(100.0, 200.0)));
    }
}
