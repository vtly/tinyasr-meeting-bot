// Интеграционный тест сценария подключения bot/join.mjs на мок-Телемосте (tests/mock-telemost.mjs):
// онбординг-попап -> «Продолжить в браузере» -> экран подключения в iframe -> имя, выключение
// микрофона и камеры -> «Подключиться» -> запись двух дорожек -> экран «Вы покинули встречу» -> финализация.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { runJoin } from '../bot/join.mjs';
import { startMockTelemost } from './mock-telemost.mjs';

const audioAvailable = fs.existsSync(new URL('./sim/audio/anna.wav', import.meta.url));

test('runJoin: подключение, запись и корректное завершение на мок-Телемосте', { timeout: 150000, skip: !audioAvailable && 'нет tests/sim/audio/*.wav (запустите tests/sim/make_audio.sh)' }, async () => {
  const mock = await startMockTelemost();
  const outDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tmbot-join-'));
  try {
    const result = await runJoin({
      url: mock.url,
      name: 'Тест-бот',
      outDir,
      headed: false,
      debug: false,
      browserName: 'chromium',
      maxDurationSec: 120,
      aloneTimeoutSec: 30,
      emptyTimeoutSec: 60,
      waitingRoomTimeoutSec: 30,
      joinTimeoutSec: 20,
      allowedHosts: new Set(['127.0.0.1']),
    });

    assert.equal(result.meta.endedReason, 'meeting_ended');
    assert.equal(result.meta.botName, 'Тест-бот');
    assert.equal(result.meta.tracks.length, 2, 'должно быть записано 2 дорожки (Анна и Boris)');
    for (const tr of result.meta.tracks) {
      assert.ok(tr.frames > 20, `в дорожке ${tr.key} слишком мало кадров: ${tr.frames}`);
    }

    const joined = mock.state.find((s) => s.phase === 'joined');
    assert.ok(joined, 'страница не сообщила о входе в звонок');
    assert.equal(joined.name, 'Тест-бот', 'бот должен ввести своё имя на экране подключения');
    assert.equal(joined.micMuted, true, 'микрофон должен быть выключен до входа');
    assert.equal(joined.camMuted, true, 'камера должна быть выключена до входа');
    assert.ok(mock.state.some((s) => s.phase === 'ended'), 'симуляция встречи не дошла до конца');

    assert.ok(result.meta.participantsSeen.includes('Анна Петрова'));
    assert.ok(result.meta.participantsSeen.includes('Boris Ivanov'));

    const events = fs
      .readFileSync(path.join(result.sessionDir, 'events.jsonl'), 'utf8')
      .trim()
      .split('\n')
      .map((line) => JSON.parse(line));
    const states = events.filter((e) => e.type === 'state' && e.inCall);
    assert.ok(states.length >= 2, 'в событиях нет снимков состояния звонка');
    assert.ok(states.some((e) => e.speakingIds.length > 0), 'индикатор говорящего ни разу не сработал');
    assert.ok(events.some((e) => e.type === 'track_end' || e.type === 'stopped'));

    const meta = JSON.parse(fs.readFileSync(path.join(result.sessionDir, 'meta.json'), 'utf8'));
    assert.equal(meta.endedReason, 'meeting_ended');
    assert.ok(meta.joinEpochMs > 0);
    assert.ok(meta.tracks.every((t) => fs.existsSync(path.join(result.sessionDir, 'audio', `${t.key}.pcm`))));
  } finally {
    await mock.close();
    fs.rmSync(outDir, { recursive: true, force: true });
  }
});
