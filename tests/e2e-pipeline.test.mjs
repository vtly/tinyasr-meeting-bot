// Сквозной тест: мок-Телемост -> bot/join.mjs (запись) -> python -m telemost_bot transcribe (TinyASR) -> transcript.md.
// Нужны собранная libtinyasr, скачанные модели и .venv (scripts/setup.sh); иначе тест пропускается.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { runJoin } from '../bot/join.mjs';
import { startMockTelemost } from './mock-telemost.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const PY = path.join(ROOT, '.venv', 'bin', 'python');
const LIB = ['libtinyasr.dylib', 'libtinyasr.so'].map((n) => path.join(ROOT, 'vendor', n)).find((p) => fs.existsSync(p));
const MODEL = path.join(ROOT, 'models', 'en-ru-uk.tzf');
const AUDIO = fs.existsSync(new URL('./sim/audio/anna.wav', import.meta.url));
const missing = !fs.existsSync(PY) ? 'нет .venv' : !LIB ? 'нет libtinyasr' : !fs.existsSync(MODEL) ? 'нет модели en-ru-uk' : !AUDIO ? 'нет tests/sim/audio' : '';

test('сквозной сценарий: запись встречи и расшифровка по спикерам в Markdown', { timeout: 180000, ...(missing ? { skip: `пропуск: ${missing}` } : {}) }, async () => {
  const mock = await startMockTelemost();
  const outDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tmbot-e2e-'));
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

    const output = execFileSync(PY, ['-m', 'telemost_bot', 'transcribe', result.sessionDir], {
      cwd: ROOT,
      env: { ...process.env, PYTHONPATH: path.join(ROOT, 'python') },
      encoding: 'utf8',
    });
    assert.match(output, /Готово/);

    const md = fs.readFileSync(path.join(result.sessionDir, 'transcript.md'), 'utf8');
    const json = JSON.parse(fs.readFileSync(path.join(result.sessionDir, 'transcript.json'), 'utf8'));

    assert.equal(json.language.code, 'ru');
    assert.equal(json.diarization.mode, 'tracks');
    assert.deepEqual(json.speakers.slice().sort(), ['Boris Ivanov', 'Анна Петрова'].sort());
    assert.ok(md.includes('Анна Петрова'), 'в Markdown нет спикера «Анна Петрова»');
    assert.ok(md.includes('Boris Ivanov'), 'в Markdown нет спикера «Boris Ivanov»');
    assert.match(md, /\*\*\[\d{2}:\d{2}\] Анна Петрова:\*\*/);
    assert.match(md, /\*\*\[\d{2}:\d{2}\] Boris Ivanov:\*\*/);
    assert.ok(/добрый день/i.test(md), 'не распознана реплика Анны');
    assert.ok(/согласен с предложением/i.test(md), 'не распознана реплика Бориса');

    // Реплики идут в правильном порядке и с верными спикерами.
    const blocks = json.speakersBlocks;
    assert.equal(blocks[0].speaker, 'Анна Петрова');
    assert.equal(blocks[1].speaker, 'Boris Ivanov');
    assert.ok(blocks[1].start > blocks[0].end - 1.0, 'вторая реплика должна начинаться позже первой');
    assert.ok(blocks.every((b) => b.utterances.every((u) => u.track)), 'у реплик должна быть указана дорожка');

    // Артефакты: WAV-файлы и JSON.
    assert.ok(fs.existsSync(path.join(result.sessionDir, 'audio', 'mix.wav')));
    assert.ok(fs.existsSync(path.join(result.sessionDir, 'audio', 't1.wav')));
    assert.ok(fs.existsSync(path.join(result.sessionDir, 'transcript.json')));
  } finally {
    await mock.close();
    fs.rmSync(outDir, { recursive: true, force: true });
  }
});
