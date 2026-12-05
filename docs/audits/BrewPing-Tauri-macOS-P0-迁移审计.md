# BrewPing Tauri macOS P0 迁移审计

> 目标：让现有 Tauri 2 桌面项目（`Sources/BrewPingwinDesktop/`）**真正**在 macOS 上编译、运行、
> 打包，并与 SwiftUI 正式版共用同一份用户数据；同时不破坏 Windows 构建、不动 iOS/watchOS 协议。
>
> - 分支：`feature/tauri-macos-unification-p0`
> - 基线：`ae7ddeeb36cc202c55fcd95f47eed7d5ee2937cc`（`origin/main`，2026-12-05 拉取）
> - 验证机：macOS 15.7.3（arm64 / Apple Silicon）、Rust 1.98.1、Node 22.23.4、Xcode CLT 26.x
> - 方法：源码双向对读（Swift ↔ Rust）→ 改造 → 真实构建 → **隔离环境**（`BREWPING_HOME` / `BREWPING_PORT`）
>   启动实机验证 → 逐项标注结论。所有结论都能在本文指到的文件/命令处复核。

## 0. 结论先行

| 判定 | 内容 |
|---|---|
| ✅ 成立 | macOS 可编译（`cargo check/test/build`）、可启动、可打包 `.app` 与 `.dmg`；HTTP + mDNS 起得来；本机 Agent（OpenCode / Codex）被正确发现；**SwiftUI 版的 `device.json` / `pairing.json` 被原样复用**（设备 ID 与 token 都不重生成）；桌面 UI 与 Windows 是同一份 React 代码 |
| ⚠️ 部分 | 托盘状态项**已创建**，但本机菜单栏已溢出（13+ 状态项 + 刘海），系统把新项排到可视区外（`kCGWindowIsOnscreen=false`）——不是创建失败，但「肉眼可见」没能在这台机器上验证 |
| ❌ 未实现 | macOS 的一键安装（Node / NVM / CLI）——只做检测，安装入口显式标「本平台未支持」 |
| 🚧 迁移阻塞 | **OpenCode 的交互式 PTY**：SwiftUI 版是 `forkpty` 交互会话（等 `Ask anything`、bracketed paste、回显确认），Tauri 版是 headless `opencode run <text>`。两者不是等价实现，**不得**宣称 macOS 版功能对齐 |
| ➕ 新增 | macOS 单实例（socket 占位 + 唤起主窗口）、配对尝试限速（补齐 SwiftUI 已有的防暴力枚举护栏） |

一句话：**基础可用，但 OpenCode 交互能力回退是硬阻塞；在解决之前不能替换正式 Mac 版。**

## 1. 产物与规模

| 产物 | 路径 | 说明 |
|---|---|---|
| `.app` | `src-tauri/target/release/bundle/macos/BrewPing.app` | 23 MB 可执行文件 + 1 个 `icon.icns`；ad-hoc 签名 |
| `.dmg` | `src-tauri/target/release/bundle/dmg/BrewPing_0.1.0_aarch64.dmg` | 8.9 MB，UDZO；见 §2 的打包偏差说明 |

| 项 | 值 |
|---|---|
| Bundle ID（测试包） | `com.brewping.desktop.p0test`（**刻意区别于正式版 `com.brewping.desktop`**，避免覆盖已安装的 SwiftUI 版） |
| 最低系统版本 | `LSMinimumSystemVersion = 13.0`（与 SwiftPM `platforms: [.macOS(.v13)]` 一致） |
| 架构 | `arm64` 单架构（本机只装了 `aarch64-apple-darwin` target；Universal 未验证） |
| Rust 测试 | **353 例**：352 passed / 0 failed / 1 ignored（doc-test） |
| 前端 | `tsc` 0 error；`vite build` 产出 1.22 MB JS（gzip 362 KB） |

## 2. 构建验证（A）

