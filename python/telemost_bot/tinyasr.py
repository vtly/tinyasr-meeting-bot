"""Обёртка над C ABI библиотеки tinyasr (https://github.com/dkaraush/tinyasr) через ctypes.

Используется:
  * tinyasr_file_* — распознавание записанного файла (полный контекст, скользящее окно);
  * tinylid_*      — определение языка речи по звуку (если язык не задан вручную);
  * tinypar        — необязательная модель абзацев (подключается через tinyasr_set_para_file).

Модели — квантованные INT4 файлы из https://huggingface.co/TelegramMessenger/TinyASR:
  <pack>.tzf (распакованный), silero_vad.onnx (распакованный), tinypar.tpar, tinylid.bin.
"""

from __future__ import annotations

import ctypes as C
import json
import os
import sys
from pathlib import Path
from typing import Dict, Iterable, Iterator, List, Optional, Sequence, Tuple

import numpy as np

SAMPLE_RATE = 16000
EXPECTED_ABI_VERSION = 10
# Сколько сэмплов отдавать в tinyasr_file_push за один раз (10 секунд).
FEED_CHUNK_SAMPLES = SAMPLE_RATE * 10


class TinyAsrError(RuntimeError):
    """Ошибка загрузки/работы библиотеки tinyasr или моделей."""


def default_lib_path() -> Path:
    env = os.environ.get("TINYASR_LIB")
    if env:
        return Path(env)
    root = Path(__file__).resolve().parents[2]
    names = ("libtinyasr.dylib", "libtinyasr.so") if sys.platform == "darwin" else ("libtinyasr.so", "libtinyasr.dylib")
    for name in names:
        candidate = root / "vendor" / name
        if candidate.exists():
            return candidate
    return root / "vendor" / names[0]


def _decode_err(buf) -> str:
    try:
        return buf.value.decode("utf-8", "replace") or "неизвестная ошибка"
    except Exception:
        return "неизвестная ошибка"


def _setup_signatures(lib: C.CDLL) -> None:
    u8p = C.c_void_p
    fp = C.POINTER(C.c_float)

    lib.tinyasr_version.argtypes = []
    lib.tinyasr_version.restype = C.c_uint32

    lib.tinyasr_load_file.argtypes = [C.c_char_p, C.c_char_p, C.c_char_p, C.c_size_t]
    lib.tinyasr_load_file.restype = u8p

    lib.tinyasr_set_para_file.argtypes = [u8p, C.c_char_p, C.c_char_p, C.c_size_t]
    lib.tinyasr_set_para_file.restype = C.c_int

    lib.tinyasr_set_threads.argtypes = [u8p, C.c_uint32]
    lib.tinyasr_set_threads.restype = None

    lib.tinyasr_free.argtypes = [u8p]
    lib.tinyasr_free.restype = None

    lib.tinyasr_chunk_ms.argtypes = [u8p]
    lib.tinyasr_chunk_ms.restype = C.c_uint32

    lib.tinyasr_lang_count.argtypes = [u8p]
    lib.tinyasr_lang_count.restype = C.c_uint32

    lib.tinyasr_lang.argtypes = [u8p, C.c_uint32]
    lib.tinyasr_lang.restype = C.c_char_p

    lib.tinyasr_file_new.argtypes = [u8p, C.c_char_p, C.c_uint32, C.c_char_p, C.c_size_t]
    lib.tinyasr_file_new.restype = u8p

    lib.tinyasr_file_set_context.argtypes = [u8p, C.c_char_p, C.c_char_p, C.c_char_p, C.c_float]
    lib.tinyasr_file_set_context.restype = None

    lib.tinyasr_file_push.argtypes = [u8p, fp, C.c_size_t]
    lib.tinyasr_file_push.restype = None

    lib.tinyasr_file_finish.argtypes = [u8p]
    lib.tinyasr_file_finish.restype = None

    lib.tinyasr_file_next.argtypes = [u8p]
    lib.tinyasr_file_next.restype = C.c_char_p

    lib.tinyasr_file_progress.argtypes = [u8p]
    lib.tinyasr_file_progress.restype = C.c_float

    lib.tinyasr_file_position.argtypes = [u8p]
    lib.tinyasr_file_position.restype = C.c_float

    lib.tinyasr_file_free.argtypes = [u8p]
    lib.tinyasr_file_free.restype = None

    # tinylid.h
    lib.tinylid_load.argtypes = [C.c_void_p, C.c_size_t]
    lib.tinylid_load.restype = u8p

    lib.tinylid_free.argtypes = [u8p]
    lib.tinylid_free.restype = None

    lib.tinylid_set_threads.argtypes = [u8p, C.c_uint32]
    lib.tinylid_set_threads.restype = None

    lib.tinylid_set_vad.argtypes = [u8p, C.c_void_p, C.c_size_t]
    lib.tinylid_set_vad.restype = C.c_int32

    lib.tinylid_detect.argtypes = [u8p, fp, C.c_size_t, C.c_char_p, C.c_char_p, C.c_size_t, fp]
    lib.tinylid_detect.restype = C.c_int32


