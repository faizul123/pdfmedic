//! `pdfmedic`: command-line entry point. Argument definitions are in `args`, exit codes in `exit`,
//! machine description in `describe`, environment checks in `doctor`, file lookup in `paths`.

mod args;
mod bench;
mod describe;
mod doctor;
mod exit;
mod paths;

use anyhow::Context;
use args::{Cli, Cmd, MessageFormat, VERSION};
use backend_pdfium::PdfiumBackend;
use clap::{CommandFactory, Parser};
use exit::{tag, CliError, ExitKind};
use export::MarkdownOptions;
use pipeline_core::{PdfBackend, Pipeline};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

type CliResult<T> = Result<T, CliError>;

/// Backends compiled into this binary.
pub const BACKENDS: &[&str] = &["pdfium", "lopdf", "mupdf"];

/// Construct a backend by name: `pdfium`, `lopdf` (lopdf + hayro, pure Rust) or `mupdf`.
pub fn make_backend(name: &str, pdfium_dir: &Path) -> anyhow::Result<Box<dyn PdfBackend>> {
    Ok(match name {
        "pdfium" => Box::new(
            PdfiumBackend::from_dir(pdfium_dir)
                .with_context(|| format!("loading PDFium from {}", pdfium_dir.display()))?,
        ),
        "lopdf" => Box::new(backend_lopdf::LopdfBackend),
        #[cfg(feature = "mupdf")]
        "mupdf" => Box::new(backend_mupdf::MupdfBackend),
        #[cfg(not(feature = "mupdf"))]
        "mupdf" => anyhow::bail!("this binary was built without MuPDF (cargo build --release --features mupdf)"),
        other => anyhow::bail!("unknown backend `{other}` (use one of {})", BACKENDS.join(", ")),
    })
}

/// The standard pipeline (no OCR): metadata, profile, [pixels], render, blank, quality, orient, extract.
pub fn build_pipeline(dpi: f32, max_dim: u32, save_dir: Option<PathBuf>, pixels: bool) -> Pipeline {
    let mut pipeline = Pipeline::new().with(stage_metadata::MetadataStage).with(stage_profile::ProfileStage::default());
    if pixels {
        pipeline = pipeline.with(stage_pixels::PixelPassStage::default());
    }
    pipeline
        .with(stage_render::RenderStage { dpi, max_dim, save_dir: save_dir.clone() })
        .with(stage_blank::BlankStage::default())
        .with(stage_quality::QualityStage::default())
        .with(stage_orient::OrientStage::default())
        .with(stage_extract::ExtractStage { save_dir, ..Default::default() })
}

/// Where human text goes: stdout normally, stderr in `--message-format json` (stdout is then
/// reserved for the single result object). `--quiet` drops it.
struct Out {
    json: bool,
    quiet: bool,
}

impl Out {
    fn say(&self, s: impl AsRef<str>) {
        if self.quiet {
            return;
        }
        if self.json {
            eprintln!("{}", s.as_ref());
        } else {
            println!("{}", s.as_ref());
        }
    }
}

fn parse_range(spec: &str, total: usize) -> anyhow::Result<std::ops::Range<usize>> {
    let (a, b) = match spec.split_once('-') {
        Some((a, b)) => (a.trim().parse::<usize>()?, b.trim().parse::<usize>()?),
        None => {
            let n = spec.trim().parse::<usize>()?;
            (n, n)
        }
    };
    anyhow::ensure!(a >= 1 && a <= b && a <= total, "page range {spec} is outside 1-{total}");
    Ok(a - 1..b.min(total))
}

