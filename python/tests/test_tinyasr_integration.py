"""Проверка связки с libtinyasr на реальных моделях и TTS-аудио (пропускается, если нет сборки/моделей)."""
from pathlib import Path

import numpy as np
import pytest

from telemost_bot import tinyasr
from telemost_bot.session import read_wav_pcm

ROOT = Path(__file__).resolve().parents[2]
MODELS = ROOT / "models"
ANNA = ROOT / "tests" / "sim" / "audio" / "anna.wav"
LIB = tinyasr.default_lib_path()


def _missing():
    needed = [LIB, MODELS / "en-ru-uk.tzf", MODELS / "silero_vad.onnx", MODELS / "tinylid.bin"]
    if not ANNA.exists():
        needed.append(ANNA)
    missing = [p.name for p in needed if not Path(p).exists()]
    return f"нет: {', '.join(missing)}" if missing else ""


pytestmark = pytest.mark.skipif(bool(_missing()), reason=_missing() or "")


@pytest.fixture(scope="module")
def lib():
    return tinyasr.load_library(LIB)


def test_recognition_and_language_detection(lib):
    assert tinyasr.library_version(lib) == tinyasr.EXPECTED_ABI_VERSION
    pcm, rate = read_wav_pcm(ANNA)
    assert rate == 16000
    with tinyasr.TinyAsrModels(lib, MODELS / "en-ru-uk.tzf", MODELS / "silero_vad.onnx", MODELS / "tinypar.tpar", threads=2) as models:
        assert models.languages() == ["en", "ru", "uk"]
        with models.open_file("ru", beam=4) as tf:
            pieces = tf.transcribe(pcm)
        text = " ".join(" ".join(w["text"] for w in piece) for piece in pieces)
        assert "добрый день" in text.lower()
        assert "коллеги" in text.lower()
        # неверный язык — понятная ошибка
        with pytest.raises(tinyasr.TinyAsrError):
            models.open_file("de")

    lang, prob = tinyasr.detect_language(lib, MODELS / "tinylid.bin", MODELS / "silero_vad.onnx", pcm, ["en", "ru", "uk"], threads=2)
    assert lang == "ru" and prob > 0.5

    # Тишина: речи нет — tinylid возвращает None.
    silence = np.zeros(16000 * 3, dtype=np.float32)
    lang_s, _ = tinyasr.detect_language(lib, MODELS / "tinylid.bin", MODELS / "silero_vad.onnx", silence, ["en", "ru", "uk"])
    assert lang_s is None
