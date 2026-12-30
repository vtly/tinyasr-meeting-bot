//! Сборка расшифровки из распознанных фрагментов и рендер в Markdown/JSON.

use crate::diarize::{Diarization, TrackAssignment};
use chrono::{FixedOffset, TimeZone};
use serde_json::{json, Map, Value};
use std::path::PathBuf;

pub fn language_name(code: &str) -> Option<&'static str> {
    let base = code.split('-').next().unwrap_or(code).to_lowercase();
    Some(match base.as_str() {
        "ru" => "русский",
        "en" => "английский",
        "uk" => "украинский",
        "de" => "немецкий",
        "fr" => "французский",
        "es" => "испанский",
        "it" => "итальянский",
        "pt" => "португальский",
        "pl" => "польский",
        "tr" => "турецкий",
        "kk" => "казахский",
        "uz" => "узбекский",
        "be" => "белорусский",
        "zh" => "китайский",
        "ja" => "японский",
        "ko" => "корейский",
        "ar" => "арабский",
        "he" => "иврит",
        "hi" => "хинди",
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Utterance {
    pub speaker: String,
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub track: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DialogueBlock {
    pub speaker: String,
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub parts: usize,
    pub utterances: Vec<Utterance>,
}

pub struct TranscriptResult {
    pub session_dir: PathBuf,
    pub platform: String, // "telemost" | "teams"
    pub url: String,
    pub room: String,
    pub bot_name: String,
    pub started_local: String,
    pub duration_sec: f64,
    pub lang: String,
    pub lang_source: String, // "auto" | "manual" | "fallback"
    pub lang_prob: f64,
    pub pack: String,
    pub beam: usize,
    pub threads: Option<usize>,
    pub blocks: Vec<DialogueBlock>,
    pub diarization: Diarization,
    pub participants: Vec<String>,
    pub speakers: Vec<String>,
    pub tracks_summary: Vec<Value>,
    pub warnings: Vec<String>,
    pub ended_reason: String,
    pub audio_files: Vec<(String, String)>,
    pub markdown_path: Option<PathBuf>,
    pub json_path: Option<PathBuf>,
}

// ---------------------------------------------------------------------------------------------
// Текст из слов TinyASR
// ---------------------------------------------------------------------------------------------

/// Склеить слова TinyASR в текст: учесть join (без пробела) и маркеры абзацев tinypar («\n», «\n\n»).
pub fn words_to_text(words: &[tinyasr::Word]) -> String {
    let mut out = String::new();
    for w in words {
        let text = w.text.as_str();
        if text.is_empty() {
            continue;
        }
        if text.trim().is_empty() || text == "\n" || text == "\n\n" {
            let breaks = text.matches('\n').count();
            if breaks > 0 {
                let trimmed = out.trim_end().len();
                out.truncate(trimmed);
                if !out.is_empty() {
                    if breaks >= 2 {
                        out.push_str("\n\n");
                    } else {
                        out.push('\n');
                    }
                }
            }
            continue;
        }
        let ends_break = out.ends_with('\n') || out.ends_with(' ');
        if !out.is_empty() && !ends_break && !w.join {
            out.push(' ');
        }
        out.push_str(text);
    }
    let lines: Vec<&str> = out.split('\n').map(|l| l.trim()).collect();
    let mut text = lines.join("\n");
    text = text.trim().to_string();
    while text.contains("\n\n\n") {
        text = text.replace("\n\n\n", "\n\n");
    }
    text
}

/// Один фрагмент (список слов) TinyASR -> реплика с абсолютным временем.
pub fn utterance_from_piece(
    words: &[tinyasr::Word],
    offset_sec: f64,
    speaker: &str,
    track: Option<&str>,
) -> Option<Utterance> {
    let text = words_to_text(words);
    if text.is_empty() {
        return None;
    }
    let mut start = f64::INFINITY;
    let mut end = f64::NEG_INFINITY;
    for w in words {
        if w.start.is_finite() && w.end.is_finite() {
            start = start.min(w.start as f64);
            end = end.max(w.end as f64);
        }
    }
    if !start.is_finite() || !end.is_finite() {
        return None;
    }
    let mut start = offset_sec + start;
    let mut end = offset_sec + end;
    if end < start {
        end = start;
    }
    start = start.max(0.0);
    end = end.max(0.0);
    Some(Utterance {
        speaker: speaker.to_string(),
        start,
        end,
        text,
        track: track.map(|s| s.to_string()),
    })
}

// ---------------------------------------------------------------------------------------------
// Склейка реплик в блоки диалога
// ---------------------------------------------------------------------------------------------

fn join_texts(left: &str, right: &str) -> String {
    if left.is_empty() {
        return right.to_string();
    }
    if right.is_empty() {
        return left.to_string();
    }
    if left.ends_with('\n') {
        format!("{left}{right}")
    } else {
        format!("{left} {right}")
    }
}

/// Склеить подряд идущие реплики одного спикера (пауза <= merge_gap) в абзацы диалога.
pub fn merge_utterances(
    utterances: &[Utterance],
    merge_gap: f64,
    max_block_sec: f64,
    max_block_chars: usize,
) -> Vec<DialogueBlock> {
    let mut ordered: Vec<&Utterance> = utterances.iter().collect();
    ordered.sort_by(|a, b| {
        a.start
            .partial_cmp(&b.start)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.end.partial_cmp(&b.end).unwrap_or(std::cmp::Ordering::Equal))
    });
    let mut blocks: Vec<DialogueBlock> = Vec::new();
    for u in ordered {
        if let Some(last) = blocks.last_mut() {
            let gap = u.start - last.end;
            let would_sec = last.end.max(u.end) - last.start;
            let would_chars = last.text.chars().count() + 1 + u.text.chars().count();
            if last.speaker == u.speaker
                && gap <= merge_gap
                && would_sec <= max_block_sec
                && would_chars <= max_block_chars
            {
                last.text = join_texts(&last.text, &u.text);
                last.end = last.end.max(u.end);
                last.parts += 1;
                last.utterances.push(u.clone());
                continue;
            }
        }
        blocks.push(DialogueBlock {
            speaker: u.speaker.clone(),
            start: u.start,
            end: u.end,
            text: u.text.clone(),
            parts: 1,
            utterances: vec![u.clone()],
        });
    }
    blocks
}

pub fn collect_speakers(blocks: &[DialogueBlock]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for b in blocks {
        if !seen.contains(&b.speaker) {
            seen.push(b.speaker.clone());
        }
    }
    seen
}

// ---------------------------------------------------------------------------------------------
// Форматирование
// ---------------------------------------------------------------------------------------------

pub fn format_timestamp(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let (h, rem) = (total / 3600, total % 3600);
    let (m, s) = (rem / 60, rem % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

pub fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let (h, rem) = (total / 3600, total % 3600);
    let (m, s) = (rem / 60, rem % 60);
    format!("{h:02}:{m:02}:{s:02}")
}

/// Время начала встречи по местному времени (tz_offset_min — как Date.getTimezoneOffset: UTC = local + offset).
pub fn format_local_time(t0_ms: Option<f64>, tz_offset_min: i32) -> String {
    let Some(t0_ms) = t0_ms else {
        return "—".to_string();
    };
    let Some(offset) = FixedOffset::east_opt(-tz_offset_min * 60) else {
        return "—".to_string();
    };
    match offset.timestamp_millis_opt(t0_ms.round() as i64) {
        chrono::LocalResult::Single(dt) => {
            let sign = if tz_offset_min <= 0 { "+" } else { "-" };
            let abs = tz_offset_min.abs();
            format!("{} (UTC{}{:02}:{:02})", dt.format("%d.%m.%Y, %H:%M:%S"), sign, abs / 60, abs % 60)
        }
        _ => "—".to_string(),
    }
}

fn md_escape_cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

fn assignment_to_json(a: &TrackAssignment) -> Value {
    let mut votes = Map::new();
    for (k, v) in &a.votes {
        votes.insert(k.clone(), json!(v));
    }
    json!({
        "key": a.key,
        "index": a.index,
        "speaker": a.speaker,
        "mapped_name": a.mapped_name,
        "confidence": a.confidence,
        "votes": votes,
        "voiced_frames": a.voiced_frames,
        "silent": a.silent,
    })
}

impl TranscriptResult {
    pub fn to_json(&self) -> Value {
        let diag = &self.diarization;
        let mut audio = Map::new();
        for (k, v) in &self.audio_files {
            audio.insert(k.clone(), json!(v));
        }
        json!({
            "sessionDir": self.session_dir.to_string_lossy(),
            "platform": self.platform,
            "url": self.url,
            "room": self.room,
            "botName": self.bot_name,
            "startedLocal": self.started_local,
            "durationSec": (self.duration_sec * 100.0).round() / 100.0,
            "language": {"code": self.lang, "source": self.lang_source, "probability": (self.lang_prob * 1000.0).round() / 1000.0},
            "model": {"pack": self.pack, "beam": self.beam, "threads": self.threads, "name": "TinyASR"},
            "participants": self.participants,
            "speakers": self.speakers,
            "diarization": {
                "mode": diag.mode,
                "maxRemotes": diag.max_remotes,
                "assignments": diag.assignments.iter().map(assignment_to_json).collect::<Vec<_>>(),
            },
            "tracks": self.tracks_summary,
            "speakersBlocks": self.blocks.iter().map(|b| json!({
                "speaker": b.speaker,
                "start": (b.start * 100.0).round() / 100.0,
                "end": (b.end * 100.0).round() / 100.0,
                "text": b.text,
                "parts": b.parts,
                "utterances": b.utterances.iter().map(|u| json!({
                    "speaker": u.speaker,
                    "start": (u.start * 100.0).round() / 100.0,
                    "end": (u.end * 100.0).round() / 100.0,
                    "text": u.text,
                    "track": u.track,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "warnings": self.warnings,
            "endedReason": self.ended_reason,
            "audioFiles": audio,
        })
    }

    pub fn render_markdown(&self) -> String {
        let diag = &self.diarization;
        let lang_name = language_name(&self.lang);
        let lang_note = match self.lang_source.as_str() {
            "auto" => format!("определён автоматически по звуку, p={:.2}", self.lang_prob),
            "manual" => "задан вручную".to_string(),
            _ => "по умолчанию (речь/язык не определены)".to_string(),
        };
        let lang_label = match lang_name {
            Some(name) => format!("{name} (`{}`)", self.lang),
            None => format!("`{}`", self.lang),
        };
        let (platform_name, platform_note) = match self.platform.as_str() {
            "teams" => ("Microsoft Teams", "Microsoft Teams"),
            "nextcloud" => ("Nextcloud Talk", "Nextcloud Talk"),
            _ => ("Яндекс Телемосте", "Телемоста"),
        };
        let diar_note = if diag.mode == "mixed" {
            format!("по индикатору говорящего в интерфейсе {platform_note} (общая дорожка на нескольких участников)")
        } else {
            let mut s = "по отдельным аудиодорожкам участников".to_string();
            if diag.assignments.iter().any(|a| a.named()) {
                s.push_str(&format!(
                    "; имена сопоставлены с индикатором говорящего в интерфейсе {platform_note}"
                ));
            } else {
                s.push_str("; индикатор говорящего не сработал — спикеры подписаны по номерам дорожек");
            }
            s
        };

        let mut lines: Vec<String> = Vec::new();
        lines.push(format!("# Расшифровка встречи в {platform_name}"));
        lines.push(String::new());
        lines.push("| | |".to_string());
        lines.push("|---|---|".to_string());
        lines.push(format!("| **Ссылка** | {} |", md_escape_cell(&self.url)));
        lines.push(format!("| **Начало записи** | {} |", self.started_local));
        lines.push(format!("| **Длительность** | {} |", format_duration(self.duration_sec)));
        let participants = if self.participants.is_empty() {
            "—".to_string()
        } else {
            self.participants.join(", ")
        };
        lines.push(format!("| **Участники** | {} |", md_escape_cell(&participants)));
        let speakers = if self.speakers.is_empty() {
            "—".to_string()
        } else {
            self.speakers.join(", ")
        };
        lines.push(format!("| **Спикеры в расшифровке** | {} |", md_escape_cell(&speakers)));
        lines.push(format!("| **Язык** | {lang_label} — {lang_note} |"));
        lines.push(format!(
            "| **Модель** | TinyASR `{}` (INT4), полный контекст, beam={} |",
            self.pack, self.beam
        ));
        lines.push(format!("| **Разделение по спикерам** | {diar_note} |"));
        lines.push(String::new());
        lines.push("## Расшифровка".to_string());
        lines.push(String::new());

        if self.blocks.is_empty() {
            lines.push("_Речь не распознана: в записи только тишина или шум._".to_string());
            lines.push(String::new());
        }
        for block in &self.blocks {
            lines.push(format!("**[{}] {}:**", format_timestamp(block.start), block.speaker));
            lines.push(String::new());
            lines.push(block.text.clone());
            lines.push(String::new());
        }

        lines.push("---".to_string());
        lines.push(String::new());
        lines.push("## Технические детали".to_string());
        lines.push(String::new());
        if !self.audio_files.is_empty() {
            let files: Vec<String> = self.audio_files.iter().map(|(_, v)| format!("`{v}`")).collect();
            lines.push(format!("- **Аудио (16 кГц, моно):** {}.", files.join(", ")));
        }
        if diag.mode == "tracks" {
            lines.push("- **Дорожки и спикеры:**".to_string());
            for a in &diag.assignments {
                if a.silent {
                    lines.push(format!("  - `{}` — речи нет (тишина)", a.key));
                } else if a.named() {
                    lines.push(format!(
                        "  - `{}` → {} (уверенность {:.2}, кадров с речью {})",
                        a.key, a.speaker, a.confidence, a.voiced_frames
                    ));
                } else {
                    lines.push(format!(
                        "  - `{}` → {} (имя не определено, кадров с речью {})",
                        a.key, a.speaker, a.voiced_frames
                    ));
                }
            }
        } else {
            lines.push(format!(
                "- **Общая дорожка:** в ростере было до {} удалённых участников; спикеры определены по подсветке говорящего в интерфейсе.",
                diag.max_remotes
            ));
        }
        lines.push(format!(
            "- **Снимков состояния интерфейса:** {}.",
            diag.timeline.snapshots().len()
        ));
        for w in &self.warnings {
            lines.push(format!("- **Примечание:** {w}"));
        }
        lines.push(String::new());
        lines.join("\n")
    }
}