/// The input must exist and look like a PDF (`%PDF-` within the first KiB).
fn check_input(pdf: &Path) -> CliResult<()> {
    use std::io::Read;
    let bad = |m: String| CliError::new(ExitKind::Input, anyhow::anyhow!(m));
    let meta = std::fs::metadata(pdf).map_err(|e| bad(format!("{}: {e}", pdf.display())))?;
    if !meta.is_file() {
        return Err(bad(format!("{}: not a file", pdf.display())));
    }
    let mut head = vec![0u8; 1024];
    let n = std::fs::File::open(pdf)
        .and_then(|mut f| f.read(&mut head))
        .map_err(|e| bad(format!("{}: {e}", pdf.display())))?;
    if !head[..n].windows(5).any(|w| w == b"%PDF-") {
        return Err(bad(format!("{}: not a PDF (no %PDF- header)", pdf.display())));
    }
    Ok(())
}

/// Backend construction failures are environment problems (library missing / not compiled in).
fn backend_for(name: &str, pdfium: Option<&Path>) -> CliResult<Box<dyn PdfBackend>> {
    let found = paths::pdfium_dir(pdfium);
    make_backend(name, &found.path).map_err(|e| {
        CliError::new(ExitKind::Environment, anyhow::anyhow!("{e:#} (run `pdfmedic doctor` to see what is missing)"))
    })
}

/// A pipeline failure on a readable PDF is usually a damaged or encrypted file.
fn classify_pipeline(e: pipeline_core::Error) -> CliError {
    let m = e.to_string().to_lowercase();
    let kind = if matches!(e, pipeline_core::Error::Io(_))
        || ["password", "encrypt", "format error", "xref", "trailer", "damaged", "corrupt", "open"]
            .iter()
            .any(|k| m.contains(k))
    {
        ExitKind::Input
    } else {
        ExitKind::Failure
    };
    CliError::new(kind, e)
}

