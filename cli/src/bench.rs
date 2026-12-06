//! M6 benchmark harness: every backend x capability x file, measured in an
//! isolated child process (`pdfmedic bench-one`) so peak RSS and CPU time belong
//! to that run alone, then accuracy measured in-process, then `Scorecard.md`.
//!
//! Accuracy:
//! * `profile`: absolute, against `testdata/profile_expected.json` (16 labelled pages).
//! * text / bboxes / render / metadata / orientation: there is no absolute truth
//!   for arbitrary PDFs, so each backend is scored by its agreement with the
//!   *other* backends (mean over the others). Engines that agree score high; an
//!   outlier scores low. This is stated in the scorecard.

use crate::{build_pipeline, make_backend};
use anyhow::{Context, Result};
use pipeline_core::{fast_luma, metrics, BBox, PdfBackend, PdfDoc, ScanOptions};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};


/// What one capability does on one page.
fn run_cap(cap: &str, doc: &dyn PdfDoc, idx: usize) -> Result<()> {
    match cap {
        "open" => {
            doc.page_geometry(idx)?;
        }
        "render" => {
            std::hint::black_box(doc.render_page(idx, 100.0, 4096)?);
        }
        "text" => {
            std::hint::black_box(doc.page_text_lines(idx)?);
        }
        "images" => {
            std::hint::black_box(doc.page_images(idx, false)?);
        }
        "profile" => {
            std::hint::black_box(stage_profile::profile_pages(doc, idx..idx + 1, &ScanOptions::default())?);
        }
        "orient" => {
            std::hint::black_box(doc.text_orientation(idx)?);
        }
        other => anyhow::bail!("unknown capability {other}"),
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OneResult {
    pub backend: String,
    pub cap: String,
    pub file: String,
    pub threads: usize,
    pub pages: usize,
    pub failed_pages: usize,
    pub wall_ms: f64,
    pub cpu_ms: f64,
    pub peak_rss_kb: u64,
    /// "ok", "error: ...", "crash: ...", "timeout", "n/a: ..."
    pub status: String,
}

/// Child side: run one capability over all pages with `threads` workers, print JSON.
pub fn bench_one(backend: &str, cap: &str, file: &Path, threads: usize, pdfium_dir: &Path) -> Result<()> {
    let wall = Instant::now();
    let threads = threads.max(1);
    let (pages, failed) = if cap == "pipeline" {
        let be = make_backend(backend, pdfium_dir)?;
        let doc = build_pipeline(100.0, 4096, None, false).run(be.as_ref(), file)?;
        (doc.stats.page_count, 0)
    } else if threads == 1 {
        let be = make_backend(backend, pdfium_dir)?;
        let doc = be.open(file)?;
        let n = doc.page_count();
        let failed = (0..n).filter(|&i| run_cap(cap, doc.as_ref(), i).is_err()).count();
        (n, failed)
    } else {
        // Each worker owns its own backend instance and document handle and takes
        // every `threads`-th page: no shared mutable state between workers.
        let results: Vec<Result<(usize, usize)>> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..threads)
                .map(|t| {
                    s.spawn(move || -> Result<(usize, usize)> {
                        let be = make_backend(backend, pdfium_dir)?;
                        let doc = be.open(file)?;
                        let n = doc.page_count();
                        let mut failed = 0;
                        for i in (t..n).step_by(threads) {
                            if run_cap(cap, doc.as_ref(), i).is_err() {
                                failed += 1;
                            }
                        }
                        Ok((n, failed))
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().map_err(|_| anyhow::anyhow!("worker panicked"))?).collect()
        });
        let mut n = 0;
        let mut failed = 0;
        for r in results {
            let (pn, f) = r?;
            n = pn;
            failed += f;
        }
        (n, failed)
    };
    let r = OneResult {
        backend: backend.into(),
        cap: cap.into(),
        file: file.display().to_string(),
        threads,
        pages,
        failed_pages: failed,
        wall_ms: wall.elapsed().as_secs_f64() * 1000.0,
        cpu_ms: metrics::process_cpu_ms(),
        peak_rss_kb: metrics::peak_rss_kb(),
        status: "ok".into(),
    };
    println!("{}", serde_json::to_string(&r)?);
    Ok(())
}

/// Parent side: spawn the child and wait with a timeout.
fn spawn_one(
    exe: &Path,
    backend: &str,
    cap: &str,
    file: &Path,
    threads: usize,
    pdfium_dir: &Path,
    timeout: Duration,
) -> OneResult {
    let base = OneResult {
        backend: backend.into(),
        cap: cap.into(),
        file: file.display().to_string(),
        threads,
        pages: 0,
        failed_pages: 0,
        wall_ms: 0.0,
        cpu_ms: 0.0,
        peak_rss_kb: 0,
        status: String::new(),
    };
    let child = Command::new(exe)
        .args(["bench-one", "--backend", backend, "--cap", cap, "--threads", &threads.to_string()])
        .arg("--pdfium-dir")
        .arg(pdfium_dir)
        .arg(file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return OneResult { status: format!("error: spawn: {e}"), ..base },
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return OneResult { status: "timeout".into(), wall_ms: timeout.as_secs_f64() * 1000.0, ..base };
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return OneResult { status: format!("error: wait: {e}"), ..base },
        }
    }
    let out = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => return OneResult { status: format!("error: {e}"), ..base },
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    if let Some(r) = stdout.lines().rev().find_map(|l| serde_json::from_str::<OneResult>(l).ok()) {
        return r;
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let last = err.lines().filter(|l| !l.trim().is_empty()).next_back().unwrap_or("").chars().take(160).collect::<String>();
    let kind = if out.status.code().is_none() { "crash" } else { "error" };
    OneResult { status: format!("{kind}: {last}"), ..base }
}

// ---- accuracy --------------------------------------------------------------------

fn words(s: &str) -> HashMap<String, usize> {
    let mut m = HashMap::new();
    for w in s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        *m.entry(w.to_lowercase()).or_insert(0) += 1;
    }
    m
}

/// Bag-of-words F1 between two texts (1.0 when both are empty).
fn word_f1(a: &str, b: &str) -> f64 {
    let (wa, wb) = (words(a), words(b));
    let (na, nb): (usize, usize) = (wa.values().sum(), wb.values().sum());
    if na == 0 && nb == 0 {
        return 1.0;
    }
    if na == 0 || nb == 0 {
        return 0.0;
    }
    let common: usize = wa.iter().map(|(w, c)| (*c).min(*wb.get(w).unwrap_or(&0))).sum();
    2.0 * common as f64 / (na + nb) as f64
}

fn inter(a: &BBox, b: &BBox) -> f64 {
    let w = (a.x1.min(b.x1) - a.x0.max(b.x0)).max(0.0);
    let h = (a.y1.min(b.y1) - a.y0.max(b.y0)).max(0.0);
    (w * h) as f64
}

/// Share of `a`'s box area covered by `b`'s boxes (segmentation-independent).
fn coverage(a: &[BBox], b: &[BBox]) -> f64 {
    let (mut cov, mut tot) = (0.0, 0.0);
    for x in a {
        let area = (x.width() * x.height()).max(0.0) as f64;
        if area <= 0.0 {
            continue;
        }
        let c: f64 = b.iter().map(|y| inter(x, y)).sum::<f64>().min(area);
        cov += c;
        tot += area;
    }
    if tot == 0.0 {
        1.0
    } else {
        cov / tot
    }
}

fn bbox_agreement(a: &[BBox], b: &[BBox]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let (p, r) = (coverage(a, b), coverage(b, a));
    if p + r == 0.0 {
        0.0
    } else {
        2.0 * p * r / (p + r)
    }
}

/// Fraction of pixels whose luma differs by < 32 after scaling `b` to `a`'s size.
fn render_agreement(a: &pipeline_core::image::DynamicImage, b: &pipeline_core::image::DynamicImage) -> f64 {
    let ga = fast_luma(a);
    let gb = fast_luma(&b.resize_exact(a.width(), a.height(), pipeline_core::image::imageops::FilterType::Triangle));
    let n = ga.as_raw().len().max(1);
    let ok = ga.as_raw().iter().zip(gb.as_raw()).filter(|(x, y)| (**x as i16 - **y as i16).abs() < 32).count();
    ok as f64 / n as f64
}

fn norm_meta(field: &str, v: &Option<String>) -> Option<String> {
    let v = v.as_ref()?.trim();
    if v.is_empty() {
        return None;
    }
    Some(match field {
        // Dates: compare YYYYMMDDHHMM only (formats differ: raw "D:..." vs ISO).
        "creation_date" | "modification_date" => v.chars().filter(|c| c.is_ascii_digit()).take(12).collect(),
        // Version: digits only ("Pdf1_7", "PDF 1.7", "1.7").
        "pdf_version" => v.chars().filter(|c| c.is_ascii_digit()).collect(),
        _ => v.to_string(),
    })
}

/// Per-page data collected from one backend for the agreement metrics.
#[derive(Default)]
struct Sample {
    text: Vec<String>,
    boxes: Vec<Vec<BBox>>,
    renders: Vec<Option<pipeline_core::image::DynamicImage>>,
    orient: Vec<Option<u16>>,
    meta: Vec<Option<String>>,
    images: Vec<usize>,
}

const META_FIELDS: &[&str] =
    &["title", "author", "subject", "keywords", "creator", "producer", "creation_date", "modification_date", "pdf_version"];

fn sample(be: &dyn PdfBackend, file: &Path, max_pages: usize) -> Result<Sample> {
    let doc = be.open(file)?;
    let n = doc.page_count().min(max_pages);
    let mut s = Sample::default();
    if let Ok(m) = doc.metadata() {
        let v = serde_json::to_value(&m)?;
        s.meta = META_FIELDS
            .iter()
            .map(|f| norm_meta(f, &v.get(*f).and_then(|x| x.as_str()).map(String::from)))
            .collect();
    }
    for i in 0..n {
        let lines = doc.page_text_lines(i).unwrap_or_default();
        s.text.push(lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n"));
        s.boxes.push(lines.iter().map(|l| l.bbox).collect());
        s.renders.push(doc.render_page(i, 50.0, 1200).ok());
        s.orient.push(doc.text_orientation(i).ok().flatten().map(|(d, _)| d));
        s.images.push(doc.page_images(i, false).map(|v| v.len()).unwrap_or(0));
    }
    Ok(s)
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Accuracy {
    /// Agreement with the other backends (0..1), per metric.
    pub text_f1: Option<f64>,
    pub bbox_f1: Option<f64>,
    pub render: Option<f64>,
    pub orient: Option<f64>,
    pub metadata: Option<f64>,
    pub images: Option<f64>,
    /// Ground-truth profile checks passed / total.
    pub profile_ok: Option<(usize, usize)>,
}

fn mean(v: &[f64]) -> Option<f64> {
    (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
}

fn agreement(a: &Sample, b: &Sample) -> [Vec<f64>; 6] {
    let n = a.text.len().min(b.text.len());
    let mut out: [Vec<f64>; 6] = Default::default();
    for i in 0..n {
        out[0].push(word_f1(&a.text[i], &b.text[i]));
        out[1].push(bbox_agreement(&a.boxes[i], &b.boxes[i]));
        if let (Some(x), Some(y)) = (&a.renders[i], &b.renders[i]) {
            out[2].push(render_agreement(x, y));
        }
        if a.orient[i].is_some() || b.orient[i].is_some() {
            out[3].push((a.orient[i] == b.orient[i]) as u8 as f64);
        }
        let (ia, ib) = (a.images[i], b.images[i]);
        out[5].push(if ia.max(ib) == 0 { 1.0 } else { ia.min(ib) as f64 / ia.max(ib) as f64 });
    }
    for (x, y) in a.meta.iter().zip(&b.meta) {
        if x.is_some() || y.is_some() {
            out[4].push((x == y) as u8 as f64);
        }
    }
    out
}

/// Port of `testdata/check_profile.py`: how many labelled pages match.
fn profile_ground_truth(be: &dyn PdfBackend, pdf: &Path, expected: &Path) -> Result<(usize, usize)> {
    let doc = be.open(pdf)?;
    let profiles = stage_profile::profile_pages(doc.as_ref(), 0..doc.page_count(), &ScanOptions::default())?;
    let by_page: HashMap<usize, serde_json::Value> =
        profiles.iter().map(|(n, p)| (*n, serde_json::to_value(p).unwrap())).collect();
    let exp: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(expected)?)?;
    let snake = |s: &str| {
        let mut o = String::new();
        for (i, c) in s.chars().enumerate() {
            if c.is_uppercase() && i > 0 {
                o.push('_');
            }
            o.extend(c.to_lowercase());
        }
        o
    };
    let norm = |v: &serde_json::Value| match v {
        serde_json::Value::String(s) => serde_json::Value::String(snake(s)),
        o => o.clone(),
    };
    let mut ok = 0;
    for e in &exp {
        let page = e["page"].as_u64().unwrap_or(0) as usize;
        let Some(p) = by_page.get(&page) else { continue };
        let got: BTreeMap<&str, serde_json::Value> = [
            ("language", p["language"].get("code").cloned().unwrap_or(serde_json::Value::Null)),
            ("scan", p["scan"].clone()),
            ("route", p["route_hint"].clone()),
            ("tables", p["table_candidates"].as_array().map(|a| a.len()).unwrap_or(0).into()),
            ("charts", p["chart_candidates"].as_array().map(|a| a.len()).unwrap_or(0).into()),
            ("seals", p["seal_candidates"].as_array().map(|a| a.len()).unwrap_or(0).into()),
            ("blank", p["likely_blank"].clone()),
        ]
        .into_iter()
        .collect();
        let mut good = true;
        for (k, v) in &got {
            if let Some(ev) = e.get(*k) {
                if norm(ev) != norm(v) {
                    good = false;
                }
            }
        }
        if let Some(scripts) = e.get("scripts").and_then(|s| s.as_array()) {
            let have: Vec<&str> =
                p["scripts"].as_array().into_iter().flatten().take(2).filter_map(|s| s[0].as_str()).collect();
            if !scripts.iter().all(|s| s.as_str().is_some_and(|s| have.contains(&s))) {
                good = false;
            }
        }
        ok += good as usize;
    }
    Ok((ok, exp.len()))
}

// ---- orchestration + scorecard ---------------------------------------------------

pub struct BenchArgs {
    pub files: Vec<PathBuf>,
    pub backends: Vec<String>,
    pub caps: Vec<String>,
    pub threads: Vec<usize>,
    pub pdfium_dir: PathBuf,
    pub out: PathBuf,
    pub json: PathBuf,
    pub timeout_s: u64,
    pub accuracy_pages: usize,
}

pub fn bench(a: BenchArgs) -> Result<()> {
    let exe = std::env::current_exe()?;
    let timeout = Duration::from_secs(a.timeout_s);
    let mut results: Vec<OneResult> = Vec::new();

    // Backends that cannot even be constructed (missing .so, feature off) are reported.
    let mut available = Vec::new();
    for b in &a.backends {
        match make_backend(b, &a.pdfium_dir) {
            Ok(_) => available.push(b.clone()),
            Err(e) => eprintln!("skipping backend {b}: {e:#}"),
        }
    }

    for file in &a.files {
        for cap in &a.caps {
            for b in &available {
                for &t in &a.threads {
                    if cap == "pipeline" && t > 1 {
                        continue;
                    }
                    let r = spawn_one(&exe, b, cap, file, t, &a.pdfium_dir, timeout);
                    eprintln!(
                        "{:<14} {:<9} {:<28} t={} {:>9.1} ms  cpu {:>9.1} ms  rss {:>7.1} MiB  {}",
                        b,
                        cap,
                        file.file_name().unwrap_or_default().to_string_lossy(),
                        t,
                        r.wall_ms,
                        r.cpu_ms,
                        r.peak_rss_kb as f64 / 1024.0,
                        if r.failed_pages > 0 { format!("{} ({} pages failed)", r.status, r.failed_pages) } else { r.status.clone() }
                    );
                    results.push(r);
                }
            }
        }
    }

    // Accuracy, in-process.
    eprintln!("accuracy: sampling up to {} pages per file", a.accuracy_pages);
    let mut samples: BTreeMap<String, Vec<Option<Sample>>> = BTreeMap::new();
    for b in &available {
        let be = make_backend(b, &a.pdfium_dir)?;
        let v = a
            .files
            .iter()
            .map(|f| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sample(be.as_ref(), f, a.accuracy_pages)))
                    .ok()
                    .and_then(|r| r.ok())
            })
            .collect();
        samples.insert(b.clone(), v);
    }
    let mut acc: BTreeMap<String, Accuracy> = BTreeMap::new();
    for b in &available {
        let mut sums: [Vec<f64>; 6] = Default::default();
        for o in available.iter().filter(|o| *o != b) {
            for (sa, sb) in samples[b].iter().zip(&samples[o]) {
                if let (Some(sa), Some(sb)) = (sa, sb) {
                    for (k, v) in agreement(sa, sb).into_iter().enumerate() {
                        sums[k].extend(v);
                    }
                }
            }
        }
        let gt = Path::new("testdata/profile_mixed.pdf");
        let exp = Path::new("testdata/profile_expected.json");
        let profile_ok = if gt.exists() && exp.exists() {
            let be = make_backend(b, &a.pdfium_dir)?;
            profile_ground_truth(be.as_ref(), gt, exp).ok()
        } else {
            None
        };
        acc.insert(
            b.clone(),
            Accuracy {
                text_f1: mean(&sums[0]),
                bbox_f1: mean(&sums[1]),
                render: mean(&sums[2]),
                orient: mean(&sums[3]),
                metadata: mean(&sums[4]),
                images: mean(&sums[5]),
                profile_ok,
            },
        );
    }

    std::fs::write(&a.json, serde_json::to_string_pretty(&serde_json::json!({"runs": results, "accuracy": acc}))?)
        .with_context(|| format!("writing {}", a.json.display()))?;
    let md = scorecard(&a, &available, &results, &acc);
    std::fs::write(&a.out, md).with_context(|| format!("writing {}", a.out.display()))?;
    eprintln!("wrote {} and {}", a.out.display(), a.json.display());
    Ok(())
}

