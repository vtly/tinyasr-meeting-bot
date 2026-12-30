//! Чтение сессии записи (каталог sessions/<...>), которую пишет recorder.rs, и работа с аудио.
//!
//! Формат сессии (совместим с прежней версией бота на Node.js/Python):
//!   meta.json            метаданные встречи (ссылка, время входа, длительность, причина остановки)
//!   events.jsonl         события страницы: дорожки, снимки ростера и говорящих (type=state)
//!   audio/tracks.jsonl   описание дорожек t1, t2, …
//!   audio/t1.pcm         Int16 LE, моно, 16 кГц, с первого кадра дорожки
//!   audio/t1.rms.jsonl   громкость кадров: {"i": индекс кадра, "at": начало кадра, epoch мс, "rms": ...}

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

pub const SAMPLE_RATE: u32 = 16_000;
pub const CHUNK_SAMPLES: usize = 4096;
pub const CHUNK_SEC: f64 = CHUNK_SAMPLES as f64 / SAMPLE_RATE as f64; // 0.256 с
pub const CHUNK_MS: f64 = CHUNK_SEC * 1000.0;

#[derive(Debug, Clone)]
pub struct StateSnapshot {
    /// Снимок интерфейса звонка: кто в встрече и кого интерфейс показывает говорящим.
    pub at_ms: i64,
    pub t: f64, // секунды от начала записи
    pub participants: Vec<Value>,
    pub speaking_ids: Vec<String>,
    pub speaking_names: Vec<String>, // имена удалённых участников, показанных говорящими
    pub remote_names: Vec<String>,   // все удалённые участники в этот момент
}

#[derive(Debug, Clone)]
pub struct Track {
    /// Одна входящая аудиодорожка удалённого участника (обычно — один участник).
    pub index: usize,
    pub key: String,
    pub track_id: String,
    pub label: String,
    pub stream_id: String,
    pub origin: String,
    pub pcm: Vec<f32>,         // [-1, 1], 16 кГц, моно
    pub offset_sec: f64,       // время первого сэмпла от начала записи
    pub frame_times: Vec<f64>, // время начала каждого кадра (сек от начала записи)
    pub rms: Vec<f32>,         // RMS каждого кадра
}

impl Track {
    pub fn duration_sec(&self) -> f64 {
        self.pcm.len() as f64 / SAMPLE_RATE as f64
    }

    pub fn end_sec(&self) -> f64 {
        self.offset_sec + self.duration_sec()
    }

    /// RMS дорожки в момент t (сек от начала записи); 0, если дорожка тогда молчала/не писалась.
    pub fn rms_at(&self, t: f64) -> f32 {
        if self.rms.is_empty() {
            return 0.0;
        }
        let idx = ((t - self.offset_sec) / CHUNK_SEC).floor();
        if idx < 0.0 || idx as usize >= self.rms.len() {
            return 0.0;
        }
        self.rms[idx as usize]
    }
}

#[derive(Debug, Clone)]
pub struct MeetingSession {
    pub dir: PathBuf,
    pub meta: Value,
    pub t0_ms: f64,
    pub tracks: Vec<Track>,
    pub events: Vec<Value>,
    pub snapshots: Vec<StateSnapshot>,
    pub duration_sec: f64,
    pub participants_all: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// JSONL и WAV
// ---------------------------------------------------------------------------------------------

pub fn read_jsonl(path: &Path) -> Vec<Value> {
    let mut items = Vec::new();
    let Ok(text) = fs::read_to_string(path) else {
        return items;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Недописанная последняя строка при аварийном завершении — пропускаем.
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if v.is_object() {
                items.push(v);
            }
        }
    }
    items
}

/// Записать float32 [-1, 1] как WAV 16 бит моно.
pub fn write_wav(path: &Path, pcm: &[f32], sample_rate: u32) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let file = File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut w = BufWriter::new(file);
    let data_len = (pcm.len() * 2) as u32;
    let byte_rate = sample_rate * 2;
    let mut header = Vec::with_capacity(44);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&(36 + data_len).to_le_bytes());
    header.extend_from_slice(b"WAVE");
    header.extend_from_slice(b"fmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes()); // PCM
    header.extend_from_slice(&1u16.to_le_bytes()); // моно
    header.extend_from_slice(&sample_rate.to_le_bytes());
    header.extend_from_slice(&byte_rate.to_le_bytes());
    header.extend_from_slice(&2u16.to_le_bytes()); // block align
    header.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    header.extend_from_slice(b"data");
    header.extend_from_slice(&data_len.to_le_bytes());
    w.write_all(&header).map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity(pcm.len() * 2);
    for &x in pcm {
        let v = x.clamp(-1.0, 1.0);
        let s = (v * 32767.0).round() as i16;
        buf.extend_from_slice(&s.to_le_bytes());
    }
    w.write_all(&buf).map_err(|e| e.to_string())?;
    w.flush().map_err(|e| e.to_string())?;
    Ok(())
}

