// Симулятор встречи: проигрывает заранее сгенерированную речь «участников» в аудиодорожки
// (MediaStreamAudioDestinationNode) и присылает их в RTCPeerConnection событием 'track' —
// ровно так, как это делает входящий WebRTC-поток Телемоста. Параллельно подсвечивает
// говорящего в DOM. Проверяет весь путь: перехват WebRTC -> PCM -> TinyASR -> спикеры -> Markdown.
//
// Параметры URL:
//   files=anna,boris   какие участники «говорят» (файлы tests/sim/audio/<id>.wav)
//   mode=tracks|mixed  tracks — у каждого участника своя аудиодорожка (как отдельные треки WebRTC);
//                      mixed  — все говорят в одну общую дорожку (проверка запасного режима)
//   gap=2              пауза между репликами, сек
//   overlap=1.5        на сколько секунд следующая реплика перекрывает предыдущую (проверка наложения), сек

(async () => {
  const params = new URLSearchParams(location.search);
  const files = (params.get('files') || 'anna,boris').split(',').filter(Boolean);
  const mode = params.get('mode') || 'tracks';
  const gapSec = Number(params.get('gap') || 2.0);
  const overlapSec = Number(params.get('overlap') || 0);

  const ctx = new AudioContext();
  await ctx.resume();
  const suspended = ctx.state !== 'running';
  if (suspended) await ctx.resume();

  const participants = [];
  for (const id of files) {
    const res = await fetch(`/audio/${id}.wav`);
    if (!res.ok) throw new Error(`Нет файла /audio/${id}.wav`);
    const audio = await ctx.decodeAudioData(await res.arrayBuffer());
    participants.push({ id, audio });
  }

  // capture-init.js уже обернул RTCPeerConnection; создаём настоящее соединение (соединяться не нужно)
  // и диспетчеризуем на него события 'track', как это делает браузер при получении удалённых дорожек.
  const pc = new RTCPeerConnection();

  if (mode === 'mixed') {
    const dest = ctx.createMediaStreamDestination();
    for (const p of participants) p.dest = dest;
  } else {
    for (const p of participants) {
      p.dest = ctx.createMediaStreamDestination();
    }
  }

  const dispatchTracks = () => {
    const streams = new Set(participants.map((p) => p.dest.stream));
    for (const stream of streams) {
      for (const track of stream.getAudioTracks()) {
        pc.dispatchEvent(new MediaStreamTrackEvent('track', { track, streams: [stream] }));
      }
    }
  };

  // План реплик.
  let t = ctx.currentTime + 1.0;
  const t0 = t;
  const plan = [];
  for (const p of participants) {
    const start = t;
    const end = t + p.audio.duration;
    const src = ctx.createBufferSource();
    src.buffer = p.audio;
    src.connect(p.dest);
    const delayMs = Math.max(0, (start - ctx.currentTime) * 1000);
    setTimeout(() => src.start(), delayMs);
    plan.push({ id: p.id, start, end });
    t = end + gapSec - overlapSec;
  }

  window.__simStartEpochMs = Date.now() + (t0 - ctx.currentTime) * 1000;
  window.__simPlan = plan.map((p) => ({ id: p.id, start: p.start - t0, end: p.end - t0, mode }));

  // Дорожки «приходят» за 0.4 с до первой реплики.
  setTimeout(dispatchTracks, Math.max(100, (t0 - ctx.currentTime - 0.4) * 1000));

  const overlay = (id) => document.getElementById(`ov-${id}`);
  for (const p of plan) {
    const startMs = Math.max(0, (p.start - ctx.currentTime) * 1000);
    const endMs = Math.max(0, (p.end - ctx.currentTime) * 1000);
    setTimeout(() => overlay(p.id).classList.add('speaking'), startMs);
    setTimeout(() => overlay(p.id).classList.remove('speaking'), endMs + 150);
  }

  const totalMs = Math.max(0, (t - ctx.currentTime) * 1000) + 2500;
  setTimeout(() => {
    window.__simEndEpochMs = Date.now();
    window.__simDone = true;
  }, totalMs);
})().catch((err) => {
  console.error(err);
  window.__simError = String((err && err.stack) || err);
});
