#!/usr/bin/env node
// Прогон симуляции встречи: поднимает локальный HTTP-сервер с tests/sim, открывает страницу в Chromium
// с тем же внедряемым скриптом захвата, что и в bot/join.mjs, пишет сессию в sessions/<...>_sim.
//
//   node tests/sim/run-sim.mjs [--sessions-dir sessions] [--files anna,boris,chen] [--mode tracks|mixed] [--gap 2] [--overlap 0]

import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';
import { chromium } from 'playwright';
import { SessionRecorder, timestampSlug } from '../../bot/lib/recorder.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, '../..');
const INIT_PATH = path.join(ROOT, 'bot', 'capture-init.js');
const MIME = { '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.wav': 'audio/wav' };

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function startServer() {
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    let rel = url.pathname === '/' ? '/sim.html' : url.pathname;
    const file = path.normalize(path.join(__dirname, rel));
    if (!file.startsWith(__dirname) || !fs.existsSync(file) || !fs.statSync(file).isFile()) {
      res.writeHead(404, { 'content-type': 'text/plain' });
      res.end('not found');
      return;
    }
    res.writeHead(200, { 'content-type': MIME[path.extname(file)] || 'application/octet-stream' });
    fs.createReadStream(file).pipe(res);
  });
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server)));
}

export async function runSimulation({ sessionsDir, files = ['anna', 'boris'], mode = 'tracks', gap = 2.0, overlap = 0, headless = true, log = () => {} } = {}) {
  const server = await startServer();
  const port = server.address().port;
  const sessionDir = path.join(path.resolve(sessionsDir), `${timestampSlug()}_sim`);
  const recorder = new SessionRecorder(sessionDir, { log });

  const browser = await chromium.launch({
    headless,
    handleSIGINT: false,
    handleSIGTERM: false,
    handleSIGHUP: false,
    args: [
      '--use-fake-ui-for-media-stream',
      '--use-fake-device-for-media-stream',
      '--autoplay-policy=no-user-gesture-required',
      // В симуляторе оба RTCPeerConnection живут в одной вкладке: без отключения mDNS-обфускации
      // ICE-кандидаты вида *.local не соединяются сами с собой. В реальном Телемосте это не нужно.
      '--disable-features=Translate,TranslateUI,WebRtcHideLocalIpsWithMdns',
      '--lang=ru-RU',
    ],
  });
  try {
    const context = await browser.newContext({ locale: 'ru-RU', viewport: { width: 1280, height: 800 } });
    const page = await context.newPage();
    page.on('console', (msg) => {
      if (msg.type() === 'error') log(`[page] ${msg.text()}`);
    });
    page.on('pageerror', (err) => log(`[page error] ${err.message}`));
    await recorder.attach(page);
    const initSource = fs.readFileSync(INIT_PATH, 'utf8');
    const cfg = { sampleRate: 16000, chunkSamples: 4096, selfName: 'Бот-секретарь', pollMs: 100, heartbeatMs: 1000 };
    await page.addInitScript({ content: `window.__tmBotConfig = ${JSON.stringify(cfg)};\n${initSource}` });

    const query = new URLSearchParams({ files: files.join(','), mode, gap: String(gap), overlap: String(overlap) });
    await page.goto(`http://127.0.0.1:${port}/?${query.toString()}`, { waitUntil: 'domcontentloaded' });

    const deadline = Date.now() + 90000;
    let state = null;
    while (Date.now() < deadline) {
      await sleep(250);
      state = await page.evaluate(() => ({
        done: !!window.__simDone,
        error: window.__simError || null,
        startEpochMs: window.__simStartEpochMs || null,
        endEpochMs: window.__simEndEpochMs || null,
        plan: window.__simPlan || null,
      }));
      if (state.error) throw new Error(`Симулятор: ${state.error}`);
      if (state.done) break;
    }
    if (!state || !state.done) throw new Error('Симулятор не завершился за 90 с');

    const startEpoch = state.startEpochMs || Date.now();
    try {
      await page.evaluate(() => window.__tmBot && window.__tmBot.stop && window.__tmBot.stop());
    } catch {}
    await sleep(600);

    const endedAt = new Date();
    const meta = {
      version: 1,
      url: 'sim://local',
      room: 'sim',
      botName: 'Бот-секретарь',
      createdAt: new Date(startEpoch).toISOString(),
      joinEpochMs: Math.round(startEpoch),
      endedAt: endedAt.toISOString(),
      endedReason: 'sim_done',
      durationSec: Number(Math.max(0, (endedAt.getTime() - startEpoch) / 1000).toFixed(2)),
      timezoneOffsetMin: endedAt.getTimezoneOffset(),
      sampleRate: 16000,
      chunkSamples: 4096,
      sim: { mode, files, plan: state.plan },
    };
    const full = recorder.finalize(meta);
    return { sessionDir, meta: full };
  } finally {
    try {
      await Promise.race([browser.close(), sleep(5000)]);
    } catch {}
    server.close();
  }
}

async function main() {
  const { values } = parseArgs({
    options: {
      'sessions-dir': { type: 'string', default: path.join(ROOT, 'sessions') },
      files: { type: 'string', default: 'anna,boris' },
      mode: { type: 'string', default: 'tracks' },
      gap: { type: 'string', default: '2' },
      overlap: { type: 'string', default: '0' },
      headed: { type: 'boolean', default: false },
    },
  });
  const log = (m) => console.error(`[sim] ${m}`);
  const result = await runSimulation({
    sessionsDir: values['sessions-dir'],
    files: values.files.split(',').filter(Boolean),
    mode: values.mode,
    gap: Number(values.gap),
    overlap: Number(values.overlap),
    headless: !values.headed,
    log,
  });
  log(`Сессия: ${result.sessionDir}`);
  process.stdout.write(JSON.stringify(result) + '\n');
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  main().catch((err) => {
    console.error(`[sim] Ошибка: ${err && err.message ? err.message : err}`);
    process.exit(1);
  });
}
