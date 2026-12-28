// Мок Яндекс Телемоста для интеграционного теста сценария подключения (bot/join.mjs).
// Воспроизводит структуру Телемоста 3.0: оболочка /j/<id> с онбординг-попапом и кнопкой
// «Продолжить в браузере», экран подключения в iframe /private-join/<id> (поле имени, кнопки
// микрофона/камеры, «Подключиться»), затем звонок внутри того же iframe: плитки участников,
// зелёная рамка говорящего, панель звонка с data-testid и настоящие аудиодорожки с речью.

import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const AUDIO_DIR = path.join(__dirname, 'sim', 'audio');
const ROOM = '12345678901234';
const MIME = { '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.wav': 'audio/wav' };

const SHELL_HTML = `<!doctype html>
<html lang="ru"><head><meta charset="utf-8" /><title>Телемост (мок)</title></head>
<body style="margin:0">
  <div id="onboarding" style="position:fixed;inset:0;z-index:10;background:rgba(0,0,0,.6);display:flex;align-items:center;justify-content:center">
    <div style="background:#fff;padding:24px">
      <h2>Большое обновление Телемоста</h2>
      <button data-testid="telemost-3-onboarding-close">Закрыть</button>
    </div>
  </div>
  <button id="continue" data-testid="meeting-continue-in-browser-continue">Продолжить в браузере</button>
  <iframe id="call" src="/private-join/${ROOM}" style="width:100%;height:620px;border:0" allow="microphone; camera; autoplay"></iframe>
  <script>
    document.querySelector('[data-testid="telemost-3-onboarding-close"]').addEventListener('click', () => document.getElementById('onboarding').remove());
    document.getElementById('continue').addEventListener('click', (e) => { e.target.remove(); window.__continued = true; });
  </script>
</body></html>`;