struct Setup {
    license: &'static str,
    native: &'static str,
    setup: &'static str,
    /// 0..10
    setup_score: f64,
    thread_note: &'static str,
}

fn setup_info(b: &str) -> Setup {
    match b {
        "pdfium" => Setup {
            license: "Apache-2.0/BSD (PDFium), MIT/Apache (pdfium-render)",
            native: "prebuilt libpdfium.so loaded at runtime",
            setup: "download a ~6 MB .so; no compiler needed",
            setup_score: 8.0,
            thread_note: "PDFium is not thread-safe; pdfium-render's `thread_safe` feature serialises all calls behind one lock",
        },
        "lopdf" => Setup {
            license: "MIT (lopdf), Apache-2.0/MIT (hayro)",
            native: "none (pure Rust, hayro forbids unsafe)",
            setup: "`cargo build` only",
            setup_score: 10.0,
            thread_note: "documents are plain data; one document per worker, no locks",
        },
        "mupdf" => Setup {
            license: "AGPL-3.0 (MuPDF) unless commercially licensed",
            native: "MuPDF C sources compiled by build.rs, statically linked",
            setup: "C compiler + libclang; ~7 min first build; needs BINDGEN/fontconfig env (see .cargo/config.toml)",
            setup_score: 5.0,
            thread_note: "one fz_context per thread (mupdf-rs does this); independent documents per worker scale",
        },
        _ => Setup { license: "?", native: "?", setup: "?", setup_score: 5.0, thread_note: "" },
    }
}

