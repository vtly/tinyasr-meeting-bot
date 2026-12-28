#!/usr/bin/env node
// join.mjs — бот заходит гостем во встречу Яндекс Телемоста по ссылке, пишет звук всех удалённых
// участников по отдельным дорожкам и события «кто говорит» в каталог сессии.
//
//   node bot/join.mjs --url "https://telemost.yandex.ru/j/12345678901234" --name "Бот-секретарь"
//
// Последняя строка stdout — JSON с результатом: {"sessionDir": "...", "meta": {...}}.
// Подробности — в README.md.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';
import { chromium } from 'playwright';
import { SessionRecorder, timestampSlug } from './lib/recorder.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PROJECT_ROOT = path.resolve(__dirname, '..');
const INIT_SCRIPT_PATH = path.join(__dirname, 'capture-init.js');

// ---------------------------------------------------------------------------------------------
// Селекторы Телемоста (data-testid и текст кнопок; см. также bot/capture-init.js)
// ---------------------------------------------------------------------------------------------

const ALLOWED_HOSTS = new Set(['telemost.yandex.ru', 'telemost.yandex.com', 'telemost.360.yandex.ru']);

const JOIN_SELECTORS = [
  '[data-testid="enter-conference-button"]',
  'button:has-text("Подключиться")',
  'button:has-text("Присоединиться")',
  'button:has-text("Join")',
];
const CONTINUE_SELECTORS = [
  '[data-testid="meeting-continue-in-browser-continue"]',
  'button:has-text("Продолжить в браузере")',
  'a:has-text("Продолжить в браузере")',
  'button:has-text("Continue in browser")',
];
const ONBOARDING_SELECTORS = [
  '[data-testid="telemost-3-onboarding-confirm"]',
  '[data-testid="telemost-3-onboarding-close"]',
];
const NAME_INPUT_SELECTORS = [
  '[data-testid="orb-textinput-input"]',
  'input[placeholder*="имя" i]',
  'input[placeholder*="name" i]',
  'input[name="name"]',
  'input[name="displayName"]',
  'input[type="text"]',
];
const MIC_OFF_SELECTORS = ['[data-testid="turn-off-mic-button"]', 'button[title="Выключить микрофон"]'];
const MIC_ON_SELECTORS = ['[data-testid="turn-on-mic-button"]', 'button[title="Включить микрофон"]'];
const CAM_OFF_SELECTORS = ['[data-testid="turn-off-camera-button"]', 'button[title="Выключить камеру"]'];
const CAM_ON_SELECTORS = ['[data-testid="turn-on-camera-button"]', 'button[title="Включить камеру"]'];
// Пока Телемост проверяет устройства, на месте кнопок микрофона и камеры — спиннеры.
const MIC_INIT_SELECTORS = ['[data-testid="initializing-mic-button"]'];
const CAM_INIT_SELECTORS = ['[data-testid="initializing-camera-button"]'];
const MEDIA_READY_TIMEOUT_MS = 15000;
const END_SCREEN_SELECTORS = [
  'text="Вы покинули встречу"',
  'text="Вы вышли из встречи"',
  'text="Встреча завершена"',
  'text="Конференция завершена"',
  'text="Meeting ended"',
  'button:has-text("Вернуться")',
  'button:has-text("Перейти на главную")',
];

const REASON_LABELS = {
  meeting_ended: 'встреча завершена или бот покинул её',
  all_participants_left: 'все участники вышли',
  no_participants: 'никто так и не подключился',
  max_duration: 'достигнут лимит длительности записи',
  signal: 'остановлено по сигналу',
  browser_closed: 'браузер закрыт',
  error: 'ошибка',
  join_failed: 'не удалось подключиться',
  waiting_room_timeout: 'не дождались входа из зала ожидания',
};

export class JoinError extends Error {}
export class WaitingRoomError extends JoinError {}

// ---------------------------------------------------------------------------------------------

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function withTimeout(promise, ms) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error('timeout')), ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

export function roomFromUrl(rawUrl) {
  try {
    const u = new URL(rawUrl);
    const m = u.pathname.match(/\/j\/(\d+)/);
    return m ? m[1] : '';
  } catch {
    return '';
  }
}

