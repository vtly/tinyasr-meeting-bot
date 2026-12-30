//! Интеграционные тесты: распознавание TinyASR на тестовой речи, сквозной сценарий на мок-Телемосте
//! (реальный браузер + CDP + перехват WebRTC + распознавание + Markdown), проверка ссылок.

mod common;

use common::MockTelemost;
use serde_json::Value;
use std::fs;
use std::path::Path;
use telemost_bot::asr::{AsrEngine, ModelOptions};
use telemost_bot::browser::find_browser;
use telemost_bot::pipeline::{transcribe_session, TranscribeOptions};
use telemost_bot::session::read_wav_pcm;
use telemost_bot::telemost::{platform_from_url, run_join, validate_meeting_url, Platform, RunOptions};
use telemost_bot::transcript::words_to_text;

fn fixture_audio(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/audio").join(name)
}

#[test]
fn asr_recognizes_tts_audio_and_detects_language() {
    let Ok(engine) = AsrEngine::load(&ModelOptions::default()) else {
        eprintln!("пропуск: модели TinyASR недоступны (соберите с models/ или укажите --model-dir)");
        return;
    };
    assert_eq!(engine.languages(), vec!["en", "ru", "uk"]);

    let (pcm, rate) = read_wav_pcm(&fixture_audio("anna.wav")).expect("read anna.wav");
    assert_eq!(rate, 16000);
    let mut text = String::new();
    engine
        .transcribe(&pcm, "ru", 4, None, |words| {
            text.push_str(&words_to_text(words));
            text.push(' ');
        })
        .expect("transcribe");
    let lower = text.to_lowercase();
    assert!(lower.contains("добрый день"), "текст: {text}");
    assert!(lower.contains("коллеги"), "текст: {text}");

    // Неверный язык — понятная ошибка.
    assert!(engine.resolve_language("de").is_err());

    let (lang, prob) = engine.detect_language(&pcm).expect("язык не определён");
    assert_eq!(lang, "ru");
    assert!(prob > 0.5, "p={prob}");

    // Тишина: речи нет — tinylid ничего не определяет.
    let silence = vec![0f32; 16000 * 3];
    assert!(engine.detect_language(&silence).is_none());
}

#[test]
fn validate_meeting_url_accepts_telemost_and_rejects_aliens() {
    assert!(validate_meeting_url("https://telemost.yandex.ru/j/12345678901234", false).is_ok());
    assert!(validate_meeting_url("https://telemost.yandex.com/j/12345678901234?x=1", false).is_ok());
    assert!(validate_meeting_url("https://example.com/j/12345678901234", false).is_err());
    assert!(validate_meeting_url("https://telemost.yandex.ru/j/abc", false).is_err());
    assert!(validate_meeting_url("ftp://telemost.yandex.ru/j/123", false).is_err());
    assert!(validate_meeting_url("http://127.0.0.1:8080/j/123", false).is_err());
    assert!(validate_meeting_url("http://127.0.0.1:8080/j/123", true).is_ok());
    assert_eq!(telemost_bot::telemost::room_from_url("https://telemost.yandex.ru/j/12345678901234?foo=1"), "12345678901234");

    // Microsoft Teams: гостевая ссылка meetup-join, короткая ссылка /meet/ и локальный мок.
    let teams_join = "https://teams.microsoft.com/l/meetup-join/19%3ameeting_abc123def456%40thread.v2/0?context=%7b%22Tid%22%3a%22x%22%7d";
    assert!(validate_meeting_url(teams_join, false).is_ok());
    assert_eq!(platform_from_url(teams_join), Platform::Teams);
    assert_eq!(telemost_bot::telemost::room_from_url(teams_join), "teams_abc123def456");
    let teams_short = "https://teams.live.com/meet/1234567890123?p=abc";
    assert!(validate_meeting_url(teams_short, false).is_ok());
    assert_eq!(platform_from_url(teams_short), Platform::Teams);
    assert_eq!(telemost_bot::telemost::room_from_url(teams_short), "1234567890123");
    assert!(validate_meeting_url("https://teams.microsoft.com/l/chat/123", false).is_err());
    assert!(validate_meeting_url("https://example.com/meet/123", false).is_err());
    assert!(validate_meeting_url("http://127.0.0.1:8080/meet/123", true).is_ok());
    assert_eq!(platform_from_url("http://127.0.0.1:8080/meet/123"), Platform::Teams);
    assert_eq!(platform_from_url("http://127.0.0.1:8080/j/123"), Platform::Telemost);

    // Nextcloud Talk: self-hosted домен + /call/<токен> (в т.ч. index.php и подкаталог установки).
    let nc = "https://cloud.example.com/call/AbC123x";
    assert!(validate_meeting_url(nc, false).is_ok());
    assert_eq!(platform_from_url(nc), Platform::Nextcloud);
    assert_eq!(telemost_bot::telemost::room_from_url(nc), "nextcloud_AbC123x");
    assert!(validate_meeting_url("https://example.org/nextcloud/index.php/call/token_42", false).is_ok());
    assert_eq!(platform_from_url("https://example.org/nextcloud/index.php/call/token_42"), Platform::Nextcloud);
    assert!(validate_meeting_url("https://example.org/not-a-call", false).is_err());
    assert!(validate_meeting_url("http://127.0.0.1:8080/call/nc123456", true).is_ok());
    assert_eq!(platform_from_url("http://127.0.0.1:8080/call/nc123456"), Platform::Nextcloud);
}

