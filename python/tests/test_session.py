import json
import wave
from pathlib import Path

import numpy as np
import pytest

from telemost_bot.session import (
    CHUNK_MS,
    CHUNK_SAMPLES,
    CHUNK_SEC,
    SAMPLE_RATE,
    SessionError,
    build_snapshots,
    load_session,
    mix_tracks,
    read_wav_pcm,
    write_wav,
)


def write_pcm_session(root: Path):
    """Небольшая сессия: две дорожки, вторая стартует на 1 кадр позже, со смещением 0.256 с."""
    audio = root / "audio"
    audio.mkdir(parents=True)
    t0 = 1_000_000.0
    meta = {
        "version": 1,
        "url": "https://telemost.yandex.ru/j/12345678901234",
        "room": "12345678901234",
        "botName": "Бот",
        "joinEpochMs": t0,
        "timezoneOffsetMin": -180,
        "durationSec": 2.0,
        "endedReason": "meeting_ended",
        "participantsSeen": ["Анна Петрова"],
    }
    (root / "meta.json").write_text(json.dumps(meta, ensure_ascii=False), encoding="utf-8")

    def write_track(key, frames_pcm, first_frame_at, rms_values=None):
        pcm = np.concatenate(frames_pcm) if frames_pcm else np.zeros(0, dtype="<i2")
        (audio / f"{key}.pcm").write_bytes(pcm.tobytes())
        with (audio / f"{key}.rms.jsonl").open("w", encoding="utf-8") as fh:
            for i in range(len(frames_pcm)):
                rms = rms_values[i] if rms_values else 0.1
                at = int(round(first_frame_at + i * CHUNK_MS)) if i != 1 else None  # пропуск at во 2-м кадре
                fh.write(json.dumps({"i": i, "at": at, "rms": rms}) + "\n")

    frames_a = [np.full(CHUNK_SAMPLES, 1000, dtype="<i2") for _ in range(4)]
    frames_b = [np.full(CHUNK_SAMPLES, -2000, dtype="<i2") for _ in range(3)]
    write_track("t1", frames_a, t0, [0.0, 0.02, 0.03, 0.0])
    write_track("t2", frames_b, t0 + CHUNK_MS, [0.05, 0.06, 0.0])

    tracks_lines = [
        {"index": 1, "key": "t1", "trackId": "id-1", "streamId": "s-1", "origin": "track-event", "at": int(t0 - 500)},
        {"index": 2, "key": "t2", "trackId": "id-2", "streamId": "", "origin": "track-event", "at": int(t0)},
        # повторная строка с label дополняет метаданные
        {"index": 2, "key": "t2", "trackId": "id-2", "label": "mic", "streamId": "s-2", "origin": "track-event", "at": int(t0)},
    ]
    with (audio / "tracks.jsonl").open("w", encoding="utf-8") as fh:
        for line in tracks_lines:
            fh.write(json.dumps(line) + "\n")

    events = [
        {"type": "track", "at": int(t0), "trackId": "id-1", "label": "", "streamId": "s-1", "origin": "track-event"},
        {"type": "state", "at": int(t0 + 500), "inCall": True,
         "participants": [{"id": "self", "name": "Бот", "isSelf": True}, {"id": "p1", "name": "Анна Петрова", "isSelf": False}],
         "speakingIds": ["p1"]},
        {"type": "state", "at": int(t0 + 1000), "inCall": True,
         "participants": [{"id": "self", "name": "Бот", "isSelf": True}, {"id": "p1", "name": "Анна Петрова", "isSelf": False},
                          {"id": "p2", "name": "Boris Ivanov", "isSelf": False}],
         "speakingIds": ["self", "p2"]},
        {"type": "state", "at": int(t0 + 1500), "inCall": False, "participants": [], "speakingIds": []},
        # недописанная строка в конце (аварийное завершение) не должна ломать чтение
    ]
    with (root / "events.jsonl").open("w", encoding="utf-8") as fh:
        for e in events:
            fh.write(json.dumps(e) + "\n")
        fh.write('{"type": "state", "at": 123')
    return t0


