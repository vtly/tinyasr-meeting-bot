//! Подключение к встрече Яндекс Телемоста через CDP: экран подключения → имя, выключение микрофона
//! и камеры → «Подключиться» → наблюдение за встречей (ростер, говорящие, аудиодорожки) → финализация.

use chrono::{Local, SecondsFormat, Utc};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::browser::{find_browser, Cdp, LaunchedBrowser};
use crate::recorder::SessionRecorder;
use crate::session::{CHUNK_SAMPLES, SAMPLE_RATE};

/// Устанавливается обработчиком Ctrl+C (ctrlc) — запись штатно останавливается.
pub static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

const ALLOWED_HOSTS: &[&str] = &["telemost.yandex.ru", "telemost.yandex.com", "telemost.360.yandex.ru"];
const TEAMS_HOSTS: &[&str] = &[
    "teams.microsoft.com",
    "teams.live.com",
    "teams.cloud.microsoft",
    "teams.microsoft.us",
    "gov.teams.microsoft.us",
];
const LOCAL_HOSTS: &[&str] = &["127.0.0.1", "localhost"];

/// Видеоплатформа, к которой относится ссылка на встречу.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Telemost,
    Teams,
    Nextcloud,
}

impl Platform {
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Telemost => "telemost",
            Platform::Teams => "teams",
            Platform::Nextcloud => "nextcloud",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Platform::Telemost => "Яндекс Телемост",
            Platform::Teams => "Microsoft Teams",
            Platform::Nextcloud => "Nextcloud Talk",
        }
    }
}

/// Токен встречи Nextcloud Talk из пути `/call/<token>` (в т.ч. `/index.php/call/<token>`,
/// `/nextcloud/call/<token>`). Возвращает пустую строку, если путь не похож на ссылку Talk.
pub fn nextcloud_token_from_path(path: &str) -> String {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    for i in 0..segments.len() {
        if segments[i].eq_ignore_ascii_case("call") {
            if let Some(seg) = segments.get(i + 1) {
                let token = percent_decode(seg);
                if !token.is_empty()
                    && token.len() <= 128
                    && token
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
                {
                    return token;
                }
            }
        }
    }
    String::new()
}

/// Определить платформу по ссылке. Для локальных мок-ссылок — по пути (`/meet/…`, `/call/…`).
pub fn platform_from_url(raw: &str) -> Platform {
    let Ok(u) = url::Url::parse(raw.trim()) else {
        return Platform::Telemost;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if TEAMS_HOSTS.contains(&host.as_str()) {
        return Platform::Teams;
    }
    if ALLOWED_HOSTS.contains(&host.as_str()) {
        return Platform::Telemost;
    }
    if !nextcloud_token_from_path(u.path()).is_empty() {
        return Platform::Nextcloud;
    }
    if LOCAL_HOSTS.contains(&host.as_str()) {
        let path = u.path();
        if path.starts_with("/meet/")
            || path.starts_with("/l/meetup-join/")
            || path.starts_with("/light-meetings/")
            || path.starts_with("/dl/launcher/")
        {
            return Platform::Teams;
        }
    }
    Platform::Telemost
}

fn is_local_host(host: &str) -> bool {
    LOCAL_HOSTS.contains(&host.to_ascii_lowercase().as_str())
}

const EVAL_TIMEOUT: Duration = Duration::from_secs(8);
const MEDIA_READY_TIMEOUT_MS: u64 = 15_000;

// ---------------------------------------------------------------------------------------------
// Селекторы Телемоста (data-testid и тексты кнопок; см. также assets/capture-init.js)
// ---------------------------------------------------------------------------------------------

const JOIN_SELECTORS: &[&str] = &["[data-testid=\"enter-conference-button\"]"];
const JOIN_LABELS: &[&str] = &["Подключиться", "Присоединиться", "Join"];
const CONTINUE_SELECTORS: &[&str] = &["[data-testid=\"meeting-continue-in-browser-continue\"]"];
const CONTINUE_LABELS: &[&str] = &["Продолжить в браузере", "Continue in browser"];
const ONBOARDING_SELECTORS: &[&str] = &[
    "[data-testid=\"telemost-3-onboarding-confirm\"]",
    "[data-testid=\"telemost-3-onboarding-close\"]",
];
const ACK_LABELS: &[&str] = &["Понятно", "Хорошо"];
const NAME_INPUT_SELECTORS: &[&str] = &[
    "[data-testid=\"orb-textinput-input\"]",
    "input[placeholder*=\"имя\" i]",
    "input[placeholder*=\"name\" i]",
    "input[name=\"name\"]",
    "input[name=\"displayName\"]",
    "input[type=\"text\"]",
];
const MIC_OFF_SELECTORS: &[&str] = &["[data-testid=\"turn-off-mic-button\"]", "button[title=\"Выключить микрофон\"]"];
const MIC_ON_SELECTORS: &[&str] = &["[data-testid=\"turn-on-mic-button\"]", "button[title=\"Включить микрофон\"]"];
const CAM_OFF_SELECTORS: &[&str] = &["[data-testid=\"turn-off-camera-button\"]", "button[title=\"Выключить камеру\"]"];
const CAM_ON_SELECTORS: &[&str] = &["[data-testid=\"turn-on-camera-button\"]", "button[title=\"Включить камеру\"]"];
// Пока Телемост проверяет устройства, на месте кнопок микрофона и камеры — спиннеры.
const MIC_INIT_SELECTORS: &[&str] = &["[data-testid=\"initializing-mic-button\"]"];
const CAM_INIT_SELECTORS: &[&str] = &["[data-testid=\"initializing-camera-button\"]"];

const END_TEXTS: &[&str] = &[
    "Вы покинули встречу",
    "Вы вышли из встречи",
    "Встреча завершена",
    "Конференция завершена",
    "Meeting ended",
];
const END_BUTTON_LABELS: &[&str] = &["Вернуться", "Перейти на главную"];

/// Понятные ошибки Телемоста на экране ссылки.
const JOIN_BLOCKERS: &[(&str, &str)] = &[
    (
        "Такого звонка нет",
        "Телемост сообщает: такого звонка нет (проверьте ссылку — возможно, опечатка или встреча удалена)",
    ),
    ("Ссылка недействительна", "Телемост сообщает: ссылка недействительна"),
];

// ---------------------------------------------------------------------------------------------
// Microsoft Teams (веб-клиент, вход гостем). Селекторы data-tid/aria-label/тексты RU+EN.
// ---------------------------------------------------------------------------------------------

const TEAMS_CONTINUE_SELECTORS: &[&str] = &[
    "button[aria-label=\"Continue on this browser\"]",
    "button[aria-label=\"Join meeting from this browser\"]",
    "button[aria-label=\"Join on this browser\"]",
    "button[data-tid=\"join-on-web\"]",
    "button[data-tid=\"continue-on-web\"]",
];
const TEAMS_CONTINUE_LABELS: &[&str] = &[
    "Continue on this browser",
    "Continue in this browser",
    "Join on this browser",
    "Join meeting from this browser",
    "Join from browser",
    "Продолжить в этом браузере",
    "Продолжить в браузере",
    "Присоединиться в этом браузере",
    "Присоединиться в браузере",
    "Войти в Teams в браузере",
    "Открыть в браузере",
];
const TEAMS_COOKIE_SELECTORS: &[&str] = &["#onetrust-accept-btn-handler", "#accept-recommended-btn-handler"];
const TEAMS_COOKIE_LABELS: &[&str] = &["Accept all", "Принять все"];
const TEAMS_AV_MODAL_LABELS: &[&str] = &[
    "Continue without audio or video",
    "Continue without audio",
    "Continue without video",
    "Продолжить без звука и видео",
    "Продолжить без аудио и видео",
    "Продолжить без звука",
    "Продолжить без видео",
    "Продолжить без аудио",
];
const TEAMS_NAME_SELECTORS: &[&str] = &[
    "input[data-tid=\"prejoin-display-name-input\"]",
    "input[placeholder*=\"name\" i]",
    "input[placeholder*=\"имя\" i]",
    "input[placeholder*=\"имени\" i]",
    "input[aria-label*=\"name\" i]",
    "input[aria-label*=\"имя\" i]",
    "input[type=\"text\"]",
];
const TEAMS_JOIN_SELECTORS: &[&str] = &["button[data-tid=\"prejoin-join-button\"]"];
const TEAMS_JOIN_LABELS: &[&str] = &[
    "Join now",
    "Join meeting",
    "Join",
    "Присоединиться сейчас",
    "Присоединиться",
    "Участвовать",
];
const TEAMS_MIC_ON_LABELS: &[&str] = &[
    "Mute mic",
    "Mute microphone",
    "Mute",
    "Выключить микрофон",
    "Отключить микрофон",
];
const TEAMS_MIC_OFF_LABELS: &[&str] = &[
    "Unmute mic",
    "Unmute microphone",
    "Unmute",
    "Включить микрофон",
];
const TEAMS_CAM_ON_LABELS: &[&str] = &[
    "Turn off camera",
    "Turn camera off",
    "Turn off video",
    "Turn video off",
    "Выключить камеру",
    "Отключить камеру",
    "Выключить видео",
];
const TEAMS_CAM_OFF_LABELS: &[&str] = &[
    "Turn on camera",
    "Turn camera on",
    "Turn on video",
    "Turn video on",
    "Включить камеру",
    "Включить видео",
];
const TEAMS_COMPUTER_AUDIO_LABELS: &[&str] = &[
    "Computer audio",
    "Use computer audio",
    "Computer audio or video",
    "Аудиосистема",
    "Звук компьютера",
    "Звук с компьютера",
    "Компьютерная аудиосистема",
    "Использовать звук компьютера",
];
const TEAMS_SPEAKER_ON_LABELS: &[&str] = &[
    "Turn speaker on",
    "Speaker is off",
    "Включить динамик",
    "Динамик выключен",
];
const TEAMS_DENY_TEXTS: &[&str] = &[
    "Sorry, but you were denied",
    "You were denied entry",
    "Admission denied",
    "Entry denied",
    "Request denied",
    "Access denied",
    "К сожалению, вам отказано",
    "Вам отказано во входе",
    "Отказано в доступе",
    "Доступ запрещён",
    "Доступ запрещен",
    "Вам отказали",
];
const TEAMS_JOIN_FAIL_TEXTS: &[&str] = &[
    "Unable to join",
    "Connection failed",
    "Join failed",
    "Не удалось присоединиться",
    "Не удалось подключиться",
    "Ошибка подключения",
];
const TEAMS_JOIN_BLOCKERS: &[&str] = &[
    "Sorry, we couldn't find the meeting",
    "Sorry, we couldn't find the meeting you're looking for",
    "This meeting link is invalid",
    "The meeting link is invalid",
    "This meeting has expired",
    "Не удалось найти собрание",
    "Не удается найти собрание",
    "Недействительная ссылка на собрание",
    "Срок действия ссылки истек",
];
const END_TEXTS_TEAMS: &[&str] = &[
    "The meeting has ended",
    "This meeting has ended",
    "Meeting has been ended",
    "Call ended",
    "You've been removed from this meeting",
    "You’ve been removed from this meeting",
    "You have been removed from this meeting",
    "Removed from meeting",
    "Meeting ended",
    "Connection lost",
    "You left the meeting",
    "Встреча завершена",
    "Собрание завершено",
    "Звонок завершен",
    "Звонок завершён",
    "Вы покинули встречу",
    "Вы вышли из встречи",
    "Вас удалили из встречи",
    "Вы были удалены из встречи",
    "Соединение потеряно",
    "Встреча окончена",
    "Собрание окончено",
];

// ---------------------------------------------------------------------------------------------
// Nextcloud Talk (веб-клиент, вход гостем). Классы Vue-компонентов Talk + тексты RU/EN.
// ---------------------------------------------------------------------------------------------

// Поле имени гостя в GuestWelcomeWindow ищем только внутри модального окна / по #textField,
// иначе на странице активного звонка под этот селектор могло попасть чужое поле ввода
// (например, строка поиска или поле сообщения), и бот «вводил имя» не туда.
const NC_GUEST_MODAL_NAME_SELECTORS: &[&str] = &[
    ".modal__content #textField",
    ".modal__content input.username-form__input",
    ".modal__content input[type=\"text\"]",
    ".modal__content input:not([type])",
    ".modal__content input",
    "[role=\"dialog\"] #textField",
    "[role=\"dialog\"] input[type=\"text\"]",
    "[role=\"dialog\"] input:not([type])",
    "[role=\"dialog\"] input",
    "#textField",
];
const NC_NAME_SELECTORS: &[&str] = &[
    ".modal__content #textField",
    ".modal__content input.username-form__input",
    ".modal__content input[type=\"text\"]",
    ".modal__content input",
    "[role=\"dialog\"] input[type=\"text\"]",
    "[role=\"dialog\"] input",
    "#textField",
    "input.username-form__input",
    "input[placeholder*=\"Guest\" i]",
    "input[placeholder*=\"Гость\" i]",
];
const NC_SUBMIT_SELECTORS: &[&str] = &[
    "button.submit-button",
    ".submit-button",
    ".modal__content button[type=\"submit\"]",
    ".modal__content button.primary",
    "[role=\"dialog\"] button.primary",
];
const NC_MEDIA_NAME_SELECTORS: &[&str] = &[
    ".media-settings input.username-form__input",
    ".media-settings input[placeholder*=\"Guest\" i]",
    ".media-settings input[placeholder*=\"Гость\" i]",
    ".media-settings input[type=\"text\"]",
];
const NC_SUBMIT_LABELS: &[&str] = &[
    "Submit name and join",
    "Сохранить имя и присоединиться",
    "Укажите имя и присоединитесь",
    "Подтвердить имя и присоединиться",
    "Отправить имя и присоединиться",
    "Submit",
    "Подтвердить",
];
const NC_GUEST_TEXTS: &[&str] = &[
    "Enter your name",
    "Введите ваше имя",
    "Введите своё имя",
    "Введите свое имя",
    "Submit name and join",
    "Сохранить имя и присоединиться",
    "Укажите имя и присоединитесь",
];
const NC_JOIN_SELECTORS: &[&str] = &[
    ".media-settings button.join-call",
    ".media-settings .join-call .start-call-button--split",
    ".media-settings .join-call button",
    ".media-settings .action-button.join-call",
    ".top-bar button.join-call",
    ".top-bar .join-call .start-call-button--split",
    ".top-bar .join-call button",
    "#call_button",
    "button.join-call",
    "[class*=\"join-call\"] button",
    ".join-call .start-call-button--split",
    ".join-call button",
];
const NC_MEDIA_JOIN_SELECTORS: &[&str] = &[
    ".media-settings button.join-call",
    ".media-settings .join-call .start-call-button--split",
    ".media-settings .join-call button",
    ".media-settings .action-button.join-call",
    ".media-settings #call_button",
];
const NC_JOIN_LABELS: &[&str] = &[
    "Join call",
    "Start call",
    "Присоединиться к звонку",
    "Присоединиться к вызову",
    "Начать звонок",
    "Начать вызов",
    "Подключиться к звонку",
    "Подключиться к вызову",
];
const NC_MIC_ON_LABELS: &[&str] = &[
    "Mute audio",
    "Mute audio (M)",
    "Отключить звук",
    "Отключить звук (M)",
    "Выключить микрофон",
    "Выключить микрофон (M)",
];
const NC_MIC_OFF_LABELS: &[&str] = &[
    "Unmute audio",
    "Unmute audio (M)",
    "Включить звук",
    "Включить звук (M)",
    "Включить микрофон",
    "Включить микрофон (M)",
];
const NC_MIC_SELECTORS: &[&str] = &[
    ".local-audio-control-wrapper button.audio-control-button",
    ".local-audio-control-wrapper button",
];
const NC_VIDEO_ON_LABELS: &[&str] = &[
    "Disable video",
    "Disable video (V)",
    "Отключить видео",
    "Отключить видео (V)",
];
const NC_VIDEO_OFF_LABELS: &[&str] = &[
    "Enable video",
    "Enable video (V)",
    "Включить видео",
    "Включить видео (V)",
];
const NC_VIDEO_SELECTORS: &[&str] = &[
    ".local-video-control-wrapper button.video-control-button",
    ".local-video-control-wrapper button",
];
const NC_BLOCKERS: &[&str] = &[
    "Conversation not found",
    "This conversation does not exist",
    "The conversation you are looking for does not exist",
    "Guests are not allowed to join this conversation",
    "You are not allowed to join this conversation",
    "You are not allowed to join this call",
    "You have been removed from this conversation",
    "You were removed from this conversation",
    "Разговор не найден",
    "Обсуждение не найдено",
    "Этот разговор не существует",
    "Это обсуждение не существует",
    "Гостям не разрешено присоединяться к этому обсуждению",
    "Вам не разрешено присоединиться к этому разговору",
    "Вам не разрешено присоединиться к этому звонку",
    "Вас удалили из этого разговора",
];
const NC_PASSWORD_TEXTS: &[&str] = &[
    "This conversation is password-protected",
    "Это обсуждение защищено паролем",
    "Этот разговор защищён паролем",
    "Этот разговор защищен паролем",
    "The password is wrong",
    "Неверный пароль",
];
const NC_END_TEXTS: &[&str] = &[
    "You have left the call",
    "You left the call",
    "You can rejoin the call or close this page.",
    "Rejoin call",
    "Call ended",
    "The call has ended",
    "Call has ended",
    "This call has just ended",
    "You were removed from this call",
    "You have been removed from this conversation",
    "Вы покинули звонок",
    "Вы покинули вызов",
    "Вызов завершён",
    "Вызов завершен",
    "Вы можете снова присоединиться к звонку или закрыть эту страницу.",
    "Присоединиться к звонку снова",
    "Звонок завершён",
    "Звонок завершен",
    "Звонок только что завершился",
    "Вас удалили из этого разговора",
    "Вы были удалены из разговора",
];

fn is_microsoft_login_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    matches!(
        h.as_str(),
        "login.microsoftonline.com" | "login.live.com" | "login.microsoft.com" | "account.live.com"
    ) || h.ends_with(".login.microsoftonline.com")
}

