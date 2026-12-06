# pdfmedic (CLI: `pdfpipe`)

Rust pre-flight router for PDFs: triage every page cheaply, then skip it, extract it with Rust, or OCR it.
Output is one document model (JSON / Markdown) with page, bbox and confidence on every block.
Read `README.md` (usage) and `Plan.md` (design, every measurement, decisions) first. `Requirement.md` is the
original brief (evaluate Rust PDF libraries per capability, with memory/CPU/threading scores).

## Build, test, run
```bash
cargo build --release                 # binary: target/release/pdfpipe
cargo test --workspace                # unit tests
cargo clippy --workspace --all-targets
cargo build --release --features mupdf   # MuPDF backend: slow C build, AGPL-3.0, off by default
```
Needs (git-ignored, not in the repo): `libs/pdfium/lib/libpdfium.so` (README quick start), `models/`
(`scripts/fetch_models.sh`; `WITH_LAYOUT=1` adds `pp-doclayoutv3.onnx`, 124 MB). `.cargo/config.toml`
holds env for the MuPDF build (fontconfig, bindgen). Toolchain pinned in `rust-toolchain.toml`.
Real-world PDFs: `scripts/fetch_realworld.sh` -> `testdata/realworld/` (ignored).

```bash
pdfpipe run f.pdf --out out --format json,md [--pixels] [--ocr] [--ocr-engine cpu|vl|fallback|vl-layout] [--ocr-all]
pdfpipe profile f.pdf --verbose        # fast triage only
pdfpipe bench files... --out Scorecard.md   # backends x capabilities benchmark
```

## Architecture (workspace crates)
- `pipeline-core`: traits (`PdfDoc`, `PdfBackend`, `Stage`, `OcrEngine`), document model (`Block`, `TableData`,
  `OcrRegion`...), geometry, metrics. Everything depends on this; PDF libraries and OCR engines are swappable.
- Backends: `backend-pdfium` (default), `backend-lopdf` (pure Rust), `backend-mupdf` (feature `mupdf`).
- Stages (one page at a time, flat memory): metadata, profile (triage), pixels, render, blank, quality,
  orient, extract, ocr. Exporters in `export`.
- OCR: `ocr-oar` (CPU, PP-OCRv5 via oar-ocr + ONNX Runtime; has public `detect` / `recognize_crops`),
  `ocr-vl` (GPU PaddleOCR-VL through a vLLM OpenAI API), `stage-ocr` (rotation search, region/line -> blocks).

## OCR engines (details and numbers: Plan.md sections 18-20)
- `cpu`: PP-OCRv5 on CPU. 41-page scan eval CER 1.1%.
- `vl`: CPU detects lines, GPU reads each crop (32 in flight). CER 0.6%, half the CPU time. Best for plain scans.
- `fallback`: CPU first, lines under `--vl-below` (0.90) re-read on GPU. Gains little: PP-OCR is confidently wrong.
- `vl-layout`: PP-DocLayoutV3 regions -> prompt per class (`OCR:`, `Table Recognition:`, `Formula Recognition:`,
  `Chart Recognition:`, `Seal Recognition:`) -> blocks with `label`, tables with cell spans (OTSL parsed in
  `ocr-vl/src/otsl.rs`). ~1.3 GB RAM. Use for tables/formulas/headings; `--ocr-all` to include text-layer pages.
- GPU server: set `PADDLE_VL_URL` (optional `PADDLE_VL_API_KEY`, `PADDLE_VL_MODEL`). vLLM serves
  `PaddlePaddle/PaddleOCR-VL-1.6`. Do not hardcode or commit the URL.

## Gotchas learned the hard way
- PaddleOCR-VL reads upside-down/sideways text correctly at ~0.99 confidence, so confidence cannot drive the
  rotation search. `OcrEngine::rotation_judge` returns a CPU probe (4 widest lines, crops cut to 12:1). The probe
  must keep unreadable lines as confidence 0, else an empty output looks like a blank page (no retry).
- VL confidence = exp(mean token logprob); not comparable with PP-OCR scores.
- Batching PP-OCR recognizers hurts memory (batch 1 is right); Arabic output is visual order and is reordered.
- Table output from the server is OTSL (`<fcel>` `<ecel>` `<lcel>` `<ucel>` `<xcel>` `<nl>`), not HTML.
- Pages are sequential, so each page pays the GPU round trip; page-level concurrency is not built.

## Conventions
- Record every measurement and decision in `Plan.md` (new numbered section); state caveats. Test PDFs are
  generated (`testdata/gen_*.py`); accuracy suites: `testdata/check_profile.py`, `testdata/check_ocr.py`
  (`pdfpipe run testdata/ocr_eval.pdf ... && python3 testdata/check_ocr.py out/.../ocr_eval.json testdata/ocr_expected.json`).
- Keep stages independent of the PDF library: go through `PdfDoc`.
- Tests next to the code; fake engines for stage tests (see `stage-ocr`).

## Git
- Default branch `main`; work on feature branches and open a PR (do not push to `main` directly).
- `origin` is `https://faizul123@github.com/faizul123/pdfmedic.git`. This machine has a second GitHub account
  for other repos, so credentials are per repo (`credential.helper store` set locally). Never commit tokens,
  server URLs or `.git-credentials`.
- Commits end with the `Co-Authored-By` line given by the session.
