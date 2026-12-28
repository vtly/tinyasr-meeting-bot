#!/usr/bin/env python3
"""Готовит всё, что нужно для сборки telemost-bot:

  * models/       — распакованные модели TinyASR с Hugging Face (en-ru-uk.tzf, silero_vad.onnx,
                    tinypar.tpar, tinylid.bin); они встраиваются в exe на этапе сборки (см. build.rs);
  * vendor/tinyasr — исходники библиотеки tinyasr (sparse checkout: src/, include/), крейт подключается
                    как path-зависимость и компилируется прямо в бинарник.

Нужен только Python 3 (стандартная библиотека) и git. Запуск:  python scripts/fetch_assets.py [пак ...]
Дополнительные языковые пакеты (fr-de, en-es-it-pt, ...) скачиваются в models/, но в exe встраивается
только en-ru-uk; остальные можно использовать во время работы: --model-dir models --pack fr-de.
"""
from __future__ import annotations

import argparse
import gzip
import shutil
import subprocess
import sys
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MODELS_DIR = ROOT / "models"
HF_BASE = "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models"
TINYASR_REPO = "https://github.com/dkaraush/tinyasr.git"
COMMON_FILES = ["silero_vad.onnx", "tinypar.tpar", "tinylid.bin"]


def fetch_model(name: str) -> None:
    target = MODELS_DIR / name
    if target.is_file() and target.stat().st_size > 0:
        print(f"  уже есть: {name}")
        return
    url = f"{HF_BASE}/{name}.gz"
    gz_tmp = MODELS_DIR / f"{name}.gz.part"
    out_tmp = MODELS_DIR / f"{name}.part"
    print(f"  скачиваем: {name}")
    with urllib.request.urlopen(url, timeout=180) as resp, open(gz_tmp, "wb") as fh:
        shutil.copyfileobj(resp, fh)
    with gzip.open(gz_tmp, "rb") as src, open(out_tmp, "wb") as dst:
        shutil.copyfileobj(src, dst)
    out_tmp.replace(target)
    gz_tmp.unlink(missing_ok=True)


def ensure_tinyasr() -> None:
    src = ROOT / "vendor" / "tinyasr"
    if (src / "src" / "lib.rs").is_file() and (src / "src" / "ffi.rs").is_file():
        print("  vendor/tinyasr уже есть")
        return
    if src.exists():
        shutil.rmtree(src)
    src.parent.mkdir(parents=True, exist_ok=True)
    print("  клонируем tinyasr (sparse: src/, include/)…")
    subprocess.run(
        ["git", "clone", "--depth", "1", "--filter=blob:none", "--sparse", TINYASR_REPO, str(src)],
        check=True,
    )
    subprocess.run(["git", "-C", str(src), "sparse-checkout", "set", "src", "include"], check=True)


def main() -> int:
    parser = argparse.ArgumentParser(description="Скачивает модели TinyASR и исходники библиотеки tinyasr для сборки бота.")
    parser.add_argument("packs", nargs="*", default=["en-ru-uk"], help="языковые пакеты TinyASR (по умолчанию en-ru-uk)")
    args = parser.parse_args()
    packs = args.packs or ["en-ru-uk"]

    MODELS_DIR.mkdir(exist_ok=True)
    print("==> tinyasr")
    ensure_tinyasr()
    print("==> модели TinyASR")
    for name in COMMON_FILES:
        fetch_model(name)
    for pack in packs:
        fetch_model(f"{pack}.tzf")
    print(f"Готово. Модели в {MODELS_DIR}:")
    for p in sorted(MODELS_DIR.iterdir()):
        if p.is_file() and not p.name.startswith("."):
            print(f"  {p.name} ({p.stat().st_size / 1024 / 1024:.1f} МБ)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
