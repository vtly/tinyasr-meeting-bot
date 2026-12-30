//! Поиск и запуск Chromium-совместимого браузера (Microsoft Edge / Google Chrome / Chromium) и
//! минимальный клиент Chrome DevTools Protocol (CDP) по WebSocket — без Node.js и Playwright.
//!
//! Схема: запускаем браузер с --remote-debugging-port=0 и временным профилем, читаем порт из файла
//! DevToolsActivePort, берём WebSocket-адрес страницы из http://127.0.0.1:<port>/json/list и
//! общаемся с ним JSON-RPC. На каждое входящее сообщение CDP читает отдельный поток, команды
//! отправляются из основного потока.

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::protocol::{Message, Role, WebSocket};

fn file_exists(p: &Path) -> bool {
    p.is_file()
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).map(PathBuf::from)
}

/// Поиск браузера: явный путь / переменная TELEMOST_BOT_BROWSER, затем типичные места установки.
pub fn find_browser(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        if file_exists(p) {
            return Ok(p.to_path_buf());
        }
        return Err(format!("Указанный браузер не найден: {}", p.display()));
    }
    if let Some(env) = std::env::var_os("TELEMOST_BOT_BROWSER") {
        let p = PathBuf::from(env);
        if file_exists(&p) {
            return Ok(p);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();

    #[cfg(windows)]
    {
        let pf = env_path("ProgramFiles").unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        let pf86 =
            env_path("ProgramFiles(x86)").unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
        let local = env_path("LOCALAPPDATA").unwrap_or_default();
        for base in [&pf86, &pf] {
            candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
            candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
            candidates.push(base.join(r"Chromium\Application\chrome.exe"));
        }
        if !local.as_os_str().is_empty() {
            candidates.push(local.join(r"Google\Chrome\Application\chrome.exe"));
            candidates.push(local.join(r"Chromium\Application\chrome.exe"));
        }
    }

    #[cfg(target_os = "macos")]
    {
        let apps = PathBuf::from("/Applications");
        candidates.push(apps.join("Google Chrome.app/Contents/MacOS/Google Chrome"));
        candidates.push(apps.join("Chromium.app/Contents/MacOS/Chromium"));
        candidates.push(apps.join("Microsoft Edge.app/Contents/MacOS/Microsoft Edge"));
        candidates.push(apps.join("Yandex.app/Contents/MacOS/Yandex"));
        // Chromium из кэша Playwright (удобно для разработки и тестов на macOS).
        if let Some(home) = env_path("HOME") {
            let cache = home.join("Library/Caches/ms-playwright");
            if let Ok(entries) = fs::read_dir(&cache) {
                let mut dirs: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .map(|n| n.starts_with("chromium-"))
                            .unwrap_or(false)
                    })
                    .collect();
                dirs.sort();
                dirs.reverse();
                for dir in dirs {
                    if let Some(found) = scan_dir(&dir, 5, &["Google Chrome for Testing", "Chromium", "chrome"]) {
                        candidates.push(found);
                    }
                }
            }
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for name in ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "microsoft-edge"] {
            if let Some(path) = which(name) {
                candidates.push(path);
            }
        }
    }

    for c in &candidates {
        if file_exists(c) {
            return Ok(c.clone());
        }
    }
    Err("Не найден Chromium-совместимый браузер (Microsoft Edge / Google Chrome / Chromium).\n\
         Установите Microsoft Edge или Google Chrome либо укажите путь: --browser \"C:\\путь\\к\\msedge.exe\" \
         (или переменная окружения TELEMOST_BOT_BROWSER)."
        .to_string())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn which(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let p = dir.join(name);
        if file_exists(&p) {
            return Some(p);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn scan_dir(dir: &Path, depth: usize, names: &[&str]) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for e in entries.filter_map(|e| e.ok()) {
        let p = e.path();
        if p.is_dir() {
            subdirs.push(p);
        } else if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if names.iter().any(|n| name == *n) && file_exists(&p) {
                return Some(p);
            }
        }
    }
    for d in subdirs {
        if let Some(found) = scan_dir(&d, depth - 1, names) {
            return Some(found);
        }
    }
    None
}

