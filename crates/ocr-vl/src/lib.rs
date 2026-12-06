//! GPU OCR through PaddleOCR-VL served by vLLM (OpenAI-compatible `/v1/chat/completions`).
//!
//! PaddleOCR-VL returns text, not positions, and every block in the document model needs a box.
//! So line *detection* stays on the CPU (PP-OCRv5 det via [`ocr_oar`], ~0.2 s/page) and the
//! line crops are *read* by the VL model on the GPU, many requests in flight so vLLM can batch
//! them. Confidence per line is the geometric mean of the generated tokens' probabilities
//! (`exp(mean logprob)`); it is not on the same scale as PP-OCR's recognizer scores.
//!
//! Modes ([`VlMode`]):
//! * `Full`: every detected line is read by the VL model.
//! * `Fallback { below }`: the CPU recognizer cascade reads every line first; only lines under
//!   `below` confidence go to the GPU. Cheap on clean scans, VL quality on hard lines.
//!
//! Rotation: PaddleOCR-VL reads upside-down and sideways lines correctly and with ~0.99
//! confidence, so its scores cannot drive the stage's rotation search (measured: 6/41 eval pages
//! kept a 180/270 degree page, lines in reverse order, 46% CER). [`VlEngine`] therefore offers a
//! [`rotation_judge`](OcrEngine::rotation_judge): the CPU recognizer on the longest detected lines
//! only, whose confidence does collapse on rotated text.
//!
//! Lines whose VL request still fails after retries keep (or get) the CPU reading, so a server
//! outage degrades quality instead of failing the document; the count is reported on stderr and
//! visible per page in `OcrInfo.models`.

use base64::Engine as _;
use ocr_oar::{assemble_lines, Detection, LineRead, OarEngine};
use pipeline_core::image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use pipeline_core::{Error, OcrEngine, OcrLine, OcrOutput, OrientationGuess, Result};
use serde_json::{json, Value};
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod layout;
mod otsl;
pub use layout::{LayoutConfig, VlLayoutEngine};
pub use otsl::parse_otsl;

/// Model tag recorded on lines read by the VL model.
pub const VL_MODEL_TAG: &str = "paddleocr-vl";

fn ve<E: std::fmt::Display>(e: E) -> Error {
    Error::Backend(format!("paddleocr-vl: {e}"))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VlMode {
    Full,
    Fallback { below: f32 },
}

#[derive(Debug, Clone)]
pub struct VlConfig {
    /// Server root, e.g. `http://10.0.0.5:8118` (a trailing `/v1` is accepted too).
    pub base_url: String,
    pub api_key: Option<String>,
    /// `user:password` for a reverse proxy that asks for HTTP Basic authentication in front of the
    /// server (`www-authenticate: Basic`). Takes the `Authorization` header over `api_key`.
    pub basic_auth: Option<String>,
    /// Served model name; `None` = first model listed by `GET /v1/models`.
    pub model: Option<String>,
    /// Task prompt. PaddleOCR-VL tasks: `OCR:`, `Table Recognition:`, `Formula Recognition:`,
    /// `Chart Recognition:`.
    pub prompt: String,
    /// Requests in flight per page. vLLM batches them on the GPU.
    pub concurrency: usize,
    pub timeout: Duration,
    /// Attempts per line before giving up on the GPU for it.
    pub attempts: u32,
    pub max_tokens: u32,
    /// White margin around each line crop, as a fraction of the crop height.
    pub margin: f32,
}

impl VlConfig {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: None,
            basic_auth: None,
            model: None,
            prompt: "OCR:".into(),
            concurrency: 32,
            timeout: Duration::from_secs(60),
            attempts: 2,
            max_tokens: 512,
            margin: 0.25,
        }
    }
}

/// Per-input result of [`VlClient::read_many`]: `None` = not sent.
pub type ReadResult = Option<Result<(String, f32)>>;

/// Thin blocking client for one PaddleOCR-VL vLLM server.
pub struct VlClient {
    agent: ureq::Agent,
    api: String,
    /// Full `Authorization` header value, when the server or its proxy needs one.
    auth: Option<String>,
    model: String,
    cfg: VlConfig,
}