/// Символы, которые Teams не принимает в имени гостя (кнопка «Join now» остаётся неактивной).
pub fn teams_display_name_disallowed(name: &str) -> Vec<char> {
    name.chars()
        .filter(|c| !(c.is_alphanumeric() || *c == ' ' || "-'._@".contains(*c)))
        .collect()
}

fn eval_any_text(sess: &mut Session, needles: &[&str]) -> Option<String> {
    match sess.try_eval(&e_any_text(needles)) {
        Some(Value::String(s)) if !s.is_empty() => Some(s),
        _ => None,
    }
}

fn eval_click_like(sess: &mut Session, selectors: &[&str], labels: &[&str]) -> String {
    match sess.try_eval(&e_click_like(selectors, labels)) {
        Some(Value::String(s)) => s,
        _ => "missing".to_string(),
    }
}

fn eval_has_like(sess: &mut Session, selectors: &[&str], labels: &[&str]) -> bool {
    sess.try_eval(&e_has_like(selectors, labels))
        .map(|v| truthy(&v))
        .unwrap_or(false)
}

fn eval_press_enter(sess: &mut Session, selectors: &[&str]) -> bool {
    sess.try_eval(&e_press_enter(selectors))
        .map(|v| truthy(&v))
        .unwrap_or(false)
}

pub fn reason_label(reason: &str) -> &'static str {
    match reason {
        "meeting_ended" => "встреча завершена или бот покинул её",
        "all_participants_left" => "все участники вышли",
        "no_participants" => "никто так и не подключился",
        "max_duration" => "достигнут лимит длительности записи",
        "signal" => "остановлено по сигналу",
        "browser_closed" => "браузер закрыт",
        "error" => "ошибка",
        "join_failed" => "не удалось подключиться",
        "waiting_room_timeout" => "не дождались входа из зала ожидания",
        _ => "неизвестная причина",
    }
}

// ---------------------------------------------------------------------------------------------
// JavaScript-помощники для работы с DOM (выполняются в основном фрейме и обходят same-origin iframe)
// ---------------------------------------------------------------------------------------------