| 检查 | 结果 | 证据 |
|---|---|---|
| `npm ci` | ✅ | 按 `package-lock.json` 重装 191 个包成功 |
| `npm run build` | ✅ | `tsc && vite build`，无类型错误 |
| `cargo fmt --check` | ⚠️ **基线即不通过** | 375 处 diff / 31 个文件 —— 该仓库从未整体 rustfmt。本阶段**没有**全仓格式化（会产生 31 个文件的纯格式噪音）；新增/重写的 3 个文件已单独 `rustfmt --check` 通过 |
| `cargo test --locked` | ✅ | 352 passed / 0 failed |
| `cargo check --locked --all-targets` | ✅ | 无 error、无 warning |
| `cargo build --release` | ✅ | 见 `target/release/brewping-desktop` |
| `tauri build --bundles app` | ✅ | 见 §1 路径 |
| `tauri build --bundles dmg` | ⚠️ | 官方 `create-dmg`（`bundle_dmg.sh`）在本机失败：脚本内 `hdiutil info \| grep -E` 被**本机 PATH 上的 grep shim** 打成 `bad regex`，随后判「interstitial 镜像未找到」。换干净 `PATH` 与非沙箱重跑均复现（属环境工具链，不是产品缺陷）。**已用 `hdiutil create -format UDZO` 从同一 `.app` 生成等价 `.dmg`**，内容为 `BrewPing.app` + `Applications` 链接（无自定义背景/图标布局） |
| Universal Binary | ❌ 未验证 | 本机 `rustup target list --installed` 只有 `aarch64-apple-darwin`。要出 Universal 需 `rustup target add x86_64-apple-darwin` 后再 `--target universal-apple-darwin` |

签名分级（务必区分，别当成发布就绪）：

| 级别 | 本阶段状态 |
|---|---|
| 本地未签名/临时签名测试构建 | ✅ 已产出（`codesign` 显示 `flags=0x2(adhoc)`、`Signature=adhoc`，`hardenedRuntime=false`） |
| Developer ID 签名构建 | ❌ 未做（无证书，未配置 `APPLE_*` 环境变量） |
| Apple 公证构建 | ❌ 未做（tauri 明确 `Warn skipping app notarization`） |

## 3. 运行验证（B）

隔离方式：`BREWPING_HOME=/tmp/bp-p0-run`、`BREWPING_PORT=18787`。**正式版 `~/.brewping` 与 8787 全程未被写入**（脚本启动时会打印告警行）。

| 项 | 结果 | 证据 |
|---|---|---|
| 应用能否启动 | ✅ | 进程常驻；`setup completed in 14–38ms` |
| 主窗口是否正常 | ✅ | `CGWindowList`：`layer=0 onscreen=true name=BrewPing bounds=900x670@(285,130)`；截图为 Setup Wizard（React UI）正常渲染 |
| 菜单栏（托盘） | ⚠️ **部分通过** | `CGWindowList` 中存在我们的 `layer=25 Item-0`（34×36，pid 为本进程）→ **NSStatusItem 创建成功**；但 `onscreen=false`：本机菜单栏已有 13+ 状态项（微信/Clash/Watt/控制中心/UU远程…）且屏有刘海，系统把新项排到可视区外。**无法在这台机器上肉眼确认图标**，换干净环境应可见 |
| 单实例 | ✅ | 第二次启动进程立即退出（exit 0），日志 `single-instance: 已有实例在监听 …/instance.sock`；HTTP 端口未出现第二个绑定 |
| HTTP Server | ✅ | `/api/status` 返回 `{"status":"online","host":"Chenzk.local","defaultAgent":"opencode","session":null}`；端口 18787 |
| mDNS | ✅（广播已启动） | 日志 `mDNS broadcasting: Chenzk.local on 192.168.0.222:18787` + `mDNS broadcasting started`。**未**做 iPhone 实机发现验证（本阶段无设备授权，见 §6 遗留） |
| 退出后释放 | ✅ | `kill` 后 `curl` → `000`（端口不再可达）；`shutdown_services` 会 `abort` HTTP 任务并 `stop()` mDNS（本轮去掉了原先的 `mem::forget(mdns)`） |
| 关窗隐藏 / 托盘恢复 | ⚠️ 未验证 | 代码路径在 `on_window_event(CloseRequested → hide + prevent_close)`，托盘「显示主窗口」调 `show/unminimize/set_focus`；但本环境无辅助访问权限，无法模拟点击或 ⌘W，**没有实机证据** |

## 4. 核心功能验收（C）

标记含义：**已通过 / 部分通过 / 未实现 / 未验证 / 存在迁移阻塞**。

