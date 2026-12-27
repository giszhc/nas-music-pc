const test = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const fs = require('node:fs');

const app = fs.readFileSync('native/app.js', 'utf8');
const playback = app.slice(app.indexOf('async function loadAuTrack('), app.indexOf('let audioPageMotion'));
const track = id => ({ itemId: id, epIndex: 0, mode: 'direct', playable: true, url: 'asset://' + id });

function setup() {
  const plays = [], messages = [], urls = [];
  const noop = () => {};
  const el = {
    set src(url) {
      assert.equal(this.crossOrigin, 'anonymous');
      urls.push(url);
      this.error = null;
      this.currentTime = 0;
    },
    addEventListener: noop, removeEventListener: noop,
    pause() { this.paused = true; },
    play() {
      this.paused = false;
      return new Promise((resolve, reject) => plays.push({ resolve, reject }));
    }
  };
  const AU = { requestId: 0, queue: ['a', 'b'].map(id => ({ id, ep: 0 })) };
  const ctx = {
    AU, auEl: () => el, auCurrentTime: () => el.currentTime,
    window: { __TAURI__: { core: { convertFileSrc: path => 'asset://' + path } } },
    toast: msg => messages.push(msg), api: async () => track('a'),
    paintAudioPage: noop, syncMediaSession: noop, loadLyrics: async () => {},
    updateAuBar: noop, persistAudioSession: noop, syncAuPlayIcon: noop, syncMiniBar: noop
  };
  vm.runInNewContext(playback, ctx);
  return { ctx, AU, el, plays, messages, urls };
}

test('先点的歌曲迟到时不会覆盖新歌', async () => {
  const { ctx, urls } = setup();
  let finish;
  ctx.api = () => new Promise(resolve => { finish = resolve; });
  const pending = ctx.loadAuTrack(0);
  await ctx.loadAuTrack(1, { data: track('b') });
  finish(track('a'));
  await pending;
  assert.deepEqual(urls, ['asset://b']);
});

test('切歌与暂停取消的 play 不暂停新歌也不误报', async () => {
  const { ctx, el, plays, messages } = setup();
  await ctx.loadAuTrack(0);
  await ctx.loadAuTrack(1, { data: track('b') });
  plays[0].reject({ name: 'NotSupportedError' });
  await Promise.resolve();
  assert.equal(el.paused, false);
  ctx.pauseAudio();
  plays[1].reject({ name: 'AbortError' });
  await Promise.resolve();
  assert.deepEqual(messages, []);
});

test('网络错误仅重试一次，备用源去重并保留进度，最终错误只提示一次', async () => {
  const { ctx, AU, el, plays, messages, urls } = setup();
  await ctx.loadAuTrack(0, { data: { ...track('a'), url: 'nas://test', song: { backups: ['b', 'b'] } } });
  AU.resumeHandler();
  el.currentTime = 18;
  for (const code of [2, 2]) {
    el.error = { code };
    ctx.handleAudioError();
  }
  plays[0].reject({ name: 'NotSupportedError' });
  await Promise.resolve();
  AU.resumeHandler();
  assert.equal(el.currentTime, 18);
  assert.deepEqual(urls, ['nas://test', 'nas://test', 'asset://b']);
  assert.deepEqual(messages, []);
  el.error = { code: 3 };
  ctx.handleAudioError();
  plays[2].reject({ name: 'NotSupportedError' });
  await Promise.resolve();
  assert.equal(messages.length, 1);
  ctx.playAudio();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(urls.at(-1), 'asset://a');
  assert.equal(AU.pendingPosition, 18);
});

test('暂停恢复的歌曲在备用源就绪时保持暂停', async () => {
  const { ctx, plays, el, urls } = setup();
  await ctx.loadAuTrack(0, { autoplay: false, data: { ...track('a'), song: { backups: ['b'] } } });
  el.error = { code: 4 };
  ctx.handleAudioError();
  assert.equal(urls.at(-1), 'asset://b');
  assert.equal(plays.length, 0);
});
