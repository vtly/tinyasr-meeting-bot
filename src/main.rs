//! telemost-bot — портативный бот для Яндекс Телемоста, Microsoft Teams и Nextcloud Talk на Rust:
//! подключается гостем по ссылке, записывает встречу по дорожкам участников, распознаёт речь
//! моделью TinyASR (по спикерам) и сохраняет расшифровку в Markdown и JSON.

use chrono::Local;
use telemost_bot::pipeline::{self, TranscribeOptions};
use telemost_bot::transcript;
use telemost_bot::{asr, browser, telemost};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const VERSION: &str = telemost_bot::VERSION;

fn main() {
    setup_console();
    install_ctrlc();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(|s| s.as_str()) {
        None => interactive(),
        Some("run") => cmd_run(&args[1..]),
        Some("transcribe") => cmd_transcribe(&args[1..]),
        Some("doctor") => cmd_doctor(&args[1..]),
        Some("-h") | Some("--help") | Some("help") => {
            print_help();
            0
        }
        Some("-V") | Some("--version") => {
            println!("telemost-bot {VERSION}");
            0
        }
        Some(first) if first.starts_with("http://") || first.starts_with("https://") => cmd_run(&args),
        Some(other) => {
            eprintln!("Неизвестная команда: {other}\n");
            print_help();
            64
        }
    };
    std::process::exit(code);
}

/// В консоли Windows переключаем кодовую страницу на UTF-8, чтобы русский текст выводился корректно.
#[cfg(windows)]
fn setup_console() {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleOutputCP(code_page: u32) -> i32;
        fn SetConsoleCP(code_page: u32) -> i32;
    }
    unsafe {
        SetConsoleOutputCP(65001);
        SetConsoleCP(65001);
    }
}

#[cfg(not(windows))]
fn setup_console() {}

fn install_ctrlc() {
    let count = Arc::new(AtomicUsize::new(0));
    let _ = ctrlc::set_handler(move || {
        let n = count.fetch_add(1, Ordering::SeqCst) + 1;
        if n >= 2 {
            eprintln!("\nПовторный сигнал — выходим немедленно");
            std::process::exit(130);
        }
        eprintln!("\nПолучен сигнал остановки: останавливаем запись…");
        telemost::STOP_REQUESTED.store(true, Ordering::SeqCst);
    });
}

fn print_help() {
    println!(
        "telemost-bot {VERSION} — бот для Яндекс Телемоста, Microsoft Teams и Nextcloud Talk на базе TinyASR

Использование:
  telemost-bot run <ссылка на встречу> [опции]     подключиться (Телемост, Teams или Nextcloud Talk), записать встречу и расшифровать
  telemost-bot transcribe <каталог сессии> [опции] расшифровать уже записанную встречу
  telemost-bot doctor                              проверить модели и браузер
  telemost-bot                                     интерактивный режим (спросит ссылку и имя)

Опции run:
  --name <имя>                 имя бота во встрече (по умолчанию «Бот-секретарь»)
  --lang auto|ru|en|uk|...     язык распознавания (auto — определить по звуку, по умолчанию auto)
  --pack <пак>                 языковой пакет TinyASR (по умолчанию встроенный en-ru-uk)
  --model-dir <каталог>        каталог с внешними моделями (для других языковых пакетов)
  --sessions-dir <каталог>     куда складывать записи (по умолчанию ./sessions)
  --out <файл.md>              куда сохранить transcript.md (по умолчанию в каталог сессии)
  --beam <N>                   ширина лучевого поиска TinyASR (по умолчанию 4; 1 — быстрее)
  --threads <N>                потоков распознавания (по умолчанию min(4, ядра))
  --merge-gap <сек>            склеивать реплики одного спикера с паузой до N секунд (по умолчанию 15)
  --context <текст>            подсказка для распознавания редких слов (термины, фамилии)
  --headed                     показывать окно браузера (отладка)
  --debug                      подробный лог (кнопки на экране при ошибках)
  --browser <путь>             путь к msedge.exe / chrome.exe (по умолчанию ищется автоматически)
  --max-duration <сек>         максимум записи (по умолчанию 21600)
  --alone-timeout <сек>        остановиться, если все участники вышли (по умолчанию 45)
  --empty-timeout <сек>        сколько ждать первых участников (по умолчанию 600)
  --waiting-room-timeout <сек> сколько ждать входа из зала ожидания (по умолчанию 300)
  --join-timeout <сек>         сколько ждать появления экрана подключения (по умолчанию 60)
  --no-transcribe              только записать, без расшифровки
  --allow-local                разрешить ссылки на 127.0.0.1/localhost (мок-Телемост для тестов)

Опции transcribe:
  --lang, --pack, --model-dir, --beam, --threads, --merge-gap, --context, --out — как у run.

Во время записи Ctrl+C штатно останавливает её и запускает расшифровку записанного."
    );
}