| # | 功能 | 标记 | 说明 |
|---|---|---|---|
| 1 | Agent 发现 | **已通过** | 本机实测：`opencode 1.18.11`（`~/.opencode/bin`）、`codex 0.153.4`（nvm v22.12.0）；`claude` / `pi` 未安装 → `installed:false`。发现耗时 678–882 ms（后台线程，不阻塞窗口） |
| 2 | 设备身份兼容旧 Swift 版 | **已通过** | 预置 Swift 格式 `device.json`（`deviceId` + 数值 `createdAt`）→ 启动后**逐字节保留**；单测 `reads_swift_ui_identity_file` / `written_file_is_readable_by_swift_decoder` 双向守住 |
| 3 | 配对 token 保留 | **已通过** | 预置 Swift 格式 `pairing.json`（64 hex token + 数值 `createdAt`）→ 启动后 token 未变（`token_len: 64`，前缀校验通过）；`/api/agents` 用该 token 直通，无 token → 401 |
| 4 | 会话 | **已通过**（契约层） | `/api/conversations` 200 空列表；`POST /api/session/start`、`/stop` 由单测覆盖（含自动建对话语义） |
| 5 | 消息发送 | **未验证（真实 Agent）** | 按任务约束**没有**真实调用 opencode/codex 执行会改文件的任务。执行链路（spawn → 流式增量 → 终态落库 → 清指针）由集成测试用平台自适应桩程序覆盖（macOS 用 `sh` 脚本，Windows 仍用 `.cmd`） |
| 6 | 回复 / 流式状态 | **已通过**（测试层） | `stdout_is_streamed_as_deltas_before_completion`、`message_roundtrip_completes`、`failing_command_streams_and_settles` 在 macOS 上真实 spawn `sh` 桩并通过 |
| 7 | 审批闸门 | **已通过**（测试层） | `dangerous_message_is_pended_then_executed_on_approve`、`always_approve_and_auto_mode`、`approval_and_session_interaction` 全绿 |
| 8 | 工作目录 | **已通过** | `/api/folders/roots` 返回 `platform=macos`、`/` 与 `/Volumes/*`；`/api/folders?path=/tmp` 正常分页；`current_dir_switches_subprocess_cwd` 证明子进程 cwd 真的切过去了（macOS 的 `pwd` 物理路径 vs `/var` 符号链接已规范化比较） |
| 9 | OpenCode 交互式 PTY | **存在迁移阻塞** | 详见 §6 |
| 10 | 环境配置（一键安装） | **未实现** | macOS 只做检测；安装入口显式 `blocked: "unsupported-platform"`，UI 禁用并给出 Homebrew/官方脚本文案。**不会**执行 winget/PowerShell，也不会伪造成功 |

## 5. 功能差异对照（D）

