mod bench;

use anyhow::{Context, Result};
use backend_pdfium::PdfiumBackend;
use clap::{Parser, Subcommand};
use export::MarkdownOptions;
use pipeline_core::{PdfBackend, Pipeline};
use std::path::{Path, PathBuf};

/// Backends compiled into this binary.
pub const BACKENDS: &[&str] = &["pdfium", "lopdf", "mupdf"];

/// Construct a backend by name: `pdfium`, `lopdf` (lopdf + hayro, pure Rust) or `mupdf`.
pub fn make_backend(name: &str, pdfium_dir: &Path) -> Result<Box<dyn PdfBackend>> {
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

#[derive(Parser)]
#[command(name = "pdfpipe", about = "Rust PDF document-intelligence pipeline")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Fast per-page triage (text, language, scan, tables, charts, seals) with no rendering.
    Profile {
        pdf: PathBuf,
        /// Directory containing libpdfium.so.
        #[arg(long, env = "PDFIUM_LIB_DIR", default_value = "libs/pdfium/lib")]
        pdfium_dir: PathBuf,
        /// PDF backend: pdfium, lopdf (pure Rust: lopdf + hayro), mupdf (needs --features mupdf).
        #[arg(long, default_value = "pdfium")]
        backend: String,
        /// Page range, 1-based inclusive, e.g. 1-50 (default: all pages).
        #[arg(long)]
        pages: Option<String>,
        /// Write full per-page profiles as JSON to this file.
        #[arg(long)]
        json: Option<PathBuf>,
        /// Also print the position of every candidate region.
        #[arg(long)]
        verbose: bool,
        /// Run the low-resolution pixel pass on pages the triage flags (scans, big images).
        #[arg(long)]
        pixels: bool,
        /// Render DPI for the pixel pass.
        #[arg(long, default_value_t = 72.0)]
        px_dpi: f32,
    },
    /// Run the pipeline on a PDF.
    Run {
        pdf: PathBuf,
        /// Output formats, comma separated: json,md
        #[arg(long, default_value = "json,md", value_delimiter = ',')]
        format: Vec<String>,
        /// Output directory.
        #[arg(long, default_value = "out")]
        out: PathBuf,
        /// Directory containing libpdfium.so.
        #[arg(long, env = "PDFIUM_LIB_DIR", default_value = "libs/pdfium/lib")]
        pdfium_dir: PathBuf,
        /// PDF backend: pdfium, lopdf (pure Rust: lopdf + hayro), mupdf (needs --features mupdf).
        #[arg(long, default_value = "pdfium")]
        backend: String,
        /// Render DPI for analysis.
        #[arg(long, default_value_t = 100.0)]
        dpi: f32,
        /// Max pixels on the longest side of a rendered page.
        #[arg(long, default_value_t = 4096)]
        max_dim: u32,
        /// Save page images under <out>/assets.
        #[arg(long)]
        save_images: bool,
        /// Add bbox/geometry HTML comments to the Markdown.
        #[arg(long)]
        with_provenance: bool,
        /// Run the pixel pass on pages the profile flags (scans, big images).
        #[arg(long)]
        pixels: bool,
        /// OCR pages the profile routes to OCR (needs the PP-OCR models in --models-dir).
        #[arg(long)]
        ocr: bool,
        /// Directory with the PP-OCR ONNX models and dictionaries.
        #[arg(long, env = "OCR_MODELS_DIR", default_value = "models")]
        models_dir: PathBuf,
        /// Render DPI for OCR.
        #[arg(long, default_value_t = 150.0)]
        ocr_dpi: f32,
        /// OCR engine: `cpu` (PP-OCRv5), `vl` (PaddleOCR-VL on the GPU reads every line),
        /// `fallback` (CPU first, lines below --vl-below go to the GPU). `vl`/`fallback` imply --ocr.
        /// `vl-layout`: PP-DocLayout finds regions (text, titles, tables, formulas, charts...), each
        /// region is read by PaddleOCR-VL with the prompt for its class (needs --layout-model).
        #[arg(long, default_value = "cpu", value_parser = ["cpu", "vl", "fallback", "vl-layout"])]
        ocr_engine: String,
        /// PP-DocLayout ONNX model for --ocr-engine vl-layout.
        #[arg(long, env = "LAYOUT_MODEL", default_value = "models/pp-doclayoutv3.onnx")]
        layout_model: PathBuf,
        /// OCR every non-blank page, also pages with a text layer (OCR output replaces the
        /// extracted text). Default: only pages triage routes to OCR.
        #[arg(long)]
        ocr_all: bool,
        /// PaddleOCR-VL vLLM server, e.g. http://gpu-host:8118
        #[arg(long, env = "PADDLE_VL_URL")]
        vl_url: Option<String>,
        #[arg(long, env = "PADDLE_VL_API_KEY", hide_env_values = true)]
        vl_api_key: Option<String>,
        /// Served model name (default: the first one the server lists).
        #[arg(long, env = "PADDLE_VL_MODEL")]
        vl_model: Option<String>,
        /// Concurrent requests to the VL server per page.
        #[arg(long, default_value_t = 32)]
        vl_concurrency: usize,
        /// Fallback mode: CPU-read lines below this confidence are re-read on the GPU.
        #[arg(long, default_value_t = 0.90)]
        vl_below: f32,
    },
    /// Benchmark backends x capabilities x files and write Scorecard.md (M6).
    Bench {
        /// PDFs to benchmark.
        #[arg(required = true)]
        files: Vec<PathBuf>,
        #[arg(long, value_delimiter = ',', default_value = "pdfium,lopdf,mupdf")]
        backends: Vec<String>,
        /// Capabilities: open, render, text, images, profile, orient, pipeline.
        #[arg(long, value_delimiter = ',', default_value = "open,render,text,images,profile,orient,pipeline")]
        caps: Vec<String>,
        /// Worker counts for the scaling test.
        #[arg(long, value_delimiter = ',', default_value = "1,2,4")]
        threads: Vec<usize>,
        #[arg(long, env = "PDFIUM_LIB_DIR", default_value = "libs/pdfium/lib")]
        pdfium_dir: PathBuf,
        /// Scorecard output.
        #[arg(long, default_value = "Scorecard.md")]
        out: PathBuf,
        /// Raw results.
        #[arg(long, default_value = "out/bench.json")]
        json: PathBuf,
        /// Per-run timeout in seconds.
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Pages per file used for the agreement metrics.
        #[arg(long, default_value_t = 30)]
        accuracy_pages: usize,
    },
    /// (internal) One measured run, used by `bench` in a child process.
    #[command(hide = true)]
    BenchOne {
        file: PathBuf,
        #[arg(long)]
        backend: String,
        #[arg(long)]
        cap: String,
        #[arg(long, default_value_t = 1)]
        threads: usize,
        #[arg(long, env = "PDFIUM_LIB_DIR", default_value = "libs/pdfium/lib")]
        pdfium_dir: PathBuf,
    },
}

