//! Модульные тесты: разделение по спикерам, сборка текста и Markdown, чтение сессии, WAV, recorder.

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use telemost_bot::diarize::*;
use telemost_bot::recorder::{decode_base64, SessionRecorder};
use telemost_bot::session::*;
use telemost_bot::transcript::*;

// ---------------------------------------------------------------------------------------------
// Вспомогательные конструкторы
// ---------------------------------------------------------------------------------------------

fn make_track(index: usize, rms_pattern: &[f32], offset_sec: f64) -> Track {
    let rms: Vec<f32> = rms_pattern.to_vec();
    let n_frames = rms.len();
    let pcm = vec![0f32; n_frames * CHUNK_SAMPLES];
    let frame_times: Vec<f64> = (0..n_frames).map(|i| offset_sec + i as f64 * CHUNK_SEC).collect();
    Track {
        index,
        key: format!("t{index}"),
        track_id: format!("track-{index}"),
        label: String::new(),
        stream_id: String::new(),
        origin: "track-event".to_string(),
        pcm,
        offset_sec,
        frame_times,
        rms,
    }
}

fn snap(t: f64, speaking: &[&str], remotes: &[&str]) -> StateSnapshot {
    let mut participants = vec![json!({"id": "self", "name": "Бот", "isSelf": true})];
    for (i, n) in remotes.iter().enumerate() {
        participants.push(json!({"id": format!("p{i}"), "name": n, "isSelf": false}));
    }
    let speaking_ids: Vec<String> = speaking
        .iter()
        .filter_map(|n| remotes.iter().position(|r| r == n).map(|i| format!("p{i}")))
        .collect();
    StateSnapshot {
        at_ms: (t * 1000.0).round() as i64,
        t,
        participants,
        speaking_ids,
        speaking_names: speaking.iter().map(|s| s.to_string()).collect(),
        remote_names: remotes.iter().map(|s| s.to_string()).collect(),
    }
}

fn speech(seconds: f64) -> usize {
    (seconds / CHUNK_SEC).round() as usize
}

// ---------------------------------------------------------------------------------------------
// diarize.rs
// ---------------------------------------------------------------------------------------------

#[test]
fn naming_by_speaking_indicator() {
    let n = speech(6.0);
    let rms_a: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f64 * CHUNK_SEC;
            if (0.0..2.0).contains(&t) || (4.0..5.0).contains(&t) {
                VOICE_RMS * 5.0
            } else {
                0.0
            }
        })
        .collect();
    let rms_b: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f64 * CHUNK_SEC;
            if (2.0..4.0).contains(&t) { VOICE_RMS * 5.0 } else { 0.0 }
        })
        .collect();
    let a = make_track(1, &rms_a, 0.0);
    let b = make_track(2, &rms_b, 0.0);
    let snapshots: Vec<StateSnapshot> = (0..n)
        .map(|i| {
            let t = i as f64 * CHUNK_SEC + 0.05;
            let speaking: &[&str] = if (0.0..2.0).contains(&t) || (4.0..5.0).contains(&t) {
                &["Анна Петрова"]
            } else if (2.0..4.0).contains(&t) {
                &["Boris Ivanov"]
            } else {
                &[]
            };
            snap(t, speaking, &["Анна Петрова", "Boris Ivanov"])
        })
        .collect();
    let timeline = SpeakingTimeline::new(&snapshots, SPEAKING_STALE_SEC);
    let res = name_tracks(&[a, b], &timeline);
    assert_eq!(res[0].speaker, "Анна Петрова");
    assert!(res[0].named());
    assert!((res[0].confidence - 1.0).abs() < 1e-9);
    assert_eq!(res[1].speaker, "Boris Ivanov");
    assert!(res[1].named());
}

#[test]
fn no_indicator_gives_fallback_names() {
    let a = make_track(1, &vec![VOICE_RMS * 3.0; 10], 0.0);
    let b = make_track(2, &vec![VOICE_RMS * 3.0; 10], 0.0);
    let timeline = SpeakingTimeline::new(&[snap(0.0, &[], &["Анна Петрова", "Boris Ivanov"])], SPEAKING_STALE_SEC);
    let res = name_tracks(&[a, b], &timeline);
    assert_eq!(res[0].speaker, "Спикер 1");
    assert_eq!(res[1].speaker, "Спикер 2");
    assert!(!res[0].named());
    assert_eq!(res[0].confidence, 0.0);
}