| 功能 | 当前 Swift macOS | Tauri macOS（本阶段） | 是否一致 | 后续处理 |
|---|---|---|---|---|
| 桌面 UI | SwiftUI（`Sources/BrewPingDesktop`、`Sources/App`） | React + TS（与 Windows 同一份） | ❌ 实现不同，**功能集不等价** | P1 补齐；SwiftUI 版保留不删 |
| OpenCode 运行模式 | 交互式 PTY（`forkpty`，TUI，`Ask anything` 就绪标记，bracketed paste，回显确认） | headless `opencode run <text>`（一次性输出） | ❌ **不一致（阻塞）** | P1 引入跨平台 PTY（见 §6） |
| Claude Code 执行 | `-p <text> --output-format text [--model]` | 同 | ✅ | 参数逐字对齐（`command_runner::headless_args` ↔ `CLIAgentImplementations`） |
| Codex 执行 | `exec --skip-git-repo-check -s workspace-write <text> [--model]` | 同 | ✅ | 同上 |
| pi 执行 | `-p <text> [--model]` | 同 | ✅ | 同上 |
| Agent 发现 | `/usr/bin/which` + `conventionalSearchPaths()`（nvm default 优先 → Homebrew → `/usr/local/bin` → `~/.local/bin` → 其余 nvm 版本） | 同一套顺序，改用 `which_in` 注入 PATH；**额外**覆盖 `~/.opencode/bin`、`~/.bun/bin`、volta、fnm | ✅（更宽） | 若发现误判可收窄；顺序已用纯函数测试锁定 |
| 子进程 PATH | 前置注入（`additionalPATHEntries`） | 前置注入（`extra_path_dirs()`，`:` 分隔） | ✅ | — |
| 设备身份 | `bp_mac_` + `{deviceId, createdAt: Date 数值}` | 同（且同时能读 `device_id`/`created_at` 旧 Windows 格式） | ✅ | 新设备用 `bp_mac_`；已存在 ID 原样保留 |
| 配对与鉴权 | 6 位码/10 min/一次性、64 hex token、Bearer、写操作 timestamp+nonce、**来源+全局限速** | 同；本轮补齐限速（401/429 分离、`Retry-After`） | ✅ | 限速策略与 Swift 逐项一致（5/5min、30/5min、冷却 60s、来源上限 256） |
| 配对深链 `osType` | `mac` | `mac`（本轮修复：曾硬编码 `windows`） | ✅ | Windows 仍发 `windows` |
| 目录浏览 | `/` + `/Volumes/*`、`//server/share` 拒绝、TCC 权限错误显式 403 | 同 | ✅ | 白名单已含 `/` 与卷（此前只含 home → `/` 会 403） |
| 数据目录 | `~/.brewping` | 同（`BREWPING_HOME` 可覆盖） | ✅ | 统一入口 `services/paths.rs`，7 处散落拼接已收敛 |
| 工作目录偏好 | `workdirs.json` | 同 | ✅ | — |
| 多对话 / 置顶 / 归档 | `conversations/` | 同 | ✅ | — |
| 模型与厂商配置 | `model_providers.json` + 各 CLI 原生配置接管 | 同（cc-switch 能力更全：opencode/claude/codex/pi 四家写回） | ✅ 超集 | — |
| 环境检测 | `zsh -lc` 受控探测 + nvm 版本、Homebrew、系统 Python | 目录探测（不 spawn shell）+ `~/.nvm` 版本清单；nvm 版本号未取 | ⚠️ 部分 | P1 补受控登录 shell 探测（只跑固定命令，不拼用户输入） |
| 一键安装 | 官方脚本 / npm -g | **未实现**（显式未支持） | ❌ | P1 做 Homebrew/官方脚本 + 明示状态 |
| 单实例 | 无（SwiftUI 版未做） | macOS socket 占位 + 唤起主窗口；Windows 仍用互斥体 | ➕ | 已用 5 个单测覆盖（含崩溃残留 socket） |
| 托盘 | SwiftUI `MenuBarExtra`（LSUIElement，无 Dock 图标） | Tauri `TrayIcon` + `ActivationPolicy::Accessory`（无 Dock 图标） | ⚠️ 部分 | 图标是彩色 32×32（未做 macOS 模板图标）；菜单栏溢出时不可见 |
| 关窗行为 | 隐藏到菜单栏 | 同（`prevent_close + hide`） | ⚠️ 代码一致、未实机验证 | P1 人工点一遍 |
| 退出时停服务 | 进程退出即回收 | 显式 `shutdown_services()`（abort HTTP + stop mDNS） | ✅ | — |
| `GET /api/protocol/state` | 有（Phase 2 投影） | **无** | ❌ | iOS/watch/Android 三端均不消费（全仓 `grep -r "protocol/state"` 无客户端调用）；P1 若要用再实现投影 |
| `POST /api/agents/{id}/switch` | 有 | 本轮补齐（手表切换 Agent 依赖它） | ✅ | 响应 `{"success":true,"activeAgent":…}`，未知 Agent → 404 |
| 并发写文件 | `Data.write(.atomic)` | 原子写（tmp + rename / hard_link） | ✅ | 身份、配对、对话索引 |

UI 相关（React 侧）本轮只改两处，均为「不虚报能力」：

1. `EnvironmentStatus` 新增 `platform` / `installSupported`；
2. 环境卡片：`blocked="unsupported-platform"` 时按钮禁用并显示「当前平台暂不支持一键安装」，NVM/Node 安装按钮在 macOS 上不再可点。

## 6. 迁移阻塞项：OpenCode 交互式 PTY

**证据（Swift）**：`Sources/Agents/OpenCodeAgent.swift` 用 `PTYManager` → `forkpty` 起交互 TUI 会话：
等 `interactiveMarker = "Ask anything"`（40s 超时）→ 以 `\e[200~…\e[201~` bracketed paste 写入 → `\r` 提交 → 在 10s 内确认回显；`PTYSession` 维护 40×120 终端、字节累积与退出码。

**证据（Rust）**：`command_runner::headless_args` 对 `opencode` 落到 `_ => vec!["run", text]`，即一次性 headless，读完 stdout 就结束；没有 PTY、没有 TUI 状态、没有中断/多轮上下文。

