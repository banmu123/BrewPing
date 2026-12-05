# BrewPing Desktop 应用内自动更新 — 实施报告

> 范围：Tauri 桌面端（macOS / Windows）的「检查 → 下载 → 安装 → 重启」闭环。
> iOS / watchOS 不在本次范围内，SwiftUI macOS 版也不在（它走 App Store，与本更新器无关）。
>
> - 分支：`feature/tauri-macos-unification-p0`（接续上一阶段，未推送）
> - 管线：Tauri 2 官方 `tauri-plugin-updater` + `tauri-plugin-process`（**没有**任何自研下载/覆盖/执行脚本逻辑）
> - 验证机：macOS 15.7.3 arm64；Windows 未在本机验证（见 §9）

## 0. 结论先行

| 问题 | 答案 |
|---|---|
| 代码是否完整实现了更新闭环？ | ✅ 是。状态机、UI、命令、持久化、安装前检查、平台收尾分支全部落地，单测 16 例覆盖 14 个要求场景 |
| **当前是否已经能真正发布并接收更新？** | ❌ **不能**。缺两样东西：①`plugins.updater.pubkey` 还是空的；②仓库没有 `v*` tag / Release / 两个平台的 Secrets。空公钥状态下整个功能是 `unsupported`（界面明示「未配置更新公钥」），**不会**假装可用 |
| 更新包与签名能否生成？ | ✅ 已用**一次性测试密钥**在本机实测：`BrewPing.app.tar.gz` 9.1 MB + `.sig` 408 B 生成成功，`updater-manifest.mjs` 能把它合成合法 `latest.json`。测试密钥**已删除**、未入库 |
| 首次安装 vs 应用内更新 | 首次装 `.dmg` / NSIS `.exe`；应用内更新用 `.app.tar.gz` / NSIS `-setup.exe` + `.sig`；两者都由同一次 CI 产出 |
| SwiftUI 旧版能否被这个更新器更新？ | ❌ 不能，也不打算。两套是不同 app（不同 bundle 结构与签名），首次切换到 Tauri 版必须手动下载安装（§7） |

## 1. 架构

```
┌──────────────────────────── React（只读快照）─────────────────────────────┐
│  useUpdate() ── invoke: get_update_state / check_for_updates /            │
│                 download_update / install_update / dismiss_update /       │
│                 relaunch_app                                              │
│  <UpdateBanner/>（顶部一行，非弹窗）  SettingsView「版本与更新」（手动检查） │
└───────────────────────────────▲──────────────────────────────────────────┘
                                │ 事件 update-state-changed（整份快照）
┌───────────────────────────────┴──────────────────────────────────────────┐
│ services/update_service.rs —— 唯一状态机                                   │
│   UpdateManager { phase, available, progress, error, dismissedVersion… }  │
│   ├─ op_lock: tokio::Mutex + try_lock  ← 防连点/防并发（不是靠 UI 禁用）    │
│   ├─ PreInstallHook（异步）：数据目录可写探测 + device/pairing 可读 + 停服务 │
│   ├─ 持久化 ~/.brewping/update.json（只存 dismissedVersion / lastCheckedAt）│
│   └─ UpdateBackend trait                                                   │
│        ├─ TauriUpdaterBackend（生产：tauri-plugin-updater 适配）           │
│        └─ Scripted（测试：脚本化 check/download/install 结果）              │
└───────────────────────────────┬──────────────────────────────────────────┘
                                │ 官方插件
        ┌───────────────────────┴────────────────────────┐
        │ tauri-plugin-updater：签名校验 + 下载 + 安装     │
        │ tauri-plugin-process：macOS 安装后重新拉起进程   │
        └────────────────────────────────────────────────┘
```

关键设计（对应 spec 的硬要求）：

1. **状态只有一份**：Rust 是唯一真源，React 不推导阶段，只整体替换快照；
2. **并发保护在后端**：`op_lock.try_lock()` 失败即返回当前快照 —— 检查/下载/安装中重复点击不会产生第二个任务；
3. **安装前闸门**：`PreInstallHook` 返回 Err 时**绝不调用** `install()`（单测 TC-UP-08 守住）；
4. **前端拿不到也不接受更新地址/签名**：所有命令都没有 URL/路径/签名参数，更新源固定在 `tauri.conf.json`；
5. **未配置公钥 = unsupported**：不发请求、不下载、不安装，启动日志与设置页都写明原因。

