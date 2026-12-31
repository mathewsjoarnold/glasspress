//! Test harness: compress a PDF given on the command line (with repair + live log).
//!
//! Usage: cargo run --release --example compress -- <input.pdf>

use base64::Engine as _;
use glasspress_lib::engine::{repair, CompressOptions, Engine};
use std::sync::atomic::AtomicBool;

fn load(bytes: &[u8]) -> Result<lopdf::Document, String> {
    match lopdf::Document::load_mem(bytes) {
        Ok(d) => Ok(d),
        Err(e) => {
            if let Some(repaired) = repair::repair_bytes(bytes) {
                if let Ok(d) = lopdf::Document::load_mem(&repaired) {
                    println!("(repaired broken xref)");
                    return Ok(d);
                }
            }
            Err(format!("load error: {e}"))
        }
    }
}

fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "sample.pdf".to_string());
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            println!("READ ERROR: {e}");
            return;
        }
    };
    println!("input: {} bytes", bytes.len());
    let doc = match load(&bytes) {
        Ok(d) => d,
        Err(e) => {
            println!("LOAD ERROR: {e}");
            return;
        }
    };
    let mut opts = CompressOptions::default();
    if let Some(prof) = std::env::args().nth(2) {
        opts.profile = match prof.as_str() {
            "maximum" => glasspress_lib::engine::Profile::Maximum,
            "balanced" => glasspress_lib::engine::Profile::Balanced,
            _ => glasspress_lib::engine::Profile::Visual,
        };
    }
    let mut engine = Engine::new(doc, bytes, opts);
    let cancel = AtomicBool::new(false);
    let mut log = |lvl: &str, msg: &str| {
        println!("[{lvl}] {msg}");
    };
    match engine.run_with_progress(&mut log, &cancel) {
        Ok(r) => {
            println!(
                "OK original={} compressed={} pct={:.1} target_bytes={} hit={} psnr={:?} ms={:.0}",
                r.original_size,
                r.compressed_size,
                r.savings_pct,
                r.target_bytes,
                r.hit_target,
                r.avg_psnr_db,
                r.elapsed_ms
            );
            println!("qa ok: {}", r.qa.ok);
            for c in &r.qa.checks {
                if !c.ok {
                    println!("  QA FAIL: {} — {}", c.name, c.detail);
                }
            }
            if let Ok(out) = base64::engine::general_purpose::STANDARD.decode(&r.output_bytes_b64) {
                let outp = std::env::temp_dir().join("glasspress_harness_out.pdf");
                let _ = std::fs::write(&outp, &out);
                println!("wrote {}", outp.display());
            }
        }
        Err(e) => println!("RUN ERROR: {e}"),
    }
}
