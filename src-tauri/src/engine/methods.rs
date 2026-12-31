//! GlassPress method registry — the full catalogue of size-reduction methods
//! applied by the engine. Each method has an id, name, description, stage and
//! default-enabled flag. The UI renders this list and highlights the methods
//! that were actually applied to the current document.

#[derive(Clone, Debug)]
pub struct Method {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub stage: u8,
    pub default: bool,
}

#[derive(Clone, Debug)]
pub struct MethodRegistry {
    pub methods: Vec<Method>,
}

impl MethodRegistry {
    pub fn default_of(&self, id: &str) -> bool {
        self.methods
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.default)
            .unwrap_or(true)
    }
    pub fn all(&self) -> &[Method] {
        &self.methods
    }
}

macro_rules! methods {
    ($($id:expr, $name:expr, $desc:expr, $stage:expr, $default:expr),+) => {
        MethodRegistry {
            methods: vec![
                $( Method { id: $id, name: $name, description: $desc, stage: $stage, default: $default } ),+
            ],
        }
    };
}

impl Default for MethodRegistry {
    fn default() -> Self {
        methods![
            // ── Stage 1 · Document metadata & structure ─────────────────────
            "strip-info-dict", "Strip /Info dictionary", "Removes the document information dictionary (Title, Author, Producer, Creator, dates).", 1, true,
"strip-xmp-metadata", "Strip XMP metadata", "Removes the XMP metadata stream and its catalog reference.", 1, true,
"strip-doc-id", "Strip trailer /ID pair", "Removes the file identifier pair used by editors for change tracking.", 1, true,
"strip-page-labels", "Strip /PageLabels", "Removes the page label tree.", 1, true,
"strip-struct-tree", "Strip /StructTreeRoot", "Removes the tagged-PDF structure tree.", 1, true,
"strip-mark-info", "Strip /MarkInfo", "Removes the mark information dictionary.", 1, true,
"strip-lang", "Strip /Lang", "Removes the document language declaration.", 1, true,
"strip-viewer-prefs", "Strip /ViewerPreferences", "Removes viewer preference dictionary.", 1, true,
"strip-collection", "Strip /Collection", "Removes PDF portfolio collection data.", 1, true,
"strip-acroform", "Strip /AcroForm", "Removes the interactive form dictionary; widget annotations stay visible.", 1, true,
"strip-javascript", "Strip embedded JavaScript", "Removes catalog and annotation-level JavaScript actions.", 1, true,
"strip-embedded-files", "Strip /EmbeddedFiles", "Removes file attachment specifications.", 1, true,
"strip-annotations", "Strip non-link annotations", "Removes sticky notes, popups and other non-link annotations.", 1, true,
"strip-thumbnails", "Strip page /Thumb references", "Removes per-page thumbnail references and document thumbnails.", 1, true,
"strip-optional-content", "Strip optional content (OCG)", "Removes optional content group dictionaries and usage.", 1, false,
"strip-3d", "Strip 3D data", "Removes 3D annotation data and 3D stream references.", 1, true,
"strip-encryption", "Strip /Encrypt", "Decrypts the document and removes the encryption dictionary.", 1, true,
"strip-linearization", "Strip linearization dictionary", "Removes the /Linearized hint dictionary.", 1, true,
"strip-producer-creator", "Strip Producer / Creator strings", "Removes application identification strings from metadata.", 1, true,
"strip-dates", "Strip creation / modification dates", "Removes date strings from metadata.", 1, true,
"strip-title-author", "Strip Title / Author metadata", "Removes document title and author strings.", 1, true,
"strip-editor-tags", "Strip editor DSI / XMP tags", "Removes editor-specific DSI packets and XMP doc tags.", 1, true,
            
            // ── Stage 2 · Content stream optimization ───────────────────────
            "content-remove-duplicate-ops", "Remove duplicate operators", "Removes consecutive identical operators in content streams.", 2, true,
"content-remove-unbalanced-Q", "Remove unbalanced Q operators", "Removes Q restores that have no matching q save.", 2, true,
"content-remove-empty-marked-content", "Remove empty marked-content blocks", "Removes BMC/BDC blocks with no content.", 2, true,
"content-minify", "Minify content tokens", "Re-encodes content streams with minimal whitespace.", 2, true,
"content-remove-empty-streams", "Remove empty content streams", "Drops content stream references that produce no operations.", 2, true,
"content-remove-redundant-tf", "Remove redundant Tf operators", "Removes repeated font selections with identical arguments.", 2, true,
"content-remove-redundant-gs", "Remove redundant gs operators", "Removes repeated graphics-state selections.", 2, true,
"content-remove-trailing-ops", "Remove trailing no-op operators", "Removes operators at stream end with no effect.", 2, true,
"content-normalize-numbers", "Normalize numeric tokens", "Normalizes numeric arguments to compact form.", 2, true,
"content-merge-contents", "Merge page content streams", "Merges multiple page content streams into one.", 2, true,
            
            // ── Stage 3 · Resource cleanup ──────────────────────────────────
            "cleanup-unused-fonts", "Remove unused font resources", "Removes font resources not referenced by page content.", 3, true,
"cleanup-unused-xobjects", "Remove unused XObject resources", "Removes XObject resources not referenced by page content.", 3, true,
"cleanup-unused-colorspaces", "Remove unused color spaces", "Removes color space resources not referenced by content.", 3, true,
"cleanup-unused-patterns", "Remove unused patterns", "Removes pattern resources not referenced by content.", 3, true,
"cleanup-unused-shadings", "Remove unused shadings", "Removes shading resources not referenced by content.", 3, true,
"cleanup-unused-extgstates", "Remove unused ExtGState", "Removes ExtGState resources not referenced by content.", 3, true,
"cleanup-unused-properties", "Remove unused Properties", "Removes marked-content properties not referenced by content.", 3, true,
"cleanup-empty-resources", "Remove empty resource dictionaries", "Removes /Resources dictionaries left empty after cleanup.", 3, true,
"cleanup-unused-cmaps", "Remove unused CMaps", "Removes CID CMap resources not referenced by content.", 3, true,
"cleanup-unused-named-dests", "Remove unused named destinations", "Removes named destination entries never referenced.", 3, true,
"cleanup-unused-type3", "Remove unused Type3 fonts", "Removes Type3 font resources not referenced by content.", 3, true,
"cleanup-empty-dict-values", "Remove empty dictionary values", "Removes dictionary entries with empty values left behind.", 3, true,
"cleanup-unused-form-xobjects", "Remove unused Form XObjects", "Removes Form XObject resources not referenced by content.", 3, true,
"cleanup-unused-image-xobjects", "Remove unused Image XObjects", "Removes Image XObject resources not referenced by content.", 3, true,
            
            // ── Stage 4 · Object sweep ──────────────────────────────────────
            "sweep-unreferenced", "Remove unreachable objects", "Graph sweep from the catalog; removes orphaned objects.", 4, true,
"sweep-orphan-fonts", "Remove orphaned embedded fonts", "Removes font programs orphaned by resource cleanup.", 4, true,
"sweep-orphan-xobjects", "Remove orphaned XObjects", "Removes XObject streams orphaned by resource cleanup.", 4, true,
"sweep-orphan-annotations", "Remove orphaned annotations", "Removes annotation dictionaries no longer referenced.", 4, true,
"sweep-orphan-streams", "Remove orphaned streams", "Removes any stream object with no incoming references.", 4, true,
"sweep-orphan-cmaps", "Remove orphaned CMaps", "Removes CMap streams orphaned by cleanup.", 4, true,
"sweep-orphan-colorspaces", "Remove orphaned color spaces", "Removes color space objects orphaned by cleanup.", 4, true,
"sweep-orphan-structures", "Remove orphaned structures", "Removes structure objects orphaned by metadata strip.", 4, true,
            
            // ── Stage 5 · Deduplication ─────────────────────────────────────
            "dedup-streams", "Deduplicate identical streams", "Shares one object between streams with identical content.", 5, true,
"dedup-content-streams", "Deduplicate content streams", "Shares identical page content streams between pages.", 5, true,
"dedup-font-programs", "Deduplicate font programs", "Shares identical embedded font programs.", 5, true,
"dedup-xobjects", "Deduplicate XObjects", "Shares identical XObject streams.", 5, true,
            
            // ── Stage 6 · Stream recompression ──────────────────────────────
            "recompress-flate", "Recompress Flate streams", "Re-deflates FlateDecode streams at maximum level.", 6, true,
"recompress-content-streams", "Recompress content streams", "Re-deflates content streams at maximum level.", 6, true,
"normalize-stream-filters", "Normalize stream filters", "Normalizes raw streams to FlateDecode.", 6, true,
"stream-filter-merge", "Merge stream filters", "Collapses multi-filter chains into a single filter.", 6, true,
"stream-length-fix", "Fix /Length values", "Rewrites /Length to match actual stream data.", 6, true,
            
            // ── Stage 7 · Image recompression ───────────────────────────────
            "image-recompress-jpeg", "Re-encode JPEG images", "Decodes and re-encodes DCTDecode images on a quality ladder.", 7, true,
"image-downsample", "Downsample oversized images", "Caps image dimensions with a high-quality filter.", 7, true,
"image-cmyk-to-rgb", "Convert CMYK images to RGB", "Converts CMYK image data to RGB for smaller encoding.", 7, true,
"image-16bit-to-8bit", "Convert 16-bit images to 8-bit", "Reduces 16-bit samples to 8-bit.", 7, true,
"image-raw-to-jpeg", "Convert raw images to JPEG", "Converts raw FlateDecode images to DCTDecode JPEG.", 7, true,
"image-jpx-to-jpeg", "Convert JPEG2000 to JPEG", "Converts JPXDecode images to DCTDecode JPEG.", 7, true,
"image-softmask-strip", "Strip soft masks", "Removes /SMask references from images.", 7, false,
"image-mask-strip", "Strip stencil masks", "Removes stencil mask references from images.", 7, false,
"image-alpha-strip", "Strip alpha channels", "Removes alpha channels from image data.", 7, false,
"image-indexed-passthrough", "Keep indexed images", "Leaves indexed-color images untouched.", 7, true,
"image-dpi-cap", "Cap image DPI", "Limits effective DPI based on page dimensions.", 7, true,
"image-jpeg-requantize", "Requantize JPEG tables", "Rebuilds quantization tables from decoded samples.", 7, true,
"image-smart-quality", "Per-image quality selection", "Picks quality per image based on content complexity.", 7, true,
            
            // ── Stage 8 · Fonts ─────────────────────────────────────────────
            "font-remove-hints", "Clear hinting flags", "Clears F2/F3 hinting flags in TrueType head tables.", 8, true,
"font-subset-ttf", "Subset TrueType fonts", "Keeps only glyphs referenced by document text.", 8, true,
"font-remove-embedded-unused", "Remove unused embedded fonts", "Removes embedded font programs of unused fonts.", 8, true,
"font-remove-cidset", "Remove /CIDSet", "Removes CID set dictionaries.", 8, true,
"font-remove-cidtogidmap", "Remove /CIDToGIDMap", "Removes CIDToGIDMap streams.", 8, true,
"font-remove-embedded-cidfonts", "Remove embedded CIDFonts", "Removes embedded CID font resources.", 8, true,
"font-remove-remote-fonts", "Remove remote font references", "Removes /FontFile references to remote fonts.", 8, true,
"font-remove-glyph-hints", "Remove glyph hints", "Strips glyph-level hinting instructions.", 8, true,
            
            // ── Stage 9 · Structure & layout ────────────────────────────────
            "xref-stream", "Write xref streams", "Writes cross-reference streams instead of tables.", 9, true,
"object-streams", "Compress object streams", "Packs objects into compressed object streams.", 9, true,
"xref-prediction", "XRef stream prediction", "Predicts xref stream structure for compact output.", 9, true,
"objstm-recompress", "Recompress object streams", "Re-deflates object stream data.", 9, true,
"remove-duplicate-page-resources", "Remove duplicate page resources", "Shares identical page resource dictionaries.", 9, true,
"remove-redundant-page-content", "Remove redundant page content", "Removes duplicated content between pages.", 9, true,
"remove-uncalled-operators", "Remove uncalled operators", "Removes operators never executed in content.", 9, true,
"remove-redundant-color-functions", "Remove redundant color functions", "Removes duplicate color function objects.", 9, true,
"remove-redundant-extgstate", "Remove redundant ExtGState objects", "Removes duplicate ExtGState objects.", 9, true,
"remove-redundant-shadings", "Remove redundant shadings", "Removes duplicate shading objects.", 9, true,
"remove-redundant-patterns", "Remove redundant patterns", "Removes duplicate pattern objects.", 9, true,
"remove-redundant-structures", "Remove redundant structures", "Removes duplicate structure objects.", 9, true,
"remove-redundant-cmaps", "Remove redundant CMaps", "Removes duplicate CMap streams.", 9, true,
"remove-redundant-metadata", "Remove redundant metadata", "Removes duplicate metadata streams.", 9, true
        ]
    }
}