## 2. 新增 / 修改文件

| 文件 | 变更 |
|---|---|
| `src-tauri/Cargo.toml` | 新增 `tauri-plugin-updater = "2"`、`tauri-plugin-process = "2"`；**把 `tauri` 钉到 `=2.11.5`**（否则 `"2"` 会连带升级 wry/windows 全套，Windows 无法在本阶段验证） |
| `src-tauri/Cargo.lock` | 解析出 updater 2.12.0 / process 2.3.1（+431 行，tauri 仍 2.11.5） |
| `src-tauri/src/services/update_service.rs` | **新增**：九态状态机 + 后端 trait + 生产适配 + 16 例单测 |
| `src-tauri/src/services/mod.rs` | 注册 `update_service` |
| `src-tauri/src/lib.rs` | 注册两个插件；构造 `UpdateManager`（事件 sink、安装前钩子、8s+24h 定时器，开发模式不跑定时器）；6 个命令；`shutdown_services_async`（安装前清理用，避免 async 里 block_on panic） |
| `src-tauri/tauri.conf.json` | `plugins.updater`：`pubkey`（空）+ 固定 GitHub endpoints + Windows `installMode=passive` |
| `src-tauri/tauri.release.conf.json` | **新增**：`bundle.createUpdaterArtifacts = true`（只在发布构建叠加，避免本地/CI 无密钥时构建失败） |
| `src-tauri/capabilities/default.json` | 加 `updater:default`、`process:allow-restart` |
| `src/api/update.ts` | **新增**：快照类型 + 命令封装 + 事件订阅（不存状态） |
| `src/lib/use-update.ts` | **新增**：唯一订阅点（App 持有，传给设置页） |
| `src/components/update-banner.tsx` | **新增**：顶部提醒条（有新版/下载中/已下载/安装中/出错/兜底重启） |
| `src/App.tsx` | 挂载横幅；设置页「本机信息」下方新增「版本与更新」卡片（当前版本 + 手动检查 + 状态/错误） |
| `src/i18n/locales.ts` | 新增 27 条中英文案（key 集合左右对齐） |
| `package.json` | 加 `@tauri-apps/plugin-updater`、`@tauri-apps/plugin-process`；**api / updater / process 三个包钉到与 Rust crate 相同的 minor**（`2.11.0` / `2.12.0` / `2.3.1`）——Tauri CLI 会拒绝 minor 不一致的构建 |
| `Scripts/check-desktop-version.mjs` | **新增**：四处版本一致性检查（本地 / CI / 发布门禁） |
| `Scripts/updater-manifest.mjs` | **新增**：`fragment`（单平台片段）/ `merge`（汇总成 latest.json） |
| `.github/workflows/ci.yml` | macOS job 增加版本一致性检查 |
| `.github/workflows/release-desktop.yml` | **新增**：Tauri 桌面端发布流程（draft → 双平台构建 → 片段 → manifest → 发布） |

## 3. macOS 更新流程

```
首次安装：BrewPing_x.y.z_aarch64.dmg（拖进 /Applications）
应用内更新：
  1. 启动 8s 后自动检查（之后每 24h）；或设置页「检查更新」（绕过缓存）
  2. GET https://github.com/banmu123/BrewPing/releases/latest/download/latest.json
     → 取 platforms["darwin-aarch64"]
  3. 用户点「立即更新」→ 下载 .app.tar.gz（插件边下边验签）
  4. 点「安装并重启」→ 持久化闸门 → 插件把新 .app 解到临时目录并替换 bundle
  5. tauri process relaunch：重新拉起新版本（旧进程退出）
```

- 更新包：`BrewPing.app.tar.gz` + `BrewPing.app.tar.gz.sig`
- 签名：Developer ID + 公证（`APPLE_SIGNING_IDENTITY` / `APPLE_API_*`）；**更新签名是另一把钥**（`TAURI_SIGNING_PRIVATE_KEY`），两者互不替代
- 注意：macOS 上插件替换的是 `.app` bundle；用户若把它放在 `/Applications` 且无写权限会失败（错误会冒泡到 `error` 状态，可重试）

## 4. Windows 更新流程

