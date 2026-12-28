// Тесты чтения ростера и говорящих из DOM Телемоста (bot/capture-init.js -> createRosterReader).
import test from 'node:test';
import assert from 'node:assert/strict';
import { loadFixture, makeReader } from './fixtures/helpers.mjs';

// Результаты приходят из другого JS-контекста (jsdom) — приводим к обычным объектам.
const plain = (v) => JSON.parse(JSON.stringify(v));

test('галерея: участники, своя плитка, скрытые и говорящие', () => {
  const dom = loadFixture('gallery.html');
  const read = makeReader(dom, { selfName: 'Бот-секретарь' });
  const res = plain(read(dom.window.document));
  assert.equal(res.inCall, true);
  assert.deepEqual(
    res.participants.map((p) => [p.name, p.isSelf]),
    [
      ['Бот-секретарь', true],
      ['Анна Петрова', false],
      ['Boris Ivanov', false],
      ['Chen Wei', false],
    ]
  );
  // Boris выключил микрофон — его рамка не считается; скрытая плитка не в счёте; своя — тоже.
  const byId = Object.fromEntries(res.participants.map((p) => [p.id, p.name]));
  assert.deepEqual(res.speakingIds.map((id) => byId[id]), ['Анна Петрова']);
});

test('галерея: говорят двое одновременно', () => {
  const dom = loadFixture('speaking-two.html');
  const read = makeReader(dom, { selfName: 'Бот-секретарь' });
  const res = plain(read(dom.window.document));
  const byId = Object.fromEntries(res.participants.map((p) => [p.id, p.name]));
  assert.deepEqual(res.speakingIds.map((id) => byId[id]).sort(), ['Boris Ivanov', 'Анна Петрова'].sort());
});

test('режим докладчика: одна дорожка — один участник', () => {
  const dom = loadFixture('speaker-view.html');
  const read = makeReader(dom, { selfName: 'Бот-секретарь' });
  const res = plain(read(dom.window.document));
  assert.deepEqual(res.participants.map((p) => p.name), ['Boris Ivanov', 'Бот-секретарь', 'Chen Wei']);
  const byId = Object.fromEntries(res.participants.map((p) => [p.id, p.name]));
  assert.deepEqual(res.speakingIds.map((id) => byId[id]), ['Boris Ivanov']);
});

test('демонстрация экрана: безымянный экран пропускается, докладчик говорящий', () => {
  const dom = loadFixture('screen-share.html');
  const read = makeReader(dom, { selfName: 'Бот-секретарь' });
  const res = plain(read(dom.window.document));
  assert.deepEqual(res.participants.map((p) => p.name), ['Бот-секретарь', 'Анна Петрова', 'Chen Wei']);
  const byId = Object.fromEntries(res.participants.map((p) => [p.id, p.name]));
  assert.deepEqual(res.speakingIds.map((id) => byId[id]), ['Анна Петрова']);
});

test('до входа и вне звонка ростер пуст', () => {
  for (const name of ['prejoin.html', 'not-a-call.html']) {
    const dom = loadFixture(name);
    const read = makeReader(dom);
    assert.deepEqual(plain(read(dom.window.document)), { inCall: false });
  }
});

test('одинаковые имена: говорящий не определяется, участники остаются', () => {
  const dom = loadFixture('gallery.html');
  const doc = dom.window.document;
  const tile = doc.querySelectorAll('.tile')[2];
  tile.querySelector('span[title]').setAttribute('title', 'Анна Петрова');
  tile.querySelector('span[title]').textContent = 'Анна Петрова';
  const read = makeReader(dom, { selfName: 'Бот-секретарь' });
  const res = plain(read(doc));
  assert.equal(res.participants.length, 4);
  assert.deepEqual(res.speakingIds, []);
});

test('id плитки стабилен между чтениями и меняется при переименовании', () => {
  const dom = loadFixture('gallery.html');
  const read = makeReader(dom, { selfName: 'Бот-секретарь' });
  const doc = dom.window.document;
  const first = plain(read(doc));
  const second = plain(read(doc));
  assert.deepEqual(first.participants.map((p) => p.id), second.participants.map((p) => p.id));

  const span = doc.querySelectorAll('.tile')[1].querySelector('span[title]');
  span.setAttribute('title', 'Анна П.');
  span.textContent = 'Анна П.';
  const third = plain(read(doc));
  assert.notEqual(third.participants[1].id, second.participants[1].id);
  assert.equal(third.participants[1].name, 'Анна П.');
});

test('имя из data-video-root без video не ломает чтение; своя плитка определяется по имени', () => {
  const dom = loadFixture('gallery.html');
  const read = makeReader(dom, { selfName: 'Анна Петрова' });
  const res = plain(read(dom.window.document));
  // Зеркальной плитки с таким именем нет, но имя совпало с именем бота.
  assert.equal(res.participants.find((p) => p.name === 'Анна Петрова').isSelf, true);
  // Своя плитка «Бот-секретарь» зеркальная — тоже isSelf.
  assert.equal(res.participants.find((p) => p.name === 'Бот-секретарь').isSelf, true);
});
