//! SessionRecorder — принимает аудиокадры и события из страницы (через CDP-биндинги) и пишет их на диск:
//!
//!   <sessionDir>/meta.json              — метаданные встречи (пишутся в начале и в конце)
//!   <sessionDir>/events.jsonl           — события страницы: дорожки, ростер, говорящие
//!   <sessionDir>/audio/tracks.jsonl     — метаданные дорожек (t1, t2, …)
//!   <sessionDir>/audio/t1.pcm           — Int16 LE, моно, 16 кГц, начиная с первого кадра дорожки
//!   <sessionDir>/audio/t1.rms.jsonl     — громкость каждого кадра: {i, at, rms}
//!
//! Всё пишется синхронно и сразу: если вкладка/браузер упадёт, уже записанное останется на диске.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct RecorderStats {
    pub audio_frames: u64,
    pub events: u64,
    pub gaps: u64,
    pub stale_frames: u64,
    pub bytes: u64,
}

struct TrackState {
    index: usize,
    key: String,
    track_id: String,
    label: String,
    stream_id: String,
    origin: String,
    registered_at: f64,
    first_frame_at: Option<f64>,
    next_frame: u64,
    frames: u64,
    bytes: u64,
    pcm_path: PathBuf,
    rms_path: PathBuf,
    pcm_file: Option<File>,
    rms_file: Option<File>,
}

pub struct SessionRecorder {
    pub dir: PathBuf,
    pub audio_dir: PathBuf,
    frame_bytes: usize,
    events_path: PathBuf,
    tracks_path: PathBuf,
    meta_path: PathBuf,
    events_file: File,
    tracks_file: File,
    tracks: Vec<TrackState>,
    by_id: HashMap<String, usize>,
    pub participants_seen: Vec<String>,
    pub stats: RecorderStats,
    closed: bool,
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

impl SessionRecorder {
    pub fn new(session_dir: &Path, _sample_rate: u32, chunk_samples: usize) -> Result<Self, String> {
        let dir = session_dir.to_path_buf();
        let audio_dir = dir.join("audio");
        fs::create_dir_all(&audio_dir).map_err(|e| format!("{}: {e}", audio_dir.display()))?;
        let events_path = dir.join("events.jsonl");
        let tracks_path = audio_dir.join("tracks.jsonl");
        let meta_path = dir.join("meta.json");
        let append = |p: &Path| {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .map_err(|e| format!("{}: {e}", p.display()))
        };
        Ok(Self {
            events_file: append(&events_path)?,
            tracks_file: append(&tracks_path)?,
            events_path,
            tracks_path,
            meta_path,
            dir,
            audio_dir,
            frame_bytes: chunk_samples * 2,
            tracks: Vec::new(),
            by_id: HashMap::new(),
            participants_seen: Vec::new(),
            stats: RecorderStats {
                audio_frames: 0,
                events: 0,
                gaps: 0,
                stale_frames: 0,
                bytes: 0,
            },
            closed: false,
        })
    }

    fn append_track_line(&mut self, idx: usize) {
        let tr = &self.tracks[idx];
        let line = json!({
            "index": tr.index,
            "key": tr.key,
            "trackId": tr.track_id,
            "label": tr.label,
            "streamId": tr.stream_id,
            "origin": tr.origin,
            "at": tr.registered_at.round() as i64,
        });
        let _ = writeln!(self.tracks_file, "{line}");
    }