def test_load_session_reconstructs_tracks_and_timeline(tmp_path):
    t0 = write_pcm_session(tmp_path)
    s = load_session(tmp_path)
    assert s.t0_ms == pytest.approx(t0)
    assert [t.key for t in s.tracks] == ["t1", "t2"]

    t1, t2 = s.tracks
    assert t1.offset_sec == pytest.approx(0.0)
    assert t1.duration_sec == pytest.approx(4 * CHUNK_SEC)
    assert t1.rms.tolist() == pytest.approx([0.0, 0.02, 0.03, 0.0], abs=1e-5)
    assert t1.rms_at(0.1) == pytest.approx(0.0)
    assert t1.rms_at(0.3) == pytest.approx(0.02)
    assert t1.rms_at(10.0) == 0.0 and t1.rms_at(-1.0) == 0.0
    assert t1.frame_times[2] == pytest.approx(2 * CHUNK_SEC)
    assert np.allclose(t1.pcm[:CHUNK_SAMPLES], 1000 / 32768.0)

    # Вторая дорожка: метаданные дополнены, at второго кадра пропущен -> восстановлен по шагу сетки.
    assert t2.offset_sec == pytest.approx(CHUNK_SEC)
    assert t2.label == "mic" and t2.stream_id == "s-2"
    assert t2.frame_times[1] == pytest.approx(2 * CHUNK_SEC)
    assert t2.end_sec == pytest.approx((1 + 3) * CHUNK_SEC)

    # Снимки: только inCall, говорящие только удалённые, с именами.
    assert len(s.snapshots) == 2
    assert s.snapshots[0].speaking_names == ["Анна Петрова"]
    assert s.snapshots[1].speaking_names == ["Boris Ivanov"]  # self исключён
    assert s.snapshots[1].remote_names == ["Анна Петрова", "Boris Ivanov"]
    assert s.snapshots[1].t == pytest.approx(1.0)
    assert s.participants_all == ["Анна Петрова", "Boris Ivanov"]
    assert s.duration_sec == pytest.approx(2.0)  # max(meta.durationSec, конец последней дорожки 1.024 c)


def test_mix_tracks_aligns_by_offset(tmp_path):
    write_pcm_session(tmp_path)
    s = load_session(tmp_path)
    mix = mix_tracks(s.tracks)
    assert len(mix) == pytest.approx(4 * CHUNK_SAMPLES)
    first = 1000 / 32768.0
    second = -2000 / 32768.0
    assert mix[0] == pytest.approx(first)
    # Второй кадр: t1 + t2 (t2 стартует с offset 0.256 c).
    assert mix[CHUNK_SAMPLES + 10] == pytest.approx(first + second)
    assert np.max(np.abs(mix)) <= 1.0


def test_build_snapshots_ambiguous_names_and_self_speaking():
    events = [
        {"type": "state", "at": 1000, "inCall": True,
         "participants": [{"id": "a", "name": "Иван", "isSelf": False}, {"id": "b", "name": "Иван", "isSelf": False}],
         "speakingIds": ["a"]},
        {"type": "state", "at": 2000, "inCall": True,
         "participants": [{"id": "self", "name": "Бот", "isSelf": True}, {"id": "a", "name": "Анна", "isSelf": False}],
         "speakingIds": ["self", "a"]},
    ]
    snaps = build_snapshots(events, t0_ms=0.0)
    assert snaps[0].speaking_names == []  # одинаковые имена -> никого не подписываем
    assert snaps[0].remote_names == ["Иван"]
    assert snaps[1].speaking_names == ["Анна"]


def test_load_session_errors(tmp_path):
    with pytest.raises(SessionError):
        load_session(tmp_path / "нет-такого")


def test_wav_roundtrip(tmp_path):
    pcm = np.sin(np.linspace(0, 20, SAMPLE_RATE, dtype=np.float32)) * 0.5
    path = write_wav(tmp_path / "a.wav", pcm)
    back, rate = read_wav_pcm(path)
    assert rate == SAMPLE_RATE and len(back) == len(pcm)
    assert np.max(np.abs(back - pcm)) < 0.001
    with wave.open(str(path), "rb") as wf:
        assert wf.getnchannels() == 1 and wf.getsampwidth() == 2 and wf.getframerate() == SAMPLE_RATE