impl VlClient {
    /// Connects, checks the server and resolves the model name.
    pub fn new(cfg: VlConfig) -> Result<Self> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(cfg.timeout))
            .max_idle_connections_per_host(cfg.concurrency.max(1))
            .build()
            .into();
        let root = cfg.base_url.trim_end_matches('/');
        let api = if root.ends_with("/v1") { root.to_string() } else { format!("{root}/v1") };
        let auth = match (&cfg.basic_auth, &cfg.api_key) {
            (Some(b), _) => Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(b))),
            (None, Some(k)) => Some(format!("Bearer {k}")),
            _ => None,
        };
        let mut c = Self { agent, api, auth, model: String::new(), cfg };
        let models: Value = c.get("/models")?;
        let served: Vec<String> = models["data"]
            .as_array()
            .map(|a| a.iter().filter_map(|m| m["id"].as_str().map(String::from)).collect())
            .unwrap_or_default();
        c.model = match &c.cfg.model {
            Some(m) if served.is_empty() || served.contains(m) => m.clone(),
            Some(m) => return Err(ve(format!("model `{m}` not served; server has {served:?}"))),
            None => served.into_iter().next().ok_or_else(|| ve("server lists no models"))?,
        };
        Ok(c)
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    fn get(&self, path: &str) -> Result<Value> {
        let mut req = self.agent.get(format!("{}{path}", self.api));
        if let Some(a) = &self.auth {
            req = req.header("Authorization", a);
        }
        let hint = |e: &ureq::Error| {
            let m = e.to_string();
            if m.contains("401") || m.contains("403") {
                " (the server wants credentials: --vl-api-key for a Bearer token, or --vl-basic-auth user:password for HTTP Basic)"
            } else {
                ""
            }
        };
        req.call()
            .map_err(|e| ve(format!("GET {}{path}: {e}{}", self.api, hint(&e))))?
            .body_mut()
            .read_json()
            .map_err(ve)
    }

    /// Read one line crop with the configured prompt. Returns (text with whitespace collapsed,
    /// confidence 0..1).
    pub fn read(&self, img: &RgbImage) -> Result<(String, f32)> {
        let (t, c) = self.run(&self.line_task(img))?;
        Ok((collapse_ws(&t), c))
    }

    fn line_task<'a>(&'a self, img: &'a RgbImage) -> VlTask<'a> {
        VlTask { img, prompt: &self.cfg.prompt, max_tokens: self.cfg.max_tokens, margin: self.cfg.margin }
    }

    /// Run one request. Returns (raw text, confidence 0..1).
    pub fn run(&self, task: &VlTask) -> Result<(String, f32)> {
        let mut png = Vec::new();
        DynamicImage::ImageRgb8(pad_white(task.img, task.margin))
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .map_err(ve)?;
        let url = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&png));
        let body = json!({
            "model": self.model,
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": url}},
                {"type": "text", "text": task.prompt},
            ]}],
            "temperature": 0.0,
            "max_tokens": task.max_tokens,
            "logprobs": true,
        });
        let mut last = None;
        for _ in 0..self.cfg.attempts.max(1) {
            let mut req = self.agent.post(format!("{}/chat/completions", self.api));
            if let Some(a) = &self.auth {
                req = req.header("Authorization", a);
            }
            match req.send_json(&body).and_then(|mut r| r.body_mut().read_json::<Value>()) {
                Ok(v) => return parse_completion(&v),
                Err(e) => last = Some(e),
            }
        }
        Err(ve(last.map(|e| e.to_string()).unwrap_or_default()))
    }

    /// Read many line crops concurrently with the configured prompt. Same order as input;
    /// `None` inputs give `None`.
    pub fn read_many(&self, imgs: &[Option<&RgbImage>]) -> Vec<ReadResult> {
        let tasks: Vec<Option<VlTask>> = imgs.iter().map(|i| i.map(|img| self.line_task(img))).collect();
        self.run_many(&tasks)
            .into_iter()
            .map(|r| r.map(|r| r.map(|(t, c)| (collapse_ws(&t), c))))
            .collect()
    }

    /// Run many requests concurrently (`concurrency` in flight, so vLLM batches them on the
    /// GPU). Same order as input; `None` inputs give `None`. Raw text.
    pub fn run_many(&self, tasks: &[Option<VlTask>]) -> Vec<ReadResult> {
        let out: Mutex<Vec<ReadResult>> = Mutex::new((0..tasks.len()).map(|_| None).collect());
        let next = AtomicUsize::new(0);
        let workers = self.cfg.concurrency.max(1).min(tasks.len());
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= tasks.len() {
                        break;
                    }
                    if let Some(t) = &tasks[i] {
                        let r = self.run(t);
                        out.lock().unwrap()[i] = Some(r);
                    }
                });
            }
        });
        out.into_inner().unwrap()
    }
}

/// One request: an image and the task prompt for it.
pub struct VlTask<'a> {
    pub img: &'a RgbImage,
    /// PaddleOCR-VL task prompt (`OCR:`, `Table Recognition:`, ...).
    pub prompt: &'a str,
    pub max_tokens: u32,
    /// White margin around the image, as a fraction of its height.
    pub margin: f32,
}

