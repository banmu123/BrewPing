'use strict';
// BrewPing Watch Bridge —— 协议参考实现（与语言无关的黄金实现）
//
// 为什么先有 JS 版：Kotlin(Android 桥) 与 ArkTS(手表端) 无法在本机编译，
// 协议层必须有一份**能真跑**的实现来产出测试证据；两端的移植以本文件为准。
//
// 设计约束（来自 P0）：
//   · Wear Engine 下行 4096B / 上行 1024B，超长必须分片；
//   · 无排队投递语义 → 必须有 msgId 去重 + 序号缺口检测 + 重同步；
//   · 现有 Desktop 协议不改 → 信封只包在手表↔手机这一段，出桥即还原为原 HTTP。

const PROTOCOL_VERSION = 1;
const LIMITS = { down: 4096, up: 1024 };
// 分片净载荷上限：给信封头（msgId/base64 膨胀/crc/序号）留余量。
// base64 会膨胀 4/3，2048 原始字节 → 约 2732 字符，加头部仍在 4096 内。
const CHUNK_PAYLOAD = 2048;
const DEDUPE_TTL_MS = 5 * 60 * 1000;
const DEDUPE_CAPACITY = 512;

class ProtocolError extends Error {
  constructor(code, message) {
    super(message || code);
    this.code = code;
  }
}

// ─── CRC32（用于分片完整性校验）───────────────────────────────────────────────
const CRC_TABLE = (() => {
  const table = new Int32Array(256);
  for (let i = 0; i < 256; i += 1) {
    let c = i;
    for (let k = 0; k < 8; k += 1) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    table[i] = c;
  }
  return table;
})();

function crc32(bytes) {
  let crc = -1;
  for (let i = 0; i < bytes.length; i += 1) crc = (crc >>> 8) ^ CRC_TABLE[(crc ^ bytes[i]) & 0xff];
  return ((crc ^ -1) >>> 0).toString(16).padStart(8, '0');
}

const encoder = new TextEncoder();
const decoder = new TextDecoder();

function utf8(str) { return encoder.encode(str); }
function fromUtf8(bytes) { return decoder.decode(bytes); }

function base64Encode(bytes) {
  if (typeof Buffer !== 'undefined') return Buffer.from(bytes).toString('base64');
  let binary = '';
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary);
}

function base64Decode(text) {
  if (typeof Buffer !== 'undefined') return new Uint8Array(Buffer.from(text, 'base64'));
  const binary = atob(text);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) out[i] = binary.charCodeAt(i);
  return out;
}

// ─── 信封 ────────────────────────────────────────────────────────────────────
// 字段名与 P1 规格一致：protocolVersion / messageId / requestId / deviceId /
// type / timestamp / sequence / payload。出桥后这些字段不进 Desktop 请求。
function makeEnvelope({
  type,
  payload = {},
  messageId,
  requestId = null,
  deviceId = 'watch',
  sequence = 0,
  timestamp = Date.now(),
} = {}) {
  if (!type || typeof type !== 'string') throw new ProtocolError('BAD_TYPE', 'type is required');
  return {
    protocolVersion: PROTOCOL_VERSION,
    messageId: messageId || randomId(),
    requestId,
    deviceId,
    type,
    timestamp,
    sequence,
    payload,
  };
}

function validateEnvelope(env) {
  if (!env || typeof env !== 'object') throw new ProtocolError('BAD_ENVELOPE', 'not an object');
  if (env.protocolVersion !== PROTOCOL_VERSION) {
    throw new ProtocolError('BAD_VERSION', `unsupported protocolVersion=${env.protocolVersion}`);
  }
  if (typeof env.type !== 'string' || !env.type) throw new ProtocolError('BAD_TYPE', 'type is required');
  if (typeof env.messageId !== 'string' || !env.messageId) {
    throw new ProtocolError('BAD_MESSAGE_ID', 'messageId is required');
  }
  return env;
}

function encodeEnvelope(env) {
  validateEnvelope(env);
  const json = JSON.stringify(env);
  return { json, bytes: utf8(json) };
}

function decodeEnvelope(bytes) {
  let parsed;
  try {
    parsed = JSON.parse(fromUtf8(bytes));
  } catch (err) {
    throw new ProtocolError('BAD_JSON', 'frame is not valid JSON');
  }
  return validateEnvelope(parsed);
}

