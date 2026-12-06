#!/usr/bin/env bash
# Install `pdfmedic` as a command: binary, `pdfpipe` alias, PDFium, OCR models, shell completions, man page.
#
#   scripts/install.sh [--prefix DIR] [--with-layout] [--mupdf]    (default prefix: ~/.local)
#   scripts/install.sh --uninstall [--prefix DIR]
#
# Layout under PREFIX:  bin/pdfmedic  bin/pdfpipe -> pdfmedic  share/pdfmedic/{pdfium/lib,models}
#                       share/man/man1/pdfmedic.1  share/bash-completion/... share/zsh/site-functions/...
# pdfmedic finds share/pdfmedic next to the binary, so it works from any directory.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PREFIX="${HOME}/.local"; LAYOUT=0; FEATURES=""; UNINSTALL=0
while [ $# -gt 0 ]; do
  case "$1" in
    --prefix) PREFIX="$2"; shift 2 ;;
    --with-layout) LAYOUT=1; shift ;;
    --mupdf) FEATURES="--features mupdf"; shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
BIN="$PREFIX/bin"; SHARE="$PREFIX/share"; DATA="$SHARE/pdfmedic"

if [ "$UNINSTALL" = 1 ]; then
  rm -f "$BIN/pdfmedic" "$BIN/pdfpipe" "$SHARE"/man/man1/pdfmedic*.1 \
        "$SHARE/bash-completion/completions/pdfmedic" "$SHARE/zsh/site-functions/_pdfmedic" \
        "$PREFIX/.crates.toml" "$PREFIX/.crates2.json"
  echo "removed binaries, man page and completions from $PREFIX"
  echo "kept $DATA (PDFium, models); delete it yourself if you want it gone"
  exit 0
fi

echo "==> building and installing pdfmedic into $BIN"
cargo install --path "$ROOT/cli" --locked --root "$PREFIX" --target-dir "$ROOT/target" --force $FEATURES
ln -sf pdfmedic "$BIN/pdfpipe"

echo "==> data directory $DATA"
mkdir -p "$DATA/pdfium" "$DATA/models"
if [ -f "$ROOT/libs/pdfium/lib/libpdfium.so" ]; then
  rm -rf "$DATA/pdfium/lib"; cp -r "$ROOT/libs/pdfium/lib" "$DATA/pdfium/lib"
else
  echo "   PDFium not found in $ROOT/libs/pdfium/lib: download pdfium-linux-x64.tgz from"
  echo "   https://github.com/bblanchon/pdfium-binaries and put libpdfium.so in $DATA/pdfium/lib/"
fi
if [ -d "$ROOT/models" ] && ls "$ROOT"/models/*.onnx >/dev/null 2>&1; then
  for f in "$ROOT"/models/*; do [ -e "$DATA/models/$(basename "$f")" ] || cp "$f" "$DATA/models/"; done
else
  WITH_LAYOUT=$LAYOUT "$ROOT/scripts/fetch_models.sh" "$DATA/models"
fi
if [ "$LAYOUT" = 1 ] && [ ! -s "$DATA/models/pp-doclayoutv3.onnx" ]; then
  WITH_LAYOUT=1 "$ROOT/scripts/fetch_models.sh" "$DATA/models" >/dev/null
fi

echo "==> man page and shell completions"
mkdir -p "$SHARE/man/man1" "$SHARE/bash-completion/completions" "$SHARE/zsh/site-functions"
"$BIN/pdfmedic" man > "$SHARE/man/man1/pdfmedic.1"
for c in run profile doctor describe completions bench; do "$BIN/pdfmedic" man "$c" > "$SHARE/man/man1/pdfmedic-$c.1"; done
"$BIN/pdfmedic" completions bash > "$SHARE/bash-completion/completions/pdfmedic"
"$BIN/pdfmedic" completions zsh > "$SHARE/zsh/site-functions/_pdfmedic"

echo "==> check"
"$BIN/pdfmedic" doctor || true
case ":$PATH:" in *":$BIN:"*) ;; *) echo; echo "NOTE: $BIN is not on your PATH. Add:  export PATH=\"$BIN:\$PATH\"" ;; esac