fn fmt_opt(v: Option<f64>) -> String {
    v.map(|x| format!("{:.3}", x)).unwrap_or_else(|| "–".into())
}

fn scorecard(a: &BenchArgs, backends: &[String], runs: &[OneResult], acc: &BTreeMap<String, Accuracy>) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    let _ = writeln!(s, "# Scorecard: Rust PDF backends\n");
    let _ = writeln!(
        s,
        "Generated by `pdfmedic bench` on {} CPUs. Each number is one isolated child process \
         (wall time, user+sys CPU, peak RSS from /proc). Regenerate with `scripts/bench.sh`.\n",
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0)
    );
    let _ = writeln!(s, "Files:\n");
    for f in &a.files {
        let size = std::fs::metadata(f).map(|m| m.len()).unwrap_or(0);
        let pages = runs.iter().find(|r| r.file == f.display().to_string() && r.pages > 0).map(|r| r.pages).unwrap_or(0);
        let _ = writeln!(s, "- `{}`: {} pages, {:.1} MB", f.display(), pages, size as f64 / 1e6);
    }

    // ---- setup ----
    let _ = writeln!(s, "\n## Setup and licensing\n");
    let _ = writeln!(s, "| Backend | Library | Native code | Setup | License | Concurrency model |");
    let _ = writeln!(s, "|---|---|---|---|---|---|");
    for b in backends {
        let i = setup_info(b);
        let lib = match b.as_str() {
            "pdfium" => "pdfium-render 0.9",
            "lopdf" => "lopdf 0.47 + hayro 0.9",
            "mupdf" => "mupdf 0.8",
            _ => "?",
        };
        let _ = writeln!(s, "| {b} | {lib} | {} | {} | {} | {} |", i.native, i.setup, i.license, i.thread_note);
    }

    // ---- performance per capability (1 thread, summed over files) ----
    let single: Vec<&OneResult> = runs.iter().filter(|r| r.threads == 1).collect();
    let _ = writeln!(s, "\n## Speed, CPU and memory (1 worker, all files)\n");
    let _ = writeln!(s, "ms/page = total wall / total pages. CPU% = CPU time / wall time. RSS = peak of any file.\n");
    let _ = writeln!(s, "| Capability | Backend | ms/page | CPU % | peak RSS MiB | failures |");
    let _ = writeln!(s, "|---|---|---:|---:|---:|---|");
    let mut speed: BTreeMap<(String, String), f64> = BTreeMap::new();
    let mut rss: BTreeMap<(String, String), f64> = BTreeMap::new();
    for cap in &a.caps {
        for b in backends {
            let rs: Vec<_> = single.iter().filter(|r| &r.cap == cap && &r.backend == b).collect();
            if rs.is_empty() {
                continue;
            }
            let ok: Vec<_> = rs.iter().filter(|r| r.status == "ok").collect();
            let pages: usize = ok.iter().map(|r| r.pages).sum();
            let wall: f64 = ok.iter().map(|r| r.wall_ms).sum();
            let cpu: f64 = ok.iter().map(|r| r.cpu_ms).sum();
            let peak = ok.iter().map(|r| r.peak_rss_kb).max().unwrap_or(0) as f64 / 1024.0;
            let failed_pages: usize = ok.iter().map(|r| r.failed_pages).sum();
            let bad: Vec<String> = rs
                .iter()
                .filter(|r| r.status != "ok")
                .map(|r| {
                    format!(
                        "{}: {}",
                        Path::new(&r.file).file_name().unwrap_or_default().to_string_lossy(),
                        r.status.replace('|', "/")
                    )
                })
                .collect();
            let mut fails = bad.join("; ");
            if failed_pages > 0 {
                if !fails.is_empty() {
                    fails.push_str("; ");
                }
                fails.push_str(&format!("{failed_pages} pages returned errors"));
            }
            let mspp = if pages > 0 { wall / pages as f64 } else { f64::NAN };
            if pages > 0 && bad.is_empty() {
                speed.insert((cap.clone(), b.clone()), mspp);
                rss.insert((cap.clone(), b.clone()), peak);
            }
            let _ = writeln!(
                s,
                "| {cap} | {b} | {} | {:.0} | {:.1} | {} |",
                if pages > 0 { format!("{mspp:.2}") } else { "–".into() },
                if wall > 0.0 { cpu / wall * 100.0 } else { 0.0 },
                peak,
                if fails.is_empty() { "–".into() } else { fails }
            );
        }
    }

    // ---- scaling ----
    let mut scaling: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    if a.threads.len() > 1 {
        let _ = writeln!(s, "\n## Thread scaling\n");
        let _ = writeln!(
            s,
            "Speed-up = wall(1 worker) / wall(N workers), summed over files, per capability. Each worker owns \
             its own backend instance and document handle.\n"
        );
        let hdr: Vec<String> = a.threads.iter().map(|t| format!("x{t}")).collect();
        let _ = writeln!(s, "| Capability | Backend | {} | CPU % at x{} |", hdr.join(" | "), a.threads.last().unwrap());
        let _ = writeln!(s, "|---|---|{}---:|", "---:|".repeat(a.threads.len()));
        for cap in a.caps.iter().filter(|c| *c != "pipeline") {
            for b in backends {
                let wall_at = |t: usize| -> Option<(f64, f64)> {
                    let rs: Vec<_> = runs.iter().filter(|r| &r.cap == cap && &r.backend == b && r.threads == t).collect();
                    if rs.is_empty() || rs.iter().any(|r| r.status != "ok") {
                        return None;
                    }
                    Some((rs.iter().map(|r| r.wall_ms).sum(), rs.iter().map(|r| r.cpu_ms).sum()))
                };
                let Some((w1, _)) = wall_at(1) else { continue };
                let mut cells = Vec::new();
                for &t in &a.threads {
                    match wall_at(t) {
                        Some((w, _)) => {
                            let sp = w1 / w;
                            cells.push(format!("{sp:.2}"));
                            if t == *a.threads.last().unwrap() {
                                scaling.entry(b.clone()).or_default().push(sp / t as f64);
                            }
                        }
                        None => cells.push("fail".into()),
                    }
                }
                let cpu_last = wall_at(*a.threads.last().unwrap())
                    .map(|(w, c)| format!("{:.0}", c / w * 100.0))
                    .unwrap_or_else(|| "–".into());
                let _ = writeln!(s, "| {cap} | {b} | {} | {cpu_last} |", cells.join(" | "));
            }
        }
    }

    // ---- accuracy ----
    let _ = writeln!(s, "\n## Accuracy\n");
    let _ = writeln!(
        s,
        "`profile` is checked against ground truth (`testdata/profile_expected.json`, 16 labelled pages: \
         language, script, scan, route, table/chart/seal counts, blank). The other columns have no absolute \
         truth on arbitrary PDFs: each is the backend's mean **agreement with the other backends** on the first \
         {} pages of every file (1.000 = identical). Text = bag-of-words F1; bbox = area-coverage F1 of text \
         line boxes (independent of how lines are split); render = share of pixels within 32 luma levels at \
         50 dpi; orient = same 0/90/180/270 verdict; metadata = same normalised field; images = image-count ratio.\n",
        a.accuracy_pages
    );
    let _ = writeln!(s, "| Backend | profile (ground truth) | text | bbox | render | orient | metadata | images |");
    let _ = writeln!(s, "|---|---:|---:|---:|---:|---:|---:|---:|");
    for b in backends {
        let x = acc.get(b).cloned().unwrap_or_default();
        let _ = writeln!(
            s,
            "| {b} | {} | {} | {} | {} | {} | {} | {} |",
            x.profile_ok.map(|(o, t)| format!("{o}/{t}")).unwrap_or_else(|| "–".into()),
            fmt_opt(x.text_f1),
            fmt_opt(x.bbox_f1),
            fmt_opt(x.render),
            fmt_opt(x.orient),
            fmt_opt(x.metadata),
            fmt_opt(x.images)
        );
    }

    // ---- weighted score ----
    let _ = writeln!(s, "\n## Weighted score (0-10)\n");
    let _ = writeln!(
        s,
        "Speed and memory: 10 x best / this, averaged over capabilities the backend completed (a failed \
         capability scores 0). Concurrency: 10 x mean parallel efficiency (speed-up / workers) at the largest \
         worker count. Accuracy: 10 x mean of the accuracy columns (profile as a ratio). Setup: judgement from \
         the setup table. Weights: accuracy 35, speed 25, memory 15, concurrency 15, setup 10.\n"
    );
    let _ = writeln!(s, "| Backend | Accuracy | Speed | Memory | Concurrency | Setup | **Total** |");
    let _ = writeln!(s, "|---|---:|---:|---:|---:|---:|---:|");
    let perf_caps: Vec<&String> = a.caps.iter().collect();
    let mut totals = Vec::new();
    for b in backends {
        let rel = |m: &BTreeMap<(String, String), f64>| -> f64 {
            let mut v = Vec::new();
            for cap in &perf_caps {
                let best = backends
                    .iter()
                    .filter_map(|o| m.get(&((*cap).clone(), o.clone())))
                    .cloned()
                    .fold(f64::INFINITY, f64::min);
                if !best.is_finite() {
                    continue;
                }
                v.push(m.get(&((*cap).clone(), b.clone())).map(|x| 10.0 * best / x.max(1e-9)).unwrap_or(0.0));
            }
            mean(&v).unwrap_or(0.0)
        };
        let sp = rel(&speed);
        let mem = rel(&rss);
        let conc = scaling.get(b).and_then(|v| mean(v)).map(|e| (e * 10.0).min(10.0)).unwrap_or(0.0);
        let x = acc.get(b).cloned().unwrap_or_default();
        let parts: Vec<f64> = [
            x.profile_ok.map(|(o, t)| o as f64 / t.max(1) as f64),
            x.text_f1,
            x.bbox_f1,
            x.render,
            x.orient,
            x.metadata,
            x.images,
        ]
        .into_iter()
        .flatten()
        .collect();
        let ac = mean(&parts).unwrap_or(0.0) * 10.0;
        let su = setup_info(b).setup_score;
        let total = 0.35 * ac + 0.25 * sp + 0.15 * mem + 0.15 * conc + 0.10 * su;
        totals.push((b.clone(), total));
        let _ = writeln!(s, "| {b} | {ac:.1} | {sp:.1} | {mem:.1} | {conc:.1} | {su:.1} | **{total:.1}** |");
    }
    totals.sort_by(|x, y| y.1.total_cmp(&x.1));
    if let Some((best, _)) = totals.first() {
        let _ = writeln!(s, "\nHighest weighted score on this run: **{best}**. See `Plan.md` section 19 for the reading of these numbers.");
    }
    s
}
