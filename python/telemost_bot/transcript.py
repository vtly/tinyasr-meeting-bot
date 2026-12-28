"""Сборка расшифровки из распознанных фрагментов и рендер в Markdown."""

from __future__ import annotations

import re
from collections import OrderedDict
from dataclasses import asdict, dataclass, field
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

from .diarize import Diarization, fallback_speaker
from .session import SAMPLE_RATE

LANGUAGE_NAMES = {
    "ru": "русский",
    "en": "английский",
    "uk": "украинский",
    "de": "немецкий",
    "fr": "французский",
    "es": "испанский",
    "it": "итальянский",
    "pt": "португальский",
    "pl": "польский",
    "tr": "турецкий",
    "kk": "казахский",
    "uz": "узбекский",
    "be": "белорусский",
    "zh": "китайский",
    "ja": "японский",
    "ko": "корейский",
    "ar": "арабский",
    "he": "иврит",
    "hi": "хинди",
}


@dataclass
class Utterance:
    speaker: str
    start: float
    end: float
    text: str
    track: Optional[str] = None


@dataclass
class DialogueBlock:
    speaker: str
    start: float
    end: float
    text: str
    parts: int = 1
    utterances: List[Utterance] = field(default_factory=list)


@dataclass
class TranscriptResult:
    session_dir: Path
    url: str
    room: str
    bot_name: str
    started_local: str
    duration_sec: float
    lang: str
    lang_source: str  # 'auto' | 'manual' | 'fallback'
    lang_prob: float
    pack: str
    beam: int
    threads: Optional[int]
    blocks: List[DialogueBlock]
    diarization: Diarization
    participants: List[str]
    speakers: List[str]
    tracks_summary: List[Dict[str, Any]]
    warnings: List[str] = field(default_factory=list)
    ended_reason: str = ""
    audio_files: Dict[str, str] = field(default_factory=dict)

    def to_json_dict(self) -> Dict[str, Any]:
        diag = self.diarization
        return {
            "sessionDir": str(self.session_dir),
            "url": self.url,
            "room": self.room,
            "botName": self.bot_name,
            "startedLocal": self.started_local,
            "durationSec": round(self.duration_sec, 2),
            "language": {"code": self.lang, "source": self.lang_source, "probability": round(self.lang_prob, 3)},
            "model": {"pack": self.pack, "beam": self.beam, "threads": self.threads, "name": "TinyASR"},
            "participants": self.participants,
            "speakers": self.speakers,
            "diarization": {
                "mode": diag.mode,
                "maxRemotes": diag.max_remotes,
                "assignments": [asdict(a) for a in diag.assignments],
            },
            "tracks": self.tracks_summary,
            "speakersBlocks": [
                {
                    "speaker": b.speaker,
                    "start": round(b.start, 2),
                    "end": round(b.end, 2),
                    "text": b.text,
                    "parts": b.parts,
                    "utterances": [
                        {"speaker": u.speaker, "start": round(u.start, 2), "end": round(u.end, 2), "text": u.text, "track": u.track}
                        for u in b.utterances
                    ],
                }
                for b in self.blocks
            ],
            "warnings": self.warnings,
            "endedReason": self.ended_reason,
            "audioFiles": self.audio_files,
        }


# ---------------------------------------------------------------------------------------------
# Текст из слов TinyASR
# ---------------------------------------------------------------------------------------------


def words_to_text(words: Sequence[Dict[str, Any]]) -> str:
    """Склеить слова TinyASR в текст: учесть join (без пробела) и маркеры абзацев tinypar («\\n», «\\n\\n»)."""
    out = ""
    for w in words:
        text = str(w.get("text", ""))
        if not text:
            continue
        if text.strip() == "" or text in ("\n", "\n\n"):
            breaks = text.count("\n")
            if breaks:
                out = out.rstrip()
                if out:
                    out += "\n\n" if breaks >= 2 else "\n"
            continue
        if out and not out.endswith(("\n", " ")) and not w.get("join"):
            out += " "
        out += text
    lines = [line.strip() for line in out.split("\n")]
    text = "\n".join(lines).strip()
    text = re.sub(r"\n{3,}", "\n\n", text)
    return text


