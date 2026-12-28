"""Чтение сессии записи (каталог sessions/<...>), которую пишет bot/join.mjs.

Формат сессии:
  meta.json            метаданные встречи (ссылка, время входа, длительность, причина остановки)
  events.jsonl         события страницы: дорожки, снимки ростера и говорящих (type=state)
  audio/tracks.jsonl   описание дорожек t1, t2, …
  audio/t1.pcm         Int16 LE, моно, 16 кГц, с первого кадра дорожки
  audio/t1.rms.jsonl   громкость кадров: {"i": индекс кадра, "at": начало кадра, epoch мс, "rms": ...}
"""

from __future__ import annotations

import json
import os
import wave
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, Iterable, List, Optional, Sequence, Tuple

import numpy as np

SAMPLE_RATE = 16000
CHUNK_SAMPLES = 4096
CHUNK_SEC = CHUNK_SAMPLES / SAMPLE_RATE  # 0.256 с
CHUNK_MS = CHUNK_SEC * 1000.0


class SessionError(RuntimeError):
    """Проблема с каталогом сессии."""


@dataclass
class StateSnapshot:
    """Снимок интерфейса звонка в момент at_ms: кто в встрече и кого интерфейс показывает говорящим."""

    at_ms: int
    t: float  # секунды от начала записи
    participants: List[Dict[str, Any]]
    speaking_ids: List[str]
    speaking_names: List[str]  # имена удалённых участников, показанных говорящими
    remote_names: List[str]  # все удалённые участники в этот момент


@dataclass
class Track:
    """Одна входящая аудиодорожка удалённого участника (обычно — один участник)."""

    index: int
    key: str
    track_id: str
    label: str
    stream_id: str
    origin: str
    pcm: np.ndarray  # float32 [-1, 1], 16 кГц, моно
    offset_sec: float  # время первого сэмпла от начала записи
    frame_times: np.ndarray  # float64, время начала каждого кадра (сек от начала записи)
    rms: np.ndarray  # float32, RMS каждого кадра
    wav_path: Optional[Path] = None

    @property
    def duration_sec(self) -> float:
        return len(self.pcm) / SAMPLE_RATE

    @property
    def end_sec(self) -> float:
        return self.offset_sec + self.duration_sec

    def rms_at(self, t: float) -> float:
        """RMS дорожки в момент t (сек от начала записи); 0, если дорожка тогда молчала/не писалась."""
        if len(self.rms) == 0:
            return 0.0
        idx = int(np.floor((t - self.offset_sec) / CHUNK_SEC))
        if idx < 0 or idx >= len(self.rms):
            return 0.0
        return float(self.rms[idx])


@dataclass
class MeetingSession:
    dir: Path
    meta: Dict[str, Any]
    t0_ms: float
    tracks: List[Track]
    events: List[Dict[str, Any]]
    snapshots: List[StateSnapshot]
    duration_sec: float
    participants_all: List[str]


# ---------------------------------------------------------------------------------------------
# Файлы и WAV
# ---------------------------------------------------------------------------------------------


def read_jsonl(path: Path) -> List[Dict[str, Any]]:
    items: List[Dict[str, Any]] = []
    if not path.exists():
        return items
    with path.open("r", encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if not line:
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                # Недописанная последняя строка при аварийном завершении — пропускаем.
                continue
            if isinstance(obj, dict):
                items.append(obj)
    return items


def write_wav(path: os.PathLike | str, pcm: np.ndarray, sample_rate: int = SAMPLE_RATE) -> Path:
    """Записать float32 [-1, 1] как WAV 16 бит моно."""
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    arr = np.clip(np.asarray(pcm, dtype=np.float32), -1.0, 1.0)
    pcm16 = np.round(arr * 32767.0).astype("<i2")
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sample_rate)
        wf.writeframes(pcm16.tobytes())
    return path