**为什么不能宣称等价**：
- 交互模式下用户能看到 TUI 界面、能中途干预；headless 只有最终文本；
- `opencode run` 的会话上下文、工具调用可视化、权限交互在 TUI 里，headless 走的是另一条路径；
- 输出形态不同 → 现有「终端」视图（逐行原始输出）语义变了。

**P1 候选方案**（需先做一次 spike，再定）：
1. `portable-pty`（Rust，跨平台）+ 最小 ANSI 屏幕模型（只解析光标/清屏/换行 + 取文本），复用现有 `terminal_state` 展示；
2. 或保留 headless 但**在 UI 明确标注**「非交互模式」，并把 PTY 作为独立里程碑；
3. 两条路都要有「中断/停止」语义（现在 headless 进程无法中途停，`/api/session/stop` 只清指针）。

在本项解决前：macOS 版本**不具备**旧版 OpenCode 交互能力，审计结论保持「存在迁移阻塞」。

## 7. 数据兼容细节（迁移安全的核心）

| 文件 | Swift 版格式 | Rust 读 | Rust 写 | 风险控制 |
|---|---|---|---|---|
| `device.json` | `{"deviceId":"bp_mac_xxxxxxxx","createdAt":<2001 起秒数>}` | 兼容 `deviceId`/`device_id`、数值/字符串时间戳 | **按 Swift 形态写**（camelCase + 数值），保证回退到正式版也能读 | ID 原样保留；空 ID 视为损坏；硬链接原子落位（并发首启收敛到同一 ID） |
| `pairing.json` | `{"token":"<64 hex>","createdAt":<数值>}` | 同上（另兼容旧 Windows 的 RFC3339 字符串） | 数值 `createdAt` + `0600` | **绝不重新生成 token**（否则所有手机/手表 401） |
| `approval.json` | `{"mode":"safe|askAll|auto","alwaysAllowCodes":[…]}` | 同 | 同 | 档位与白名单双向可读 |
| `workdirs.json` | `{"workdirs":{agentId:path}}` | 同 | 同 | — |
| `conversations/` | 每对话一个 JSON | 同 | 同 | 启动做中断恢复与空对话清理 |
| `models.json` / `model_providers.json` | 各自结构 | 同 | 同 | — |

统一目录入口新增 `services/paths.rs`：

- `paths::brewping_dir()` ：`$BREWPING_HOME`（支持 `~`、相对路径锚定 home）或 `~/.brewping`；
- `paths::port()`：`$BREWPING_PORT`（非法值回落 8787 并告警）；
- 原先 7 处各自拼 `home/.brewping` 的模块（device / pairing / approval / conversation / model_prefs / model_provider / workdir）全部改为走它。

隔离验证正是靠这两个变量完成的：**同一台机器上，正式版 `~/.brewping` + 8787 与测试包 `/tmp/bp-p0-run` + 18787 并存互不干扰**。

## 8. Agent Dock 等后续能力的边界预留（未实现，只做约束）

本阶段**没有**为未验证的功能改架构（避免提前抽象）。现状与约束记录如下，供 P1 落地：

| 层 | 现状 | P1 需要新增 |
|---|---|---|
| Agent 抽象 | `agent_discovery::CATALOG`（4 个本机 CLI）+ `AgentEntry` + `headless_args()` 函数 | 拆出 `AgentAdapter`（每 CLI 一个 impl，收拢参数/输出解析）；`AgentRegistry` 只登记**本机 CLI** |
| Agent 目标 | 无 | `AgentTarget`（本机 CLI / 桌面应用 / 浏览器 / MCP）——**不要**把后三者塞进 `CATALOG` 或 `CommandRunner` |
| 窗口 | 单窗口 `label="main"`；生命周期单点 `on_window_event` | `AgentDock` 作为独立 window label 共存；置顶/隐藏走 window API |
| 浏览器 / Native Messaging | 无 | `BrowserConnection` / `NativeMessaging` 独立模块（不经过 `command_runner`） |
| 全局快捷键 | 无 | 独立 plugin/模块；**不要**复用托盘菜单事件 |

判据：现有 `CommandRunner` 只服务「本机 CLI 的一次性执行」，任何新形态 Agent 都不应改它的语义。

## 9. P1 实施计划（按依赖排序，不含时间承诺）