#[test]
fn browser_mock_e2e_records_and_transcribes_meeting() {
    if find_browser(None).is_err() {
        eprintln!("пропуск: Chromium-совместимый браузер не найден");
        return;
    }
    if AsrEngine::load(&ModelOptions::default()).is_err() {
        eprintln!("пропуск: модели TinyASR недоступны");
        return;
    }
    let mock = MockTelemost::start();
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut log = |msg: &str| eprintln!("[join] {msg}");

    let ropts = RunOptions {
        url: mock.url(),
        name: "Тест-бот".to_string(),
        out_dir: tmp.path().join("sessions"),
        headed: false,
        debug: false,
        browser: None,
        max_duration_sec: 120.0,
        alone_timeout_sec: 30.0,
        empty_timeout_sec: 60.0,
        waiting_room_timeout_sec: 30.0,
        join_timeout_sec: 20.0,
        allow_local: true,
        extra_browser_args: Vec::new(),
    };
    let outcome = run_join(&ropts, &mut log).expect("run_join");
    let meta = &outcome.meta;

    assert_eq!(meta["endedReason"], "meeting_ended");
    assert_eq!(meta["botName"], "Тест-бот");
    let tracks = meta["tracks"].as_array().expect("tracks");
    assert_eq!(tracks.len(), 2, "должно быть записано 2 дорожки (Анна и Boris)");
    for tr in tracks {
        assert!(
            tr["frames"].as_u64().unwrap_or(0) > 20,
            "в дорожке {} слишком мало кадров: {}",
            tr["key"],
            tr["frames"]
        );
    }

    // Страница-мок сообщила, что бот ввёл имя и выключил микрофон с камерой до входа.
    let states = mock.states();
    let joined = states
        .iter()
        .find(|s| s["phase"] == "joined")
        .unwrap_or_else(|| panic!("страница не сообщила о входе в звонок: {states:?}"));
    assert_eq!(joined["name"], "Тест-бот");
    assert_eq!(joined["micMuted"], true, "микрофон должен быть выключен до входа");
    assert_eq!(joined["camMuted"], true, "камера должна быть выключена до входа");
    assert!(states.iter().any(|s| s["phase"] == "ended"), "симуляция не дошла до конца");

    let seen = meta["participantsSeen"].as_array().cloned().unwrap_or_default();
    assert!(seen.iter().any(|v| v == "Анна Петрова"), "ростер: {seen:?}");
    assert!(seen.iter().any(|v| v == "Boris Ivanov"), "ростер: {seen:?}");

    // События: снимки состояния звонка и подсветка говорящего.
    let events = telemost_bot::session::read_jsonl(&outcome.session_dir.join("events.jsonl"));
    let states_ev: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "state" && e["inCall"] == true)
        .collect();
    assert!(states_ev.len() >= 2, "в событиях нет снимков состояния звонка");
    assert!(
        states_ev.iter().any(|e| !e["speakingIds"].as_array().map(|a| a.is_empty()).unwrap_or(true)),
        "индикатор говорящего ни разу не сработал"
    );

    // Расшифровка.
    let topts = TranscribeOptions::default();
    let mut progress = |m: &str| eprintln!("[asr] {m}");
    let res = transcribe_session(&outcome.session_dir, &topts, &mut progress).expect("transcribe");
    assert_eq!(res.lang, "ru");
    assert_eq!(res.lang_source, "auto");
    assert_eq!(res.diarization.mode, "tracks");
    let mut speakers = res.speakers.clone();
    speakers.sort();
    assert_eq!(speakers, vec!["Boris Ivanov".to_string(), "Анна Петрова".to_string()]);

    let md = fs::read_to_string(res.markdown_path.as_ref().unwrap()).expect("transcript.md");
    assert!(md.contains("Анна Петрова") && md.contains("Boris Ivanov"));
    assert!(md.contains("**["), "в Markdown нет реплик с таймкодами");
    assert!(md.to_lowercase().contains("добрый день"), "не распознана реплика Анны:\n{md}");
    assert!(
        md.to_lowercase().contains("согласен с предложением"),
        "не распознана реплика Бориса:\n{md}"
    );
    assert!(md.contains("`t1` → Анна Петрова"));
    assert!(md.contains("`t2` → Boris Ivanov"));

    let json: Value =
        serde_json::from_str(&fs::read_to_string(res.json_path.as_ref().unwrap()).unwrap()).unwrap();
    assert_eq!(json["language"]["code"], "ru");
    assert_eq!(json["diarization"]["mode"], "tracks");
    let blocks = json["speakersBlocks"].as_array().expect("speakersBlocks");
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["speaker"], "Анна Петрова");
    assert_eq!(blocks[1]["speaker"], "Boris Ivanov");
    assert!(blocks[1]["start"].as_f64().unwrap() > blocks[0]["end"].as_f64().unwrap() - 1.0);
    for b in blocks {
        for u in b["utterances"].as_array().unwrap() {
            assert!(u["track"].is_string(), "у реплики должна быть указана дорожка");
        }
    }

    // WAV-артефакты.
    assert!(outcome.session_dir.join("audio/mix.wav").is_file());
    assert!(outcome.session_dir.join("audio/t1.wav").is_file());
    assert!(res.markdown_path.unwrap().is_file());
    assert!(res.json_path.unwrap().is_file());
}

