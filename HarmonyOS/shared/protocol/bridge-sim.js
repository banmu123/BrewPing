'use strict';
// 手机桥的参考实现（JS）—— 与 Android 模块 HuaweiWatchBridge.kt 同构。
//
// 职责边界（与 P1 规格一致）：
//   · 只做「手表信封 ↔ 现有 Desktop HTTP」的翻译；
//   · 复用现有鉴权头，不新建配对体系，不绕过认证；
//   · 不实现 Agent 会话管理（那是 Desktop 的事）；
//   · P1 只开放只读接口：ping / 状态 / 会话列表 / 会话详情；
//     写接口（message.send、审批、终止）返回 NOT_ALLOWED_IN_P1。
//
// 出桥之后不存在任何自定义协议：手表要的数据，桥用原 HTTP 去取。

const {
  LIMITS, Reassembler, Deduplicator, Sequencer, ProtocolError,
  makeEnvelope, encodeEnvelope, splitEnvelope, decodeEnvelope,
} = require('./protocol');

function nowSeconds() { return Math.floor(Date.now() / 1000); }

class WatchBridge {
  constructor({
    desktopBaseUrl,
    token,
    sendFrame,
    requestTimeoutMs = 5000,
    allowMutating = false,
    logger = () => {},
  }) {
    this.desktopBaseUrl = desktopBaseUrl;
    this.token = token;
    this.sendFrame = sendFrame; // (Uint8Array) => void | Promise<void>
    this.requestTimeoutMs = requestTimeoutMs;
    this.allowMutating = allowMutating;
    this.logger = logger;

    this.reassembler = new Reassembler({ timeoutMs: 3000 });
    this.dedupe = new Deduplicator();
    this.sequencer = new Sequencer();
    this.outSeq = 0;
    this.stats = { in: 0, out: 0, deduped: 0, errors: 0 };
  }

  async onFrame(bytes) {
    this.stats.in += 1;
    let frame;
    try {
      frame = parseFrame(bytes);
    } catch {
      return this.replyError(null, 'BAD_JSON', 'frame is not valid JSON');
    }
    const outcome = this.reassembler.accept({ ...frame, bytes });
    if (outcome.status === 'pending') return;
    if (outcome.status === 'error') return this.replyError(null, outcome.code || 'BAD_FRAME', 'frame rejected');

    const env = outcome.envelope;
    if (!this.dedupe.firstTime(env.messageId)) {
      this.stats.deduped += 1;
      this.logger('dedupe', env.messageId);
      return;
    }
    try {
      await this.dispatch(env);
    } catch (err) {
      this.stats.errors += 1;
      await this.replyError(env, err.code || 'BRIDGE_ERROR', err.message || String(err));
    }
  }

  async dispatch(env) {
    switch (env.type) {
      case 'device.ping':
        return this.reply(env, 'device.pong', { echo: env.payload && env.payload.echo, at: Date.now() });
      case 'sync.resync':
        return this.handleResync(env);
      case 'session.list.request':
        return this.handleSessionList(env);
      case 'session.detail.request':
        return this.handleSessionDetail(env);
      case 'message.send':
      case 'task.cancel':
      case 'task.approval.result':
        if (!this.allowMutating) {
          return this.replyError(env, 'NOT_ALLOWED_IN_P1', '写入型接口在 P1 关闭，需认证与可靠性评审后开放');
        }
        return this.replyError(env, 'NOT_IMPLEMENTED', 'P1 未实现');
      default:
        return this.replyError(env, 'UNSUPPORTED_TYPE', `unknown type: ${env.type}`);
    }
  }

  async handleResync(env) {
    const status = await this.getJSON('/api/status');
    await this.reply(env, 'device.status', {
      host: status.host || '',
      defaultAgent: status.defaultAgent || '',
      session: status.session || null,
      agents: status.agents || [],
    });
    await this.reply(env, 'connection.status', {
      desktopOnline: status.status === 'online',
      sessionState: (status.session && status.session.status) || '',
      agentName: (status.session && status.session.agentName) || '',
    }, { requestId: env.messageId });
    this.sequencer.reset('status');
  }

  async handleSessionList(env) {
    const body = await this.getJSON('/api/conversations');
    const list = Array.isArray(body.conversations) ? body.conversations : [];
    const compact = list
      .filter((c) => c.archived !== true)
      .sort((a, b) => (b.updatedAtMs || 0) - (a.updatedAtMs || 0))
      .slice(0, Number(env.payload && env.payload.limit) || 10)
      .map((c) => ({
        id: c.id || '',
        title: c.title || '',
        agentId: c.agentId || '',
        messageCount: c.messageCount || 0,
        updatedAtMs: c.updatedAtMs || 0,
        isPinned: c.isPinned === true,
      }));
    return this.reply(env, 'session.list.response', { conversations: compact, total: list.length });
  }