export function validateMeetingUrl(rawUrl, allowedHosts = ALLOWED_HOSTS) {
  let u;
  try {
    u = new URL(rawUrl);
  } catch {
    throw new JoinError(`Некорректная ссылка: ${rawUrl}`);
  }
  if (!/^https?:$/.test(u.protocol)) {
    throw new JoinError(`Неподдерживаемый протокол ссылки: ${u.protocol}`);
  }
  if (!allowedHosts.has(u.hostname)) {
    throw new JoinError(`Неизвестный хост ${u.hostname}; ожидается один из: ${Array.from(allowedHosts).join(', ')}`);
  }
  if (!/\/j\/\d+/.test(u.pathname)) {
    throw new JoinError(`Ссылка не похожа на ссылку встречи Телемоста (нет /j/<номер>): ${rawUrl}`);
  }
  return u.toString();
}

async function firstVisible(frame, selectors) {
  for (const selector of selectors) {
    let loc;
    try {
      loc = frame.locator(selector);
    } catch {
      continue;
    }
    let count = 0;
    try {
      count = await withTimeout(loc.count(), 2000);
    } catch {
      continue;
    }
    for (let i = 0; i < Math.min(count, 8); i++) {
      const el = loc.nth(i);
      try {
        if (await el.isVisible()) return el;
      } catch {}
    }
  }
  return null;
}

async function clickQuietly(locator, timeout = 5000) {
  try {
    await locator.click({ timeout });
    return true;
  } catch {
    try {
      await locator.click({ timeout, force: true });
      return true;
    } catch {
      return false;
    }
  }
}

function callFrames(page) {
  const privateFrames = page.frames().filter((f) => f !== page.mainFrame() && f.url().includes('/private-join/'));
  return [...privateFrames, page.mainFrame()];
}

async function findJoinButton(page) {
  for (const frame of callFrames(page)) {
    const btn = await firstVisible(frame, JOIN_SELECTORS);
    if (btn) return { frame, btn };
  }
  return null;
}

async function dismissOnboarding(page) {
  for (const frame of page.frames()) {
    const btn = await firstVisible(frame, ONBOARDING_SELECTORS);
    if (btn) {
      await clickQuietly(btn);
      return true;
    }
  }
  return false;
}

async function clickContinueInBrowser(page) {
  for (const frame of page.frames()) {
    const btn = await firstVisible(frame, CONTINUE_SELECTORS);
    if (btn) {
      await clickQuietly(btn);
      return true;
    }
  }
  return false;
}

// Баннеры с кнопками «Понятно» / «Хорошо».
async function clickPlainAck(page) {
  for (const frame of page.frames()) {
    for (const label of ['Понятно', 'Хорошо']) {
      let loc;
      try {
        loc = frame.getByRole('button', { name: label, exact: true });
      } catch {
        continue;
      }
      let n = 0;
      try {
        n = await withTimeout(loc.count(), 1500);
      } catch {
        continue;
      }
      for (let i = 0; i < Math.min(n, 3); i++) {
        const el = loc.nth(i);
        try {
          if (await el.isVisible()) {
            await clickQuietly(el);
            return label;
          }
        } catch {}
      }
    }
  }
  return null;
}

async function dumpButtons(page, log) {
  for (const frame of page.frames()) {
    try {
      const items = await frame.evaluate(() => {
        const out = [];
        for (const el of document.querySelectorAll('button, [role="button"], a[role="button"]')) {
          const r = el.getBoundingClientRect();
          if (r.width === 0 || r.height === 0) continue;
          out.push({
            text: (el.textContent || '').trim().slice(0, 60),
            testid: el.getAttribute('data-testid') || '',
            title: el.getAttribute('title') || el.getAttribute('aria-label') || '',
          });
        }
        return out.slice(0, 40);
      });
      log(`Кнопки во фрейме ${frame.url().slice(0, 90)} (${items.length}):`);
      for (const b of items) log(`  «${b.text}» testid=${b.testid} title=${b.title}`);
    } catch {}
  }
}

