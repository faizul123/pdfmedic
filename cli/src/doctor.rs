//! `pdfmedic doctor`: is everything the pipeline needs available on this machine?

use crate::paths;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Instant;

const MODEL_FILES: &[(&str, &str)] = &[
    ("pp-ocrv5_mobile_det.onnx", "text detection (required for OCR)"),
    ("pp-ocrv5_mobile_rec.onnx", "general recognizer (required for OCR)"),
    ("ppocrv5_dict.txt", "general dictionary (required for OCR)"),
    ("arabic_pp-ocrv5_mobile_rec.onnx", "Arabic recognizer (optional)"),
    ("ppocrv5_arabic_dict.txt", "Arabic dictionary (optional)"),
];

pub struct Report {
    pub json: Value,
    /// PDFium (the default backend) is usable.
    pub pdfium_ok: bool,
    pub lines: Vec<String>,
}

pub fn run(
    pdfium: Option<&Path>,
    models: Option<&Path>,
    vl_url: Option<&str>,
    (vl_key, vl_basic): (Option<String>, Option<String>),
    version: &str,
) -> Report {
    let mut lines = vec![format!("pdfmedic {version}")];
    let mut line = |ok: &str, name: &str, detail: String| lines.push(format!("{ok:<8}{name:<16}{detail}"));

    // PDFium
    let p = paths::pdfium_dir(pdfium);
    let pdfium_ok = p.exists && backend_pdfium::PdfiumBackend::from_dir(&p.path).is_ok();
    let pdfium_json = json!({"ok": pdfium_ok, "path": p.path, "source": p.source});
    if pdfium_ok {
        line("ok", "pdfium", format!("{} ({})", p.path.display(), p.source));
    } else {
        line(
            "MISSING",
            "pdfium",
            format!(
                "libpdfium.so not found or not loadable; searched {}. Get it from \
                 github.com/bblanchon/pdfium-binaries or use --backend lopdf",
                paths::searched("pdfium/lib", "libs/pdfium/lib").join(", ")
            ),
        );
    }

    // OCR models
    let m = paths::models_dir(models);
    let files: Vec<Value> = MODEL_FILES
        .iter()
        .map(|(f, what)| json!({"file": f, "present": m.path.join(f).exists(), "role": what}))
        .collect();
    let ocr_ok = MODEL_FILES[..3].iter().all(|(f, _)| m.path.join(f).exists());
    if ocr_ok {
        line("ok", "ocr models", format!("{} ({})", m.path.display(), m.source));
    } else {
        line(
            "missing",
            "ocr models",
            format!("run scripts/fetch_models.sh; searched {}", paths::searched("models", "models").join(", ")),
        );
    }
    let layout = m.path.join(paths::LAYOUT_MODEL);
    let layout_ok = layout.exists();
    line(
        if layout_ok { "ok" } else { "missing" },
        "layout model",
        if layout_ok {
            layout.display().to_string()
        } else {
            format!("{} (needed for vl-layout; WITH_LAYOUT=1 scripts/fetch_models.sh)", layout.display())
        },
    );

    // GPU server
    let server = match vl_url {
        None => {
            line("skipped", "gpu server", "no --vl-url / PADDLE_VL_URL".into());
            json!({"checked": false})
        }
        Some(url) => {
            let mut cfg = ocr_vl::VlConfig::new(url);
            cfg.api_key = vl_key;
            cfg.basic_auth = vl_basic;
            cfg.timeout = std::time::Duration::from_secs(15);
            let t = Instant::now();
            match ocr_vl::VlClient::new(cfg) {
                Ok(c) => {
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    line("ok", "gpu server", format!("{url} model `{}` ({ms:.0} ms)", c.model()));
                    json!({"checked": true, "ok": true, "url": url, "model": c.model(), "latency_ms": ms})
                }
                Err(e) => {
                    line("FAILED", "gpu server", format!("{url}: {e}"));
                    json!({"checked": true, "ok": false, "url": url, "error": e.to_string()})
                }
            }
        }
    };

    line("info", "backends", format!("pdfium, lopdf{}", if cfg!(feature = "mupdf") { ", mupdf" } else { " (mupdf not compiled in)" }));
    let json = json!({
        "version": version,
        "pdfium": pdfium_json,
        "ocr_models": {"ok": ocr_ok, "path": m.path, "source": m.source, "files": files},
        "layout_model": {"ok": layout_ok, "path": layout},
        "gpu_server": server,
        "backends": {"pdfium": true, "lopdf": true, "mupdf": cfg!(feature = "mupdf")},
        "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
    });
    Report { json, pdfium_ok, lines }
}