#[test]
fn too_few_votes_do_not_assign_name() {
    let a = make_track(1, &[VOICE_RMS * 3.0, 0.0, 0.0, 0.0], 0.0);
    let timeline = SpeakingTimeline::new(&[snap(0.0, &["Анна Петрова"], &["Анна Петрова"])], SPEAKING_STALE_SEC);
    let res = name_tracks(&[a], &timeline);
    assert_eq!(res[0].speaker, fallback_speaker(1));
    assert!(!res[0].named());
}

#[test]
fn overlap_ambiguous_names_are_not_voted() {
    let a = make_track(1, &vec![VOICE_RMS * 3.0; 8], 0.0);
    let b = make_track(2, &vec![VOICE_RMS * 3.0; 8], 0.0);
    let timeline = SpeakingTimeline::new(
        &[snap(0.0, &["Анна Петрова", "Boris Ivanov"], &["Анна Петрова", "Boris Ivanov"])],
        SPEAKING_STALE_SEC,
    );
    let res = name_tracks(&[a, b], &timeline);
    assert!(!res[0].named());
    assert!(!res[1].named());
}

#[test]
fn quieter_track_in_overlap_does_not_vote() {
    let n = 8;
    let a = make_track(1, &vec![VOICE_RMS * 8.0; n], 0.0);
    let b = make_track(2, &vec![VOICE_RMS * 2.0; n], 0.0);
    let timeline = SpeakingTimeline::new(&[snap(0.0, &["Анна Петрова"], &["Анна Петрова"])], SPEAKING_STALE_SEC);
    let res = name_tracks(&[a, b], &timeline);
    assert_eq!(res[0].speaker, "Анна Петрова");
    assert!(!res[1].named());
}

#[test]
fn silent_track_is_marked_and_not_named() {
    let talking = make_track(1, &vec![VOICE_RMS * 5.0; 8], 0.0);
    let silent = make_track(2, &vec![0.0; 8], 0.0);
    let snaps: Vec<StateSnapshot> = (0..8)
        .map(|i| snap(i as f64 * CHUNK_SEC, &["Анна Петрова"], &["Анна Петрова"]))
        .collect();
    let res = name_tracks(&[talking, silent], &SpeakingTimeline::new(&snaps, SPEAKING_STALE_SEC));
    assert_eq!(res[0].speaker, "Анна Петрова");
    assert!(res[0].named() && !res[0].silent);
    assert!(res[1].silent);
    assert_eq!(res[1].speaker, "—");
    assert!(!res[1].named());
    assert!(res[1].votes.is_empty());
}

#[test]
fn stale_snapshot_is_ignored() {
    let snaps = [
        snap(0.0, &["Анна Петрова"], &["Анна Петрова"]),
        snap(40.0, &["Boris Ivanov"], &["Boris Ivanov"]),
    ];
    let tl = SpeakingTimeline::new(&snaps, 15.0);
    assert_eq!(tl.speaking_at(5.0), vec!["Анна Петрова"]);
    assert!(tl.speaking_at(30.0).is_empty());
    assert_eq!(tl.speaking_at(41.0), vec!["Boris Ivanov"]);
    assert!(tl.speaking_at(-1.0).is_empty());
}

#[test]
fn intervals_cover_speaking_spans_and_merge() {
    let snaps = [
        snap(0.0, &["Анна Петрова"], &["Анна Петрова", "Boris Ivanov"]),
        snap(1.0, &["Анна Петрова"], &["Анна Петрова", "Boris Ivanov"]),
        snap(2.0, &[], &["Анна Петрова", "Boris Ivanov"]),
        snap(3.0, &["Boris Ivanov"], &["Анна Петрова", "Boris Ivanov"]),
        snap(4.0, &["Boris Ivanov", "Анна Петрова"], &["Анна Петрова", "Boris Ivanov"]),
    ];
    let ivs = SpeakingTimeline::new(&snaps, 5.0).intervals();
    assert_eq!(ivs.get("Анна Петрова").unwrap(), &vec![(0.0, 2.0), (4.0, 9.0)]);
    assert_eq!(ivs.get("Boris Ivanov").unwrap(), &vec![(3.0, 9.0)]);
}

#[test]
fn choose_mode_tracks_vs_mixed() {
    let t1 = make_track(1, &[VOICE_RMS; 4], 0.0);
    let t2 = make_track(2, &[VOICE_RMS; 4], 0.0);
    let two = [snap(0.0, &[], &["Анна Петрова", "Boris Ivanov"])];
    let one = [snap(0.0, &[], &["Анна Петрова"])];
    assert_eq!(choose_mode(&[t1.clone(), t2], &two), ("tracks", 2));
    assert_eq!(choose_mode(std::slice::from_ref(&t1), &two), ("mixed", 2));
    assert_eq!(choose_mode(std::slice::from_ref(&t1), &one), ("tracks", 1));
    assert_eq!(choose_mode(&[t1], &[]), ("tracks", 0));
}