/// Простой HTTP GET на 127.0.0.1 (только для служебных endpoint'ов CDP).
fn http_get(port: u16, path: &str) -> Result<String, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("HTTP {path}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .map_err(|e| e.to_string())?;

    // DevTools может не закрывать соединение после ответа, поэтому ориентируемся на Content-Length.
    let mut raw: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if let Some(done) = http_try_complete(&raw) {
                    return Ok(done);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                break;
            }
            Err(e) => return Err(format!("HTTP {path}: {e}")),
        }
    }
    http_try_complete(&raw).ok_or_else(|| format!("HTTP {path}: неполный ответ"))
}

fn http_try_complete(raw: &[u8]) -> Option<String> {
    let pos = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..pos]).to_string();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in head.split("\r\n").skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    let body_all = &raw[pos + 4..];
    let body: String = if chunked {
        let text = String::from_utf8_lossy(body_all).to_string();
        let decoded = dechunk(&text);
        decoded
    } else if let Some(cl) = content_length {
        if body_all.len() < cl {
            return None;
        }
        String::from_utf8_lossy(&body_all[..cl]).to_string()
    } else {
        return None;
    };
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Some(String::new());
    }
    Some(body)
}

fn dechunk(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    loop {
        let Some((size_line, after)) = rest.split_once("\r\n") else {
            break;
        };
        let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        if after.len() < size {
            out.push_str(after);
            break;
        }
        out.push_str(&after[..size]);
        rest = after[size..].strip_prefix("\r\n").unwrap_or(&after[size..]);
    }
    out
}

/// Запущенный браузер с открытым отладочным портом.
pub struct LaunchedBrowser {
    pub child: Child,
    pub profile_dir: PathBuf,
    pub port: u16,
    pub ws_url: String,
    pub browser_ws_url: String,
}

