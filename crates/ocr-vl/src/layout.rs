//! Layout-first page parsing, the way PaddleX runs PaddleOCR-VL: PP-DocLayout (CPU, ONNX) finds
//! regions in reading order, each region is cropped and sent to the VL model with the prompt
//! for its class, all regions of a page in flight at once.
//!
//! | layout class | prompt | output |
//! |---|---|---|
//! | `table` | `Table Recognition:` | OTSL -> [`TableData`] + Markdown |
//! | `chart` | `Chart Recognition:` | text (Markdown table) |
//! | `display_formula`, standalone `inline_formula` | `Formula Recognition:` | LaTeX |
//! | `seal` | `Seal Recognition:` | text |
//! | `image`, `header_image`, `footer_image` | none | figure region |
//! | everything else (`text`, titles, header/footer, footnotes, ...) | `OCR:` | text |
//!
//! Regions mostly inside a table, chart, image or seal are dropped (the parent region is read
//! whole), as are inline formulas inside text (the VL model writes inline LaTeX in the text).

use crate::{otsl::parse_otsl, ve, DetCache, RotationProbe, VlClient, VlTask, VL_MODEL_TAG};
use oar_ocr::predictors::LayoutDetectionPredictor;
use ocr_oar::OarEngine;
use pipeline_core::image::{imageops, RgbImage};
use pipeline_core::{BBox, OcrEngine, OcrLine, OcrOutput, OcrRegion, Result, TableData};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct LayoutConfig {
    /// PP-DocLayout ONNX file.
    pub model_path: PathBuf,
    /// oar-ocr model config name (`pp_doclayoutv3`, `pp_doclayoutv2`, `pp_doclayout_plus_l`, ...).
    pub model_name: String,
    /// Token budget per region (tables are long: a 15x13 table is ~700 tokens).
    pub max_tokens: u32,
    /// Pixels added around each region crop.
    pub pad_px: u32,
}

impl LayoutConfig {
    pub fn new(model_path: impl Into<PathBuf>) -> Self {
        Self { model_path: model_path.into(), model_name: "pp_doclayoutv3".into(), max_tokens: 4096, pad_px: 4 }
    }
}

/// Prompt for a layout class; `None` = not sent to the VL model.
pub fn prompt_for(label: &str) -> Option<&'static str> {
    match label {
        "table" => Some("Table Recognition:"),
        "chart" => Some("Chart Recognition:"),
        "display_formula" | "inline_formula" | "formula" => Some("Formula Recognition:"),
        "seal" => Some("Seal Recognition:"),
        "image" | "header_image" | "footer_image" | "figure" => None,
        _ => Some("OCR:"),
    }
}

fn is_container(label: &str) -> bool {
    matches!(label, "table" | "chart" | "image" | "header_image" | "footer_image" | "figure" | "seal")
}

fn area(b: &BBox) -> f32 {
    b.width().max(0.0) * b.height().max(0.0)
}

/// Share of `a` covered by `b`.
fn covered(a: &BBox, b: &BBox) -> f32 {
    let i = BBox { x0: a.x0.max(b.x0), y0: a.y0.max(b.y0), x1: a.x1.min(b.x1), y1: a.y1.min(b.y1) };
    if i.x1 <= i.x0 || i.y1 <= i.y0 {
        return 0.0;
    }
    area(&i) / area(a).max(1e-6)
}

/// Drop regions read as part of another one; keeps order.
pub fn filter_regions(regs: Vec<(String, BBox)>) -> Vec<(String, BBox)> {
    let keep: Vec<bool> = regs
        .iter()
        .enumerate()
        .map(|(i, (label, b))| {
            !regs.iter().enumerate().any(|(j, (l2, b2))| {
                i != j
                    && area(b2) > area(b)
                    && ((is_container(l2) && covered(b, b2) >= 0.8)
                        || (label == "inline_formula" && !is_container(l2) && covered(b, b2) >= 0.5))
            })
        })
        .collect();
    regs.into_iter().zip(keep).filter(|(_, k)| *k).map(|(r, _)| r).collect()
}