const PRELUDE: &str = r#"function(){
  function docs() {
    const out = [document];
    const visit = function(doc) {
      let frames;
      try { frames = doc.querySelectorAll('iframe'); } catch (e) { return; }
      for (const f of frames) {
        let d = null;
        try { d = f.contentDocument; } catch (e) {}
        if (d && d.documentElement && out.indexOf(d) === -1) { out.push(d); visit(d); }
      }
    };
    visit(document);
    return out;
  }
  function shown(el) {
    if (!el || !el.getBoundingClientRect) return false;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    const view = el.ownerDocument.defaultView;
    for (let n = el; n; n = n.parentElement) {
      const s = view.getComputedStyle(n);
      if (s.display === 'none' || s.visibility === 'hidden' || Number(s.opacity) === 0) return false;
    }
    return true;
  }
  function firstVisible(selectors) {
    for (const sel of selectors) {
      for (const doc of docs()) {
        let list;
        try { list = doc.querySelectorAll(sel); } catch (e) { continue; }
        for (const el of list) if (shown(el)) return el;
      }
    }
    return null;
  }
  function findControl(selectors, labels) {
    const el = firstVisible(selectors || []);
    if (el) return el;
    for (const pass = 0; pass < 2; pass++) {
      for (const label of (labels || [])) {
        for (const doc of docs()) {
          let list; try { list = doc.querySelectorAll('button, [role="button"], a'); } catch (e) { continue; }
          for (const b of list) {
            if (!shown(b)) continue;
            const t = pass === 0 ? (b.textContent || '').trim() : (b.getAttribute('title') || '').trim();
            if (t === label) return b;
          }
        }
      }
    }
    return null;
  }
  function infoControl(selectors, labels) {
    const el = findControl(selectors, labels);
    if (!el) return null;
    return { text: (el.textContent || '').trim().slice(0, 80), testid: el.getAttribute('data-testid') || '', title: el.getAttribute('title') || '' };
  }
  function clickControl(selectors, labels) {
    const el = findControl(selectors, labels);
    if (!el) return false;
    try { el.scrollIntoView({ block: 'center' }); } catch (e) {}
    el.click();
    return true;
  }
  function hasControl(selectors, labels) { return !!findControl(selectors, labels); }
  function fillFirst(selectors, value) {
    const el = firstVisible(selectors);
    if (!el) return false;
    try { el.focus(); } catch (e) {}
    const view = el.ownerDocument.defaultView;
    const proto = view.HTMLInputElement && view.HTMLInputElement.prototype;
    const desc = proto && Object.getOwnPropertyDescriptor(proto, 'value');
    if (desc && desc.set) desc.set.call(el, value); else el.value = value;
    el.dispatchEvent(new view.Event('input', { bubbles: true }));
    el.dispatchEvent(new view.Event('change', { bubbles: true }));
    return true;
  }
  function clickExactButton(labels) {
    for (const doc of docs()) {
      for (const label of labels) {
        let buttons;
        try { buttons = doc.querySelectorAll('button, [role="button"]'); } catch (e) { continue; }
        for (const b of buttons) {
          if (shown(b) && (b.textContent || '').trim() === label) { b.click(); return label; }
        }
      }
    }
    return null;
  }
  function allText() {
    return docs().map(function(d) { try { return d.body ? d.body.innerText : ''; } catch (e) { return ''; } }).join('\n');
  }
  function visibleText(needle) { return allText().indexOf(needle) !== -1; }
  function visibleAnyText(needles) {
    const hay = allText().toLowerCase();
    for (const needle of (needles || [])) {
      const n = String(needle || '').toLowerCase();
      if (n && hay.indexOf(n) !== -1) return needle;
    }
    return null;
  }
  function normText(s) { return String(s == null ? '' : s).replace(/\s+/g, ' ').trim().toLowerCase(); }
  function labelMatches(value, label) {
    const v = normText(value);
    const l = normText(label);
    if (!v || !l) return false;
    if (v === l) return true;
    if (v.indexOf(l) === 0) {
      const next = v.charAt(l.length);
      if (' ([:—-·'.indexOf(next) !== -1) return true;
    }
    return false;
  }
  function attrTexts(el) {
    const out = [];
    try { out.push(el.textContent || ''); } catch (e) {}
    for (const a of ['aria-label', 'title', 'data-tooltip', 'value']) {
      try { const v = el.getAttribute(a); if (v) out.push(v); } catch (e) {}
    }
    return out;
  }
  function matchesLabels(el, labels) {
    for (const label of (labels || [])) {
      for (const t of attrTexts(el)) if (labelMatches(t, label)) return true;
    }
    return false;
  }
  function findLike(selectors, labels) {
    const bySel = firstVisible(selectors || []);
    if (bySel) return bySel;
    const query = 'button, [role="button"], [role="radio"], [role="switch"], [role="menuitem"], [role="option"], input, label';
    for (const label of (labels || [])) {
      for (const doc of docs()) {
        let list; try { list = doc.querySelectorAll(query); } catch (e) { continue; }
        for (const el of list) {
          if (!shown(el)) continue;
          if (matchesLabels(el, [label])) return el;
        }
      }
    }
    return null;
  }
  function hasLike(selectors, labels) { return !!findLike(selectors, labels); }
  function infoLike(selectors, labels) {
    const el = findLike(selectors, labels);
    if (!el) return null;
    let disabled = false;
    try { disabled = !!(el.disabled || el.getAttribute('aria-disabled') === 'true'); } catch (e) {}
    return {
      text: (el.textContent || '').trim().slice(0, 80),
      testid: el.getAttribute('data-testid') || el.getAttribute('data-tid') || '',
      title: el.getAttribute('title') || el.getAttribute('aria-label') || '',
      disabled: disabled,
    };
  }
  function clickLike(selectors, labels) {
    const el = findLike(selectors, labels);
    if (!el) return 'missing';
    let disabled = false;
    try { disabled = !!(el.disabled || el.getAttribute('aria-disabled') === 'true'); } catch (e) {}
    if (disabled) return 'disabled';
    try { el.scrollIntoView({ block: 'center' }); } catch (e) {}
    try { el.click(); } catch (e) { return 'error'; }
    return 'clicked';
  }
  function pressEnter(selectors) {
    const el = firstVisible(selectors || []);
    if (!el) return false;
    try { el.focus(); } catch (e) {}
    try {
      const view = el.ownerDocument.defaultView || root;
      const opts = { key: 'Enter', code: 'Enter', keyCode: 13, which: 13, charCode: 13, bubbles: true, cancelable: true };
      const ev = view.KeyboardEvent ? new view.KeyboardEvent('keydown', opts) : new view.Event('keydown', { bubbles: true, cancelable: true });
      if (!('key' in ev) || ev.key !== 'Enter') {
        try { Object.defineProperty(ev, 'key', { value: 'Enter' }); } catch (e) {}
      }
      el.dispatchEvent(ev);
      try {
        const up = view.KeyboardEvent ? new view.KeyboardEvent('keyup', opts) : new view.Event('keyup', { bubbles: true });
        el.dispatchEvent(up);
      } catch (e) {}
      return true;
    } catch (e) { return false; }
  }
  function statusAll() {
    const res = { found: false, inCall: false, participants: [], speakingIds: [], tracks: [], frames: 0, ctxState: null, ctxSampleRate: null, audioErrors: 0, lastError: null };
    const seen = new Set();
    for (const doc of docs()) {
      let win; try { win = doc.defaultView; } catch (e) { continue; }
      let st = null; try { st = win && win.__tmBot && win.__tmBot.status ? win.__tmBot.status() : null; } catch (e) {}
      if (!st) continue;
      res.found = true;
      if (st.inCall) { res.inCall = true; res.participants = st.participants || []; res.speakingIds = st.speakingIds || []; }
      for (const t of (st.tracks || [])) { if (!seen.has(t.id)) { seen.add(t.id); res.tracks.push(t); } }
      res.frames += st.frames || 0;
      if (st.ctxState) { res.ctxState = st.ctxState; res.ctxSampleRate = st.ctxSampleRate; }
      res.audioErrors += st.audioErrors || 0;
      if (st.lastError) res.lastError = st.lastError;
    }
    return res;
  }
  function stopAll() {
    let any = false;
    for (const doc of docs()) {
      try { const w = doc.defaultView; if (w && w.__tmBot && w.__tmBot.stop) { w.__tmBot.stop(); any = true; } } catch (e) {}
    }
    return any;
  }
  function dumpButtons() {
    const out = [];
    for (const doc of docs()) {
      let list; try { list = doc.querySelectorAll('button, [role="button"], a[role="button"]'); } catch (e) { continue; }
      for (const el of list) {
        if (!shown(el)) continue;
        out.push({ text: (el.textContent || '').trim().slice(0, 60), testid: el.getAttribute('data-testid') || '', title: el.getAttribute('title') || el.getAttribute('aria-label') || '' });
        if (out.length >= 60) return out;
      }
    }
    return out;
  }
  return { docs, shown, firstVisible, findControl, infoControl, clickControl, hasControl, fillFirst, clickExactButton, allText, visibleText, visibleAnyText, findLike, hasLike, infoLike, clickLike, pressEnter, statusAll, stopAll, dumpButtons };
}()"#;

