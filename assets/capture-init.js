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
      platform: '',
    },
    root.__tmBotConfig || {}
  );

  var SR = CFG.sampleRate;
  var CHUNK = CFG.chunkSamples;
  var CHUNK_MS = (CHUNK / SR) * 1000;

  var HOSTNAME = '';
  try {
    HOSTNAME = String((root.location && root.location.hostname) || '');
  } catch (_) {}
  var IS_TEAMS =
    CFG.platform === 'teams' ||
    /(^|\.)teams\.(microsoft|live)\.(com|us)$/i.test(HOSTNAME) ||
    /(^|\.)teams\.cloud\.microsoft$/i.test(HOSTNAME);
  var IS_NEXTCLOUD = CFG.platform === 'nextcloud';

  // Nextcloud Talk при входе в звонок включает микрофон и камеру, если в BrowserStorage
  // (localStorage Nextcloud) нет флагов audioDisabled_<token>/videoDisabled_<token>.
  // Выставляем их до загрузки скриптов Talk, чтобы бот входил с выключенными устройствами.
  if (IS_NEXTCLOUD) {
    try {
      var ncPathMatch = String((root.location && root.location.pathname) || '').match(/\/call\/([^/?#]+)/i);
      var ncToken = '';
      if (ncPathMatch) {
        try { ncToken = decodeURIComponent(ncPathMatch[1]); } catch (_) { ncToken = ncPathMatch[1]; }
      }
      if (ncToken) {
        var ncScope = 'nextcloud_per_' + root.btoa('talk') + '_';
        root.localStorage.setItem(ncScope + 'audioDisabled_' + ncToken, 'true');
        root.localStorage.setItem(ncScope + 'videoDisabled_' + ncToken, 'true');
      }
    } catch (_) {}
  }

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

  // ---------------------------------------------------------------------------------------------
  // Чтение ростера и говорящего из DOM Microsoft Teams (веб-клиент)
  // ---------------------------------------------------------------------------------------------

  var TEAMS_HANGUP_SELECTORS = [
    'button[id="hangup-button"]',
    'button[data-tid="hangup-main-btn"]',
    'button[aria-label="Leave"]',
    'button[aria-label="Leave call"]',
    'button[aria-label*="Leave call" i]',
    'button[aria-label="Покинуть"]',
    'button[aria-label="Выйти"]',
    'button[aria-label*="Покинуть" i]',
    'button[aria-label*="Выйти из" i]',
  ];
  var TEAMS_PARTICIPANT_SELECTORS = [
    '[data-tid="voice-level-stream-outline"]',
    '[data-stream-type][data-tid]',
    '[data-tid*="participant-tile"]',
    '[data-tid*="participantTile"]',
    '[data-tid*="video-tile"]',
    '[data-tid*="videoTile"]',
    '[data-participant-id]',
    '[data-user-id]',
    '[data-object-id]',
    '[data-acc-element-id]',
  ];
  var TEAMS_NAME_SELECTORS = [
    '[data-tid*="display-name"]',
    '[data-tid*="participant-name"]',
    '[data-tid*="user-name"]',
    'span[title]',
    'div[title]',
    '[title]',
    '.participant-name',
    '.display-name',
    '.user-name',
    '.roster-item-name',
    '.video-tile-name',
  ];
  var TEAMS_CONTROL_WORDS = {
    mute: 1, unmute: 1, leave: 1, join: 1, chat: 1, people: 1, participants: 1, more: 1,
    camera: 1, microphone: 1, mic: 1, share: 1, raise: 1, react: 1, settings: 1, close: 1,
    dismiss: 1, open: 1, show: 1, hide: 1, pin: 1, unpin: 1, pop: 1, out: 1, expand: 1,
    collapse: 1, stop: 1, start: 1, record: 1, meeting: 1, calling: 1, speaker: 1, audio: 1,
    video: 1, 'выключить': 1, 'включить': 1, 'покинуть': 1, 'выйти': 1, 'присоединиться': 1,
    'настройки': 1, 'закрыть': 1, 'открыть': 1, 'показать': 1, 'скрыть': 1, 'участники': 1,
    'чат': 1, 'поделиться': 1, 'камера': 1, 'микрофон': 1, 'ответить': 1, 'поднять': 1,
  };

  function teamsNorm(value) {
    return String(value == null ? '' : value).replace(/\s+/g, ' ').trim();
  }

  function teamsHasVisible(doc, selectors) {
    for (var s = 0; s < selectors.length; s++) {
      var list;
      try { list = doc.querySelectorAll(selectors[s]); } catch (_) { continue; }
      for (var i = 0; i < list.length; i++) {
        if (shown(list[i])) return true;
      }
    }
    return false;
  }

  function teamsButtonLabel(el) {
    var text = '';
    try {
      text = (el.textContent || '') + ' ' + (el.getAttribute('aria-label') || '') + ' ' + (el.getAttribute('title') || '');
    } catch (_) {}
    return text.replace(/\s+/g, ' ').trim().toLowerCase();
  }

  function teamsJoinVisible(doc) {
    if (
      teamsHasVisible(doc, [
        'button[data-tid="prejoin-join-button"]',
        'button[data-tid="join-now-button"]',
        'input[data-tid="prejoin-display-name-input"]',
      ])
    ) {
      return true;
    }
    var buttons;
    try { buttons = doc.querySelectorAll('button, [role="button"]'); } catch (_) { return false; }
    for (var i = 0; i < buttons.length; i++) {
      if (!shown(buttons[i])) continue;
      var t = teamsButtonLabel(buttons[i]);
      if (t === 'join now' || t === 'join meeting' || t.indexOf('присоединиться сейчас') !== -1) return true;
    }
    return false;
  }

  function teamsInCall(doc) {
    if (!teamsHasVisible(doc, TEAMS_HANGUP_SELECTORS)) return false;
    if (teamsJoinVisible(doc)) return false;
    return true;
  }

  function teamsIsControlToken(value) {
    var t = value.toLowerCase();
    if (/^(voice-level|video-stream|video-?tile|participant-tile|participanttile|mic[_-]|toggle[_-]|hangup|calling|roster|chat|share|more|leave|join|prejoin|audio|video|raise|react|background|fullscreen)/.test(t)) {
      return false;
    }
    if (/^[a-z0-9._-]+$/.test(t) && /[-_]/.test(t)) return false;
    if (/^\d+$/.test(t)) return false;
    if (/^\d{1,2}:\d{2}/.test(t)) return false;
    return true;
  }

  function teamsLooksLikeName(value) {
    var t = teamsNorm(value);
    if (!t || t.length > 100) return false;
    if (!/[A-Za-z\u00C0-\u024F\u0400-\u04FF]/.test(t)) return false;
    if (!teamsIsControlToken(t)) return false;
    var first = t.toLowerCase().split(/[\s,.:;()]+/)[0];
    if (TEAMS_CONTROL_WORDS[first]) return false;
    return true;
  }

  function teamsDisplayName(raw) {
    return teamsNorm(raw).replace(/\s*\((you|вы)\)\s*$/i, '');
  }

  function teamsSelfMatch(raw, selfName) {
    if (!selfName) return false;
    var a = teamsNorm(raw).toLowerCase();
    var b = teamsNorm(selfName).toLowerCase();
    if (a === b) return true;
    return teamsDisplayName(raw).toLowerCase() === b;
  }

  function teamsNameFromRoot(rootEl) {
    if (!rootEl) return null;
    var nodes = [];
    try {
      if (rootEl.matches && rootEl.matches('[data-stream-type][data-tid]')) nodes.push(rootEl);
      var streams = rootEl.querySelectorAll('[data-stream-type][data-tid]');
      for (var i = 0; i < streams.length; i++) nodes.push(streams[i]);
    } catch (_) {}
    for (var j = 0; j < nodes.length; j++) {
      var v = teamsNorm(nodes[j].getAttribute('data-tid'));
      if (teamsLooksLikeName(v)) return v;
    }
    for (var s = 0; s < TEAMS_NAME_SELECTORS.length; s++) {
      var list = [];
      try {
        if (rootEl.matches && rootEl.matches(TEAMS_NAME_SELECTORS[s])) list.push(rootEl);
      } catch (_) {}
      try {
        var found = rootEl.querySelectorAll(TEAMS_NAME_SELECTORS[s]);
        for (var k = 0; k < found.length; k++) list.push(found[k]);
      } catch (_) {}
      for (var n = 0; n < list.length; n++) {
        var el = list[n];
        var vals = [];
        try {
          vals.push(el.textContent);
          vals.push(el.getAttribute('title'));
          vals.push(el.getAttribute('aria-label'));
        } catch (_) {}
        for (var m = 0; m < vals.length; m++) {
          var text = teamsNorm(vals[m]);
          if (teamsLooksLikeName(text)) return text;
        }
      }
    }
    var aria = '';
    try { aria = teamsNorm(rootEl.getAttribute && rootEl.getAttribute('aria-label')); } catch (_) {}
    if (aria) {
      var firstPart = teamsNorm(aria.split(/[,|•·]/)[0]);
      if (teamsLooksLikeName(firstPart)) return firstPart;
    }
    var leaves;
    try { leaves = rootEl.querySelectorAll('*'); } catch (_) { leaves = []; }
    var checked = 0;
    for (var li = 0; li < leaves.length && checked < 120; li++) {
      var leaf = leaves[li];
      if (leaf.children && leaf.children.length) continue;
      checked += 1;
      var leafText = teamsNorm(leaf.textContent);
      if (teamsLooksLikeName(leafText)) return leafText;
    }
    return null;
  }

  function teamsRootFor(el) {
    var stream = null;
    try {
      if (el.matches && el.matches('[data-stream-type][data-tid]')) stream = el;
      if (!stream && el.closest) stream = el.closest('[data-stream-type][data-tid]');
      if (!stream && el.querySelector) stream = el.querySelector('[data-stream-type][data-tid]');
    } catch (_) {}
    if (stream) {
      var stable = null;
      try {
        stable = stream.closest(
          '[data-participant-id], [data-user-id], [data-object-id], [data-acc-element-id]'
        );
      } catch (_) {}
      return stable || stream;
    }
    var rootEl = null;
    try {
      rootEl = el.closest && el.closest(
        '[data-participant-id], [data-user-id], [data-object-id], [data-acc-element-id], ' +
        '[data-tid*="participant-tile"], [data-tid*="participantTile"], [data-tid*="video-tile"], [data-tid*="videoTile"]'
      );
    } catch (_) {}
    return rootEl || el;
  }

  function teamsHasSpeakingClass(el) {
    for (var node = el, depth = 0; node && depth < 10; node = node.parentElement, depth++) {
      try {
        if (node.classList && node.classList.contains('vdi-frame-occlusion')) return true;
      } catch (_) {}
    }
    return false;
  }

  function teamsAriaSpeaking(el) {
    if (!el) return false;
    try {
      if (el.getAttribute('aria-pressed') === 'true') return true;
      var attrs = ['aria-label', 'aria-live', 'aria-description'];
      for (var i = 0; i < attrs.length; i++) {
        var v = el.getAttribute(attrs[i]);
        if (!v) continue;
        if (/speaking|talking|говорит|выступает/i.test(v) && !/not\s+(speaking|talking)|muted|не\s+говорит/i.test(v)) {
          return true;
        }
      }
    } catch (_) {}
    return false;
  }

  function createTeamsRosterReader(options) {
    options = options || {};
    var counter = 0;
    var newId = options.newId || function () { counter += 1; return 'teams-tile-' + counter; };
    var selfName = options.selfName || '';
    var ids = new WeakMap();
    var outlineStates = new WeakMap();
    var HOLD_MS = 900;

    function idFor(rootEl, name) {
      var known = ids.get(rootEl);
      if (!known || known.name !== name) {
        known = { name: name, id: newId() };
        ids.set(rootEl, known);
      }
      return known.id;
    }

    function speaking(rootEl, outline, now) {
      if (outline && teamsHasSpeakingClass(outline)) return true;
      if (teamsHasSpeakingClass(rootEl)) return true;
      if (outline && teamsAriaSpeaking(outline)) return true;
      if (teamsAriaSpeaking(rootEl)) return true;
      if (!outline) return false;
      var style = '';
      try { style = String(outline.getAttribute('style') || '').replace(/\s+/g, ' ').trim(); } catch (_) {}
      var st = outlineStates.get(outline);
      if (!st) {
        outlineStates.set(outline, { style: style, lastChangeAt: 0 });
        return false;
      }
      if (style !== st.style) {
        st.style = style;
        st.lastChangeAt = now;
        return true;
      }
      return st.lastChangeAt > 0 && now - st.lastChangeAt <= HOLD_MS;
    }

    return function readTeamsRoster(doc) {
      if (!teamsInCall(doc)) return { inCall: false };
      var now = Date.now();
      var candidates = [];
      for (var s = 0; s < TEAMS_PARTICIPANT_SELECTORS.length; s++) {
        var list;
        try { list = doc.querySelectorAll(TEAMS_PARTICIPANT_SELECTORS[s]); } catch (_) { continue; }
        for (var i = 0; i < list.length; i++) candidates.push(list[i]);
      }
      var seen = new Set();
      var participants = [];
      var speakingIds = [];
      for (var c = 0; c < candidates.length; c++) {
        var el = candidates[c];
        var rootEl = teamsRootFor(el);
        if (seen.has(rootEl)) continue;
        var visible = false;
        try { visible = shown(rootEl) || shown(el); } catch (_) {}
        if (!visible) continue;
        var rawName = teamsNameFromRoot(rootEl) || teamsNameFromRoot(el);
        if (!rawName) continue;
        seen.add(rootEl);
        var name = teamsDisplayName(rawName) || rawName;
        var isSelf = teamsSelfMatch(rawName, selfName);
        if (!isSelf) {
          try {
            var video = rootEl.querySelector && rootEl.querySelector('video');
            if (video && mirrored(doc, video)) isSelf = true;
          } catch (_) {}
        }
        var id = idFor(rootEl, name);
        participants.push({ id: id, name: name, isSelf: isSelf });
        if (!isSelf) {
          var outline = null;
          try {
            if (rootEl.matches && rootEl.matches('[data-tid="voice-level-stream-outline"]')) outline = rootEl;
            else if (rootEl.querySelector) outline = rootEl.querySelector('[data-tid="voice-level-stream-outline"]');
          } catch (_) {}
          if (!outline && el) {
            try {
              if (el.matches && el.matches('[data-tid="voice-level-stream-outline"]')) outline = el;
              else if (el.querySelector) outline = el.querySelector('[data-tid="voice-level-stream-outline"]');
            } catch (_) {}
          }
          if (speaking(rootEl, outline, now) && speakingIds.indexOf(id) === -1) speakingIds.push(id);
        }
      }
      var uniqueNames = new Set(participants.map(function (p) { return p.name; }));
      if (uniqueNames.size !== participants.length) speakingIds = [];
      return { inCall: true, participants: participants, speakingIds: speakingIds };
    };
  }

  // ---------------------------------------------------------------------------------------------
  // Чтение ростера и говорящего из DOM Nextcloud Talk (веб-клиент)
  // ---------------------------------------------------------------------------------------------

  var NC_HANGUP_SELECTORS = [
    '.bottom-bar .leave-call',
    'button.leave-call',
    '.leave-call',
  ];

  function ncHasVisible(doc, selectors) {
    for (var s = 0; s < selectors.length; s++) {
      var list;
      try { list = doc.querySelectorAll(selectors[s]); } catch (_) { continue; }
      for (var i = 0; i < list.length; i++) {
        if (shown(list[i])) return true;
      }
    }
    return false;
  }

  function ncInCall(doc) {
    return ncHasVisible(doc, NC_HANGUP_SELECTORS);
  }

  function createNextcloudRosterReader(options) {
    options = options || {};
    var selfName = options.selfName || '';
    var fallbackKeys = new WeakMap();
    var fallbackCounter = 0;

    function keyFor(tile) {
      var attr = '';
      try {
        attr = (tile.getAttribute('data-tile-session-id') || tile.getAttribute('id') || '').trim();
      } catch (_) {}
      if (attr) return attr;
      var known = fallbackKeys.get(tile);
      if (!known) {
        fallbackCounter += 1;
        known = 'nc-tile-' + fallbackCounter;
        fallbackKeys.set(tile, known);
      }
      return known;
    }

    return function readNextcloudRoster(doc) {
      if (!ncInCall(doc)) return { inCall: false };
      var tiles;
      try { tiles = doc.querySelectorAll('.video-container'); } catch (_) { tiles = []; }
      var byKey = new Map();
      var ordered = [];
      var speakingKeys = new Set();
      for (var i = 0; i < tiles.length; i++) {
        var tile = tiles[i];
        try {
          if (tile.classList && tile.classList.contains('videoContainer-dummy')) continue;
        } catch (_) {}
        if (!shown(tile)) continue;
        var name = '';
        try {
          var nameEl = tile.querySelector('.participant-name');
          if (nameEl) name = teamsNorm(nameEl.textContent);
        } catch (_) {}
        if (!name) {
          try { name = teamsNorm(tile.getAttribute('aria-label')); } catch (_) {}
        }
        if (!name) continue;
        var key = keyFor(tile);
        var isSpeaking = false;
        try {
          if (tile.classList && tile.classList.contains('speaking')) isSpeaking = true;
          if (!isSpeaking && tile.querySelector('.participant-name--active')) isSpeaking = true;
        } catch (_) {}
        var participant = byKey.get(key);
        if (!participant) {
          participant = { id: 'nc-' + key, name: name, isSelf: false };
          byKey.set(key, participant);
          ordered.push({ key: key, participant: participant });
        }
        if (isSpeaking) speakingKeys.add(key);
      }

      var participants = [{ id: 'nextcloud-self', name: selfName || 'Вы', isSelf: true }];
      var speakingIds = [];
      for (var j = 0; j < ordered.length; j++) {
        var item = ordered[j];
        participants.push(item.participant);
        if (speakingKeys.has(item.key)) speakingIds.push(item.participant.id);
      }
      // Если два участника с одинаковым именем (включая бота) — не подписываем говорящего.
      var uniqueNames = new Set(participants.map(function (x) { return x.name; }));
      if (uniqueNames.size !== participants.length) speakingIds = [];
      return { inCall: true, participants: participants, speakingIds: speakingIds };
    };
  }

  root.__tmBotExports = {
    createRosterReader: createRosterReader,
    createTeamsRosterReader: createTeamsRosterReader,
    createNextcloudRosterReader: createNextcloudRosterReader,
  };

  if (CFG.testMode) {
    root.__tmBot = { installed: true, testMode: true };
    return;
  }

  // ---------------------------------------------------------------------------------------------
  // Microsoft Teams: не даём включить проприетарный WASM-кодек (audioWasmCodec), иначе нативные
  // WebRTC-дорожки не декодируются и запись идёт тишиной. Переключаем кодек обратно на Opus.
  // ---------------------------------------------------------------------------------------------

  function installTeamsCodecGuard() {
    try {
      var origFetch = root.fetch;
      if (typeof origFetch !== 'function') return;
      root.fetch = function (input, init) {
        var pending = origFetch.apply(root, arguments);
        var url = '';
        try {
          url = typeof input === 'string' ? input : (input && input.url) || String(input);
          url = new URL(url, root.location.href).pathname;
        } catch (_) {}
        if (!/^\/config\/v\d+\//i.test(url)) return pending;
        if (!pending || typeof pending.then !== 'function') return pending;
        return pending.then(function (res) {
          try {
            if (!res || res.status !== 200) return res;
            return res.clone().text().then(function (text) {
              var config;
              try { config = JSON.parse(text); } catch (_) { return res; }
              var changed = false;
              (function walk(node, depth) {
                if (!node || typeof node !== 'object' || depth > 40) return;
                for (var key in node) {
                  if (!Object.prototype.hasOwnProperty.call(node, key)) continue;
                  var child = node[key];
                  if (!child || typeof child !== 'object') continue;
                  if (key === 'audioWasmCodec') {
                    var en = child.enable;
                    if (en === true || en === 1 || String(en).toLowerCase() === 'true') {
                      child.enable = false;
                      changed = true;
                    }
                  } else {
                    walk(child, depth + 1);
                  }
                }
              })(config, 0);
              if (!changed) return res;
              var headers = new Headers(res.headers);
              headers.delete('content-encoding');
              headers.delete('content-length');
              var wrapped = new Response(JSON.stringify(config), {
                status: res.status,
                statusText: res.statusText,
                headers: headers,
              });
              try {
                Object.defineProperty(wrapped, 'url', { value: res.url });
                Object.defineProperty(wrapped, 'redirected', { value: res.redirected });
              } catch (_) {}
              return wrapped;
            }).catch(function () { return res; });
          } catch (_) {
            return res;
          }
        });
      };
    } catch (_) {}
  }

  if (IS_TEAMS) installTeamsCodecGuard();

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

  var readRoster = IS_TEAMS
    ? createTeamsRosterReader({ selfName: CFG.selfName })
    : IS_NEXTCLOUD
      ? createNextcloudRosterReader({ selfName: CFG.selfName })
      : createRosterReader({ selfName: CFG.selfName });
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
