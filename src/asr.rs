//! Распознавание речи моделью TinyASR (крейт tinyasr — та же библиотека, что и в оригинальном проекте).
//!
//! Модели берутся из двух мест:
//!   * встроенные в exe (сборка с моделями в models/ — см. build.rs): пакет en-ru-uk + VAD + tinypar + tinylid;
//!   * внешние файлы из --model-dir (любой языковой пакет TinyASR: <pack>.tzf, silero_vad.onnx, tinypar.tpar, tinylid.bin).

use std::fs;
use std::path::{Path, PathBuf};

use crate::session::SAMPLE_RATE;

pub const EXPECTED_ABI: u32 = 10;
pub const EMBEDDED_PACK: &str = "en-ru-uk";

#[cfg(embedded_models)]
mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded_models.rs"));
}

#[derive(Debug, Clone, Default)]
pub struct ModelOptions {
    pub model_dir: Option<PathBuf>,
    pub pack: Option<String>,
    pub threads: Option<usize>,
}

pub struct AsrEngine {
    models: tinyasr::Models,
    lid: Option<tinyasr::lid::Model>,
    pub pack: String,
    pub threads: usize,
    pub embedded: bool,
}

fn clean_pack(pack: Option<&str>) -> Option<&str> {
    pack.map(|p| p.trim()).filter(|p| !p.is_empty())
}

fn resolve_files(
    dir: &Path,
    pack: Option<&str>,
) -> Result<(String, PathBuf, PathBuf, Option<PathBuf>, Option<PathBuf>), String> {
    if !dir.is_dir() {
        return Err(format!(
            "Каталог моделей не найден: {}. Укажите --model-dir или запустите: python scripts/fetch_models.py",
            dir.display()
        ));
    }
    let pack = match clean_pack(pack) {
        Some(p) => p.to_string(),
        None => {
            let mut packs: Vec<String> = fs::read_dir(dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("tzf"))
                .filter_map(|p| p.file_stem().and_then(|x| x.to_str()).map(|s| s.to_string()))
                .collect();
            packs.sort();
            if packs.len() == 1 {
                packs.remove(0)
            } else if packs.iter().any(|p| p == EMBEDDED_PACK) {
                EMBEDDED_PACK.to_string()
            } else if packs.is_empty() {
                return Err(format!(
                    "В каталоге {} нет распакованных моделей *.tzf. Запустите: python scripts/fetch_models.py",
                    dir.display()
                ));
            } else {
                return Err(format!(
                    "В каталоге {} несколько моделей ({}); укажите нужную через --pack",
                    dir.display(),
                    packs.join(", ")
                ));
            }
        }
    };
    let asr = dir.join(format!("{pack}.tzf"));
    if !asr.is_file() {
        return Err(format!(
            "Модель не найдена: {}. Скачайте её: python scripts/fetch_models.py {pack}",
            asr.display()
        ));
    }
    let vad = dir.join("silero_vad.onnx");
    if !vad.is_file() {
        return Err(format!("Не найден VAD: {}. Запустите: python scripts/fetch_models.py", vad.display()));
    }
    let para = dir.join("tinypar.tpar");
    let lid = dir.join("tinylid.bin");
    Ok((
        pack,
        asr,
        vad,
        para.is_file().then_some(para),
        lid.is_file().then_some(lid),
    ))
}

impl AsrEngine {
    pub fn load(opts: &ModelOptions) -> Result<Self, String> {
        if tinyasr::version() != EXPECTED_ABI {
            return Err(format!(
                "Версия ABI tinyasr ({}) не совпадает с ожидаемой ({EXPECTED_ABI}); обновите vendor/tinyasr",
                tinyasr::version()
            ));
        }
        let threads = opts
            .threads
            .filter(|&t| t > 0)
            .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(4));

        let pack_arg = clean_pack(opts.pack.as_deref());
        let use_embedded = cfg!(embedded_models)
            && opts.model_dir.is_none()
            && pack_arg.map(|p| p == EMBEDDED_PACK).unwrap_or(true);