fn parse_range(spec: &str, total: usize) -> Result<std::ops::Range<usize>> {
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

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Profile { pdf, pdfium_dir, backend, pages, json, verbose, pixels, px_dpi } => {
            let wall = std::time::Instant::now();
            let backend = make_backend(&backend, &pdfium_dir)?;
            let doc = backend.open(&pdf).context("opening PDF")?;
            let total = doc.page_count();
            let range = match &pages {
                Some(spec) => parse_range(spec, total)?,
                None => 0..total,
            };
            let scan_opts = pipeline_core::ScanOptions::default();
            let profiles = if pixels {
                let px = stage_pixels::PixelOptions { dpi: px_dpi, ..Default::default() };
                stage_pixels::profile_pages_with_pixels(doc.as_ref(), range, &scan_opts, &px)?
            } else {
                stage_profile::profile_pages(doc.as_ref(), range, &scan_opts)?
            };
            let elapsed = wall.elapsed();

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
            let n = profiles.len().max(1);
            let sum_us: u64 = profiles.iter().map(|(_, p)| p.scan_us).sum();
            let px_pages: Vec<u64> = profiles.iter().filter_map(|(_, p)| p.pixel_pass_us).collect();
            if !px_pages.is_empty() {
                println!(
                    "\npixel pass ran on {} pages: {:.1} ms/page average (render included), {:.1} ms max",
                    px_pages.len(),
                    px_pages.iter().sum::<u64>() as f64 / 1000.0 / px_pages.len() as f64,
                    *px_pages.iter().max().unwrap() as f64 / 1000.0
                );
            }
            println!(
                "\n{} of {} pages profiled in {:.1} ms wall ({:.2} ms/page profiling, incl. open); peak RSS {:.1} MiB",
                profiles.len(),
                total,
                elapsed.as_secs_f64() * 1000.0,
                sum_us as f64 / 1000.0 / n as f64,
                pipeline_core::metrics::peak_rss_kb() as f64 / 1024.0
            );
            if let Some(path) = json {
                let v: Vec<_> =
                    profiles.iter().map(|(n, p)| serde_json::json!({"page": n, "profile": p})).collect();
                std::fs::write(&path, serde_json::to_string_pretty(&v)?)?;
                println!("wrote {}", path.display());
            }
        }
        Cmd::Run {
            pdf,
            format,
            out,
            pdfium_dir,
            backend,
            dpi,
            max_dim,
            save_images,
            with_provenance,
            pixels,
            ocr,
            models_dir,
            ocr_dpi,
            ocr_engine,
            layout_model,
            ocr_all,
            vl_url,
            vl_api_key,
            vl_model,
            vl_concurrency,
            vl_below,
        } => {
            std::fs::create_dir_all(&out)?;
            let backend = make_backend(&backend, &pdfium_dir)?;
            let pipeline = build_pipeline(dpi, max_dim, save_images.then(|| out.clone()), pixels);

            let pipeline = if ocr || ocr_engine != "cpu" {
                let cpu = ocr_oar::OarEngine::new(&ocr_oar::OarConfig::new(&models_dir))
                    .with_context(|| format!("loading OCR models from {}", models_dir.display()))?;
                let engine: Box<dyn pipeline_core::OcrEngine> = if ocr_engine == "cpu" {
                    Box::new(cpu)
                } else {
                    let url = vl_url.context("--ocr-engine vl/fallback needs --vl-url or PADDLE_VL_URL")?;
                    let mut cfg = ocr_vl::VlConfig::new(&url);
                    cfg.api_key = vl_api_key;
                    cfg.model = vl_model;
                    cfg.concurrency = vl_concurrency;
                    let client = ocr_vl::VlClient::new(cfg)
                        .with_context(|| format!("connecting to PaddleOCR-VL at {url}"))?;
                    eprintln!("PaddleOCR-VL: {url} model `{}`", client.model());
                    match ocr_engine.as_str() {
                        "vl-layout" => Box::new(
                            ocr_vl::VlLayoutEngine::new(ocr_vl::LayoutConfig::new(&layout_model), cpu, client)
                                .with_context(|| format!("loading layout model {}", layout_model.display()))?,
                        ),
                        "vl" => Box::new(ocr_vl::VlEngine::new(cpu, client, ocr_vl::VlMode::Full)),
                        _ => Box::new(ocr_vl::VlEngine::new(cpu, client, ocr_vl::VlMode::Fallback { below: vl_below })),
                    }
                };
                let mut st = stage_ocr::OcrStage::new(engine);
                st.dpi = ocr_dpi;
                st.all_pages = ocr_all;
                pipeline.with(st)
            } else {
                pipeline
            };

            let doc = pipeline.run(backend.as_ref(), &pdf).context("pipeline failed")?;

            let stem = pdf
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "document".into());
            for f in &format {
                match f.as_str() {
                    "json" => {
                        let p = out.join(format!("{stem}.json"));
                        std::fs::write(&p, export::to_json(&doc))?;
                        println!("wrote {}", p.display());
                    }
                    "md" | "markdown" => {
                        let p = out.join(format!("{stem}.md"));
                        std::fs::write(&p, export::to_markdown(&doc, &MarkdownOptions { with_provenance }))?;
                        println!("wrote {}", p.display());
                    }
                    other => anyhow::bail!("unknown format `{other}` (use json, md)"),
                }
            }
            println!(
                "{} pages | wall {:.0} ms | cpu {:.0} ms | peak RSS {:.1} MiB",
                doc.stats.page_count,
                doc.stats.wall_ms,
                doc.stats.cpu_ms,
                doc.stats.peak_rss_kb as f64 / 1024.0
            );
            for (stage, ms) in &doc.stats.stage_ms {
                println!("  {stage:<10} {ms:>9.1} ms");
            }
        }
        Cmd::Bench { files, backends, caps, threads, pdfium_dir, out, json, timeout, accuracy_pages } => {
            if let Some(dir) = json.parent() {
                std::fs::create_dir_all(dir)?;
            }
            bench::bench(bench::BenchArgs {
                files,
                backends,
                caps,
                threads,
                pdfium_dir,
                out,
                json,
                timeout_s: timeout,
                accuracy_pages,
            })?;
        }
        Cmd::BenchOne { file, backend, cap, threads, pdfium_dir } => {
            bench::bench_one(&backend, &cap, &file, threads, &pdfium_dir)?;
        }
    }
    Ok(())
}