_lib_cache: Dict[str, C.CDLL] = {}


def load_library(lib_path: Optional[os.PathLike] = None) -> C.CDLL:
    path = str(default_lib_path() if lib_path is None else lib_path)
    if path in _lib_cache:
        return _lib_cache[path]
    if not Path(path).exists():
        raise TinyAsrError(
            f"Библиотека tinyasr не найдена: {path}. Соберите её командой scripts/build_tinyasr.sh"
        )
    try:
        lib = C.CDLL(path)
    except OSError as exc:
        raise TinyAsrError(f"Не удалось загрузить библиотеку tinyasr ({path}): {exc}") from exc
    _setup_signatures(lib)
    _lib_cache[path] = lib
    return lib


def library_version(lib: C.CDLL) -> int:
    return int(lib.tinyasr_version())


def _f32_ptr(samples: np.ndarray):
    return samples.ctypes.data_as(C.POINTER(C.c_float))


class TinyAsrModels:
    """Загруженные модели: распознаватель (.tzf) + VAD (silero_vad.onnx) + необязательный tinypar."""

    def __init__(
        self,
        lib: C.CDLL,
        asr_path: os.PathLike,
        vad_path: os.PathLike,
        para_path: Optional[os.PathLike] = None,
        threads: Optional[int] = None,
    ) -> None:
        self.lib = lib
        self._m: Optional[int] = None
        for label, p in (("распознаватель", asr_path), ("VAD", vad_path)):
            if not Path(p).exists():
                raise TinyAsrError(f"Файл модели не найден ({label}): {p}")

        err = C.create_string_buffer(2048)
        m = lib.tinyasr_load_file(str(asr_path).encode("utf-8"), str(vad_path).encode("utf-8"), err, len(err))
        if not m:
            raise TinyAsrError(f"Не удалось загрузить модель TinyASR: {_decode_err(err)}")
        self._m = m

        if threads and int(threads) > 0:
            lib.tinyasr_set_threads(self._m, int(threads))

        self.para_loaded = False
        if para_path is not None:
            if not Path(para_path).exists():
                raise TinyAsrError(f"Файл модели абзацев не найден: {para_path}")
            err2 = C.create_string_buffer(2048)
            ok = lib.tinyasr_set_para_file(self._m, str(para_path).encode("utf-8"), err2, len(err2))
            if ok != 1:
                raise TinyAsrError(f"Не удалось загрузить модель абзацев tinypar: {_decode_err(err2)}")
            self.para_loaded = True

    def languages(self) -> List[str]:
        lib = self.lib
        n = int(lib.tinyasr_lang_count(self._m))
        out: List[str] = []
        for i in range(n):
            raw = lib.tinyasr_lang(self._m, i)
            if raw:
                out.append(raw.decode("utf-8"))
        return out

    def resolve_language(self, requested: Optional[str]) -> str:
        """Привести код языка к написанию модели; понятно упасть, если языка в модели нет."""
        langs = self.languages()
        if not requested:
            raise TinyAsrError("Язык не задан")
        req = requested.strip()
        for code in langs:
            if code.lower() == req.lower():
                return code
        base = [code for code in langs if code.lower().split("-")[0] == req.lower()]
        if len(base) == 1:
            return base[0]
        raise TinyAsrError(f"Язык «{requested}» не поддерживается этой моделью. Доступны: {', '.join(langs)}")

    def open_file(self, lang: str, beam: int = 4, context: Optional[str] = None) -> "TinyAsrFile":
        return TinyAsrFile(self, lang, beam=beam, context=context)

    def close(self) -> None:
        if self._m:
            self.lib.tinyasr_free(self._m)
            self._m = None

    def __enter__(self) -> "TinyAsrModels":
        return self

    def __exit__(self, *exc) -> None:
        self.close()


