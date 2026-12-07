'use strict';
// 协议层单元测试 —— 本机可执行：node --test HarmonyOS/shared/protocol/
// 覆盖：信封校验、UTF-8（中文/Emoji）、分片与重组、乱序、重复片、CRC、
//       缺片检测、消息去重、序号缺口、输出合并节流。

const test = require('node:test');
const assert = require('node:assert/strict');

const {
  LIMITS, makeEnvelope, encodeEnvelope, decodeEnvelope, splitEnvelope,
  Reassembler, Deduplicator, Sequencer, OutputCoalescer, crc32, ProtocolError,
} = require('./protocol');

test('信封：编解码往返，保留中英与 Emoji', () => {
  const env = makeEnvelope({ type: 'device.ping', payload: { echo: '你好 🎉 café' }, sequence: 1 });
  const { bytes } = encodeEnvelope(env);
  const back = decodeEnvelope(bytes);
  assert.equal(back.type, 'device.ping');
  assert.equal(back.payload.echo, '你好 🎉 café');
  assert.equal(back.protocolVersion, 1);
});

test('信封：缺 type / 版本不符必须抛错', () => {
  assert.throws(() => makeEnvelope({ type: '' }), (e) => e instanceof ProtocolError && e.code === 'BAD_TYPE');
  const env = makeEnvelope({ type: 'device.ping' });
  env.protocolVersion = 99;
  assert.throws(() => decodeEnvelope(Buffer.from(JSON.stringify(env))), (e) => e.code === 'BAD_VERSION');
});

test('分片：多字节长文本按 4096 上限切分，每帧不超限', () => {
  const text = '实时输出'.repeat(2000); // 8000 汉字 ≈ 24KB UTF-8
  const env = makeEnvelope({ type: 'session.detail.response', payload: { text } });
  const frames = splitEnvelope(env, LIMITS.down);
  assert.ok(frames.length > 1, '应当分片');
  for (const f of frames) assert.ok(f.bytes.length <= LIMITS.down, `帧 ${f.bytes.length} 超限`);
  assert.equal(frames[0].chunk.total, frames.length);
});

test('重组：乱序到达仍能完整还原', () => {
  const env = makeEnvelope({ type: 'session.detail.response', payload: { text: 'x'.repeat(9000) } });
  const frames = splitEnvelope(env, 1024);
  const r = new Reassembler();
  let final = null;
  for (const f of [...frames].reverse()) {
    const out = r.accept(f);
    if (out.status === 'complete') final = out.envelope;
  }
  assert.ok(final, '应重组成功');
  assert.equal(final.payload.text.length, 9000);
  assert.equal(r.size, 0);
});

test('重组：重复片被忽略且不重复计入', () => {
  const env = makeEnvelope({ type: 'session.detail.response', payload: { text: 'y'.repeat(5000) } });
  const frames = splitEnvelope(env, 1024);
  const r = new Reassembler();
  const first = r.accept(frames[0]);
  assert.equal(first.status, 'pending');
  const dup = r.accept(frames[0]);
  assert.equal(dup.status, 'pending');
  assert.equal(dup.duplicate, true);
});

test('重组：CRC 被篡改必须报错，不静默接受', () => {
  const env = makeEnvelope({ type: 'session.detail.response', payload: { text: 'z'.repeat(4000) } });
  const frames = splitEnvelope(env, 1024);
  const bad = { ...frames[0], chunk: { ...frames[0].chunk, crc32: '00000000' } };
  const r = new Reassembler();
  const out = r.accept(bad);
  assert.equal(out.status, 'error');
  assert.equal(out.code, 'CRC_MISMATCH');
});

test('重组：超时未收齐时报告缺失下标', () => {
  const env = makeEnvelope({ type: 'session.detail.response', payload: { text: 'w'.repeat(6000) } });
  const frames = splitEnvelope(env, 1024);
  const r = new Reassembler({ timeoutMs: 1000 });
  r.accept(frames[0], 0);
  r.accept(frames[2], 0);
  assert.deepEqual(r.missing(500), []);
  const gaps = r.missing(2000);
  assert.equal(gaps.length, 1);
  assert.ok(gaps[0].missing.includes(1));
});

test('去重：同一 messageId 只放行一次', () => {
  const d = new Deduplicator({ ttlMs: 1000, capacity: 2 });
  assert.equal(d.firstTime('a', 0), true);
  assert.equal(d.firstTime('a', 10), false);
  assert.equal(d.firstTime('b', 20), true);
  assert.equal(d.firstTime('c', 30), true); // 超容量淘汰最旧
  assert.equal(d.firstTime('a', 40), true); // 已被淘汰，重新放行
});

test('序号：连续通过，缺口与重复可区分', () => {
  const s = new Sequencer();
  assert.equal(s.accept('out', 1).ok, true);
  assert.equal(s.accept('out', 2).ok, true);
  const gap = s.accept('out', 4);
  assert.equal(gap.ok, false);
  assert.equal(gap.reason, 'gap');
  assert.equal(gap.expected, 3);
  const dup = s.accept('out', 2);
  assert.equal(dup.reason, 'duplicate');
});

test('输出合并：窗口到期才发，内容保序且不丢字', () => {
  const c = new OutputCoalescer({ windowMs: 300, maxBytes: 1000 });
  assert.equal(c.push('第一段', 0), null);
  assert.equal(c.push('第二段', 100), null);
  const out = c.push('第三段', 400);
  assert.equal(out, '第一段第二段第三段');
  assert.equal(c.push('x', 500), null);
  assert.equal(c.flush(600), 'x');
});

test('输出合并：超字节阈值立即发，避免无界积压', () => {
  const c = new OutputCoalescer({ windowMs: 5000, maxBytes: 10 });
  assert.equal(c.push('123456', 0), null);
  assert.equal(c.push('7890', 10), '1234567890');
});

test('CRC32：已知向量', () => {
  assert.equal(crc32(Buffer.from('123456789', 'utf8')), 'cbf43926');
});
