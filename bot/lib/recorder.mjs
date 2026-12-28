// SessionRecorder — принимает аудиокадры и события из страницы (через exposeFunction) и пишет их на диск:
//
//   <sessionDir>/meta.json              — метаданные встречи (пишутся в начале и в конце)
//   <sessionDir>/events.jsonl           — события страницы: дорожки, ростер, говорящие
//   <sessionDir>/audio/tracks.jsonl     — метаданные дорожек (t1, t2, …)
//   <sessionDir>/audio/t1.pcm           — Int16 LE, моно, 16 кГц, начиная с первого кадра дорожки
//   <sessionDir>/audio/t1.rms.jsonl     — громкость каждого кадра: {i, at, rms}
//
// Всё пишется синхронно и сразу: если вкладка/браузер упадёт, уже записанное останется на диске.

import fs from 'node:fs';
import path from 'node:path';

export function timestampSlug(date = new Date()) {
  const p = (n) => String(n).padStart(2, '0');
  return (
    `${date.getFullYear()}-${p(date.getMonth() + 1)}-${p(date.getDate())}_` +
    `${p(date.getHours())}-${p(date.getMinutes())}-${p(date.getSeconds())}`
  );
}

export class SessionRecorder {
  constructor(sessionDir, { sampleRate = 16000, chunkSamples = 4096, log = () => {} } = {}) {
    this.dir = path.resolve(sessionDir);
    this.audioDir = path.join(this.dir, 'audio');
    fs.mkdirSync(this.audioDir, { recursive: true });

    this.sampleRate = sampleRate;
    this.chunkSamples = chunkSamples;
    this.chunkMs = (chunkSamples / sampleRate) * 1000;
    this.frameBytes = chunkSamples * 2;
    this.log = log;

    this.eventsPath = path.join(this.dir, 'events.jsonl');
    this.tracksPath = path.join(this.audioDir, 'tracks.jsonl');
    this.metaPath = path.join(this.dir, 'meta.json');

    this.eventsFd = fs.openSync(this.eventsPath, 'a');
    this.tracksFd = fs.openSync(this.tracksPath, 'a');

    this.tracks = new Map(); // trackId -> track state
    this.trackList = [];
    this.participantsSeen = new Set();
    this.stats = { audioFrames: 0, events: 0, gaps: 0, staleFrames: 0, bytes: 0 };
    this.closed = false;
  }

  /** Подключить приём данных к странице. Вызывать до page.goto(). */
  async attach(page) {
    await page.exposeFunction('__tmBotOnAudio', (trackId, frameIndex, frameStartMs, rms, b64) => {
      this.onAudio(trackId, frameIndex, frameStartMs, rms, b64);
    });
    await page.exposeFunction('__tmBotOnEvent', (json) => {
      this.onEvent(json);
    });
  }

  _appendTrackLine(tr) {
    const line = JSON.stringify({
      index: tr.index,
      key: tr.key,
      trackId: tr.trackId,
      label: tr.label,
      streamId: tr.streamId,
      origin: tr.origin,
      at: tr.registeredAt,
    });
    fs.writeSync(this.tracksFd, line + '\n');
  }

  ensureTrack(trackId, info = {}) {
    let tr = this.tracks.get(trackId);
    if (tr) {
      let changed = false;
      for (const field of ['label', 'streamId', 'origin']) {
        if (!tr[field] && info[field]) {
          tr[field] = String(info[field]);
          changed = true;
        }
      }
      if (changed) this._appendTrackLine(tr);
      return tr;
    }
    const index = this.trackList.length + 1;
    tr = {
      index,
      key: `t${index}`,
      trackId,
      label: info.label ? String(info.label) : '',
      streamId: info.streamId ? String(info.streamId) : '',
      origin: info.origin ? String(info.origin) : '',
      registeredAt: Number.isFinite(info.at) ? info.at : Date.now(),
      firstFrameAt: null,
      nextFrame: 0,
      frames: 0,
      bytes: 0,
      pcmPath: path.join(this.audioDir, `t${index}.pcm`),
      rmsPath: path.join(this.audioDir, `t${index}.rms.jsonl`),
      pcmFd: null,
      rmsFd: null,
    };
    this.tracks.set(trackId, tr);
    this.trackList.push(tr);
    this._appendTrackLine(tr);
    this.log(`Дорожка ${tr.key} (${trackId}${tr.streamId ? ', stream ' + tr.streamId : ''})`);
    return tr;
  }