#[allow(clippy::too_many_lines)]
fn execute(cli: Cli, out: &Out) -> CliResult<Option<Value>> {
    match cli.cmd {
        Cmd::Describe => {
            let v = describe::describe(&Cli::command());
            println!("{}", serde_json::to_string_pretty(&v).map_err(anyhow::Error::from)?);
            Ok(None)
        }
        Cmd::Completions { shell } => {
            print!("{}", describe::completions(&mut Cli::command(), shell));
            Ok(None)
        }
        Cmd::Man { command } => {
            use std::io::Write;
            let bytes = describe::man(Cli::command(), command.as_deref())
                .map_err(|e| CliError::new(ExitKind::Usage, anyhow::anyhow!(e)))?;
            std::io::stdout().write_all(&bytes).map_err(anyhow::Error::from)?;
            Ok(None)
        }
        Cmd::Doctor { pdfium_dir, models_dir, vl_url, vl_api_key, vl_basic_auth } => {
            let r = doctor::run(
                pdfium_dir.as_deref(),
                models_dir.as_deref(),
                vl_url.as_deref(),
                (vl_api_key, vl_basic_auth),
                VERSION,
            );
            if !out.json {
                for l in &r.lines {
                    println!("{l}");
                }
            }
            if !r.pdfium_ok {
                // Still report everything before failing.
                if out.json {
                    println!("{}", json!({"ok": false, "command": "doctor", "report": r.json}));
                }
                std::process::exit(ExitKind::Environment.code());
            }
            Ok(Some(json!({"ok": true, "command": "doctor", "report": r.json})))
        }
        Cmd::Profile { pdf, pdfium_dir, backend, pages, json_file: json, verbose, pixels, px_dpi } => {
            check_input(&pdf)?;
            let wall = std::time::Instant::now();
            let backend = backend_for(&backend, pdfium_dir.as_deref())?;
            let doc = backend.open(&pdf).map_err(tag(ExitKind::Input))?;
            let total = doc.page_count();
            let range = match &pages {
                Some(spec) => parse_range(spec, total).map_err(tag(ExitKind::Usage))?,
                None => 0..total,
            };
            let scan_opts = pipeline_core::ScanOptions::default();
            let profiles = if pixels {
                let px = stage_pixels::PixelOptions { dpi: px_dpi, ..Default::default() };
                stage_pixels::profile_pages_with_pixels(doc.as_ref(), range, &scan_opts, &px)
            } else {
                stage_profile::profile_pages(doc.as_ref(), range, &scan_opts)
            }
            .map_err(classify_pipeline)?;
            let elapsed = wall.elapsed();

            if !out.json {
            println!(
                "{:>4} {:<7} {:>6} {:<12} {:<9} {:>3} {:>3} {:>3} {:>3} {:>3} {:>7}",
                "page", "route", "chars", "lang/script", "scan", "img", "tbl", "cht", "sel", "ann", "us"
            );
            for (n, p) in &profiles {
                let lang = match (&p.language, p.scripts.first()) {
                    (Some(l), _) => {
                        if l.reliable {
                            l.code.clone()
                        } else {
                            format!("{}?", l.code)
                        }
                    }
                    (None, Some((s, _))) => format!("({s})"),
                    _ => "-".into(),
                };
                let route = format!("{:?}", p.route_hint);
                println!(
                    "{:>4} {:<7} {:>6} {:<12} {:<9} {:>3} {:>3} {:>3} {:>3} {:>3} {:>7}{}",
                    n,
                    route,
                    p.visible_chars,
                    lang,
                    format!("{:?}", p.scan),
                    p.image_count,
                    p.table_candidates.len(),
                    p.chart_candidates.len(),
                    p.seal_candidates.len(),
                    p.annotation_count,
                    p.scan_us,
                    match (p.pixel_pass_us, p.needs_pixel_pass) {
                        (Some(us), _) => format!("  px:{:.1}ms", us as f64 / 1000.0),
                        (None, true) => "  *pixel-pass".to_string(),
                        _ => String::new(),
                    }
                );
                if verbose {
                    for (label, v) in [
                        ("table", &p.table_candidates),
                        ("chart", &p.chart_candidates),
                        ("seal", &p.seal_candidates),
                    ] {
                        for h in v {
                            println!(
                                "       {label} {:.2} [{:.0},{:.0},{:.0},{:.0}] {}",
                                h.score, h.bbox.x0, h.bbox.y0, h.bbox.x1, h.bbox.y1, h.why
                            );
                        }
                    }
                }
            }
            }
            let n = profiles.len().max(1);
            let sum_us: u64 = profiles.iter().map(|(_, p)| p.scan_us).sum();
            let px_pages: Vec<u64> = profiles.iter().filter_map(|(_, p)| p.pixel_pass_us).collect();
            if !px_pages.is_empty() {
                out.say(format!(
                    "\npixel pass ran on {} pages: {:.1} ms/page average (render included), {:.1} ms max",
                    px_pages.len(),
                    px_pages.iter().sum::<u64>() as f64 / 1000.0 / px_pages.len() as f64,
                    *px_pages.iter().max().unwrap() as f64 / 1000.0
                ));
            }
            out.say(format!(
                "\n{} of {} pages profiled in {:.1} ms wall ({:.2} ms/page profiling, incl. open); peak RSS {:.1} MiB",
                profiles.len(),
                total,
                elapsed.as_secs_f64() * 1000.0,
                sum_us as f64 / 1000.0 / n as f64,
                pipeline_core::metrics::peak_rss_kb() as f64 / 1024.0
            ));
            let all: Vec<_> = profiles.iter().map(|(n, p)| json!({"page": n, "profile": p})).collect();
            if let Some(path) = json {
                std::fs::write(&path, serde_json::to_string_pretty(&all).map_err(anyhow::Error::from)?)
                    .map_err(anyhow::Error::from)?;
                out.say(format!("wrote {}", path.display()));
            }
            Ok(Some(json!({
                "ok": true, "command": "profile", "input": pdf, "pages_total": total,
                "pages_profiled": profiles.len(), "wall_ms": elapsed.as_secs_f64() * 1000.0,
                "profiles": all,
            })))
        }
        Cmd::Run {
            pdf,
            format,
            out: out_dir,
            save_images,
            with_provenance,
            backend,
            pdfium_dir,
            dpi,
            max_dim,
            pixels,
            ocr,
            ocr_engine,
            ocr_all,
            ocr_dpi,
            models_dir,
            layout_model,
            vl_url,
            vl_api_key,
            vl_basic_auth,
            vl_model,
            vl_concurrency,
            vl_below,
        } => {
            check_input(&pdf)?;
            std::fs::create_dir_all(&out_dir)
                .with_context(|| format!("creating {}", out_dir.display()))?;
            let backend = backend_for(&backend, pdfium_dir.as_deref())?;
            let pipeline = build_pipeline(dpi, max_dim, save_images.then(|| out_dir.clone()), pixels);

            let mut engine_name = None;
            let pipeline = if ocr || ocr_engine != "cpu" {
                if ocr_engine != "cpu" && vl_url.is_none() {
                    return Err(CliError::new(
                        ExitKind::Usage,
                        anyhow::anyhow!("--ocr-engine {ocr_engine} needs --vl-url or PADDLE_VL_URL"),
                    ));
                }
                let models = paths::models_dir(models_dir.as_deref());
                if !models.exists {
                    return Err(CliError::new(
                        ExitKind::Environment,
                        anyhow::anyhow!(
                            "OCR models not found (searched {}); run scripts/fetch_models.sh or pass --models-dir",
                            paths::searched("models", "models").join(", ")
                        ),
                    ));
                }
                let cpu = ocr_oar::OarEngine::new(&ocr_oar::OarConfig::new(&models.path))
                    .with_context(|| format!("loading OCR models from {}", models.path.display()))
                    .map_err(tag(ExitKind::Environment))?;
                let engine: Box<dyn pipeline_core::OcrEngine> = if ocr_engine == "cpu" {
                    Box::new(cpu)
                } else {
                    let url = vl_url.expect("checked above");
                    let mut cfg = ocr_vl::VlConfig::new(&url);
                    cfg.api_key = vl_api_key;
                    cfg.basic_auth = vl_basic_auth;
                    cfg.model = vl_model;
                    cfg.concurrency = vl_concurrency;
                    let client = ocr_vl::VlClient::new(cfg)
                        .with_context(|| format!("connecting to PaddleOCR-VL at {url}"))
                        .map_err(tag(ExitKind::Server))?;
                    out.say(format!("PaddleOCR-VL: {url} model `{}`", client.model()));
                    match ocr_engine.as_str() {
                        "vl-layout" => {
                            let lm = layout_model.unwrap_or_else(|| models.path.join(paths::LAYOUT_MODEL));
                            if !lm.exists() {
                                return Err(CliError::new(
                                    ExitKind::Environment,
                                    anyhow::anyhow!(
                                        "layout model not found: {} (WITH_LAYOUT=1 scripts/fetch_models.sh, or --layout-model)",
                                        lm.display()
                                    ),
                                ));
                            }
                            Box::new(
                                ocr_vl::VlLayoutEngine::new(ocr_vl::LayoutConfig::new(&lm), cpu, client)
                                    .with_context(|| format!("loading layout model {}", lm.display()))
                                    .map_err(tag(ExitKind::Environment))?,
                            )
                        }
                        "vl" => Box::new(ocr_vl::VlEngine::new(cpu, client, ocr_vl::VlMode::Full)),
                        _ => Box::new(ocr_vl::VlEngine::new(
                            cpu,
                            client,
                            ocr_vl::VlMode::Fallback { below: vl_below },
                        )),
                    }
                };
                engine_name = Some(engine.name());
                let mut st = stage_ocr::OcrStage::new(engine);
                st.dpi = ocr_dpi;
                st.all_pages = ocr_all;
                pipeline.with(st)
            } else {
                pipeline
            };

            let doc = pipeline.run(backend.as_ref(), &pdf).map_err(classify_pipeline)?;

            let stem = pdf
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "document".into());
            let mut written: Vec<PathBuf> = Vec::new();
            for f in &format {
                match f.as_str() {
                    "json" => {
                        let p = out_dir.join(format!("{stem}.json"));
                        std::fs::write(&p, export::to_json(&doc)).map_err(anyhow::Error::from)?;
                        out.say(format!("wrote {}", p.display()));
                        written.push(p);
                    }
                    "md" | "markdown" => {
                        let p = out_dir.join(format!("{stem}.md"));
                        std::fs::write(&p, export::to_markdown(&doc, &MarkdownOptions { with_provenance }))
                            .map_err(anyhow::Error::from)?;
                        out.say(format!("wrote {}", p.display()));
                        written.push(p);
                    }
                    other => {
                        return Err(CliError::new(
                            ExitKind::Usage,
                            anyhow::anyhow!("unknown format `{other}` (use json, md)"),
                        ))
                    }
                }
            }
            out.say(format!(
                "{} pages | wall {:.0} ms | cpu {:.0} ms | peak RSS {:.1} MiB",
                doc.stats.page_count,
                doc.stats.wall_ms,
                doc.stats.cpu_ms,
                doc.stats.peak_rss_kb as f64 / 1024.0
            ));
            for (stage, ms) in &doc.stats.stage_ms {
                out.say(format!("  {stage:<10} {ms:>9.1} ms"));
            }
            let ocr_pages = doc.pages.iter().filter(|p| p.ocr.is_some()).count();
            Ok(Some(json!({
                "ok": true,
                "command": "run",
                "input": pdf,
                "outputs": written,
                "pages": doc.stats.page_count,
                "ocr": {"engine": engine_name, "pages_ocr": ocr_pages},
                "stats": {
                    "wall_ms": doc.stats.wall_ms, "cpu_ms": doc.stats.cpu_ms,
                    "peak_rss_kb": doc.stats.peak_rss_kb, "stage_ms": doc.stats.stage_ms,
                },
            })))
        }
        Cmd::Bench { files, backends, caps, threads, pdfium_dir, out: scorecard, json_file, timeout, accuracy_pages } => {
            if let Some(dir) = json_file.parent() {
                std::fs::create_dir_all(dir).map_err(anyhow::Error::from)?;
            }
            let pdfium = paths::pdfium_dir(pdfium_dir.as_deref()).path;
            bench::bench(bench::BenchArgs {
                files,
                backends,
                caps,
                threads,
                pdfium_dir: pdfium,
                out: scorecard.clone(),
                json: json_file.clone(),
                timeout_s: timeout,
                accuracy_pages,
            })?;
            Ok(Some(json!({"ok": true, "command": "bench", "scorecard": scorecard, "raw": json_file})))
        }
        Cmd::BenchOne { file, backend, cap, threads, pdfium_dir } => {
            let pdfium = paths::pdfium_dir(pdfium_dir.as_deref()).path;
            bench::bench_one(&backend, &cap, &file, threads, &pdfium)?;
            Ok(None)
        }
    }
}