/// Strip `\[ \]`, `$$ $$`, `\( \)` and `$ $` delimiters around a formula.
pub fn strip_math(s: &str) -> String {
    let t = s.trim();
    for (a, b) in [("\\[", "\\]"), ("$$", "$$"), ("\\(", "\\)"), ("$", "$")] {
        if t.len() >= a.len() + b.len() && t.starts_with(a) && t.ends_with(b) {
            return t[a.len()..t.len() - b.len()].trim().to_string();
        }
    }
    t.to_string()
}

/// PP-DocLayout + PaddleOCR-VL per region.
pub struct VlLayoutEngine {
    layout: LayoutDetectionPredictor,
    client: VlClient,
    cpu: Arc<OarEngine>,
    probe: RotationProbe,
    cfg: LayoutConfig,
}

impl VlLayoutEngine {
    /// `cpu` is used for the rotation probe and to read text regions the server failed on.
    pub fn new(cfg: LayoutConfig, cpu: OarEngine, client: VlClient) -> Result<Self> {
        if !cfg.model_path.exists() {
            return Err(ve(format!("layout model not found: {}", cfg.model_path.display())));
        }
        let layout = LayoutDetectionPredictor::builder()
            .model_name(&cfg.model_name)
            .build(cfg.model_path.to_string_lossy().as_ref())
            .map_err(ve)?;
        let cpu = Arc::new(cpu);
        let probe =
            RotationProbe { cpu: cpu.clone(), cache: Arc::new(DetCache::default()), max_lines: 4, max_aspect: 12 };
        Ok(Self { layout, client, cpu, probe, cfg })
    }

    /// Layout regions (label, box in pixels) in reading order, after filtering.
    pub fn regions(&self, img: &RgbImage) -> Result<Vec<(String, BBox)>> {
        let out = self.layout.predict(vec![img.clone()]).map_err(ve)?;
        let (w, h) = (img.width() as f32, img.height() as f32);
        let mut regs: Vec<(String, BBox)> = out
            .elements
            .into_iter()
            .next()
            .unwrap_or_default()
            .into_iter()
            .map(|e| {
                let b = BBox {
                    x0: e.bbox.x_min().clamp(0.0, w),
                    y0: e.bbox.y_min().clamp(0.0, h),
                    x1: e.bbox.x_max().clamp(0.0, w),
                    y1: e.bbox.y_max().clamp(0.0, h),
                };
                (e.element_type, b)
            })
            .filter(|(_, b)| b.width() >= 2.0 && b.height() >= 2.0)
            .collect();
        if !out.is_reading_order_sorted {
            regs.sort_by(|a, b| a.1.y0.partial_cmp(&b.1.y0).unwrap().then(a.1.x0.partial_cmp(&b.1.x0).unwrap()));
        }
        Ok(filter_regions(regs))
    }

    fn crop(&self, img: &RgbImage, b: &BBox) -> RgbImage {
        let p = self.cfg.pad_px as f32;
        let x0 = (b.x0 - p).max(0.0) as u32;
        let y0 = (b.y0 - p).max(0.0) as u32;
        let x1 = ((b.x1 + p).min(img.width() as f32) as u32).max(x0 + 1);
        let y1 = ((b.y1 + p).min(img.height() as f32) as u32).max(y0 + 1);
        imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image()
    }
}

impl OcrEngine for VlLayoutEngine {
    fn name(&self) -> String {
        format!("pp-doclayout[{}]+paddleocr-vl[{}]", self.cfg.model_name, self.client.model())
    }