// ─── 分片 ────────────────────────────────────────────────────────────────────
// 单片帧：{protocolVersion, messageId, chunk:{index,total,crc32,data}}
// data 是该片的原始字节的 base64；crc32 只覆盖该片，重组后再整体校验一次。
function splitEnvelope(env, limit = LIMITS.down) {
  const { bytes } = encodeEnvelope(env);
  if (bytes.length <= limit) return [{ protocolVersion: PROTOCOL_VERSION, messageId: env.messageId, chunk: null, bytes }];

  const payloadSize = Math.min(CHUNK_PAYLOAD, Math.max(256, limit - 512));
  const total = Math.ceil(bytes.length / payloadSize);
  const frames = [];
  for (let i = 0; i < total; i += 1) {
    const slice = bytes.subarray(i * payloadSize, Math.min(bytes.length, (i + 1) * payloadSize));
    const frame = {
      protocolVersion: PROTOCOL_VERSION,
      messageId: env.messageId,
      chunk: { index: i, total, crc32: crc32(slice), data: base64Encode(slice) },
    };
    const frameBytes = utf8(JSON.stringify(frame));
    if (frameBytes.length > limit) {
      throw new ProtocolError('CHUNK_TOO_LARGE', `frame ${frameBytes.length} > limit ${limit}`);
    }
    frames.push({ ...frame, bytes: frameBytes });
  }
  return frames;
}

class Reassembler {
  constructor({ timeoutMs = 3000, maxPending = 32 } = {}) {
    this.timeoutMs = timeoutMs;
    this.maxPending = maxPending;
    this.pending = new Map(); // messageId -> {total, parts:Map, at}
  }

  /** 返回 {status:'single'|'pending'|'complete'|'error', envelope?, missing?, messageId} */
  accept(frame, now = Date.now()) {
    const messageId = frame && frame.messageId;
    if (!messageId) return { status: 'error', code: 'BAD_FRAME' };

    if (!frame.chunk) {
      // 未分片：可能先前收过该 messageId 的分片（不应发生），清理后直通
      this.pending.delete(messageId);
      try {
        return { status: 'single', envelope: decodeEnvelope(frame.bytes), messageId };
      } catch (err) {
        return { status: 'error', code: err.code || 'BAD_JSON', messageId };
      }
    }

    const { index, total, crc32: expectCrc, data } = frame.chunk;
    if (!Number.isInteger(index) || !Number.isInteger(total) || total <= 0 || index < 0 || index >= total) {
      return { status: 'error', code: 'BAD_CHUNK', messageId };
    }

    let entry = this.pending.get(messageId);
    if (!entry) {
      if (this.pending.size >= this.maxPending) {
        // 淘汰最旧的半成品，避免无上限缓存
        const oldest = [...this.pending.entries()].sort((a, b) => a[1].at - b[1].at)[0];
        if (oldest) this.pending.delete(oldest[0]);
      }
      entry = { total, parts: new Map(), at: now };
      this.pending.set(messageId, entry);
    }
    if (entry.total !== total) return { status: 'error', code: 'TOTAL_MISMATCH', messageId };

    const bytes = base64Decode(data);
    if (crc32(bytes) !== expectCrc) return { status: 'error', code: 'CRC_MISMATCH', messageId, index };

    if (entry.parts.has(index)) return { status: 'pending', messageId, duplicate: true };
    entry.parts.set(index, bytes);

    if (entry.parts.size < entry.total) return { status: 'pending', messageId };

    // 收齐：按序拼接后整体解码
    const ordered = [];
    let size = 0;
    for (let i = 0; i < entry.total; i += 1) {
      const part = entry.parts.get(i);
      if (!part) return { status: 'pending', messageId };
      ordered.push(part);
      size += part.length;
    }
    const all = new Uint8Array(size);
    let offset = 0;
    for (const part of ordered) { all.set(part, offset); offset += part.length; }
    this.pending.delete(messageId);

    try {
      return { status: 'complete', envelope: decodeEnvelope(all), messageId };
    } catch (err) {
      return { status: 'error', code: err.code || 'BAD_JSON', messageId };
    }
  }

