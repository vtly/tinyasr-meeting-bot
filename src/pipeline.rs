//! Конвейер: сессия записи -> WAV -> распознавание TinyASR -> спикеры -> transcript.md / transcript.json.

use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::asr::{AsrEngine, ModelOptions};
use crate::diarize::{analyze, attribute_piece, Diarization};
use crate::session::{
    load_session, mix_tracks, write_wav, SAMPLE_RATE,
};
use crate::transcript::{
    collect_speakers, format_duration, format_local_time, merge_utterances, utterance_from_piece,
    DialogueBlock, TranscriptResult, Utterance,
};

#[derive(Debug, Clone)]
pub struct TranscribeOptions {
    pub model_dir: Option<PathBuf>,
    pub pack: Option<String>,
    pub lang: String, // "auto" | код языка
    pub beam: usize,
    pub threads: Option<usize>,
    pub merge_gap: f64,
    pub max_block_sec: f64,
    pub context: Option<String>,
    pub write_wavs: bool,
    pub out_md: Option<PathBuf>,
}

impl Default for TranscribeOptions {
    fn default() -> Self {
        Self {
            model_dir: None,
            pack: None,
            lang: "auto".to_string(),
            beam: 4,
            threads: None,
            merge_gap: 15.0,
            max_block_sec: 180.0,
            context: None,
            write_wavs: true,
            out_md: None,
        }
    }
}

type Progress<'a> = &'a mut dyn FnMut(&str);

fn resolve_language(
    engine: &AsrEngine,
    mix_pcm: &[f32],
    opts: &TranscribeOptions,
    warnings: &mut Vec<String>,
) -> Result<(String, String, f64), String> {
    let requested = opts.lang.trim();
    if !requested.is_empty() && !requested.eq_ignore_ascii_case("auto") {
        return Ok((engine.resolve_language(requested)?, "manual".to_string(), 0.0));
    }
    if engine.has_lid() && mix_pcm.len() > SAMPLE_RATE as usize {
        if let Some((detected, prob)) = engine.detect_language(mix_pcm) {
            let code = engine.resolve_language(&detected)?;
            return Ok((code, "auto".to_string(), prob as f64));
        }
    }
    let langs = engine.languages();
    let chosen = langs
        .iter()
        .find(|c| c.eq_ignore_ascii_case("ru"))
        .cloned()
        .unwrap_or_else(|| langs.first().cloned().unwrap_or_else(|| "ru".to_string()));
    warnings.push("Язык не определён по звуку (в записи нет речи?) — используется язык по умолчанию.".to_string());
    Ok((chosen, "fallback".to_string(), 0.0))
}

fn assignment_json(a: &crate::diarize::TrackAssignment) -> Value {
    let mut votes = Map::new();
    for (k, v) in &a.votes {
        votes.insert(k.clone(), json!(v));
    }
    json!({
        "key": a.key,
        "index": a.index,
        "speaker": a.speaker,
        "named": a.named(),
        "confidence": a.confidence,
        "votes": votes,
        "voicedFrames": a.voiced_frames,
        "silent": a.silent,
    })
}

