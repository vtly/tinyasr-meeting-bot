"""Конвейер: сессия записи -> WAV -> распознавание TinyASR -> спикеры -> transcript.md / transcript.json."""

from __future__ import annotations

import json
import os
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Dict, Iterator, List, Optional, Sequence

import numpy as np

from . import tinyasr
from .diarize import Diarization, analyze, attribute_piece
from .session import (
    SAMPLE_RATE,
    MeetingSession,
    SessionError,
    Track,
    load_session,
    mix_tracks,
    write_wav,
)
from .tinyasr import TinyAsrError, TinyAsrModels
from .transcript import (
    DialogueBlock,
    TranscriptResult,
    Utterance,
    collect_speakers,
    format_duration,
    format_local_time,
    merge_utterances,
    render_markdown,
    utterance_from_piece,
)

ProgressFn = Callable[[str], None]


@dataclass
class ModelFiles:
    pack: str
    asr: Path
    vad: Path
    para: Optional[Path]
    lid: Optional[Path]


@dataclass
class TranscribeOptions:
    model_dir: Path
    pack: Optional[str] = None
    lang: str = "auto"
    beam: int = 4
    threads: Optional[int] = None
    merge_gap: float = 15.0
    max_block_sec: float = 180.0
    context: Optional[str] = None
    lib_path: Optional[Path] = None
    write_wavs: bool = True
    out_md: Optional[Path] = None


def resolve_model_files(model_dir: Path | str, pack: Optional[str] = None) -> ModelFiles:
    d = Path(model_dir)
    if not d.is_dir():
        raise TinyAsrError(f"Каталог моделей не найден: {d}. Запустите scripts/download_models.sh")
    if pack:
        asr = d / f"{pack}.tzf"
        if not asr.exists():
            raise TinyAsrError(f"Модель не найдена: {asr}. Скачайте её: scripts/download_models.sh {pack}")
    else:
        candidates = sorted(d.glob("*.tzf"))
        if len(candidates) == 1:
            asr = candidates[0]
        elif not candidates:
            raise TinyAsrError(f"В каталоге {d} нет распакованных моделей *.tzf. Запустите scripts/download_models.sh")
        elif (d / "en-ru-uk.tzf").exists():
            asr = d / "en-ru-uk.tzf"
        else:
            names = ", ".join(sorted(p.stem for p in candidates))
            raise TinyAsrError(f"В каталоге {d} несколько моделей ({names}); укажите нужную через --pack")
    vad = d / "silero_vad.onnx"
    if not vad.exists():
        raise TinyAsrError(f"Не найден VAD: {vad}. Запустите scripts/download_models.sh")
    para = d / "tinypar.tpar"
    lid = d / "tinylid.bin"
    return ModelFiles(
        pack=asr.stem,
        asr=asr,
        vad=vad,
        para=para if para.exists() else None,
        lid=lid if lid.exists() else None,
    )


def _transcribe_pcm(models: TinyAsrModels, pcm: np.ndarray, lang: str, options: TranscribeOptions) -> Iterator[List[dict]]:
    with models.open_file(lang, beam=options.beam, context=options.context) as tf:
        for piece in tf.pieces(pcm):
            yield piece


def _resolve_language(
    models: TinyAsrModels,
    lib,
    files: ModelFiles,
    mix_pcm: np.ndarray,
    options: TranscribeOptions,
    threads: Optional[int],
    warnings: List[str],
) -> tuple:
    """Вернуть (код языка, источник, вероятность)."""
    langs = models.languages()
    requested = (options.lang or "auto").strip()
    if requested.lower() not in ("auto", ""):
        return models.resolve_language(requested), "manual", 0.0

    if files.lid is not None and len(mix_pcm) > SAMPLE_RATE:
        try:
            detected, prob = tinyasr.detect_language(lib, files.lid, files.vad, mix_pcm, langs, threads=threads)
        except TinyAsrError as exc:
            warnings.append(f"Определение языка не сработало: {exc}")
            detected, prob = None, 0.0
        if detected:
            return models.resolve_language(detected), "auto", float(prob)
    lower = {code.lower(): code for code in langs}
    chosen = lower.get("ru") or (langs[0] if langs else "ru")
    warnings.append("Язык не определён по звуку (в записи нет речи?) — используется язык по умолчанию.")
    return chosen, "fallback", 0.0