def _words_have_text(words: Sequence[Dict[str, Any]]) -> bool:
    return bool(words_to_text(words))


def utterance_from_piece(words: Sequence[Dict[str, Any]], offset_sec: float, speaker: str, track: Optional[str]) -> Optional[Utterance]:
    """Один фрагмент (список слов) TinyASR -> реплика с абсолютным временем."""
    text = words_to_text(words)
    if not text:
        return None
    timed = [w for w in words if isinstance(w.get("start"), (int, float)) and isinstance(w.get("end"), (int, float))]
    if not timed:
        return None
    start = offset_sec + min(float(w["start"]) for w in timed)
    end = offset_sec + max(float(w["end"]) for w in timed)
    if end < start:
        end = start
    return Utterance(speaker=speaker, start=max(0.0, start), end=max(0.0, end), text=text, track=track)


# ---------------------------------------------------------------------------------------------
# Склейка реплик в блоки диалога
# ---------------------------------------------------------------------------------------------


def _join_texts(left: str, right: str) -> str:
    if not left:
        return right
    if not right:
        return left
    if left.endswith("\n"):
        return left + right
    return left + " " + right


def merge_utterances(
    utterances: Sequence[Utterance],
    merge_gap: float = 15.0,
    max_block_sec: float = 180.0,
    max_block_chars: int = 1200,
) -> List[DialogueBlock]:
    """Склеить подряд идущие реплики одного спикера (пауза <= merge_gap) в абзацы диалога."""
    ordered = sorted(utterances, key=lambda u: (u.start, u.end))
    blocks: List[DialogueBlock] = []
    for u in ordered:
        if blocks:
            last = blocks[-1]
            gap = u.start - last.end
            would_sec = max(last.end, u.end) - last.start
            would_chars = len(last.text) + 1 + len(u.text)
            if (
                last.speaker == u.speaker
                and gap <= merge_gap
                and would_sec <= max_block_sec
                and would_chars <= max_block_chars
            ):
                last.text = _join_texts(last.text, u.text)
                last.end = max(last.end, u.end)
                last.parts += 1
                last.utterances.append(u)
                continue
        blocks.append(DialogueBlock(speaker=u.speaker, start=u.start, end=u.end, text=u.text, parts=1, utterances=[u]))
    return blocks


# ---------------------------------------------------------------------------------------------
# Форматирование
# ---------------------------------------------------------------------------------------------


def format_timestamp(seconds: float) -> str:
    total = max(0, int(round(seconds)))
    h, rem = divmod(total, 3600)
    m, s = divmod(rem, 60)
    if h > 0:
        return f"{h}:{m:02d}:{s:02d}"
    return f"{m:02d}:{s:02d}"


def format_duration(seconds: float) -> str:
    total = max(0, int(round(seconds)))
    h, rem = divmod(total, 3600)
    m, s = divmod(rem, 60)
    return f"{h:02d}:{m:02d}:{s:02d}"


def format_local_time(t0_ms: Optional[float], tz_offset_min: int) -> str:
    """Время начала встречи по местному времени из meta (JS getTimezoneOffset: UTC = local + offset)."""
    if not t0_ms:
        return "—"
    tz = timezone(timedelta(minutes=-int(tz_offset_min)))
    dt = datetime.fromtimestamp(float(t0_ms) / 1000.0, tz=tz)
    sign = "+" if tz_offset_min <= 0 else "-"
    hours, minutes = divmod(abs(int(tz_offset_min)), 60)
    return f"{dt.strftime('%d.%m.%Y, %H:%M:%S')} (UTC{sign}{hours:02d}:{minutes:02d})"


def _md_escape_cell(text: str) -> str:
    return str(text).replace("|", "\\|").replace("\n", " ")


