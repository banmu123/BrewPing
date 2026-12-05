'use strict';
// 端到端（Mock）验证 —— 本机可执行：node --test HarmonyOS/shared/protocol/e2e.test.js
//
// 链路：WatchReceiver/Watch 模拟端 → 内存传输 → WatchBridge（手机桥参考实现）
//        → 真实 HTTP → Mock Desktop（响应体照抄 HTTPAPI.swift）
//
// 覆盖 P1 规格的最小闭环 1–11 步，以及超时、未授权、重复投递、写接口关闭。
// 注意：这是 Mock 级验证，不能替代真机；报告中单独标注。

const test = require('node:test');
const assert = require('node:assert/strict');

const { LIMITS, makeEnvelope, splitEnvelope } = require('./protocol');
const { WatchBridge, WatchReceiver } = require('./bridge-sim');
const { createMockDesktop } = require('./mock-desktop');

function tick() { return new Promise((r) => setImmediate(r)); }

async function waitFor(predicate, { timeoutMs = 3000, label = 'condition' } = {}) {
  const started = Date.now();
  while (Date.now() - started < timeoutMs) {
    if (predicate()) return true;
    await tick();
  }
  throw new Error(`timeout waiting for ${label}`);
}

function makeLink() {
  let toWatch = null;
  let toBridge = null;
  return {
    onWatch: (cb) => { toWatch = cb; },
    onBridge: (cb) => { toBridge = cb; },
    pushToWatch: (bytes) => toWatch && toWatch(bytes),
    pushToBridge: (bytes) => toBridge && toBridge(bytes),
  };
}

function createWatch(link) {
  const rx = new WatchReceiver();
  link.onWatch((bytes) => rx.accept(bytes));
  return {
    rx,
    send(type, payload, overrides = {}) {
      const env = makeEnvelope({ type, payload, deviceId: 'watch-1', ...overrides });
      for (const f of splitEnvelope(env, LIMITS.up)) link.pushToBridge(f.bytes);
      return env;
    },
  };
}

async function withStack(fn, { token = 'test-token', bridgeToken, bridgeTimeout = 2000, latencyMs = 0 } = {}) {
  const desktop = createMockDesktop({ token, latencyMs });
  const base = await desktop.listen();
  const link = makeLink();
  const bridge = new WatchBridge({
    desktopBaseUrl: base,
    token: bridgeToken === undefined ? token : bridgeToken,
    sendFrame: link.pushToWatch,
    requestTimeoutMs: bridgeTimeout,
  });
  link.onBridge((bytes) => { bridge.onFrame(bytes); });
  const watch = createWatch(link);
  try {
    await fn({ desktop, bridge, watch, base });
  } finally {
    await desktop.close();
  }
}

test('闭环 1–4：Watch 发 Ping → 桥收 → 回 ACK → Watch 显示', async () => {
  await withStack(async ({ watch, bridge }) => {
    const started = Date.now();
    const sent = watch.send('device.ping', { echo: 'hello' });
    await waitFor(() => watch.rx.messages.length > 0, { label: 'pong' });
    const pong = watch.rx.last();
    assert.equal(pong.type, 'device.pong');
    assert.equal(pong.requestId, sent.messageId, '响应必须挂回原请求');
    assert.equal(pong.payload.echo, 'hello');
    assert.ok(Date.now() - started < 1000, '本机回环应远小于 1s');
    assert.equal(bridge.stats.deduped, 0);
  });
});

test('闭环 5–7：桥取 Desktop 状态并下发，字段与接口一致', async () => {
  await withStack(async ({ watch, desktop }) => {
    watch.send('sync.resync', {});
    await waitFor(() => watch.rx.byType('connection.status').length > 0, { label: 'connection.status' });

    const status = watch.rx.byType('device.status')[0];
    const conn = watch.rx.byType('connection.status')[0];
    assert.equal(status.payload.host, 'mock-mac');
    assert.equal(status.payload.defaultAgent, 'opencode');
    assert.equal(status.payload.session.status, 'running');
    assert.equal(conn.payload.desktopOnline, true);
    assert.equal(conn.payload.sessionState, 'running');

    // 桥确实是用现有 HTTP 取的，且带了三个鉴权头
    const call = desktop.state.calls.find((c) => c.path === '/api/status');
    assert.ok(call, '必须真实请求 /api/status');
    assert.equal(call.headers.authorization, 'Bearer test-token');
    assert.ok(call.headers['x-brewping-timestamp']);
    assert.ok(call.headers['x-brewping-nonce']);
  });
});