/// Прочитать WAV (16 бит PCM) как float32 [-1, 1]; вернуть (сэмплы, частота).
pub fn read_wav_pcm(path: &Path) -> Result<(Vec<f32>, u32), String> {
    let mut raw = Vec::new();
    File::open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    if raw.len() < 12 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
        return Err(format!("{}: не WAV-файл", path.display()));
    }
    let mut pos = 12usize;
    let mut channels = 1u16;
    let mut rate = SAMPLE_RATE;
    let mut bits = 16u16;
    let mut data: Option<&[u8]> = None;
    while pos + 8 <= raw.len() {
        let id = &raw[pos..pos + 4];
        let size = u32::from_le_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]]) as usize;
        let body_start = pos + 8;
        let body_end = (body_start + size).min(raw.len());
        match id {
            b"fmt " if body_end - body_start >= 16 => {
                let b = &raw[body_start..body_start + 16];
                channels = u16::from_le_bytes([b[2], b[3]]).max(1);
                rate = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                bits = u16::from_le_bytes([b[14], b[15]]);
            }
            b"data" => {
                data = Some(&raw[body_start..body_end]);
                break;
            }
            _ => {}
        }
        pos = body_start + size + (size % 2);
    }
    let data = data.ok_or_else(|| format!("{}: в WAV нет блока data", path.display()))?;
    if bits != 16 {
        return Err(format!("{}: поддерживаются только 16-битные WAV (bits={bits})", path.display()));
    }
    let mut out: Vec<f32> = data
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
        .collect();
    if channels > 1 {
        let ch = channels as usize;
        let frames = out.len() / ch;
        let mut mono = Vec::with_capacity(frames);
        for i in 0..frames {
            let sum: f32 = out[i * ch..i * ch + ch].iter().sum();
            mono.push(sum / ch as f32);
        }
        out = mono;
    }
    Ok((out, rate))
}

// ---------------------------------------------------------------------------------------------
// Загрузка сессии
// ---------------------------------------------------------------------------------------------

fn num(v: &Value) -> Option<f64> {
    v.as_f64()
}

fn epoch_from_iso(value: &str) -> Option<f64> {
    // Минимальный разбор RFC3339: YYYY-MM-DDTHH:MM:SS[.fff][Z|±HH:MM]
    let b = value.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let d = |r: std::ops::Range<usize>| value.get(r)?.parse::<i64>().ok();
    let (y, mo, da, h, mi, s) = (d(0..4)?, d(5..7)?, d(8..10)?, d(11..13)?, d(14..16)?, d(17..19)?);
    let days = days_from_civil(y, mo as u32, da as u32);
    let mut secs = days * 86400 + h * 3600 + mi * 60 + s;
    // часовой пояс, если указан (Z или ±ЧЧ:ММ)
    let rest = &value[19..];
    if let Some(idx) = rest.find(['+', '-']) {
        if idx >= 1 {
            let tz = &rest[idx..];
            if tz.len() >= 6 {
                let sign = if tz.starts_with('-') { -1 } else { 1 };
                let th = tz.get(1..3)?.parse::<i64>().ok()?;
                let tm = tz.get(4..6)?.parse::<i64>().ok()?;
                secs -= sign * (th * 3600 + tm * 60);
            }
        }
    }
    Some((secs * 1000) as f64)
}

/// Дней от 1970-01-01 до даты (алгоритм Говарда Хиннанта).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}