// Статус всех фреймов: inCall/участники/говорящие (только из фрейма звонка) + все найденные аудиодорожки.
async function getStatus(page) {
  const res = {
    found: false,
    inCall: false,
    participants: [],
    speakingIds: [],
    tracks: [],
    frames: 0,
    ctxState: null,
    ctxSampleRate: null,
    audioErrors: 0,
    lastError: null,
  };
  if (page.isClosed()) return res;
  for (const frame of page.frames()) {
    if (frame.isDetached()) continue;
    let st = null;
    try {
      st = await withTimeout(
        frame.evaluate(() => (window.__tmBot && window.__tmBot.status ? window.__tmBot.status() : null)),
        3000
      );
    } catch {
      continue;
    }
    if (!st) continue;
    res.found = true;
    if (st.inCall) {
      res.inCall = true;
      res.participants = st.participants || [];
      res.speakingIds = st.speakingIds || [];
    }
    for (const t of st.tracks || []) {
      if (!res.tracks.some((x) => x.id === t.id)) res.tracks.push(t);
    }
    res.frames += st.frames || 0;
    if (st.ctxState) {
      res.ctxState = st.ctxState;
      res.ctxSampleRate = st.ctxSampleRate;
    }
    res.audioErrors += st.audioErrors || 0;
    if (st.lastError) res.lastError = st.lastError;
  }
  return res;
}

async function stopCaptureInPage(page) {
  if (page.isClosed()) return;
  for (const frame of page.frames()) {
    if (frame.isDetached()) continue;
    try {
      await withTimeout(
        frame.evaluate(() => {
          if (window.__tmBot && typeof window.__tmBot.stop === 'function') return window.__tmBot.stop();
          return false;
        }),
        1500
      );
    } catch {}
  }
}

// Понятные ошибки Телемоста на экране ссылки (несуществующий звонок, обязательный вход в аккаунт).
const JOIN_BLOCKERS = [
  ['Такого звонка нет', 'Телемост сообщает: такого звонка нет (проверьте ссылку — возможно, опечатка или встреча удалена)'],
  ['Ссылка недействительна', 'Телемост сообщает: ссылка недействительна'],
  ['Войдите в аккаунт', 'Телемост требует войти в аккаунт: вход гостем по этой ссылке недоступен'],
];

async function detectJoinBlocker(page, waitedMs) {
  for (const frame of page.frames()) {
    if (frame.isDetached()) continue;
    for (const [text, message] of JOIN_BLOCKERS) {
      // Приглашение войти в чат может висеть на странице и при доступном экране подключения,
      // поэтому ему даём время убедиться, что кнопка подключения так и не появилась.
      if (text === 'Войдите в аккаунт' && waitedMs < 8000) continue;
      let visible = false;
      try {
        visible = await withTimeout(frame.locator(`text="${text}"`).first().isVisible(), 1000);
      } catch {
        continue;
      }
      if (visible) return message;
    }
  }
  return null;
}

async function detectEndScreen(page) {
  if (page.isClosed()) return 'browser_closed';
  const url = page.url();
  if (!url.includes('/j/') && /telemost\.yandex\./.test(url)) return 'meeting_ended';
  for (const frame of page.frames()) {
    if (frame.isDetached()) continue;
    for (const selector of END_SCREEN_SELECTORS) {
      let visible = false;
      try {
        visible = await withTimeout(frame.locator(selector).first().isVisible(), 1200);
      } catch {
        continue;
      }
      if (visible) return 'meeting_ended';
    }
  }
  return null;
}

function buildInitScript({ selfName, debug }) {
  const source = fs.readFileSync(INIT_SCRIPT_PATH, 'utf8');
  const cfg = {
    sampleRate: 16000,
    chunkSamples: 4096,
    selfName,
    pollMs: 250,
    heartbeatMs: 5000,
    debug: !!debug,
  };
  return `window.__tmBotConfig = ${JSON.stringify(cfg)};\n${source}`;
}

// ---------------------------------------------------------------------------------------------
// Основной сценарий
// ---------------------------------------------------------------------------------------------

