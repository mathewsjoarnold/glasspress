//! GlassPress engine — options, report types and the compression pipeline.

pub mod cleanup;
pub mod content;
pub mod fonts;
pub mod images;
pub mod methods;
pub mod qa;
pub mod repair;
pub mod writer;

use lopdf::{Dictionary, Document, Object, ObjectId};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Instant};

use methods::MethodRegistry;

// ---------------------------------------------------------------------------
// Options & profiles
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    /// Lossless-first: maximum metadata stripping, images only touched when needed.
    Visual,
    /// Balanced: slightly more aggressive image handling.
    Balanced,
    /// Maximum: smallest files, image ladder runs hard.
    Maximum,
}

impl Profile {
    pub fn max_dim(&self) -> u32 {
        match self {
            Profile::Visual => 2400,
            Profile::Balanced => 1600,
            Profile::Maximum => 1200,
        }
    }
    pub fn start_quality(&self) -> u32 {
        match self {
            Profile::Visual => 90,
            Profile::Balanced => 82,
            Profile::Maximum => 74,
        }
    }
    pub fn min_quality(&self) -> u32 {
        52
    }
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CompressOptions {
    /// Target size in kilobytes (default 100).
    pub target_kb: u32,
    /// visual | balanced | maximum
    pub profile: Profile,
    /// Per-method on/off overrides keyed by method id.
    pub overrides: HashMap<String, bool>,
    /// Optional override for the image downsample cap.
    pub max_image_dim: Option<u32>,
    /// Optional override for the starting JPEG quality.
    pub jpeg_quality: Option<u32>,
    /// Run optimization even when the input PDF is already <= target_kb.
    pub force_optimize: bool,
    /// Cap oversized image resolution based on rendered size on page.
    #[serde(default = "default_true")]
    pub smart_dpi: bool,
    /// Convert visually achromatic RGB scans/documents to 1-channel DeviceGray.
    #[serde(default = "default_true")]
    pub grayscale_detect: bool,
}

impl Default for CompressOptions {
    fn default() -> Self {
        Self {
            target_kb: 100,
            profile: Profile::Visual,
            overrides: HashMap::new(),
            max_image_dim: None,
            jpeg_quality: None,
            force_optimize: false,
            smart_dpi: true,
            grayscale_detect: true,
        }
    }
}

impl CompressOptions {
    /// Whether a method runs: explicit override first, then the registry default.
    pub fn enabled(&self, id: &str) -> bool {
        if let Some(v) = self.overrides.get(id) {
            return *v;
        }
        MethodRegistry::default().default_of(id)
    }
}

// ---------------------------------------------------------------------------
// Result types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodReport {
    pub id: &'static str,
    pub name: &'static str,
    pub stage: u8,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub stage: u8,
    pub default: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct StageReport {
    pub name: &'static str,
    pub bytes_saved: i64,
    pub ms: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct CompressResult {
    pub original_size: u64,
    pub compressed_size: u64,
    pub savings_pct: f64,
    pub target_bytes: u64,
    pub hit_target: bool,
    pub already_under_target: bool,
    pub pages: u32,
    pub images: u32,
    pub fonts: u32,
    pub images_optimized: u32,
    pub avg_psnr_db: Option<f64>,
    pub min_psnr_db: Option<f64>,
    pub used_objstm: bool,
    pub elapsed_ms: f64,
    pub methods: Vec<MethodReport>,
    pub stages: Vec<StageReport>,
    pub qa: qa::QaReport,
    pub output_path: String,
    pub output_bytes_b64: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PdfInfo {
    pub path: String,
    pub size: u64,
    pub pages: u32,
    pub images: u32,
    pub fonts: u32,
    pub title: String,
    pub author: String,
    pub producer: String,
    pub creator: String,
    pub version: String,
    pub encrypted: bool,
}

/// A snapshot of an image stream taken before the adaptive ladder runs, so
/// every ladder pass decodes from the original data (no generation loss).
#[derive(Clone, Debug)]
pub struct OriginalImage {
    pub dict: Dictionary,
    pub content: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct Report {
    pub applied: Vec<MethodReport>,
    pub stages: Vec<StageReport>,
}

impl Report {
    /// Record an applied method (deduplicated by id).
    pub fn apply(&mut self, m: MethodReport) {
        if self.applied.iter().any(|a| a.id == m.id) {
            return;
        }
        self.applied.push(m);
    }
    pub fn stage(&mut self, name: &'static str, bytes_saved: i64, ms: f64) {
        self.stages.push(StageReport {
            name,
            bytes_saved,
            ms,
        });
    }
}

/// The full catalogue of methods for the UI.
pub fn method_catalogue() -> Vec<MethodInfo> {
    MethodRegistry::default()
        .all()
        .iter()
        .map(|m| MethodInfo {
            id: m.id,
            name: m.name,
            description: m.description,
            stage: m.stage,
            default: m.default,
        })
        .collect()
}

/// Decode a PDF text string (UTF-16BE with BOM, UTF-8 with BOM, or PDFDocEncoding).
pub fn decode_pdf_string(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.len() >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF {
        return String::from_utf8_lossy(&bytes[3..]).to_string();
    }
    String::from_utf8_lossy(bytes).to_string()
}

// ---------------------------------------------------------------------------
// Page id collection (catalog → Pages → Kids)
// ---------------------------------------------------------------------------

/// The catalog object id from the trailer /Root entry.
pub fn catalog_id(doc: &Document) -> Option<ObjectId> {
    match doc.trailer.get(b"Root") {
        Ok(Object::Reference(id)) => Some(*id),
        _ => None,
    }
}

pub fn collect_page_ids(doc: &Document) -> Vec<ObjectId> {
    let mut out = Vec::new();
    if let Some(root) = doc.trailer.get(b"Root").ok().and_then(|o| match o {
        Object::Reference(id) => Some(*id),
        _ => None,
    }) {
        collect_page_ids_from(doc, root, &mut out, 0);
    }
    out
}

fn collect_page_ids_from(doc: &Document, id: ObjectId, out: &mut Vec<ObjectId>, depth: u32) {
    if depth > 64 {
        return;
    }
    let Some(obj) = doc.objects.get(&id) else {
        return;
    };
    let Ok(dict) = obj.as_dict() else {
        return;
    };
    let ty = match dict.get(b"Type") {
        Ok(Object::Name(n)) => n.clone(),
        _ => Vec::new(),
    };
    if ty.as_slice() == b"Catalog" {
        if let Ok(Object::Reference(pages_id)) = dict.get(b"Pages") {
            collect_page_ids_from(doc, *pages_id, out, depth + 1);
        }
        return;
    }
    if ty.as_slice() == b"Pages" {
        if let Ok(Object::Array(arr)) = dict.get(b"Kids") {
            for kid in arr {
                if let Object::Reference(kid_id) = kid {
                    collect_page_ids_from(doc, *kid_id, out, depth + 1);
                }
            }
        }
    } else {
        out.push(id);
    }
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

pub struct Engine {
    pub doc: Document,
    /// The original input bytes (the parsed `Document` no longer knows them).
    pub original_bytes: Vec<u8>,
    pub opts: CompressOptions,
    pub report: Report,
    pub registry: MethodRegistry,
}

impl Engine {
    pub fn new(doc: Document, original_bytes: Vec<u8>, opts: CompressOptions) -> Self {
        Self {
            doc,
            original_bytes,
            opts,
            report: Report::default(),
            registry: MethodRegistry::default(),
        }
    }

    /// Is a method enabled? Override first, then registry default.
    pub fn enabled(&self, id: &str) -> bool {
        if let Some(v) = self.opts.overrides.get(id) {
            return *v;
        }
        self.registry.default_of(id)
    }

    pub fn apply(&mut self, id: &'static str, name: &'static str, stage: u8) {
        self.report.apply(MethodReport { id, name, stage });
    }

    // -----------------------------------------------------------------------
    // Document introspection
    // -----------------------------------------------------------------------

    pub fn info(&self) -> PdfInfo {
        let (images, fonts) = self.count_assets();
        PdfInfo {
            path: String::new(),
            size: self.original_bytes.len() as u64,
            pages: self.count_pages(),
            images,
            fonts,
            title: self.info_string(b"Title"),
            author: self.info_string(b"Author"),
            producer: self.info_string(b"Producer"),
            creator: self.info_string(b"Creator"),
            version: self.doc_version(),
            encrypted: self.is_encrypted(),
        }
    }

    pub fn count_pages(&self) -> u32 {
        self.page_ids().len() as u32
    }

    pub fn page_ids(&self) -> Vec<ObjectId> {
        collect_page_ids(&self.doc)
    }

    /// Serialize the current document state to PDF bytes (preferring compact
    /// PDF 1.5+ ObjStm + Flate XRef when smaller).
    pub fn save_bytes(&mut self) -> Vec<u8> {
        let mut buf = Vec::new();
        let classic = match self.doc.save_to(&mut buf) {
            Ok(()) => buf,
            Err(_) => Vec::new(),
        };
        if self.enabled("object-streams") || self.enabled("xref-stream") {
            if let Some(compact) = writer::write_compact(
                &self.doc,
                self.enabled("object-streams"),
                self.enabled("xref-stream"),
            ) {
                if classic.is_empty() || compact.len() < classic.len() {
                    return compact;
                }
            }
        }
        classic
    }

    /// Serialize using lopdf's classic writer.
    pub fn save_classic_bytes(&mut self) -> Vec<u8> {
        let mut buf = Vec::new();
        match self.doc.save_to(&mut buf) {
            Ok(()) => buf,
            Err(_) => Vec::new(),
        }
    }

    pub fn count_assets(&self) -> (u32, u32) {
        let mut images = 0u32;
        let mut fonts = 0u32;
        for obj in self.doc.objects.values() {
            match obj {
                Object::Stream(s) => {
                    if let Ok(Object::Name(n)) = s.dict.get(b"Subtype") {
                        if n.as_slice() == b"Image" {
                            images += 1;
                        }
                    }
                }
                Object::Dictionary(d) => {
                    if let Ok(Object::Name(n)) = d.get(b"Type") {
                        if n.as_slice() == b"Font" {
                            fonts += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        (images, fonts)
    }

    fn info_string(&self, key: &[u8]) -> String {
        let info_id = match self.doc.trailer.get(b"Info") {
            Ok(Object::Reference(id)) => *id,
            _ => return String::new(),
        };
        let Some(obj) = self.doc.objects.get(&info_id) else {
            return String::new();
        };
        let Ok(dict) = obj.as_dict() else {
            return String::new();
        };
        match dict.get(key) {
            Ok(Object::String(s, _)) => decode_pdf_string(s).trim_matches('\0').to_string(),
            _ => String::new(),
        }
    }

    fn doc_version(&self) -> String {
        let b = &self.original_bytes;
        if let Some(pos) = b.windows(5).position(|w| w == b"%PDF-") {
            let rest = &b[pos + 5..b.len().min(pos + 5 + 8)];
            let ver: String = rest
                .iter()
                .take_while(|c| c.is_ascii_digit() || **c == b'.')
                .map(|c| *c as char)
                .collect();
            if !ver.is_empty() {
                return ver;
            }
        }
        "1.4".to_string()
    }

    fn is_encrypted(&self) -> bool {
        self.doc.trailer.get(b"Encrypt").is_ok()
    }

    fn collect_original_images(&self) -> HashMap<ObjectId, OriginalImage> {
        let mut map = HashMap::new();
        for (id, obj) in &self.doc.objects {
            if let Object::Stream(s) = obj {
                if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n.as_slice() == b"Image")
                {
                    map.insert(
                        *id,
                        OriginalImage {
                            dict: s.dict.clone(),
                            content: s.content.clone(),
                        },
                    );
                }
            }
        }
        map
    }

    // -----------------------------------------------------------------------
    // Main pipeline
    // -----------------------------------------------------------------------

    pub fn run(&mut self) -> Result<CompressResult, String> {
        let mut noop = |_lvl: &str, _msg: &str| {};
        let cancel = std::sync::atomic::AtomicBool::new(false);
        self.run_with_progress(&mut noop, &cancel)
    }

    pub fn run_with_progress<F: FnMut(&str, &str)>(
        &mut self,
        log: &mut F,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<CompressResult, String> {
        use std::sync::atomic::Ordering;

        let total_start = Instant::now();
        let target = self.opts.target_kb.max(1) as u64 * 1024;
        let info = self.info();
        let original_len = self.original_bytes.len() as u64;
        let out_dir = std::env::temp_dir().join("glasspress");
        let _ = std::fs::create_dir_all(&out_dir);
        let out_path = out_dir.join(format!("compressed-{}.pdf", std::process::id()));

        log(
            "info",
            &format!(
                "Start · {:.1} KB ({} pages, {} images, {} fonts) → target {} KB ({:?})",
                original_len as f64 / 1024.0,
                info.pages,
                info.images,
                info.fonts,
                self.opts.target_kb,
                self.opts.profile
            ),
        );

        // If the input is already under the target (and force_optimize is off),
        // return it unchanged with zero risk of growing or degrading it.
        if original_len <= target && !self.opts.force_optimize {
            log("ok", "Already under target — returning original untouched.");
            let output_bytes = self.original_bytes.clone();
            let compressed_size = output_bytes.len() as u64;
            let _ = std::fs::write(&out_path, &output_bytes);
            let qa = qa::verify(&output_bytes, &self.doc);
            let output_bytes_b64 =
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &output_bytes);
            return Ok(CompressResult {
                original_size: original_len,
                compressed_size,
                savings_pct: 0.0,
                target_bytes: target,
                hit_target: true,
                already_under_target: true,
                pages: info.pages,
                images: info.images,
                fonts: info.fonts,
                images_optimized: 0,
                avg_psnr_db: None,
                min_psnr_db: None,
                used_objstm: false,
                elapsed_ms: total_start.elapsed().as_secs_f64() * 1000.0,
                methods: Vec::new(),
                stages: Vec::new(),
                qa,
                output_path: out_path.to_string_lossy().to_string(),
                output_bytes_b64,
            });
        }

        // Snapshot original document only for page count verification (cheap: just count pages!).
        let orig_page_count = self.count_pages();
        let original_doc_stub = self.doc.clone();

        // Fast structural pipeline (Stages 1–6) WITHOUT re-serializing 7 times!
        let mut run_stage =
            |name: &'static str, f: &mut dyn FnMut(&mut Self)| -> Result<(), String> {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Compression cancelled.".to_string());
                }
                let t = Instant::now();
                f(self);
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                self.report.stage(name, 0, ms);
                log("info", &format!("Stage · {name} ({ms:.0} ms)"));
                Ok(())
            };

        let before_struct = original_len as i64;
        run_stage("Document metadata", &mut |e| {
            cleanup::strip_document_metadata(&mut e.doc, &mut e.report, &e.opts);
        })?;
        run_stage("Content optimization", &mut |e| {
            content::optimize_content(&mut e.doc, &mut e.report, &e.opts);
        })?;
        run_stage("Resource cleanup", &mut |e| {
            cleanup::cleanup_page_resources(&mut e.doc, &mut e.report, &e.opts);
        })?;
        run_stage("Object sweep", &mut |e| {
            cleanup::sweep_unreferenced(&mut e.doc, &mut e.report, &e.opts);
        })?;
        run_stage("Stream dedup", &mut |e| {
            cleanup::dedup_streams(&mut e.doc, &mut e.report, &e.opts);
        })?;
        run_stage("Stream recompress", &mut |e| {
            cleanup::recompress_streams(&mut e.doc, &mut e.report, &e.opts);
        })?;

        // Stage 6a — lossless TrueType/OpenType font optimization (GPOS/GSUB/DSIG strip + space-only fonts)
        {
            if cancel.load(Ordering::Relaxed) {
                return Err("Compression cancelled.".to_string());
            }
            let t_f = Instant::now();
            let fstats =
                fonts::optimize_fonts(&mut self.doc, &mut self.report, &self.opts, false, log);
            if fstats.space_only_dropped > 0 || fstats.cidset_dropped > 0 {
                cleanup::sweep_unreferenced(&mut self.doc, &mut self.report, &self.opts);
            }
            let ms = t_f.elapsed().as_secs_f64() * 1000.0;
            if fstats.bytes_saved > 0 || fstats.cidset_dropped > 0 {
                self.report
                    .stage("Font optimization", fstats.bytes_saved, ms);
                log(
                    "ok",
                    &format!(
                        "Font pass saved {:.1} KB ({} SFNT stripped, {} space-only dropped, {ms:.0} ms)",
                        fstats.bytes_saved as f64 / 1024.0,
                        fstats.tables_stripped_fonts,
                        fstats.space_only_dropped
                    ),
                );
            } else {
                self.report.stage("Font optimization", 0, ms);
            }
        }

        // Serialize ONCE after structural cleanup (preferring PDF 1.5 ObjStm + XRef).
        let t_ser = Instant::now();
        let mut used_objstm = false;
        let use_objstm = self.enabled("object-streams");
        let use_xref_stream = self.enabled("xref-stream");
        let mut bytes = if use_objstm || use_xref_stream {
            if let Some(compact) = writer::write_compact(&self.doc, use_objstm, use_xref_stream) {
                if qa::verify(&compact, &original_doc_stub).ok {
                    used_objstm = use_objstm && use_xref_stream;
                    if use_objstm {
                        self.apply("object-streams", "Compress object streams", 9);
                    }
                    if use_xref_stream {
                        self.apply("xref-stream", "Write xref streams", 9);
                    }
                    compact
                } else {
                    self.save_classic_bytes()
                }
            } else {
                self.save_classic_bytes()
            }
        } else {
            self.save_classic_bytes()
        };
        let struct_saved = before_struct - bytes.len() as i64;
        self.report.stage(
            "Object & XRef streams",
            struct_saved,
            t_ser.elapsed().as_secs_f64() * 1000.0,
        );
        log(
            "info",
            &format!(
                "Structural pass done → {:.1} KB ({}{} KB, {:.0} ms)",
                bytes.len() as f64 / 1024.0,
                if struct_saved >= 0 { "-" } else { "+" },
                (struct_saved.abs() as f64 / 1024.0).round(),
                t_ser.elapsed().as_secs_f64() * 1000.0
            ),
        );

        // Stage 7 — pre-decode images ONCE & run fast cached adaptive ladder
        // Stage 7 — pre-decode images ONCE & run fast cached adaptive ladder
        if (bytes.len() as u64) > target || self.opts.force_optimize {
            // Try stripping aggressive TrueType bytecode hints & bulky ICC profiles before crushing images!
            let t_agg = Instant::now();
            let hf = fonts::optimize_fonts(&mut self.doc, &mut self.report, &self.opts, true, log);
            let icc = cleanup::strip_icc_profiles(&mut self.doc, &mut self.report);
            if hf.bytes_saved > 0 || icc > 0 {
                cleanup::sweep_unreferenced(&mut self.doc, &mut self.report, &self.opts);
                let after = if use_objstm || use_xref_stream {
                    writer::write_compact(&self.doc, use_objstm, use_xref_stream)
                        .unwrap_or_else(|| self.save_classic_bytes())
                } else {
                    self.save_classic_bytes()
                };
                if !after.is_empty()
                    && after.len() < bytes.len()
                    && qa::verify(&after, &original_doc_stub).ok
                {
                    let saved = bytes.len() as i64 - after.len() as i64;
                    bytes = after;
                    self.report.stage(
                        "Font hints & ICC",
                        saved,
                        t_agg.elapsed().as_secs_f64() * 1000.0,
                    );
                    log(
                        "ok",
                        &format!(
                            "Deep font/ICC pass → {:.1} KB (-{:.1} KB)",
                            bytes.len() as f64 / 1024.0,
                            saved as f64 / 1024.0
                        ),
                    );
                }
            }

            // Extreme opt-in only: convert Identity-H CIDFonts to Standard-14 Base fonts.
            // Disabled by default even in Maximum mode because substituting a different
            // font family without matching glyph widths causes overlapping characters.
            let allow_base14 = self
                .opts
                .overrides
                .get("font-remove-embedded-cidfonts")
                .copied()
                .unwrap_or(false);
            if allow_base14 && (bytes.len() as u64) > target {
                let t_b14 = Instant::now();
                let converted =
                    fonts::convert_tounicode_fonts_to_base14(&mut self.doc, &mut self.report, log);
                if converted > 0 {
                    content::optimize_content(&mut self.doc, &mut self.report, &self.opts);
                    cleanup::sweep_unreferenced(&mut self.doc, &mut self.report, &self.opts);
                    let after = if use_objstm || use_xref_stream {
                        writer::write_compact(&self.doc, use_objstm, use_xref_stream)
                            .unwrap_or_else(|| self.save_classic_bytes())
                    } else {
                        self.save_classic_bytes()
                    };
                    if !after.is_empty()
                        && after.len() < bytes.len()
                        && qa::verify(&after, &original_doc_stub).ok
                    {
                        let saved = bytes.len() as i64 - after.len() as i64;
                        bytes = after;
                        self.report.stage(
                            "Standard-14 re-encode",
                            saved,
                            t_b14.elapsed().as_secs_f64() * 1000.0,
                        );
                        log(
                            "ok",
                            &format!(
                                "Standard-14 Base font pass ({converted} fonts) → {:.1} KB (-{:.1} KB)",
                                bytes.len() as f64 / 1024.0,
                                saved as f64 / 1024.0
                            ),
                        );
                    }
                }
            }
        }

        let originals = self.collect_original_images();
        let mut total_images_optimized = 0u32;
        let mut avg_psnr_db = None;
        let mut min_psnr_db = None;

        if !originals.is_empty() && ((bytes.len() as u64) > target || self.opts.force_optimize) {
            if cancel.load(Ordering::Relaxed) {
                return Err("Compression cancelled.".to_string());
            }
            let t_sm = Instant::now();
            let sm_dropped = images::strip_opaque_smasks(&mut self.doc, &mut self.report);
            if sm_dropped > 0 {
                cleanup::sweep_unreferenced(&mut self.doc, &mut self.report, &self.opts);
                log(
                    "ok",
                    &format!(
                        "Dropped {sm_dropped} opaque soft mask(s) ({:.0} ms)",
                        t_sm.elapsed().as_secs_f64() * 1000.0
                    ),
                );
            }

            let rendered_sizes = images::compute_rendered_sizes(&self.doc);
            let t_dec = Instant::now();
            let mut decoded_cache =
                images::decode_all_images(&self.doc, &originals, &self.opts, log);
            log(
                "info",
                &format!(
                    "Cached {} decodable image(s) in {:.0} ms",
                    decoded_cache.len(),
                    t_dec.elapsed().as_secs_f64() * 1000.0
                ),
            );

            if !decoded_cache.is_empty() {
                let profile_start_q = self.opts.profile.start_quality();
                let mut quality = self
                    .opts
                    .jpeg_quality
                    .map(|q| q.clamp(10, 100))
                    .unwrap_or(profile_start_q);
                let mut max_dim = self
                    .opts
                    .max_image_dim
                    .unwrap_or_else(|| self.opts.profile.max_dim());
                let mut target_dpi: f64 = match self.opts.profile {
                    Profile::Visual => 200.0,
                    Profile::Balanced => 150.0,
                    Profile::Maximum => 120.0,
                };

                // Track estimated PDF size using exact stream deltas — ZERO doc.clone() inside the loop!
                let mut est_len: i64 = bytes.len() as i64;
                let mut pass = 0u32;
                let mut stalled = 0u32;
                let mut total_ladder_saved: i64 = 0;

                while est_len as u64 > target && pass < 16 && stalled < 3 {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Compression cancelled.".to_string());
                    }
                    let t = Instant::now();
                    let pstats = images::recompress_cached_pass(
                        &mut self.doc,
                        &mut self.report,
                        &self.opts,
                        quality,
                        max_dim,
                        &mut decoded_cache,
                        &rendered_sizes,
                        target_dpi,
                        pass == 0,
                    );
                    if !pstats.attempted {
                        break;
                    }
                    let saved = -pstats.bytes_delta;
                    est_len += pstats.bytes_delta;
                    total_ladder_saved += saved;
                    let ms = t.elapsed().as_secs_f64() * 1000.0;

                    if saved > 0 {
                        stalled = 0;
                        total_images_optimized = total_images_optimized.max(pstats.changed_count);
                    } else if quality <= 30 && max_dim <= 640 {
                        // Only count as stalled once the ladder has actually explored
                        // lower quality/dimension territory (prevents aborting early on
                        // tight Flate scans where q=90/84/78 JPEGs are larger).
                        stalled += 1;
                    }

                    let stage_label = if pass < 8 {
                        "Image ladder"
                    } else {
                        "Deep ladder"
                    };
                    if pass == 8 {
                        self.apply(
                            "image-ladder-deep",
                            "Deep image ladder (iterative rounds)",
                            7,
                        );
                    }
                    self.report.stage(stage_label, saved, ms);
                    log(
                        "info",
                        &format!(
                            "Pass {} · q={quality} max={max_dim}px dpi={target_dpi:.0} → est. {:.1} KB (-{:.1} KB, {ms:.0} ms)",
                            pass + 1,
                            (est_len.max(0) as f64) / 1024.0,
                            saved.max(0) as f64 / 1024.0
                        ),
                    );

                    pass += 1;
                    // Adaptive step size: jump harder when still far above target!
                    let ratio = est_len as f64 / target as f64;
                    if ratio > 4.0 {
                        quality = quality.saturating_sub(14).max(18);
                        max_dim = (((max_dim as f64) * 0.68).round() as u32).max(320);
                        target_dpi = (target_dpi * 0.72).max(72.0);
                    } else if ratio > 2.0 {
                        quality = quality.saturating_sub(10).max(16);
                        max_dim = (((max_dim as f64) * 0.76).round() as u32).max(240);
                        target_dpi = (target_dpi * 0.80).max(64.0);
                    } else {
                        quality = quality.saturating_sub(6).max(12);
                        max_dim = (((max_dim as f64) * 0.82).round() as u32).max(180);
                        target_dpi = (target_dpi * 0.85).max(54.0);
                    }
                }

                // Compute PSNR ONCE on the final chosen image bytes!
                if total_images_optimized > 0 {
                    let (a, m) = images::compute_final_psnr(&self.doc, &decoded_cache);
                    avg_psnr_db = a;
                    min_psnr_db = m;
                    log(
                        "info",
                        &format!(
                            "Image ladder saved {:.1} KB total across {pass} pass(es) (PSNR: {})",
                            total_ladder_saved as f64 / 1024.0,
                            avg_psnr_db
                                .map(|v| format!("{v:.1} dB"))
                                .unwrap_or_else(|| "—".to_string())
                        ),
                    );

                    // Fast post-image dedup + sweep
                    cleanup::dedup_streams(&mut self.doc, &mut self.report, &self.opts);
                    cleanup::sweep_unreferenced(&mut self.doc, &mut self.report, &self.opts);
                }
            }
        }

        // Stage 8 — final compact PDF 1.5+ serialization (ONLY ONCE after ladder!)
        if cancel.load(Ordering::Relaxed) {
            return Err("Compression cancelled.".to_string());
        }
        let t_final = Instant::now();
        let final_bytes = if use_objstm || use_xref_stream {
            if let Some(compact) = writer::write_compact(&self.doc, use_objstm, use_xref_stream) {
                used_objstm = use_objstm && use_xref_stream;
                if use_objstm {
                    self.apply("object-streams", "Compress object streams", 9);
                }
                if use_xref_stream {
                    self.apply("xref-stream", "Write xref streams", 9);
                }
                compact
            } else {
                self.save_classic_bytes()
            }
        } else {
            self.save_classic_bytes()
        };
        if !final_bytes.is_empty() && final_bytes.len() < bytes.len() {
            bytes = final_bytes;
        }
        log(
            "info",
            &format!(
                "Serialized final PDF ({:.1} KB in {:.0} ms)",
                bytes.len() as f64 / 1024.0,
                t_final.elapsed().as_secs_f64() * 1000.0
            ),
        );

        // Never return a file larger than the original input!
        if bytes.len() as u64 >= original_len && !self.opts.force_optimize {
            bytes = self.original_bytes.clone();
            used_objstm = false;
            log(
                "warn",
                "Compressed output was not smaller — keeping original.",
            );
        }

        // QA verification against original document.
        let qa = qa::verify(&bytes, &original_doc_stub);
        let compressed_size = bytes.len() as u64;
        let _ = std::fs::write(&out_path, &bytes);
        let savings_pct = if original_len > 0 {
            (original_len as f64 - compressed_size as f64) / original_len as f64 * 100.0
        } else {
            0.0
        };
        let elapsed_ms = total_start.elapsed().as_secs_f64() * 1000.0;
        let _ = orig_page_count;

        log(
            if qa.ok { "ok" } else { "warn" },
            &format!(
                "Done! {:.1} KB → {:.1} KB ({:.1}% saved) in {:.0} ms · QA: {}",
                original_len as f64 / 1024.0,
                compressed_size as f64 / 1024.0,
                savings_pct,
                elapsed_ms,
                if qa.ok { "PASSED" } else { "ISSUES" }
            ),
        );

        let output_bytes_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes);

        Ok(CompressResult {
            original_size: original_len,
            compressed_size,
            savings_pct,
            target_bytes: target,
            hit_target: compressed_size <= target,
            already_under_target: false,
            pages: info.pages,
            images: info.images,
            fonts: info.fonts,
            images_optimized: total_images_optimized,
            avg_psnr_db,
            min_psnr_db,
            used_objstm,
            elapsed_ms,
            methods: self.report.applied.clone(),
            stages: self.report.stages.clone(),
            qa,
            output_path: out_path.to_string_lossy().to_string(),
            output_bytes_b64,
        })
    }
}