const PREJOIN_HTML = `<!doctype html>
<html lang="ru"><head><meta charset="utf-8" /><title>Подключение (мок)</title>
<style>
  body { font: 14px system-ui, sans-serif; margin: 16px; }
  .tile { position: relative; width: 180px; height: 100px; background: #202124; display: inline-block; margin: 4px; }
  .overlay { position: absolute; inset: 0; color: #fff; padding: 4px; }
  .speaking::after { content: ""; position: absolute; inset: 0; border: 4px solid rgb(29, 204, 102); }
</style></head>
<body>
  <div id="prejoin">
    <input data-testid="orb-textinput-input" placeholder="Ваше имя" type="text" value="" />
    <button id="mic" data-testid="initializing-mic-button" disabled>Микрофон</button>
    <button id="cam" data-testid="initializing-camera-button" disabled>Камера</button>
    <button id="join" data-testid="enter-conference-button">Подключиться</button>
  </div>
  <div id="call-root"></div>
  <script>
  (function () {
    const state = { micMuted: false, camMuted: false };
    const mic = document.getElementById('mic');
    const cam = document.getElementById('cam');
    // Как в настоящем Телемосте: пока идёт проверка устройств, на месте кнопок спиннеры
    // (initializing-*-button), и только через ~1.2 с появляются кнопки выключения.
    setTimeout(() => {
      if (!state.micMuted) {
        mic.disabled = false;
        mic.setAttribute('data-testid', 'turn-off-mic-button');
        mic.title = 'Выключить микрофон';
      }
      if (!state.camMuted) {
        cam.disabled = false;
        cam.setAttribute('data-testid', 'turn-off-camera-button');
        cam.title = 'Выключить камеру';
      }
    }, 1200);
    mic.addEventListener('click', () => {
      state.micMuted = true;
      mic.setAttribute('data-testid', 'turn-on-mic-button');
      mic.title = 'Включить микрофон';
      mic.textContent = 'Включить микрофон';
    });
    cam.addEventListener('click', () => {
      state.camMuted = true;
      cam.setAttribute('data-testid', 'turn-on-camera-button');
      cam.title = 'Включить камеру';
      cam.textContent = 'Включить камеру';
    });
    const report = (data) => fetch('/api/state', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(data) }).catch(() => {});

    document.getElementById('join').addEventListener('click', async () => {
      const name = document.querySelector('[data-testid="orb-textinput-input"]').value;
      const prejoinEl = document.getElementById('prejoin');
      const prejoinName = name;
      prejoinEl.remove();
      report({ phase: 'joined', name: prejoinName, micMuted: state.micMuted, camMuted: state.camMuted });

      const root = document.getElementById('call-root');
      root.innerHTML = \`
        <div data-video-root="true">
          <div>
            <div class="tile"><video style="transform: scaleX(-1)" muted></video><div class="overlay"><span title="\${name}">\${name}</span><svg data-testid="micro-off-icon"></svg></div></div>
            <div class="tile"><video></video><div class="overlay" id="ov-anna"><span title="Анна Петрова">Анна Петрова</span></div></div>
            <div class="tile"><video></video><div class="overlay" id="ov-boris"><span title="Boris Ivanov">Boris Ivanov</span></div></div>
            <div class="tile"><video></video><div class="overlay" id="ov-chen"><span title="Chen Wei">Chen Wei</span></div></div>
          </div>
        </div>
        <div id="toolbar">
          <div>
            <button data-testid="share-button">Поделиться</button>
            <button data-testid="\${state.micMuted ? 'turn-on-mic-button' : 'turn-off-mic-button'}">Микрофон</button>
            <button data-testid="\${state.camMuted ? 'turn-on-camera-button' : 'turn-off-camera-button'}">Камера</button>
          </div>
          <div><button data-testid="more-popup-alt-button">Ещё</button><div><div><button data-testid="end-call-alt-button">Покинуть</button></div></div></div>
        </div>\`;

      try {
        const ctx = new AudioContext();
        await ctx.resume();
        const participants = [];
        for (const id of ['anna', 'boris']) {
          const res = await fetch('/audio/' + id + '.wav');
          const audio = await ctx.decodeAudioData(await res.arrayBuffer());
          participants.push({ id: id, audio: audio, dest: ctx.createMediaStreamDestination() });
        }
        const pc = new RTCPeerConnection();
        let t = ctx.currentTime + 1.0;
        const t0 = t;
        const plan = [];
        for (const p of participants) {
          const start = t, end = t + p.audio.duration;
          const src = ctx.createBufferSource();
          src.buffer = p.audio;
          src.connect(p.dest);
          setTimeout(() => src.start(), Math.max(0, (start - ctx.currentTime) * 1000));
          plan.push({ id: p.id, start: start, end: end });
          t = end + 2.0;
        }
        setTimeout(() => {
          for (const p of participants) {
            const track = p.dest.stream.getAudioTracks()[0];
            pc.dispatchEvent(new MediaStreamTrackEvent('track', { track: track, streams: [p.dest.stream] }));
          }
        }, Math.max(100, (t0 - ctx.currentTime - 0.4) * 1000));
        for (const p of plan) {
          const ov = document.getElementById('ov-' + p.id);
          setTimeout(() => ov.classList.add('speaking'), Math.max(0, (p.start - ctx.currentTime) * 1000));
          setTimeout(() => ov.classList.remove('speaking'), Math.max(0, (p.end - ctx.currentTime) * 1000) + 150);
        }
        setTimeout(() => {
          root.innerHTML = '<div>Вы покинули встречу</div><button>Вернуться</button>';
          report({ phase: 'ended' });
        }, Math.max(0, (t - ctx.currentTime) * 1000) + 1500);
      } catch (e) {
        report({ phase: 'error', error: String((e && e.stack) || e) });
      }
    });
  })();
  </script>
</body></html>`;

export async function startMockTelemost() {
  const state = [];
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'POST' && url.pathname === '/api/state') {
      let body = '';
      req.on('data', (chunk) => (body += chunk));
      req.on('end', () => {
        try {
          state.push(JSON.parse(body));
        } catch {}
        res.writeHead(204);
        res.end();
      });
      return;
    }
    if (url.pathname === `/j/${ROOM}` || url.pathname === `/j/${ROOM}/`) {
      res.writeHead(200, { 'content-type': MIME['.html'] });
      res.end(SHELL_HTML);
      return;
    }
    if (url.pathname.startsWith('/private-join/')) {
      res.writeHead(200, { 'content-type': MIME['.html'] });
      res.end(PREJOIN_HTML);
      return;
    }
    if (url.pathname.startsWith('/audio/')) {
      const file = path.join(AUDIO_DIR, path.basename(url.pathname));
      if (fs.existsSync(file)) {
        res.writeHead(200, { 'content-type': 'audio/wav' });
        fs.createReadStream(file).pipe(res);
        return;
      }
    }
    res.writeHead(404, { 'content-type': 'text/plain; charset=utf-8' });
    res.end('not found');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const port = server.address().port;
  return {
    port,
    url: `http://127.0.0.1:${port}/j/${ROOM}`,
    state,
    close: () => new Promise((resolve) => server.close(resolve)),
  };
}
