// Wearable（WATCH 5/6）通信探针 —— ArkTS Stage 模型
//
// 状态：**未编译**。本机无 DevEco Studio / HarmonyOS SDK，写出来的是待验证代码。
// 依据（P0 已核官方口径）：
//   · Wearable 支持 ArkTS + Stage，API 18+；
//   · 手表可 Wi-Fi/eSIM 独立联网 → 除 Wear Engine 外还可直连 Desktop（P0 推荐的主路径）；
//   · Wear Engine 穿戴侧接口：wearEngine.getP2pClient(ctx) / sendMessage(deviceId, appParam, message)。
// 未确认项：P2pClient 在本机型的实际可用性、后台收消息能力 —— 均需真机。

import { wearEngine } from '@kit.WearEngine';
import { util } from '@kit.ArkTS';

const LIMIT_UP: number = 1024;
const CHUNK: number = 512;

interface LogLine {
  text: string;
  at: string;
}

@Entry
@Component
struct Index {
  @State phoneState: string = '未连接';
  @State desktopState: string = '未知';
  @State mode: string = 'P2P';
  @State logs: LogLine[] = [];
  @State lastSeq: number = 0;

  private p2p: wearEngine.P2pClient | null = null;
  private peerApp: wearEngine.AppInfo = { bundleName: 'com.brewping.android', fingerprint: '' };
  private outSeq: number = 0;

  aboutToAppear(): void {
    this.startP2P();
  }

  aboutToDisappear(): void {
    // 不在此处 destroy 全局 client：多页共享时销毁会导致其它页失效
  }

  private startP2P(): void {
    try {
      const ctx = this.getUIContext().getHostContext();
      this.p2p = wearEngine.getP2pClient(ctx);
      // TODO(真机): registerMessageReceiver 的签名与回调在目标机型上确认后再接
      this.phoneState = 'P2P 已初始化';
    } catch (e) {
      this.phoneState = 'P2P 不可用';
      this.push('init failed: ' + JSON.stringify(e));
    }
  }

  /** 直连模式：WATCH 5/6 走 Wi-Fi 打 Desktop，不经过手机（P0 推荐主路径） */
  private async directStatus(baseUrl: string, token: string): Promise<void> {
    const http = require('@ohos.net.http');
    const req = http.createHttp();
    try {
      const res = await req.request(baseUrl + '/api/status', {
        method: http.RequestMethod.GET,
        header: {
          'Authorization': 'Bearer ' + token,
          'X-BrewPing-Timestamp': String(Math.floor(Date.now() / 1000)),
          'X-BrewPing-Nonce': util.generateRandomUUID(false),
        },
        connectTimeout: 5000,
        readTimeout: 5000,
      });
      const body = JSON.parse(res.result as string);
      this.desktopState = body.status === 'online' ? ('在线 · ' + body.host) : '离线';
      this.push('status ← ' + this.desktopState);
    } catch (e) {
      this.desktopState = '请求失败';
      this.push('direct failed: ' + JSON.stringify(e));
    } finally {
      req.destroy();
    }
  }

  private sendPing(): void {
    if (this.p2p === null) {
      this.push('P2P 未初始化，未发送');
      return;
    }
    const msg: wearEngine.P2pMessage = {
      content: util.TextEncoder.create().encodeInto(JSON.stringify({
        protocolVersion: 1,
        messageId: util.generateRandomUUID(false),
        type: 'device.ping',
        timestamp: Date.now(),
        sequence: ++this.outSeq,
        payload: { echo: 'ping' },
      })),
    };
    this.p2p.sendMessage('', { remoteApp: this.peerApp }, msg)
      .then(() => this.push('→ ping'))
      .catch((err: Error) => this.push('send failed: ' + err.message));
  }

  private push(text: string): void {
    const d = new Date();
    const at = `${d.getHours()}:${d.getMinutes()}:${d.getSeconds()}`;
    this.logs = [{ text, at }].concat(this.logs).slice(0, 8);
  }

  build() {
    Column({ space: 8 }) {
      Row() {
        Text('BrewPing P1').fontSize(16).fontColor('#FDFCFA')
        Blank()
        Text(this.mode).fontSize(12).fontColor('#E07A60')
      }.width('100%')

      Column({ space: 4 }) {
        Text('手机：' + this.phoneState).fontSize(13).fontColor('#F2ECE6')
        Text('Desktop：' + this.desktopState).fontSize(13).fontColor('#F2ECE6')
        Text('seq ' + this.lastSeq).fontSize(10).fontColor('#87705A')
      }
      .alignItems(HorizontalAlign.Start)
      .width('100%')
      .padding(10)
      .backgroundColor('#2A211C')
      .borderRadius(14)

      Row({ space: 8 }) {
        Button('Ping').fontSize(13).height(38).layoutWeight(1).onClick(() => this.sendPing())
        Button('状态').fontSize(13).height(38).layoutWeight(1)
          .onClick(() => this.directStatus('http://192.168.1.10:8787', 'demo-token'))
      }.width('100%')

      List({ space: 2 }) {
        ForEach(this.logs, (line: LogLine) => {
          ListItem() {
            Text(line.at + '  ' + line.text).fontSize(11).fontColor('#D8CEC4').maxLines(1)
          }
        }, (line: LogLine) => line.at + line.text)
      }
      .layoutWeight(1)
      .width('100%')
    }
    .width('100%')
    .height('100%')
    .padding({ left: 14, right: 14, top: 18, bottom: 12 })
    .backgroundColor('#1C1613')
  }
}
