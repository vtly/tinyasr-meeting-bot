#!/usr/bin/env bash
# Генерирует тестовые голосовые дорожки (речь на русском) через macOS `say` + `afconvert`.
# На других ОС можно положить свои anna.wav / boris.wav / chen.wav (16 кГц, моно, 16 бит) в tests/sim/audio/.
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/audio"
VOICE="${VOICE:-Milena}"
mkdir -p "$DIR"
gen() {
  local name="$1"; local text="$2"
  say -v "$VOICE" -o "$DIR/$name.aiff" "$text"
  afconvert -f WAVE -d LEI16@16000 -c 1 "$DIR/$name.aiff" "$DIR/$name.wav"
  rm -f "$DIR/$name.aiff"
  echo "Сгенерировано: $DIR/$name.wav"
}
gen anna "Добрый день, коллеги. Давайте начнём встречу и обсудим план запуска нового продукта."
gen boris "Здравствуйте, Анна. Я согласен с предложением, давайте начнём с первого пункта."
gen chen "Спасибо, я подготовлю отчёт к пятнице и пришлю его всем участникам."
