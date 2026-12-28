#!/usr/bin/env bash
# Скачивает модели TinyASR с Hugging Face (https://huggingface.co/TelegramMessenger/TinyASR)
# и распаковывает их в models/:
#   silero_vad.onnx, tinypar.tpar, tinylid.bin  — общие для всех языковых пакетов
#   <pack>.tzf                                  — распознаватель языка(ов), например en-ru-uk (ru, en, uk)
#
# Использование: scripts/download_models.sh [пак ...]     (по умолчанию: en-ru-uk)
# Другие пакеты: en-es-it-pt, fr-de, pl-cs-sk, tr-az, kk-ky, zh, ja, ko, ar, hi-mr-ur, … (см. models/ на HF).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIR="${MODELS_DIR:-$ROOT/models}"
BASE="${TINYASR_HF_BASE:-https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models}"
mkdir -p "$DIR"

if [ "$#" -eq 0 ]; then
  set -- en-ru-uk
fi

fetch() {
  local name="$1"  # без .gz
  if [ -s "$DIR/$name" ]; then
    echo "  уже есть: $name"
    return 0
  fi
  echo "  скачиваем: $name.gz"
  curl -fL --retry 3 --retry-delay 2 -o "$DIR/$name.gz.part" "$BASE/$name.gz"
  gzip -dc "$DIR/$name.gz.part" > "$DIR/$name.part"
  mv "$DIR/$name.part" "$DIR/$name"
  rm -f "$DIR/$name.gz.part"
}

fetch silero_vad.onnx
fetch tinypar.tpar
fetch tinylid.bin
for pack in "$@"; do
  fetch "$pack.tzf"
done
echo "Модели в $DIR:"
ls -lh "$DIR" | awk 'NR > 1 { print "  " $9 " (" $5 ")" }'