#[test]
fn attribute_piece_mixed_mode() {
    let snaps = [
        snap(0.0, &["Анна Петрова"], &["Анна Петрова", "Boris Ivanov"]),
        snap(5.0, &["Boris Ivanov"], &["Анна Петрова", "Boris Ivanov"]),
        snap(10.0, &[], &["Анна Петрова", "Boris Ivanov"]),
    ];
    let tl = SpeakingTimeline::new(&snaps, 5.0);
    assert_eq!(attribute_piece(0.5, 4.0, &tl), "Анна Петрова");
    assert_eq!(attribute_piece(5.2, 9.0, &tl), "Boris Ivanov");
    assert_eq!(attribute_piece(20.0, 22.0, &tl), UNKNOWN_SPEAKER);
    assert_eq!(attribute_piece(1.0, 2.0, &SpeakingTimeline::new(&[], SPEAKING_STALE_SEC)), fallback_speaker(1));
    assert_eq!(attribute_piece(1.0, 5.5, &tl), "Анна Петрова");
}

#[test]
fn analyze_returns_mode_and_assignments() {
    let t1 = make_track(1, &vec![VOICE_RMS * 5.0; 8], 0.0);
    let snaps: Vec<StateSnapshot> = (0..8)
        .map(|i| snap(i as f64 * CHUNK_SEC, &["Анна Петрова"], &["Анна Петрова"]))
        .collect();
    let d = analyze(&[t1], &snaps, &["Анна Петрова".to_string()]);
    assert_eq!(d.mode, "tracks");
    assert_eq!(d.speaker_for_track("t1"), "Анна Петрова");
    assert_eq!(d.speaker_for_track("нет такой"), UNKNOWN_SPEAKER);
}

// ---------------------------------------------------------------------------------------------
// transcript.rs
// ---------------------------------------------------------------------------------------------

fn w(text: &str, start: f32, end: f32) -> tinyasr::Word {
    tinyasr::Word {
        text: text.to_string(),
        start,
        end,
        join: false,
    }
}

#[test]
fn words_to_text_join_and_newlines() {
    let words = vec![
        w("Привет,", 0.0, 0.5),
        w("мир!", 0.5, 1.0),
        tinyasr::Word { text: "\n\n".to_string(), start: 1.0, end: 1.0, join: true },
        tinyasr::Word { text: "Второй".to_string(), start: 1.0, end: 1.3, join: true },
        w("абзац.", 1.3, 2.0),
    ];
    assert_eq!(words_to_text(&words), "Привет, мир!\n\nВторой абзац.");
}

#[test]
fn words_to_text_join_without_space_and_skips_empty() {
    let words = vec![
        w("你好", 0.0, 0.3),
        tinyasr::Word { text: "世界".to_string(), start: 0.3, end: 0.6, join: true },
        tinyasr::Word { text: "。".to_string(), start: 0.6, end: 0.7, join: true },
    ];
    assert_eq!(words_to_text(&words), "你好世界。");
    let empty = vec![
        tinyasr::Word { text: "\n".to_string(), start: 0.0, end: 0.0, join: true },
        tinyasr::Word { text: "  ".to_string(), start: 0.0, end: 0.0, join: true },
    ];
    assert_eq!(words_to_text(&empty), "");
}

#[test]
fn utterance_from_piece_offsets_and_skips_empty() {
    let piece = vec![w("Раз", 0.5, 0.8), w("два.", 0.8, 1.2)];
    let u = utterance_from_piece(&piece, 10.0, "Анна", Some("t1")).unwrap();
    assert!((u.start - 10.5).abs() < 1e-9 && (u.end - 11.2).abs() < 1e-5);
    assert_eq!(u.text, "Раз два.");
    assert!(utterance_from_piece(&[], 0.0, "Анна", Some("t1")).is_none());
    let u2 = utterance_from_piece(&[w("А", 0.0, 0.5)], -1.0, "А", None).unwrap();
    assert_eq!(u2.start, 0.0);
}

fn utt(speaker: &str, start: f64, end: f64, text: &str) -> Utterance {
    Utterance {
        speaker: speaker.to_string(),
        start,
        end,
        text: text.to_string(),
        track: None,
    }
}

