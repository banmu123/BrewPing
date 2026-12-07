// 轻量穿戴版线协议（Lite Wearable 不能直接 require 共享目录，故独立一份）
// 与 HarmonyOS/shared/protocol/protocol.js 算法一致：
//   信封字段、CRC32、分片信封（index/total/crc32/data）、按 messageId 去重。
// 差异：Lite 端不做 base64 以外的编码，UI 只渲染纯文本。

var VERSION = 1;
var LIMIT_UP = 1024;
var LIMIT_DOWN = 4096;
var CHUNK_PAYLOAD = 512; // 手表上行只有 1KB，净载荷压到 512 更稳

var CRC_TABLE = (function () {
  var table = [];
  for (var i = 0; i < 256; i++) {
    var c = i;
    for (var k = 0; k < 8; k++) {
      c = (c & 1) ? (0xEDB88320 ^ (c >>> 1)) : (c >>> 1);
    }
    table[i] = c >>> 0;
  }
  return table;
})();

function utf8Bytes(str) {
  var out = [];
  for (var i = 0; i < str.length; i++) {
    var code = str.charCodeAt(i);
    if (code < 0x80) {
      out.push(code);
    } else if (code < 0x800) {
      out.push(0xC0 | (code >> 6), 0x80 | (code & 0x3F));
    } else if (code >= 0xD800 && code <= 0xDBFF && i + 1 < str.length) {
      var next = str.charCodeAt(++i);
      var cp = 0x10000 + ((code - 0xD800) << 10) + (next - 0xDC00);
      out.push(0xF0 | (cp >> 18), 0x80 | ((cp >> 12) & 0x3F), 0x80 | ((cp >> 6) & 0x3F), 0x80 | (cp & 0x3F));
    } else {
      out.push(0xE0 | (code >> 12), 0x80 | ((code >> 6) & 0x3F), 0x80 | (code & 0x3F));
    }
  }
  return out;
}

function crc32(bytes) {
  var crc = -1;
  for (var i = 0; i < bytes.length; i++) {
    crc = (crc >>> 8) ^ CRC_TABLE[(crc ^ bytes[i]) & 0xFF];
  }
  crc = (crc ^ -1) >>> 0;
  var hex = crc.toString(16);
  while (hex.length < 8) hex = '0' + hex;
  return hex;
}

function envelope(type, payload, requestId) {
  return {
    protocolVersion: VERSION,
    messageId: 'w-' + Date.now().toString(36) + '-' + Math.floor(Math.random() * 1e6).toString(36),
    requestId: requestId || null,
    deviceId: 'lite-watch',
    type: type,
    timestamp: Date.now(),
    sequence: ++SEQ,
    payload: payload || {}
  };
}

var SEQ = 0;

/** 返回 [{json, bytes}] ；单帧时 chunk 为 null */
function split(env) {
  var json = JSON.stringify(env);
  var bytes = utf8Bytes(json);
  if (bytes.length <= LIMIT_UP) return [{ json: json, bytes: bytes, chunk: null }];

  var total = Math.ceil(bytes.length / CHUNK_PAYLOAD);
  var frames = [];
  for (var i = 0; i < total; i++) {
    var slice = bytes.slice(i * CHUNK_PAYLOAD, Math.min(bytes.length, (i + 1) * CHUNK_PAYLOAD));
    var frame = {
      protocolVersion: VERSION,
      messageId: env.messageId,
      chunk: { index: i, total: total, crc32: crc32(slice), data: slice }
    };
    frames.push({ json: JSON.stringify(frame), bytes: utf8Bytes(JSON.stringify(frame)), chunk: frame.chunk });
  }
  return frames;
}

/** 重组器：同一 messageId 的分片攒齐后回调 onEnvelope */
function createAssembler(onEnvelope) {
  var pending = {};

  function accept(bytes) {
    var frame = JSON.parse(String.fromCharCode.apply(null, bytes));
    if (!frame.chunk) {
      onEnvelope(frame);
      return;
    }
    var id = frame.messageId;
    var entry = pending[id];
    if (!entry) {
      entry = { total: frame.chunk.total, parts: {}, at: Date.now() };
      pending[id] = entry;
    }
    entry.parts[frame.chunk.index] = frame.chunk.data;
    if (Object.keys(entry.parts).length < entry.total) return;

    var all = [];
    for (var i = 0; i < entry.total; i++) {
      var part = entry.parts[i];
      if (!part) return;
      all = all.concat(part);
    }
    delete pending[id];
    onEnvelope(JSON.parse(String.fromCharCode.apply(null, all)));
  }

  function missing() {
    var out = [];
    for (var id in pending) {
      var entry = pending[id];
      if (Date.now() - entry.at < 3000) continue;
      var gaps = [];
      for (var i = 0; i < entry.total; i++) if (!entry.parts[i]) gaps.push(i);
      out.push({ messageId: id, missing: gaps });
      entry.at = Date.now();
    }
    return out;
  }

  return { accept: accept, missing: missing };
}

module.exports = {
  VERSION: VERSION,
  LIMIT_UP: LIMIT_UP,
  LIMIT_DOWN: LIMIT_DOWN,
  envelope: envelope,
  split: split,
  createAssembler: createAssembler,
  crc32: crc32
};