1. **PTY 里程碑（阻塞项）**：先 spike `portable-pty`，产出「能否在 Tauri 里稳定拿到 opencode TUI 文本 + 写入」的结论；不可行则明确产品降级文案。
2. **迁移收尾**：正式 bundle id 切回 `com.brewping.desktop`、Developer ID + hardenedRuntime + 公证流水线；`.dmg` 用官方 `create-dmg` 在 CI 干净环境验证（本机 shim 问题不影响 CI）。
3. **macOS 安装通道**：Homebrew 检测与安装、官方脚本执行（固定命令、不拼用户输入）、受控登录 shell 探测 nvm/Node 版本。
4. **托盘与窗口打磨**：macOS 模板图标（单色）、菜单栏溢出提示、关窗/⌘W/⌘Q 三路径实测、Dock 策略开关。
5. **HTTP 契约补齐**：`/api/protocol/state` 投影（若客户端要用）、`/api/message` 流式与 `run` 快照的一致性回归。
6. **UI/UX 对齐**：把 SwiftUI 版里 Tauri 版还没有的入口（Setup 向导步骤、Help/隐私段、Demo 模式等）逐项对照补齐。
7. **真机联调**：用 iPhone + Apple Watch 实测「发现 → 扫码配对 → 下命令 → 审批 → 看回复」，确认 `osType`、时序、token 复用。

## 10. Windows 未受影响（自查）

- `tauri.conf.json` 只保留公共项；Windows 的 `nsis` / `msi` / 安装图标 / 语言选择器 / 产品标识全部原样搬到 `tauri.windows.conf.json`；
- Rust 侧所有平台分支都保留 Windows 原路径（`#[cfg(windows)]` 语义未删改）：nvm 注册表、`CREATE_NO_WINDOW`、盘符枚举、互斥体单实例、`osType=windows`（`pairing_os_type()`）；
- 平台化改造的测试在 Windows 上仍走原断言（`#[cfg(windows)]` 分支保留，新增了对应 macOS 分支）。

> 注意：本分支的 CI 结果需在推送后确认——本阶段**未推送远程**（按要求等待人工审核）。

## 11. 复现步骤

```bash
cd Sources/BrewPingwinDesktop
npm ci && npm run build

cd src-tauri
cargo test --locked          # 352 passed / 0 failed（macOS）
cargo check --locked --all-targets

cd ..
npx tauri build --bundles app    # 产出 BrewPing.app（ad-hoc 签名）

# 隔离运行（不影响正式版）
BREWPING_HOME=/tmp/bp-p0-run BREWPING_PORT=18787 \
  src-tauri/target/release/bundle/macos/BrewPing.app/Contents/MacOS/brewping-desktop
```

验证脚本（本机执行过的完整流程）保存在 `/tmp/bp-p0-verify.sh`：种子 Swift 格式身份/令牌 → 启动 → 打 `/api/status`、`/api/agents`、`/api/folders/roots`、`/api/folders`、`POST /api/agents/opencode/switch`、`/api/conversations`、401 校验 → 二次启动验单实例 → 断言 `device.json`/`pairing.json` 未被改写 → kill 后验端口释放。

## 12. 已知问题清单

| # | 问题 | 影响 | 处置 |
|---|---|---|---|
| 1 | OpenCode 无交互 PTY | 功能回退 | **阻塞**，P1 第 1 项 |
| 2 | 托盘图标在本机菜单栏不可见（系统溢出） | 本机无法用菜单栏操作 | 换环境复测；P1 做溢出提示/模板图标 |
| 3 | 官方 `create-dmg` 打包在本机失败 | `.dmg` 无自定义布局 | 已用 `hdiutil` 兜底；CI 干净环境应正常 |
| 4 | Universal Binary 未验证 | 仅 arm64 | 需装 x86_64 target |
| 5 | `cargo fmt --check` 基线不通过 | CI 未加入 fmt 门禁 | 建议单独一个「全仓 rustfmt」提交，不混进本阶段 |
| 6 | macOS 一键安装未实现 | 用户需自行装 Node/CLI | UI 已明示，P1 第 3 项 |
| 7 | `/api/protocol/state` 缺失 | 当前无客户端消费 | 记录，P1 视需要 |
| 8 | 关窗隐藏/托盘恢复未实机验证 | 可能有 macOS 焦点细节问题 | P1 人工验证 |
| 9 | 本机无 claude / pi | 这两个 Agent 的 macOS 真实运行未验证 | 装好后再跑一次 §4 #5 |