pub fn transcribe_session(
    session_dir: &Path,
    opts: &TranscribeOptions,
    progress: Progress<'_>,
) -> Result<TranscriptResult, String> {
    let session = load_session(session_dir)?;
    if session.tracks.is_empty() {
        return Err(format!(
            "В сессии нет записанного аудио ({}). Бот, вероятно, не подключился к встрече или никто не говорил.",
            session.dir.display()
        ));
    }

    let engine = AsrEngine::load(&ModelOptions {
        model_dir: opts.model_dir.clone(),
        pack: opts.pack.clone(),
        threads: opts.threads,
    })?;
    let threads = Some(engine.threads);
    let mut warnings: Vec<String> = Vec::new();

    // 1. WAV-файлы (для прослушивания и архива) и общий микс.
    let mut audio_files: Vec<(String, String)> = Vec::new();
    let mix_pcm: Vec<f32>;
    if opts.write_wavs {
        for tr in &session.tracks {
            let wav_path = session.dir.join("audio").join(format!("{}.wav", tr.key));
            write_wav(&wav_path, &tr.pcm, SAMPLE_RATE)?;
            audio_files.push((tr.key.clone(), format!("audio/{}.wav", tr.key)));
        }
        mix_pcm = mix_tracks(&session.tracks);
        if !mix_pcm.is_empty() {
            write_wav(&session.dir.join("audio").join("mix.wav"), &mix_pcm, SAMPLE_RATE)?;
            audio_files.push(("mix".to_string(), "audio/mix.wav".to_string()));
        }
    } else {
        mix_pcm = mix_tracks(&session.tracks);
    }

    let dir_name = session.dir.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    progress(&format!(
        "Сессия {dir_name}: дорожек {}, длительность {}, модель {}",
        session.tracks.len(),
        format_duration(session.duration_sec),
        engine.pack
    ));

    let (lang, lang_source, lang_prob) = resolve_language(&engine, &mix_pcm, opts, &mut warnings)?;
    if lang_source == "auto" {
        progress(&format!("Язык по звуку: {lang} (p={lang_prob:.2})"));
    } else {
        progress(&format!("Язык распознавания: {lang}"));
    }

    // 2. Спикеры: раскладка по дорожкам / таймлайн говорящего.
    let diag: Diarization = analyze(&session.tracks, &session.snapshots, &session.participants_all);
    if diag.mode == "mixed" {
        progress(&format!(
            "Одна общая дорожка на {} участников — спикеров определяем по интерфейсу",
            diag.max_remotes
        ));
    } else {
        let named = diag.assignments.iter().filter(|a| a.named()).count();
        progress(&format!(
            "Дорожек: {}, из них с именем спикера: {named}",
            diag.assignments.len()
        ));
    }
    if session.snapshots.is_empty() {
        warnings.push(
            "Интерфейс не прислал ни одного снимка ростера (индикатор говорящего недоступен) — спикеры подписаны по номерам дорожек."
                .to_string(),
        );
    }

    // 3. Распознавание.
    let mut utterances: Vec<Utterance> = Vec::new();
    if diag.mode == "mixed" {
        progress(&format!(
            "Распознаём общую дорожку ({} аудио)…",
            format_duration(mix_pcm.len() as f64 / SAMPLE_RATE as f64)
        ));
        let started = Instant::now();
        let mut n_utt = 0usize;
        engine.transcribe(&mix_pcm, &lang, opts.beam, opts.context.as_deref(), |words| {
            if let Some(mut u) = utterance_from_piece(words, 0.0, "", None) {
                u.speaker = attribute_piece(u.start, u.end, &diag.timeline);
                utterances.push(u);
                n_utt += 1;
            }
        })?;
        progress(&format!("  готово: {n_utt} фрагментов за {:.1} с", started.elapsed().as_secs_f64()));
    } else {
        for tr in &session.tracks {
            let a = diag.assignments.iter().find(|a| a.key == tr.key);
            let speaker = a.map(|a| a.speaker.clone()).unwrap_or_else(|| format!("Спикер {}", tr.index));
            if a.map(|a| a.voiced_frames == 0).unwrap_or(false) {
                progress(&format!("Дорожка {}: речи нет, пропускаем", tr.key));
                continue;
            }
            progress(&format!(
                "Распознаём {} — {speaker}: {} аудио…",
                tr.key,
                format_duration(tr.duration_sec())
            ));
            let started = Instant::now();
            let mut n_utt = 0usize;
            engine.transcribe(&tr.pcm, &lang, opts.beam, opts.context.as_deref(), |words| {
                if let Some(u) = utterance_from_piece(words, tr.offset_sec, &speaker, Some(&tr.key)) {
                    utterances.push(u);
                    n_utt += 1;
                }
            })?;
            progress(&format!("  готово: {n_utt} фрагментов за {:.1} с", started.elapsed().as_secs_f64()));
        }
    }

    // 4. Блоки диалога и итоговый результат.
    let blocks: Vec<DialogueBlock> = merge_utterances(&utterances, opts.merge_gap, opts.max_block_sec, 1200);
    let speakers = collect_speakers(&blocks);

    let mut tracks_summary: Vec<Value> = Vec::new();
    for tr in &session.tracks {
        let a = diag.assignments.iter().find(|a| a.key == tr.key);
        tracks_summary.push(json!({
            "key": tr.key,
            "index": tr.index,
            "trackId": tr.track_id,
            "streamId": tr.stream_id,
            "origin": tr.origin,
            "offsetSec": (tr.offset_sec * 1000.0).round() / 1000.0,
            "durationSec": (tr.duration_sec() * 1000.0).round() / 1000.0,
            "voicedFrames": a.map(|a| a.voiced_frames).unwrap_or(0),
            "silent": a.map(|a| a.silent).unwrap_or(false),
            "speaker": a.map(|a| a.speaker.clone()).unwrap_or_else(|| format!("Спикер {}", tr.index)),
            "named": a.map(|a| a.named()).unwrap_or(false),
            "confidence": a.map(|a| a.confidence).unwrap_or(0.0),
            "votes": a.map(assignment_json).map(|v| v["votes"].clone()).unwrap_or_else(|| json!({})),
        }));
    }

    let mut duration_sec = session.duration_sec.max(mix_pcm.len() as f64 / SAMPLE_RATE as f64);
    for u in &utterances {
        duration_sec = duration_sec.max(u.end);
    }

    let t_start_ms = session
        .meta
        .get("joinEpochMs")
        .and_then(|v| v.as_f64())
        .unwrap_or(session.t0_ms);
    let tz_offset = session
        .meta
        .get("timezoneOffsetMin")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as i32;

    let mut result = TranscriptResult {
        session_dir: session.dir.clone(),
        platform: session
            .meta
            .get("platform")
            .and_then(|v| v.as_str())
            .unwrap_or("telemost")
            .to_string(),
        url: session.meta.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        room: session.meta.get("room").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        bot_name: session.meta.get("botName").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        started_local: format_local_time(Some(t_start_ms), tz_offset),
        duration_sec,
        lang,
        lang_source,
        lang_prob,
        pack: engine.pack.clone(),
        beam: opts.beam,
        threads,
        blocks,
        diarization: diag,
        participants: session.participants_all.clone(),
        speakers,
        tracks_summary,
        warnings,
        ended_reason: session.meta.get("endedReason").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        audio_files,
        markdown_path: None,
        json_path: None,
    };

    // 5. Файлы результата.
    let markdown = result.render_markdown();
    let md_path = opts
        .out_md
        .clone()
        .unwrap_or_else(|| session.dir.join("transcript.md"));
    if let Some(parent) = md_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
    }
    fs::write(&md_path, markdown).map_err(|e| format!("{}: {e}", md_path.display()))?;
    let json_path = md_path.with_extension("json");
    let json_text = serde_json::to_string_pretty(&result.to_json()).map_err(|e| e.to_string())?;
    fs::write(&json_path, format!("{json_text}\n")).map_err(|e| format!("{}: {e}", json_path.display()))?;
    result.markdown_path = Some(md_path);
    result.json_path = Some(json_path);
    Ok(result)
}
