/*
 * capture-init.js — внедряется в каждый фрейм страницы встречи ДО скриптов Телемоста
 * (Playwright: page.addInitScript). Делает три вещи:
 *
 *  1. Перехватывает RTCPeerConnection и для каждой входящей аудиодорожки (kind === 'audio')
 *     заводит отдельный граф WebAudio: MediaStreamSource -> ScriptProcessor(16 кГц, моно) -> gain(0) -> destination.
 *     Каждые 4096 сэмплов (256 мс) режет поток на Int16 PCM и отдаёт хосту:
 *     window.__tmBotOnAudio(trackId, frameIndex, frameStartEpochMs, rms, base64pcm).
 *     Дорожки не смешиваются: у каждого удалённого участника обычно своя дорожка — это и есть основа
 *     разделения по спикерам.
 *
 *  2. Читает DOM звонка (плитки участников, зелёная рамка говорящего) и присылает хосту снимки состояния:
 *     window.__tmBotOnEvent(JSON.stringify({type:'state', at, inCall, participants, speakingIds})).
 *     Селекторы — data-testid и структура, без локализованных подписей и сгенерированных классов.
 *
 *  3. Отдаёт хосту служебный API window.__tmBot: status(), stop().
 *
 * Настройки приходят через window.__tmBotConfig (подставляются в начало скрипта хостом).
 * В тестовом режиме (testMode: true) перехват и таймеры не ставятся — наружу отдаётся только
 * window.__tmBotExports с читалкой ростера.
 */
