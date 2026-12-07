# P1 通信原型验证记录

> 状态：**部分完成**。协议层已真跑（21/21 通过）；手机桥与手表端仅有代码，未编译；
> 真机通信**未验证**。本文件如实记录证据与缺口，不用 Mock 结果替代真机结论。

## 1. 结论摘要

| 环节 | 状态 | 证据 |
|---|---|---|
| 协议信封 / 分片 / 重组 / 去重 / 序号 / 节流 | **已验证** | `node --test` 21 项全通过 |
| 手机桥 ↔ HTTP 适配（含三鉴权头） | **Mock 已验证** | `e2e.test.js` 对 Mock Desktop 实跑 |
| 手表端 UI（Lite / Wearable） | 仅代码，未运行 | 无 DevEco / 无真机 |
| 手机桥 Kotlin 模块 | 仅代码，**未编译** | 本机无 JDK / Android SDK |
| Wear Engine 真机收发 | **未验证** | 无 SDK、无权限、无设备 |

## 2. 架构（实际代码对应）

```
Lite 手表 (index.js)
  └ wire.js  ──分片/重组/CRC/去重──┐
                                   ├─ transport.js（wearengine 或 mock）
                                   └─ bytes ──► 手机
手机 HuaweiWatchBridge.kt
  ├ Chunking / Crc32        与 wire.js 同算法
  ├ pending / seen / seq    重组、去重、序号
  └ DesktopGateway ──► 现有 :core（Bearer + Timestamp + Nonce）
                                   └─► Desktop Host（协议零改动）
```

## 3. 协议（与 P0 结论一致）

- 信封：`protocolVersion / messageId / requestId / deviceId / type / timestamp / sequence / payload`
- 分片帧：`{protocolVersion, messageId, chunk:{index,total,crc32,data(base64)}}`
- 上限：下行 4096B、上行 1024B；净载荷下行 2048B / 上行 512B
- 类型：`device.ping/pong`、`sync.resync`、`device.status`、`connection.status`、
  `session.list.request/response`、`session.detail.request/response`、`error`
- 写接口（`message.send`/`task.cancel`/`task.approval.result`）：**P1 一律 `NOT_ALLOWED_IN_P1`**
- 兼容：信封只在手表↔手机之间存在，出桥即还原为原 HTTP，Desktop 无感

## 4. 已执行的测试

```bash
node --test HarmonyOS/shared/protocol/protocol.test.js HarmonyOS/shared/protocol/e2e.test.js
# tests 21  pass 21  fail 0  duration_ms ≈ 300
```

覆盖要点：

1. 信封往返（含中文、Emoji）
2. 缺 type / 版本不符必须抛错
3. 24KB 文本分片，单帧不超 4096B
4. 乱序重组成功
5. 重复分片忽略且只计一次
6. CRC 篡改必须报错
7. 缺片超时报告缺失下标
8. messageId 去重（TTL + 容量）
9. 序号缺口 / 重复可区分
10. 输出合并（窗口 + 字节阈值）
11. 端到端：Ping→ACK 关联 requestId
12. 端到端：状态字段与 Mock Desktop 一致
13. 端到端：会话列表过滤 archived、顺序正确
14. 端到端：24KB 详情走分片后完整还原
15. 端到端：401 → `UNAUTHORIZED`，只请求一次
16. 端到端：超时 → `TIMEOUT`
17. 端到端：重复投递只处理一次
18. 端到端：写接口被拒且 Desktop 无 POST
19. 端到端：下发序号严格递增

## 5. 未完成事项

| 类别 | 事项 | 解除条件 |
|---|---|---|
| SDK | Wear Engine SDK 未获取 | AGC 权限审批（1–2 周）后下载 |
| 环境 | 无 JDK / Android SDK | 装 JDK17 + Android SDK 后 `:watch-bridge:test` |
| 环境 | 无 DevEco Studio / HarmonyOS SDK | 装 DevEco 后编译 Lite 与 Wearable 探针 |
| 真机 | GT5 / GT6 / WATCH 5 各一台 | 采购或借用 |
| 权限 | 华为账号实名 + 签名证书 / Profile | 开发者账号流程 |
| 代码 | `WearEngineTransport` 仅骨架 | 拿到 SDK 后按官方示例补齐 |
| 代码 | Lite `send` 未接官方签名 | 拿到 `wearengine.js` 后确认 `send` 参数 |

## 6. 复跑方式

```bash
# 协议与端到端（Mock）
node --test HarmonyOS/shared/protocol/protocol.test.js HarmonyOS/shared/protocol/e2e.test.js

# 语法检查（Lite 端为 ESM，需先转 .mjs）
cp HarmonyOS/lite-wearable/communication-poc/MainAbility/pages/index/index.js /tmp/index.mjs
node --check /tmp/index.mjs
```

## 7. 边界声明

- Mock Desktop 的响应体照抄 `Sources/App/HTTPAPI.swift`，但它**不是** Desktop 本体；
- 21 项通过证明的是「协议与 HTTP 适配逻辑正确」，不证明「手表与手机之间能传」；
- 真机结果出来前，P1 不得标记为完成。
