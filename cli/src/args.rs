//! Command-line definition. Everything a user or another program needs to know about an option
//! is in its doc comment, `value_parser`, `default_value` and `env`; `pdfmedic describe` exports
//! it as JSON from this same definition, so help and machine description cannot drift apart.

use clap::{Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use std::path::PathBuf;

pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("PDFMEDIC_GIT_REV"), ")");

const ABOUT: &str = "Pre-flight router for PDFs: triage every page, then skip it, extract it, or OCR it";

const LONG_ABOUT: &str = "\
pdfmedic looks at every page of a PDF first, cheaply, and decides what the page needs: skip it, \
extract text with Rust, or send it to OCR. The result is one document with page numbers, bounding \
boxes and a confidence on every block, exported as JSON (full detail) or Markdown.

OCR engines: `cpu` (PaddleOCR PP-OCRv5 on this machine), `vl` / `fallback` (PaddleOCR-VL on a GPU \
server over the vLLM OpenAI API) and `vl-layout` (layout model finds regions, the GPU reads each \
with the right prompt: tables with cell structure, formulas as LaTeX, headings).";

const AFTER_HELP: &str = "\
EXAMPLES:
  pdfmedic run report.pdf --out out                          extract text, write out/report.json + .md
  pdfmedic run scan.pdf --ocr --pixels                       OCR scanned pages on the CPU
  pdfmedic run scan.pdf --ocr-engine vl --vl-url http://gpu:8118
  pdfmedic run paper.pdf --ocr-engine vl-layout --ocr-all    tables and formulas through the GPU
  pdfmedic run a.pdf --message-format json                   one JSON result object on stdout
  pdfmedic profile big.pdf --pages 1-50                      fast triage table, no rendering
  pdfmedic doctor                                            check PDFium, models, GPU server
  pdfmedic describe                                          every option as JSON (for tools)

EXIT CODES:
  0 ok   1 failure   2 usage   3 bad input   4 missing component (see `doctor`)   5 GPU server

ENVIRONMENT:
  PDFIUM_LIB_DIR  OCR_MODELS_DIR  LAYOUT_MODEL  PADDLE_VL_URL  PADDLE_VL_API_KEY  PADDLE_VL_BASIC_AUTH  PADDLE_VL_MODEL
  PDFMEDIC_HOME (data dir)  PDFMEDIC_MESSAGE_FORMAT (human|json)";