---

# Review 修复附录（2026-12-05，分支 `fix/tauri-macos-p0-review`）

本附录只记录**相对本文正文的变更**，避免正文与现状打架。逐项细节见
`docs/audits/BrewPing-Desktop-自动更新-实施报告.md` 的「Review 修复」章节。

| 审核问题 | 状态 | 关键落点 |
|---|---|---|
| 下载进度把 chunk 当累计量 | ✅ 已修 | `DownloadAccumulator` / `percent_of`（u128、钳位、total=0 不除零）；33 例更新单测 |
| 发布工作流命令注入 | ✅ 已修 | tag 走 `env:`、正则校验、`git ls-remote` 存在性检查、`run:` 块零 `${{ }}`；静态检查脚本接入 CI |
| 手动发布 checkout ref 不一致 | ✅ 已修 | 所有 job `ref: needs.guard.outputs.tag` + `git describe --exact-match` 断言 |
| 新旧发布工作流抢 Release | ✅ 已修 | 桌面端 tag 改为 `desktop-vX.Y.Z`，旧 SwiftUI 保持 `vX.Y.Z`；历史 Release 不动 |
| 正式平台配置未接入 Release | ✅ 已修 | release overlay 恢复 `com.brewping.desktop` + hardenedRuntime；显式 `--config` 双叠加；构建后断言 Bundle ID / 非 adhoc / 资产路径；静态配置校验进 CI |
| 安装失败后 HTTP/mDNS 不恢复 | ✅ 已修 | 新增 `services/lifecycle.rs`（幂等启停）；检查/停服务/安装三段拆分；失败恢复、成功不恢复 |
| 检查失败被当 24h 缓存 | ✅ 已修 | 仅成功落盘；失败走 10 分钟内存退避 |
| `Downloaded` 未受保护 | ✅ 已修 | 纳入 `is_busy`、`check()` 冻结、新增 `reset()` + 「暂不安装」按钮 |

## 对本文章节的修正

- **§2 构建验证**：`cargo fmt --check` 仍为基线不通过（未做全仓格式化）；本轮新增/重写的文件单独 `rustfmt` 通过。
- **§3 运行验证**：服务启停已从 setup 内联代码抽到 `services/lifecycle.rs`，因此「退出释放端口」之外的
  「**停了再起**（同端口、不重复注册 mDNS）」现在也有单测覆盖（TC-LC-02/03/04）。
- **§4 功能表 #10**：macOS 一键安装仍未实现（口径不变）。
- **§9 P1 第 2 项**（正式 bundle id / Developer ID / 公证）：**配置与断言已就绪**（release overlay + 构建后校验），
  但真实签名与公证仍未跑过，仍属未完成。
- **测试数**：Rust 单测 368 → **389**（更新模块 16 → 33，新增生命周期 4）。

## 本轮新增/修改文件（仅列与本附录相关）

- 新增：`services/lifecycle.rs`、`Scripts/check-tauri-release-config.mjs`、`Scripts/check-workflow-injection.mjs`
- 修改：`services/update_service.rs`、`src/lib.rs`、`tauri.release.conf.json`、`tauri.macos.conf.json`（去掉写死的 ad-hoc 身份）、
  `Scripts/check-desktop-version.mjs`、`Scripts/updater-manifest.mjs`、`.github/workflows/{ci,release-desktop,release-mac}.yml`、
  前端 `api/update.ts` / `lib/use-update.ts` / `components/update-banner.tsx` / `i18n/locales.ts` / `App.tsx`

## 仍然成立的风险

1. **OpenCode 交互式 PTY 阻塞项未解决**（本轮明确不做），Tauri macOS 版功能仍不等价于 SwiftUI 版；
2. Windows 真实构建 / 更新器生命周期未验证；
3. 正式签名、公证、更新公钥与 Secrets 均未就绪 → **不具备正式 Release 条件**（配置已就绪，凭据未就绪）。

---

# Review 第二轮修复附录（`fix/tauri-release-win-socket`，基线 `9e4ca2e`）