def transcribe_session(
    session_dir: Path | str,
    options: TranscribeOptions,
    progress: Optional[ProgressFn] = None,
) -> TranscriptResult:
    say: ProgressFn = progress or (lambda _msg: None)
    session = load_session(session_dir)
    if not session.tracks:
        raise SessionError(
            f"В сессии нет записанного аудио ({session.dir}). Бот, вероятно, не подключился к встрече или никто не говорил."
        )
    files = resolve_model_files(options.model_dir, options.pack)
    lib = tinyasr.load_library(options.lib_path)
    abi = tinyasr.library_version(lib)
    if abi != tinyasr.EXPECTED_ABI_VERSION:
        raise TinyAsrError(
            f"Версия ABI libtinyasr ({abi}) не совпадает с ожидаемой ({tinyasr.EXPECTED_ABI_VERSION}); "
            "пересоберите библиотеку: scripts/build_tinyasr.sh"
        )
    threads = options.threads if options.threads is not None else min(4, os.cpu_count() or 1)
    warnings: List[str] = []

    # 1. WAV-файлы (для прослушивания и архива) и общий микс.
    audio_files: Dict[str, str] = {}
    if options.write_wavs:
        for tr in session.tracks:
            tr.wav_path = write_wav(session.dir / "audio" / f"{tr.key}.wav", tr.pcm)
            audio_files[tr.key] = f"audio/{tr.key}.wav"
        mix_pcm = mix_tracks(session.tracks)
        if len(mix_pcm):
            write_wav(session.dir / "audio" / "mix.wav", mix_pcm)
            audio_files["mix"] = "audio/mix.wav"
    else:
        mix_pcm = mix_tracks(session.tracks)

    say(
        f"Сессия {session.dir.name}: дорожек {len(session.tracks)}, "
        f"длительность {format_duration(session.duration_sec)}, модель {files.pack}"
    )

    with TinyAsrModels(lib, files.asr, files.vad, files.para, threads=threads) as models:
        lang, lang_source, lang_prob = _resolve_language(models, lib, files, mix_pcm, options, threads, warnings)
        if lang_source == "auto":
            say(f"Язык по звуку: {lang} (p={lang_prob:.2f})")
        else:
            say(f"Язык распознавания: {lang}")

        # 2. Спикеры: раскладка по дорожкам / таймлайн говорящего.
        diag: Diarization = analyze(session.tracks, session.snapshots, session.participants_all)
        if diag.mode == "mixed":
            say(f"Одна общая дорожка на {diag.max_remotes} участников — спикеров определяем по интерфейсу")
        else:
            named = sum(1 for a in diag.assignments if a.named)
            say(f"Дорожек: {len(diag.assignments)}, из них с именем спикера: {named}")
        if not session.snapshots:
            warnings.append(
                "Интерфейс не прислал ни одного снимка ростера (индикатор говорящего недоступен) — "
                "спикеры подписаны по номерам дорожек."
            )

        # 3. Распознавание.
        utterances: List[Utterance] = []
        if diag.mode == "mixed":
            say(f"Распознаём общую дорожку ({format_duration(len(mix_pcm) / SAMPLE_RATE)} аудио)…")
            started = time.time()
            n_utt = 0
            for piece in _transcribe_pcm(models, mix_pcm, lang, options):
                u = utterance_from_piece(piece, 0.0, "", None)
                if u is None:
                    continue
                u.speaker = attribute_piece(u.start, u.end, diag.timeline)
                utterances.append(u)
                n_utt += 1
            say(f"  готово: {n_utt} фрагментов за {time.time() - started:.1f} с")
        else:
            assignments = {a.key: a for a in diag.assignments}
            for tr in session.tracks:
                a = assignments.get(tr.key)
                speaker = a.speaker if a else f"Спикер {tr.index}"
                if a is not None and a.voiced_frames == 0:
                    say(f"Дорожка {tr.key}: речи нет, пропускаем")
                    continue
                say(f"Распознаём {tr.key} — {speaker}: {format_duration(tr.duration_sec)} аудио…")
                started = time.time()
                n_utt = 0
                for piece in _transcribe_pcm(models, tr.pcm, lang, options):
                    u = utterance_from_piece(piece, tr.offset_sec, speaker, tr.key)
                    if u is not None:
                        utterances.append(u)
                        n_utt += 1
                say(f"  готово: {n_utt} фрагментов за {time.time() - started:.1f} с")

        # 4. Блоки диалога и итоговый результат.
        blocks: List[DialogueBlock] = merge_utterances(
            utterances, merge_gap=options.merge_gap, max_block_sec=options.max_block_sec
        )
        speakers = collect_speakers(blocks)

        tracks_summary: List[Dict[str, Any]] = []
        assignments_by_key = {a.key: a for a in diag.assignments}
        for tr in session.tracks:
            a = assignments_by_key.get(tr.key)
            tracks_summary.append(
                {
                    "key": tr.key,
                    "index": tr.index,
                    "trackId": tr.track_id,
                    "streamId": tr.stream_id,
                    "origin": tr.origin,
                    "offsetSec": round(tr.offset_sec, 3),
                    "durationSec": round(tr.duration_sec, 3),
                    "voicedFrames": a.voiced_frames if a else 0,
                    "silent": bool(a.silent) if a else False,
                    "speaker": a.speaker if a else f"Спикер {tr.index}",
                    "named": bool(a.named) if a else False,
                    "confidence": a.confidence if a else 0.0,
                    "votes": a.votes if a else {},
                }
            )

        duration_sec = max(
            [session.duration_sec, len(mix_pcm) / SAMPLE_RATE] + [u.end for u in utterances] + [0.0]
        )
        t_start_ms = session.meta.get("joinEpochMs")
        if not isinstance(t_start_ms, (int, float)):
            t_start_ms = session.t0_ms
        tz_offset = session.meta.get("timezoneOffsetMin")
        tz_offset = int(tz_offset) if isinstance(tz_offset, (int, float)) else 0

        result = TranscriptResult(
            session_dir=session.dir,
            url=str(session.meta.get("url") or ""),
            room=str(session.meta.get("room") or ""),
            bot_name=str(session.meta.get("botName") or ""),
            started_local=format_local_time(t_start_ms, tz_offset),
            duration_sec=duration_sec,
            lang=lang,
            lang_source=lang_source,
            lang_prob=lang_prob,
            pack=files.pack,
            beam=options.beam,
            threads=threads,
            blocks=blocks,
            diarization=diag,
            participants=session.participants_all,
            speakers=speakers,
            tracks_summary=tracks_summary,
            warnings=warnings,
            ended_reason=str(session.meta.get("endedReason") or ""),
            audio_files=audio_files,
        )

    # 5. Файлы результата.
    markdown = render_markdown(result)
    md_path = Path(options.out_md) if options.out_md else session.dir / "transcript.md"
    md_path.parent.mkdir(parents=True, exist_ok=True)
    md_path.write_text(markdown, encoding="utf-8")
    json_path = md_path.with_suffix(".json")
    json_path.write_text(json.dumps(result.to_json_dict(), ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    result.markdown_path = md_path  # type: ignore[attr-defined]
    result.json_path = json_path  # type: ignore[attr-defined]
    return result