fn js_arr(items: &[&str]) -> String {
    serde_json::to_string(items).unwrap_or_else(|_| "[]".to_string())
}

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn e_click(selectors: &[&str], labels: &[&str]) -> String {
    format!("_h.clickControl({}, {})", js_arr(selectors), js_arr(labels))
}
fn e_info(selectors: &[&str], labels: &[&str]) -> String {
    format!("_h.infoControl({}, {})", js_arr(selectors), js_arr(labels))
}
fn e_has(selectors: &[&str], labels: &[&str]) -> String {
    format!("_h.hasControl({}, {})", js_arr(selectors), js_arr(labels))
}
fn e_text(needle: &str) -> String {
    format!("_h.visibleText({})", js_str(needle))
}
fn e_any_text(needles: &[&str]) -> String {
    format!("_h.visibleAnyText({})", js_arr(needles))
}
fn e_click_like(selectors: &[&str], labels: &[&str]) -> String {
    format!("_h.clickLike({}, {})", js_arr(selectors), js_arr(labels))
}
fn e_press_enter(selectors: &[&str]) -> String {
    format!("_h.pressEnter({})", js_arr(selectors))
}
fn e_has_like(selectors: &[&str], labels: &[&str]) -> String {
    format!("_h.hasLike({}, {})", js_arr(selectors), js_arr(labels))
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

// ---------------------------------------------------------------------------------------------
// Опции и ошибки
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub url: String,
    pub name: String,
    pub out_dir: PathBuf,
    pub headed: bool,
    pub debug: bool,
    pub browser: Option<PathBuf>,
    pub max_duration_sec: f64,
    pub alone_timeout_sec: f64,
    pub empty_timeout_sec: f64,
    pub waiting_room_timeout_sec: f64,
    pub join_timeout_sec: f64,
    pub allow_local: bool,
    pub extra_browser_args: Vec<String>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            name: "Бот-секретарь".to_string(),
            out_dir: PathBuf::from("sessions"),
            headed: false,
            debug: false,
            browser: None,
            max_duration_sec: 6.0 * 3600.0,
            alone_timeout_sec: 45.0,
            empty_timeout_sec: 600.0,
            waiting_room_timeout_sec: 300.0,
            join_timeout_sec: 60.0,
            allow_local: false,
            extra_browser_args: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub struct RunOutcome {
    pub session_dir: PathBuf,
    pub meta: Value,
}

#[derive(Debug)]
pub struct RunError {
    pub message: String,
    pub session_dir: Option<PathBuf>,
    pub meta: Option<Value>,
    pub reason: String,
}

pub fn validate_meeting_url(raw: &str, allow_local: bool) -> Result<String, String> {
    let u = url::Url::parse(raw.trim()).map_err(|_| format!("Некорректная ссылка: {raw}"))?;
    if u.scheme() != "http" && u.scheme() != "https" {
        return Err(format!("Неподдерживаемый протокол ссылки: {}", u.scheme()));
    }
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    let platform = platform_from_url(raw);
    let ok = ALLOWED_HOSTS.contains(&host.as_str())
        || TEAMS_HOSTS.contains(&host.as_str())
        || platform == Platform::Nextcloud
        || (allow_local && is_local_host(&host));
    if !ok {
        return Err(format!(
            "Неизвестный хост {host}; ожидается ссылка Яндекс Телемоста, Microsoft Teams или Nextcloud Talk"
        ));
    }
    let room = room_from_url(raw);
    if room.is_empty() {
        return Err(format!(
            "Ссылка не похожа на ссылку встречи Яндекс Телемоста (/j/<номер>), Microsoft Teams (/l/meetup-join/…, /meet/<номер>) или Nextcloud Talk (/call/<токен>): {raw}"
        ));
    }
    Ok(u.to_string())
}

pub fn room_from_url(raw: &str) -> String {
    let Ok(u) = url::Url::parse(raw.trim()) else {
        return String::new();
    };
    match platform_from_url(raw) {
        Platform::Telemost => telemost_room_from_url(&u),
        Platform::Teams => teams_room_from_url(&u),
        Platform::Nextcloud => {
            let token = nextcloud_token_from_path(u.path());
            if token.is_empty() {
                String::new()
            } else {
                format!("nextcloud_{token}")
            }
        }
    }
}

fn telemost_room_from_url(u: &url::Url) -> String {
    let path = u.path();
    let Some(rest) = path.strip_prefix("/j/") else {
        return String::new();
    };
    rest.chars().take_while(|c| c.is_ascii_digit()).collect()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn alnum_key(input: &str, max_len: usize) -> String {
    input
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(max_len)
        .collect()
}

/// Идентификатор встречи Teams из ссылки (`/meet/<id>`, `/l/meetup-join/<thread>/<n>`, launcher).
fn teams_room_from_url(u: &url::Url) -> String {
    let path = u.path();
    // Ссылка-лаунчер Teams: настоящая ссылка на встречу лежит в параметре url.
    if path.starts_with("/dl/launcher/") {
        for (k, v) in u.query_pairs() {
            if k.eq_ignore_ascii_case("url") || k.eq_ignore_ascii_case("meetingUrl") {
                let nested = room_from_url(&v);
                if !nested.is_empty() {
                    return nested;
                }
            }
        }
    }
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    for i in 0..segments.len() {
        match segments[i].to_ascii_lowercase().as_str() {
            "meet" => {
                if let Some(seg) = segments.get(i + 1) {
                    let key = alnum_key(&percent_decode(seg), 32);
                    if !key.is_empty() {
                        return key;
                    }
                }
            }
            "meetup-join" => {
                if let Some(seg) = segments.get(i + 1) {
                    let decoded = percent_decode(seg);
                    let lower = decoded.to_ascii_lowercase();
                    let core = match lower.find("meeting_") {
                        Some(pos) => &decoded[pos + "meeting_".len()..],
                        None => decoded.as_str(),
                    };
                    let core = core.split(['@', '?', '&', '#']).next().unwrap_or(core);
                    let key = alnum_key(core, 24);
                    if !key.is_empty() {
                        return format!("teams_{key}");
                    }
                    let fallback = alnum_key(&decoded, 24);
                    if !fallback.is_empty() {
                        return format!("teams_{fallback}");
                    }
                }
            }
            "light-meetings" => {
                for (k, v) in u.query_pairs() {
                    let kl = k.to_ascii_lowercase();
                    if kl == "id" || kl == "meetingid" || kl == "joinid" || kl == "url" {
                        let key = alnum_key(&percent_decode(&v), 32);
                        if !key.is_empty() {
                            return key;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    String::new()
}

/// Для Teams добавляем webjoin=true, чтобы ссылка гарантированно открывалась в браузере, а не в приложении.
fn navigation_url(raw: &str, platform: Platform) -> String {
    if platform != Platform::Teams {
        return raw.to_string();
    }
    let Ok(mut u) = url::Url::parse(raw.trim()) else {
        return raw.to_string();
    };
    let has_webjoin = u.query_pairs().any(|(k, _)| k.eq_ignore_ascii_case("webjoin"));
    if !has_webjoin {
        let mut pairs: Vec<(String, String)> = u
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.push(("webjoin".to_string(), "true".to_string()));
        u.query_pairs_mut().clear().extend_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    u.to_string()
}

// ---------------------------------------------------------------------------------------------
// Сессия браузера: CDP + recorder + лог
// ---------------------------------------------------------------------------------------------

struct Session<'a> {
    cdp: Cdp,
    recorder: SessionRecorder,
    log: &'a mut dyn FnMut(&str),
}

impl Session<'_> {
    fn eval(&mut self, expr: &str) -> Result<Value, String> {
        let js = format!("(() => {{ const _h = {prelude}; return ({expr}); }})()", prelude = PRELUDE, expr = expr);
        let res = self.cdp.call(
            "Runtime.evaluate",
            json!({"expression": js, "returnByValue": true, "awaitPromise": true}),
            EVAL_TIMEOUT,
        )?;
        if let Some(exc) = res.get("exceptionDetails") {
            let msg = exc
                .pointer("/exception/description")
                .and_then(|v| v.as_str())
                .or_else(|| exc.get("text").and_then(|v| v.as_str()))
                .unwrap_or("ошибка JavaScript");
            return Err(format!("JS: {msg}"));
        }
        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    /// Выполнить JS, ошибки (например, навигация вкладки) считаем временными.
    fn try_eval(&mut self, expr: &str) -> Option<Value> {
        self.eval(expr).ok()
    }

    fn handle_event(&mut self, ev: &Value) {
        let method = ev.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let Some(params) = ev.get("params") else { return };
        match method {
            // Биндинги (window.__tmBotOnAudio / __tmBotOnEvent) добавляем в каждый новый default-контекст:
            // без этого они появляются только в уже существовавших контекстах, а iframe звонка создаётся позже.
            "Runtime.executionContextCreated" => {
                let ctx = params.get("context").cloned().unwrap_or(Value::Null);
                let is_default = ctx.pointer("/auxData/isDefault").and_then(|v| v.as_bool()).unwrap_or(false);
                if is_default {
                    if let Some(id) = ctx.get("id").and_then(|v| v.as_i64()) {
                        for name in ["__tmBotOnAudio", "__tmBotOnEvent"] {
                            let _ = self.cdp.call(
                                "Runtime.addBinding",
                                json!({"name": name, "executionContextId": id}),
                                Duration::from_secs(3),
                            );
                        }
                    }
                }
                return;
            }
            "Runtime.bindingCalled" => {}
            _ => return,
        }
        // CDP-биндинг принимает один строковый аргумент и присылает его в payload как есть.
        let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let payload = params.get("payload").and_then(|v| v.as_str()).unwrap_or("");
        match name {
            "__tmBotOnEvent" => {
                if let Some(msg) = self.recorder.on_event_json(payload) {
                    (self.log)(&msg);
                }
            }
            "__tmBotOnAudio" => {
                // payload — JSON-массив: [trackId, frameIndex, frameStartMs, rms, base64pcm]
                let Ok(args) = serde_json::from_str::<Value>(payload) else { return };
                let Some(a) = args.as_array() else { return };
                let track_id = a.first().and_then(|v| v.as_str()).unwrap_or("");
                let frame_index = a.get(1).and_then(|v| v.as_u64()).unwrap_or(0);
                let frame_start = a.get(2).and_then(|v| v.as_f64()).unwrap_or(0.0);
                let rms = a.get(3).and_then(|v| v.as_f64()).unwrap_or(0.0);
                let b64 = a.get(4).and_then(|v| v.as_str()).unwrap_or("");
                let bytes = crate::recorder::decode_base64(b64);
                self.recorder.on_audio(track_id, frame_index, frame_start, rms, &bytes);
            }
            _ => {}
        }
    }

    /// Обработать все уже накопившиеся события CDP.
    fn drain(&mut self) {
        while let Some(ev) = self.cdp.wait_event(Duration::ZERO) {
            self.handle_event(&ev);
        }
    }

    /// Ждать в течение dur, обрабатывая приходящие события (аудиокадры и т.п.).
    fn pump(&mut self, dur: Duration) {
        let deadline = Instant::now() + dur;
        loop {
            self.drain();
            let now = Instant::now();
            if now >= deadline || self.cdp.closed {
                break;
            }
            let step = (deadline - now).min(ms(100));
            if let Some(ev) = self.cdp.wait_event(step) {
                self.handle_event(&ev);
            }
        }
    }
}

fn find_browser_with_hint(explicit: Option<&std::path::Path>) -> Result<PathBuf, String> {
    find_browser(explicit)
}

fn setup_page(sess: &mut Session, url: &str, opts: &RunOptions, platform: Platform) -> Result<(), String> {
    sess.cdp.call("Runtime.enable", json!({}), EVAL_TIMEOUT)?;
    sess.cdp.call("Page.enable", json!({}), EVAL_TIMEOUT)?;
    for name in ["__tmBotOnAudio", "__tmBotOnEvent"] {
        sess.cdp.call("Runtime.addBinding", json!({"name": name}), EVAL_TIMEOUT)?;
    }
    let cfg = json!({
        "sampleRate": SAMPLE_RATE,
        "chunkSamples": CHUNK_SAMPLES,
        "selfName": opts.name,
        "pollMs": 250,
        "heartbeatMs": 5000,
        "debug": opts.debug,
        "platform": platform.as_str(),
    });
    let init = format!(
        "window.__tmBotConfig = {cfg};\n{}",
        include_str!("../assets/capture-init.js")
    );
    sess.cdp.call(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({"source": init}),
        EVAL_TIMEOUT,
    )?;
    let nav_url = navigation_url(url, platform);
    sess.cdp.call("Page.navigate", json!({"url": nav_url}), EVAL_TIMEOUT)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Сценарий подключения
// ---------------------------------------------------------------------------------------------

type StepResult<T> = Result<T, (String, &'static str)>;

struct MediaSwitch<'a> {
    what: &'a str,
    already_text: &'a str,
    done_text: &'a str,
    on: &'a [&'a str],
    off: &'a [&'a str],
    init: &'a [&'a str],
    critical: bool,
}

fn log_msg(sess: &mut Session, msg: &str) {
    (sess.log)(msg);
}

fn switch_off(sess: &mut Session, m: &MediaSwitch) -> StepResult<bool> {
    let ready_selectors: Vec<&str> = m.on.iter().chain(m.off.iter()).cloned().collect();
    let deadline = Instant::now() + ms(MEDIA_READY_TIMEOUT_MS);
    let mut ready = false;
    while Instant::now() < deadline {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем".to_string(), "signal"));
        }
        sess.drain();
        if sess.try_eval(&e_has(&ready_selectors, &[])).map(|v| truthy(&v)).unwrap_or(false) {
            ready = true;
            break;
        }
        // Спиннер инициализации ещё на месте? Если элемент не найден вовсе — считаем, что кнопка готова.
        let initializing = sess
            .try_eval(&e_has(m.init, &[]))
            .map(|v| truthy(&v))
            .unwrap_or(true);
        if !initializing {
            ready = true;
            break;
        }
        sess.pump(ms(300));
    }
    if !ready {
        log_msg(
            sess,
            &format!(
                "Внимание: кнопка «{}» так и не инициализировалась за {} с",
                m.what,
                MEDIA_READY_TIMEOUT_MS / 1000
            ),
        );
    }
    for _attempt in 0..3 {
        if sess.try_eval(&e_has(m.on, &[])).map(|v| truthy(&v)).unwrap_or(false) {
            log_msg(sess, m.already_text);
            return Ok(true);
        }
        let clicked = sess.try_eval(&e_click(m.off, &[])).map(|v| truthy(&v)).unwrap_or(false);
        if clicked {
            sess.pump(ms(500));
            if sess.try_eval(&e_has(m.on, &[])).map(|v| truthy(&v)).unwrap_or(false) {
                log_msg(sess, m.done_text);
                return Ok(true);
            }
        } else {
            sess.pump(ms(400));
        }
    }
    let gender = if m.what == "камера" { "а" } else { "" };
    log_msg(
        sess,
        &format!("Внимание: не удалось подтвердить, что «{}» выключен{gender} до входа", m.what),
    );
    if m.critical {
        return Err((
            "Не удалось выключить микрофон до входа — не подключаемся, чтобы не отправлять в встречу лишний звук"
                .to_string(),
            "join_failed",
        ));
    }
    Ok(false)
}

fn get_status(sess: &mut Session) -> Option<Value> {
    let st = sess.try_eval("_h.statusAll()")?;
    if st.is_object() {
        Some(st)
    } else {
        None
    }
}

fn st_in_call(st: &Value) -> bool {
    st.get("inCall").and_then(|v| v.as_bool()).unwrap_or(false)
}
fn st_participants(st: &Value) -> &[Value] {
    st.get("participants").and_then(|v| v.as_array()).map(|v| v.as_slice()).unwrap_or(&[])
}
fn st_tracks(st: &Value) -> &[Value] {
    st.get("tracks").and_then(|v| v.as_array()).map(|v| v.as_slice()).unwrap_or(&[])
}
fn st_frames(st: &Value) -> u64 {
    st.get("frames").and_then(|v| v.as_u64()).unwrap_or(0)
}
fn active_track_count(st: &Value) -> usize {
    st_tracks(st)
        .iter()
        .filter(|t| t.get("ended").and_then(|v| v.as_bool()) != Some(true))
        .count()
}

fn detect_end_screen(sess: &mut Session, platform: Platform) -> Option<&'static str> {
    if platform == Platform::Telemost {
        if let Some(href) = sess.try_eval("location.href").and_then(|v| v.as_str().map(|s| s.to_string())) {
            if !href.contains("/j/") && href.contains("telemost.yandex") {
                return Some("meeting_ended");
            }
        }
    }
    let texts: &[&str] = match platform {
        Platform::Telemost => END_TEXTS,
        Platform::Teams => END_TEXTS_TEAMS,
        Platform::Nextcloud => NC_END_TEXTS,
    };
    if eval_any_text(sess, texts).is_some() {
        return Some("meeting_ended");
    }
    if platform == Platform::Telemost
        && sess
            .try_eval(&e_has(&[], END_BUTTON_LABELS))
            .map(|v| truthy(&v))
            .unwrap_or(false)
    {
        return Some("meeting_ended");
    }
    None
}

fn dump_buttons(sess: &mut Session) {
    if let Some(Value::Array(items)) = sess.try_eval("_h.dumpButtons()") {
        let lines: Vec<String> = items
            .iter()
            .map(|b| {
                format!(
                    "  «{}» testid={} title={}",
                    b.get("text").and_then(|v| v.as_str()).unwrap_or(""),
                    b.get("testid").and_then(|v| v.as_str()).unwrap_or(""),
                    b.get("title").and_then(|v| v.as_str()).unwrap_or("")
                )
            })
            .collect();
        let msg = format!("Видимые кнопки ({}):\n{}", items.len(), lines.join("\n"));
        (sess.log)(&msg);
    }
}

/// Экран подключения: попапы → поле имени → выключение микрофона и камеры → «Подключиться».
fn prejoin_steps(sess: &mut Session, opts: &RunOptions) -> StepResult<()> {
    let start = Instant::now();
    let deadline = start + Duration::from_secs_f64(opts.join_timeout_sec.max(1.0));
    let mut found = false;
    while Instant::now() < deadline {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем до подключения к встрече".to_string(), "signal"));
        }
        if sess.try_eval(&e_click(ONBOARDING_SELECTORS, &[])).map(|v| truthy(&v)).unwrap_or(false) {
            log_msg(sess, "Закрыт онбординг-попап");
            sess.pump(ms(700));
            continue;
        }
        if sess.try_eval(&e_click(CONTINUE_SELECTORS, CONTINUE_LABELS)).map(|v| truthy(&v)).unwrap_or(false) {
            log_msg(sess, "Нажато «Продолжить в браузере»");
            sess.pump(ms(1500));
            continue;
        }
        if let Some(Value::String(label)) = sess.try_eval(&format!("_h.clickExactButton({})", js_arr(ACK_LABELS))) {
            log_msg(sess, &format!("Нажато «{label}»"));
            sess.pump(ms(500));
            continue;
        }
        if sess.try_eval(&e_info(JOIN_SELECTORS, JOIN_LABELS)).map(|v| v.is_object()).unwrap_or(false) {
            found = true;
            break;
        }
        for (text, message) in JOIN_BLOCKERS {
            if sess.try_eval(&e_text(text)).map(|v| truthy(&v)).unwrap_or(false) {
                return Err((message.to_string(), "join_failed"));
            }
        }
        sess.pump(ms(400));
    }
    if !found {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем до подключения к встрече".to_string(), "signal"));
        }
        if opts.debug {
            dump_buttons(sess);
        }
        return Err((
            format!(
                "Экран подключения не найден за {} с — возможно, изменился интерфейс Телемоста, ссылка недоступна или требуется вход в аккаунт",
                opts.join_timeout_sec
            ),
            "join_failed",
        ));
    }
    log_msg(sess, "Экран подключения найден");

    // Имя бота.
    let fill_expr = format!("_h.fillFirst({}, {})", js_arr(NAME_INPUT_SELECTORS), js_str(&opts.name));
    match sess.eval(&fill_expr) {
        Ok(v) if truthy(&v) => log_msg(sess, &format!("Введено имя: {}", opts.name)),
        Ok(_) => log_msg(sess, "Поле имени не найдено (возможно, вход уже под своим именем)"),
        Err(e) => log_msg(sess, &format!("Не удалось ввести имя: {e}")),
    }
    sess.pump(ms(300));

    // Микрофон и камера: кнопки на экране подключения появляются не сразу — сначала на их месте
    // спиннеры initializing-*-button (проверка устройств занимает несколько секунд). Ждём готовности
    // и только потом выключаем: иначе бот войдёт с включёнными фейковыми микрофоном и камерой и
    // отправит в встречу тестовый сигнал.
    switch_off(
        sess,
        &MediaSwitch {
            what: "микрофон",
            already_text: "Микрофон уже выключен",
            done_text: "Микрофон выключен",
            on: MIC_ON_SELECTORS,
            off: MIC_OFF_SELECTORS,
            init: MIC_INIT_SELECTORS,
            critical: true,
        },
    )?;
    switch_off(
        sess,
        &MediaSwitch {
            what: "камера",
            already_text: "Камера уже выключена",
            done_text: "Камера выключена",
            on: CAM_ON_SELECTORS,
            off: CAM_OFF_SELECTORS,
            init: CAM_INIT_SELECTORS,
            critical: false,
        },
    )?;

    // «Подключиться».
    let info = sess
        .eval(&e_info(JOIN_SELECTORS, JOIN_LABELS))
        .ok()
        .filter(|v| v.is_object())
        .ok_or_else(|| ("Кнопка подключения исчезла до нажатия".to_string(), "join_failed"))?;
    let label = info
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !sess.eval(&e_click(JOIN_SELECTORS, JOIN_LABELS)).map(|v| truthy(&v)).unwrap_or(false) {
        return Err(("Не удалось нажать кнопку подключения".to_string(), "join_failed"));
    }
    log_msg(
        sess,
        &format!(
            "Нажато «{}», ждём соединения…",
            if label.is_empty() { "Подключиться".to_string() } else { label }
        ),
    );
    sess.pump(ms(1500));
    Ok(())
}

fn teams_prejoin_ready(sess: &mut Session) -> bool {
    if eval_has_like(sess, TEAMS_NAME_SELECTORS, &[]) {
        return true;
    }
    if eval_has_like(sess, TEAMS_JOIN_SELECTORS, &["Join now", "Присоединиться сейчас"]) {
        return true;
    }
    if eval_has_like(sess, &[], TEAMS_MIC_ON_LABELS) || eval_has_like(sess, &[], TEAMS_MIC_OFF_LABELS) {
        return true;
    }
    if eval_has_like(sess, &[], TEAMS_CAM_ON_LABELS) || eval_has_like(sess, &[], TEAMS_CAM_OFF_LABELS) {
        return true;
    }
    false
}

fn teams_switch_off(
    sess: &mut Session,
    what: &str,
    on_labels: &[&str],
    off_labels: &[&str],
    critical: bool,
) -> StepResult<bool> {
    let cap = if what == "камера" { "Камера" } else { "Микрофон" };
    let gender = if what == "камера" { "а" } else { "" };
    let deadline = Instant::now() + ms(MEDIA_READY_TIMEOUT_MS);
    let mut ready = false;
    while Instant::now() < deadline {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем".to_string(), "signal"));
        }
        sess.drain();
        if eval_has_like(sess, &[], off_labels) {
            log_msg(sess, &format!("{cap} уже выключен{gender}"));
            return Ok(true);
        }
        if eval_has_like(sess, &[], on_labels) {
            ready = true;
            break;
        }
        sess.pump(ms(250));
    }
    if !ready {
        log_msg(
            sess,
            &format!("Внимание: кнопка управления ({what}) в Microsoft Teams не найдена"),
        );
        if critical {
            return Err((
                "Не удалось выключить микрофон до входа в Microsoft Teams — не подключаемся, чтобы не отправлять в встречу лишний звук"
                    .to_string(),
                "join_failed",
            ));
        }
        return Ok(false);
    }
    for _ in 0..3 {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем".to_string(), "signal"));
        }
        if eval_has_like(sess, &[], off_labels) {
            log_msg(sess, &format!("{cap} выключен{gender}"));
            return Ok(true);
        }
        let res = eval_click_like(sess, &[], on_labels);
        if res == "clicked" {
            sess.pump(ms(500));
            if eval_has_like(sess, &[], off_labels) {
                log_msg(sess, &format!("{cap} выключен{gender}"));
                return Ok(true);
            }
        } else {
            sess.pump(ms(400));
        }
    }
    log_msg(
        sess,
        &format!("Внимание: не удалось подтвердить, что «{what}» выключен{gender} до входа"),
    );
    if critical {
        return Err((
            "Не удалось выключить микрофон до входа в Microsoft Teams — не подключаемся, чтобы не отправлять в встречу лишний звук"
                .to_string(),
            "join_failed",
        ));
    }
    Ok(false)
}

