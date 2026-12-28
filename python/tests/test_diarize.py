import numpy as np
import pytest

from telemost_bot.diarize import (
    UNKNOWN_SPEAKER,
    VOICE_RMS,
    SpeakingTimeline,
    analyze,
    attribute_piece,
    choose_mode,
    fallback_speaker,
    name_tracks,
)
from telemost_bot.session import CHUNK_SAMPLES, CHUNK_SEC, SAMPLE_RATE, StateSnapshot, Track


def make_track(index, rms_pattern, offset_sec=0.0, frames=None):
    """rms_pattern: список RMS по кадрам (256 мс)."""
    rms = np.array(rms_pattern, dtype=np.float32)
    n_frames = len(rms)
    pcm = np.zeros(n_frames * CHUNK_SAMPLES, dtype=np.float32)
    frame_times = offset_sec + np.arange(n_frames, dtype=np.float64) * CHUNK_SEC
    return Track(
        index=index,
        key=f"t{index}",
        track_id=f"track-{index}",
        label="",
        stream_id="",
        origin="track-event",
        pcm=pcm,
        offset_sec=offset_sec,
        frame_times=frame_times,
        rms=rms,
    )


def snap(t, speaking=(), remotes=("Анна Петрова", "Boris Ivanov")):
    participants = [{"id": "self", "name": "Бот", "isSelf": True}]
    participants += [{"id": f"p{i}", "name": n, "isSelf": False} for i, n in enumerate(remotes)]
    speaking_ids = [f"p{list(remotes).index(n)}" for n in speaking]
    return StateSnapshot(
        at_ms=int(t * 1000),
        t=t,
        participants=participants,
        speaking_ids=speaking_ids,
        speaking_names=list(speaking),
        remote_names=list(remotes),
    )


def speech(seconds):
    return int(round(seconds / CHUNK_SEC))


def test_naming_by_speaking_indicator():
    # Анна говорит 0..2 c, Boris 2..4 c, Анна 4..5 c.
    n = speech(6)
    rms_a = [VOICE_RMS * 5 if (0 <= i * CHUNK_SEC < 2 or 4 <= i * CHUNK_SEC < 5) else 0.0 for i in range(n)]
    rms_b = [VOICE_RMS * 5 if 2 <= i * CHUNK_SEC < 4 else 0.0 for i in range(n)]
    a = make_track(1, rms_a)
    b = make_track(2, rms_b)
    snapshots = []
    for i in range(n):
        t = i * CHUNK_SEC + 0.05
        speaking = []
        if 0 <= t < 2 or 4 <= t < 5:
            speaking = ["Анна Петрова"]
        elif 2 <= t < 4:
            speaking = ["Boris Ivanov"]
        snapshots.append(snap(t, speaking))

    timeline = SpeakingTimeline(snapshots)
    result = {x.key: x for x in name_tracks([a, b], timeline)}
    assert result["t1"].speaker == "Анна Петрова"
    assert result["t1"].named and result["t1"].confidence == pytest.approx(1.0)
    assert result["t2"].speaker == "Boris Ivanov"
    assert result["t2"].named


def test_no_indicator_gives_fallback_names():
    a = make_track(1, [VOICE_RMS * 3] * 10)
    b = make_track(2, [VOICE_RMS * 3] * 10)
    timeline = SpeakingTimeline([snap(0.0, [])])
    result = {x.key: x for x in name_tracks([a, b], timeline)}
    assert result["t1"].speaker == "Спикер 1"
    assert result["t2"].speaker == "Спикер 2"
    assert not result["t1"].named and result["t1"].confidence == 0.0


def test_too_few_votes_do_not_assign_name():
    # Один короткий кадр речи — меньше MIN_NAME_VOTES.
    a = make_track(1, [VOICE_RMS * 3, 0.0, 0.0, 0.0])
    timeline = SpeakingTimeline([snap(0.0, ["Анна Петрова"])])
    res = name_tracks([a], timeline)[0]
    assert res.speaker == fallback_speaker(1)
    assert not res.named


def test_overlap_ambiguous_names_are_not_voted():
    a = make_track(1, [VOICE_RMS * 3] * 8)
    b = make_track(2, [VOICE_RMS * 3] * 8)
    timeline = SpeakingTimeline([snap(0.0, ["Анна Петрова", "Boris Ivanov"])])
    res = {x.key: x for x in name_tracks([a, b], timeline)}
    assert not res["t1"].named and not res["t2"].named