    /// Зарегистрировать дорожку (если её ещё нет). Возвращает индекс в self.tracks.
    pub fn ensure_track(&mut self, track_id: &str, info: Option<&Value>) -> usize {
        if let Some(&i) = self.by_id.get(track_id) {
            if let Some(info) = info {
                let mut changed = false;
                {
                    let tr = &mut self.tracks[i];
                    let v = str_field(info, "label");
                    if tr.label.is_empty() && !v.is_empty() {
                        tr.label = v;
                        changed = true;
                    }
                    let v = str_field(info, "streamId");
                    if tr.stream_id.is_empty() && !v.is_empty() {
                        tr.stream_id = v;
                        changed = true;
                    }
                    let v = str_field(info, "origin");
                    if tr.origin.is_empty() && !v.is_empty() {
                        tr.origin = v;
                        changed = true;
                    }
                }
                if changed {
                    self.append_track_line(i);
                }
            }
            return i;
        }
        let index = self.tracks.len() + 1;
        let key = format!("t{index}");
        let tr = TrackState {
            index,
            key: key.clone(),
            track_id: track_id.to_string(),
            label: info.map(|v| str_field(v, "label")).unwrap_or_default(),
            stream_id: info.map(|v| str_field(v, "streamId")).unwrap_or_default(),
            origin: info.map(|v| str_field(v, "origin")).unwrap_or_default(),
            registered_at: info.and_then(|v| v.get("at")).and_then(|v| v.as_f64()).unwrap_or_else(now_ms),
            first_frame_at: None,
            next_frame: 0,
            frames: 0,
            bytes: 0,
            pcm_path: self.audio_dir.join(format!("{key}.pcm")),
            rms_path: self.audio_dir.join(format!("{key}.rms.jsonl")),
            pcm_file: None,
            rms_file: None,
        };
        self.tracks.push(tr);
        self.by_id.insert(track_id.to_string(), index - 1);
        self.append_track_line(index - 1);
        index - 1
    }

    pub fn track_key(&self, idx: usize) -> &str {
        &self.tracks[idx].key
    }