def read_wav_pcm(path: os.PathLike | str) -> Tuple[np.ndarray, int]:
    """Прочитать WAV (16 бит PCM) как float32 [-1, 1]; вернуть (сэмплы, частота)."""
    with wave.open(str(path), "rb") as wf:
        if wf.getsampwidth() != 2:
            raise SessionError(f"Поддерживаются только 16-битные WAV: {path}")
        channels = wf.getnchannels()
        rate = wf.getframerate()
        raw = wf.readframes(wf.getnframes())
    data = np.frombuffer(raw, dtype="<i2").astype(np.float32) / 32768.0
    if channels > 1:
        data = data.reshape(-1, channels).mean(axis=1).astype(np.float32)
    return data, rate


# ---------------------------------------------------------------------------------------------
# Загрузка сессии
# ---------------------------------------------------------------------------------------------


def _epoch_from_iso(value: Any) -> Optional[float]:
    if not isinstance(value, str) or not value:
        return None
    try:
        from datetime import datetime

        return datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp() * 1000.0
    except Exception:
        return None


def load_session(session_dir: os.PathLike | str) -> MeetingSession:
    d = Path(session_dir)
    meta_path = d / "meta.json"
    if not meta_path.exists():
        raise SessionError(f"В каталоге нет meta.json: {d}")
    try:
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise SessionError(f"Повреждён meta.json: {exc}") from exc

    events = read_jsonl(d / "events.jsonl")

    # Метаданные дорожек: строки из tracks.jsonl (последняя запись с тем же index дополняет прежнюю).
    track_meta: Dict[int, Dict[str, Any]] = {}
    for line in read_jsonl(d / "audio" / "tracks.jsonl"):
        idx = line.get("index")
        if not isinstance(idx, int):
            continue
        merged = dict(track_meta.get(idx, {}))
        for k, v in line.items():
            if v not in (None, ""):
                merged[k] = v
        track_meta[idx] = merged
    if not track_meta:
        for t in meta.get("tracks") or []:
            if isinstance(t, dict) and isinstance(t.get("index"), int):
                track_meta[t["index"]] = dict(t)

    raw_tracks: List[Dict[str, Any]] = []
    for idx in sorted(track_meta):
        info = track_meta[idx]
        key = str(info.get("key") or f"t{idx}")
        pcm_path = d / "audio" / f"{key}.pcm"
        rms_path = d / "audio" / f"{key}.rms.jsonl"
        if not pcm_path.exists():
            continue
        raw = pcm_path.read_bytes()
        usable = (len(raw) // 2) * 2
        if usable <= 0:
            continue
        pcm_i16 = np.frombuffer(raw[:usable], dtype="<i2")
        n_frames = len(pcm_i16) // CHUNK_SAMPLES
        if n_frames <= 0:
            continue
        pcm = pcm_i16[: n_frames * CHUNK_SAMPLES].astype(np.float32) / 32768.0
        rms = np.zeros(n_frames, dtype=np.float32)
        at = np.full(n_frames, np.nan, dtype=np.float64)
        for line in read_jsonl(rms_path):
            i = line.get("i")
            if not isinstance(i, int) or i < 0 or i >= n_frames:
                continue
            try:
                rms[i] = float(line.get("rms") or 0.0)
            except (TypeError, ValueError):
                rms[i] = 0.0
            a = line.get("at")
            if isinstance(a, (int, float)):
                at[i] = float(a)
        known = np.where(~np.isnan(at))[0]
        if len(known):
            first_at = float(at[known[0]] - known[0] * CHUNK_MS)
        else:
            fallback = meta.get("joinEpochMs") or _epoch_from_iso(meta.get("startedAt")) or _epoch_from_iso(meta.get("createdAt")) or 0.0
            first_at = float(fallback)
        raw_tracks.append(
            {
                "index": idx,
                "key": key,
                "info": info,
                "pcm": pcm,
                "rms": rms,
                "n_frames": n_frames,
                "first_at": first_at,
            }
        )

    t0_candidates: List[float] = []
    if isinstance(meta.get("joinEpochMs"), (int, float)):
        t0_candidates.append(float(meta["joinEpochMs"]))
    for rt in raw_tracks:
        t0_candidates.append(rt["first_at"])
    if not t0_candidates:
        for key in ("startedAt", "createdAt"):
            v = _epoch_from_iso(meta.get(key))
            if v is not None:
                t0_candidates.append(v)
                break
    t0_ms = min(t0_candidates) if t0_candidates else 0.0

    tracks: List[Track] = []
    for rt in raw_tracks:
        info = rt["info"]
        offset_sec = (rt["first_at"] - t0_ms) / 1000.0
        frame_times = offset_sec + np.arange(rt["n_frames"], dtype=np.float64) * CHUNK_SEC
        tracks.append(
            Track(
                index=int(rt["index"]),
                key=rt["key"],
                track_id=str(info.get("trackId") or ""),
                label=str(info.get("label") or ""),
                stream_id=str(info.get("streamId") or ""),
                origin=str(info.get("origin") or ""),
                pcm=rt["pcm"],
                offset_sec=offset_sec,
                frame_times=frame_times,
                rms=rt["rms"],
            )
        )

    snapshots = build_snapshots(events, t0_ms)

    participants_all: List[str] = []
    for snap in snapshots:
        for name in snap.remote_names:
            if name not in participants_all:
                participants_all.append(name)
    for name in meta.get("participantsSeen") or []:
        if isinstance(name, str) and name and name not in participants_all:
            participants_all.append(name)

    duration_sec = float(meta.get("durationSec") or 0.0)
    for tr in tracks:
        duration_sec = max(duration_sec, tr.end_sec)
    for snap in snapshots:
        duration_sec = max(duration_sec, snap.t)

    return MeetingSession(
        dir=d,
        meta=meta,
        t0_ms=t0_ms,
        tracks=tracks,
        events=events,
        snapshots=snapshots,
        duration_sec=duration_sec,
        participants_all=participants_all,
    )


def build_snapshots(events: Iterable[Dict[str, Any]], t0_ms: float) -> List[StateSnapshot]:
    """Превратить события type=state в хронологический список снимков ростера."""
    snaps: List[StateSnapshot] = []
    for e in events:
        if e.get("type") != "state" or not e.get("inCall"):
            continue
        at = e.get("at")
        if not isinstance(at, (int, float)):
            continue
        participants = [p for p in (e.get("participants") or []) if isinstance(p, dict)]
        names = [p.get("name") for p in participants if p.get("name")]
        ambiguous = len(names) != len(set(names))  # одинаковые имена — говорящего не подписываем
        remote_names: List[str] = []
        for p in participants:
            if p.get("isSelf"):
                continue
            n = p.get("name")
            if isinstance(n, str) and n and n not in remote_names:
                remote_names.append(n)
        speaking_names: List[str] = []
        speaking_ids = [str(x) for x in (e.get("speakingIds") or [])]
        if not ambiguous:
            for sid in speaking_ids:
                p = next((p for p in participants if p.get("id") == sid), None)
                if not p or p.get("isSelf"):
                    continue
                n = p.get("name")
                if isinstance(n, str) and n and n not in speaking_names:
                    speaking_names.append(n)
        snaps.append(
            StateSnapshot(
                at_ms=int(at),
                t=(float(at) - t0_ms) / 1000.0,
                participants=participants,
                speaking_ids=speaking_ids,
                speaking_names=speaking_names,
                remote_names=remote_names,
            )
        )
    snaps.sort(key=lambda s: s.at_ms)
    return snaps


def mix_tracks(tracks: Sequence[Track]) -> np.ndarray:
    """Смешать все дорожки в один таймлайн (для сохранения audio/mix.wav и определения языка)."""
    if not tracks:
        return np.zeros(0, dtype=np.float32)
    end = 0
    for tr in tracks:
        start = int(round(tr.offset_sec * SAMPLE_RATE))
        end = max(end, max(0, start) + len(tr.pcm))
    mix = np.zeros(end, dtype=np.float32)
    for tr in tracks:
        start = max(0, int(round(tr.offset_sec * SAMPLE_RATE)))
        n = min(len(tr.pcm), end - start)
        if n > 0:
            mix[start : start + n] += tr.pcm[:n]
    np.clip(mix, -1.0, 1.0, out=mix)
    return mix
