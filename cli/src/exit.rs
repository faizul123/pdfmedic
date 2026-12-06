//! Exit codes and error classification: scripts and other programs rely on these.

use std::fmt;

/// Process exit status. Stable: only ever extended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitKind {
    /// Anything else that went wrong while processing.
    Failure = 1,
    /// Bad command line (reported by the argument parser).
    Usage = 2,
    /// The input is missing, unreadable, or not a PDF.
    Input = 3,
    /// A required component is missing: PDFium library, OCR models, backend not compiled in.
    Environment = 4,
    /// The GPU OCR server cannot be reached or does not serve the model.
    Server = 5,
}

impl ExitKind {
    pub fn code(self) -> i32 {
        self as i32
    }
    pub fn name(self) -> &'static str {
        match self {
            ExitKind::Failure => "failure",
            ExitKind::Usage => "usage",
            ExitKind::Input => "input",
            ExitKind::Environment => "environment",
            ExitKind::Server => "server",
        }
    }
}

/// (code, name, meaning) for `--help` and `describe`.
pub const EXIT_CODES: &[(i32, &str, &str)] = &[
    (0, "ok", "Success (warnings may still be printed on stderr)"),
    (1, "failure", "Processing failed"),
    (2, "usage", "Invalid command line"),
    (3, "input", "Input file missing, unreadable, or not a PDF"),
    (4, "environment", "PDFium library, OCR models or backend not available (run `pdfmedic doctor`)"),
    (5, "server", "GPU OCR server unreachable or model not served"),
];

/// An error with the exit status it should produce.
#[derive(Debug)]
pub struct CliError {
    pub kind: ExitKind,
    pub source: anyhow::Error,
}

impl CliError {
    pub fn new(kind: ExitKind, source: impl Into<anyhow::Error>) -> Self {
        Self { kind, source: source.into() }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.source)
    }
}

impl From<anyhow::Error> for CliError {
    fn from(e: anyhow::Error) -> Self {
        Self { kind: ExitKind::Failure, source: e }
    }
}

/// `result.map_err(tag(ExitKind::Input))`
pub fn tag<E: Into<anyhow::Error>>(kind: ExitKind) -> impl FnOnce(E) -> CliError {
    move |e| CliError::new(kind, e)
}
