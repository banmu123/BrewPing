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
6. **CI/发布流程未跑过**：`release-desktop.yml` 是静态编写的，未在真实 runner 上执行过。⚠️ 这条下的旧措辞「workflow_dispatch dry-run」已作废，以文末《发布验证入口区分》为准。
7. **`/api/protocol/state` 等上一阶段遗留项**与本更新无关，见 P0 迁移审计。

## 10. 与 SwiftUI 旧客户端的关系（迁移边界）

- SwiftUI macOS 版由 App Store 分发，**没有** Tauri updater 的钥匙环/公钥概念，无法被本更新器更新；
- Tauri 桌面端首次发布时，用户从官网 / GitHub Release 手动安装 `.dmg`；
- 从**第二个** Tauri 版本起才走应用内更新；
- 两套实现共用 `~/.brewping`：`device.json` / `pairing.json` 的读写兼容已在上一阶段落地并有单测守护（更新前后不改写这些文件）。

---

# Review 修复（2026-12-05，分支 `fix/tauri-macos-p0-review`）

基线：`origin/feature/tauri-macos-unification-p0` 的 `b167ddd`。本轮只修审核问题，不重做桌面端、不开始 Agent Dock。

## R1. 下载进度：chunk 被当成累计量（P1）

**问题**：`TauriUpdaterBackend::download` 把官方回调的 `chunk: usize`（**本块长度**）直接上报成 `downloaded`，进度条永远在 1% 附近抖动。

**修复**（`services/update_service.rs`）：
- 新增 `DownloadAccumulator`：`saturating_add` 逐块累加，溢出只饱和不回绕；
- 新增 `percent_of(downloaded, total) -> Option<u8>`：`u128` 中间量防 `×100` 溢出，钳位 0–100，`total=None/0` 返回 `None`（不确定进度，不除零）；
- 真实后端的 `on_chunk` 闭包改为「累加后上报」；
- 下载完成时统一写 `percent: 100`（即使服务器没给 total）。

**新增测试**：TC-UP-17 多块累加 / 18 单调性 + 不超 100 / 19 total 未知 / 20 total=0 不除零 / 21 溢出饱和 / 22 完成必为 100%。

> 测试期间发现真实缺陷：`percent_of` 原实现 `downloaded * 100` 在 `u64` 下溢出（`total` 接近 `u64::MAX` 时 panic），已改 `u128`。

## R2. 发布工作流命令注入（P1）

**问题**：`TAG="${{ github.event.inputs.tag || github.ref_name }}"` 把外部输入直接插进 shell；后续 job 还有多处 `${{ needs... }}` 拼进 `run:`。

**修复**（`.github/workflows/release-desktop.yml` 重写）：
- 所有外部输入只出现在 `env:`，脚本内用 `"$RAW"` / `"$TAG"` 引用；
- tag 用 `grep -Eq '^desktop-v[0-9]+\.[0-9]+\.[0-9]+$'` 严格校验（拒绝空值、换行、空格、元字符、其他前缀）；
- `git ls-remote --exit-code --tags origin "refs/tags/$TAG"` 确认 tag **真实存在于远程**；
- 校验通过后才写 `GITHUB_OUTPUT`；下游 job 一律 `env: TAG: ${{ needs.guard.outputs.tag }}`，`run:` 里不再出现 `${{ }}`；
- 新增静态检查 `Scripts/check-workflow-injection.mjs`（扫描所有工作流的 `run:` 块），已接入 `hygiene` job。

## R3. 手动发布 checkout ref 不一致（P1）

**问题**：允许输入 tag，但各 job 仍 checkout 当前 branch —— 可能把分支代码发布成历史 tag。

**修复**：
- 触发方式收敛为 tag push（`desktop-v*`）或 `workflow_dispatch`（**必填** tag 输入）；
- `guard` 校验 tag 存在 + 版本一致（`check-desktop-version.mjs "$TAG"`）；
- `macos` / `windows` / `manifest` 全部 `ref: ${{ needs.guard.outputs.tag }}`，并新增「Assert checked-out revision」步骤：打印 SHA + `git describe --tags --exact-match` 必须等于目标 tag，否则 `::error` 失败。

## R4. 新旧发布工作流抢同一个 Release（P1）

**修复**：**tag 命名分离**
- 旧 SwiftUI macOS：`vX.Y.Z`（`release-mac.yml` 触发器保持 `v*` 不变，仅在文件头补发布边界说明）；
- Tauri 桌面（macOS + Windows）：`desktop-vX.Y.Z`（`release-desktop.yml` 只监听 `desktop-v*`）。