  async handleSessionDetail(env) {
    const id = env.payload && env.payload.conversationId;
    if (!id) return this.replyError(env, 'BAD_REQUEST', 'conversationId is required');
    const body = await this.getJSON(`/api/conversations/${encodeURIComponent(id)}`);
    const conv = body.conversation || {};
    const messages = Array.isArray(conv.messages) ? conv.messages : [];
    const limit = Number(env.payload && env.payload.limit) || 20;
    const textLimit = Number(env.payload && env.payload.textLimit) || 800;
    const tail = messages.slice(Math.max(0, messages.length - limit));
    return this.reply(env, 'session.detail.response', {
      conversationId: id,
      title: conv.title || '',
      truncated: messages.length > tail.length,
      messages: tail.map((m) => ({
        role: m.role || 'assistant',
        text: String(m.text || '').slice(0, textLimit),
        createdAtMs: m.createdAtMs || 0,
      })),
    });
  }

  async getJSON(path) {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), this.requestTimeoutMs);
    try {
      const res = await fetch(this.desktopBaseUrl + path, {
        method: 'GET',
        headers: {
          Authorization: `Bearer ${this.token}`,
          'X-BrewPing-Timestamp': String(nowSeconds()),
          'X-BrewPing-Nonce': randomNonce(),
          Accept: 'application/json',
        },
        signal: controller.signal,
      });
      if (res.status === 401) throw new ProtocolError('UNAUTHORIZED', 'desktop rejected credentials');
      if (res.status === 404) throw new ProtocolError('NOT_FOUND', 'desktop returned 404');
      if (!res.ok) throw new ProtocolError('DESKTOP_ERROR', `desktop returned ${res.status}`);
      return await res.json();
    } catch (err) {
      if (err.name === 'AbortError') throw new ProtocolError('TIMEOUT', 'desktop did not answer in time');
      if (err instanceof ProtocolError) throw err;
      throw new ProtocolError('NETWORK', err.message || 'network error');
    } finally {
      clearTimeout(timer);
    }
  }

  async reply(env, type, payload, { requestId } = {}) {
    this.outSeq += 1;
    const envelope = makeEnvelope({
      type,
      payload,
      requestId: requestId === undefined ? env.messageId : requestId,
      deviceId: 'bridge',
      sequence: this.outSeq,
      timestamp: Date.now(),
    });
    await this.emit(envelope);
  }

  async replyError(env, code, message) {
    this.outSeq += 1;
    const envelope = makeEnvelope({
      type: 'error',
      payload: { code, message },
      requestId: env ? env.messageId : null,
      deviceId: 'bridge',
      sequence: this.outSeq,
      timestamp: Date.now(),
    });
    await this.emit(envelope);
  }

  async emit(envelope) {
    const frames = splitEnvelope(envelope, LIMITS.down);
    for (const frame of frames) {
      this.stats.out += 1;
      await this.sendFrame(frame.bytes);
    }
  }
}

function randomNonce() {
  if (typeof crypto !== 'undefined' && crypto.randomUUID) return crypto.randomUUID();
  return `n-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

function parseFrame(bytes) {
  return JSON.parse(Buffer.from(bytes).toString('utf8'));
}

// 手表侧的接收端：重组 + 去重 + 序号检测，供测试与 ArkTS 端参照
class WatchReceiver {
  constructor({ timeoutMs = 3000 } = {}) {
    this.reassembler = new Reassembler({ timeoutMs });
    this.dedupe = new Deduplicator();
    this.sequencer = new Sequencer();
    this.messages = [];
    this.errors = [];
  }

  accept(bytes) {
    const frame = parseFrame(bytes);
    let outcome;
    if (frame.chunk) outcome = this.reassembler.accept({ ...frame, bytes });
    else outcome = this.reassembler.accept({ bytes, messageId: frame.messageId, chunk: null });

    if (outcome.status === 'pending') return { status: 'pending' };
    if (outcome.status === 'error') { this.errors.push(outcome.code); return { status: 'error', code: outcome.code }; }

    const env = outcome.envelope;
    if (!this.dedupe.firstTime(env.messageId)) return { status: 'duplicate', messageId: env.messageId };

    if (env.sequence > 0) {
      const seq = this.sequencer.accept(`resp:${env.requestId || 'none'}`, env.sequence);
      if (!seq.ok) this.errors.push(`seq:${seq.reason}`);
    }
    if (env.type === 'error') {
      this.errors.push(env.payload && env.payload.code);
      return { status: 'error', envelope: env };
    }
    this.messages.push(env);
    return { status: 'ok', envelope: env };
  }

  byType(type) { return this.messages.filter((m) => m.type === type); }
  last() { return this.messages[this.messages.length - 1]; }
}

module.exports = { WatchBridge, WatchReceiver };
