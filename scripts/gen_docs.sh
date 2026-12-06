#!/usr/bin/env bash
# Regenerate the committed CLI reference from the live option definitions:
#   docs/cli.json          machine description (`pdfmedic describe`), for tools and agents
#   docs/man/pdfmedic*.1   man pages
# A test (cli/tests/cli.rs) fails when docs/cli.json is out of date. Run this after changing options.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
cargo build --release -q -p pdfmedic
BIN="$ROOT/target/release/pdfmedic"
mkdir -p docs/man
"$BIN" describe > docs/cli.json
"$BIN" man > docs/man/pdfmedic.1
for c in run profile doctor describe completions bench; do "$BIN" man "$c" > "docs/man/pdfmedic-$c.1"; done
echo "wrote docs/cli.json and docs/man/ ($(ls docs/man | wc -l) pages)"