(function () {
  'use strict';

  var root = typeof window !== 'undefined' ? window : globalThis;
  if (root.__tmBot && root.__tmBot.installed) return;

  var CFG = Object.assign(
    {
      sampleRate: 16000,
      chunkSamples: 4096,
      selfName: '',
      pollMs: 250,
      heartbeatMs: 5000,
      testMode: false,
      debug: false,
    },
    root.__tmBotConfig || {}
  );

  var SR = CFG.sampleRate;
  var CHUNK = CFG.chunkSamples;
  var CHUNK_MS = (CHUNK / SR) * 1000;

  // ---------------------------------------------------------------------------------------------
  // Чтение ростера и говорящего из DOM Телемоста
  // ---------------------------------------------------------------------------------------------

  var ENTER_SELECTOR = 'button[data-testid="enter-conference-button"]';
  var END_CALL_SELECTOR = 'button[data-testid="end-call-alt-button"]';
  var SHARE_SELECTOR = 'button[data-testid="share-button"]';
  var CAMERA_SELECTOR = 'button[data-testid="turn-on-camera-button"], button[data-testid="turn-off-camera-button"]';
  var SPEAKING_GREEN = 'rgb(29, 204, 102)';
  var MAX_NAME = 200;

  function shown(element) {
    var view = element.ownerDocument.defaultView;
    for (var node = element; node; node = node.parentElement) {
      var style = view.getComputedStyle(node);
      if (style.display === 'none' || style.visibility === 'hidden' || Number(style.opacity) === 0) return false;
    }
    return true;
  }

  // Панель звонка: ровно одна кнопка «завершить» в одном тулбаре с «поделиться» и камерой.
  // У оболочки сайта свои кнопки до входа — они не считаются.
  function hasCallToolbar(doc) {
    var ends = Array.prototype.filter.call(doc.querySelectorAll(END_CALL_SELECTOR), shown);
    if (ends.length !== 1) return false;
    for (var node = ends[0].parentElement, depth = 0; node && depth < 5; node = node.parentElement, depth++) {
      if (node.querySelector(SHARE_SELECTOR) && node.querySelector(CAMERA_SELECTOR)) return true;
    }
    return false;
  }

  // Имя плитки — её единственный span, у которого title совпадает с текстом.
  function tileName(tile) {
    var spans = Array.prototype.filter.call(tile.querySelectorAll('span[title]'), function (span) {
      return !span.closest('button, [role="menu"]') && span.getAttribute('title') === span.textContent.trim();
    });
    if (spans.length !== 1) return null;
    var name = spans[0].textContent.trim();
    return name && name.length <= MAX_NAME ? name : null;
  }

  // Локальная камера зеркальна — так отличаем свою плитку от чужой.
  function mirrored(doc, video) {
    var transform = doc.defaultView.getComputedStyle(video).transform || '';
    return /^matrix(?:3d)?\(\s*-1(?:\.0+)?\s*,/.test(transform) || /^scaleX\(\s*-1\s*\)/.test(transform);
  }

  function createRosterReader(options) {
    options = options || {};
    var counter = 0;
    var newId = options.newId || function () { counter += 1; return 'tile-' + counter; };
    var afterStyle = options.afterStyle || function (element) { return getComputedStyle(element, '::after'); };
    var selfName = options.selfName || '';
    var seen = new WeakMap();

    function idFor(video, name) {
      var known = seen.get(video);
      if (!known || known.name !== name) {
        known = { name: name, id: newId() };
        seen.set(video, known);
      }
      return known.id;
    }

    // Говорящая плитка рисует зелёную рамку в ::after одного из своих оверлеев.
    // Плитка с выключенным микрофоном говорящей не считается.
    function marksSpeaking(tile, video) {
      if (tile.querySelector('[data-testid="micro-off-icon"]')) return false;
      return Array.prototype.some.call(tile.children, function (overlay) {
        if (overlay === video || !shown(overlay)) return false;
        var style = afterStyle(overlay);
        return (
          style.content === '""' &&
          style.borderTopStyle === 'solid' &&
          parseFloat(style.borderTopWidth) >= 2 &&
          style.borderTopColor === SPEAKING_GREEN
        );
      });
    }

    return function readRoster(doc) {
      if (doc.querySelector(ENTER_SELECTOR) || !hasCallToolbar(doc)) return { inCall: false };

      var participants = [];
      var byTrack = new Map();
      var speakingIds = [];
      var videos = doc.querySelectorAll('[data-video-root="true"] video');
      for (var i = 0; i < videos.length; i++) {
        var video = videos[i];
        var tile = video.parentElement;
        if (!tile || !shown(tile)) continue;
        var name = tileName(tile);
        if (!name) continue;
        var isSelf = mirrored(doc, video) || (selfName !== '' && name === selfName);
        // В режиме докладчика одна и та же дорожка показана и в большом окне, и в ленте.
        var track = video.getAttribute('data-g_track_id');
        track = track ? track.trim() : '';
        var key = track ? JSON.stringify([track, name, isSelf]) : null;
        var participant = key ? byTrack.get(key) : undefined;
        if (!participant) {
          participant = { id: idFor(video, name), name: name, isSelf: isSelf };
          participants.push(participant);
          if (key) byTrack.set(key, participant);
        }
        if (!isSelf && marksSpeaking(tile, video) && speakingIds.indexOf(participant.id) === -1) {
          speakingIds.push(participant.id);
        }
      }

      // Два участника с одинаковым именем: не подписываем речь ни одному, чтобы не ошибиться.
      var uniqueNames = new Set(participants.map(function (p) { return p.name; }));
      if (uniqueNames.size !== participants.length) speakingIds = [];

      return { inCall: true, participants: participants, speakingIds: speakingIds };
    };
  }

  root.__tmBotExports = { createRosterReader: createRosterReader };

  if (CFG.testMode) {
    root.__tmBot = { installed: true, testMode: true };
    return;
  }

  // ---------------------------------------------------------------------------------------------
  // Перехват WebRTC и запись дорожек в PCM
  // ---------------------------------------------------------------------------------------------

  var state = {
    ctx: null,
    tracks: new Map(),
    order: [],
    capturing: true,
    sentFrames: 0,
    inCall: false,
    audioErrors: 0,
    lastError: null,
  };

  function log() {
    if (!CFG.debug) return;
    try { console.log.apply(console, ['[tm-bot]'].concat(Array.prototype.slice.call(arguments))); } catch (_) {}
  }

  function emitEvent(event) {
    // Один строковый аргумент — требование CDP-биндинга.
    var fn = root.__tmBotOnEvent;
    if (typeof fn !== 'function') return;
    try {
      var res = fn(JSON.stringify(event));
      if (res && typeof res.catch === 'function') res.catch(function () {});
    } catch (_) {}
  }

  function toBase64(int16) {
    var bytes = new Uint8Array(int16.buffer, int16.byteOffset, int16.byteLength);
    var binary = '';
    var STEP = 0x8000;
    for (var i = 0; i < bytes.length; i += STEP) {
      binary += String.fromCharCode.apply(null, bytes.subarray(i, i + STEP));
    }
    return btoa(binary);
  }

  function ensureAudioContext() {
    if (!state.ctx) {
      var AC = root.AudioContext || root.webkitAudioContext;
      if (!AC) return null;
      state.ctx = new AC({ sampleRate: SR, latencyHint: 'playback' });
    }
    if (state.ctx.state === 'suspended') {
      var p = state.ctx.resume();
      if (p && typeof p.catch === 'function') p.catch(function () {});
    }
    return state.ctx;
  }

  function hookTrack(track, origin, streamId) {
    if (!track || track.kind !== 'audio') return;
    if (state.tracks.has(track.id)) return;
    var ctx = ensureAudioContext();
    if (!ctx) return;

    var source, proc, sink;
    try {
      source = ctx.createMediaStreamSource(new root.MediaStream([track]));
      proc = ctx.createScriptProcessor(CHUNK, 1, 1);
      sink = ctx.createGain();
      sink.gain.value = 0;
    } catch (e) {
      state.audioErrors += 1;
      state.lastError = String(e && e.message ? e.message : e);
      return;
    }

    var info = {
      id: track.id,
      label: track.label || '',
      streamId: streamId || '',
      origin: origin || 'track',
      frames: 0,
      startedAt: null,
      lastFrameAt: null,
      lastRms: 0,
      ended: false,
    };
    state.tracks.set(track.id, info);
    state.order.push(track.id);

    emitEvent({
      type: 'track',
      at: Date.now(),
      trackId: track.id,
      label: info.label,
      streamId: info.streamId,
      origin: info.origin,
      contextSampleRate: ctx.sampleRate,
      contextState: ctx.state,
    });

    proc.onaudioprocess = function (e) {
      if (!state.capturing) return;
      var input = e.inputBuffer.getChannelData(0);
      var pcm = new Int16Array(CHUNK);
      var sum = 0;
      for (var i = 0; i < CHUNK; i++) {
        var x = input[i];
        sum += x * x;
        var v = x < -1 ? -1 : x > 1 ? 1 : x;
        pcm[i] = v < 0 ? Math.round(v * 32768) : Math.round(v * 32767);
      }
      var now = Date.now();
      var rms = Math.sqrt(sum / CHUNK);
      if (info.frames === 0) info.startedAt = now - CHUNK_MS;
      var frameStart = info.startedAt + info.frames * CHUNK_MS;
      var frameIndex = info.frames;
      info.frames += 1;
      info.lastFrameAt = now;
      info.lastRms = rms;
      state.sentFrames += 1;

      var fn = root.__tmBotOnAudio;
      if (typeof fn !== 'function') return;
      try {
        // CDP-биндинг (Runtime.addBinding) принимает ровно один строковый аргумент,
        // поэтому все поля кадра упаковываем в одну JSON-строку.
        var res = fn(JSON.stringify([info.id, frameIndex, Math.round(frameStart), rms, toBase64(pcm)]));
        if (res && typeof res.catch === 'function') res.catch(function () {});
      } catch (_) {}
    };

    source.connect(proc);
    proc.connect(sink);
    sink.connect(ctx.destination);
    info.nodes = { source: source, proc: proc, sink: sink };

    track.addEventListener('ended', function () {
      info.ended = true;
      emitEvent({ type: 'track_end', at: Date.now(), trackId: track.id, frames: info.frames });
    });
  }

  // Перехват RTCPeerConnection: ловим событие 'track' у каждого соединения.
  var OrigPC = root.RTCPeerConnection;
  if (typeof OrigPC === 'function') {
    var WrappedPC = function () {
      var pc = new OrigPC(...arguments);
      try {
        pc.addEventListener('track', function (ev) {
          var streamId = ev.streams && ev.streams[0] ? ev.streams[0].id : '';
          if (ev.track && ev.track.kind === 'audio') {
            hookTrack(ev.track, 'track-event', streamId);
          }
          if (ev.streams) {
            for (var i = 0; i < ev.streams.length; i++) {
              var audioTracks = ev.streams[i].getAudioTracks();
              for (var j = 0; j < audioTracks.length; j++) hookTrack(audioTracks[j], 'track-stream', ev.streams[i].id);
            }
          }
        });
      } catch (_) {}
      return pc;
    };
    WrappedPC.prototype = OrigPC.prototype;
    Object.setPrototypeOf(WrappedPC, OrigPC);
    root.RTCPeerConnection = WrappedPC;
  }

  // Иногда дорожки уже лежат в srcObject медиаэлементов (если что-то не поймали на 'track').
  function sweepMediaElements() {
    try {
      var nodes = document.querySelectorAll('audio, video');
      for (var i = 0; i < nodes.length; i++) {
        var obj = nodes[i].srcObject;
        if (!obj || typeof obj.getAudioTracks !== 'function') continue;
        var list = obj.getAudioTracks();
        for (var j = 0; j < list.length; j++) hookTrack(list[j], 'media-element', obj.id || '');
      }
    } catch (_) {}
  }

  // ---------------------------------------------------------------------------------------------
  // Наблюдение за ростером/говорящим
  // ---------------------------------------------------------------------------------------------

  var readRoster = createRosterReader({ selfName: CFG.selfName });
  var lastRosterSig = null;
  var lastRosterEmitAt = 0;

  function pollRoster() {
    var read;
    try {
      read = readRoster(document);
    } catch (e) {
      return;
    }
    var at = Date.now();
    var inCall = !!read.inCall;
    // Кадры вне звонка (оболочка, пре-джойн) молчат, пока не побывали в звонке.
    if (!inCall && !state.inCall) return;
    var participants = read.participants || [];
    var speakingIds = read.speakingIds || [];
    var sig = inCall ? JSON.stringify([participants, speakingIds]) : 'not-in-call';
    if (sig !== lastRosterSig || (inCall && at - lastRosterEmitAt >= CFG.heartbeatMs)) {
      state.inCall = inCall;
      lastRosterSig = sig;
      lastRosterEmitAt = at;
      emitEvent({ type: 'state', at: at, inCall: inCall, participants: participants, speakingIds: speakingIds });
    }
  }

  function snapshotRoster() {
    try {
      return readRoster(document);
    } catch (_) {
      return { inCall: false };
    }
  }

  if (CFG.pollMs > 0) {
    setInterval(pollRoster, CFG.pollMs);
    setInterval(sweepMediaElements, 2000);
    pollRoster();
  }

  // ---------------------------------------------------------------------------------------------
  // API для хоста
  // ---------------------------------------------------------------------------------------------

  function status() {
    var read = snapshotRoster();
    var tracks = [];
    state.order.forEach(function (id) {
      var t = state.tracks.get(id);
      tracks.push({
        id: t.id,
        label: t.label,
        streamId: t.streamId,
        origin: t.origin,
        frames: t.frames,
        startedAt: t.startedAt,
        lastFrameAt: t.lastFrameAt,
        lastRms: t.lastRms,
        ended: t.ended,
      });
    });
    return {
      inCall: !!read.inCall,
      participants: read.participants || [],
      speakingIds: read.speakingIds || [],
      tracks: tracks,
      frames: state.sentFrames,
      captured: state.capturing,
      ctxState: state.ctx ? state.ctx.state : null,
      ctxSampleRate: state.ctx ? state.ctx.sampleRate : null,
      audioErrors: state.audioErrors,
      lastError: state.lastError,
    };
  }

  function stop() {
    state.capturing = false;
    state.tracks.forEach(function (t) {
      try {
        if (t.nodes) {
          t.nodes.proc.onaudioprocess = null;
          t.nodes.source.disconnect();
          t.nodes.proc.disconnect();
          t.nodes.sink.disconnect();
        }
      } catch (_) {}
    });
    emitEvent({ type: 'stopped', at: Date.now(), frames: state.sentFrames });
    return true;
  }

  root.__tmBot = {
    installed: true,
    status: status,
    stop: stop,
    readRoster: function () { return snapshotRoster(); },
  };

  log('installed', JSON.stringify({ SR: SR, CHUNK: CHUNK, selfName: CFG.selfName }));
})();
