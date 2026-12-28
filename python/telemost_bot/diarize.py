"""Разделение речи по выступающим.

Два источника данных:
  1) аудиодорожки — в Телемосте у каждого удалённого участника обычно своя входящая дорожка WebRTC;
  2) снимки интерфейса (StateSnapshot) — кто в ростере и кого интерфейс подсвечивает зелёной рамкой.

Режимы:
  * «tracks» (основной): дорожек столько же, сколько удалённых участников (или участник один).
    Каждая дорожка = один спикер. Имя спикеру даём голосованием: в кадрах, где дорожка звучит
    громче остальных, смотрим, кого в этот момент интерфейс показывает говорящим. Если голосов
    мало или интерфейс не подсвечивал говорящего — спикер остаётся «Спикер N» (N = номер дорожки).
  * «mixed» (запасной): одна дорожка на несколько удалённых участников (микс). Тогда спикер
    каждого распознанного фрагмента определяется по пересечению с интервалами говорящего из интерфейса.
"""

from __future__ import annotations

from collections import Counter
from dataclasses import dataclass, field
from typing import Dict, List, Optional, Sequence, Tuple

from .session import CHUNK_SEC, StateSnapshot, Track

# Порог RMS, выше которого кадр считается звучащей речью (тишина/шум обычно < 0.003).
VOICE_RMS = 0.008
# Сколько кадров (256 мс каждый) минимум нужно, чтобы присвоить дорожке имя.
MIN_NAME_VOTES = 4
# Доля голосов за лидирующее имя, ниже которой имя не присваиваем.
MIN_NAME_CONFIDENCE = 0.5
# Снимок интерфейса считается устаревшим, если с него прошло больше секунд (heartbeat идёт каждые 5 с).
SPEAKING_STALE_SEC = 15.0
# Минимальная доля фрагмента, перекрытая интервалом говорящего, чтобы подписать его этим именем (режим mixed).
MIN_PIECE_OVERLAP = 0.2

UNKNOWN_SPEAKER = "Спикер ?"
# Подпись дорожки, в которой за всю встречу не было ни одного кадра с речью (например, служебная
# тихая дорожка, которую Телемост иногда отдаёт вместе с основной).
SILENT_TRACK = "—"


def fallback_speaker(track_index: int) -> str:
    return f"Спикер {track_index}"


class SpeakingTimeline:
    """Таймлайн «кто показан говорящим» по снимкам интерфейса."""

    def __init__(self, snapshots: Sequence[StateSnapshot], stale_sec: float = SPEAKING_STALE_SEC) -> None:
        self.snapshots = sorted((s for s in snapshots if s.t >= 0), key=lambda s: s.t)
        self.stale_sec = stale_sec
        self._times = [s.t for s in self.snapshots]

    def __bool__(self) -> bool:
        return bool(self.snapshots)

    def snapshot_at(self, t: float) -> Optional[StateSnapshot]:
        if not self.snapshots or t < self._times[0]:
            return None
        lo, hi = 0, len(self._times)
        while lo < hi:
            mid = (lo + hi) // 2
            if self._times[mid] <= t:
                lo = mid + 1
            else:
                hi = mid
        snap = self.snapshots[lo - 1]
        if t - snap.t > self.stale_sec:
            return None
        return snap

    def speaking_at(self, t: float) -> List[str]:
        snap = self.snapshot_at(t)
        return list(snap.speaking_names) if snap else []

    def intervals(self) -> Dict[str, List[Tuple[float, float]]]:
        """Интервалы [start, end] для каждого имени, которое интерфейс показывал говорящим."""
        raw: Dict[str, List[Tuple[float, float]]] = {}
        n = len(self.snapshots)
        for i, snap in enumerate(self.snapshots):
            if not snap.speaking_names:
                continue
            next_t = self.snapshots[i + 1].t if i + 1 < n else snap.t + self.stale_sec
            end = min(next_t, snap.t + self.stale_sec)
            if end <= snap.t:
                continue
            for name in snap.speaking_names:
                raw.setdefault(name, []).append((snap.t, end))
        merged: Dict[str, List[Tuple[float, float]]] = {}
        for name, ivs in raw.items():
            ivs.sort()
            out: List[Tuple[float, float]] = []
            for s, e in ivs:
                if out and s <= out[-1][1] + 1e-6:
                    out[-1] = (out[-1][0], max(out[-1][1], e))
                else:
                    out.append((s, e))
            merged[name] = out
        return merged


def max_remote_participants(snapshots: Sequence[StateSnapshot]) -> int:
    best = 0
    for snap in snapshots:
        best = max(best, len(snap.remote_names))
    return best


