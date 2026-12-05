// P1 通信探针主页面（Lite Wearable / ArkUI Lite）
// 只做验收需要的四件事：Ping、看状态、拉会话、看错误。不做产品 UI。

var wire = require('./wire.js');
var transportFactory = require('./transport.js');

export default {
  data: {
    phoneState: '未连接',
    desktopState: '未知',
    mode: 'mock',
    lastSeq: 0,
    lastTime: '',
    log: [],
    error: '',
    peerPkgName: 'com.brewping.android'
  },

  onInit: function () {
    var that = this;
    this.transport = transportFactory.createTransport({
      peerPkgName: this.peerPkgName,
      onFrame: function (bytes) { that.handleFrame(bytes); },
      onState: function (state) { that.applyState(state); }
    });
    this.assembler = wire.createAssembler(function (env) {
      that.handleEnvelope(env);
    });
    this.transport.start();
    this.mode = this.transport.mode();
  },

  onShow: function () {
    // 回到前台主动重同步一次：Lite 端没有后台任务，回来时必须自证状态
    if (this.transport) this.send('sync.resync', {});
  },

  applyState: function (state) {
    if (state === 'phone-ok') this.phoneState = '手机已连接';
    else if (state === 'phone-missing') this.phoneState = '手机应用未安装';
    else if (state === 'mock') { this.phoneState = '本地回环（非真机）'; this.mode = 'mock'; }
    else if (state === 'send-unsupported') this.error = 'SDK 未接入，发送被跳过';
    else this.phoneState = String(state);
  },

  handleFrame: function (bytes) {
    this.assembler.accept(bytes);
  },

  handleEnvelope: function (env) {
    this.lastSeq = env.sequence || 0;
    this.lastTime = this.formatTime(env.timestamp);
    if (env.type === 'device.pong') {
      this.push('pong ← ' + JSON.stringify(env.payload));
    } else if (env.type === 'device.status') {
      this.desktopState = env.payload.desktopOnline ? ('在线 · ' + env.payload.host) : '离线';
      this.push('status ← ' + this.desktopState);
    } else if (env.type === 'session.list.response') {
      var list = env.payload.conversations || [];
      this.push('会话 ' + list.length + ' 条');
      for (var i = 0; i < list.length && i < 3; i++) this.push('· ' + list[i].title);
    } else if (env.type === 'session.detail.response') {
      this.push('详情 ' + (env.payload.messages || []).length + ' 条消息');
    } else if (env.type === 'error') {
      this.error = env.payload.code + ': ' + env.payload.message;
    } else {
      this.push(env.type);
    }
  },

  push: function (line) {
    var next = [line].concat(this.log);
    this.log = next.slice(0, 8);
  },

  formatTime: function (ms) {
    var d = new Date(ms || Date.now());
    var hh = ('0' + d.getHours()).slice(-2);
    var mm = ('0' + d.getMinutes()).slice(-2);
    var ss = ('0' + d.getSeconds()).slice(-2);
    return hh + ':' + mm + ':' + ss;
  },

  send: function (type, payload) {
    var env = wire.envelope(type, payload);
    var frames = wire.split(env);
    for (var i = 0; i < frames.length; i++) this.transport.send(frames[i].bytes);
    this.push('→ ' + type + (frames.length > 1 ? '（' + frames.length + ' 片）' : ''));
  },

  onPing: function () { this.send('device.ping', { echo: 'ping' }); },
  onResync: function () { this.send('sync.resync', {}); },
  onList: function () { this.send('session.list.request', { limit: 5 }); },
  onClear: function () { this.log = []; this.error = ''; }
};