fn collapse_ws(t: &str) -> String {
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Text (trimmed) and confidence from a chat completion.
fn parse_completion(v: &Value) -> Result<(String, f32)> {
    let choice = &v["choices"][0];
    let text = choice["message"]["content"]
        .as_str()
        .ok_or_else(|| ve(format!("unexpected response: {v}")))?;
    let text = text.trim().to_string();
    let lps: Vec<f64> = choice["logprobs"]["content"]
        .as_array()
        .map(|a| a.iter().filter_map(|t| t["logprob"].as_f64()).collect())
        .unwrap_or_default();
    // No logprobs from the server: unknown, report a neutral value rather than certainty.
    let conf = if lps.is_empty() { 0.9 } else { (lps.iter().sum::<f64>() / lps.len() as f64).exp() as f32 };
    Ok((text, conf.clamp(0.0, 1.0)))
}

fn pad_white(img: &RgbImage, margin: f32) -> RgbImage {
    let m = (img.height() as f32 * margin).round() as u32;
    if m == 0 {
        return img.clone();
    }
    let mut out = RgbImage::from_pixel(img.width() + 2 * m, img.height() + 2 * m, Rgb([255, 255, 255]));
    pipeline_core::image::imageops::overlay(&mut out, img, m as i64, m as i64);
    out
}

/// Line detections of the last few images, so the GPU read of the rotation the probe picked
/// does not run detection again. Keyed by a hash of the pixels.
#[derive(Default)]
struct DetCache(Mutex<Vec<(u64, Arc<Detection>)>>);

impl DetCache {
    const KEEP: usize = 4; // one per rotation tried

    fn key(img: &RgbImage) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (img.width(), img.height()).hash(&mut h);
        img.as_raw().hash(&mut h);
        h.finish()
    }

    fn detect(&self, cpu: &OarEngine, img: &RgbImage) -> Result<Arc<Detection>> {
        let k = Self::key(img);
        if let Some((_, d)) = self.0.lock().unwrap().iter().find(|(kk, _)| *kk == k) {
            return Ok(d.clone());
        }
        let d = Arc::new(cpu.detect(img)?);
        let mut c = self.0.lock().unwrap();
        if c.len() >= Self::KEEP {
            c.remove(0);
        }
        c.push((k, d.clone()));
        Ok(d)
    }
}

/// Cheap CPU reading used only to judge page rotation: detection plus the CPU recognizer on
/// the `max_lines` widest line crops.
pub struct RotationProbe {
    cpu: Arc<OarEngine>,
    cache: Arc<DetCache>,
    pub max_lines: usize,
    /// Probe crops are cut to at most this width:height ratio.
    pub max_aspect: u32,
}

impl OcrEngine for RotationProbe {
    fn name(&self) -> String {
        format!("rotation-probe[{} lines]", self.max_lines)
    }

    fn recognize(&self, img: &RgbImage) -> Result<OcrOutput> {
        let t = Instant::now();
        let det = self.cache.detect(&self.cpu, img)?;
        let detect_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        let mut idx: Vec<usize> = (0..det.crops.len()).filter(|&i| det.crops[i].is_some()).collect();
        idx.sort_by_key(|&i| std::cmp::Reverse(det.boxes[i].width().max(det.boxes[i].height()) as u32));
        idx.truncate(self.max_lines);
        idx.sort_unstable();
        // Recognition cost grows with crop width; the start of a line (~15-20 characters) is
        // enough to tell upright from rotated text.
        let crops: Vec<Option<RgbImage>> = idx
            .iter()
            .map(|&i| {
                det.crops[i].as_ref().map(|c| {
                    let w = c.width().min(c.height() * self.max_aspect);
                    pipeline_core::image::imageops::crop_imm(c, 0, 0, w, c.height()).to_image()
                })
            })
            .collect();
        let boxes: Vec<_> = idx.iter().map(|&i| det.boxes[i]).collect();
        let reads = self.cpu.recognize_crops(&crops)?;
        let recognize_ms = t.elapsed().as_secs_f64() * 1000.0;
        // Unreadable lines stay in, with confidence 0: on a rotated page the widest lines often
        // read as nothing at all, and an empty output would look like a blank page (no retry).
        let lines = boxes
            .iter()
            .zip(reads)
            .map(|(b, r)| OcrLine {
                text: if r.confidence < 0.0 { String::new() } else { r.text },
                bbox: *b,
                confidence: r.confidence.max(0.0),
                model: r.model,
            })
            .collect();
        Ok(OcrOutput { lines, detect_ms, recognize_ms, ..Default::default() })
    }
}

/// OCR engine: CPU line detection + PaddleOCR-VL reading on the GPU.
pub struct VlEngine {
    cpu: Arc<OarEngine>,
    cache: Arc<DetCache>,
    probe: RotationProbe,
    client: VlClient,
    mode: VlMode,
    failed: AtomicUsize,
}