def _words_to_json(raw: bytes) -> List[dict]:
    try:
        data = json.loads(raw.decode("utf-8"))
    except Exception as exc:  # pragma: no cover - защита от неожиданного формата
        raise TinyAsrError(f"Не удалось разобрать ответ tinyasr: {exc}") from exc
    return data if isinstance(data, list) else []


class TinyAsrFile:
    """Распознавание одного аудиофайла: куски JSON-слов выдаются по мере готовности."""

    def __init__(self, models: TinyAsrModels, lang: str, beam: int = 4, context: Optional[str] = None) -> None:
        self.lib = models.lib
        self._f: Optional[int] = None
        err = C.create_string_buffer(2048)
        code = models.resolve_language(lang)
        f = self.lib.tinyasr_file_new(models._m, code.encode("utf-8"), int(beam or 0), err, len(err))
        if not f:
            raise TinyAsrError(f"Не удалось начать распознавание (язык {code}): {_decode_err(err)}")
        self._f = f
        self.language = code
        if context:
            self.lib.tinyasr_file_set_context(self._f, context.encode("utf-8"), None, None, C.c_float(0.0))

    def _drain(self) -> Iterator[List[dict]]:
        while True:
            raw = self.lib.tinyasr_file_next(self._f)
            if not raw:
                break
            yield _words_to_json(raw)

    def pieces(self, pcm: np.ndarray, feed_chunk: int = FEED_CHUNK_SAMPLES) -> Iterator[List[dict]]:
        """Отдать аудио (float32, 16 кГц, моно) кусками и вернуть готовые фрагменты (списки слов)."""
        if self._f is None:
            raise TinyAsrError("Распознавание уже завершено")
        audio = np.ascontiguousarray(pcm, dtype=np.float32)
        total = len(audio)
        pos = 0
        while pos < total:
            chunk = np.ascontiguousarray(audio[pos : pos + feed_chunk], dtype=np.float32)
            self.lib.tinyasr_file_push(self._f, _f32_ptr(chunk), len(chunk))
            pos += len(chunk)
            for piece in self._drain():
                yield piece
        self.lib.tinyasr_file_finish(self._f)
        for piece in self._drain():
            yield piece

    def transcribe(self, pcm: np.ndarray, feed_chunk: int = FEED_CHUNK_SAMPLES) -> List[List[dict]]:
        return list(self.pieces(pcm, feed_chunk=feed_chunk))

    def close(self) -> None:
        if self._f is not None:
            self.lib.tinyasr_file_free(self._f)
            self._f = None

    def __enter__(self) -> "TinyAsrFile":
        return self

    def __exit__(self, *exc) -> None:
        self.close()


def detect_language(
    lib: C.CDLL,
    lid_path: os.PathLike,
    vad_path: Optional[os.PathLike],
    pcm: np.ndarray,
    candidates: Sequence[str],
    threads: Optional[int] = None,
) -> Tuple[Optional[str], float]:
    """Определить язык речи среди candidates (коды модели tinyasr) по аудио 16 кГц.

    Возвращает (код языка или None, вероятность). None — если речи не нашли.
    """
    lid_file = Path(lid_path)
    if not lid_file.exists():
        raise TinyAsrError(f"Файл модели определения языка не найден: {lid_file}")
    data = lid_file.read_bytes()
    buf = (C.c_uint8 * len(data)).from_buffer_copy(data)
    model = lib.tinylid_load(buf, len(data))
    if not model:
        raise TinyAsrError(f"Не удалось загрузить tinylid: {lid_file}")
    try:
        if threads and int(threads) > 0:
            lib.tinylid_set_threads(model, int(threads))
        if vad_path is not None and Path(vad_path).exists():
            vad_data = Path(vad_path).read_bytes()
            vbuf = (C.c_uint8 * len(vad_data)).from_buffer_copy(vad_data)
            if lib.tinylid_set_vad(model, vbuf, len(vad_data)) != 0:
                raise TinyAsrError(f"Не удалось загрузить VAD для tinylid: {vad_path}")
        audio = np.ascontiguousarray(pcm, dtype=np.float32)
        lang_out = C.create_string_buffer(64)
        prob = C.c_float(0.0)
        rc = lib.tinylid_detect(
            model,
            _f32_ptr(audio),
            len(audio),
            ",".join(candidates).encode("utf-8"),
            lang_out,
            len(lang_out),
            C.byref(prob),
        )
        if rc != 1:
            return None, 0.0
        code = lang_out.value.decode("utf-8")
        return (code or None), float(prob.value)
    finally:
        lib.tinylid_free(model)
