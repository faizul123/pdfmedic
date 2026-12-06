//! Where the PDFium library and the OCR models live, independent of the current directory.
//!
//! Search order for each resource: explicit flag / environment variable, then
//! `./libs/pdfium/lib` and `./models` (a source checkout), then the per-user data directory
//! (`$PDFMEDIC_HOME`, else `$XDG_DATA_HOME/pdfmedic`, else `~/.local/share/pdfmedic`), then
//! `<exe dir>/../share/pdfmedic`, then `/usr/local/share/pdfmedic` and `/usr/share/pdfmedic`.

use std::path::{Path, PathBuf};

const PDFIUM_LIB: &str = "libpdfium.so";
/// A file every OCR model directory has.
const MODEL_MARKER: &str = "pp-ocrv5_mobile_det.onnx";
pub const LAYOUT_MODEL: &str = "pp-doclayoutv3.onnx";

/// Roots that may hold `pdfium/lib/` and `models/` (installed layout).
pub fn data_roots() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(h) = std::env::var_os("PDFMEDIC_HOME") {
        v.push(PathBuf::from(h));
    }
    if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
        v.push(PathBuf::from(x).join("pdfmedic"));
    } else if let Some(h) = std::env::var_os("HOME") {
        v.push(PathBuf::from(h).join(".local/share/pdfmedic"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent().and_then(|p| p.parent()) {
            v.push(d.join("share/pdfmedic"));
        }
    }
    v.push("/usr/local/share/pdfmedic".into());
    v.push("/usr/share/pdfmedic".into());
    v
}

/// Where a resource was resolved from, for `doctor` and error messages.
#[derive(Debug, Clone)]
pub struct Found {
    pub path: PathBuf,
    /// `flag/env`, `checkout`, or the data root it came from.
    pub source: String,
    pub exists: bool,
}

fn resolve(explicit: Option<&Path>, marker: &str, checkout: &str, installed: &str) -> Found {
    if let Some(p) = explicit {
        return Found { path: p.to_path_buf(), source: "flag/env".into(), exists: p.join(marker).exists() };
    }
    let local = PathBuf::from(checkout);
    if local.join(marker).exists() {
        return Found { path: local, source: "checkout (./)".into(), exists: true };
    }
    for root in data_roots() {
        let p = root.join(installed);
        if p.join(marker).exists() {
            return Found { path: p, source: format!("data dir {}", root.display()), exists: true };
        }
    }
    Found { path: local, source: "not found".into(), exists: false }
}

pub fn pdfium_dir(explicit: Option<&Path>) -> Found {
    resolve(explicit, PDFIUM_LIB, "libs/pdfium/lib", "pdfium/lib")
}

pub fn models_dir(explicit: Option<&Path>) -> Found {
    resolve(explicit, MODEL_MARKER, "models", "models")
}

/// Every place searched, for "not found" messages.
pub fn searched(installed: &str, checkout: &str) -> Vec<String> {
    std::iter::once(format!("./{checkout}"))
        .chain(data_roots().into_iter().map(|r| r.join(installed).display().to_string()))
        .collect()
}
