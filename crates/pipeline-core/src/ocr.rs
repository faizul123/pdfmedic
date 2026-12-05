//! OCR engine abstraction. Engines work on a rendered page image and return text lines
//! with boxes in *image pixels*; the OCR stage maps them back to PDF points.

use crate::{BBox, Result, TableData};
use image::RgbImage;

/// One recognized text line.
#[derive(Debug, Clone)]
pub struct OcrLine {
    pub text: String,
    /// Box in pixels of the image given to the engine (top-left origin).
    pub bbox: BBox,
    /// Recognizer confidence 0..1.
    pub confidence: f32,
    /// Name of the recognizer that produced the text (e.g. `general`, `arabic`).
    pub model: String,
}

/// One layout region read as a whole (layout-first engines such as PaddleOCR-VL with
/// PP-DocLayout).
#[derive(Debug, Clone)]
pub struct OcrRegion {
    /// Layout class: `text`, `paragraph_title`, `doc_title`, `table`, `chart`,
    /// `display_formula`, `image`, `header`, `footer`, ...
    pub label: String,
    /// Box in pixels of the image given to the engine.
    pub bbox: BBox,
    /// Recognized content: text, LaTeX (formulas), Markdown (tables, charts); empty for images.
    pub text: String,
    /// Recognizer confidence 0..1, when the region was read.
    pub confidence: Option<f32>,
    pub table: Option<TableData>,
}

#[derive(Debug, Clone, Default)]
pub struct OcrOutput {
    /// In reading order (top to bottom, then left to right). Layout engines also give one line
    /// per read region here, so page statistics work the same way.
    pub lines: Vec<OcrLine>,
    /// Layout regions in reading order. When non-empty, the OCR stage builds blocks from these
    /// instead of grouping `lines`.
    pub regions: Vec<OcrRegion>,
    pub detect_ms: f64,
    pub recognize_ms: f64,
}

/// Page rotation as seen by an orientation classifier.
#[derive(Debug, Clone, Copy)]
pub struct OrientationGuess {
    /// Clockwise rotation (0, 90, 180, 270) that makes the page upright.
    pub correction_cw: u16,
    /// Score of the winning class.
    pub confidence: f32,
    /// Winning score minus the runner-up: the reliable signal (absolute scores are low even
    /// when the answer is right).
    pub margin: f32,
}

pub trait OcrEngine {
    fn name(&self) -> String;
    /// Detect text lines and recognize them.
    fn recognize(&self, img: &RgbImage) -> Result<OcrOutput>;
    /// An engine to search page rotation with, when this engine's confidence does not drop on
    /// rotated text (VL models read upside-down lines correctly and confidently, so they cannot
    /// tell 0 from 180 degrees). The OCR stage picks the rotation with the judge, then reads the
    /// upright image with [`OcrEngine::recognize`]. `None` = this engine judges itself.
    fn rotation_judge(&self) -> Option<&dyn OcrEngine> {
        None
    }
    /// Whole-page orientation, when the engine has a classifier for it.
    fn page_orientation(&self, _img: &RgbImage) -> Result<Option<OrientationGuess>> {
        Ok(None)
    }
}
