// 传输适配层：真机走官方 Wear Engine 包，缺包时退化为本地回环（界面必须显式标注 MOCK）。
//
// 官方 Lite Wearable 用法（P0 已核）：
//   1. 从 Wear Engine 文档下载 wearengine.js，放到 MainAbility/wearengine/ 下；
//   2. new P2pClient() → setPeerPkgName(手机应用包名) → ping/发送/注册接收回调；
//   3. 消息长度上限：手表→手机 1KB，手机→手表 4096B（超出必须分片）。
// 本文件**不推测**未确认的接口签名：只有 detach 到官方 bundle 的调用点，
// 其余（send / onMessage）以 TODO 标注，待拿到 SDK 后按官方示例补齐。

var wire = require('./wire.js');

var official = null;
try {
  // 官方 bundle 由开发者手动放入；缺失时 require 抛错，进入 mock
  official = require('../../wearengine/wearengine.js');
} catch (e) {
  official = null;
}

function createTransport(options) {
  var onFrame = options.onFrame;
  var onState = options.onState;
  var mode = official ? 'wearengine' : 'mock';
  var client = null;
  var mockPeer = null;

  function start() {
    if (mode === 'wearengine') {
      try {
        client = new official.P2pClient();
        client.setPeerPkgName(options.peerPkgName);
        client.ping({
          onSuccess: function () { onState('phone-ok'); },
          onFailure: function () { onState('phone-missing'); },
          onPingResult: function (r) { onState(r && r.code === 205 ? 'phone-ok' : 'phone-missing'); }
        });
        // TODO(SDK): client.onMessage / registerReceiver，签名以官方 wearengine.js 为准
        return;
      } catch (e) {
        mode = 'mock';
      }
    }
    mockPeer = createMockPeer(onFrame);
    onState('mock');
  }

  function send(bytes) {
    if (mode === 'wearengine' && client) {
      // TODO(SDK): client.send({ data: bytes, onSuccess, onFailure })
      // 未确认签名前不发送，避免"看起来发出去了"的假象
      onState('send-unsupported');
      return false;
    }
    mockPeer.receive(bytes);
    return true;
  }

  return { start: start, send: send, mode: function () { return mode; } };
}

// 本地回环：把发出去的帧原样当作"对端收到并回 pong"，仅用于界面与分片逻辑自测
function createMockPeer(onFrame) {
  var assembler = wire.createAssembler(function (env) {
    if (env.type !== 'device.ping') return;
    var pong = wire.envelope('device.pong', { echo: env.payload && env.payload.echo, mock: true }, env.messageId);
    var frames = wire.split(pong);
    for (var i = 0; i < frames.length; i++) onFrame(frames[i].bytes);
  });
  return {
    receive: function (bytes) { assembler.accept(bytes); }
  };
}

module.exports = { createTransport: createTransport };