// ---------------------------------------------------------------------------------------------
// Разбор аргументов
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct RawArgs {
    opts: HashMap<String, String>,
    flags: HashSet<String>,
    positional: Vec<String>,
}

fn parse_raw(args: &[String], value_opts: &[&str], bool_opts: &[&str]) -> Result<RawArgs, String> {
    let mut raw = RawArgs::default();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            raw.positional.extend(args[i + 1..].iter().cloned());
            break;
        }
        if let Some(name) = a.strip_prefix("--") {
            let (key, inline_val) = match name.split_once('=') {
                Some((k, v)) => (k, Some(v.to_string())),
                None => (name, None),
            };
            if bool_opts.contains(&key) {
                match inline_val {
                    Some(v) => {
                        raw.opts.insert(key.to_string(), v);
                    }
                    None => {
                        raw.flags.insert(key.to_string());
                    }
                }
            } else if value_opts.contains(&key) {
                let val = match inline_val {
                    Some(v) => v,
                    None => {
                        i += 1;
                        if i >= args.len() {
                            return Err(format!("Опция --{key} требует значения"));
                        }
                        args[i].clone()
                    }
                };
                raw.opts.insert(key.to_string(), val);
            } else {
                return Err(format!("Неизвестная опция --{key}"));
            }
        } else if a == "-h" {
            raw.flags.insert("help".to_string());
        } else if a == "-V" {
            raw.flags.insert("version".to_string());
        } else if a.starts_with('-') && a.len() > 1 {
            return Err(format!("Неизвестная опция {a}"));
        } else {
            raw.positional.push(a.clone());
        }
        i += 1;
    }
    Ok(raw)
}

fn opt_f64(raw: &RawArgs, key: &str, default: f64) -> Result<f64, String> {
    match raw.opts.get(key) {
        None => Ok(default),
        Some(v) => v
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("Опция --{key}: ожидается число, получено «{v}»")),
    }
}

fn opt_usize(raw: &RawArgs, key: &str) -> Result<Option<usize>, String> {
    match raw.opts.get(key) {
        None => Ok(None),
        Some(v) => v
            .trim()
            .parse::<usize>()
            .map(Some)
            .map_err(|_| format!("Опция --{key}: ожидается целое число, получено «{v}»")),
    }
}

fn transcribe_options_from(raw: &RawArgs) -> Result<TranscribeOptions, String> {
    Ok(TranscribeOptions {
        model_dir: raw.opts.get("model-dir").map(PathBuf::from),
        pack: raw.opts.get("pack").cloned(),
        lang: raw.opts.get("lang").cloned().unwrap_or_else(|| "auto".to_string()),
        beam: opt_usize(raw, "beam")?.unwrap_or(4),
        threads: opt_usize(raw, "threads")?,
        merge_gap: opt_f64(raw, "merge-gap", 15.0)?,
        max_block_sec: opt_f64(raw, "max-block-sec", 180.0)?,
        context: raw.opts.get("context").cloned(),
        write_wavs: true,
        out_md: raw.opts.get("out").map(PathBuf::from),
    })
}