两者前缀不同 → 不会对同一个 tag 抢建 Release。历史已发布的 `v*` Release 与下载链接一字未改；`Scripts/check-desktop-version.mjs` 与 `Scripts/updater-manifest.mjs` 均已支持 `desktop-` 前缀（并对非法 tag 直接报错）。

## R5. 正式平台配置未接入 Release 构建（P1）

**问题**：release workflow 只传 release overlay；且 `tauri.macos.conf.json` 里是 P0 测试 Bundle ID。

**修复**：
- `tauri.release.conf.json` 增加 `identifier: com.brewping.desktop` + `bundle.macOS.hardenedRuntime: true`（公证前提）；
- macOS / Windows 构建显式叠加两份配置：`--config src-tauri/tauri.<platform>.conf.json --config src-tauri/tauri.release.conf.json`（已实测 CLI 支持多次 `--config`，按顺序覆盖）；
- 新增 `Scripts/check-tauri-release-config.mjs`：按 Tauri 合并语义（对象深合并、数组替换）复算三层配置，断言正式 ID / app+dmg / 13.0 / icns / NSIS+MSI / 安装目录可选 / 中英语言 / ico / updater 开关 / 固定更新源；并断言**测试构建**仍用 `p0test` 且不产 updater 产物。**不需要任何签名密钥**，已接入 CI `hygiene`。
- 构建后断言（workflow 内）：`.app` 的 `CFBundleIdentifier == com.brewping.desktop`、`codesign` 输出**不得含 adhoc**、`.app.tar.gz` + `.sig` + `.dmg` 存在；Windows 断言 `-setup.exe` + `.sig` + `.msi` 存在。

**本机实测（一次性密钥，随后删除）**：`--config macos --config release` 构建结果 —— Bundle ID `com.brewping.desktop`、`LSMinimumSystemVersion 13.0`、`codesign flags=0x10002(adhoc,runtime)`（hardened runtime 生效）、`BrewPing.app.tar.gz` 9.1 MB + `.sig` 408 B 生成成功。

> 注：`bundle.createUpdaterArtifacts=true` 且 `plugins.updater.pubkey` 为空时，Tauri 会在**打包末尾**报 `failed to decode pubkey` 并失败 —— fail-closed，符合「没有公钥不许假装能更新」的要求。首次真实发布前必须填公钥。

## R6. 安装失败后 HTTP / mDNS 不恢复（P1）

**问题**：`prepare_for_update()` 在数据检查阶段就停了服务；安装失败但进程还活着时，手机端再也连不上。

**修复**：
- 新增 `services/lifecycle.rs`：`start_services` / `stop_services` 的**唯一实现**，两道幂等闸门（`server_handle.is_some()` 直接返回；`mdns` 槽位已占则不重复注册）；端口沿用 `http_port` 现值，恢复后不变；
- 更新流程拆成三段：`PreInstallHook`（**只**做数据目录可写 + device/pairing 可读，不停服务）→ `SuspendHook`（停 HTTP/mDNS）→ `install()`；
- 失败路径（install 失败 / after_install 失败）调用 `ResumeHook` 恢复；成功路径**不**恢复（macOS relaunch、Windows 交给安装器）；
- `lib.rs` 的开机启动与失败恢复走同一个 `start_services_with_ui`，不会出现「恢复时少注册 mDNS」的分叉。

**新增测试**：TC-LC-01 启停状态翻转 / 02 重复 start 幂等（端口不漂移）/ 03 停→起同端口且能 accept / 04 重复 stop 幂等；TC-UP-29 数据检查失败**不**停服务 / 30 安装失败恢复一次 / 31 成功不恢复 / 32 重启失败也恢复 / 33 重复恢复不起第二套。

## R7. 检查失败被当成 24h 成功缓存（P2）

**修复**：只有 `up-to-date` / `available` 才调 `mark_checked()` 并落盘 `lastCheckedAt`；失败只记内存 `last_failure` + `FAILURE_BACKOFF = 10min` 自动退避（不落盘）。

**新增测试**：TC-UP-23 成功缓存跳过自动检查 / 24 失败不落盘 + 退避到期重试 / 25 重启后不被上次失败挡住 / 26 手动检查永远绕过。

## R8. `Downloaded` 未被保护（P2）