#[test]
fn merge_utterances_merges_same_speaker_within_gap() {
    let utts = vec![
        utt("Анна", 0.0, 3.0, "Первая фраза."),
        utt("Анна", 5.0, 7.0, "Вторая фраза."),
        utt("Boris", 8.0, 9.0, "Ответ."),
        utt("Анна", 30.0, 31.0, "После долгой паузы."),
        utt("Анна", 32.0, 33.0, "И ещё."),
    ];
    let blocks = merge_utterances(&utts, 15.0, 180.0, 1200);
    let summary: Vec<(&str, f64, f64, usize)> = blocks
        .iter()
        .map(|b| (b.speaker.as_str(), b.start, b.end, b.parts))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("Анна", 0.0, 7.0, 2),
            ("Boris", 8.0, 9.0, 1),
            ("Анна", 30.0, 33.0, 2)
        ]
    );
    assert_eq!(blocks[0].text, "Первая фраза. Вторая фраза.");
    let mut reversed = utts.clone();
    reversed.reverse();
    let blocks2 = merge_utterances(&reversed, 15.0, 180.0, 1200);
    assert_eq!(blocks2.len(), blocks.len());
    assert_eq!(blocks2[0].text, blocks[0].text);
}

#[test]
fn merge_utterances_respects_block_limits() {
    let utts: Vec<Utterance> = (0..30).step_by(2).map(|i| utt("Анна", i as f64, i as f64 + 0.5, "xxxxxxxxxx")).collect();
    let blocks = merge_utterances(&utts, 15.0, 5.0, 1200);
    assert!(blocks.len() > 1);
    assert!(blocks.iter().all(|b| b.end - b.start <= 5.0));
    let blocks_chars = merge_utterances(&utts, 15.0, 180.0, 25);
    assert!(blocks_chars.iter().all(|b| b.text.chars().count() <= 25));
}

#[test]
fn time_formatting() {
    assert_eq!(format_timestamp(0.0), "00:00");
    assert_eq!(format_timestamp(65.0), "01:05");
    assert_eq!(format_timestamp(3661.0), "1:01:01");
    assert_eq!(format_duration(5.0), "00:00:05");
    assert_eq!(format_duration(3725.0), "01:02:05");
    let text = format_local_time(Some(1766927400000.0), -180);
    assert!(text.contains("UTC+03:00"), "{text}");
    assert!(text.contains("2025"), "{text}");
    assert_eq!(format_local_time(None, 0), "—");
}

fn sample_result(blocks: Vec<DialogueBlock>, mode: &'static str, assignments: Vec<TrackAssignment>) -> TranscriptResult {
    TranscriptResult {
        session_dir: PathBuf::from("/tmp/session"),
        platform: "telemost".to_string(),
        url: "https://telemost.yandex.ru/j/12345678901234".to_string(),
        room: "12345678901234".to_string(),
        bot_name: "Бот-секретарь".to_string(),
        started_local: "28.12.2026, 20:30:00 (UTC+03:00)".to_string(),
        duration_sec: 125.0,
        lang: "ru".to_string(),
        lang_source: "auto".to_string(),
        lang_prob: 0.97,
        pack: "en-ru-uk".to_string(),
        beam: 4,
        threads: Some(4),
        blocks,
        diarization: Diarization {
            mode,
            assignments,
            timeline: SpeakingTimeline::new(&[], SPEAKING_STALE_SEC),
            remote_names: vec!["Анна Петрова".to_string(), "Boris Ivanov".to_string()],
            max_remotes: 2,
        },
        participants: vec!["Анна Петрова".to_string(), "Boris Ivanov".to_string()],
        speakers: vec!["Анна Петрова".to_string(), "Boris Ivanov".to_string()],
        tracks_summary: vec![],
        warnings: vec![],
        ended_reason: "meeting_ended".to_string(),
        audio_files: vec![
            ("t1".to_string(), "audio/t1.wav".to_string()),
            ("mix".to_string(), "audio/mix.wav".to_string()),
        ],
        markdown_path: None,
        json_path: None,
    }
}