export async function runJoin(options) {
  const {
    url: rawUrl,
    name,
    outDir,
    headed = false,
    debug = false,
    browserName = 'chromium',
    maxDurationSec = 6 * 3600,
    aloneTimeoutSec = 45,
    emptyTimeoutSec = 600,
    waitingRoomTimeoutSec = 300,
    joinTimeoutSec = 60,
    slowMo = 0,
    allowLocal = false, // для тестов и локального мок-Телемоста: разрешить localhost
    allowedHosts = allowLocal ? new Set([...ALLOWED_HOSTS, '127.0.0.1', 'localhost']) : ALLOWED_HOSTS,
  } = options;

  const url = validateMeetingUrl(rawUrl, allowedHosts);
  const room = roomFromUrl(url);
  const log = (msg) => console.error(`[join ${new Date().toLocaleTimeString('ru-RU')}] ${msg}`);

  const sessionDir = path.join(path.resolve(outDir), `${timestampSlug()}_${room || 'meeting'}`);
  fs.mkdirSync(sessionDir, { recursive: true });
  const shotsDir = path.join(sessionDir, 'screenshots');
  if (debug) fs.mkdirSync(shotsDir, { recursive: true });

  let shotCounter = 0;
  const shot = async (page, label) => {
    if (!debug || page.isClosed()) return;
    shotCounter += 1;
    try {
      await page.screenshot({ path: path.join(shotsDir, `${String(shotCounter).padStart(2, '0')}_${label}.png`), timeout: 8000 });
    } catch {}
  };

  const recorder = new SessionRecorder(sessionDir, { log });
  const createdAt = new Date();
  const meta = {
    version: 1,
    url,
    room,
    botName: name,
    createdAt: createdAt.toISOString(),
    timezoneOffsetMin: createdAt.getTimezoneOffset(),
    joinEpochMs: null,
    endedAt: null,
    endedReason: null,
    durationSec: 0,
    sampleRate: 16000,
    chunkSamples: 4096,
  };
  recorder.writeMeta(meta);

  let stopSignal = null;
  const onSigint = () => onSignal('SIGINT');
  const onSigterm = () => onSignal('SIGTERM');
  function onSignal(sig) {
    if (stopSignal) {
      log('Повторный сигнал — выходим немедленно');
      process.exit(130);
    }
    stopSignal = sig;
    log(`Получен ${sig}: останавливаем запись…`);
  }
  process.on('SIGINT', onSigint);
  process.on('SIGTERM', onSigterm);

  let browser = null;
  let endedReason = null;
  let joinEpochMs = null;
  let failure = null;
  let finalMeta = null;
  const participantsSeen = new Set();

  try {
    log(`Запуск браузера (${browserName}${headed ? ', с окном' : ', headless'})…`);
    const launchOptions = {
      headless: !headed,
      slowMo,
      // Playwright по умолчанию сам ловит SIGINT и завершает процесс с кодом 130, не давая нам
      // дописать сессию. Отключаем его обработчики — сигналом управляем сами (см. onSignal).
      handleSIGINT: false,
      handleSIGTERM: false,
      handleSIGHUP: false,
      args: [
        '--use-fake-ui-for-media-stream',
        '--use-fake-device-for-media-stream',
        '--autoplay-policy=no-user-gesture-required',
        '--disable-blink-features=AutomationControlled',
        '--disable-features=Translate,TranslateUI',
        '--lang=ru-RU',
        '--window-size=1280,800',
      ],
    };
    if (browserName === 'chrome') launchOptions.channel = 'chrome';
    browser = await chromium.launch(launchOptions);
    const context = await browser.newContext({
      locale: 'ru-RU',
      viewport: { width: 1280, height: 800 },
      permissions: ['microphone', 'camera'],
    });
    const page = await context.newPage();
    page.on('crash', () => log('Страница упала (crash)'));

    await recorder.attach(page);
    await page.addInitScript({ content: buildInitScript({ selfName: name, debug }) });

    log(`Открываем ${url}`);
    await page.goto(url, { waitUntil: 'domcontentloaded', timeout: 60000 });
    await sleep(2500);
    await shot(page, 'loaded');

    // --- Экран подключения (пре-джойн): попапы, имя, выключение микрофона и камеры ---
    const prejoinStart = Date.now();
    const prejoinDeadline = prejoinStart + joinTimeoutSec * 1000;
    let joinTarget = null;
    while (Date.now() < prejoinDeadline && !stopSignal) {
      if (await dismissOnboarding(page)) {
        log('Закрыт онбординг-попап');
        await sleep(700);
        continue;
      }
      if (await clickContinueInBrowser(page)) {
        log('Нажато «Продолжить в браузере»');
        await sleep(1500);
        continue;
      }
      const ack = await clickPlainAck(page);
      if (ack) {
        log(`Нажато «${ack}»`);
        await sleep(500);
        continue;
      }
      joinTarget = await findJoinButton(page);
      if (joinTarget) break;
      const blocker = await detectJoinBlocker(page, Date.now() - prejoinStart);
      if (blocker) {
        await shot(page, 'blocked');
        endedReason = 'join_failed';
        throw new JoinError(blocker);
      }
      await sleep(500);
    }

    if (!joinTarget) {
      await shot(page, 'prejoin_not_found');
      if (stopSignal) {
        endedReason = 'signal';
        throw new JoinError('Остановлено пользователем до подключения к встрече');
      }
      if (debug) await dumpButtons(page, log);
      endedReason = 'join_failed';
      throw new JoinError(`Экран подключения не найден за ${joinTimeoutSec} с — возможно, изменился интерфейс Телемоста или ссылка недоступна`);
    }
    const prejoinFrame = joinTarget.frame;
    log(`Экран подключения найден (${prejoinFrame === page.mainFrame() ? 'основная страница' : 'iframe ' + prejoinFrame.url().slice(0, 60)})`);

    const nameInput = await firstVisible(prejoinFrame, NAME_INPUT_SELECTORS);
    if (nameInput) {
      try {
        await nameInput.fill(name, { timeout: 5000 });
        log(`Введено имя: ${name}`);
      } catch (e) {
        log(`Не удалось ввести имя: ${e.message}`);
      }
    } else {
      log('Поле имени не найдено (возможно, вход уже под своим именем)');
    }
    await sleep(300);

    // Кнопки микрофона и камеры на экране подключения появляются не сразу: сначала на их месте
    // спиннеры initializing-mic-button / initializing-camera-button (проверка устройств занимает
    // несколько секунд). Ждём готовности и только потом выключаем: иначе бот войдёт с включёнными
    // фейковыми микрофоном и камерой и отправит в встречу тестовый сигнал.
    const mediaFrame = async () => (await findJoinButton(page))?.frame || prejoinFrame;

    const waitControlReady = async (readySelectors, initSelectors, timeoutMs) => {
      const deadline = Date.now() + timeoutMs;
      while (Date.now() < deadline) {
        const frame = await mediaFrame();
        if (await firstVisible(frame, readySelectors)) return { frame, ready: true, initializing: false };
        if (!(await firstVisible(frame, initSelectors))) return { frame, ready: true, initializing: false };
        await sleep(300);
      }
      return { frame: await mediaFrame(), ready: false, initializing: true };
    };

    // Выключить микрофон/камеру до входа и убедиться, что состояние действительно переключилось.
    const switchOff = async ({ what, alreadyText, doneText, onSelectors, offSelectors, initSelectors, critical }) => {
      const ready = await waitControlReady([...onSelectors, ...offSelectors], initSelectors, MEDIA_READY_TIMEOUT_MS);
      let frame = ready.frame;
      if (!ready.ready) {
        log(`Внимание: кнопка «${what}» так и не инициализировалась за ${Math.round(MEDIA_READY_TIMEOUT_MS / 1000)} с`);
      }
      for (let attempt = 1; attempt <= 3; attempt++) {
        if (await firstVisible(frame, onSelectors)) {
          log(alreadyText);
          return true;
        }
        const btn = await firstVisible(frame, offSelectors);
        if (btn && (await clickQuietly(btn))) {
          await sleep(500);
          frame = await mediaFrame();
          if (await firstVisible(frame, onSelectors)) {
            log(doneText);
            return true;
          }
        } else {
          await sleep(400);
        }
        frame = await mediaFrame();
      }
      log(`Внимание: не удалось подтвердить, что «${what}» выключен${what === 'камера' ? 'а' : ''} до входа`);
      if (critical) {
        await shot(page, 'mic_not_muted');
        endedReason = 'join_failed';
        throw new JoinError('Не удалось выключить микрофон до входа — не подключаемся, чтобы не отправлять в встречу лишний звук');
      }
      return false;
    };

    // Микрофон критичен: без подтверждённого выключения во встречу попал бы тестовый сигнал.
    await switchOff({
      what: 'микрофон',
      alreadyText: 'Микрофон уже выключен',
      doneText: 'Микрофон выключен',
      onSelectors: MIC_ON_SELECTORS,
      offSelectors: MIC_OFF_SELECTORS,
      initSelectors: MIC_INIT_SELECTORS,
      critical: true,
    });

    // Камера: выключаем до входа (боту она не нужна); если не вышло — предупреждаем и продолжаем.
    await switchOff({
      what: 'камера',
      alreadyText: 'Камера уже выключена',
      doneText: 'Камера выключена',
      onSelectors: CAM_ON_SELECTORS,
      offSelectors: CAM_OFF_SELECTORS,
      initSelectors: CAM_INIT_SELECTORS,
      critical: false,
    });
    await shot(page, 'prejoin');

    // --- Подключение ---
    const targetNow = await findJoinButton(page);
    if (!targetNow) {
      endedReason = 'join_failed';
      throw new JoinError('Кнопка подключения исчезла до нажатия');
    }
    const joinLabel = ((await targetNow.btn.textContent({ timeout: 1000 }).catch(() => '')) || '').trim();
    const clickedAt = Date.now();
    await clickQuietly(targetNow.btn);
    log(`Нажато «${joinLabel || 'Подключиться'}», ждём соединения…`);
    await sleep(1500);
    await shot(page, 'after_join_click');

    const connectDeadline = Date.now() + waitingRoomTimeoutSec * 1000;
    let connected = false;
    let retriedJoin = false;
    let lastWaitLog = Date.now();
    while (Date.now() < connectDeadline && !stopSignal) {
      await sleep(1000);
      let st;
      try {
        st = await getStatus(page);
      } catch {
        continue;
      }
      if (st.inCall || st.tracks.length > 0) {
        connected = true;
        break;
      }
      if (!retriedJoin && Date.now() - clickedAt > 6000) {
        const again = await findJoinButton(page);
        if (again) {
          retriedJoin = true;
          await clickQuietly(again.btn);
          log('Кнопка подключения всё ещё на экране — пробуем нажать ещё раз');
        }
      }
      if (Date.now() - lastWaitLog >= 15000) {
        lastWaitLog = Date.now();
        log('Ожидание подключения (возможно, зал ожидания)…');
        await shot(page, 'waiting');
      }
    }

    if (!connected) {
      await shot(page, 'not_connected');
      if (debug) await dumpButtons(page, log);
      const stillPrejoin = await findJoinButton(page);
      if (stopSignal || stillPrejoin) {
        endedReason = 'join_failed';
        throw new JoinError('Не удалось войти во встречу: кнопка подключения всё ещё на экране');
      }
      endedReason = 'waiting_room_timeout';
      throw new WaitingRoomError(`Не дождались входа во встречу за ${waitingRoomTimeoutSec} с (зал ожидания?)`);
    }

    joinEpochMs = Date.now();
    const firstStatus = await getStatus(page);
    log(
      `Подключились! Участников в ростере: ${firstStatus.participants.length}, ` +
        `аудиодорожек: ${firstStatus.tracks.length}${firstStatus.ctxSampleRate ? `, AudioContext ${firstStatus.ctxSampleRate} Гц (${firstStatus.ctxState})` : ''}`
    );
    await shot(page, 'connected');

    // --- Наблюдение за встречей ---
    const ctx = {
      seenInCall: firstStatus.inCall,
      noCallSince: null,
      noCallGraceMs: 10000,
      hadRemotes: false,
      aloneSince: null,
      lastReportAt: 0,
      lastReportText: '',
    };

    const activeTrackCount = (st) => st.tracks.filter((t) => !t.ended).length;

    while (!endedReason) {
      if (stopSignal) {
        endedReason = 'signal';
        break;
      }
      await sleep(2000);
      const now = Date.now();
      if (now - joinEpochMs >= maxDurationSec * 1000) {
        endedReason = 'max_duration';
        break;
      }
      if (page.isClosed()) {
        endedReason = 'browser_closed';
        break;
      }
      let st;
      try {
        st = await getStatus(page);
      } catch {
        continue;
      }

      if (st.inCall) {
        ctx.seenInCall = true;
        ctx.noCallSince = null;
      } else if (ctx.seenInCall || activeTrackCount(st) === 0) {
        if (!ctx.noCallSince) ctx.noCallSince = now;
        if (now - ctx.noCallSince >= ctx.noCallGraceMs) {
          endedReason = 'meeting_ended';
          break;
        }
      } else {
        ctx.noCallSince = null;
      }

      const screenEnd = await detectEndScreen(page);
      if (screenEnd) {
        endedReason = screenEnd;
        break;
      }

      for (const p of st.participants) {
        if (p && !p.isSelf && p.name) participantsSeen.add(p.name);
      }
      const remotes = st.inCall
        ? st.participants.filter((p) => p && !p.isSelf).length
        : activeTrackCount(st);

      if (remotes > 0) {
        ctx.hadRemotes = true;
        ctx.aloneSince = null;
      } else {
        if (!ctx.aloneSince) ctx.aloneSince = now;
        const aloneFor = now - ctx.aloneSince;
        if (ctx.hadRemotes && aloneFor >= aloneTimeoutSec * 1000) {
          endedReason = 'all_participants_left';
          break;
        }
        if (!ctx.hadRemotes && now - joinEpochMs >= emptyTimeoutSec * 1000) {
          endedReason = 'no_participants';
          break;
        }
      }

      if (now - ctx.lastReportAt >= 15000) {
        ctx.lastReportAt = now;
        const elapsed = Math.round((now - joinEpochMs) / 1000);
        const speakingNames = st.speakingIds
          .map((id) => (st.participants.find((p) => p.id === id) || {}).name)
          .filter(Boolean);
        const text =
          `Идёт запись ${formatDuration(elapsed)} | участников: ${remotes} | ` +
          `дорожек: ${st.tracks.length} | кадров: ${st.frames}` +
          (speakingNames.length ? ` | говорят: ${speakingNames.join(', ')}` : '') +
          (st.audioErrors ? ` | ошибок аудио: ${st.audioErrors}` : '');
        if (text !== ctx.lastReportText) {
          ctx.lastReportText = text;
          log(text);
        }
      }
    }

    log(`Запись остановлена: ${REASON_LABELS[endedReason] || endedReason}`);
    await stopCaptureInPage(page);
    await sleep(700);
  } catch (err) {
    failure = err;
    log(`Ошибка: ${err && err.message ? err.message : err}`);
  } finally {
    process.off('SIGINT', onSigint);
    process.off('SIGTERM', onSigterm);
    for (const name of participantsSeen) recorder.participantsSeen.add(name);
    // Останавливаем захват, если ещё не остановлен (например, при ошибке).
    if (browser) {
      try {
        for (const context of browser.contexts()) {
          for (const page of context.pages()) await stopCaptureInPage(page);
        }
      } catch {}
    }
    await sleep(400);
    const endedAt = new Date();
    const durationSec = joinEpochMs ? Math.max(0, (endedAt.getTime() - joinEpochMs) / 1000) : 0;
    finalMeta = recorder.finalize({
      ...meta,
      joinEpochMs,
      endedAt: endedAt.toISOString(),
      endedReason: endedReason || 'error',
      durationSec: Number(durationSec.toFixed(2)),
    });
    if (browser) {
      try {
        await Promise.race([browser.close(), sleep(5000)]);
      } catch {}
    }
  }

  if (failure) {
    failure.sessionDir = sessionDir;
    failure.meta = finalMeta;
    failure.reason = endedReason || 'error';
    log(`Сессия сохранена: ${sessionDir}`);
    throw failure;
  }

  const result = { sessionDir, meta: finalMeta };
  log(`Сессия сохранена: ${sessionDir}`);
  log(`Длительность: ${formatDuration(Math.round(finalMeta.durationSec || 0))}, дорожек: ${(finalMeta.tracks || []).length}`);
  return result;
}