| 审核项 | 状态 | 落点 |
|---|---|---|
| Manifest 汇总目录结构 | ✅ 已修 | workflow `download-artifact` 加 `pattern: updater-fragment-*` + `merge-multiple: true`；`updater-manifest.mjs` 递归扫描 + 重复片段检测 + 双平台必需 + URL/signature/tag 校验；`--self-test` 覆盖平铺/子目录/缺平台/重复/错 tag 五种场景 |
| Windows socket 独占 | ✅ 代码完成（CI 待跑） | `bind_listener` 平台化：Unix 保留 SO_REUSEADDR；Windows 用原生 `setsockopt(SO_EXCLUSIVEADDRUSE)`（bind 前设置，禁用 SO_REUSEADDR，无 SO_REUSEPORT）；Windows 专属测试 4 例 |
| 恢复端口优先原端口 | ✅ 已修 | `start_server_strict` 只绑首选端口；恢复时 20×250ms 有限重试；确实被占用才回落且 `log::warn` 显式告警；`abort()` 后等待任务真正结束 |
| Stable 更新渠道隔离 | ✅ 配置层完成 | `release-desktop.yml` 显式 `--latest=true --prerelease=false` + 发布后校验 `/releases/latest` 指向 desktop-v* 且含 latest.json；`release-mac.yml` 的 SwiftUI 发布 `make_latest: false`；`Scripts/check-update-channel.mjs` 静态门禁 |
| workflow_dispatch tag 上下文 | ✅ 已修 | guard 用共享纯逻辑 `resolveReleaseTag` 解析（6 例单测含「从分支启动输入更早 tag」），远程取 peeled commit SHA，再 checkout 目标 tag 并断言 `git rev-parse HEAD == SHA`，版本检查基于目标 tag 源码 |
| Windows 安装包验证 | ⚠️ CI 已加、本机未跑 | windows job 加 `cargo check/build --release` + `tauri build --config tauri.windows.conf.json`（不叠加 release，不产签名资产），Job 级 `BREWPING_HOME`/`BREWPING_PORT` 隔离；六个既有 job 全部保留 |

测试：本地 macOS `cargo test` **391 passed / 0 failed**；Manifest 自测 5 场景全过；tag 解析单测 6/6；Windows FFI 函数单独交叉编译到 `x86_64-pc-windows-msvc` 通过（完整 Windows 构建需 Windows runner，本机因 ring 的 Windows SDK 头文件缺失无法完成）。

**没有解决/未验证**：OpenCode 交互式 PTY 仍是迁移阻塞项；Windows 真机与 Windows CI 新步骤尚未运行（本分支按要求不推送）；正式公钥、Secrets、Apple 公证仍缺失，不具备正式 Release 条件。

## 勘误（第三轮）：CI dispatch ≠ Release dispatch

- `.github/workflows/ci.yml` 的 `workflow_dispatch`：**安全**的非发布验证，六个 job、无正式签名、不产出 Release 资产；
- `.github/workflows/release-desktop.yml` 的 `workflow_dispatch`：**真实发布**，会建 Draft、上传正式安装包/签名/latest.json、undraft 并抢占 Latest 指针，不是 dry-run；
- 本分支仅把 push 触发扩展到 `fix/tauri-release-win-socket`，让修复分支自动跑 CI；**没有**运行发布 workflow，也没有创建任何 Release。

## 第三轮补修（同分支）

- `listener_sets_reuse_address` 拆为 `#[cfg(unix)]`；新增 Windows 专用 `getsockopt` 断言（SO_REUSEADDR=false / SO_EXCLUSIVEADDRUSE=true）；
- 新增端口劫持回归：生产 listener 监听 `0.0.0.0:port` 后，原生 socket 主动开 `SO_REUSEADDR` 抢绑必须失败（Windows TC-HS-W01b，Unix  counterparts TC-HS-01b）；
- Windows TIME_WAIT 有界重试 5s → 10s，仍保留"真被占用才回落 + 显式告警"；
- Release SHA 解析支持 annotated（peeled 优先）与 lightweight（直接 SHA），异常输入一律拒绝（13 例 node 测试全过）；
- `ci.yml` push 分支加 `fix/tauri-release-win-socket`，修复分支自动跑完整 CI；
- 文档纠正：`CI` 的 workflow_dispatch 是安全验证入口，`Release desktop (Tauri)` 的 workflow_dispatch 是真实发布（会建 Draft / 上传资产 / 公开 Release），不得再称 dry-run。

Windows 专属测试与安装包构建仍需 Windows runner 实跑；本轮未推送、未发布。