#[test]
fn render_markdown_contains_metadata_and_blocks() {
    let blocks = vec![
        DialogueBlock {
            speaker: "Анна Петрова".to_string(),
            start: 7.0,
            end: 12.0,
            text: "Добрый день, коллеги.".to_string(),
            parts: 1,
            utterances: vec![Utterance {
                speaker: "Анна Петрова".to_string(),
                start: 7.0,
                end: 12.0,
                text: "Добрый день, коллеги.".to_string(),
                track: Some("t1".to_string()),
            }],
        },
        DialogueBlock {
            speaker: "Boris Ivanov".to_string(),
            start: 65.0,
            end: 70.0,
            text: "Здравствуйте.".to_string(),
            parts: 1,
            utterances: vec![Utterance {
                speaker: "Boris Ivanov".to_string(),
                start: 65.0,
                end: 70.0,
                text: "Здравствуйте.".to_string(),
                track: Some("t2".to_string()),
            }],
        },
    ];
    let md = sample_result(blocks, "tracks", vec![]).render_markdown();
    assert!(md.starts_with("# Расшифровка встречи в Яндекс Телемосте"));
    assert!(md.contains("https://telemost.yandex.ru/j/12345678901234"));
    assert!(md.contains("00:02:05"));
    assert!(md.contains("русский (`ru`)"));
    assert!(md.contains("**[00:07] Анна Петрова:**"));
    assert!(md.contains("**[01:05] Boris Ivanov:**"));
    assert!(md.contains("Добрый день, коллеги."));
    assert!(md.contains("`audio/t1.wav`"));
}

#[test]
fn render_markdown_teams_platform_heading() {
    let assignments = vec![TrackAssignment {
        key: "t1".to_string(),
        index: 1,
        speaker: "Анна Петрова".to_string(),
        mapped_name: Some("Анна Петрова".to_string()),
        confidence: 1.0,
        votes: [("Анна Петрова".to_string(), 12u32)].into_iter().collect(),
        voiced_frames: 12,
        silent: false,
    }];
    let mut res = sample_result(vec![], "tracks", assignments);
    res.platform = "teams".to_string();
    res.url = "https://teams.microsoft.com/l/meetup-join/19%3ameeting_test%40thread.v2/0".to_string();
    let md = res.render_markdown();
    assert!(md.starts_with("# Расшифровка встречи в Microsoft Teams"), "{md}");
    assert!(md.contains("интерфейсе Microsoft Teams"), "{md}");
    assert_eq!(res.to_json()["platform"], "teams");
}

#[test]
fn render_markdown_nextcloud_platform_heading() {
    let assignments = vec![TrackAssignment {
        key: "t1".to_string(),
        index: 1,
        speaker: "Анна Петрова".to_string(),
        mapped_name: Some("Анна Петрова".to_string()),
        confidence: 1.0,
        votes: [("Анна Петрова".to_string(), 12u32)].into_iter().collect(),
        voiced_frames: 12,
        silent: false,
    }];
    let mut res = sample_result(vec![], "tracks", assignments);
    res.platform = "nextcloud".to_string();
    res.url = "https://cloud.example.com/call/AbC123x".to_string();
    let md = res.render_markdown();
    assert!(md.starts_with("# Расшифровка встречи в Nextcloud Talk"), "{md}");
    assert!(md.contains("интерфейсе Nextcloud Talk"), "{md}");
    assert_eq!(res.to_json()["platform"], "nextcloud");
}

#[test]
fn render_markdown_without_speech_and_silent_track() {
    let md = sample_result(vec![], "mixed", vec![]).render_markdown();
    assert!(md.contains("Речь не распознана"));
    assert!(md.contains("общая дорожка"));

    let assignments = vec![
        TrackAssignment {
            key: "t1".to_string(),
            index: 1,
            speaker: "Анна Петрова".to_string(),
            mapped_name: Some("Анна Петрова".to_string()),
            confidence: 1.0,
            votes: [("Анна Петрова".to_string(), 12u32)].into_iter().collect(),
            voiced_frames: 12,
            silent: false,
        },
        TrackAssignment {
            key: "t2".to_string(),
            index: 2,
            speaker: "—".to_string(),
            mapped_name: None,
            confidence: 0.0,
            votes: Default::default(),
            voiced_frames: 0,
            silent: true,
        },
    ];
    let md2 = sample_result(vec![], "tracks", assignments).render_markdown();
    assert!(md2.contains("`t1` → Анна Петрова"));
    assert!(md2.contains("`t2` — речи нет (тишина)"));
    assert!(!md2.contains("Спикер 2"));
}

// ---------------------------------------------------------------------------------------------
// session.rs и recorder.rs
// ---------------------------------------------------------------------------------------------