export function formatDuration(totalSec) {
  const s = Math.max(0, Math.round(totalSec));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  const p = (n) => String(n).padStart(2, '0');
  return h > 0 ? `${h}:${p(m)}:${p(sec)}` : `${p(m)}:${p(sec)}`;
}

// ---------------------------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------------------------

function parseCli(argv) {
  const { values } = parseArgs({
    args: argv,
    options: {
      url: { type: 'string' },
      name: { type: 'string', default: 'Бот-секретарь' },
      'out-dir': { type: 'string', default: path.join(PROJECT_ROOT, 'sessions') },
      headed: { type: 'boolean', default: false },
      debug: { type: 'boolean', default: false },
      'allow-local': { type: 'boolean', default: false },
      browser: { type: 'string', default: 'chromium' },
      'max-duration': { type: 'string', default: String(6 * 3600) },
      'alone-timeout': { type: 'string', default: '45' },
      'empty-timeout': { type: 'string', default: '600' },
      'waiting-room-timeout': { type: 'string', default: '300' },
      'join-timeout': { type: 'string', default: '60' },
      'slow-mo': { type: 'string', default: '0' },
      help: { type: 'boolean', short: 'h', default: false },
    },
    allowPositionals: true,
  });
  // Ссылку можно передать позиционным аргументом.
  const url = values.url || (argv.find((a) => !a.startsWith('-') && /^https?:\/\//.test(a)) ?? '');
  return {
    url,
    name: values.name,
    outDir: values['out-dir'],
    headed: values.headed,
    debug: values.debug,
    browserName: values.browser === 'chrome' ? 'chrome' : 'chromium',
    maxDurationSec: Number(values['max-duration']),
    aloneTimeoutSec: Number(values['alone-timeout']),
    emptyTimeoutSec: Number(values['empty-timeout']),
    waitingRoomTimeoutSec: Number(values['waiting-room-timeout']),
    joinTimeoutSec: Number(values['join-timeout']),
    slowMo: Number(values['slow-mo']),
    allowLocal: values['allow-local'],
    help: values.help,
  };
}

function usage() {
  return `Использование: node bot/join.mjs --url <ссылка Телемоста> [опции]

Опции:
  --url <url>                 ссылка на встречу (https://telemost.yandex.ru/j/...)
  --name <имя>                имя бота во встрече (по умолчанию «Бот-секретарь»)
  --out-dir <каталог>         куда складывать сессии (по умолчанию ./sessions)
  --headed                    показывать окно браузера
  --browser chromium|chrome   какой браузер использовать (по умолчанию chromium Playwright)
  --debug                     скриншоты и дамп кнопок в <сессия>/screenshots
  --allow-local               разрешить ссылки на 127.0.0.1/localhost (мок-Телемост для тестов)
  --max-duration <сек>        максимум записи (по умолчанию 21600)
  --alone-timeout <сек>       остановиться, если все вышли и бот один (по умолчанию 45)
  --empty-timeout <сек>       сколько ждать первых участников (по умолчанию 600)
  --waiting-room-timeout <с>  сколько ждать входа из зала ожидания (по умолчанию 300)
  --join-timeout <сек>        сколько ждать появления экрана подключения (по умолчанию 60)
`;
}

async function main() {
  const cli = parseCli(process.argv.slice(2));
  if (cli.help || !cli.url) {
    process.stderr.write(usage());
    process.exit(cli.help ? 0 : 64);
  }
  try {
    const result = await runJoin(cli);
    process.stdout.write(JSON.stringify(result) + '\n');
    process.exit(0);
  } catch (err) {
    process.stderr.write(`[join] ${err && err.message ? err.message : err}\n`);
    process.stdout.write(
      JSON.stringify({
        error: String(err && err.message ? err.message : err),
        reason: err.reason || 'error',
        sessionDir: err.sessionDir || null,
        meta: err.meta || null,
      }) + '\n'
    );
    process.exit(2);
  }
}

const invokedDirectly = process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href;
if (invokedDirectly) {
  main().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}