test('闭环 8–11：Watch 取会话列表，归档被过滤、顺序与接口一致', async () => {
  await withStack(async ({ watch }) => {
    watch.send('session.list.request', { limit: 10 });
    await waitFor(() => watch.rx.byType('session.list.response').length > 0, { label: 'session.list' });
    const list = watch.rx.byType('session.list.response')[0].payload.conversations;
    assert.equal(list.length, 1, '归档对话不应下发');
    assert.equal(list[0].id, 'c-2');
    assert.equal(list[0].isPinned, true);
    assert.equal(watch.rx.byType('session.list.response')[0].payload.total, 2);
  });
});

test('大会话详情：24KB 文本按 4096 下行分片，Watch 完整重组', async () => {
  const longText = '实时输出'.repeat(2000); // ≈24KB
  await withStack(async ({ watch, desktop }) => {
    desktop.state.messages['c-2'] = [{ role: 'assistant', text: longText, createdAtMs: 1796385560000 }];
    let frameCount = 0;
    const originalPush = watch.rx.accept.bind(watch.rx);
    watch.rx.accept = (bytes) => { frameCount += 1; return originalPush(bytes); };

    watch.send('session.detail.request', { conversationId: 'c-2', limit: 20, textLimit: 40000 });
    await waitFor(() => watch.rx.byType('session.detail.response').length > 0, { label: 'detail' });

    const msg = watch.rx.byType('session.detail.response')[0].payload.messages[0];
    assert.equal(msg.text.length, longText.length, '文本长度必须一致');
    assert.ok(frameCount > 1, '必须发生分片');
    assert.ok(frameCount >= Math.ceil((longText.length * 3) / LIMITS.down) - 1);
  });
});

test('错误联动：token 不对时返回 UNAUTHORIZED，且不重试风暴', async () => {
  await withStack(async ({ watch, desktop }) => {
    watch.send('session.list.request', {});
    await waitFor(() => watch.rx.errors.length > 0, { label: 'unauthorized' });
    assert.equal(watch.rx.errors[0], 'UNAUTHORIZED');
    assert.equal(desktop.state.calls.filter((c) => c.path === '/api/conversations').length, 1);
  }, { token: 'desktop-token', bridgeToken: 'wrong-token' });
});

test('超时：Desktop 响应慢于阈值时明确返回 TIMEOUT', async () => {
  await withStack(async ({ watch }) => {
    watch.send('session.list.request', {});
    await waitFor(() => watch.rx.errors.length > 0, { label: 'timeout' });
    assert.equal(watch.rx.errors[0], 'TIMEOUT');
  }, { latencyMs: 200, bridgeTimeout: 40 });
});

test('重复投递：同一 messageId 两次，桥只处理一次', async () => {
  await withStack(async ({ watch, bridge }) => {
    const env = makeEnvelope({ type: 'device.ping', payload: { echo: 'dup' }, deviceId: 'watch-1' });
    const frames = splitEnvelope(env, LIMITS.up);
    for (let round = 0; round < 2; round += 1) {
      for (const f of frames) bridge.onFrame(f.bytes);
    }
    await waitFor(() => watch.rx.messages.length > 0, { label: 'pong' });
    await tick(); await tick();
    assert.equal(watch.rx.byType('device.pong').length, 1, '只能回一次');
    assert.equal(bridge.stats.deduped, 1);
  });
});

test('写接口在 P1 关闭：message.send 被拒，Desktop 未收到 POST', async () => {
  await withStack(async ({ watch, desktop }) => {
    watch.send('message.send', { text: 'rm -rf /' });
    await waitFor(() => watch.rx.errors.length > 0, { label: 'rejected' });
    assert.equal(watch.rx.errors[0], 'NOT_ALLOWED_IN_P1');
    assert.equal(desktop.state.calls.filter((c) => c.method === 'POST').length, 0);
  });
});

test('序号：同一请求的多条下发严格递增，Watch 可检测缺口', async () => {
  await withStack(async ({ watch }) => {
    watch.send('sync.resync', {});
    await waitFor(() => watch.rx.byType('connection.status').length > 0, { label: 'two messages' });
    const seqs = watch.rx.messages.map((m) => m.sequence);
    assert.deepEqual(seqs, [1, 2]);
    assert.equal(watch.rx.errors.length, 0, '序号连续不应报缺口');
  });
});