**修复**：
- `UpdatePhase::is_busy()` 纳入 `Downloaded` → `canCheck=false`，`check()` 直接返回当前快照（不清 `available`、不覆盖 pending）；
- 新增 `UpdateManager::reset()` + `update_reset` 命令 + 后端 `clear()`：显式放弃本次更新（清 pending 与已下载字节），是「下载完成后想重新检查」的唯一出口之一；`dismissedVersion` 保留；
- 前端横幅在「已下载」态新增「暂不安装」按钮（调用 reset）。

**新增测试**：TC-UP-27 下载后重查不改状态 / 28 reset 解锁且保留 dismissed。

## R9. CI（§十一）

- 保留 Swift / iOS / watchOS / Android / Windows 全部既有 job；macOS Tauri job 保留并增强；
- macOS job 增加 job 级隔离：`BREWPING_HOME=${{ runner.temp }}/brewping-ci-home`、`BREWPING_PORT=18787`；
- 新增「Tauri test bundle」步骤：不带任何签名 Secret 打包，断言 Bundle ID 为 `com.brewping.desktop.p0test` 且**不产** updater 产物；
- `hygiene` job 增加三项静态门禁：桌面版本一致性、发布配置解析、工作流注入扫描。

## R10. 本轮测试结果与验证结论

| 项 | 结果 |
|---|---|
| `npm ci` / `tsc` / `vite build` | ✅ 通过 |
| `cargo test --locked --no-fail-fast` | ✅ **389 passed / 0 failed / 1 ignored**（上一轮 368） |
| 其中更新模块 | ✅ **33 例**（上一轮 16） |
| 其中服务生命周期 | ✅ **4 例**（新增） |
| `cargo check --locked --all-targets` | ✅ 无 error/warning |
| `cargo build --release --locked` | ✅ 通过 |
| macOS `.app`（测试配置，无密钥） | ✅ Bundle ID `com.brewping.desktop.p0test`，无 updater 产物 |
| macOS `.app`（正式配置 + 一次性密钥） | ✅ Bundle ID `com.brewping.desktop`、13.0、hardened runtime、`.app.tar.gz` + `.sig` |
| macOS `.dmg` | ✅ 10 MB（仍用 `hdiutil` 兜底：本机 `create-dmg` 被 PATH 上的 grep shim 打断，属环境问题） |
| Windows 真实构建 | ❌ **未验证**（本机 macOS）。CI 会构建 NSIS + MSI，但尚未跑过 runner |

## R11. 仍然缺失 / 未验证（不夸大）

1. `plugins.updater.pubkey` **仍为空** → 应用内更新仍是 `unsupported`；正式发布前必须由维护者生成并填入（密钥生成方法见 §5）。
2. GitHub Secrets（更新签名 / Apple 证书 / 公证 / 可选 Authenticode）**仍未配置**。
3. `release-desktop.yml` 与新增 CI 步骤**尚未在真实 runner 上跑过**（未推送、未建 PR）。
4. Windows 更新器生命周期（`app.exit(0)` → 安装器接管）仍未真机验证；Windows MSI 虽保留在构建里，但**不作为**更新渠道（manifest 只指向 NSIS）。
5. macOS 安装路径权限（`.app` 不在可写位置）未真机验证。
6. 正式签名/公证未验证：本机只有 ad-hoc（测试构建与一次性密钥验证均不代表 Developer ID + 公证已跑通）。

## R12. OpenCode PTY 阻塞项（仍然存在）

与上一轮结论一致：SwiftUI 版 OpenCode 走 `forkpty` 交互会话（等 `Ask anything`、bracketed paste、回显确认），Tauri 版是 headless `opencode run`。**本轮未改动，也未宣称解决**；在 PTY 迁移完成前，Tauri macOS 版不能替代正式 Mac 版。

## R13. 下一阶段建议

1. 填 `pubkey` + 配 Secrets，在**测试环境**验证 manifest 汇总逻辑（本地 `--self-test`），再做一次真实但受控的 Tauri 发布（见文末《发布验证入口区分》）；
2. 用 desktop-v0.2.0 发第一个"必须手动安装"的正式版，再验证第二个版本的应用内更新（macOS + Windows 各一台真机）；
3. 单独排期 OpenCode PTY（`portable-pty` spike 先行）；
4. 后续再评估 Agent Dock / 全局快捷键等（本轮不做）。

---

# Review 第二轮：发布与渠道安全（`fix/tauri-release-win-socket`）

## 1. Manifest 汇总是否真实跑通

