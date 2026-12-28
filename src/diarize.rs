//! Разделение речи по выступающим.
//!
//! Два источника данных:
//!   1) аудиодорожки — в Телемосте у каждого удалённого участника обычно своя входящая дорожка WebRTC;
//!   2) снимки интерфейса (StateSnapshot) — кто в ростере и кого интерфейс подсвечивает зелёной рамкой.
//!
//! Режимы:
//!   * «tracks» (основной): каждая дорожка = один спикер. Имя спикеру даём голосованием: в кадрах, где
//!     дорожка звучит громче остальных, смотрим, кого в этот момент интерфейс показывает говорящим.
//!   * «mixed» (запасной): одна дорожка на несколько удалённых участников (микс). Спикер каждого
//!     распознанного фрагмента определяется по пересечению с интервалами говорящего из интерфейса.

use crate::session::{StateSnapshot, Track, CHUNK_SEC};
use std::collections::BTreeMap;

/// Порог RMS, выше которого кадр считается звучащей речью (тишина/шум обычно < 0.003).
pub const VOICE_RMS: f32 = 0.008;
/// Сколько кадров (256 мс каждый) минимум нужно, чтобы присвоить дорожке имя.
pub const MIN_NAME_VOTES: u32 = 4;
/// Доля голосов за лидирующее имя, ниже которой имя не присваиваем.
pub const MIN_NAME_CONFIDENCE: f64 = 0.5;
/// Снимок интерфейса считается устаревшим, если с него прошло больше секунд (heartbeat идёт каждые 5 с).
pub const SPEAKING_STALE_SEC: f64 = 15.0;
/// Минимальная доля фрагмента, перекрытая интервалом говорящего, чтобы подписать его этим именем (режим mixed).
pub const MIN_PIECE_OVERLAP: f64 = 0.2;

pub const UNKNOWN_SPEAKER: &str = "Спикер ?";
/// Подпись дорожки, в которой за всю встречу не было ни одного кадра с речью (например, служебная
/// тихая дорожка, которую Телемост иногда отдаёт вместе с основной).
pub const SILENT_TRACK: &str = "—";

pub fn fallback_speaker(track_index: usize) -> String {
    format!("Спикер {track_index}")
}

/// Таймлайн «кто показан говорящим» по снимкам интерфейса.
#[derive(Debug, Clone)]
pub struct SpeakingTimeline {
    snapshots: Vec<StateSnapshot>,
    stale_sec: f64,
    times: Vec<f64>,
}

impl SpeakingTimeline {
    pub fn new(snapshots: &[StateSnapshot], stale_sec: f64) -> Self {
        let mut snaps: Vec<StateSnapshot> = snapshots.iter().filter(|s| s.t >= 0.0).cloned().collect();
        snaps.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        let times = snaps.iter().map(|s| s.t).collect();
        Self {
            snapshots: snaps,
            stale_sec,
            times,
        }
    }

    pub fn snapshots(&self) -> &[StateSnapshot] {
        &self.snapshots
    }

    pub fn snapshot_at(&self, t: f64) -> Option<&StateSnapshot> {
        if self.snapshots.is_empty() || t < self.times[0] {
            return None;
        }
        let idx = match self.times.binary_search_by(|x| x.partial_cmp(&t).unwrap_or(std::cmp::Ordering::Equal)) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let snap = &self.snapshots[idx];
        if t - snap.t > self.stale_sec {
            return None;
        }
        Some(snap)
    }

    pub fn speaking_at(&self, t: f64) -> Vec<String> {
        self.snapshot_at(t).map(|s| s.speaking_names.clone()).unwrap_or_default()
    }

    /// Интервалы [start, end] для каждого имени, которое интерфейс показывал говорящим.
    pub fn intervals(&self) -> BTreeMap<String, Vec<(f64, f64)>> {
        let mut raw: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
        let n = self.snapshots.len();
        for (i, snap) in self.snapshots.iter().enumerate() {
            if snap.speaking_names.is_empty() {
                continue;
            }
            let next_t = if i + 1 < n { self.snapshots[i + 1].t } else { snap.t + self.stale_sec };
            let end = next_t.min(snap.t + self.stale_sec);
            if end <= snap.t {
                continue;
            }
            for name in &snap.speaking_names {
                raw.entry(name.clone()).or_default().push((snap.t, end));
            }
        }
        let mut merged: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
        for (name, mut ivs) in raw {
            ivs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let mut out: Vec<(f64, f64)> = Vec::new();
            for (s, e) in ivs {
                if let Some(last) = out.last_mut() {
                    if s <= last.1 + 1e-6 {
                        last.1 = last.1.max(e);
                        continue;
                    }
                }
                out.push((s, e));
            }
            merged.insert(name, out);
        }
        merged
    }
}

