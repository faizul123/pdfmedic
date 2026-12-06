# pdfmedic

A Rust pre-flight router for PDFs. It looks at every page first, cheaply, then decides what each page
needs: skip it, extract it with Rust, or send it to OCR. The result is one canonical document object
that exports to JSON or Markdown, with page numbers, bounding boxes and confidence on every block.

The CLI binary is `pdfpipe`.

> Status: working prototype. Triage, extraction, quality checks, orientation, the pixel pass, CPU and GPU
> OCR (PaddleOCR-VL), layout-first table/formula parsing, three PDF backends and the benchmark are built and
> measured. Multi-page tables and text-layer table structure are not done yet (see [Status](#status)). Details and every measurement live in [`Plan.md`](Plan.md).

## What it does

| Capability | How |
|---|---|
| Per-page triage in milliseconds | One pass over page objects: text, script/language, scanned, images, table/chart/seal candidates with positions, route hint |
| Pixel pass for scans and images | Low-resolution render of flagged pages: seals, raster charts, tables in scans (handles skew up to ~4 deg) |
| Text, headings, lists, images | From the PDF text layer with exact bounding boxes, in upright reading order |
| Quality checks | Blur, contrast, readability verdict per page |
| Orientation | Exact from the text layer; scans resolved by OCR retry |
| Blank page detection | Ink ratio plus text layer, annotation-aware |
| Metadata | Title, author, dates, version, page count |
| OCR fallback | PaddleOCR PP-OCRv5 through ONNX Runtime (CPU), or PaddleOCR-VL on a GPU server via vLLM (`--ocr-engine vl / fallback`) |
| Export | JSON (full detail) and README-style Markdown |

Pages are processed one at a time, so memory stays flat regardless of page count.

## Pipeline

```
PDF -> metadata -> profile (triage) -> [pixel pass] -> render -> blank -> quality -> orient -> extract -> [OCR] -> JSON / Markdown
```

Triage decides the route per page (`skip`, `rust_only`, `ocr`, `verify_text_layer`). OCR runs only on pages
routed to it; text-layer pages keep their exact text.

## Quick start

Requirements: Linux, a C compiler, Rust (the toolchain is pinned in `rust-toolchain.toml`).

```bash
# 1. PDFium (PDF engine): download libpdfium.so into libs/pdfium/lib/
#    from https://github.com/bblanchon/pdfium-binaries  (pdfium-linux-x64.tgz)
mkdir -p libs/pdfium && tar -xzf pdfium-linux-x64.tgz -C libs/pdfium

# 2. Build
cargo build --release

# 3. OCR models (only needed for --ocr), ~38 MB; WITH_LAYOUT=1 adds the 124 MB layout model
scripts/fetch_models.sh
```

## Usage

```bash
# Full pipeline: JSON + Markdown next to each other in out/
./target/release/pdfpipe run file.pdf --out out --format json,md

# Everything: pixel pass, OCR, saved page images, bbox comments in the Markdown
./target/release/pdfpipe run file.pdf --out out --format json,md \
    --pixels --ocr --save-images --with-provenance

# Fast triage only (no rendering): what is on each page, and where
./target/release/pdfpipe profile file.pdf --verbose
./target/release/pdfpipe profile file.pdf --pages 1-50 --pixels --json profile.json

# A whole folder
for f in invoices/*.pdf; do
  ./target/release/pdfpipe run "$f" --out out/invoices --format json,md --ocr --pixels
done

# GPU OCR: PaddleOCR-VL served by vLLM (OpenAI API) on a GPU server
export PADDLE_VL_URL=http://gpu-host:8118          # optional: PADDLE_VL_API_KEY, PADDLE_VL_MODEL
./target/release/pdfpipe run scan.pdf --out out --format json,md --ocr-engine vl        # GPU reads every line
./target/release/pdfpipe run scan.pdf --out out --format json,md --ocr-engine fallback  # CPU first, weak lines to GPU

# Layout-first, like PaddleX: PP-DocLayoutV3 finds regions, each goes to the GPU with its prompt
WITH_LAYOUT=1 scripts/fetch_models.sh                                                  # + layout model, 124 MB
./target/release/pdfpipe run paper.pdf --out out --format json,md --ocr-engine vl-layout --ocr-all
```

`vl-layout` gives tables with structure (cells, row/column spans, Markdown and HTML), formulas as LaTeX,
headings with levels and the layout class of every block (`label`); `--ocr-all` also runs it on pages
with a text layer. Use `vl` for plain text scans (faster, ~0.3 GB vs ~1.3 GB). See Plan.md section 20.

GPU OCR (`crates/ocr-vl`): line boxes still come from the CPU PP-OCRv5 detector (vLLM returns text,
not positions); each line crop is sent to PaddleOCR-VL with the `OCR:` prompt, `--vl-concurrency`
(default 32) requests in flight so vLLM batches them. Confidence = `exp(mean token logprob)`.
`fallback` re-reads only lines the CPU read below `--vl-below` (default 0.90). If the server fails
on a line after a retry, that line keeps the CPU reading and a warning is printed; per-page
`ocr.models` in the JSON shows how many lines each model read.

Useful options: `--dpi`, `--max-dim` (render size cap), `--pdfium-dir` (or `PDFIUM_LIB_DIR`),
`--models-dir` (or `OCR_MODELS_DIR`), `--ocr-dpi`, `--px-dpi`.

## Measured performance

4 vCPU, no GPU, release build, single document at a time. Test documents are generated; see the caveats below.

| Run | Result |
|---|---|
| Triage, 500 dense-text pages | 0.17 s (0.33 ms/page), 11 MiB |
| Triage, 160 mixed pages | 0.115 s |
| Full pipeline, 500 pages | 4.9 s (~10 ms/page), 19 MiB |
| Pixel pass | ~20 ms per flagged page |
| OCR, English / French page | ~0.5 s; Arabic ~1.2 s; 40-line page ~2.2 s |
| OCR evaluation set (41 scan pages) | mean character error rate 1.1%, rotation recovered on 41/41, 358 MiB peak |
| Real paper (attention.pdf, 15 pp), `vl-layout --ocr-all` | all 4 tables with structure, 7 formulas as LaTeX, 59 s, 1.3 GB peak |
| Same 41-page set, `--ocr-engine vl` (PaddleOCR-VL-1.6 on an RTX 4090) | mean CER **0.6%** (English/French 0.0%), rotation 41/41, 56 s CPU vs 111 s, 314 MiB ([Plan.md §19](Plan.md)) |

## Repository layout

```
cli/                  pdfpipe binary
crates/
  pipeline-core/      traits, document model, geometry, metrics
  backend-pdfium/     PDF backend on pdfium-render (default)
  backend-lopdf/      pure-Rust backend (lopdf + hayro)
  backend-mupdf/      MuPDF backend (cargo feature `mupdf`, AGPL-3.0)
  stage-metadata/ stage-render/ stage-blank/ stage-quality/ stage-orient/ stage-extract/
  stage-profile/      fast triage
  stage-pixels/       pixel pass
  ocr-oar/            OCR engine (PP-OCRv5 via oar-ocr + ONNX Runtime)
  ocr-vl/             GPU OCR engine (PaddleOCR-VL over the vLLM OpenAI API)
  stage-ocr/          OCR stage
  export/             JSON and Markdown exporters
scripts/              model download
testdata/             generators for test PDFs and ground-truth checkers
Plan.md               design, findings, measurements, open items
```

PDF access goes through one `PdfDoc` trait, so other PDF libraries can be added as new backends without
touching the stages.

## Tests

```bash
cargo test --workspace
cargo clippy --workspace --all-targets

# Ground-truth suites (generate the PDFs first, see Plan.md section 12)
python3 testdata/check_profile.py out/profile.json testdata/profile_expected.json
python3 testdata/check_ocr.py out/ocr_eval/ocr_eval.json testdata/ocr_expected.json
```

## Status

Done: triage, pixel pass, extraction, quality, orientation, blank detection, metadata, CPU OCR, GPU OCR
(PaddleOCR-VL via vLLM: `vl`, `fallback`, `vl-layout`), table structure and formulas through `vl-layout`,
lopdf and MuPDF backends, `pdfpipe bench` + `Scorecard.md`, JSON/Markdown export.

Not done:
- Table structure from the text layer alone (tables are parsed only through `--ocr-engine vl-layout`), multi-page table merging
- Hybrid mode: text-layer pages keep exact text, only their table regions go to the GPU
- A route-logging stage and an offset index for LLM field extraction
- Parallel page processing (pages run one at a time; network wait to the GPU is not overlapped)

## Limitations

- All accuracy numbers come from generated test documents. Real scans (stains, handwriting, stamps over
  text, multi-column pages) are untested, and thresholds were tuned on synthetic data.
- Language detection is unreliable on short or number-heavy pages; trust it only when `reliable` is true.
- Reading order is single-column; multi-column pages interleave.
- OCR is measured for English, French and Arabic only.
- `vl-layout` peaks at ~1.3 GB (layout model) and labels figures without axes as charts, so
  `Chart Recognition:` can invent data for them (Plan.md section 20).

## Notes

- PDFium and the OCR models are not stored in the repository (`libs/`, `models/` are git-ignored).
- The ONNX Runtime binaries are fetched at build time over rustls, so no system OpenSSL is needed.
- OCR models are PaddleOCR PP-OCRv5 (Apache-2.0), obtained via the `oar-ocr` project's releases.