  /** 超时未收齐的分片：返回需要重传的下标，供对端补发 */
  missing(now = Date.now()) {
    const out = [];
    for (const [messageId, entry] of this.pending) {
      if (now - entry.at < this.timeoutMs) continue;
      const gaps = [];
      for (let i = 0; i < entry.total; i += 1) if (!entry.parts.has(i)) gaps.push(i);
      out.push({ messageId, total: entry.total, missing: gaps });
      entry.at = now; // 重置计时，避免每轮都要求重传
    }
    return out;
  }

  get size() { return this.pending.size; }
}

// ─── 去重 ────────────────────────────────────────────────────────────────────
// Wear Engine 没有"恰好一次"语义：重连补发、重传、双通道都可能重复投递。
// 按 messageId 去重，TTL + 容量双上限，避免无界增长。
class Deduplicator {
  constructor({ ttlMs = DEDUPE_TTL_MS, capacity = DEDUPE_CAPACITY } = {}) {
    this.ttlMs = ttlMs;
    this.capacity = capacity;
    this.seen = new Map(); // messageId -> firstSeenAt
  }

  /** true = 首次见到；false = 重复 */
  firstTime(messageId, now = Date.now()) {
    this.prune(now);
    if (this.seen.has(messageId)) return false;
    this.seen.set(messageId, now);
    if (this.seen.size > this.capacity) {
      const oldest = [...this.seen.entries()].sort((a, b) => a[1] - b[1])[0];
      if (oldest) this.seen.delete(oldest[0]);
    }
    return true;
  }

  prune(now = Date.now()) {
    for (const [id, at] of this.seen) if (now - at > this.ttlMs) this.seen.delete(id);
  }

  get size() { return this.seen.size; }
}

// ─── 序号 ────────────────────────────────────────────────────────────────────
// 每个 stream（如 "output:<conversationId>"）独立计数，缺口可检测 → 触发重同步。
class Sequencer {
  constructor() { this.last = new Map(); }

  /** 返回 {ok:true} | {ok:false, reason:'gap'|'duplicate'|'out-of-order', expected, got} */
  accept(stream, seq) {
    const last = this.last.get(stream);
    if (last === undefined) {
      if (seq !== 0 && seq !== 1) { this.last.set(stream, seq); return { ok: false, reason: 'gap', expected: 1, got: seq }; }
      this.last.set(stream, seq);
      return { ok: true };
    }
    if (seq === last + 1) { this.last.set(stream, seq); return { ok: true }; }
    if (seq <= last) return { ok: false, reason: 'duplicate', expected: last + 1, got: seq };
    return { ok: false, reason: 'gap', expected: last + 1, got: seq };
  }

  reset(stream) { this.last.delete(stream); }
}

// ─── 输出合并（节流）─────────────────────────────────────────────────────────
// 实时输出不是"每字符一条消息"：按窗口 + 字节阈值合并，保序、可读。
class OutputCoalescer {
  constructor({ windowMs = 300, maxBytes = 800 } = {}) {
    this.windowMs = windowMs;
    this.maxBytes = maxBytes;
    this.buffer = '';
    this.since = null;
    this.dropped = 0;
  }

  push(text, now = Date.now()) {
    if (!text) return null;
    if (this.since === null) this.since = now;
    this.buffer += text;
    if (this.buffer.length >= this.maxBytes) return this.flush(now);
    if (now - this.since >= this.windowMs) return this.flush(now);
    return null;
  }

  flush(now = Date.now()) {
    if (!this.buffer) { this.since = null; return null; }
    const out = this.buffer;
    this.buffer = '';
    this.since = null;
    return out;
  }

  /** 缓冲区超限时的降级：保留尾部（用户更关心最新输出） */
  compact(limit = 4096) {
    if (this.buffer.length <= limit) return;
    const cut = this.buffer.length - limit;
    this.buffer = this.buffer.slice(cut);
    this.dropped += cut;
  }
}

function randomId() {
  if (typeof crypto !== 'undefined' && crypto.randomUUID) return crypto.randomUUID();
  return `m-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

module.exports = {
  PROTOCOL_VERSION,
  LIMITS,
  CHUNK_PAYLOAD,
  ProtocolError,
  crc32,
  makeEnvelope,
  validateEnvelope,
  encodeEnvelope,
  decodeEnvelope,
  splitEnvelope,
  Reassembler,
  Deduplicator,
  Sequencer,
  OutputCoalescer,
  randomId,
  utf8,
  fromUtf8,
  base64Encode,
  base64Decode,
};
