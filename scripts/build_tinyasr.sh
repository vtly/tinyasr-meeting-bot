#!/usr/bin/env bash
# Сборка libtinyasr из исходников https://github.com/dkaraush/tinyasr с C ABI (features = c-api).
# Исходники кладём в vendor/tinyasr (sparse checkout: только src/ и include/), собираем cdylib,
# чтобы Python мог загрузить библиотеку через ctypes: vendor/libtinyasr.dylib (macOS) / .so (Linux).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC="$ROOT/vendor/tinyasr"
REPO_URL="${TINYASR_REPO:-https://github.com/dkaraush/tinyasr.git}"
REF="${TINYASR_REF:-main}"

export PATH="$HOME/.cargo/bin:$PATH"
if ! command -v cargo >/dev/null 2>&1; then
  echo "cargo не найден. Установите Rust: https://rustup.rs (curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal)" >&2
  exit 1
fi

if [ ! -f "$SRC/src/ffi.rs" ]; then
  echo "==> Клонируем tinyasr ($REF) в vendor/tinyasr"
  rm -rf "$SRC"
  mkdir -p "$ROOT/vendor"
  git clone --depth 1 --filter=blob:none --sparse --branch "$REF" "$REPO_URL" "$SRC"
  git -C "$SRC" sparse-checkout set src include
fi

echo "==> Патчим crate-type: добавляем cdylib"
python3 - "$SRC/Cargo.toml" <<'PY'
import sys
path = sys.argv[1]
text = open(path, encoding="utf-8").read()
if '"cdylib"' not in text:
    new = text.replace('crate-type = ["rlib", "staticlib"]', 'crate-type = ["rlib", "staticlib", "cdylib"]')
    if new == text:
        sys.exit("Не найдена строка crate-type в " + path)
    open(path, "w", encoding="utf-8").write(new)
    print("Cargo.toml обновлён")
else:
    print("Cargo.toml уже содержит cdylib")
PY

echo "==> cargo build --release --features c-api (это может занять пару минут)"
(cd "$SRC" && cargo build --release --features c-api)

case "$(uname -s)" in
  Darwin) LIB="libtinyasr.dylib"; OUT="$ROOT/vendor/libtinyasr.dylib" ;;
  *)      LIB="libtinyasr.so";    OUT="$ROOT/vendor/libtinyasr.so" ;;
esac
cp "$SRC/target/release/$LIB" "$OUT"
echo "==> Готово: $OUT"
echo "    Версия ABI: $(cd "$SRC" && git rev-parse --short HEAD 2>/dev/null || echo '?')"
