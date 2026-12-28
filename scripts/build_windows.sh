#!/usr/bin/env bash
# Сборка портативного telemost-bot.exe для Windows 10 x64.
#
#   * На Windows (Git Bash + Rust MSVC из https://rustup.rs): обычная сборка cargo build --release.
#   * На macOS/Linux: кросс-компиляция через mingw-w64:
#       brew install mingw-w64            (macOS; Linux: apt install gcc-mingw-w64-x86-64)
#       rustup target add x86_64-pc-windows-gnu
#
# Результат: dist/telemost-bot-<версия>-windows-x64.zip (внутри один exe со встроенными моделями + LICENSE + README.txt).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

PY_BIN="$(command -v python3 || command -v python)"
VERSION="$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)"
ZIP_NAME="telemost-bot-${VERSION}-windows-x64.zip"

echo "== 1/4. Подготовка ассетов (модели TinyASR, исходники tinyasr)"
if [ ! -f vendor/tinyasr/src/lib.rs ] || [ ! -f models/en-ru-uk.tzf ]; then
  "$PY_BIN" scripts/fetch_assets.py
fi

echo "== 2/4. Сборка релиза под Windows"
EXE=""
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*)
    cargo build --release
    EXE="target/release/telemost-bot.exe"
    ;;
  *)
    if ! command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
      echo "Не найден x86_64-w64-mingw32-gcc. Установите mingw-w64 (macOS: brew install mingw-w64, Linux: apt install gcc-mingw-w64-x86-64)." >&2
      exit 1
    fi
    if ! rustup target list --installed 2>/dev/null | grep -q x86_64-pc-windows-gnu; then
      rustup target add x86_64-pc-windows-gnu
    fi
    cargo build --release --target x86_64-pc-windows-gnu
    EXE="target/x86_64-pc-windows-gnu/release/telemost-bot.exe"
    ;;
esac

echo "== 3/4. Упаковка"
STAGE="dist/package"
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp "$EXE" "$STAGE/telemost-bot.exe"
cp LICENSE "$STAGE/LICENSE.txt"
cp scripts/windows-readme.txt "$STAGE/README.txt"

ZIP="dist/${ZIP_NAME}"
rm -f "$ZIP"
if command -v zip >/dev/null 2>&1; then
  (cd "$STAGE" && zip -q -r "../${ZIP_NAME}" .)
else
  "$PY_BIN" - "$STAGE" "$ZIP" <<'PY'
import sys, zipfile, pathlib
stage, out = pathlib.Path(sys.argv[1]), sys.argv[2]
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
    for p in sorted(stage.iterdir()):
        z.write(p, p.name)
PY
fi

echo "== 4/4. Готово"
ls -lh "$ZIP" "$EXE"