fn teams_press_join(sess: &mut Session) -> StepResult<()> {
    let deadline = Instant::now() + ms(8000);
    let mut clicked = false;
    while Instant::now() < deadline {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем".to_string(), "signal"));
        }
        sess.drain();
        if eval_click_like(sess, &[], TEAMS_AV_MODAL_LABELS) == "clicked" {
            log_msg(sess, "Нажато «Продолжить без звука и видео»");
            sess.pump(ms(500));
            continue;
        }
        match eval_click_like(sess, TEAMS_JOIN_SELECTORS, TEAMS_JOIN_LABELS).as_str() {
            "clicked" => {
                clicked = true;
                break;
            }
            _ => sess.pump(ms(400)),
        }
    }
    if !clicked {
        if eval_has_like(sess, TEAMS_JOIN_SELECTORS, TEAMS_JOIN_LABELS) {
            return Err((
                "Кнопка подключения Microsoft Teams недоступна — проверьте имя бота (допустимы буквы, цифры, пробел и - ' . _ @)"
                    .to_string(),
                "join_failed",
            ));
        }
        return Err((
            "Не удалось нажать кнопку подключения Microsoft Teams".to_string(),
            "join_failed",
        ));
    }
    log_msg(sess, "Нажато «Присоединиться», ждём соединения…");
    sess.pump(ms(600));

    // После «Join now» Teams может показать окно «Продолжить без звука и видео?» — закрываем его
    // и при необходимости нажимаем «Join now» ещё раз.
    let mut rejoined = 0;
    for _ in 0..12 {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем".to_string(), "signal"));
        }
        sess.drain();
        if eval_click_like(sess, &[], TEAMS_AV_MODAL_LABELS) == "clicked" {
            log_msg(sess, "Подтверждено «Продолжить без звука и видео»");
            sess.pump(ms(500));
            if rejoined < 3 && eval_has_like(sess, TEAMS_JOIN_SELECTORS, TEAMS_JOIN_LABELS) {
                if eval_click_like(sess, TEAMS_JOIN_SELECTORS, TEAMS_JOIN_LABELS) == "clicked" {
                    rejoined += 1;
                    log_msg(sess, "Повторно нажато «Присоединиться»");
                    sess.pump(ms(700));
                }
            }
            continue;
        }
        if !eval_has_like(sess, TEAMS_JOIN_SELECTORS, TEAMS_JOIN_LABELS) {
            break;
        }
        sess.pump(ms(500));
    }
    sess.pump(ms(1000));
    Ok(())
}

