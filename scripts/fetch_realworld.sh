#!/usr/bin/env bash
# Real-world test set for the M6 benchmark (public documents, not committed).
# Usage: scripts/fetch_realworld.sh [dest]   (default: testdata/realworld)
set -euo pipefail
dest="${1:-testdata/realworld}"
mkdir -p "$dest"
fetch() { # name url
  if [[ -s "$dest/$1" ]]; then echo "have $1"; return; fi
  echo "get  $1"
  curl -fsSL --retry 2 --max-time 300 -A 'Mozilla/5.0 (pdf-bench)' -o "$dest/$1.part" "$2"
  head -c 5 "$dest/$1.part" | grep -q '%PDF-' || { echo "not a PDF: $2" >&2; rm -f "$dest/$1.part"; return 1; }
  mv "$dest/$1.part" "$dest/$1"
}
# two-column LaTeX paper, 15 pages, figures + tables
fetch attention.pdf      https://arxiv.org/pdf/1706.03762v7
# government form: AcroForm widgets, small print, tables
fetch irs_fw4.pdf        https://www.irs.gov/pub/irs-pdf/fw4.pdf
# classic pdf.js test paper, 14 pages, Type1 fonts, charts
fetch tracemonkey.pdf    https://raw.githubusercontent.com/mozilla/pdf.js/master/test/pdfs/tracemonkey.pdf
# ISO 32000-1 (PDF 1.7 spec): 756 pages, large document stress test
fetch pdf32000.pdf       https://opensource.adobe.com/dc-acrobat-sdk-docs/pdfstandards/PDF32000_2008.pdf
# pages with /Rotate 90/180/270
fetch rotation.pdf       https://raw.githubusercontent.com/mozilla/pdf.js/master/test/pdfs/rotation.pdf
# Arabic (RTL) text
fetch arabic_habibi.pdf  https://raw.githubusercontent.com/py-pdf/sample-files/main/015-arabic/habibi.pdf
# LaTeX form fields
fetch latex_forms.pdf    https://raw.githubusercontent.com/py-pdf/sample-files/main/010-pdflatex-forms/pdflatex-forms.pdf
ls -la "$dest"