```
首次安装：BrewPing_x.y.z_x64-setup.exe（NSIS）
应用内更新：
  1. 同一份 latest.json → platforms["windows-x86_64"]
  2. 下载 NSIS `-setup.exe`（更新包就是安装器本身）+ `.sig` 校验
  3. 安装：插件以 passive 模式启动安装器
  4. 应用**只退出**（app.exit(0)），由安装器完成替换并自行启动新版本
     —— 不再额外调一次 relaunch，避免与安装器抢启动
```

- 更新包：`BrewPing_x.y.z_x64-setup.exe`（同一份文件既是首次安装包也是更新包）+ `.sig`
- Authenticode 可选（`WINDOWS_CERTIFICATE`）；未配置时仍可更新，但 SmartScreen 会提示
- 「不要混用不同安装器格式」：manifest 里 Windows 只有 `windows-x86_64` 一个条目，指向 NSIS；MSI 不作为更新渠道

## 5. 更新密钥初始化（**维护者必须自己做**）

```bash
# 1) 生成**独立的更新签名密钥**（与 Apple / Windows 代码签名完全无关）
npx tauri signer generate -w ~/.tauri/brewping-updater.key
# 会打印 public key（形如 dW50cnVzdGVk...），并生成 ~/.tauri/brewping-updater.key.pub

# 2) 把 public key 填进 src-tauri/tauri.conf.json → plugins.updater.pubkey
#    （填之前功能一直是 unsupported —— 这是刻意的）

# 3) 私钥进 GitHub Secrets（见 §6），本地构建时：
export TAURI_SIGNING_PRIVATE_KEY="$(cat ~/.tauri/brewping-updater.key)"
export TAURI_SIGNING_PRIVATE_KEY_PASSWORD="…"   # 生成时设过密码才有
```

⚠️ **务必离线备份私钥与密码**（1Password / 加密 U 盘 / 纸质冷备）。丢失后**已安装的客户端再也收不到更新**，只能让用户手动重装。密钥不要进 Git、不要进 CI 变量明文、不要贴进 issue。

本仓库当前状态：`pubkey` 为空 → 应用启动日志会打印
`[update] 应用内更新不可用：未配置更新公钥（plugins.updater.pubkey）…`。

## 6. GitHub Actions Secrets / Variables 清单

| 名称 | 必需 | 用途 |
|---|---|---|
| `TAURI_SIGNING_PRIVATE_KEY` | ✅ | 更新包签名（**私钥内容**，不是路径） |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | 视密钥而定 | 私钥密码 |
| `MACOS_CERTIFICATE` / `MACOS_CERT_PASSWORD` / `MACOS_CERT_NAME` | ✅（macOS 正式包） | Developer ID 代码签名 |
| `TEAM_ID` / `ASC_KEY_ID` / `ASC_ISSUER_ID` / `ASC_PRIVATE_KEY` | ✅（公证） | notarization（复用 `release-mac.yml` 同一套） |
| `WINDOWS_CERTIFICATE` / `WINDOWS_CERTIFICATE_PASSWORD` | 可选 | Authenticode |
| `GITHUB_TOKEN` | 自动 | 创建 draft / 上传资产 / 发布 |

Variables：无（版本从 `github.ref_name` 推导，并与三份文件比对）。

## 7. Manifest 示例

`https://github.com/banmu123/BrewPing/releases/latest/download/latest.json`：

```json
{
  "version": "0.2.0",
  "notes": "BrewPing Desktop 0.2.0\n- 首个支持应用内更新的版本",
  "pub_date": "2026-12-05T08:27:50Z",
  "platforms": {
    "darwin-aarch64": {
      "signature": "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkK…",
      "url": "https://github.com/banmu123/BrewPing/releases/download/v0.2.0/BrewPing.app.tar.gz"
    },
    "windows-x86_64": {
      "signature": "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkK…",
      "url": "https://github.com/banmu123/BrewPing/releases/download/v0.2.0/BrewPing_0.2.0_x64-setup.exe"
    }
  }
}
```

（上面的 signature 是**格式示例**，真实值由 `TAURI_SIGNING_PRIVATE_KEY` 对各自产物签名产生；本仓库当前没有正式密钥，故没有真实签名可展示。）

平台标识规则：`darwin-aarch64`（Apple Silicon，本阶段唯一支持的 Mac 架构）、`windows-x86_64`。**Intel Mac 未支持**，所以**不写** `darwin-x86_64` —— 写了会让 Intel 用户拿到装不上的包。