/// Экран подключения Microsoft Teams: «Continue on this browser» → имя → камера/микрофон off →
/// «Computer audio» → «Join now» (+ окно подтверждения без звука/видео).
fn teams_prejoin_steps(sess: &mut Session, opts: &RunOptions) -> StepResult<()> {
    let start = Instant::now();
    let deadline = start + Duration::from_secs_f64(opts.join_timeout_sec.max(1.0));
    let mut found = false;
    while Instant::now() < deadline {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем до подключения к встрече".to_string(), "signal"));
        }
        if let Some(host) = sess
            .try_eval("location.hostname")
            .and_then(|v| v.as_str().map(|s| s.to_string()))
        {
            if is_microsoft_login_host(&host) {
                return Err((
                    "Ссылка ведёт на страницу входа Microsoft Teams. Бот подключается гостем — \
                     нужна ссылка на собрание, не требующая входа в аккаунт"
                        .to_string(),
                    "join_failed",
                ));
            }
        }
        if eval_click_like(sess, &[], TEAMS_AV_MODAL_LABELS) == "clicked" {
            log_msg(sess, "Нажато «Продолжить без звука и видео»");
            sess.pump(ms(500));
            continue;
        }
        if eval_click_like(sess, TEAMS_COOKIE_SELECTORS, TEAMS_COOKIE_LABELS) == "clicked" {
            log_msg(sess, "Приняты файлы cookie Microsoft");
            sess.pump(ms(500));
            continue;
        }
        if eval_click_like(sess, TEAMS_CONTINUE_SELECTORS, TEAMS_CONTINUE_LABELS) == "clicked" {
            log_msg(sess, "Нажато «Продолжить в этом браузере»");
            sess.pump(ms(1200));
            continue;
        }
        if let Some(text) = eval_any_text(sess, TEAMS_JOIN_BLOCKERS) {
            return Err((format!("Microsoft Teams сообщает: {text}"), "join_failed"));
        }
        if teams_prejoin_ready(sess) {
            found = true;
            break;
        }
        sess.pump(ms(400));
    }
    if !found {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем до подключения к встрече".to_string(), "signal"));
        }
        if opts.debug {
            dump_buttons(sess);
        }
        return Err((
            format!(
                "Экран подключения Microsoft Teams не найден за {} с — возможно, изменился интерфейс Teams, ссылка недоступна или требуется вход в аккаунт Microsoft",
                opts.join_timeout_sec
            ),
            "join_failed",
        ));
    }
    log_msg(sess, "Экран подключения Microsoft Teams найден");

    let fill_expr = format!("_h.fillFirst({}, {})", js_arr(TEAMS_NAME_SELECTORS), js_str(&opts.name));
    match sess.eval(&fill_expr) {
        Ok(v) if truthy(&v) => log_msg(sess, &format!("Введено имя: {}", opts.name)),
        Ok(_) => log_msg(sess, "Поле имени Teams не найдено (возможно, имя уже задано)"),
        Err(e) => log_msg(sess, &format!("Не удалось ввести имя: {e}")),
    }
    let disallowed = teams_display_name_disallowed(&opts.name);
    if !disallowed.is_empty() {
        let chars: String = disallowed.iter().collect();
        log_msg(
            sess,
            &format!(
                "Внимание: в имени бота есть символы, которые Teams не принимает ({chars}); \
                 допустимы буквы, цифры, пробел и - ' . _ @ — кнопка «Join now» может остаться неактивной"
            ),
        );
    }
    sess.pump(ms(300));

    teams_switch_off(
        sess,
        "камера",
        TEAMS_CAM_ON_LABELS,
        TEAMS_CAM_OFF_LABELS,
        false,
    )?;
    teams_switch_off(
        sess,
        "микрофон",
        TEAMS_MIC_ON_LABELS,
        TEAMS_MIC_OFF_LABELS,
        true,
    )?;

    if eval_click_like(sess, &[], TEAMS_COMPUTER_AUDIO_LABELS) == "clicked" {
        log_msg(sess, "Выбран источник звука «Computer audio»");
        sess.pump(ms(300));
    } else {
        log_msg(sess, "Переключатель «Computer audio» не найден — используется звук по умолчанию");
    }
    if eval_click_like(sess, &[], TEAMS_SPEAKER_ON_LABELS) == "clicked" {
        log_msg(sess, "Динамик включён (звук браузера заглушен флагом --mute-audio)");
        sess.pump(ms(200));
    }

    teams_press_join(sess)?;
    Ok(())
}

/// После входа в Teams убедиться, что микрофон выключен (на случай, если Teams включил его сам).
fn teams_after_join_mute(sess: &mut Session) {
    if eval_has_like(sess, &[], TEAMS_MIC_OFF_LABELS) {
        return;
    }
    if eval_has_like(sess, &[], TEAMS_MIC_ON_LABELS) {
        if eval_click_like(sess, &[], TEAMS_MIC_ON_LABELS) == "clicked" {
            sess.pump(ms(400));
            if eval_has_like(sess, &[], TEAMS_MIC_OFF_LABELS) {
                log_msg(sess, "Микрофон выключен после входа в Microsoft Teams");
            } else {
                log_msg(sess, "Внимание: после входа не удалось подтвердить выключение микрофона");
            }
        }
    }
}

const NC_TOP_JOIN_SELECTORS: &[&str] = &[
    ".top-bar button.join-call",
    ".top-bar .join-call .start-call-button--split",
    ".top-bar .join-call button",
    ".top-bar #call_button",
    "#call_button",
    "button.join-call",
    "[class*=\"join-call\"] button",
    ".join-call .start-call-button--split",
    ".join-call button",
];

/// Понятные ошибки для страниц Nextcloud, на которых Talk не может показать экран подключения:
/// редирект на вход, страница «не найдено», защита разговора паролем.
fn nextcloud_page_failure(sess: &mut Session) -> Option<String> {
    let path = sess
        .try_eval("location.pathname")
        .and_then(|v| v.as_str().map(|s| s.to_ascii_lowercase()))
        .unwrap_or_default();
    if path == "/login"
        || path.ends_with("/login")
        || path.contains("/login/")
        || path.contains("/login.php")
    {
        return Some(
            "Nextcloud перенаправил на страницу входа. Бот подключается только гостем — нужна публичная \
             гостевая ссылка вида https://<сервер>/call/<токен> (разговор должен быть публичным и \
             допускать гостей без входа в аккаунт Nextcloud)"
                .to_string(),
        );
    }
    if path.contains("not-found") {
        return Some(
            "Nextcloud Talk сообщает, что разговор не найден (проверьте ссылку и что разговор не удалён)"
                .to_string(),
        );
    }
    if eval_has_like(
        sess,
        &["#talk-guest-auth", "form.public-share__form input[name=\"password\"]"],
        &[],
    ) || eval_any_text(sess, NC_PASSWORD_TEXTS).is_some()
    {
        return Some(
            "Разговор Nextcloud Talk защищён паролем — бот не умеет вводить пароль. Снимите пароль с \
             публичной ссылки в настройках разговора Nextcloud Talk"
                .to_string(),
        );
    }
    if eval_has_like(sess, &["#user", "input[name=\"user\"]"], &[])
        && eval_has_like(sess, &["#password", "input[name=\"password\"]"], &[])
    {
        return Some(
            "Nextcloud показывает форму входа — нужна публичная гостевая ссылка /call/<токен> без \
             обязательной авторизации"
                .to_string(),
        );
    }
    None
}

fn nextcloud_page_diag(sess: &mut Session) -> String {
    let href = sess
        .try_eval("location.href")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    let title = sess
        .try_eval("document.title")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    let snippet = sess
        .try_eval("(document.body && document.body.innerText ? document.body.innerText.replace(/\\s+/g, ' ').trim().slice(0, 240) : '')")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    format!("Адрес: {href}; заголовок: «{title}»; текст на странице: «{snippet}»")
}

/// В Nextcloud Talk имя гостя вводится в модальном окне GuestWelcomeWindow (#textField + .submit-button),
/// затем нужно нажать «Join call» (иногда сначала открывается окно настроек устройств с той же кнопкой).
/// Если звонок уже идёт (conversation.hasCall), GuestWelcomeWindow не показывается — имя гостя тогда
/// вводится уже в окне настроек устройств (SetGuestUsername) перед нажатием «Join call».
fn nextcloud_prejoin_steps(sess: &mut Session, opts: &RunOptions) -> StepResult<()> {
    let start = Instant::now();
    let deadline = start + Duration::from_secs_f64(opts.join_timeout_sec.max(1.0));
    let mut found = false;
    let mut last_name_attempt: Option<Instant> = None;
    while Instant::now() < deadline {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем до подключения к встрече".to_string(), "signal"));
        }
        sess.drain();
        if let Some(msg) = nextcloud_page_failure(sess) {
            return Err((msg, "join_failed"));
        }
        if let Some(text) = eval_any_text(sess, NC_BLOCKERS) {
            return Err((format!("Nextcloud Talk сообщает: {text}"), "join_failed"));
        }
        // GuestWelcomeWindow определяется по кнопке подтверждения имени и/или полю имени
        // строго внутри модального окна — обычные input'ы страницы (поиск, чат и т.п.)
        // не должны приниматься за форму входа гостя.
        let guest_submit_visible = eval_has_like(sess, NC_SUBMIT_SELECTORS, NC_SUBMIT_LABELS);
        let guest_modal_input_visible = eval_has_like(sess, NC_GUEST_MODAL_NAME_SELECTORS, &[]);
        let guest_textfield_visible = eval_has_like(sess, &["#textField", ".modal__content #textField"], &[]);
        let guest_text_visible = eval_any_text(sess, NC_GUEST_TEXTS).is_some();
        if guest_submit_visible
            || guest_textfield_visible
            || (guest_modal_input_visible && guest_text_visible)
        {
            let due = last_name_attempt
                .as_ref()
                .map(|t| t.elapsed() > ms(2500))
                .unwrap_or(true);
            if due {
                let input_selectors: &[&str] = if guest_modal_input_visible {
                    NC_GUEST_MODAL_NAME_SELECTORS
                } else {
                    NC_NAME_SELECTORS
                };
                let fill_expr = format!(
                    "_h.fillFirst({}, {})",
                    js_arr(input_selectors),
                    js_str(&opts.name)
                );
                match sess.eval(&fill_expr) {
                    Ok(v) if truthy(&v) => log_msg(sess, &format!("Введено имя: {}", opts.name)),
                    Ok(_) => log_msg(sess, "Поле имени Nextcloud Talk не найдено"),
                    Err(e) => log_msg(sess, &format!("Не удалось ввести имя: {e}")),
                }
                // Vue обновляет состояние кнопки асинхронно: ждём, пока кнопка подтверждения
                // станет активной, и нажимаем. Если кнопка не найдена/неактивна — пробуем
                // подтвердить имя клавишей Enter (в GuestWelcomeWindow есть @keydown.enter).
                let mut submit_res = String::from("missing");
                let mut enter_sent = false;
                let mut accepted = false;
                for attempt in 0..30 {
                    submit_res = eval_click_like(sess, NC_SUBMIT_SELECTORS, NC_SUBMIT_LABELS);
                    if submit_res == "clicked" {
                        accepted = true;
                        break;
                    }
                    if !enter_sent && attempt >= 4 {
                        enter_sent = true;
                        if eval_press_enter(sess, input_selectors) {
                            log_msg(sess, "Подтверждаем имя клавишей Enter");
                        }
                    }
                    // Если окно ввода имени уже закрылось — считаем, что имя принято.
                    let modal_gone = !eval_has_like(sess, NC_SUBMIT_SELECTORS, NC_SUBMIT_LABELS)
                        && !eval_has_like(sess, NC_GUEST_MODAL_NAME_SELECTORS, &[]);
                    if modal_gone && attempt >= 2 {
                        accepted = true;
                        submit_res = "clicked".to_string();
                        break;
                    }
                    sess.pump(ms(100));
                }
                if accepted {
                    log_msg(sess, "Имя гостя отправлено");
                } else {
                    match submit_res.as_str() {
                        "disabled" => log_msg(
                            sess,
                            "Кнопка подтверждения имени Nextcloud Talk неактивна — поле имени не заполнилось",
                        ),
                        _ => {
                            let diag = nextcloud_page_diag(sess);
                            log_msg(
                                sess,
                                &format!("Кнопка подтверждения имени Nextcloud Talk не найдена. {diag}"),
                            );
                        }
                    }
                }
                last_name_attempt = Some(Instant::now());
                sess.pump(ms(700));
            } else {
                sess.pump(ms(400));
            }
            continue;
        }
        // Активный звонок (GuestWelcomeWindow не показывается): есть кнопка Join call
        // либо бот уже в звонке/зале ожидания. Имя гостя тогда вводится в окне настроек.
        if eval_has_like(sess, NC_JOIN_SELECTORS, NC_JOIN_LABELS)
            || eval_has_like(sess, &[".lobby"], &[])
            || eval_has_like(sess, &[".leave-call"], &[])
        {
            found = true;
            break;
        }
        sess.pump(ms(400));
    }
    if !found {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем до подключения к встрече".to_string(), "signal"));
        }
        if opts.debug {
            dump_buttons(sess);
        }
        let diag = nextcloud_page_diag(sess);
        return Err((
            format!(
                "Экран подключения Nextcloud Talk не найден за {} с — возможно, изменился интерфейс Talk, ссылка недоступна или требуется вход в аккаунт Nextcloud. {diag}",
                opts.join_timeout_sec
            ),
            "join_failed",
        ));
    }
    log_msg(sess, "Экран подключения Nextcloud Talk найден");

    // Нажимаем «Join call» (при показе настроек устройств — кнопку внутри них). Повторно не спамим.
    let deadline = Instant::now() + ms(15000);
    let mut clicked_top = false;
    let mut clicked_media = false;
    let mut media_fill_attempt: Option<Instant> = None;
    let mut media_name_logged = false;
    let mut media_disabled_logged = false;
    while Instant::now() < deadline {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем до подключения к встрече".to_string(), "signal"));
        }
        sess.drain();
        if let Some(msg) = nextcloud_page_failure(sess) {
            return Err((msg, "join_failed"));
        }
        if let Some(st) = get_status(sess) {
            if st_in_call(&st) {
                return Ok(());
            }
        }
        if eval_has_like(sess, &[".leave-call"], &[]) {
            return Ok(());
        }
        if eval_has_like(sess, &[".lobby"], &[]) {
            log_msg(sess, "Ожидание допуска в зале ожидания Nextcloud Talk…");
            return Ok(());
        }
        // Окно настроек устройств: если звонок уже идёт, здесь же вводится имя гостя
        // (SetGuestUsername), без него кнопка «Join call» остаётся неактивной.
        if eval_has_like(sess, &[".media-settings"], &[]) {
            let name_input_visible = eval_has_like(sess, NC_MEDIA_NAME_SELECTORS, &[]);
            let need_fill = name_input_visible
                && media_fill_attempt
                    .as_ref()
                    .map(|t| t.elapsed() > ms(1000))
                    .unwrap_or(true);
            if need_fill {
                let fill_expr = format!(
                    "_h.fillFirst({}, {})",
                    js_arr(NC_MEDIA_NAME_SELECTORS),
                    js_str(&opts.name)
                );
                if sess.eval(&fill_expr).ok().map(|v| truthy(&v)).unwrap_or(false) {
                    if !media_name_logged {
                        media_name_logged = true;
                        log_msg(sess, &format!("Введено имя гостя в настройках Nextcloud Talk: {}", opts.name));
                    }
                }
                media_fill_attempt = Some(Instant::now());
                sess.pump(ms(300));
                continue;
            }
            if eval_has_like(sess, NC_MEDIA_JOIN_SELECTORS, NC_JOIN_LABELS) && !clicked_media {
                match eval_click_like(sess, NC_MEDIA_JOIN_SELECTORS, NC_JOIN_LABELS).as_str() {
                    "clicked" => {
                        clicked_media = true;
                        log_msg(sess, "Нажато «Присоединиться к звонку» (настройки устройств)");
                        sess.pump(ms(1000));
                        continue;
                    }
                    "disabled" => {
                        if !media_disabled_logged {
                            media_disabled_logged = true;
                            log_msg(
                                sess,
                                "Кнопка «Join call» в настройках Nextcloud Talk неактивна (проверяем имя гостя)",
                            );
                        }
                    }
                    _ => {}
                }
            }
            sess.pump(ms(400));
            continue;
        }
        if !clicked_top && eval_has_like(sess, NC_TOP_JOIN_SELECTORS, NC_JOIN_LABELS) {
            if eval_click_like(sess, NC_TOP_JOIN_SELECTORS, NC_JOIN_LABELS) == "clicked" {
                clicked_top = true;
                log_msg(sess, "Нажато «Присоединиться к звонку», ждём соединения…");
                sess.pump(ms(1000));
                continue;
            }
        }
        sess.pump(ms(400));
    }
    if clicked_top || clicked_media {
        Ok(())
    } else {
        Err((
            "Не удалось нажать кнопку подключения Nextcloud Talk".to_string(),
            "join_failed",
        ))
    }
}