#[derive(Parser)]
#[command(
    name = "pdfmedic",
    version = VERSION,
    about = ABOUT,
    long_about = LONG_ABOUT,
    after_long_help = AFTER_HELP,
    propagate_version = true,
    arg_required_else_help = true
)]
pub struct Cli {
    /// `human` prints readable text on stdout. `json` prints exactly one JSON object on stdout
    /// (the result, or `{"ok":false,"error":...}`) and sends progress and warnings to stderr.
    #[arg(long, global = true, value_enum, default_value = "human", env = "PDFMEDIC_MESSAGE_FORMAT")]
    pub message_format: MessageFormat,
    /// Suppress progress and informational messages on stderr (errors still print).
    #[arg(short, long, global = true)]
    pub quiet: bool,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MessageFormat {
    Human,
    Json,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Run the pipeline on a PDF and write JSON and/or Markdown.
    #[command(after_help = "Writes <out>/<name>.json and <out>/<name>.md (and <out>/assets/ with --save-images).")]
    Run {
        /// PDF file to process.
        #[arg(value_name = "PDF", value_hint = clap::ValueHint::FilePath, help_heading = "Input")]
        pdf: PathBuf,
        /// Output formats, comma separated.
        #[arg(long, default_value = "json,md", value_delimiter = ',', value_parser = ["json", "md"], help_heading = "Output")]
        format: Vec<String>,
        /// Output directory (created if missing).
        #[arg(long, default_value = "out", value_hint = clap::ValueHint::DirPath, help_heading = "Output")]
        out: PathBuf,
        /// Save page images and extracted figures under <out>/assets.
        #[arg(long, help_heading = "Output")]
        save_images: bool,
        /// Add bbox / geometry HTML comments to the Markdown.
        #[arg(long, help_heading = "Output")]
        with_provenance: bool,

        /// PDF library to use. `lopdf` is pure Rust; `mupdf` needs a build with `--features mupdf`.
        #[arg(long, default_value = "pdfium", value_parser = ["pdfium", "lopdf", "mupdf"], help_heading = "PDF engine")]
        backend: String,
        /// Directory with libpdfium.so. Default: searched (see `doctor`).
        #[arg(long, env = "PDFIUM_LIB_DIR", value_hint = clap::ValueHint::DirPath, help_heading = "PDF engine")]
        pdfium_dir: Option<PathBuf>,
        /// Render DPI for analysis (blank, quality, orientation).
        #[arg(long, default_value_t = 100.0, help_heading = "PDF engine")]
        dpi: f32,
        /// Longest side of a rendered page in pixels.
        #[arg(long, default_value_t = 4096, help_heading = "PDF engine")]
        max_dim: u32,
        /// Run the low-resolution pixel pass on pages triage flags (scans, large images).
        #[arg(long, help_heading = "PDF engine")]
        pixels: bool,

        /// OCR the pages triage routes to OCR (CPU PP-OCRv5; models from --models-dir).
        #[arg(long, help_heading = "OCR")]
        ocr: bool,
        /// OCR engine. `cpu`: PP-OCRv5 here. `vl`: GPU reads every line. `fallback`: CPU first, weak
        /// lines to the GPU. `vl-layout`: layout regions read by the GPU with per-class prompts
        /// (tables with cells, LaTeX formulas, headings). `vl`, `fallback`, `vl-layout` imply --ocr
        /// and need --vl-url.
        #[arg(long, default_value = "cpu", value_parser = ["cpu", "vl", "fallback", "vl-layout"], help_heading = "OCR")]
        ocr_engine: String,
        /// OCR every non-blank page, also pages with a text layer; OCR output replaces the extracted text.
        #[arg(long, help_heading = "OCR")]
        ocr_all: bool,
        /// Render DPI for OCR.
        #[arg(long, default_value_t = 150.0, help_heading = "OCR")]
        ocr_dpi: f32,
        /// Directory with the PP-OCR ONNX models and dictionaries. Default: searched (see `doctor`).
        #[arg(long, env = "OCR_MODELS_DIR", value_hint = clap::ValueHint::DirPath, help_heading = "OCR")]
        models_dir: Option<PathBuf>,
        /// PP-DocLayout ONNX model for `vl-layout`. Default: <models-dir>/pp-doclayoutv3.onnx.
        #[arg(long, env = "LAYOUT_MODEL", value_hint = clap::ValueHint::FilePath, help_heading = "OCR")]
        layout_model: Option<PathBuf>,

        /// PaddleOCR-VL server root (vLLM OpenAI API), e.g. http://gpu-host:8118.
        #[arg(long, env = "PADDLE_VL_URL", value_name = "URL", help_heading = "GPU server (PaddleOCR-VL)")]
        vl_url: Option<String>,
        /// API key, if the server requires one.
        #[arg(long, env = "PADDLE_VL_API_KEY", hide_env_values = true, help_heading = "GPU server (PaddleOCR-VL)")]
        vl_api_key: Option<String>,
        /// `user:password` when a reverse proxy / tunnel in front of the server asks for HTTP Basic
        /// authentication (the server answers 401 with `www-authenticate: Basic`). Wins over --vl-api-key.
        #[arg(long, env = "PADDLE_VL_BASIC_AUTH", hide_env_values = true, value_name = "USER:PASSWORD", help_heading = "GPU server (PaddleOCR-VL)")]
        vl_basic_auth: Option<String>,
        /// Served model name. Default: the first model the server lists.
        #[arg(long, env = "PADDLE_VL_MODEL", help_heading = "GPU server (PaddleOCR-VL)")]
        vl_model: Option<String>,
        /// Concurrent requests to the server per page.
        #[arg(long, default_value_t = 32, help_heading = "GPU server (PaddleOCR-VL)")]
        vl_concurrency: usize,
        /// `fallback` engine: lines the CPU read below this confidence (0..1) are re-read on the GPU.
        #[arg(long, default_value_t = 0.90, help_heading = "GPU server (PaddleOCR-VL)")]
        vl_below: f32,
    },
    /// Fast per-page triage (text, language, scans, tables, charts, seals) without rendering.
    Profile {
        /// PDF file to profile.
        #[arg(value_name = "PDF", value_hint = clap::ValueHint::FilePath)]
        pdf: PathBuf,
        /// Directory with libpdfium.so. Default: searched (see `doctor`).
        #[arg(long, env = "PDFIUM_LIB_DIR", value_hint = clap::ValueHint::DirPath)]
        pdfium_dir: Option<PathBuf>,
        /// PDF library to use.
        #[arg(long, default_value = "pdfium", value_parser = ["pdfium", "lopdf", "mupdf"])]
        backend: String,
        /// Page range, 1-based inclusive: `7` or `1-50`. Default: all pages.
        #[arg(long, value_name = "RANGE")]
        pages: Option<String>,
        /// Also write the full per-page profiles as JSON to this file.
        #[arg(long = "json", value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
        json_file: Option<PathBuf>,
        /// Also print the position of every table / chart / seal candidate.
        #[arg(long)]
        verbose: bool,
        /// Run the low-resolution pixel pass on pages the triage flags.
        #[arg(long)]
        pixels: bool,
        /// Render DPI for the pixel pass.
        #[arg(long, default_value_t = 72.0)]
        px_dpi: f32,
    },
    /// Check that PDFium, OCR models and the GPU server are available.
    #[command(after_help = "Exit code 4 when PDFium is missing (it is required); models and the server are reported \
                            but optional. Use --message-format json for a machine-readable report.")]
    Doctor {
        /// Directory with libpdfium.so (default: searched).
        #[arg(long, env = "PDFIUM_LIB_DIR", value_hint = clap::ValueHint::DirPath)]
        pdfium_dir: Option<PathBuf>,
        /// Directory with the OCR models (default: searched).
        #[arg(long, env = "OCR_MODELS_DIR", value_hint = clap::ValueHint::DirPath)]
        models_dir: Option<PathBuf>,
        /// GPU server to test (default: $PADDLE_VL_URL; skipped when unset).
        #[arg(long, env = "PADDLE_VL_URL", value_name = "URL")]
        vl_url: Option<String>,
        /// API key for the server, if any.
        #[arg(long, env = "PADDLE_VL_API_KEY", hide_env_values = true)]
        vl_api_key: Option<String>,
        /// `user:password` for HTTP Basic authentication in front of the server, if any.
        #[arg(long, env = "PADDLE_VL_BASIC_AUTH", hide_env_values = true, value_name = "USER:PASSWORD")]
        vl_basic_auth: Option<String>,
    },
    /// Print every command and option as JSON, for other programs and agents.
    #[command(after_help = "Always JSON. Fields per option: id, kind (positional|option|flag), long, short, type, \
                            required, repeatable, default, env, values, help, group. Also exit codes and outputs.")]
    Describe,
    /// Print a shell completion script (bash, zsh, fish, elvish, powershell).
    Completions {
        /// Shell to generate for.
        #[arg(value_enum)]
        shell: Shell,
    },
    /// Print a man page (roff): `pdfmedic man` for the overview, `pdfmedic man run` for one command.
    Man {
        /// Subcommand to document (default: the top-level page).
        #[arg(value_name = "COMMAND")]
        command: Option<String>,
    },
    /// Benchmark PDF backends x capabilities x files and write a scorecard.
    Bench {
        /// PDFs to benchmark.
        #[arg(required = true, value_name = "PDF", value_hint = clap::ValueHint::FilePath)]
        files: Vec<PathBuf>,
        /// Backends to compare.
        #[arg(long, value_delimiter = ',', default_value = "pdfium,lopdf,mupdf")]
        backends: Vec<String>,
        /// Capabilities to measure: open, render, text, images, profile, orient, pipeline.
        #[arg(long, value_delimiter = ',', default_value = "open,render,text,images,profile,orient,pipeline")]
        caps: Vec<String>,
        /// Worker counts for the scaling test.
        #[arg(long, value_delimiter = ',', default_value = "1,2,4")]
        threads: Vec<usize>,
        /// Directory with libpdfium.so (default: searched).
        #[arg(long, env = "PDFIUM_LIB_DIR", value_hint = clap::ValueHint::DirPath)]
        pdfium_dir: Option<PathBuf>,
        /// Scorecard (Markdown) output file.
        #[arg(long, default_value = "Scorecard.md", value_hint = clap::ValueHint::FilePath)]
        out: PathBuf,
        /// Raw results (JSON) output file.
        #[arg(long = "json", default_value = "out/bench.json", value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
        json_file: PathBuf,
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
        #[arg(long, env = "PDFIUM_LIB_DIR")]
        pdfium_dir: Option<PathBuf>,
    },
}