impl VlEngine {
    /// `cpu` provides detection, the rotation probe and (in fallback mode or after GPU errors)
    /// recognition.
    pub fn new(cpu: OarEngine, client: VlClient, mode: VlMode) -> Self {
        let cpu = Arc::new(cpu);
        let cache = Arc::new(DetCache::default());
        let probe = RotationProbe { cpu: cpu.clone(), cache: cache.clone(), max_lines: 4, max_aspect: 12 };
        Self { cpu, cache, probe, client, mode, failed: AtomicUsize::new(0) }
    }

    /// Lines whose GPU read failed so far (they kept the CPU reading).
    pub fn failed_lines(&self) -> usize {
        self.failed.load(Ordering::Relaxed)
    }
}

impl OcrEngine for VlEngine {
    fn name(&self) -> String {
        match self.mode {
            VlMode::Full => format!("paddleocr-vl[{}]+pp-ocrv5-det", self.client.model()),
            VlMode::Fallback { below } => {
                format!("{}>paddleocr-vl[{}]@<{below}", self.cpu.name(), self.client.model())
            }
        }
    }

    fn recognize(&self, img: &RgbImage) -> Result<OcrOutput> {
        let t = Instant::now();
        let det = self.cache.detect(&self.cpu, img)?;
        let detect_ms = t.elapsed().as_secs_f64() * 1000.0;

        let t = Instant::now();
        let mut reads: Vec<LineRead> = match self.mode {
            VlMode::Full => vec![LineRead::none(); det.crops.len()],
            VlMode::Fallback { .. } => self.cpu.recognize_crops(&det.crops)?,
        };
        let send: Vec<Option<&RgbImage>> = det
            .crops
            .iter()
            .zip(&reads)
            .map(|(c, r)| match self.mode {
                VlMode::Full => c.as_ref(),
                VlMode::Fallback { below } => c.as_ref().filter(|_| r.confidence < below),
            })
            .collect();
        let mut failed: Vec<usize> = Vec::new();
        let mut first_err = None;
        for (i, res) in self.client.read_many(&send).into_iter().enumerate() {
            match res {
                None => {}
                Some(Ok((text, conf))) if !text.is_empty() => {
                    reads[i] = LineRead { text, confidence: conf, model: VL_MODEL_TAG.into() };
                }
                Some(Ok(_)) => {} // VL saw nothing: keep the CPU reading (if any)
                Some(Err(e)) => {
                    first_err.get_or_insert(e);
                    failed.push(i);
                }
            }
        }
        if !failed.is_empty() {
            self.failed.fetch_add(failed.len(), Ordering::Relaxed);
            eprintln!(
                "warning: {} line(s) not read by PaddleOCR-VL ({}); using CPU recognizer",
                failed.len(),
                first_err.map(|e| e.to_string()).unwrap_or_default()
            );
            if self.mode == VlMode::Full {
                let crops: Vec<Option<RgbImage>> = failed.iter().map(|&i| det.crops[i].clone()).collect();
                for (k, r) in self.cpu.recognize_crops(&crops)?.into_iter().enumerate() {
                    reads[failed[k]] = r;
                }
            }
        }
        let recognize_ms = t.elapsed().as_secs_f64() * 1000.0;
        Ok(OcrOutput { lines: assemble_lines(&det.boxes, &reads), detect_ms, recognize_ms, ..Default::default() })
    }

    fn rotation_judge(&self) -> Option<&dyn OcrEngine> {
        Some(&self.probe)
    }

    fn page_orientation(&self, img: &RgbImage) -> Result<Option<OrientationGuess>> {
        self.cpu.page_orientation(img)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confidence_is_geometric_mean_of_token_probs() {
        let v = json!({"choices": [{"message": {"content": "Hello\n world "},
            "logprobs": {"content": [{"logprob": 0.0}, {"logprob": (0.5f64).ln()}]}}]});
        let (t, c) = parse_completion(&v).unwrap();
        assert_eq!(collapse_ws(&t), "Hello world");
        assert!((c - 0.5f32.sqrt()).abs() < 1e-4);
    }

    #[test]
    fn missing_logprobs_gives_neutral_confidence() {
        let v = json!({"choices": [{"message": {"content": "x"}}]});
        assert_eq!(parse_completion(&v).unwrap().1, 0.9);
    }

    #[test]
    fn bad_response_is_an_error() {
        assert!(parse_completion(&json!({"error": "boom"})).is_err());
    }

    #[test]
    fn margin_padding() {
        let p = pad_white(&RgbImage::new(100, 20), 0.25);
        assert_eq!((p.width(), p.height()), (110, 30));
    }
}