/// После входа в Nextcloud Talk убедиться, что микрофон (и камера) выключены.
fn nextcloud_ensure_media_off(sess: &mut Session) -> StepResult<()> {
    let mic_deadline = Instant::now() + ms(5000);
    let mut mic_state = 0u8; // 0 — неизвестно, 1 — выключен, 2 — включён
    while Instant::now() < mic_deadline {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Err(("Остановлено пользователем".to_string(), "signal"));
        }
        if eval_has_like(sess, &[], NC_MIC_OFF_LABELS) {
            mic_state = 1;
            break;
        }
        if eval_has_like(sess, &[], NC_MIC_ON_LABELS) {
            mic_state = 2;
            break;
        }
        sess.pump(ms(250));
    }
    if mic_state == 2 {
        if eval_click_like(sess, NC_MIC_SELECTORS, NC_MIC_ON_LABELS) != "clicked" {
            return Err((
                "Не удалось нажать «Выключить микрофон» после входа в Nextcloud Talk — останавливаем запись, чтобы не отправлять звук"
                    .to_string(),
                "join_failed",
            ));
        }
        sess.pump(ms(500));
        if eval_has_like(sess, &[], NC_MIC_OFF_LABELS) {
            log_msg(sess, "Микрофон выключен после входа в Nextcloud Talk");
        } else {
            return Err((
                "Не удалось подтвердить выключение микрофона после входа в Nextcloud Talk — останавливаем запись"
                    .to_string(),
                "join_failed",
            ));
        }
    } else if mic_state == 1 {
        log_msg(sess, "Микрофон выключен (Nextcloud Talk)");
    } else {
        log_msg(
            sess,
            "Внимание: не удалось определить состояние микрофона в Nextcloud Talk (он должен быть выключен настройками до входа)",
        );
    }

    if eval_has_like(sess, &[], NC_VIDEO_ON_LABELS) {
        if eval_click_like(sess, NC_VIDEO_SELECTORS, NC_VIDEO_ON_LABELS) == "clicked" {
            sess.pump(ms(400));
            if eval_has_like(sess, &[], NC_VIDEO_OFF_LABELS) {
                log_msg(sess, "Камера выключена (Nextcloud Talk)");
            } else {
                log_msg(sess, "Внимание: не удалось подтвердить выключение камеры в Nextcloud Talk");
            }
        }
    } else if eval_has_like(sess, &[], NC_VIDEO_OFF_LABELS) {
        log_msg(sess, "Камера уже выключена (Nextcloud Talk)");
    }
    Ok(())
}

/// Ждём подключения к звонку; Err — если не дождались (JoinError / WaitingRoomError).
fn wait_connected(sess: &mut Session, opts: &RunOptions, platform: Platform) -> StepResult<Value> {
    let clicked_at = Instant::now();
    let deadline = clicked_at + Duration::from_secs_f64(opts.waiting_room_timeout_sec.max(1.0));
    let mut retried = false;
    let mut last_wait_log = Instant::now();
    while Instant::now() < deadline && !STOP_REQUESTED.load(Ordering::Relaxed) {
        sess.pump(ms(1000));
        if sess.cdp.closed {
            return Err(("Браузер закрылся во время подключения".to_string(), "browser_closed"));
        }
        let Some(st) = get_status(sess) else { continue };
        if st_in_call(&st) || !st_tracks(&st).is_empty() {
            return Ok(st);
        }
        if platform == Platform::Teams {
            if let Some(text) = eval_any_text(sess, TEAMS_DENY_TEXTS) {
                return Err((
                    format!("Microsoft Teams отклонил вход в собрание: {text}"),
                    "join_failed",
                ));
            }
            if let Some(text) = eval_any_text(sess, TEAMS_JOIN_FAIL_TEXTS) {
                return Err((
                    format!("Microsoft Teams сообщает об ошибке подключения: {text}"),
                    "join_failed",
                ));
            }
        }
        if platform == Platform::Nextcloud {
            if let Some(msg) = nextcloud_page_failure(sess) {
                return Err((msg, "join_failed"));
            }
            if let Some(text) = eval_any_text(sess, NC_BLOCKERS) {
                return Err((format!("Nextcloud Talk сообщает: {text}"), "join_failed"));
            }
        }
        if !retried && clicked_at.elapsed() > ms(6000) {
            if platform == Platform::Teams {
                if eval_has_like(sess, TEAMS_JOIN_SELECTORS, TEAMS_JOIN_LABELS) {
                    retried = true;
                    if eval_click_like(sess, &[], TEAMS_AV_MODAL_LABELS) == "clicked" {
                        sess.pump(ms(400));
                    }
                    if eval_click_like(sess, TEAMS_JOIN_SELECTORS, TEAMS_JOIN_LABELS) == "clicked" {
                        log_msg(sess, "Кнопка подключения всё ещё на экране — пробуем нажать ещё раз");
                    }
                }
            } else if platform == Platform::Nextcloud {
                if eval_has_like(sess, NC_JOIN_SELECTORS, NC_JOIN_LABELS) {
                    retried = true;
                    if eval_click_like(sess, NC_JOIN_SELECTORS, NC_JOIN_LABELS) == "clicked" {
                        log_msg(sess, "Кнопка подключения всё ещё на экране — пробуем нажать ещё раз");
                    }
                }
            } else if sess.try_eval(&e_info(JOIN_SELECTORS, JOIN_LABELS)).map(|v| v.is_object()).unwrap_or(false) {
                retried = true;
                let _ = sess.try_eval(&e_click(JOIN_SELECTORS, JOIN_LABELS));
                log_msg(sess, "Кнопка подключения всё ещё на экране — пробуем нажать ещё раз");
            }
        }
        if last_wait_log.elapsed() >= Duration::from_secs(15) {
            last_wait_log = Instant::now();
            log_msg(sess, "Ожидание подключения (возможно, зал ожидания)…");
        }
    }
    if STOP_REQUESTED.load(Ordering::Relaxed) {
        return Err(("Остановлено пользователем до подключения к встрече".to_string(), "signal"));
    }
    if opts.debug {
        dump_buttons(sess);
    }
    let still_prejoin = match platform {
        Platform::Teams => eval_has_like(sess, TEAMS_JOIN_SELECTORS, TEAMS_JOIN_LABELS),
        Platform::Nextcloud => eval_has_like(sess, NC_JOIN_SELECTORS, NC_JOIN_LABELS),
        Platform::Telemost => sess
            .try_eval(&e_info(JOIN_SELECTORS, JOIN_LABELS))
            .map(|v| v.is_object())
            .unwrap_or(false),
    };
    if still_prejoin {
        return Err((
            match platform {
                Platform::Teams => {
                    "Не удалось войти во встречу Microsoft Teams: кнопка подключения всё ещё на экране".to_string()
                }
                Platform::Nextcloud => {
                    "Не удалось войти во встречу Nextcloud Talk: кнопка подключения всё ещё на экране".to_string()
                }
                Platform::Telemost => {
                    "Не удалось войти во встречу: кнопка подключения всё ещё на экране".to_string()
                }
            },
            "join_failed",
        ));
    }
    Err((
        format!(
            "Не дождались входа во встречу за {} с (зал ожидания?)",
            opts.waiting_room_timeout_sec
        ),
        "waiting_room_timeout",
    ))
}

fn format_hms(total_sec: f64) -> String {
    let s = total_sec.max(0.0).round() as u64;
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m:02}:{sec:02}")
    }
}