impl LaunchedBrowser {
    pub fn launch(
        browser: &Path,
        headless: bool,
        initial_url: &str,
        extra_args: &[String],
    ) -> Result<Self, String> {
        let profile_dir = std::env::temp_dir().join(format!(
            "telemost-bot-profile-{}-{}",
            std::process::id(),
            crate::recorder::now_ms() as u64
        ));
        fs::create_dir_all(&profile_dir).map_err(|e| format!("{}: {e}", profile_dir.display()))?;

        let mut args: Vec<String> = vec![
            "--remote-debugging-port=0".to_string(),
            format!("--user-data-dir={}", profile_dir.display()),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
            "--disable-features=Translate,TranslateUI,ExternalProtocolDialog".to_string(),
            "--lang=ru-RU".to_string(),
            "--use-fake-ui-for-media-stream".to_string(),
            "--use-fake-device-for-media-stream".to_string(),
            // Бот записывает звук из WebRTC-дорожек через WebAudio, а не из вывода браузера.
            // Без этого флага Chromium в режиме --headless=new (и с окном) выводит звук встречи
            // на системные динамики: микрофон пользователя ловит его обратно в встречу — эхо.
            "--mute-audio".to_string(),
            "--autoplay-policy=no-user-gesture-required".to_string(),
            "--disable-blink-features=AutomationControlled".to_string(),
            "--window-size=1280,800".to_string(),
        ];
        if headless {
            args.push("--headless=new".to_string());
        }
        args.extend(extra_args.iter().cloned());
        args.push(initial_url.to_string());

        let mut cmd = Command::new(browser);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW (0x08000000): без консольного окна; CREATE_NEW_PROCESS_GROUP (0x200):
            // браузер не получает Ctrl+C терминала — остановкой управляет сам бот.
            cmd.creation_flags(0x0800_0000 | 0x0000_0200);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Не удалось запустить браузер {}: {e}", browser.display()))?;

        // Ждём DevToolsActivePort: первая строка — порт, вторая — путь WebSocket браузера.
        let active_port = profile_dir.join("DevToolsActivePort");
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut port: Option<u16> = None;
        while Instant::now() < deadline {
            if let Ok(text) = fs::read_to_string(&active_port) {
                let mut lines = text.lines();
                if let Some(p) = lines.next().and_then(|l| l.trim().parse::<u16>().ok()) {
                    if let Some(ws_path) = lines.next().map(|l| l.trim().to_string()) {
                        let _ = ws_path;
                        port = Some(p);
                        break;
                    }
                }
            }
            if let Ok(Some(status)) = child.try_wait() {
                cleanup_profile(&profile_dir);
                return Err(format!(
                    "Браузер завершился сразу после запуска ({status}). Попробуйте запустить с --headed или указать другой браузер через --browser."
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
        let Some(port) = port else {
            let _ = child.kill();
            cleanup_profile(&profile_dir);
            return Err("Браузер не открыл отладочный порт за 30 с".to_string());
        };

        // Ищем page-цель (about:blank) и WebSocket-адрес браузера.
        let list_deadline = Instant::now() + Duration::from_secs(10);
        let mut page_ws: Option<String> = None;
        let mut browser_ws = String::new();
        while Instant::now() < list_deadline && page_ws.is_none() {
            let version = http_get(port, "/json/version").unwrap_or_default();
            if let Ok(v) = serde_json::from_str::<Value>(&version) {
                if let Some(ws) = v.get("webSocketDebuggerUrl").and_then(|x| x.as_str()) {
                    browser_ws = ws.to_string();
                }
            }
            if let Ok(list) = http_get(port, "/json/list") {
                if let Ok(Value::Array(targets)) = serde_json::from_str::<Value>(&list) {
                    let mut fallback: Option<String> = None;
                    for t in &targets {
                        if t.get("type").and_then(|x| x.as_str()) != Some("page") {
                            continue;
                        }
                        let Some(ws) = t.get("webSocketDebuggerUrl").and_then(|x| x.as_str()) else {
                            continue;
                        };
                        let url = t.get("url").and_then(|x| x.as_str()).unwrap_or("");
                        if url == "about:blank" || url.is_empty() {
                            page_ws = Some(ws.to_string());
                            break;
                        }
                        if fallback.is_none() {
                            fallback = Some(ws.to_string());
                        }
                    }
                    if page_ws.is_none() {
                        page_ws = fallback;
                    }
                }
            }
            if page_ws.is_none() {
                thread::sleep(Duration::from_millis(150));
            }
        }
        let Some(ws_url) = page_ws else {
            let _ = child.kill();
            cleanup_profile(&profile_dir);
            return Err("Не удалось найти вкладку браузера для подключения по CDP".to_string());
        };

        Ok(Self {
            child,
            profile_dir,
            port,
            ws_url,
            browser_ws_url: browser_ws,
        })
    }

    /// Закрыть браузер и удалить временный профиль.
    pub fn close(&mut self) {
        let _ = self.child.kill();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                _ if Instant::now() >= deadline => break,
                _ => thread::sleep(Duration::from_millis(50)),
            }
        }
        cleanup_profile(&self.profile_dir);
    }
}

fn cleanup_profile(dir: &Path) {
    // Chromium на Windows может отпускать файлы профиля с задержкой — несколько попыток.
    for _ in 0..5 {
        if fs::remove_dir_all(dir).is_ok() || !dir.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(150));
    }
}

/// Минимальный клиент CDP поверх WebSocket: чтение в отдельном потоке, отправка из текущего.
pub struct Cdp {
    writer: WebSocket<TcpStream>,
    rx: Receiver<Value>,
    control: TcpStream,
    next_id: u64,
    pending: VecDeque<Value>,
    pub closed: bool,
}

impl Cdp {
    pub fn connect(ws_url: &str) -> Result<Cdp, String> {
        let parsed = url::Url::parse(ws_url).map_err(|e| format!("CDP URL {ws_url}: {e}"))?;
        let host = parsed.host_str().unwrap_or("127.0.0.1");
        let port = parsed.port().unwrap_or(80);
        let addr: SocketAddr = format!("{host}:{port}")
            .parse()
            .map_err(|e| format!("CDP адрес {host}:{port}: {e}"))?;
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
            .map_err(|e| format!("CDP подключение {addr}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let (mut ws, _resp) = tungstenite::client::client(ws_url, stream)
            .map_err(|e| format!("CDP handshake: {e}"))?;
        let control = ws.get_ref().try_clone().map_err(|e| format!("CDP clone: {e}"))?;
        let writer_stream = ws.get_ref().try_clone().map_err(|e| format!("CDP clone: {e}"))?;
        let writer: WebSocket<TcpStream> = WebSocket::from_raw_socket(writer_stream, Role::Client, None);

        let (tx, rx) = mpsc::channel::<Value>();
        thread::spawn(move || {
            loop {
                match ws.read() {
                    Ok(Message::Text(text)) => {
                        if let Ok(v) = serde_json::from_str::<Value>(text.as_str()) {
                            if tx.send(v).is_err() {
                                break;
                            }
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => break,
                    Err(e) => {
                        let msg = e.to_string();
                        if msg.contains("reset") || msg.contains("Broken pipe") || msg.contains("os error 9")
                            || msg.contains("UnexpectedEof") || msg.contains("closed")
                        {
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        });

        Ok(Cdp {
            writer,
            rx,
            control,
            next_id: 1,
            pending: VecDeque::new(),
            closed: false,
        })
    }

    fn send_raw(&mut self, value: &Value) -> Result<(), String> {
        self.writer
            .send(Message::Text(value.to_string().into()))
            .map_err(|e| format!("CDP send: {e}"))
    }

    /// Выполнить команду CDP и дождаться ответа с тем же id. Пришедшие попутно события складываются в очередь.
    pub fn call(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(&json!({"id": id, "method": method, "params": params}))?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!("CDP: таймаут команды {method}"));
            }
            match self.rx.recv_timeout(remaining) {
                Ok(v) => {
                    if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                        if let Some(err) = v.get("error") {
                            let message = err.get("message").and_then(|m| m.as_str()).unwrap_or("ошибка");
                            return Err(format!("CDP {method}: {message}"));
                        }
                        return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                    }
                    if v.get("method").is_some() {
                        self.pending.push_back(v);
                    }
                }
                Err(RecvTimeoutError::Timeout) => return Err(format!("CDP: таймаут команды {method}")),
                Err(RecvTimeoutError::Disconnected) => {
                    self.closed = true;
                    return Err("CDP-соединение закрыто (браузер закрылся?)".to_string());
                }
            }
        }
    }

    /// Отправить команду без ожидания ответа (например, Browser.close).
    pub fn notify(&mut self, method: &str, params: Value) {
        let id = self.next_id;
        self.next_id += 1;
        let _ = self.send_raw(&json!({"id": id, "method": method, "params": params}));
    }

    /// Следующее событие: из накопленной очереди или из сокета (не дольше timeout).
    pub fn wait_event(&mut self, timeout: Duration) -> Option<Value> {
        if let Some(v) = self.pending.pop_front() {
            return Some(v);
        }
        match self.rx.recv_timeout(timeout) {
            Ok(v) => Some(v),
            Err(RecvTimeoutError::Disconnected) => {
                self.closed = true;
                None
            }
            Err(RecvTimeoutError::Timeout) => None,
        }
    }
}

impl Drop for Cdp {
    fn drop(&mut self) {
        let _ = self.control.shutdown(Shutdown::Both);
    }
}