    /// Событие страницы (JSON-строка). Возвращает сообщение для лога, если появилась новая дорожка.
    pub fn on_event_json(&mut self, text: &str) -> Option<String> {
        if self.closed {
            return None;
        }
        let ev: Value = serde_json::from_str(text).ok()?;
        self.stats.events += 1;
        let _ = writeln!(self.events_file, "{ev}");
        match ev.get("type").and_then(|v| v.as_str()) {
            Some("track") => {
                let track_id = ev.get("trackId").and_then(|v| v.as_str()).unwrap_or("");
                if track_id.is_empty() {
                    return None;
                }
                let is_new = !self.by_id.contains_key(track_id);
                let idx = self.ensure_track(track_id, Some(&ev));
                if is_new {
                    let tr = &self.tracks[idx];
                    let stream = if tr.stream_id.is_empty() {
                        String::new()
                    } else {
                        format!(", stream {}", tr.stream_id)
                    };
                    return Some(format!("Дорожка {} ({}{stream})", tr.key, tr.track_id));
                }
                None
            }
            Some("state") => {
                if let Some(arr) = ev.get("participants").and_then(|v| v.as_array()) {
                    for p in arr {
                        if p.get("isSelf").and_then(|v| v.as_bool()) == Some(true) {
                            continue;
                        }
                        if let Some(name) = p.get("name").and_then(|v| v.as_str()) {
                            if !name.is_empty() && !self.participants_seen.iter().any(|x| x == name) {
                                self.participants_seen.push(name.to_string());
                            }
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Аудиокадр дорожки: Int16 LE моно, 16 кГц. pcm_bytes — уже декодированный base64.
    pub fn on_audio(&mut self, track_id: &str, frame_index: u64, frame_start_ms: f64, rms: f64, pcm_bytes: &[u8]) {
        if self.closed {
            return;
        }
        let idx = self.ensure_track(track_id, None);
        let frame_bytes = self.frame_bytes;
        if frame_index < self.tracks[idx].next_frame {
            self.stats.stale_frames += 1;
            return;
        }
        if self.tracks[idx].pcm_file.is_none() {
            let pcm = OpenOptions::new().create(true).append(true).open(&self.tracks[idx].pcm_path);
            let rms = OpenOptions::new().create(true).append(true).open(&self.tracks[idx].rms_path);
            match (pcm, rms) {
                (Ok(p), Ok(r)) => {
                    self.tracks[idx].pcm_file = Some(p);
                    self.tracks[idx].rms_file = Some(r);
                }
                _ => return,
            }
        }
        if self.tracks[idx].first_frame_at.is_none() {
            self.tracks[idx].first_frame_at = Some(frame_start_ms);
        }

        // Пропуск кадров (вкладка подвисла и т.п.) — заполняем тишиной, чтобы таймлайн не съехал.
        let gap = frame_index - self.tracks[idx].next_frame;
        if gap > 0 {
            let zero_frames = gap.min(4000); // не больше ~17 минут тишины за один пропуск
            let zeros = vec![0u8; frame_bytes];
            let next0 = self.tracks[idx].next_frame;
            let tr = &mut self.tracks[idx];
            if let (Some(pf), Some(rf)) = (tr.pcm_file.as_mut(), tr.rms_file.as_mut()) {
                for k in 0..zero_frames {
                    let _ = pf.write_all(&zeros);
                    let i = next0 + k;
                    let _ = writeln!(rf, "{}", json!({"i": i, "at": null, "rms": 0}));
                }
            }
            self.tracks[idx].bytes += zero_frames * frame_bytes as u64;
            self.stats.bytes += zero_frames * frame_bytes as u64;
            self.tracks[idx].next_frame += zero_frames;
            self.stats.gaps += 1;
        }

        let mut buf: Vec<u8> = Vec::with_capacity(frame_bytes);
        if pcm_bytes.len() >= frame_bytes {
            buf.extend_from_slice(&pcm_bytes[..frame_bytes]);
        } else {
            buf.extend_from_slice(pcm_bytes);
            buf.resize(frame_bytes, 0);
        }
        let tr = &mut self.tracks[idx];
        if let (Some(pf), Some(rf)) = (tr.pcm_file.as_mut(), tr.rms_file.as_mut()) {
            let _ = pf.write_all(&buf);
            let at = if frame_start_ms.is_finite() { json!(frame_start_ms.round() as i64) } else { Value::Null };
            let rms_val = if rms.is_finite() { (rms * 1e5).round() / 1e5 } else { 0.0 };
            let _ = writeln!(rf, "{}", json!({"i": frame_index, "at": at, "rms": rms_val}));
        }
        let tr = &mut self.tracks[idx];
        tr.next_frame = frame_index + 1;
        tr.frames += 1;
        tr.bytes += buf.len() as u64;
        self.stats.audio_frames += 1;
        self.stats.bytes += buf.len() as u64;
    }

    pub fn write_meta(&self, meta: &Value) {
        let tmp = self.meta_path.with_extension("json.tmp");
        if let Ok(text) = serde_json::to_string_pretty(meta) {
            if fs::write(&tmp, format!("{text}\n")).is_ok() {
                let _ = fs::rename(&tmp, &self.meta_path);
            }
        }
    }

    /// Закрыть файлы и записать итоговый meta.json.
    pub fn finalize(&mut self, meta: &Value) -> Result<Value, String> {
        if self.closed {
            return Ok(meta.clone());
        }
        self.closed = true;
        self.tracks_file.flush().ok();
        self.events_file.flush().ok();
        for tr in &mut self.tracks {
            if let Some(mut f) = tr.pcm_file.take() {
                let _ = f.flush();
            }
            if let Some(mut f) = tr.rms_file.take() {
                let _ = f.flush();
            }
        }

        let mut full = meta.as_object().cloned().unwrap_or_default();
        full.insert("participantsSeen".to_string(), json!(self.participants_seen));
        let tracks: Vec<Value> = self
            .tracks
            .iter()
            .map(|tr| {
                json!({
                    "index": tr.index,
                    "key": tr.key,
                    "trackId": tr.track_id,
                    "label": tr.label,
                    "streamId": tr.stream_id,
                    "origin": tr.origin,
                    "registeredAt": tr.registered_at.round() as i64,
                    "firstFrameAt": tr.first_frame_at.map(|v| v.round() as i64),
                    "frames": tr.frames,
                    "bytes": tr.bytes,
                })
            })
            .collect();
        full.insert("tracks".to_string(), Value::Array(tracks));
        full.insert(
            "stats".to_string(),
            json!({
                "audioFrames": self.stats.audio_frames,
                "events": self.stats.events,
                "gaps": self.stats.gaps,
                "staleFrames": self.stats.stale_frames,
                "bytes": self.stats.bytes,
            }),
        );
        let full = Value::Object(full);
        self.write_meta(&full);
        let _ = (&self.events_path, &self.tracks_path);
        Ok(full)
    }
}

pub fn now_ms() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// Декодер base64 (стандартный алфавит, с паддингом) — для аудиокадров из браузера.
pub fn decode_base64(input: &str) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        buf = (buf << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    out
}
