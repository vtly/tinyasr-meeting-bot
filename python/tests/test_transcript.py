from pathlib import Path

from telemost_bot.diarize import Diarization, SpeakingTimeline, TrackAssignment
from telemost_bot.transcript import (
    DialogueBlock,
    TranscriptResult,
    Utterance,
    format_duration,
    format_local_time,
    format_timestamp,
    merge_utterances,
    render_markdown,
    utterance_from_piece,
    words_to_text,
)


def test_words_to_text_join_and_newlines():
    words = [
        {"text": "Привет,", "start": 0.0, "end": 0.5},
        {"text": "мир!", "start": 0.5, "end": 1.0},
        {"text": "\n\n", "start": 1.0, "end": 1.0, "join": True},
        {"text": "Второй", "start": 1.0, "end": 1.3, "join": True},
        {"text": "абзац.", "start": 1.3, "end": 2.0},
    ]
    assert words_to_text(words) == "Привет, мир!\n\nВторой абзац."


def test_words_to_text_join_without_space():
    words = [
        {"text": "你好", "start": 0.0, "end": 0.3},
        {"text": "世界", "start": 0.3, "end": 0.6, "join": True},
        {"text": "。", "start": 0.6, "end": 0.7, "join": True},
    ]
    assert words_to_text(words) == "你好世界。"


def test_words_to_text_skips_empty_and_newline_only():
    assert words_to_text([{"text": "\n", "start": 0, "end": 0}, {"text": "  ", "start": 0, "end": 0}]) == ""


def test_utterance_from_piece_offsets_and_skips_empty():
    piece = [{"text": "Раз", "start": 0.5, "end": 0.8}, {"text": "два.", "start": 0.8, "end": 1.2}]
    u = utterance_from_piece(piece, offset_sec=10.0, speaker="Анна", track="t1")
    assert u is not None and u.start == 10.5 and u.end == 11.2 and u.text == "Раз два."
    assert utterance_from_piece([{"text": "\n", "start": 0, "end": 0, "join": True}], 0.0, "Анна", "t1") is None
    assert utterance_from_piece([], 0.0, "Анна", "t1") is None
    # Отрицательный старт (редкий случай) обрезается нулём.
    u2 = utterance_from_piece([{"text": "А", "start": 0.0, "end": 0.5}], offset_sec=-1.0, speaker="А", track=None)
    assert u2 is not None and u2.start == 0.0


def test_merge_utterances_merges_same_speaker_within_gap():
    utts = [
        Utterance("Анна", 0.0, 3.0, "Первая фраза."),
        Utterance("Анна", 5.0, 7.0, "Вторая фраза."),
        Utterance("Boris", 8.0, 9.0, "Ответ."),
        Utterance("Анна", 30.0, 31.0, "После долгой паузы."),
        Utterance("Анна", 32.0, 33.0, "И ещё."),
    ]
    blocks = merge_utterances(utts, merge_gap=15.0)
    assert [(b.speaker, b.start, b.end, b.parts) for b in blocks] == [
        ("Анна", 0.0, 7.0, 2),
        ("Boris", 8.0, 9.0, 1),
        ("Анна", 30.0, 33.0, 2),
    ]
    assert blocks[0].text == "Первая фраза. Вторая фраза."
    # Порядок на входе не важен.
    assert merge_utterances(list(reversed(utts)), merge_gap=15.0) == blocks


def test_merge_utterances_respects_block_limits():
    utts = [Utterance("Анна", float(i), float(i) + 0.5, "x" * 10) for i in range(0, 30, 2)]
    blocks = merge_utterances(utts, merge_gap=15.0, max_block_sec=5.0)
    assert len(blocks) > 1
    assert all(b.end - b.start <= 5.0 for b in blocks)
    blocks_chars = merge_utterances(utts, merge_gap=15.0, max_block_chars=25)
    assert all(len(b.text) <= 25 for b in blocks_chars)


def test_time_formatting():
    assert format_timestamp(0) == "00:00"
    assert format_timestamp(65) == "01:05"
    assert format_timestamp(3661) == "1:01:01"
    assert format_duration(5) == "00:00:05"
    assert format_duration(3725) == "01:02:05"
    text = format_local_time(1766927400000, -180)
    assert "UTC+03:00" in text and "2025" in text


def _sample_result(blocks, mode="tracks", assignments=None):
    diag = Diarization(
        mode=mode,
        assignments=assignments or [],
        timeline=SpeakingTimeline([]),
        remote_names=["Анна Петрова", "Boris Ivanov"],
        max_remotes=2,
    )
    return TranscriptResult(
        session_dir=Path("/tmp/session"),
        url="https://telemost.yandex.ru/j/12345678901234",
        room="12345678901234",
        bot_name="Бот-секретарь",
        started_local="28.12.2026, 20:30:00 (UTC+03:00)",
        duration_sec=125.0,
        lang="ru",
        lang_source="auto",
        lang_prob=0.97,
        pack="en-ru-uk",
        beam=4,
        threads=4,
        blocks=blocks,
        diarization=diag,
        participants=["Анна Петрова", "Boris Ivanov"],
        speakers=["Анна Петрова", "Boris Ivanov"],
        tracks_summary=[],
        warnings=[],
        ended_reason="meeting_ended",
        audio_files={"t1": "audio/t1.wav", "mix": "audio/mix.wav"},
    )


def test_render_markdown_contains_metadata_and_blocks():
    blocks = [
        DialogueBlock("Анна Петрова", 7.0, 12.0, "Добрый день, коллеги.", 1, [Utterance("Анна Петрова", 7.0, 12.0, "Добрый день, коллеги.", "t1")]),
        DialogueBlock("Boris Ivanov", 65.0, 70.0, "Здравствуйте.", 1, [Utterance("Boris Ivanov", 65.0, 70.0, "Здравствуйте.", "t2")]),
    ]
    md = render_markdown(_sample_result(blocks))
    assert md.startswith("# Расшифровка встречи в Яндекс Телемосте")
    assert "https://telemost.yandex.ru/j/12345678901234" in md
    assert "00:02:05" in md
    assert "русский (`ru`)" in md
    assert "**[00:07] Анна Петрова:**" in md
    assert "**[01:05] Boris Ivanov:**" in md
    assert "Добрый день, коллеги." in md
    assert "`audio/t1.wav`" in md


def test_render_markdown_without_speech_and_fallback_names():
    md = render_markdown(_sample_result([], mode="mixed", assignments=[]))
    assert "Речь не распознана" in md
    assert "общая дорожка" in md


def test_render_markdown_marks_silent_track_without_speaker_number():
    assignments = [
        TrackAssignment(key="t1", index=1, speaker="Анна Петрова", mapped_name="Анна Петрова", confidence=1.0, votes={"Анна Петрова": 12}, voiced_frames=12),
        TrackAssignment(key="t2", index=2, speaker="—", mapped_name=None, confidence=0.0, votes={}, voiced_frames=0, silent=True),
    ]
    result = _sample_result([], assignments=assignments)
    result.diarization.mode = "tracks"
    md = render_markdown(result)
    assert "`t1` → Анна Петрова" in md
    assert "`t2` — речи нет (тишина)" in md
    assert "Спикер 2" not in md