pub fn load_session(session_dir: &Path) -> Result<MeetingSession, String> {
    let meta_path = session_dir.join("meta.json");
    if !meta_path.exists() {
        return Err(format!("В каталоге нет meta.json: {}", session_dir.display()));
    }
    let meta_text = fs::read_to_string(&meta_path).map_err(|e| format!("{}: {e}", meta_path.display()))?;
    let meta: Value = serde_json::from_str(&meta_text).map_err(|e| format!("Повреждён meta.json: {e}"))?;
    let events = read_jsonl(&session_dir.join("events.jsonl"));

    // Метаданные дорожек: строки из tracks.jsonl (последняя запись с тем же index дополняет прежнюю).
    let mut track_meta: BTreeMap<usize, Map<String, Value>> = BTreeMap::new();
    for line in read_jsonl(&session_dir.join("audio").join("tracks.jsonl")) {
        let Some(idx) = line.get("index").and_then(|v| v.as_u64()) else {
            continue;
        };
        let entry = track_meta.entry(idx as usize).or_default();
        if let Some(obj) = line.as_object() {
            for (k, v) in obj {
                let empty = match v {
                    Value::Null => true,
                    Value::String(s) => s.is_empty(),
                    _ => false,
                };
                if !empty {
                    entry.insert(k.clone(), v.clone());
                }
            }
        }
    }
    if track_meta.is_empty() {
        if let Some(arr) = meta.get("tracks").and_then(|v| v.as_array()) {
            for t in arr {
                if let Some(idx) = t.get("index").and_then(|v| v.as_u64()) {
                    if let Some(obj) = t.as_object() {
                        track_meta.insert(idx as usize, obj.clone());
                    }
                }
            }
        }
    }

    struct RawTrack {
        index: usize,
        key: String,
        track_id: String,
        label: String,
        stream_id: String,
        origin: String,
        pcm: Vec<f32>,
        rms: Vec<f32>,
        first_at: f64,
    }

    let mut raw_tracks: Vec<RawTrack> = Vec::new();
    for (idx, info) in &track_meta {
        let key = info
            .get("key")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("t{idx}"));
        let pcm_path = session_dir.join("audio").join(format!("{key}.pcm"));
        let Ok(bytes) = fs::read(&pcm_path) else {
            continue;
        };
        let usable = bytes.len() / 2 * 2;
        if usable == 0 {
            continue;
        }
        let mut samples: Vec<f32> = Vec::with_capacity(usable / 2);
        for c in bytes[..usable].chunks_exact(2) {
            samples.push(i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0);
        }
        let n_frames = samples.len() / CHUNK_SAMPLES;
        if n_frames == 0 {
            continue;
        }
        samples.truncate(n_frames * CHUNK_SAMPLES);
        let mut rms = vec![0f32; n_frames];
        let mut at = vec![f64::NAN; n_frames];
        for line in read_jsonl(&session_dir.join("audio").join(format!("{key}.rms.jsonl"))) {
            let Some(i) = line.get("i").and_then(|v| v.as_i64()) else {
                continue;
            };
            if i < 0 || i as usize >= n_frames {
                continue;
            }
            let i = i as usize;
            rms[i] = num(line.get("rms").unwrap_or(&Value::Null)).unwrap_or(0.0) as f32;
            if let Some(a) = line.get("at").and_then(|v| v.as_f64()) {
                at[i] = a;
            }
        }
        let first_known = at.iter().position(|v| !v.is_nan());
        let first_at = match first_known {
            Some(i) => at[i] - i as f64 * CHUNK_MS,
            None => meta
                .get("joinEpochMs")
                .and_then(|v| v.as_f64())
                .or_else(|| meta.get("startedAt").and_then(|v| v.as_str()).and_then(epoch_from_iso))
                .or_else(|| meta.get("createdAt").and_then(|v| v.as_str()).and_then(epoch_from_iso))
                .unwrap_or(0.0),
        };
        let s = |k: &str| info.get(k).and_then(|v| v.as_str()).map(|x| x.to_string()).unwrap_or_default();
        raw_tracks.push(RawTrack {
            index: *idx,
            key,
            track_id: s("trackId"),
            label: s("label"),
            stream_id: s("streamId"),
            origin: s("origin"),
            pcm: samples,
            rms,
            first_at,
        });
    }

    // Microsoft Teams отдаёт общий серверный микс с id дорожки `mainAudio…` и вдобавок
    // дублирующую дорожку, звук которой уже есть в миксе. Если микс есть, оставляем только его,
    // иначе расшифровка задвоится. Для Телемоста и старых сессий поведение не меняется.
    let platform = meta.get("platform").and_then(|v| v.as_str()).unwrap_or("telemost");
    if platform == "teams" {
        let is_main_audio = |rt: &RawTrack| {
            rt.track_id.to_ascii_lowercase().starts_with("mainaudio")
                || rt.label.to_ascii_lowercase().starts_with("mainaudio")
        };
        if raw_tracks.iter().any(|rt| is_main_audio(rt)) {
            raw_tracks.retain(|rt| is_main_audio(rt));
        }
    }

    let mut t0_candidates: Vec<f64> = Vec::new();
    if let Some(j) = meta.get("joinEpochMs").and_then(|v| v.as_f64()) {
        t0_candidates.push(j);
    }
    for rt in &raw_tracks {
        t0_candidates.push(rt.first_at);
    }
    if t0_candidates.is_empty() {
        for key in ["startedAt", "createdAt"] {
            if let Some(v) = meta.get(key).and_then(|v| v.as_str()).and_then(epoch_from_iso) {
                t0_candidates.push(v);
                break;
            }
        }
    }
    let t0_ms = t0_candidates.iter().cloned().fold(f64::INFINITY, f64::min);
    let t0_ms = if t0_ms.is_finite() { t0_ms } else { 0.0 };

    let mut tracks: Vec<Track> = Vec::new();
    for rt in raw_tracks {
        let offset_sec = (rt.first_at - t0_ms) / 1000.0;
        let frame_times: Vec<f64> = (0..rt.rms.len()).map(|i| offset_sec + i as f64 * CHUNK_SEC).collect();
        tracks.push(Track {
            index: rt.index,
            key: rt.key,
            track_id: rt.track_id,
            label: rt.label,
            stream_id: rt.stream_id,
            origin: rt.origin,
            pcm: rt.pcm,
            offset_sec,
            frame_times,
            rms: rt.rms,
        });
    }

    let snapshots = build_snapshots(&events, t0_ms);

    let mut participants_all: Vec<String> = Vec::new();
    for snap in &snapshots {
        for name in &snap.remote_names {
            if !participants_all.contains(name) {
                participants_all.push(name.clone());
            }
        }
    }
    if let Some(arr) = meta.get("participantsSeen").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(name) = v.as_str() {
                if !name.is_empty() && !participants_all.iter().any(|x| x == name) {
                    participants_all.push(name.to_string());
                }
            }
        }
    }

    let mut duration_sec = meta.get("durationSec").and_then(|v| v.as_f64()).unwrap_or(0.0);
    for tr in &tracks {
        duration_sec = duration_sec.max(tr.end_sec());
    }
    for snap in &snapshots {
        duration_sec = duration_sec.max(snap.t);
    }

    Ok(MeetingSession {
        dir: session_dir.to_path_buf(),
        meta,
        t0_ms,
        tracks,
        events,
        snapshots,
        duration_sec,
        participants_all,
    })
}