const RUN_VALUE_OPTS: &[&str] = &[
    "name",
    "lang",
    "pack",
    "model-dir",
    "sessions-dir",
    "out",
    "beam",
    "threads",
    "merge-gap",
    "max-block-sec",
    "context",
    "browser",
    "max-duration",
    "alone-timeout",
    "empty-timeout",
    "waiting-room-timeout",
    "join-timeout",
    "url",
];
const RUN_BOOL_OPTS: &[&str] = &["headed", "debug", "no-transcribe", "allow-local", "help", "version"];
const TR_VALUE_OPTS: &[&str] = &["lang", "pack", "model-dir", "beam", "threads", "merge-gap", "max-block-sec", "context", "out"];
const TR_BOOL_OPTS: &[&str] = &["help", "version"];

fn time_prefix() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

fn print_result(res: &transcript::TranscriptResult) {
    println!();
    println!(
        "Готово. Длительность: {}, язык: {}, спикеров: {}",
        transcript::format_duration(res.duration_sec),
        res.lang,
        res.speakers.len()
    );
    if !res.speakers.is_empty() {
        println!("Спикеры: {}", res.speakers.join(", "));
    }
    if let Some(p) = &res.markdown_path {
        println!("Расшифровка (Markdown): {}", p.display());
    }
    if let Some(p) = &res.json_path {
        println!("Машинный формат (JSON): {}", p.display());
    }
    for w in &res.warnings {
        println!("Примечание: {w}");
    }
}

fn transcribe_and_print(session_dir: &PathBuf, topts: &TranscribeOptions) -> i32 {
    println!();
    println!("Расшифровываем запись (TinyASR)…");
    let mut progress = |m: &str| println!("{m}");
    match pipeline::transcribe_session(session_dir, topts, &mut progress) {
        Ok(res) => {
            print_result(&res);
            0
        }
        Err(e) => {
            eprintln!("Ошибка расшифровки: {e}");
            1
        }
    }
}

fn run_and_transcribe(ropts: &telemost::RunOptions, topts: &TranscribeOptions, no_transcribe: bool) -> i32 {
    println!("Подключаемся к встрече: {}", ropts.url);
    println!("(Ctrl+C — остановить запись и расшифровать то, что уже записано)");
    let mut log = |msg: &str| eprintln!("[{}] {msg}", time_prefix());
    let outcome = match telemost::run_join(ropts, &mut log) {
        Ok(o) => o,
        Err(fail) => {
            eprintln!("Запись не удалась: {}", fail.message);
            if let Some(dir) = &fail.session_dir {
                eprintln!("Сессия сохранена: {}", dir.display());
            }
            return 2;
        }
    };
    if no_transcribe {
        println!("Сессия сохранена: {}", outcome.session_dir.display());
        return 0;
    }
    let tracks = outcome
        .meta
        .get("tracks")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if tracks == 0 {
        eprintln!("Аудио не записано (никто не говорил или бот не подключился) — расшифровывать нечего.");
        return 2;
    }
    transcribe_and_print(&outcome.session_dir, topts)
}