✅ **脚本链路已真实跑通**：`node Scripts/updater-manifest.mjs --self-test` 覆盖并全部通过：
- `fragments/{darwin,windows}.json`（`merge-multiple: true` 平铺）→ 成功生成 latest.json；
- `fragments/updater-fragment-{darwin,windows}/*.json`（download-artifact 默认子目录）→ 同样成功；
- 缺 Windows 片段 → 拒绝；同一 target 两份 → 拒绝；URL 指向别的 tag → 拒绝。

workflow 侧已改为 `pattern: updater-fragment-*`、`merge-multiple: true`，merge 时传 `--tag "$TAG"`；`gh release upload latest.json` 成功后才 `gh release edit --draft=false --prerelease=false --latest=true`。**真实 GitHub Artifact 下载尚未跑过**（本分支不推送、不创建 Release）。

## 2. Windows 端口独占与恢复

- Unix：保留 `SO_REUSEADDR`（TIME_WAIT 恢复语义），新增真实 bind 测试：第一个 listener 活着时第二个绑定必须失败，释放后可同端口重绑（TC-HS-01）；
- Windows：`bind_listener` 禁用 `SO_REUSEADDR`，bind 前调用原生 `setsockopt(SOL_SOCKET, SO_EXCLUSIVEADDRUSE=-5)`；不引入 `SO_REUSEPORT`；
- 恢复：`start_server_strict` 只绑原端口，20×250ms 有限重试；被别的真实监听占用才回落且显式告警；`abort()` 后等任务结束（上一轮已修）；
- 新增 Windows 专属测试（CI Windows job 运行）：TC-HS-W01 第二 listener 不能抢占、W02 停止重启同端口、W03 外部占用回落、W04 TIME_WAIT 有限重试恢复原端口。

**本机 macOS 实测**：391 单测全绿；Windows FFI 函数已单独交叉编译到 `x86_64-pc-windows-msvc` 通过。**Windows 真实 socket 行为未在本机执行**（无 Windows runner；完整交叉编译被 ring 的 Windows SDK 头文件阻断）。

## 3. Tauri / SwiftUI 更新渠道是否彻底隔离

配置层已隔离：Tauri 发布显式 `--latest=true` + 发布后校验 `releases/latest` 必须是 `desktop-v*` 且含 `latest.json`；SwiftUI 发布加 `make_latest: false`；`Scripts/check-update-channel.mjs` 对三条工作流 + updater 配置 + manifest 工具做静态门禁（已通过）。

**边界**：这是「Latest 指针归属策略」，不是物理隔离——`/releases/latest` 仍全仓库共享。真实隔离效果只有在第一次 Tauri 正式发布后、由 CI 的 `Verify Stable update channel` 步骤在真实 GitHub 上验证；历史 `v1.0.0` 等 Release 资产和下载链接未改动。

## 4. Windows Tauri 安装包是否实际构建成功

❌ **本机未构建**（macOS 环境且无 Windows SDK）。CI windows job 已加入：`cargo check --all-targets`、`cargo build --release`、以及 `npx tauri build --config src-tauri/tauri.windows.conf.json --bundles nsis,msi`（不叠加 release overlay、无签名私钥、不产 `.sig`），并断言 NSIS/MSI 产物存在、无 updater 签名资产；job 级 `BREWPING_HOME`/`BREWPING_PORT` 隔离。需在 Windows runner 上实跑确认。

## 5. 仍存在的阻塞项

- `plugins.updater.pubkey` **仍为空**、正式 Secrets 与 Apple 公证未配置 → 当前客户端仍是 `unsupported`，**不具备正式 Release 条件**；
- GitHub Latest 指针的隔离策略尚未在真实 Release 上验证；
- Windows 真实 socket 测试与安装包构建尚未运行；
- **OpenCode 交互式 PTY 仍是独立迁移阻塞项**（本轮未处理，未宣称解决）。

## 6. 下一阶段建议

1. 在 Windows runner 上实跑新增的 Windows job（含 NSIS/MSI 打包与 4 个 socket 测试）；
2. 维护者生成并安全备份更新密钥、配置 Secrets 后，在专用测试仓库/受控 tag 上验证 manifest 汇总与 Latest 指针归属 —— **不要**把 `Release desktop (Tauri)` 当成无副作用的 dry-run（见文末）；
3. 再单独排期 OpenCode PTY spike；Agent Dock 等仍不在本阶段范围。

---

