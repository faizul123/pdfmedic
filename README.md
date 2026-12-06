# pdfmedic

A Rust pre-flight router for PDFs. It looks at every page first, cheaply, then decides what each page
needs: skip it, extract it with Rust, or send it to OCR. The result is one canonical document object
that exports to JSON or Markdown, with page numbers, bounding boxes and confidence on every block.

The command is `pdfmedic` (`pdfpipe`, its former name, is kept as an alias by the installer).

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

## Install

Requirements: Linux, a C compiler, Rust (toolchain pinned in `rust-toolchain.toml`).

```bash
# 1. PDFium (PDF engine): download pdfium-linux-x64.tgz from https://github.com/bblanchon/pdfium-binaries
mkdir -p libs/pdfium && tar -xzf pdfium-linux-x64.tgz -C libs/pdfium     # gives libs/pdfium/lib/libpdfium.so

# 2. OCR models (only for OCR), ~38 MB; WITH_LAYOUT=1 adds the 124 MB layout model for --ocr-engine vl-layout
scripts/fetch_models.sh

# 3a. Install as a command (default ~/.local; --prefix DIR, --with-layout, --mupdf)
scripts/install.sh
export PATH="$HOME/.local/bin:$PATH"          # if not already on PATH
pdfmedic doctor                               # what is found, what is missing

# 3b. ...or just build and run from the checkout
cargo build --release && ./target/release/pdfmedic doctor
```

The installer puts `pdfmedic` (+ `pdfmedic` alias) in `PREFIX/bin`, PDFium and the models in
`PREFIX/share/pdfmedic/`, man pages (`man pdfmedic`, `man pdfmedic-run`) and bash/zsh completions in
`PREFIX/share/`. The command finds PDFium and the models from any directory: flag or environment
variable first, then `./libs` and `./models`, then `$PDFMEDIC_HOME` or `~/.local/share/pdfmedic`, then
`<binary dir>/../share/pdfmedic`, `/usr/local/share/pdfmedic`, `/usr/share/pdfmedic`. `scripts/install.sh --uninstall` removes it.

## Usage

```bash
# Full pipeline: JSON + Markdown next to each other in out/
pdfmedic run file.pdf --out out --format json,md

# Everything: pixel pass, OCR, saved page images, bbox comments in the Markdown
pdfmedic run file.pdf --out out --format json,md \
    --pixels --ocr --save-images --with-provenance

# Fast triage only (no rendering): what is on each page, and where
pdfmedic profile file.pdf --verbose
pdfmedic profile file.pdf --pages 1-50 --pixels --json profile.json

# A whole folder
for f in invoices/*.pdf; do
  pdfmedic run "$f" --out out/invoices --format json,md --ocr --pixels
done

# GPU OCR: PaddleOCR-VL served by vLLM (OpenAI API) on a GPU server
export PADDLE_VL_URL=http://gpu-host:8118          # optional: PADDLE_VL_API_KEY, PADDLE_VL_MODEL
pdfmedic run scan.pdf --out out --format json,md --ocr-engine vl        # GPU reads every line
pdfmedic run scan.pdf --out out --format json,md --ocr-engine fallback  # CPU first, weak lines to GPU

# Layout-first, like PaddleX: PP-DocLayoutV3 finds regions, each goes to the GPU with its prompt
WITH_LAYOUT=1 scripts/fetch_models.sh                                                  # + layout model, 124 MB
pdfmedic run paper.pdf --out out --format json,md --ocr-engine vl-layout --ocr-all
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

Every command has `--help` with grouped options, examples, exit codes and environment variables
(`pdfmedic run --help`, `man pdfmedic-run`). Useful options: `--dpi`, `--max-dim`, `--pdfium-dir`
(`PDFIUM_LIB_DIR`), `--models-dir` (`OCR_MODELS_DIR`), `--ocr-dpi`, `--px-dpi` (profile).

## Using it from other programs

`pdfmedic` is built to be driven by scripts, services and AI agents:

| What | How |
|---|---|
| Learn every option | `pdfmedic describe` prints all commands and options as JSON (type, default, env var, allowed values, group, help, exit codes); committed as [`docs/cli.json`](docs/cli.json) |
| One JSON result | `--message-format json` (or `PDFMEDIC_MESSAGE_FORMAT=json`): exactly one JSON object on stdout, progress and warnings on stderr; errors are `{"ok":false,"error":{"kind","exit_code","message"}}` |
| Quiet runs | `-q` silences stderr progress |
| Exit codes | `0` ok, `1` failure, `2` usage, `3` bad input (missing / not a PDF / damaged), `4` missing component (PDFium, models, backend), `5` GPU server |
| Health check | `pdfmedic doctor [--message-format json]` reports PDFium, models, layout model, GPU server (exit 4 if PDFium is missing) |
| Shell and docs | `pdfmedic completions bash\|zsh\|fish`, `pdfmedic man [command]`, [`docs/man/`](docs/man) |
| Configuration | every option has a flag; secrets and endpoints also come from env vars (`PADDLE_VL_URL`, `PADDLE_VL_API_KEY`, `PADDLE_VL_BASIC_AUTH`, `PDFIUM_LIB_DIR`, `OCR_MODELS_DIR`, `LAYOUT_MODEL`) |

```bash
pdfmedic run scan.pdf --ocr-engine vl --message-format json -q
# {"ok":true,"command":"run","input":"scan.pdf","outputs":["out/scan.json","out/scan.md"],"pages":1,
#  "ocr":{"engine":"...","pages_ocr":1},"stats":{"wall_ms":...,"cpu_ms":...,"peak_rss_kb":...,"stage_ms":{...}}}
pdfmedic describe | jq '.commands[] | select(.name=="run") | .arguments[] | {long,type,default,env}'
```

The output document itself (`<out>/<name>.json`) is described in `crates/pipeline-core/src/model.rs`.
After changing options run `scripts/gen_docs.sh`; a test fails if `docs/cli.json` is stale.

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
cli/                  `pdfmedic` binary (args, exit codes, describe, doctor, path lookup, bench); tests in cli/tests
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
scripts/              install.sh, fetch_models.sh, fetch_realworld.sh, gen_docs.sh
docs/                 generated CLI reference: cli.json (machine description), man/ pages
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
lopdf and MuPDF backends, `pdfmedic bench` + `Scorecard.md`, JSON/Markdown export.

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
