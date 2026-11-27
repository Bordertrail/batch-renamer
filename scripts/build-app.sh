#!/bin/bash
set -euo pipefail

cd "$(dirname "$0")/.."
cargo build --locked --release

app="dist/文件批量处理器.app"
mkdir -p "$app/Contents/MacOS"
install -m 755 "${CARGO_TARGET_DIR:-target}/release/batch-renamer" "$app/Contents/MacOS/batch-renamer"
cp scripts/Info.plist "$app/Contents/Info.plist"
codesign --force --sign - "$app"
printf '%s\n' "$PWD/$app"
