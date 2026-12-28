#!/usr/bin/env bash
# Полная установка окружения бота:
#   Python venv (+numpy, pytest), Node-зависимости (playwright + Chromium), модели TinyASR, libtinyasr.
# Использование: scripts/setup.sh [языковые пакеты TinyASR ...]   (по умолчанию en-ru-uk: ru, en, uk)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "== 1/5. Python-окружение (.venv)"
if [ ! -x .venv/bin/python ]; then
  python3 -m venv .venv
fi
.venv/bin/python -m pip install -q --upgrade pip
.venv/bin/python -m pip install -q numpy pytest

echo "== 2/5. Node-зависимости и Chromium для Playwright"
npm install --no-audit --no-fund
npx playwright install chromium

echo "== 3/5. Модели TinyASR"
./scripts/download_models.sh "$@"

echo "== 4/5. Сборка libtinyasr (нужен Rust/cargo: https://rustup.rs)"
if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi
./scripts/build_tinyasr.sh

echo "== 5/5. Проверка окружения"
./bin/telemost-bot doctor