    fn recognize(&self, img: &RgbImage) -> Result<OcrOutput> {
        let t = Instant::now();
        let regs = self.regions(img)?;
        let crops: Vec<RgbImage> = regs.iter().map(|(_, b)| self.crop(img, b)).collect();
        let detect_ms = t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let tasks: Vec<Option<VlTask>> = regs
            .iter()
            .zip(&crops)
            .map(|((label, _), c)| {
                prompt_for(label).map(|prompt| VlTask { img: c, prompt, max_tokens: self.cfg.max_tokens, margin: 0.0 })
            })
            .collect();
        let results = self.client.run_many(&tasks);

        let mut regions = Vec::with_capacity(regs.len());
        let mut lines = Vec::new();
        let mut failed = Vec::new();
        for (i, ((label, bbox), res)) in regs.into_iter().zip(results).enumerate() {
            let (mut text, mut confidence, mut model) = (String::new(), None, VL_MODEL_TAG.to_string());
            match res {
                None => {}
                Some(Ok((t, c))) => {
                    text = t;
                    confidence = Some(c);
                }
                Some(Err(e)) => {
                    failed.push(format!("{label}: {e}"));
                    // Text-like regions: CPU OCR of the crop. Tables/formulas/charts stay empty.
                    if prompt_for(&label) == Some("OCR:") {
                        let o = self.cpu.recognize(&crops[i])?;
                        text = o.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join(" ");
                        let n: usize = o.lines.iter().map(|l| l.text.len()).sum();
                        confidence = (n > 0).then(|| {
                            o.lines.iter().map(|l| l.confidence * l.text.len() as f32).sum::<f32>() / n as f32
                        });
                        model = "general".into();
                    }
                }
            }
            let mut table: Option<TableData> = None;
            match label.as_str() {
                "table" => {
                    if let Some(t) = parse_otsl(&text) {
                        text = t.to_markdown();
                        table = Some(t);
                    }
                }
                l if prompt_for(l) == Some("Formula Recognition:") => text = strip_math(&text),
                _ => {}
            }
            if let Some(c) = confidence.filter(|_| !text.is_empty()) {
                lines.push(OcrLine { text: text.clone(), bbox, confidence: c, model: model.clone() });
            }
            regions.push(OcrRegion { label, bbox, text, confidence, table });
        }
        if !failed.is_empty() {
            eprintln!("warning: {} region(s) not read by PaddleOCR-VL: {}", failed.len(), failed[0]);
        }
        let recognize_ms = t.elapsed().as_secs_f64() * 1000.0;
        Ok(OcrOutput { lines, regions, detect_ms, recognize_ms })
    }

    fn rotation_judge(&self) -> Option<&dyn OcrEngine> {
        Some(&self.probe)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(x0: f32, y0: f32, x1: f32, y1: f32) -> BBox {
        BBox { x0, y0, x1, y1 }
    }

    #[test]
    fn prompts() {
        assert_eq!(prompt_for("table"), Some("Table Recognition:"));
        assert_eq!(prompt_for("display_formula"), Some("Formula Recognition:"));
        assert_eq!(prompt_for("paragraph_title"), Some("OCR:"));
        assert_eq!(prompt_for("image"), None);
    }

    #[test]
    fn nested_regions_are_dropped() {
        let regs = vec![
            ("text".to_string(), b(0.0, 0.0, 100.0, 50.0)),
            ("inline_formula".to_string(), b(10.0, 10.0, 20.0, 20.0)), // inside text: dropped
            ("table".to_string(), b(0.0, 100.0, 100.0, 200.0)),
            ("text".to_string(), b(10.0, 110.0, 50.0, 120.0)), // inside table: dropped
            ("inline_formula".to_string(), b(0.0, 300.0, 30.0, 320.0)), // standalone: kept
        ];
        let kept: Vec<String> = filter_regions(regs).into_iter().map(|r| r.0).collect();
        assert_eq!(kept, vec!["text", "table", "inline_formula"]);
    }

    #[test]
    fn math_delimiters() {
        assert_eq!(strip_math(r"\[a+b\]"), "a+b");
        assert_eq!(strip_math("$$ x $$"), "x");
        assert_eq!(strip_math("x^2"), "x^2");
    }
}