#[test]
fn browser_mock_teams_e2e_records_and_transcribes_meeting() {
    if find_browser(None).is_err() {
        eprintln!("пропуск: Chromium-совместимый браузер не найден");
        return;
    }
    if AsrEngine::load(&ModelOptions::default()).is_err() {
        eprintln!("пропуск: модели TinyASR недоступны");
        return;
    }
    let mock = MockTelemost::start();
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut log = |msg: &str| eprintln!("[join-teams] {msg}");

    let ropts = RunOptions {
        url: mock.teams_url(),
        name: "Тест-бот".to_string(),
        out_dir: tmp.path().join("sessions"),
        headed: false,
        debug: false,
        browser: None,
        max_duration_sec: 120.0,
        alone_timeout_sec: 30.0,
        empty_timeout_sec: 60.0,
        waiting_room_timeout_sec: 30.0,
        join_timeout_sec: 20.0,
        allow_local: true,
        extra_browser_args: Vec::new(),
    };
    let outcome = run_join(&ropts, &mut log).expect("run_join teams");
    let meta = &outcome.meta;

    assert_eq!(meta["platform"], "teams");
    assert_eq!(meta["endedReason"], "meeting_ended");
    assert_eq!(meta["botName"], "Тест-бот");
    let tracks = meta["tracks"].as_array().expect("tracks");
    assert_eq!(tracks.len(), 2, "должно быть записано 2 дорожки (Анна и Boris)");
    for tr in tracks {
        assert!(
            tr["frames"].as_u64().unwrap_or(0) > 20,
            "в дорожке {} слишком мало кадров: {}",
            tr["key"],
            tr["frames"]
        );
    }

    let states = mock.states();
    let joined = states
        .iter()
        .find(|s| s["phase"] == "joined")
        .unwrap_or_else(|| panic!("страница Teams не сообщила о входе: {states:?}"));
    assert_eq!(joined["name"], "Тест-бот");
    assert_eq!(joined["micMuted"], true, "микрофон должен быть выключен до входа");
    assert_eq!(joined["camMuted"], true, "камера должна быть выключена до входа");
    assert_eq!(joined["computerAudio"], true, "должен быть выбран звук компьютера");
    assert!(states.iter().any(|s| s["phase"] == "ended"), "симуляция не дошла до конца");

    let seen = meta["participantsSeen"].as_array().cloned().unwrap_or_default();
    assert!(seen.iter().any(|v| v == "Анна Петрова"), "ростер Teams: {seen:?}");
    assert!(seen.iter().any(|v| v == "Boris Ivanov"), "ростер Teams: {seen:?}");

    let events = telemost_bot::session::read_jsonl(&outcome.session_dir.join("events.jsonl"));
    let states_ev: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "state" && e["inCall"] == true)
        .collect();
    assert!(states_ev.len() >= 2, "в событиях нет снимков состояния звонка Teams");
    assert!(
        states_ev.iter().any(|e| !e["speakingIds"].as_array().map(|a| a.is_empty()).unwrap_or(true)),
        "индикатор говорящего Teams ни разу не сработал"
    );

    let topts = TranscribeOptions::default();
    let mut progress = |m: &str| eprintln!("[asr] {m}");
    let res = transcribe_session(&outcome.session_dir, &topts, &mut progress).expect("transcribe teams");
    assert_eq!(res.lang, "ru");
    assert_eq!(res.diarization.mode, "tracks");
    let mut speakers = res.speakers.clone();
    speakers.sort();
    assert_eq!(speakers, vec!["Boris Ivanov".to_string(), "Анна Петрова".to_string()]);

    let md = fs::read_to_string(res.markdown_path.as_ref().unwrap()).expect("transcript.md");
    assert!(md.starts_with("# Расшифровка встречи в Microsoft Teams"), "заголовок:\n{md}");
    assert!(md.contains("Анна Петрова") && md.contains("Boris Ivanov"));
    assert!(md.to_lowercase().contains("добрый день"), "не распознана реплика Анны:\n{md}");
    assert!(md.contains("интерфейсе Microsoft Teams"), "примечание о платформе:\n{md}");
    let json: Value =
        serde_json::from_str(&fs::read_to_string(res.json_path.as_ref().unwrap()).unwrap()).unwrap();
    assert_eq!(json["platform"], "teams");
}

