//! UI integration harness: JSON output mirroring the Tauri commands.
//!
//! Usage:
//!   cargo run --example uiharness -- info <path>
//!   cargo run --example uiharness -- compress <path>
//!   cargo run --example uiharness -- methods

use base64::Engine as _;
use glasspress_lib::engine::{CompressOptions, Engine};
use serde::Serialize;

#[derive(Serialize)]
struct Opened {
    path: String,
    name: String,
    info: glasspress_lib::engine::PdfInfo,
    input_base64: String,
}

fn load(bytes: &[u8]) -> Result<lopdf::Document, String> {
    match lopdf::Document::load_mem(bytes) {
        Ok(d) => Ok(d),
        Err(_) => {
            let tmp = std::env::temp_dir().join("glasspress_uiharness_load.pdf");
            std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
            let res = lopdf::Document::load(&tmp).map_err(|e| format!("load error: {e}"));
            let _ = std::fs::remove_file(&tmp);
            res
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_else(|| "info".to_string());
    let path = args.next();
    match cmd.as_str() {
        "methods" => {
            let methods = glasspress_lib::engine::method_catalogue();
            println!("{}", serde_json::to_string(&methods).unwrap());
        }
        "info" => {
            let path = path.unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let doc = load(&bytes).unwrap();
            let mut info = Engine::new(doc, bytes.clone(), CompressOptions::default()).info();
            let name = std::path::Path::new(&path)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "document.pdf".to_string());
            info.path = path.clone();
            let opened = Opened {
                path,
                name,
                info,
                input_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
            };
            println!("{}", serde_json::to_string(&opened).unwrap());
        }
        "compress" => {
            let path = path.unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let doc = load(&bytes).unwrap();
            let mut engine = Engine::new(doc, bytes, CompressOptions::default());
            let result = engine.run().unwrap();
            println!("{}", serde_json::to_string(&result).unwrap());
        }
        other => eprintln!("unknown command: {other}"),
    }
}