/// Наблюдение за встречей после подключения. Возвращает причину остановки.
fn monitor(
    sess: &mut Session,
    opts: &RunOptions,
    join_epoch_ms: f64,
    first_status: &Value,
    platform: Platform,
) -> &'static str {
    let mut seen_in_call = st_in_call(first_status);
    let mut no_call_since: Option<f64> = None;
    const NO_CALL_GRACE_MS: f64 = 10_000.0;
    let mut had_remotes = false;
    let mut alone_since: Option<f64> = None;
    let mut last_report_at: f64 = 0.0;
    let mut last_report_text = String::new();
    let mut next_status_at = Instant::now();

    loop {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return "signal";
        }
        sess.drain();
        if sess.cdp.closed {
            return "browser_closed";
        }
        let now = crate::recorder::now_ms();
        if now - join_epoch_ms >= opts.max_duration_sec * 1000.0 {
            return "max_duration";
        }

        if Instant::now() >= next_status_at {
            next_status_at = Instant::now() + ms(2000);
            if let Some(st) = get_status(sess) {
                let st = &st;
                if st_in_call(st) {
                    seen_in_call = true;
                    no_call_since = None;
                } else if seen_in_call || active_track_count(st) == 0 {
                    let since = *no_call_since.get_or_insert(now);
                    if now - since >= NO_CALL_GRACE_MS {
                        return "meeting_ended";
                    }
                } else {
                    no_call_since = None;
                }

                if let Some(reason) = detect_end_screen(sess, platform) {
                    return reason;
                }

                for p in st_participants(st) {
                    if p.get("isSelf").and_then(|v| v.as_bool()) == Some(true) {
                        continue;
                    }
                    if let Some(name) = p.get("name").and_then(|v| v.as_str()) {
                        if !name.is_empty() && !sess.recorder.participants_seen.iter().any(|x| x == name) {
                            sess.recorder.participants_seen.push(name.to_string());
                        }
                    }
                }
                // Состав участников берём только из ростера интерфейса: аудиодорожки для этого не годятся —
                // Телемост держит пару (часто тихих) дорожек даже когда бот в комнате один.
                // Пока ростер ещё не отрисовался, логику «бот один» не применяем.
                let roster_loaded = st_in_call(st) && !st_participants(st).is_empty();
                let remotes = if roster_loaded {
                    st_participants(st)
                        .iter()
                        .filter(|p| p.get("isSelf").and_then(|v| v.as_bool()) != Some(true))
                        .count()
                } else {
                    0
                };

                if roster_loaded {
                    if remotes > 0 {
                        had_remotes = true;
                        alone_since = None;
                    } else {
                        let since = *alone_since.get_or_insert(now);
                        let alone_for = now - since;
                        if had_remotes && alone_for >= opts.alone_timeout_sec * 1000.0 {
                            return "all_participants_left";
                        }
                        if !had_remotes && now - join_epoch_ms >= opts.empty_timeout_sec * 1000.0 {
                            return "no_participants";
                        }
                    }
                } else {
                    alone_since = None;
                }

                if now - last_report_at >= 15_000.0 {
                    last_report_at = now;
                    let elapsed = ((now - join_epoch_ms) / 1000.0).round() as u64;
                    let speaking_names: Vec<String> = st
                        .get("speakingIds")
                        .and_then(|v| v.as_array())
                        .map(|ids| {
                            ids.iter()
                                .filter_map(|id| {
                                    let sid = id.as_str()?;
                                    st_participants(st)
                                        .iter()
                                        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(sid))
                                        .and_then(|p| p.get("name").and_then(|v| v.as_str()))
                                        .map(|s| s.to_string())
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut text = format!(
                        "Идёт запись {} | участников: {remotes} | дорожек: {} | кадров: {}",
                        format_hms(elapsed as f64),
                        st_tracks(st).len(),
                        st_frames(st)
                    );
                    if !speaking_names.is_empty() {
                        text.push_str(&format!(" | говорят: {}", speaking_names.join(", ")));
                    }
                    let errors = st.get("audioErrors").and_then(|v| v.as_u64()).unwrap_or(0);
                    if errors > 0 {
                        text.push_str(&format!(" | ошибок аудио: {errors}"));
                    }
                    if text != last_report_text {
                        last_report_text = text.clone();
                        (sess.log)(&text);
                    }
                }
            }
        }

        // Ждём очередное событие CDP (аудиокадры) до следующей проверки статуса.
        let wait = next_status_at
            .saturating_duration_since(Instant::now())
            .min(ms(250));
        if let Some(ev) = sess.cdp.wait_event(wait) {
            sess.handle_event(&ev);
        }
    }
}

fn run_in_session(
    sess: &mut Session,
    opts: &RunOptions,
    url: &str,
    platform: Platform,
) -> StepResult<(&'static str, f64)> {
    setup_page(sess, url, opts, platform).map_err(|e| (format!("Не удалось открыть страницу: {e}"), "error"))?;
    match platform {
        Platform::Telemost => prejoin_steps(sess, opts)?,
        Platform::Teams => teams_prejoin_steps(sess, opts)?,
        Platform::Nextcloud => nextcloud_prejoin_steps(sess, opts)?,
    }
    let first_status = wait_connected(sess, opts, platform)?;
    match platform {
        Platform::Teams => teams_after_join_mute(sess),
        Platform::Nextcloud => nextcloud_ensure_media_off(sess)?,
        Platform::Telemost => {}
    }
    let join_epoch_ms = crate::recorder::now_ms();
    let ctx_info = first_status
        .get("ctxSampleRate")
        .and_then(|v| v.as_u64())
        .map(|rate| {
            format!(
                ", AudioContext {rate} Гц ({})",
                first_status.get("ctxState").and_then(|v| v.as_str()).unwrap_or("?")
            )
        })
        .unwrap_or_default();
    log_msg(
        sess,
        &format!(
            "Подключились! Участников в ростере: {}, аудиодорожек: {}{ctx_info}",
            st_participants(&first_status).len(),
            st_tracks(&first_status).len()
        ),
    );
    let reason = monitor(sess, opts, join_epoch_ms, &first_status, platform);
    log_msg(sess, &format!("Запись остановлена: {}", reason_label(reason)));
    Ok((reason, join_epoch_ms))
}

// ---------------------------------------------------------------------------------------------
// Точка входа: запуск браузера, запись, финализация сессии
// ---------------------------------------------------------------------------------------------

/// Портируемое имя каталога сессии: <out_dir>/<YYYY-MM-DD_HH-MM-SS>_<номер встречи>.
fn session_dir_for(out_dir: &Path, room: &str) -> PathBuf {
    let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
    let suffix = if room.is_empty() { "meeting" } else { room };
    out_dir.join(format!("{stamp}_{suffix}"))
}

pub fn run_join(opts: &RunOptions, log: &mut dyn FnMut(&str)) -> Result<RunOutcome, RunError> {
    let url = match validate_meeting_url(&opts.url, opts.allow_local) {
        Ok(u) => u,
        Err(m) => {
            return Err(RunError {
                message: m,
                session_dir: None,
                meta: None,
                reason: "error".to_string(),
            })
        }
    };
    let platform = platform_from_url(&url);
    let room = room_from_url(&url);
    let session_dir = session_dir_for(&opts.out_dir, &room);
    if let Err(e) = fs::create_dir_all(&session_dir) {
        return Err(RunError {
            message: format!("Не удалось создать каталог сессии {}: {e}", session_dir.display()),
            session_dir: None,
            meta: None,
            reason: "error".to_string(),
        });
    }
    let mut recorder = match SessionRecorder::new(&session_dir, SAMPLE_RATE, CHUNK_SAMPLES) {
        Ok(r) => r,
        Err(e) => {
            return Err(RunError {
                message: e,
                session_dir: None,
                meta: None,
                reason: "error".to_string(),
            })
        }
    };

    let tz_offset_min = -(Local::now().offset().local_minus_utc() / 60);
    let mut meta = json!({
        "version": 1,
        "platform": platform.as_str(),
        "url": url,
        "room": room,
        "botName": opts.name,
        "createdAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "timezoneOffsetMin": tz_offset_min,
        "joinEpochMs": Value::Null,
        "endedAt": Value::Null,
        "endedReason": Value::Null,
        "durationSec": 0,
        "sampleRate": SAMPLE_RATE,
        "chunkSamples": CHUNK_SAMPLES,
    });
    recorder.write_meta(&meta);

    let finalize = |recorder: &mut SessionRecorder,
                    meta: &mut Value,
                    reason: &'static str,
                    join_epoch: Option<f64>|
     -> Value {
        let now = Utc::now();
        let duration = join_epoch.map(|j| ((crate::recorder::now_ms() - j) / 1000.0).max(0.0)).unwrap_or(0.0);
        if let Some(obj) = meta.as_object_mut() {
            obj.insert("joinEpochMs".to_string(), join_epoch.map(|j| json!(j.round() as i64)).unwrap_or(Value::Null));
            obj.insert("endedAt".to_string(), json!(now.to_rfc3339_opts(SecondsFormat::Millis, true)));
            obj.insert("endedReason".to_string(), json!(reason));
            obj.insert("durationSec".to_string(), json!((duration * 100.0).round() / 100.0));
        }
        recorder.finalize(meta).unwrap_or_else(|_| meta.clone())
    };

    // Поиск и запуск браузера.
    let browser_path = match find_browser_with_hint(opts.browser.as_deref()) {
        Ok(p) => p,
        Err(m) => {
            let full = finalize(&mut recorder, &mut meta, "error", None);
            return Err(RunError {
                message: m,
                session_dir: Some(session_dir),
                meta: Some(full),
                reason: "error".to_string(),
            });
        }
    };
    log(&format!(
        "Запуск браузера ({}{})…",
        browser_path.display(),
        if opts.headed { ", с окном" } else { ", headless" }
    ));
    let mut browser = match LaunchedBrowser::launch(&browser_path, !opts.headed, "about:blank", &opts.extra_browser_args) {
        Ok(b) => b,
        Err(m) => {
            let full = finalize(&mut recorder, &mut meta, "error", None);
            return Err(RunError {
                message: m,
                session_dir: Some(session_dir),
                meta: Some(full),
                reason: "error".to_string(),
            });
        }
    };
    let cdp = match Cdp::connect(&browser.ws_url) {
        Ok(c) => c,
        Err(m) => {
            browser.close();
            let full = finalize(&mut recorder, &mut meta, "error", None);
            return Err(RunError {
                message: m,
                session_dir: Some(session_dir),
                meta: Some(full),
                reason: "error".to_string(),
            });
        }
    };
    log(&format!("Открываем {url} ({})", platform.display_name()));

    let mut sess = Session {
        cdp,
        recorder,
        log: &mut *log,
    };
    let outcome = run_in_session(&mut sess, opts, &url, platform);

    // Останавливаем захват и дописываем хвост событий (последние аудиокадры).
    let _ = sess.try_eval("_h.stopAll()");
    sess.pump(ms(400));
    // Просим браузер закрыться (не ждём ответа) и освобождаем сокет.
    sess.cdp.notify("Browser.close", json!({}));
    let Session { cdp, mut recorder, .. } = sess;
    drop(cdp);
    browser.close();

    match outcome {
        Ok((reason, join_epoch)) => {
            let full = finalize(&mut recorder, &mut meta, reason, Some(join_epoch));
            log(&format!("Сессия сохранена: {}", session_dir.display()));
            let duration = full.get("durationSec").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let tracks = full.get("tracks").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
            log(&format!("Длительность: {}, дорожек: {tracks}", format_hms(duration)));
            Ok(RunOutcome {
                session_dir,
                meta: full,
            })
        }
        Err((message, reason)) => {
            let full = finalize(&mut recorder, &mut meta, reason, None);
            log(&format!("{message}"));
            log(&format!("Сессия сохранена: {}", session_dir.display()));
            Err(RunError {
                message,
                session_dir: Some(session_dir),
                meta: Some(full),
                reason: reason.to_string(),
            })
        }
    }
}
