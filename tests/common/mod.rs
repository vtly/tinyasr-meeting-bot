//! Общие помощники интеграционных тестов: мок-Телемост (HTTP-сервер на 127.0.0.1) и мини-браузер
//! без Node.js — так же, как в настоящей встрече, только вместо серверов Яндекса локальные страницы.

#![allow(dead_code)]

use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const SHELL_HTML: &str = include_str!("../fixtures/mock_shell.html");
const PREJOIN_HTML: &str = include_str!("../fixtures/mock_prejoin.html");
const TEAMS_HTML: &str = include_str!("../fixtures/mock_teams.html");
const NEXTCLOUD_HTML: &str = include_str!("../fixtures/mock_nextcloud.html");

pub struct MockTelemost {
    pub port: u16,
    states: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
}

impl MockTelemost {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let states = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let states_bg = states.clone();
        let stop_bg = stop.clone();
        thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let st = states_bg.clone();
                        thread::spawn(move || {
                            let _ = handle_connection(stream, st);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, states, stop }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/j/12345678901234", self.port)
    }

    pub fn teams_url(&self) -> String {
        format!("http://127.0.0.1:{}/meet/1234567890123?p=mockpass", self.port)
    }

    pub fn nextcloud_url(&self) -> String {
        format!("http://127.0.0.1:{}/call/nc123456", self.port)
    }

    pub fn states(&self) -> Vec<Value> {
        self.states.lock().unwrap().clone()
    }
}

impl Drop for MockTelemost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn handle_connection(mut stream: TcpStream, states: Arc<Mutex<Vec<Value>>>) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut raw: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if raw.len() > 128 * 1024 {
            return Ok(());
        }
    }
    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/").to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body: Vec<u8> = raw[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }

    if method == "POST" && path == "/api/state" {
        if let Ok(v) = serde_json::from_slice::<Value>(&body) {
            states.lock().unwrap().push(v);
        }
        return respond(&mut stream, "204 No Content", "text/plain", b"");
    }
    if path.starts_with("/j/") {
        return respond(&mut stream, "200 OK", "text/html; charset=utf-8", SHELL_HTML.as_bytes());
    }
    if path.starts_with("/private-join/") {
        return respond(&mut stream, "200 OK", "text/html; charset=utf-8", PREJOIN_HTML.as_bytes());
    }
    if path.starts_with("/meet/") || path.starts_with("/l/meetup-join/") {
        return respond(&mut stream, "200 OK", "text/html; charset=utf-8", TEAMS_HTML.as_bytes());
    }
    if path.contains("/call/") {
        return respond(&mut stream, "200 OK", "text/html; charset=utf-8", NEXTCLOUD_HTML.as_bytes());
    }
    if let Some(name) = path.strip_prefix("/audio/") {
        if matches!(name, "anna.wav" | "boris.wav" | "chen.wav") {
            let file = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/audio")
                .join(name);
            if let Ok(bytes) = fs::read(file) {
                return respond(&mut stream, "200 OK", "audio/wav", &bytes);
            }
        }
    }
    respond(&mut stream, "404 Not Found", "text/plain", b"not found")
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}