def render_markdown(result: TranscriptResult) -> str:
    diag = result.diarization
    lang_name = LANGUAGE_NAMES.get(result.lang.split("-")[0].lower(), "")
    if result.lang_source == "auto":
        lang_note = f"определён автоматически по звуку, p={result.lang_prob:.2f}"
    elif result.lang_source == "manual":
        lang_note = "задан вручную"
    else:
        lang_note = "по умолчанию (речь/язык не определены)"
    lang_label = f"{lang_name} (`{result.lang}`)" if lang_name else f"`{result.lang}`"

    if diag.mode == "mixed":
        diar_note = "по индикатору говорящего в интерфейсе (общая дорожка на нескольких участников)"
    else:
        diar_note = "по отдельным аудиодорожкам участников"
        if any(a.named for a in diag.assignments):
            diar_note += "; имена сопоставлены с индикатором говорящего в интерфейсе Телемоста"
        else:
            diar_note += "; индикатор говорящего не сработал — спикеры подписаны по номерам дорожек"

    lines: List[str] = []
    lines.append("# Расшифровка встречи в Яндекс Телемосте")
    lines.append("")
    lines.append("| | |")
    lines.append("|---|---|")
    lines.append(f"| **Ссылка** | {_md_escape_cell(result.url)} |")
    lines.append(f"| **Начало записи** | {result.started_local} |")
    lines.append(f"| **Длительность** | {format_duration(result.duration_sec)} |")
    participants = ", ".join(result.participants) if result.participants else "—"
    lines.append(f"| **Участники** | {_md_escape_cell(participants)} |")
    speakers = ", ".join(result.speakers) if result.speakers else "—"
    lines.append(f"| **Спикеры в расшифровке** | {_md_escape_cell(speakers)} |")
    lines.append(f"| **Язык** | {lang_label} — {lang_note} |")
    lines.append(f"| **Модель** | TinyASR `{result.pack}` (INT4), полный контекст, beam={result.beam} |")
    lines.append(f"| **Разделение по спикерам** | {diar_note} |")
    lines.append("")
    lines.append("## Расшифровка")
    lines.append("")

    if not result.blocks:
        lines.append("_Речь не распознана: в записи только тишина или шум._")
        lines.append("")
    for block in result.blocks:
        lines.append(f"**[{format_timestamp(block.start)}] {block.speaker}:**")
        lines.append("")
        lines.append(block.text)
        lines.append("")

    lines.append("---")
    lines.append("")
    lines.append("## Технические детали")
    lines.append("")
    if result.audio_files:
        files = ", ".join(f"`{name}`" for name in result.audio_files.values())
        lines.append(f"- **Аудио (16 кГц, моно):** {files}.")
    if diag.mode == "tracks":
        lines.append("- **Дорожки и спикеры:**")
        for a in diag.assignments:
            if a.silent:
                lines.append(f"  - `{a.key}` — речи нет (тишина)")
            elif a.named:
                lines.append(f"  - `{a.key}` → {a.speaker} (уверенность {a.confidence:.2f}, кадров с речью {a.voiced_frames})")
            else:
                lines.append(f"  - `{a.key}` → {a.speaker} (имя не определено, кадров с речью {a.voiced_frames})")
    else:
        lines.append(
            f"- **Общая дорожка:** в ростере было до {diag.max_remotes} удалённых участников; "
            f"спикеры определены по подсветке говорящего в интерфейсе."
        )
    n_states = len(diag.timeline.snapshots)
    lines.append(f"- **Снимков состояния интерфейса:** {n_states}.")
    for w in result.warnings:
        lines.append(f"- **Примечание:** {w}")
    lines.append("")
    return "\n".join(lines)


def collect_speakers(blocks: Sequence[DialogueBlock]) -> List[str]:
    seen: "OrderedDict[str, None]" = OrderedDict()
    for b in blocks:
        seen.setdefault(b.speaker, None)
    return list(seen.keys())