  onEvent(json) {
    if (this.closed) return;
    let evt;
    try {
      evt = JSON.parse(json);
    } catch {
      return;
    }
    this.stats.events += 1;
    fs.writeSync(this.eventsFd, JSON.stringify(evt) + '\n');

    if (evt.type === 'track' && evt.trackId) {
      this.ensureTrack(evt.trackId, evt);
    } else if (evt.type === 'state' && Array.isArray(evt.participants)) {
      for (const p of evt.participants) {
        if (p && !p.isSelf && p.name) this.participantsSeen.add(String(p.name));
      }
    }
  }

  onAudio(trackId, frameIndex, frameStartMs, rms, b64) {
    if (this.closed) return;
    const tr = this.ensureTrack(trackId);
    if (frameIndex < tr.nextFrame) {
      this.stats.staleFrames += 1;
      return;
    }
    if (tr.pcmFd === null) {
      tr.pcmFd = fs.openSync(tr.pcmPath, 'a');
      tr.rmsFd = fs.openSync(tr.rmsPath, 'a');
    }
    if (tr.firstFrameAt === null) tr.firstFrameAt = frameStartMs;

    // Пропуск кадров (вкладка подвисла и т.п.) — заполняем тишиной, чтобы таймлайн не съехал.
    const gap = frameIndex - tr.nextFrame;
    if (gap > 0) {
      const zeroFrames = Math.min(gap, 4000); // не больше ~17 минут тишины за один пропуск
      const zeros = Buffer.alloc(this.frameBytes);
      let rmsChunk = '';
      for (let k = 0; k < zeroFrames; k++) {
        fs.writeSync(tr.pcmFd, zeros);
        rmsChunk += JSON.stringify({ i: tr.nextFrame + k, at: null, rms: 0 }) + '\n';
        tr.bytes += this.frameBytes;
        this.stats.bytes += this.frameBytes;
      }
      fs.writeSync(tr.rmsFd, rmsChunk);
      tr.nextFrame += zeroFrames;
      this.stats.gaps += 1;
    }

    let buf = Buffer.from(b64, 'base64');
    if (buf.length !== this.frameBytes) {
      if (buf.length > this.frameBytes) buf = buf.subarray(0, this.frameBytes);
      else buf = Buffer.concat([buf, Buffer.alloc(this.frameBytes - buf.length)]);
    }
    fs.writeSync(tr.pcmFd, buf);

    const rmsLine = JSON.stringify({
      i: frameIndex,
      at: Number.isFinite(frameStartMs) ? Math.round(frameStartMs) : null,
      rms: Number.isFinite(rms) ? Number(rms.toFixed(5)) : 0,
    });
    fs.writeSync(tr.rmsFd, rmsLine + '\n');

    tr.nextFrame = frameIndex + 1;
    tr.frames += 1;
    tr.bytes += buf.length;
    this.stats.audioFrames += 1;
    this.stats.bytes += buf.length;
  }

  writeMeta(meta) {
    const tmp = `${this.metaPath}.tmp`;
    fs.writeFileSync(tmp, JSON.stringify(meta, null, 2) + '\n');
    fs.renameSync(tmp, this.metaPath);
  }

  /** Закрыть файлы и записать итоговый meta.json. */
  finalize(meta) {
    if (this.closed) return meta;
    this.closed = true;
    for (const tr of this.trackList) {
      try {
        if (tr.pcmFd !== null) fs.closeSync(tr.pcmFd);
        if (tr.rmsFd !== null) fs.closeSync(tr.rmsFd);
      } catch {}
      tr.pcmFd = null;
      tr.rmsFd = null;
    }
    try { fs.closeSync(this.eventsFd); } catch {}
    try { fs.closeSync(this.tracksFd); } catch {}

    const full = {
      ...meta,
      participantsSeen: Array.from(this.participantsSeen),
      tracks: this.trackList.map((tr) => ({
        index: tr.index,
        key: tr.key,
        trackId: tr.trackId,
        label: tr.label,
        streamId: tr.streamId,
        origin: tr.origin,
        registeredAt: tr.registeredAt,
        firstFrameAt: tr.firstFrameAt,
        frames: tr.frames,
        bytes: tr.bytes,
      })),
      stats: this.stats,
    };
    this.writeMeta(full);
    return full;
  }
}