#[test]
fn browser_mock_nextcloud_e2e_records_and_transcribes_meeting() {
    if find_browser(None).is_err() {
        eprintln!("пропуск: Chromium-совместимый браузер не найден");
        return;
    }
    if AsrEngine::load(&ModelOptions::default()).is_err() {
        eprintln!("пропуск: модели TinyASR недоступны");
        return;
    }
    let mock = MockTelemost::start();
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut log = |msg: &str| eprintln!("[join-nextcloud] {msg}");

    let ropts = RunOptions {
        url: mock.nextcloud_url(),
        name: "Тест-бот".to_string(),
        out_dir: tmp.path().join("sessions"),
        headed: false,
        debug: false,
        browser: None,
        max_duration_sec: 120.0,
        alone_timeout_sec: 30.0,
        empty_timeout_sec: 60.0,
        waiting_room_timeout_sec: 30.0,
        join_timeout_sec: 20.0,
        allow_local: true,
        extra_browser_args: Vec::new(),
    };
    let outcome = run_join(&ropts, &mut log).expect("run_join nextcloud");
    let meta = &outcome.meta;

    assert_eq!(meta["platform"], "nextcloud");
    assert_eq!(meta["endedReason"], "meeting_ended");
    assert_eq!(meta["botName"], "Тест-бот");
    let tracks = meta["tracks"].as_array().expect("tracks");
    assert_eq!(tracks.len(), 2, "должно быть записано 2 дорожки (Анна и Boris)");
    for tr in tracks {
        assert!(
            tr["frames"].as_u64().unwrap_or(0) > 20,
            "в дорожке {} слишком мало кадров: {}",
            tr["key"],
            tr["frames"]
        );
    }

    let states = mock.states();
    let joined = states
        .iter()
        .find(|s| s["phase"] == "joined")
        .unwrap_or_else(|| panic!("страница Nextcloud Talk не сообщила о входе: {states:?}"));
    assert_eq!(joined["name"], "Тест-бот");
    assert_eq!(joined["audioDisabled"], true, "микрофон должен быть выключен до входа (BrowserStorage)");
    assert_eq!(joined["videoDisabled"], true, "камера должна быть выключена до входа (BrowserStorage)");
    assert!(states.iter().any(|s| s["phase"] == "ended"), "симуляция не дошла до конца");

    let seen = meta["participantsSeen"].as_array().cloned().unwrap_or_default();
    assert!(seen.iter().any(|v| v == "Анна Петрова"), "ростер Nextcloud Talk: {seen:?}");
    assert!(seen.iter().any(|v| v == "Boris Ivanov"), "ростер Nextcloud Talk: {seen:?}");

    let events = telemost_bot::session::read_jsonl(&outcome.session_dir.join("events.jsonl"));
    let states_ev: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "state" && e["inCall"] == true)
        .collect();
    assert!(states_ev.len() >= 2, "в событиях нет снимков состояния звонка Nextcloud Talk");
    assert!(
        states_ev.iter().any(|e| !e["speakingIds"].as_array().map(|a| a.is_empty()).unwrap_or(true)),
        "индикатор говорящего Nextcloud Talk ни разу не сработал"
    );

    let topts = TranscribeOptions::default();
    let mut progress = |m: &str| eprintln!("[asr] {m}");
    let res = transcribe_session(&outcome.session_dir, &topts, &mut progress).expect("transcribe nextcloud");
    assert_eq!(res.lang, "ru");
    assert_eq!(res.diarization.mode, "tracks");
    let mut speakers = res.speakers.clone();
    speakers.sort();
    assert_eq!(speakers, vec!["Boris Ivanov".to_string(), "Анна Петрова".to_string()]);

    let md = fs::read_to_string(res.markdown_path.as_ref().unwrap()).expect("transcript.md");
    assert!(md.starts_with("# Расшифровка встречи в Nextcloud Talk"), "заголовок:\n{md}");
    assert!(md.contains("Анна Петрова") && md.contains("Boris Ivanov"));
    assert!(md.to_lowercase().contains("добрый день"), "не распознана реплика Анны:\n{md}");
    assert!(md.contains("интерфейсе Nextcloud Talk"), "примечание о платформе:\n{md}");
    let json: Value =
        serde_json::from_str(&fs::read_to_string(res.json_path.as_ref().unwrap()).unwrap()).unwrap();
    assert_eq!(json["platform"], "nextcloud");
}