        let (pack, asr, vad, para, lid) = if use_embedded {
            #[cfg(embedded_models)]
            {
                (
                    EMBEDDED_PACK.to_string(),
                    embedded::ASR_TZF.to_vec(),
                    embedded::VAD_ONNX.to_vec(),
                    Some(embedded::TINYPAR.to_vec()),
                    Some(embedded::TINYLID.to_vec()),
                )
            }
            #[cfg(not(embedded_models))]
            {
                unreachable!()
            }
        } else {
            let dir = opts.model_dir.clone().unwrap_or_else(|| PathBuf::from("models"));
            let (pack, asr_p, vad_p, para_p, lid_p) = resolve_files(&dir, pack_arg)?;
            let read = |p: &PathBuf| fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
            let asr = read(&asr_p)?;
            let vad = read(&vad_p)?;
            let para = match &para_p {
                Some(p) => Some(read(p)?),
                None => None,
            };
            let lid = match &lid_p {
                Some(p) => Some(read(p)?),
                None => None,
            };
            (pack, asr, vad, para, lid)
        };

        let mut models = tinyasr::Models::load(tinyasr::Files { asr: &asr, vad: &vad })
            .map_err(|e| format!("Не удалось загрузить модель TinyASR ({pack}): {e}"))?;
        if let Some(para) = &para {
            models
                .set_para(Some(para))
                .map_err(|e| format!("Не удалось загрузить модель абзацев tinypar: {e}"))?;
        }
        models.set_threads(threads);

        let lid_model = match &lid {
            Some(bytes) => {
                let mut m = tinyasr::lid::Model::from_bytes(bytes)
                    .map_err(|e| format!("Не удалось загрузить tinylid: {e}"))?;
                m.set_vad(&vad).map_err(|e| format!("Не удалось загрузить VAD для tinylid: {e}"))?;
                m.set_threads(threads);
                Some(m)
            }
            None => None,
        };

        Ok(Self {
            models,
            lid: lid_model,
            pack,
            threads,
            embedded: use_embedded,
        })
    }

    pub fn languages(&self) -> Vec<String> {
        self.models.langs().into_iter().map(|s| s.to_string()).collect()
    }

    /// Привести код языка к написанию модели; понятно упасть, если языка в модели нет.
    pub fn resolve_language(&self, requested: &str) -> Result<String, String> {
        let langs = self.languages();
        let req = requested.trim();
        for code in &langs {
            if code.eq_ignore_ascii_case(req) {
                return Ok(code.clone());
            }
        }
        let base: Vec<&String> = langs
            .iter()
            .filter(|c| c.split('-').next().unwrap_or(c).eq_ignore_ascii_case(req))
            .collect();
        if base.len() == 1 {
            return Ok(base[0].clone());
        }
        Err(format!(
            "Язык «{requested}» не поддерживается этой моделью. Доступны: {}",
            langs.join(", ")
        ))
    }

    pub fn has_lid(&self) -> bool {
        self.lid.is_some()
    }

    /// Определить язык речи по звуку (16 кГц, моно). None — если речи не нашли или нет модели tinylid.
    pub fn detect_language(&self, pcm: &[f32]) -> Option<(String, f32)> {
        let lid = self.lid.as_ref()?;
        let langs = self.languages();
        let cands: Vec<&str> = langs.iter().map(|s| s.as_str()).collect();
        // tinylid смотрит первые 30 с речи; 5 минут аудио более чем достаточно.
        let limit = (SAMPLE_RATE as usize * 300).min(pcm.len());
        lid.detect(&pcm[..limit], &cands)
    }

    /// Распознать дорожку (16 кГц, моно, float) и отдавать готовые фрагменты (списки слов) в on_piece.
    pub fn transcribe(
        &self,
        pcm: &[f32],
        lang: &str,
        beam: usize,
        context: Option<&str>,
        mut on_piece: impl FnMut(&[tinyasr::Word]),
    ) -> Result<(), String> {
        let code = self.resolve_language(lang)?;
        let beam = if beam == 0 { tinyasr::DEFAULT_BEAM } else { beam };
        let mut tr = tinyasr::Transcription::new(&self.models, &code, beam)
            .map_err(|e| format!("Не удалось начать распознавание (язык {code}): {e}"))?;
        if let Some(ctx) = context {
            if !ctx.trim().is_empty() {
                tr.set_context(&[(ctx, 2.0)], 0.0);
            }
        }
        let feed = SAMPLE_RATE as usize * 10; // отдаём кусками по 10 секунд
        for part in pcm.chunks(feed) {
            tr.push(part);
            while let Some(words) = tr.next() {
                on_piece(&words);
            }
        }
        tr.finish();
        while let Some(words) = tr.next() {
            on_piece(&words);
        }
        Ok(())
    }
}
