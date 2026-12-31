<div align="center">

# GlassPress

**Fast, local, pure-Rust PDF compressor targeting under 100 KB**

Built with **Tauri v2**, **Rust** (`lopdf`, `image`, `flate2`), and a lightweight glass UI with live visual comparison.
100% offline — your PDFs never leave your computer.

[![Release](https://img.shields.io/github/v/release/mathewsjoarnold/glasspress?color=10b981&label=Release)](https://github.com/mathewsjoarnold/glasspress/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-0ea5e9.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20Ubuntu-38bdf8.svg)](https://github.com/mathewsjoarnold/glasspress/releases/latest)

[Download v1.0.0](https://github.com/mathewsjoarnold/glasspress/releases/latest) · [Features](#features) · [Benchmarks](#real-world-benchmarks) · [Build from Source](#build-from-source)

</div>

---

## Screenshots

### Dropzone
![GlassPress Dropzone](docs/screenshots/dropzone.png)

### Active Workspace & Split-Slider Comparison
![GlassPress Workspace with Split Slider comparison](docs/screenshots/workspace.png)

### Live Console, Pipeline Breakdown & QA Checks
![GlassPress Compression Console and Diagnostics](docs/screenshots/diagnostics.png)

*(Screenshots rendered using fictional sample data.)*

---

## Download

Grab the latest installers from [**Releases v1.0.0**](https://github.com/mathewsjoarnold/glasspress/releases/tag/v1.0.0):

| Platform | File | Size |
|---|---|---|
| **Windows (x64)** | `glasspress.exe` | ~13.1 MB |
| **Ubuntu 24.04 (deb)** | `GlassPress_1.0.0_amd64.deb` | ~6.5 MB |
| **Ubuntu / Linux (AppImage)** | `GlassPress_1.0.0_amd64.AppImage` | ~81.1 MB |

### Ubuntu Quick Install

```bash
# Option A: Debian/Ubuntu package (.deb)
sudo apt install ./GlassPress_1.0.0_amd64.deb
glasspress

# Option B: Portable AppImage
chmod +x ./GlassPress_1.0.0_amd64.AppImage
./GlassPress_1.0.0_amd64.AppImage
```

---

## Features

- **One-click target presets**: `50 KB`, `100 KB`, `200 KB`, `500 KB`, `1 MB`, or any custom KB limit.
- **98-method, 9-stage pure-Rust PDF engine** (no Ghostscript or cloud upload required):
  1. **Metadata & structure pruning**: strips `/Info`, XMP metadata, linearization hints, vendor keys, and dead structures while preserving visible form widgets & annotations.
  2. **Content stream optimization**: signed-number safe tokenizer, duplicate operator removal, single-element array merging, and compact numeric formatting.
  3. **Unused resource cleanup & object sweep**: removes unreferenced fonts, XObjects, color spaces, patterns, and orphaned objects.
  4. **Stream deduplication & recompression**: merges identical streams, converts `LZWDecode` → `FlateDecode`, and re-deflates streams at max compression.
  5. **Smart image engine**: CTM-aware rendered DPI capping, achromatic RGB → grayscale scan detection, PNG/TIFF predictor undo, opaque `/SMask` drop, micro-JPEG header stripping, and adaptive JPEG quality ladder.
  6. **Font optimization**: recursive `FontFile2` dead SFNT table stripping (`GPOS`/`GSUB`/`GDEF`/`DSIG`/hinting tables) and GID-preserving `glyf`/`loca`/`hmtx` subsetting for `Identity-H` TrueType fonts. Standard-14 font substitution is opt-in only so text metrics stay accurate by default.
  7. **PDF 1.5+ compact writer**: packs indirect objects into `/Type /ObjStm` + Flate `/Type /XRef` streams with minimal field widths and contiguous renumbering.
- **Broken PDF auto-repair**: rebuilds damaged `startxref` offsets and malformed object tables automatically (including PDFs with trailing garbage bytes).
- **Optional under-target raster fallback**: when a dense multi-page document cannot fit under the target KB without sacrificing vector data, `Force under target (lower DPI)` (or the `Guarantee under target` toggle) uses integral-image adaptive 1-bit Flate encoding with PNG `Up` predictor and binary-search scale fitting right up to your KB limit.
- **Live visual verification**: interactive **Split Slider** and **Side-by-Side** comparison, page navigation, zoom, pixel-level fidelity meter (PSNR), QA verification checks, pipeline breakdown bars, searchable method overrides, and live **Compression Console** (`Ctrl+L`) with instant Cancel.

---

## Real-World Benchmarks

Measured locally with GlassPress v1.0.0 release build (anonymized documents):

| Document Type | Original | Compressed | Reduction | Visual Fidelity | Time | Status |
|---|---|---|---|---|---|---|
| Text-heavy PDF | 156.6 KB | **21.4 KB** | -86.3% | Lossless | 24 ms | PASS |
| Term sheet PDF | 155.6 KB | **75.9 KB** | -51.2% | Lossless | 37 ms | PASS |
| Scanned / form PDF | 345.8 KB | **78.6 KB** | -77.3% | 53.0 dB | 247 ms | PASS |
| Signed consent form | 282.2 KB | **88.1 KB** | -68.8% | Lossless | 48 ms | PASS |
| High-res certificate scan *(auto-repaired)* | 6.93 MB | **91.6 KB** | -98.7% | 32.6 dB | 570 ms | PASS |
| 18-page illustrated form (280 images, 11 fonts) | 3.23 MB | **255.6 KB** | -92.3% | 90.7 dB | 1.9 s | PASS |

> **Note on lossless vs. raster fallback:** GlassPress preserves selectable text and font metrics by default (`Visual` / `Balanced` / `Maximum` profiles). For very large multi-page documents where lossless/hybrid optimization cannot reach 100 KB, the opt-in **Force under target (lower DPI)** mode trades text selectability to meet strict portal upload limits.

---

## Build from Source

### Prerequisites
- [Rust](https://rustup.rs/) (stable)
- Node.js + Tauri CLI v2 (`cargo install tauri-cli --version "^2"`)
- On Ubuntu/Debian, install WebKitGTK & GTK build deps (see [`.github/workflows/build-ubuntu.yml`](.github/workflows/build-ubuntu.yml) or run `./build-ubuntu.sh`).

### Run tests & build

```bash
# Run engine unit tests
cd src-tauri
cargo test --lib

# Build desktop app / installers
cargo tauri build
```

On Ubuntu, you can also run the included helper script:

```bash
chmod +x build-ubuntu.sh
./build-ubuntu.sh
```

---

## Tech Stack

- **Shell**: Tauri v2
- **Engine**: Pure Rust (`lopdf 0.34`, `image 0.25`, `flate2 1`, `serde`)
- **Frontend**: Vanilla HTML / CSS / JavaScript with PDF.js live preview

---

## Author & License

Created by **Mathews Jo Arnold** ([@mathewsjoarnold](https://github.com/mathewsjoarnold)).
Licensed under the [MIT License](LICENSE).