def test_quieter_track_in_overlap_does_not_vote_against_louder():
    # t1 громче в перекрытии, t2 тише: t2 не должен получать имя по чужим кадрам.
    n = 8
    rms_a = [VOICE_RMS * 8] * n
    rms_b = [VOICE_RMS * 2] * n  # тише t1, но выше порога
    a = make_track(1, rms_a)
    b = make_track(2, rms_b)
    timeline = SpeakingTimeline([snap(0.0, ["Анна Петрова"])])
    res = {x.key: x for x in name_tracks([a, b], timeline)}
    assert res["t1"].speaker == "Анна Петрова"
    assert not res["t2"].named


def test_stale_snapshot_is_ignored():
    snaps = [snap(0.0, ["Анна Петрова"]), snap(40.0, ["Boris Ivanov"])]
    tl = SpeakingTimeline(snaps, stale_sec=15.0)
    assert tl.speaking_at(5.0) == ["Анна Петрова"]
    assert tl.speaking_at(30.0) == []          # снимок устарел
    assert tl.speaking_at(41.0) == ["Boris Ivanov"]
    assert tl.speaking_at(-1.0) == []


def test_intervals_cover_speaking_spans_and_merge():
    snaps = [
        snap(0.0, ["Анна Петрова"]),
        snap(1.0, ["Анна Петрова"]),
        snap(2.0, []),
        snap(3.0, ["Boris Ivanov"]),
        snap(4.0, ["Boris Ivanov", "Анна Петрова"]),
    ]
    ivs = SpeakingTimeline(snaps, stale_sec=5.0).intervals()
    assert ivs["Анна Петрова"] == [(0.0, 2.0), (4.0, 9.0)]
    assert ivs["Boris Ivanov"] == [(3.0, 9.0)]


def test_choose_mode_tracks_vs_mixed():
    t1 = make_track(1, [VOICE_RMS] * 4)
    t2 = make_track(2, [VOICE_RMS] * 4)
    two = [snap(0.0, [], ("Анна Петрова", "Boris Ivanov"))]
    one = [snap(0.0, [], ("Анна Петрова",))]
    assert choose_mode([t1, t2], two) == ("tracks", 2)
    assert choose_mode([t1], two) == ("mixed", 2)
    assert choose_mode([t1], one) == ("tracks", 1)
    assert choose_mode([t1], []) == ("tracks", 0)


def test_attribute_piece_mixed_mode():
    snaps = [snap(0.0, ["Анна Петрова"]), snap(5.0, ["Boris Ivanov"]), snap(10.0, [])]
    tl = SpeakingTimeline(snaps, stale_sec=5.0)
    assert attribute_piece(0.5, 4.0, tl) == "Анна Петрова"
    assert attribute_piece(5.2, 9.0, tl) == "Boris Ivanov"
    # Фрагмент без пересечения с подсветкой говорящего — не подписываем наугад.
    assert attribute_piece(20.0, 22.0, tl) == UNKNOWN_SPEAKER
    # Нет снимков вообще — одна общая дорожка, спикер 1.
    assert attribute_piece(1.0, 2.0, SpeakingTimeline([])) == fallback_speaker(1)
    # Реплика 1..5.5 c: 4 c Анны и 0.5 c Boris — побеждает Анна.
    assert attribute_piece(1.0, 5.5, tl) == "Анна Петрова"


def test_analyze_returns_mode_and_assignments():
    t1 = make_track(1, [VOICE_RMS * 5] * 8)
    snaps = [snap(i * 0.256, ["Анна Петрова"], ("Анна Петрова",)) for i in range(8)]
    d = analyze([t1], snaps, ["Анна Петрова"])
    assert d.mode == "tracks"
    assert d.speaker_for_track("t1") == "Анна Петрова"
    assert d.speaker_for_track("нет такой") == UNKNOWN_SPEAKER


def test_silent_track_is_marked_and_not_named():
    # Как в реальном Телемосте: рядом с дорожкой участника приходит вторая, полностью тихая.
    talking = make_track(1, [VOICE_RMS * 5] * 8)
    silent = make_track(2, [0.0] * 8)
    snaps = [snap(i * 0.256, ["Анна Петрова"], ("Анна Петрова",)) for i in range(8)]
    res = {x.key: x for x in name_tracks([talking, silent], SpeakingTimeline(snaps))}
    assert res["t1"].speaker == "Анна Петрова" and res["t1"].named and not res["t1"].silent
    assert res["t2"].silent is True
    assert res["t2"].speaker == "—"
    assert res["t2"].named is False and res["t2"].votes == {}