@dataclass
class TrackAssignment:
    key: str
    index: int
    speaker: str
    mapped_name: Optional[str]
    confidence: float
    votes: Dict[str, int] = field(default_factory=dict)
    voiced_frames: int = 0
    silent: bool = False

    @property
    def named(self) -> bool:
        return self.mapped_name is not None


@dataclass
class Diarization:
    mode: str  # 'tracks' | 'mixed'
    assignments: List[TrackAssignment]
    timeline: SpeakingTimeline
    remote_names: List[str]
    max_remotes: int

    def speaker_for_track(self, key: str) -> str:
        for a in self.assignments:
            if a.key == key:
                return a.speaker
        return UNKNOWN_SPEAKER


def _is_dominant(track: Track, t: float, tracks: Sequence[Track]) -> bool:
    """Дорожка звучит громче всех остальных в момент t (или остальные молчат)."""
    own = track.rms_at(t)
    for other in tracks:
        if other.key == track.key:
            continue
        other_rms = other.rms_at(t)
        if other_rms >= VOICE_RMS and other_rms > own:
            return False
    return True


def name_tracks(tracks: Sequence[Track], timeline: SpeakingTimeline) -> List[TrackAssignment]:
    """Сопоставить дорожки с именами участников по индикатору говорящего."""
    assignments: List[TrackAssignment] = []
    for tr in tracks:
        votes: Counter = Counter()
        voiced_frames = 0
        n_frames = min(len(tr.rms), len(tr.frame_times))
        for i in range(n_frames):
            if float(tr.rms[i]) < VOICE_RMS:
                continue
            voiced_frames += 1
            t = float(tr.frame_times[i]) + CHUNK_SEC / 2.0
            if not _is_dominant(tr, t, tracks):
                continue
            names = timeline.speaking_at(t)
            if len(names) == 1:
                votes[names[0]] += 1
        if voiced_frames == 0:
            # В дорожке нет ни одного кадра с речью — это не спикер, а тишина/служебный поток.
            assignments.append(
                TrackAssignment(
                    key=tr.key,
                    index=tr.index,
                    speaker=SILENT_TRACK,
                    mapped_name=None,
                    confidence=0.0,
                    votes={},
                    voiced_frames=0,
                    silent=True,
                )
            )
            continue
        total = sum(votes.values())
        mapped: Optional[str] = None
        confidence = 0.0
        if total >= MIN_NAME_VOTES:
            name, top = votes.most_common(1)[0]
            confidence = top / total
            if confidence >= MIN_NAME_CONFIDENCE:
                mapped = name
        assignments.append(
            TrackAssignment(
                key=tr.key,
                index=tr.index,
                speaker=mapped if mapped is not None else fallback_speaker(tr.index),
                mapped_name=mapped,
                confidence=round(confidence, 3),
                votes=dict(votes),
                voiced_frames=voiced_frames,
            )
        )
    return assignments


def choose_mode(tracks: Sequence[Track], snapshots: Sequence[StateSnapshot]) -> Tuple[str, int]:
    """'tracks' или 'mixed' и максимальное число удалённых участников в ростере."""
    max_remotes = max_remote_participants(snapshots)
    audio_tracks = [t for t in tracks if len(t.pcm) > 0]
    if len(audio_tracks) == 1 and max_remotes >= 2:
        return "mixed", max_remotes
    return "tracks", max_remotes


def analyze(tracks: Sequence[Track], snapshots: Sequence[StateSnapshot], remote_names: Sequence[str]) -> Diarization:
    timeline = SpeakingTimeline(snapshots)
    mode, max_remotes = choose_mode(tracks, snapshots)
    assignments: List[TrackAssignment] = []
    if mode == "tracks":
        assignments = name_tracks(tracks, timeline)
    return Diarization(
        mode=mode,
        assignments=assignments,
        timeline=timeline,
        remote_names=list(remote_names),
        max_remotes=max_remotes,
    )


def overlap_seconds(start: float, end: float, intervals: Sequence[Tuple[float, float]]) -> float:
    total = 0.0
    for s, e in intervals:
        if e <= start:
            continue
        if s >= end:
            break
        total += max(0.0, min(end, e) - max(start, s))
    return total


def attribute_piece(start: float, end: float, timeline: SpeakingTimeline) -> str:
    """Кто говорил в интервале [start, end] (режим mixed): имя с наибольшим перекрытием."""
    intervals = timeline.intervals()
    if not intervals:
        return fallback_speaker(1)
    duration = max(end - start, 0.2)
    best_name: Optional[str] = None
    best_overlap = 0.0
    for name, ivs in intervals.items():
        ov = overlap_seconds(start, end, ivs)
        if ov > best_overlap:
            best_name, best_overlap = name, ov
    if best_name is not None and best_overlap >= MIN_PIECE_OVERLAP * duration:
        return best_name
    return UNKNOWN_SPEAKER