fn write_pcm_session(root: &Path) -> f64 {
    let audio = root.join("audio");
    fs::create_dir_all(&audio).unwrap();
    let t0 = 1_000_000.0f64;
    let meta = json!({
        "version": 1, "url": "https://telemost.yandex.ru/j/12345678901234", "room": "12345678901234",
        "botName": "Бот", "joinEpochMs": t0, "timezoneOffsetMin": -180, "durationSec": 2.0,
        "endedReason": "meeting_ended", "participantsSeen": ["Анна Петрова"]
    });
    fs::write(root.join("meta.json"), serde_json::to_string(&meta).unwrap()).unwrap();

    let write_track = |key: &str, sample: i16, n_frames: usize, first_at: f64, rms: &[f64]| {
        let mut pcm: Vec<u8> = Vec::new();
        for _ in 0..n_frames * CHUNK_SAMPLES {
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        fs::write(audio.join(format!("{key}.pcm")), pcm).unwrap();
        let mut rms_text = String::new();
        for i in 0..n_frames {
            let at: Value = if i == 1 { Value::Null } else { json!((first_at + i as f64 * CHUNK_MS).round() as i64) };
            rms_text.push_str(&format!("{}\n", json!({"i": i, "at": at, "rms": rms[i]})));
        }
        fs::write(audio.join(format!("{key}.rms.jsonl")), rms_text).unwrap();
    };
    write_track("t1", 1000, 4, t0, &[0.0, 0.02, 0.03, 0.0]);
    write_track("t2", -2000, 3, t0 + CHUNK_MS, &[0.05, 0.06, 0.0]);

    let tracks_lines = [
        json!({"index": 1, "key": "t1", "trackId": "id-1", "streamId": "s-1", "origin": "track-event", "at": t0 as i64 - 500}),
        json!({"index": 2, "key": "t2", "trackId": "id-2", "streamId": "", "origin": "track-event", "at": t0 as i64}),
        json!({"index": 2, "key": "t2", "trackId": "id-2", "label": "mic", "streamId": "s-2", "origin": "track-event", "at": t0 as i64}),
    ];
    let tracks_text: String = tracks_lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(audio.join("tracks.jsonl"), tracks_text).unwrap();

    let events = vec![
        json!({"type": "track", "at": t0 as i64, "trackId": "id-1", "label": "", "streamId": "s-1", "origin": "track-event"}),
        json!({"type": "state", "at": (t0 + 500.0) as i64, "inCall": true,
               "participants": [{"id": "self", "name": "Бот", "isSelf": true}, {"id": "p1", "name": "Анна Петрова", "isSelf": false}],
               "speakingIds": ["p1"]}),
        json!({"type": "state", "at": (t0 + 1000.0) as i64, "inCall": true,
               "participants": [{"id": "self", "name": "Бот", "isSelf": true}, {"id": "p1", "name": "Анна Петрова", "isSelf": false}, {"id": "p2", "name": "Boris Ivanov", "isSelf": false}],
               "speakingIds": ["self", "p2"]}),
        json!({"type": "state", "at": (t0 + 1500.0) as i64, "inCall": false, "participants": [], "speakingIds": []}),
    ];
    let mut events_text: String = events.iter().map(|e| format!("{e}\n")).collect();
    events_text.push_str("{\"type\": \"state\", \"at\": 123"); // недописанная строка
    fs::write(root.join("events.jsonl"), events_text).unwrap();
    t0
}

#[test]
fn load_session_reconstructs_tracks_and_timeline() {
    let tmp = tempfile::tempdir().unwrap();
    let t0 = write_pcm_session(tmp.path());
    let s = load_session(tmp.path()).unwrap();
    assert!((s.t0_ms - t0).abs() < 1e-6);
    assert_eq!(s.tracks.len(), 2);
    let (t1, t2) = (&s.tracks[0], &s.tracks[1]);
    assert_eq!(t1.key, "t1");
    assert_eq!(t1.offset_sec, 0.0);
    assert!((t1.duration_sec() - 4.0 * CHUNK_SEC).abs() < 1e-9);
    assert!((t1.rms[1] - 0.02).abs() < 1e-5);
    assert_eq!(t1.rms_at(0.1), 0.0);
    assert!((t1.rms_at(0.3) - 0.02).abs() < 1e-5);
    assert_eq!(t1.rms_at(10.0), 0.0);
    assert_eq!(t1.rms_at(-1.0), 0.0);
    assert!((t1.frame_times[2] - 2.0 * CHUNK_SEC).abs() < 1e-9);
    assert!((t1.pcm[0] - 1000.0 / 32768.0).abs() < 1e-7);

    assert!((t2.offset_sec - CHUNK_SEC).abs() < 1e-9);
    assert_eq!(t2.label, "mic");
    assert_eq!(t2.stream_id, "s-2");
    assert!((t2.frame_times[1] - 2.0 * CHUNK_SEC).abs() < 1e-9);
    assert!((t2.end_sec() - 4.0 * CHUNK_SEC).abs() < 1e-9);

    assert_eq!(s.snapshots.len(), 2);
    assert_eq!(s.snapshots[0].speaking_names, vec!["Анна Петрова"]);
    assert_eq!(s.snapshots[1].speaking_names, vec!["Boris Ivanov"]);
    assert_eq!(s.snapshots[1].remote_names, vec!["Анна Петрова", "Boris Ivanov"]);
    assert!((s.snapshots[1].t - 1.0).abs() < 1e-9);
    assert_eq!(s.participants_all, vec!["Анна Петрова", "Boris Ivanov"]);
    assert!((s.duration_sec - 2.0).abs() < 1e-9);
}

#[test]
fn mix_tracks_aligns_by_offset() {
    let tmp = tempfile::tempdir().unwrap();
    write_pcm_session(tmp.path());
    let s = load_session(tmp.path()).unwrap();
    let mix = mix_tracks(&s.tracks);
    assert_eq!(mix.len(), 4 * CHUNK_SAMPLES);
    let first = 1000.0 / 32768.0;
    let second = -2000.0 / 32768.0;
    assert!((mix[0] - first).abs() < 1e-6);
    assert!((mix[CHUNK_SAMPLES + 10] - (first + second)).abs() < 1e-6);
    assert!(mix.iter().all(|x| x.abs() <= 1.0));
}

#[test]
fn build_snapshots_ambiguous_names_and_self_speaking() {
    let events = vec![
        json!({"type": "state", "at": 1000, "inCall": true,
               "participants": [{"id": "a", "name": "Иван", "isSelf": false}, {"id": "b", "name": "Иван", "isSelf": false}],
               "speakingIds": ["a"]}),
        json!({"type": "state", "at": 2000, "inCall": true,
               "participants": [{"id": "self", "name": "Бот", "isSelf": true}, {"id": "a", "name": "Анна", "isSelf": false}],
               "speakingIds": ["self", "a"]}),
    ];
    let snaps = build_snapshots(&events, 0.0);
    assert!(snaps[0].speaking_names.is_empty());
    assert_eq!(snaps[0].remote_names, vec!["Иван"]);
    assert_eq!(snaps[1].speaking_names, vec!["Анна"]);
}

#[test]
fn load_session_teams_prefers_main_audio_mix() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let audio = root.join("audio");
    fs::create_dir_all(&audio).unwrap();
    let t0 = 1_000_000.0f64;
    let meta = json!({
        "version": 1, "platform": "teams",
        "url": "https://teams.microsoft.com/l/meetup-join/19%3ameeting_test%40thread.v2/0",
        "room": "teams_test", "botName": "Бот", "joinEpochMs": t0,
        "timezoneOffsetMin": -180, "durationSec": 1.0, "endedReason": "meeting_ended"
    });
    fs::write(root.join("meta.json"), serde_json::to_string(&meta).unwrap()).unwrap();

    let pcm = vec![0u8; CHUNK_SAMPLES * 2];
    for key in ["t1", "t2"] {
        fs::write(audio.join(format!("{key}.pcm")), &pcm).unwrap();
        fs::write(audio.join(format!("{key}.rms.jsonl")), format!("{}\n", json!({"i": 0, "at": t0 as i64, "rms": 0.0}))).unwrap();
    }
    let tracks = [
        json!({"index": 1, "key": "t1", "trackId": "mainAudio-mix", "streamId": "s1", "origin": "track-event", "at": t0 as i64}),
        json!({"index": 2, "key": "t2", "trackId": "redundant-track", "streamId": "s2", "origin": "track-event", "at": t0 as i64}),
    ];
    let text: String = tracks.iter().map(|l| format!("{l}\n")).collect();
    fs::write(audio.join("tracks.jsonl"), text).unwrap();

    let s = load_session(root).unwrap();
    assert_eq!(s.tracks.len(), 1, "должен остаться только mainAudio-микс");
    assert_eq!(s.tracks[0].key, "t1");
    assert_eq!(s.tracks[0].track_id, "mainAudio-mix");
}