/// `--message-format json` requested, judged from raw args/env (the parser may have failed).
fn wants_json() -> bool {
    let args: Vec<String> = std::env::args().collect();
    args.windows(2).any(|w| w[0] == "--message-format" && w[1] == "json")
        || args.iter().any(|a| a == "--message-format=json")
        || std::env::var("PDFMEDIC_MESSAGE_FORMAT").is_ok_and(|v| v == "json")
}

fn error_json(kind: ExitKind, message: &str) -> Value {
    json!({"ok": false, "error": {"kind": kind.name(), "exit_code": kind.code(), "message": message}})
}

fn main() {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            if e.use_stderr() && wants_json() {
                let msg = e.to_string();
                eprint!("{msg}");
                println!("{}", error_json(ExitKind::Usage, msg.trim()));
                std::process::exit(ExitKind::Usage.code());
            }
            e.exit(); // help/version -> 0 on stdout, errors -> 2 on stderr
        }
    };
    let out = Out { json: cli.message_format == MessageFormat::Json, quiet: cli.quiet };
    match execute(cli, &out) {
        Ok(result) => {
            if let (true, Some(v)) = (out.json, result) {
                println!("{v}");
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            if out.json {
                println!("{}", error_json(e.kind, &e.to_string()));
            }
            std::process::exit(e.kind.code());
        }
    }
}