/// Превратить события type=state в хронологический список снимков ростера.
pub fn build_snapshots(events: &[Value], t0_ms: f64) -> Vec<StateSnapshot> {
    let mut snaps: Vec<StateSnapshot> = Vec::new();
    for e in events {
        if e.get("type").and_then(|v| v.as_str()) != Some("state") {
            continue;
        }
        if e.get("inCall").and_then(|v| v.as_bool()) != Some(true) {
            continue;
        }
        let Some(at) = e.get("at").and_then(|v| v.as_f64()) else {
            continue;
        };
        let participants: Vec<Value> = e
            .get("participants")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter(|p| p.is_object()).cloned().collect())
            .unwrap_or_default();
        let names: Vec<&str> = participants
            .iter()
            .filter_map(|p| p.get("name").and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty())
            .collect();
        let mut unique = names.clone();
        unique.sort();
        unique.dedup();
        let ambiguous = names.len() != unique.len(); // одинаковые имена — говорящего не подписываем

        let mut remote_names: Vec<String> = Vec::new();
        for p in &participants {
            if p.get("isSelf").and_then(|v| v.as_bool()) == Some(true) {
                continue;
            }
            if let Some(n) = p.get("name").and_then(|v| v.as_str()) {
                if !n.is_empty() && !remote_names.iter().any(|x| x == n) {
                    remote_names.push(n.to_string());
                }
            }
        }
        let speaking_ids: Vec<String> = e
            .get("speakingIds")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let mut speaking_names: Vec<String> = Vec::new();
        if !ambiguous {
            for sid in &speaking_ids {
                let Some(p) = participants
                    .iter()
                    .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(sid.as_str()))
                else {
                    continue;
                };
                if p.get("isSelf").and_then(|v| v.as_bool()) == Some(true) {
                    continue;
                }
                if let Some(n) = p.get("name").and_then(|v| v.as_str()) {
                    if !n.is_empty() && !speaking_names.iter().any(|x| x == n) {
                        speaking_names.push(n.to_string());
                    }
                }
            }
        }
        snaps.push(StateSnapshot {
            at_ms: at.round() as i64,
            t: (at - t0_ms) / 1000.0,
            participants,
            speaking_ids,
            speaking_names,
            remote_names,
        });
    }
    snaps.sort_by_key(|s| s.at_ms);
    snaps
}

/// Смешать все дорожки в один таймлайн (для audio/mix.wav и определения языка).
pub fn mix_tracks(tracks: &[Track]) -> Vec<f32> {
    let mut end = 0usize;
    for tr in tracks {
        let start = (tr.offset_sec * SAMPLE_RATE as f64).round() as i64;
        end = end.max((start.max(0) as usize) + tr.pcm.len());
    }
    let mut mix = vec![0f32; end];
    for tr in tracks {
        let start = ((tr.offset_sec * SAMPLE_RATE as f64).round() as i64).max(0) as usize;
        if start >= end {
            continue;
        }
        let n = tr.pcm.len().min(end - start);
        for i in 0..n {
            mix[start + i] += tr.pcm[i];
        }
    }
    for x in mix.iter_mut() {
        *x = x.clamp(-1.0, 1.0);
    }
    mix
}