#[test]
fn load_session_errors() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(load_session(&tmp.path().join("нет-такого")).is_err());
}

#[test]
fn wav_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let pcm: Vec<f32> = (0..SAMPLE_RATE as usize)
        .map(|i| (i as f32 * 0.02).sin() * 0.5)
        .collect();
    let path = tmp.path().join("a.wav");
    write_wav(&path, &pcm, SAMPLE_RATE).unwrap();
    let (back, rate) = read_wav_pcm(&path).unwrap();
    assert_eq!(rate, SAMPLE_RATE);
    assert_eq!(back.len(), pcm.len());
    for (a, b) in back.iter().zip(pcm.iter()) {
        assert!((a - b).abs() < 0.001);
    }
}

#[test]
fn decode_base64_works() {
    assert_eq!(decode_base64(""), b"");
    assert_eq!(decode_base64("SGVsbG8="), b"Hello");
    assert_eq!(decode_base64("AAECAwQ="), &[0u8, 1, 2, 3, 4]);
    // все 256 значений байта через base64
    let bytes: Vec<u8> = (0..=255u8).collect();
    let b64 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v8PHy8/T19vf4+fr7/P3+/w==";
    assert_eq!(decode_base64(b64), bytes);
}

#[test]
fn recorder_writes_session_readable_by_loader() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sess");
    let mut rec = SessionRecorder::new(&dir, SAMPLE_RATE, CHUNK_SAMPLES).unwrap();
    let t0 = 1_700_000_000_000.0f64;
    assert!(rec
        .on_event_json(&json!({"type": "track", "at": t0 as i64, "trackId": "id-1", "label": "remote audio", "streamId": "s-1", "origin": "track-event"}).to_string())
        .is_some());
    rec.on_event_json(&json!({"type": "state", "at": (t0 + 300.0) as i64, "inCall": true,
        "participants": [{"id": "p1", "name": "Анна Петрова", "isSelf": false}, {"id": "self", "name": "Бот", "isSelf": true}],
        "speakingIds": ["p1"]}).to_string());

    // Два кадра: base64 от 4096 сэмплов Int16 (1000).
    let mut frame = Vec::new();
    for _ in 0..CHUNK_SAMPLES {
        frame.extend_from_slice(&1000i16.to_le_bytes());
    }
    const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b64_bytes: Vec<u8> = frame.chunks(3).flat_map(|c| {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        let mut out = vec![B64[((n >> 18) & 63) as usize], B64[((n >> 12) & 63) as usize]];
        out.push(if c.len() > 1 { B64[((n >> 6) & 63) as usize] } else { b'=' });
        out.push(if c.len() > 2 { B64[(n & 63) as usize] } else { b'=' });
        out
    }).collect();
    let b64 = String::from_utf8(b64_bytes).unwrap();
    rec.on_audio("id-1", 0, t0, 0.05, &frame);
    rec.on_audio("id-1", 1, t0 + 256.0, 0.07, &frame);
    // повторный (устаревший) кадр игнорируется
    rec.on_audio("id-1", 0, t0, 0.05, &frame);
    assert_eq!(rec.stats.stale_frames, 1);
    // пропуск кадра: заполняется тишиной
    rec.on_audio("id-1", 3, t0 + 768.0, 0.02, &decode_base64(&b64));

    let meta = json!({"version": 1, "url": "https://telemost.yandex.ru/j/12345678901234", "room": "12345678901234",
        "botName": "Бот", "joinEpochMs": t0, "timezoneOffsetMin": -180, "endedReason": "meeting_ended"});
    let full = rec.finalize(&meta).unwrap();
    assert_eq!(full["tracks"].as_array().unwrap().len(), 1);
    assert_eq!(full["tracks"][0]["key"], "t1");
    assert_eq!(full["participantsSeen"], json!(["Анна Петрова"]));

    let s = load_session(&dir).unwrap();
    assert_eq!(s.tracks.len(), 1);
    let t = &s.tracks[0];
    assert_eq!(t.rms.len(), 4);
    assert_eq!(t.rms[2], 0.0); // пропущенный кадр — тишина
    assert!((t.rms[0] - 0.05).abs() < 1e-5);
    assert!((t.rms[3] - 0.02).abs() < 1e-5);
    assert_eq!(t.pcm.len(), 4 * CHUNK_SAMPLES);
    assert!((t.pcm[0] - 1000.0 / 32768.0).abs() < 1e-6);
    assert_eq!(t.pcm[2 * CHUNK_SAMPLES], 0.0);
    assert_eq!(s.snapshots.len(), 1);
    assert_eq!(s.snapshots[0].speaking_names, vec!["Анна Петрова"]);
    assert_eq!(s.participants_all, vec!["Анна Петрова"]);
}