## 发布验证入口区分（勘误，2026-12-05 第三轮）

此前报告中「用 `workflow_dispatch` 做一次 dry-run」的说法**不准确**，必须纠正：

| 入口 | 作用 | 副作用 |
|---|---|---|
| `CI` workflow 的 `workflow_dispatch`（`.github/workflows/ci.yml`） | **安全的非发布验证入口**：跑 Swift / iOS+watchOS / Windows / macOS Tauri / Android / hygiene 六个 job，含无密钥的 NSIS+MSI 与 `.app` 测试打包 | 无 Release、无正式签名、无 `latest.json` 上传 |
| `Release desktop (Tauri)` 的 `workflow_dispatch`（`.github/workflows/release-desktop.yml`） | **真实发布流程**：校验目标 tag → 建/复用 Draft → 签名公证 → 上传正式安装包、`.sig`、`latest.json` → `undraft` + `--latest=true` | **会**创建 Draft Release、上传正式资产并公开 Release；已有 Secrets 会被使用；**绝不能**称为 dry-run |

- 想在正式发布前验证流程，只能用 `CI` 的手动触发（或本地的 `Scripts/updater-manifest.mjs --self-test` 等静态/单测）；
- 要验证 manifest 汇总与 Latest 指针归属，应在**专用测试仓库或受控 tag**上跑完整发布，而不是在主仓库上"试一下"；
- 本轮未运行 `Release desktop (Tauri)`，未创建任何 Draft / Release，未配置或生成正式密钥。

## 第三轮补修结果（同一分支，2026-12-05）

### Windows socket 行为修正前后

| | 修正前 | 修正后 |
|---|---|---|
| Unix `SO_REUSEADDR` | true | true（保留 TIME_WAIT 恢复语义） |
| Windows `SO_REUSEADDR` | 测试无条件下 **true 断言**，与生产代码"关闭"矛盾 | 生产关闭；Windows 测试用 `getsockopt` 读取真实值断言 **false** |
| Windows `SO_EXCLUSIVEADDRUSE` | 无独立 option 验证 | bind 前设置，测试用 `getsockopt(-5)` 断言 **true** |
| 端口劫持模拟 | 仅用我们自己的 `bind_listener` 试第二次绑定 | 新增：先起生产 listener（`0.0.0.0:port`），再用**原生 socket 主动打开 `SO_REUSEADDR`** 抢绑同一地址，必须失败（TC-HS-W01b） |
| TIME_WAIT 恢复窗口 | 20×250ms = 5s | 40×250ms = 10s（仍是有界；超时后只有真被占用才回落且显式告警）；Windows TC-HS-W04 用同一窗口 |

⚠️ Windows 的 socket option 查询、端口劫持模拟与 TIME_WAIT 恢复**只在本机 macOS 上做了代码/交叉编译层检查，未真实运行**；唯一可信验证是新加入的 Windows runner CI job。

### Release tag SHA 解析

`resolveTagSha()` 纯函数 + 7 例测试（13/13 全过）：
- annotated（直接 ref + peeled ref）→ 取 peeled commit SHA；
- lightweight（仅直接 ref）→ 取直接 SHA；
- 不存在 / 输出为空 / 混入别的 tag / 同一 ref 多个不同 SHA / SHA 格式非法 → 一律拒绝，**不回退分支 HEAD**。

workflow 改为同时查询 `refs/tags/$TAG` 与 `refs/tags/$TAG^{}`，由 `Scripts/resolve-tag-sha.mjs` 解析（输入仍只经 env，无 shell 插值）。

### CI 分支触发

`ci.yml` 的 `push.branches` 加入 `fix/tauri-release-win-socket`，后续向该分支 push 会自动跑六个 job（含 Windows 的 socket 测试与 NSIS/MSI 打包），`pull_request` 与 `workflow_dispatch` 保持不变。

### 本地验证汇总

`node Scripts/updater-manifest.mjs --self-test` ✅；`node --test Scripts/tests/*.test.mjs` **13/13** ✅；`check-update-channel` / `check-workflow-injection` / `check-tauri-release-config` ✅；`npm ci` / `tsc` / `vite build` ✅；`cargo test --locked` **392 passed / 0 failed**，`cargo check --locked --all-targets` ✅；`git diff --check` ✅。

**仍未验证**：Windows runner 上的 5 个 Windows 专属 socket 测试、NSIS/MSI 打包、以及真实 Release 的 Manifest 汇总和 Latest 指针归属。