## 8. 测试结果

`cd Sources/BrewPingwinDesktop/src-tauri && cargo test`

| 项 | 结果 |
|---|---|
| Rust 单测（全仓） | **368 passed / 0 failed / 1 ignored** |
| 其中更新模块 | **16 例全绿**（0.01s，无网络、无真实 Release） |
| 前端 | `tsc` 0 error；`vite build` 成功 |
| 版本一致性脚本 | 通过（0.1.0 三处一致）；tag 不匹配时按预期退出 1 |
| Manifest 工具 | 用**真实签名产物**跑通 fragment + merge，输出结构见 §7 |
| 更新包签名 | 本机用一次性密钥实测：`.app.tar.gz`(9.1 MB) + `.sig`(408 B) 生成成功 |

覆盖的 14 个要求场景（对应单测编号）：

| # | 场景 | 用例 |
|---|---|---|
| 1 | 已是最新 | TC-UP-01 |
| 2 | 存在新版本 | TC-UP-02 |
| 3 | 检查网络失败 | TC-UP-03 |
| 4 | 稍后提醒（含更高版本重新提醒、跨重启保留） | TC-UP-04 / TC-UP-16 |
| 5 | 用户主动下载 | TC-UP-05 |
| 6 | 下载进度正确 | TC-UP-05（percent=100 / total 已知） |
| 7 | 下载失败重试 | TC-UP-06 |
| 8 | 签名校验失败 | TC-UP-07（失败即不可安装） |
| 9 | 安装前持久化失败 | TC-UP-08（中止且不调用 install） |
| 10 | macOS 安装并重启 | TC-UP-09（after_install 被调用；真实 relaunch 需真机） |
| 11 | Windows 安装并退出 | 同一分支的 `after_install`（代码路径 `app.exit(0)`；Windows 未实机验证） |
| 12 | 开发环境不误触发安装 | TC-UP-10 |
| 13 | 更新期间不允许重复任务 | TC-UP-11 |
| 14 | 更新后身份/令牌/配置不变 | TC-UP-08 的持久化闸门 + 上一阶段 `device.json`/`pairing.json` 原样保留实测 |

## 9. 尚未完成的阻塞项（按优先级）

1. **更新公钥（阻塞真发布）**：`plugins.updater.pubkey` 为空 → 功能 unsupported。需要维护者生成密钥（§5）并填入配置；此后本分支才算「可接收更新」。
2. **Secrets 未配置**：`TAURI_SIGNING_PRIVATE_KEY` 等未在仓库配置 → `release-desktop.yml` 第一次跑会在签名步骤失败（脚本里有显式 `::error` 提示）。
3. **没有 `v*` Release**：`releases/latest/download/latest.json` 现在 404；必须先发一个正式版本（且该版本自身已内置公钥）才能让后续版本走应用内更新。
   - 顺序很重要：**第一个带公钥的版本必须手动安装**（旧版本没有公钥/更新器，收不到任何更新）。
4. **Windows 未实机验证**：本机是 macOS；NSIS 更新器生命周期（`app.exit(0)` 后安装器接管）只能靠 CI + 真机确认。
5. **macOS 安装路径**：若 `.app` 不在可写位置（`/Applications` 权限、或从 DMG 直接运行），替换会失败；需要真机验证并在文档里提示用户「拖进 Applications 再更新」。
6. **CI/发布流程未跑过**：`release-desktop.yml` 是静态编写的，未在真实 runner 上执行过（未推送远程）。首次使用建议先 `workflow_dispatch` 跑一次 dry-run（可临时跳过 undraft）。
7. **`/api/protocol/state` 等上一阶段遗留项**与本更新无关，见 P0 迁移审计。

## 10. 与 SwiftUI 旧客户端的关系（迁移边界）

- SwiftUI macOS 版由 App Store 分发，**没有** Tauri updater 的钥匙环/公钥概念，无法被本更新器更新；
- Tauri 桌面端首次发布时，用户从官网 / GitHub Release 手动安装 `.dmg`；
- 从**第二个** Tauri 版本起才走应用内更新；
- 两套实现共用 `~/.brewping`：`device.json` / `pairing.json` 的读写兼容已在上一阶段落地并有单测守护（更新前后不改写这些文件）。