pub fn max_remote_participants(snapshots: &[StateSnapshot]) -> usize {
    snapshots.iter().map(|s| s.remote_names.len()).max().unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct TrackAssignment {
    pub key: String,
    pub index: usize,
    pub speaker: String,
    pub mapped_name: Option<String>,
    pub confidence: f64,
    pub votes: BTreeMap<String, u32>,
    pub voiced_frames: u32,
    pub silent: bool,
}

impl TrackAssignment {
    pub fn named(&self) -> bool {
        self.mapped_name.is_some()
    }
}

#[derive(Debug, Clone)]
pub struct Diarization {
    pub mode: &'static str, // "tracks" | "mixed"
    pub assignments: Vec<TrackAssignment>,
    pub timeline: SpeakingTimeline,
    pub remote_names: Vec<String>,
    pub max_remotes: usize,
}

impl Diarization {
    pub fn speaker_for_track(&self, key: &str) -> String {
        self.assignments
            .iter()
            .find(|a| a.key == key)
            .map(|a| a.speaker.clone())
            .unwrap_or_else(|| UNKNOWN_SPEAKER.to_string())
    }
}

fn is_dominant(track: &Track, t: f64, tracks: &[Track]) -> bool {
    let own = track.rms_at(t);
    for other in tracks {
        if other.key == track.key {
            continue;
        }
        let other_rms = other.rms_at(t);
        if other_rms >= VOICE_RMS && other_rms > own {
            return false;
        }
    }
    true
}

/// Сопоставить дорожки с именами участников по индикатору говорящего.
pub fn name_tracks(tracks: &[Track], timeline: &SpeakingTimeline) -> Vec<TrackAssignment> {
    let mut assignments = Vec::new();
    for tr in tracks {
        let mut votes: BTreeMap<String, u32> = BTreeMap::new();
        let mut voiced_frames: u32 = 0;
        let n_frames = tr.rms.len().min(tr.frame_times.len());
        for i in 0..n_frames {
            if tr.rms[i] < VOICE_RMS {
                continue;
            }
            voiced_frames += 1;
            let t = tr.frame_times[i] + CHUNK_SEC / 2.0;
            if !is_dominant(tr, t, tracks) {
                continue;
            }
            let names = timeline.speaking_at(t);
            if names.len() == 1 {
                *votes.entry(names[0].clone()).or_insert(0) += 1;
            }
        }
        if voiced_frames == 0 {
            // В дорожке нет ни одного кадра с речью — это не спикер, а тишина/служебный поток.
            assignments.push(TrackAssignment {
                key: tr.key.clone(),
                index: tr.index,
                speaker: SILENT_TRACK.to_string(),
                mapped_name: None,
                confidence: 0.0,
                votes: BTreeMap::new(),
                voiced_frames: 0,
                silent: true,
            });
            continue;
        }
        let total: u32 = votes.values().sum();
        let mut mapped: Option<String> = None;
        let mut confidence = 0.0f64;
        if total >= MIN_NAME_VOTES {
            if let Some((name, &top)) = votes.iter().max_by_key(|(_, &v)| v) {
                confidence = top as f64 / total as f64;
                if confidence >= MIN_NAME_CONFIDENCE {
                    mapped = Some(name.clone());
                }
            }
        }
        assignments.push(TrackAssignment {
            key: tr.key.clone(),
            index: tr.index,
            speaker: mapped.clone().unwrap_or_else(|| fallback_speaker(tr.index)),
            mapped_name: mapped,
            confidence: (confidence * 1000.0).round() / 1000.0,
            votes,
            voiced_frames,
            silent: false,
        });
    }
    assignments
}

/// "tracks" или "mixed" и максимальное число удалённых участников в ростере.
pub fn choose_mode(tracks: &[Track], snapshots: &[StateSnapshot]) -> (&'static str, usize) {
    let max_remotes = max_remote_participants(snapshots);
    let audio_tracks = tracks.iter().filter(|t| !t.pcm.is_empty()).count();
    if audio_tracks == 1 && max_remotes >= 2 {
        ("mixed", max_remotes)
    } else {
        ("tracks", max_remotes)
    }
}

pub fn analyze(tracks: &[Track], snapshots: &[StateSnapshot], remote_names: &[String]) -> Diarization {
    let timeline = SpeakingTimeline::new(snapshots, SPEAKING_STALE_SEC);
    let (mode, max_remotes) = choose_mode(tracks, snapshots);
    let assignments = if mode == "tracks" {
        name_tracks(tracks, &timeline)
    } else {
        Vec::new()
    };
    Diarization {
        mode,
        assignments,
        timeline,
        remote_names: remote_names.to_vec(),
        max_remotes,
    }
}

pub fn overlap_seconds(start: f64, end: f64, intervals: &[(f64, f64)]) -> f64 {
    let mut total = 0.0;
    for &(s, e) in intervals {
        if e <= start {
            continue;
        }
        if s >= end {
            break;
        }
        total += (end.min(e) - start.max(s)).max(0.0);
    }
    total
}

/// Кто говорил в интервале [start, end] (режим mixed): имя с наибольшим перекрытием.
pub fn attribute_piece(start: f64, end: f64, timeline: &SpeakingTimeline) -> String {
    let intervals = timeline.intervals();
    if intervals.is_empty() {
        return fallback_speaker(1);
    }
    let duration = (end - start).max(0.2);
    let mut best_name: Option<&String> = None;
    let mut best_overlap = 0.0f64;
    for (name, ivs) in &intervals {
        let ov = overlap_seconds(start, end, ivs);
        if ov > best_overlap {
            best_name = Some(name);
            best_overlap = ov;
        }
    }
    match best_name {
        Some(name) if best_overlap >= MIN_PIECE_OVERLAP * duration => name.clone(),
        _ => UNKNOWN_SPEAKER.to_string(),
    }
}