fn cmd_run(args: &[String]) -> i32 {
    let raw = match parse_raw(args, RUN_VALUE_OPTS, RUN_BOOL_OPTS) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return 64;
        }
    };
    if raw.flags.contains("help") {
        print_help();
        return 0;
    }
    let url = raw
        .opts
        .get("url")
        .cloned()
        .or_else(|| raw.positional.first().cloned())
        .unwrap_or_default();
    if url.trim().is_empty() {
        eprintln!("Не указана ссылка на встречу.\n");
        print_help();
        return 64;
    }
    let topts = match transcribe_options_from(&raw) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return 64;
        }
    };
    let num = |key: &str, def: f64| match opt_f64(&raw, key, def) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(64);
        }
    };
    let ropts = telemost::RunOptions {
        url,
        name: raw.opts.get("name").cloned().unwrap_or_else(|| "Бот-секретарь".to_string()),
        out_dir: PathBuf::from(raw.opts.get("sessions-dir").cloned().unwrap_or_else(|| "sessions".to_string())),
        headed: raw.flags.contains("headed"),
        debug: raw.flags.contains("debug"),
        browser: raw.opts.get("browser").map(PathBuf::from),
        max_duration_sec: num("max-duration", 6.0 * 3600.0),
        alone_timeout_sec: num("alone-timeout", 45.0),
        empty_timeout_sec: num("empty-timeout", 600.0),
        waiting_room_timeout_sec: num("waiting-room-timeout", 300.0),
        join_timeout_sec: num("join-timeout", 60.0),
        allow_local: raw.flags.contains("allow-local"),
        extra_browser_args: Vec::new(),
    };
    run_and_transcribe(&ropts, &topts, raw.flags.contains("no-transcribe"))
}

fn cmd_transcribe(args: &[String]) -> i32 {
    let raw = match parse_raw(args, TR_VALUE_OPTS, TR_BOOL_OPTS) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return 64;
        }
    };
    if raw.flags.contains("help") {
        print_help();
        return 0;
    }
    let Some(dir) = raw.positional.first() else {
        eprintln!("Не указан каталог сессии.\n");
        print_help();
        return 64;
    };
    let topts = match transcribe_options_from(&raw) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return 64;
        }
    };
    transcribe_and_print(&PathBuf::from(dir), &topts)
}

fn cmd_doctor(args: &[String]) -> i32 {
    let raw = match parse_raw(args, &["model-dir", "pack", "browser"], &["help"]) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return 64;
        }
    };
    let mut ok = true;
    println!("telemost-bot {VERSION}");

    let mopts = asr::ModelOptions {
        model_dir: raw.opts.get("model-dir").map(PathBuf::from),
        pack: raw.opts.get("pack").cloned(),
        threads: None,
    };
    match asr::AsrEngine::load(&mopts) {
        Ok(engine) => {
            let langs = engine.languages().join(", ");
            println!(
                "[OK  ] Модель TinyASR: {} ({}, языки: {langs})",
                engine.pack,
                if engine.embedded { "встроена в exe" } else { "файлы из каталога моделей" }
            );
        }
        Err(e) => {
            ok = false;
            println!("[FAIL] Модель TinyASR: {e}");
        }
    }
    match browser::find_browser(raw.opts.get("browser").map(PathBuf::from).as_deref()) {
        Ok(p) => println!("[OK  ] Браузер: {}", p.display()),
        Err(e) => {
            ok = false;
            println!("[FAIL] Браузер: {e}");
        }
    }
    println!("{}", if ok { "Всё готово к работе." } else { "Есть проблемы — смотрите сообщения выше." });
    if ok {
        0
    } else {
        1
    }
}

fn read_line(prompt: &str) -> String {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().lock().read_line(&mut line);
    line.trim().to_string()
}

fn interactive() -> i32 {
    println!("telemost-bot {VERSION} — бот для Яндекс Телемоста, Microsoft Teams и Nextcloud Talk на базе TinyASR");
    let url = read_line("Ссылка на встречу (Телемост, Teams или Nextcloud Talk): ");
    if url.is_empty() {
        println!("Ссылка не указана.");
        return 64;
    }
    let name = read_line("Имя бота во встрече [Бот-секретарь]: ");
    let ropts = telemost::RunOptions {
        url,
        name: if name.is_empty() { "Бот-секретарь".to_string() } else { name },
        out_dir: PathBuf::from("sessions"),
        ..Default::default()
    };
    let topts = TranscribeOptions::default();
    let code = run_and_transcribe(&ropts, &topts, false);
    if code == 0 {
        let _ = read_line("Нажмите Enter, чтобы выйти…");
    }
    code
}
