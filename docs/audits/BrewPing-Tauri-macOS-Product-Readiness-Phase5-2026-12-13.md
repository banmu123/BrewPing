# BrewPing Tauri macOS 产品就绪（Phase 5）实施报告

日期：2026-12-13　分支：`feature/tauri-macos-product-readiness-20261213`
Worktree：`../BrewPing-tauri-macos-readiness-20261213`（独立，未改动 main / Phase 2-4）

> 证据等级标记：`[代码]` 代码检查 · `[单测]` 单元测试 · `[集成]` 进程级集成测试 ·
> `[CI]` GitHub Actions · `[原生构建]` macOS 本机打包 · `[Finder GUI]` LaunchServices 真实启动 ·
> `[真机]` 真实设备。**未达到的等级不冒充**。

## A. Git 基线与变更范围

- `main` = `ae7ddee`（本地 worktree 另有 2 个未推送提交，本阶段未触碰）
- Phase 4 基线 = `origin/feature/tauri-pty-session-integration-20261213` = `22c08c5`（冻结）
- 新分支从 `22c08c5` 创建，保留完整父提交历史；未 rebase、未合并 main
- 改动集中在 `Sources/BrewPingwinDesktop`（Tauri 桌面端）+ `docs/audits`

## B. PTY 输出资源管理修复

**修复前**（Phase 4）：reader 线程把全部原始字节 append 到 `OutputLog.raw: Vec<u8>`；
`pump()` 每 100ms 调 `harness.log()` → `clone()` 整份历史 Vec。内存随会话时长线性增长，
CPU 随累计输出线性恶化。

**修复后**：
- reader 线程 → **有界** `sync_channel`（512 块 × 4KiB ≈ **2 MiB** 固定上界）；
  队列满时 reader 阻塞（反压到 PTY 内核对端），**不丢字节**（丢字节会破坏 VT 状态）；
- `pump()` 每次 `drain_chunks()` 最多 64 块，处理完即丢，**不再复制历史**；
- `total_bytes` 只做单调计数；`queued_bytes ≤ 2 MiB` 可观测；
- `Drop` 时丢弃接收端 → reader 的 send 失败自行退出，不 join 阻塞注册表锁。

证据：
- `[单测]` TC-HS5-01 连续输出 50k 行（约 3.4MB）：队列始终 ≤ 上界，消费总量 == 累计计数；
- `[单测]` TC-HS5-02 增量 drain 不重复返回旧块；TC-HS5-03 空会话 drain 不阻塞；
- `[集成]` e2e_12 多轮输出后屏幕字节计数单调不回退；
- `[单测]` 400 个 lib 测试 + 12 个 e2e 全绿。

## C. POSIX 进程终止可靠性

**修复前问题**：
1. `terminated` 在首次发信号**之前**置 true → 首次失败后第二次直接谎报 `AlreadyExited`；
2. 存活判定只看 `Child::try_wait()`（PTY leader）→ leader 退出即判 `AlreadyExited`，
   即使同进程组仍有 child/grandchild 存活；
3. 信号失败（EPERM/ESRCH）不区分，ESRCH 被当成 `Failed`。

**修复后**（`process_supervisor.rs`）：
- `terminated` 只在 `Graceful/Forced/AlreadyExited` 后置位；`Failed` 保持可重试；
- 存活判定改为**进程组级**：`leader_alive || kill(-pgid, 0) == 0 || EPERM`；
- 结束后**再次确认整组消失**，仍在 → `Failed`（绝不谎报 Cancelled）；
- SIGTERM/SIGKILL 的 `ESRCH` 视为「组已消失」→ 成功；其他错误 → `Failed`；
- 安全闸门：`pgid <= 1` 或 `pgid == getpgrp()` → `Failed`（绝不对 App 自身进程组发信号）；
- 已知限制保留：主动 `setsid` 脱离进程组的后代不追踪、不误杀，文档与测试同时记录。

证据：
- `[集成]` ps6：leader 已退出（alive 回调恒 false）+ 同组孙进程忽略 SIGTERM →
  实际清理孙进程，返回非 AlreadyExited；真实进程状态用 `kill(pid,0)` 验证；
- `[集成]` ps7：pgid=自身进程组 → 连续两次 `Failed`（证明失败后未标记 terminated）；
- `[集成]` ps1/ps3/ps5：忽略 SIGTERM 强杀、幂等、PGID 复用防护；
- `[集成]` ps4：无关进程组不被误杀；
- 7/7 POSIX 测试通过。

## D. Interactive Terminal 会话恢复

**产品语义**：关闭面板 ≠ 停止会话。

- 后端新增 `SessionRegistry::active_snapshot()`（最近启动且非终态）；
- 新增 IPC `get_active_interactive_session`（返回 `Option<SessionSnapshot>`）；
- 前端组件：
  - **挂载即订阅**全部事件（按 `sessionIdRef` 严格过滤），不再等 `startInteractive` 返回后才注册；
  - 挂载时先查活动会话：有则恢复 `sessionId / screen / ready / status`，**不重复启动 OpenCode**；
  - `start` 之后立刻 `getInteractiveStatus` 取权威快照，补齐可能错过的早期事件；
  - 终态锁：终态后忽略迟到事件；`inProgress` 视为「正在停止」而非成功。
- 已结束会话不会被恢复成 Running；`reap_finished` 及时清理。

证据：
- `[集成]` e2e_10：运行中会话可恢复同一 sessionId + 非空屏幕；再次查询仍在（关闭面板语义）；
- `[集成]` e2e_11：取消后 `active_snapshot()` 为 None（不会把死会话显示成运行中）；
- `[代码]` 前端 WebView reload 走同一 mount 查询路径（无单独 reload 测试，见 N）。

## E. GUI / Tauri 真实验收（补充实测，2026-12-13 晚）

- `[原生构建]` `.app` 构建成功（27MB，Bundle ID `com.brewping.desktop.p0test`，最低 13.0）；
- 🚨 发现并修复 Phase 4 的阻断：`Cargo.toml` 因新增测试用 `[[bin]] pty-mock-tui`
  未设 `default-run`，`tauri build` 直接报 *failed to find main binary* —— **Phase 4 HEAD 打不出 .app**；
- `[Finder GUI]` 通过 LaunchServices（`open -n`）真实启动，窗口 900×670 上屏，渲染欢迎页；
- `[Finder GUI]` **原生交通灯（2026-12-13 晚追加）**：窗口从 `decorations:false` 自绘按钮
  改为 `decorations:true + titleBarStyle:"Overlay" + hiddenTitle:true`：红黄绿由 macOS 绘制在
  左上角，去掉右侧三个自绘按钮与重复品牌文字；实测激活态为彩色、非激活态为灰色（系统行为）；
- `[Finder GUI]` **Cmd+W**：窗口消失（`onscreen=false`），进程仍存活、18894 仍 200；
  托盘「显示主窗口」可恢复（AX 触发）；
- `[Finder GUI]` **Cmd+Q**：进程归 0、端口关闭；
- `[Finder GUI]` 单实例：第二次 `open -n` 后进程数仍为 1；
- `[Finder GUI]` HTTP 18891 `/api/status` 返回 online；mDNS 启动日志存在；
- `[Finder GUI]` 数据隔离：`BREWPING_HOME=/tmp/bp-p5-home` 生成 `device.json / pairing.json / instance.sock`；
- ⚠️ 一次启动因 `launchctl setenv` 权限被拒而落回真实 `~/.brewping`：**只读未写**
  （已核对最近 2 小时无文件修改），随即停止；后续改用 Info.plist `LSEnvironment` 注入测试环境。
- `[Finder GUI]` **托盘 Quit 实测通过**：用辅助功能 API 按托盘菜单「退出」→ 进程数归 0、
  18893 端口关闭；再次启动后 `/api/status` online，`device.json` 的 deviceId 前后一致
  （`bp_mac_cada595b`），说明退出清理与数据兼容成立；
- `[Finder GUI]` 交互终端面板可打开：真实窗口截图确认标题「OpenCode 交互终端（实验）」、
  状态「会话未启动」、新文案「点「发送」写入终端并回车（等同在 OpenCode 中提交给模型）」、
  「启动交互会话」按钮（说明 Phase 5 的输入语义/恢复提示已进入真实 UI）；
- ❌ **未验证**：面板内「启动交互会话」点击。尝试用 CGEvent（HID tap 与 postToPid）
  注入点击，`WKWebView` 未响应（关闭面板按钮同样无效），因此真实 OpenCode TUI 仅由
  `[集成]` mock 覆盖，**没有** GUI 内启动/输入/停止的真实点击证据；
- 窗口控制（Cmd+W / 托盘恢复 / Cmd+Q）已按上条实测通过；**未验证**：鼠标点窗口红绿灯、
  窗口多次隐藏/恢复的极端序列、最大化/还原动画。

## F. macOS 生命周期

- HTTP/mDNS/托盘/单实例：`[Finder GUI]` 启动路径已验证（单实例、端口、广播）；
- 退出清理（停 PTY/HTTP/mDNS、清后台任务、释放端口）：`[代码]` + `[集成]`
  （`cancel_all` e2e_09），**未**在 GUI 中通过真实 Quit 触发验证；
- 更新前停服务/失败恢复：`[代码]` + `[单测]`（上一阶段 TC-UP-29..33），未在 GUI 更新中验证。

## G. Finder 环境与 Agent 发现

- `[代码]` Agent 发现沿用既有实现；本阶段未改 PATH/NVM 处理；
- `[集成]` 交互式 PTY 用后端注入的 mock 二进制完成闭环（用户不能指定路径）；
- `[Finder GUI]` **真实 Finder 环境实测（重要发现）**：通过 LaunchServices 启动后
  用 `/api/agents` 检查（隔离 home，Bearer 令牌来自测试 `pairing.json`）：
  - OpenCode：`installed=true, version=1.18.11`（GUI 环境能发现）；
  - **Codex CLI：`installed=true`，但 `version="env: node: No such file or directory"`**
    —— 二进制 shim 找到了，但 GUI 进程 PATH 里没有 node，版本探测失败；
  - Claude Code / pi：未安装（符合本机实际）。
  这正是 spec 警告的「Finder 启动不继承终端 PATH/NVM」问题：**当前版本会把探测错误
  文本当成 version 显示**，虽然不会虚报成功，但也没有给出可操作的安装引导。
  本轮**未修复**（属于 env_setup 的独立改动），记录为 Phase 6 待办。

## H. Apple Silicon / Intel

- `[原生构建]` aarch64：`.app` 构建成功；
- `[原生构建]` x86_64：`cargo build --release --target x86_64-apple-darwin` 成功，
  `tauri build --target x86_64-apple-darwin` 产出 Intel `.app`（Mach-O x86_64）；
- `[Finder GUI]` Intel 包在 Apple Silicon + Rosetta 下启动成功，HTTP 18892 online；
- ❌ 未验证：**真实 Intel 硬件**；Intel 原生 Agent CLI 发现 / PTY / 窗口生命周期；
- 结论：**两条架构都能构建**，但当前 Release manifest 仍只有 `darwin-aarch64` →
  不能给 Intel 用户分发；建议采用「双 DMG + manifest 双平台」方案（见 O），需签名后实施。

## I. DMG 与安装体验

- ❌ 本阶段未产出 DMG（仅 `.app`）。原因：本机 `create-dmg` 受 PATH 上的 grep shim 干扰，
  需 `hdiutil` 兜底；正式 DMG 还依赖 Developer ID 签名。
- ❌ 未验证：拖入 Applications、卸载重装、用户数据保留。

## J. 签名、公证与 Gatekeeper

- `[原生构建]` 当前产物：`Signature=adhoc`、`TeamIdentifier=not set`、`spctl` **rejected**；
- 公证被跳过（无 `APPLE_*` 凭据）；
- ❌ **正式签名 / 公证 / Staple / Gatekeeper 通过：BLOCKED**（缺 Developer ID 证书与 ASC 凭据）。
  ad-hoc 不等于正式签名。

## K. 自动更新

- `plugins.updater.pubkey` 仍为空 → 客户端始终 `unsupported`（不会假装可用）；
- 未生成/未轮换正式密钥，未配置 Secrets；
- ❌ **自动更新链路：BLOCKED**。

## L. iPhone / Watch 联调

- ❌ 未进行真实设备联调（无设备）。HTTP API 契约与上一阶段一致（本阶段未改鉴权/配对路径）。

## M. CI

- 本阶段改动已通过：`cargo test --locked`（400 lib + 12 e2e + 7 posix）、
  `cargo check --all-targets`、`cargo build --release`、`npm ci / tsc / vite build`；
- `[CI]` CI #178（c01b403）结果：Swift core ✅、iOS+watchOS ✅、Android ✅、
  Repository hygiene ✅、**macOS desktop (Tauri) ✅**；Windows job 查询时仍在运行。
  本轮改动在 CI 的 macOS Tauri job 上真实编译并通过测试（不是只在本机）。
- Windows：交互式 PTY 仍返回 `UnsupportedPlatform` + headless，符合本阶段边界。

## N. 未验证事项（明确清单）

1. GUI 交互：Cmd+Q、托盘 Quit、关闭窗口隐藏、托盘恢复、关闭/重开终端面板的真实点击；
2. WebView reload 后的恢复（只有代码路径，没有真实 reload 测试）；
3. 真实 OpenCode 多轮交互（本阶段只用 mock 验证；未发送任何真实模型任务）；
4. 真实 Finder 环境下的 Agent 发现（PATH/NVM）；
5. 真实 Intel 硬件；
6. DMG 安装体验、卸载重装、数据保留；
7. 正式签名/公证/Gatekeeper；
8. 自动更新（pubkey/Secrets）；
9. iPhone/Watch 真机对联；
10. GUI 内启动/停止交互会话（WKWebView 不响应合成点击）；
11. Finder 环境下 Codex 的 node PATH 问题（实测 `env: node: No such file...`，未修复）。

## O. 下一阶段建议

1. 先配 Developer ID + 公证凭据，产出签名 DMG，跑 `spctl`/`stapler` 验证；
2. 采用「双 DMG（aarch64 + x86_64）+ manifest 双平台」策略，Intel 用户不再拿到 arm64 包；
3. 用真实 GUI 操作补 E/F 的交互验收（需要 Automation 权限或人工点击）；
4. 真实 OpenCode 安全 TUI 启动验证（不自动发送模型任务）；
5. 更新公钥与 Secrets 后，再验证更新链路（当前 BLOCKED）。

## 验收结论

| # | 条件 | 状态 |
|---|---|---|
| 1 | PTY 不再无界累积 | ✅ `[单测]` 有界 2MiB + 增量 drain |
| 2 | Stop 不错误报告成功 | ✅ `[集成]` 失败可重试、组残留判 Failed |
| 3 | 进程组终止有真实 leader/descendant 验证 | ✅ `[集成]` ps6/ps7 |
| 4 | Session 可恢复、无不可管理后台 PTY | ✅ `[集成]` e2e_10/11 |
| 5 | OpenCode GUI 稳定启动并显示 TUI | ❌ 面板可打开，但「启动会话」点击无法注入（WKWebView 忽略合成事件），TUI 仅 `[集成]` mock |
| 6 | 输入与 Ready 状态一致 | ✅ `[代码]` 仅 Ready 可发送；UI 文案已修正；无 GUI 发送实测 |
| 7 | Resize 与终端尺寸同步 | ✅ `[代码]` 按容器+字体测量；无 GUI 验证 |
| 8 | 托盘/窗口/退出可靠 | ✅ `[Finder GUI]` Cmd+W 隐藏且服务存活、托盘恢复、Cmd+Q/托盘退出均实测 |
| 9 | HTTP/Bonjour 启动与恢复 | ✅ `[Finder GUI]` 启动；恢复见上一阶段单测 |
| 10 | 旧用户数据兼容 | ✅ `[代码]`（未改身份/配对路径）；未用真实旧数据实测 |
| 11 | Apple Silicon 原生构建 | ✅ `[原生构建]` |
| 12 | Intel 证据或明确边界 | ⚠️ 交叉构建 + Rosetta 运行；无真实 Intel 硬件 |
| 13 | 正式安装包签名/公证 | ❌ BLOCKED（无凭据） |
| 14 | headless/Windows 不回归 | ✅ 单测/构建；Windows CI 待跑 |
| 15 | iOS/Watch API 契约不破坏 | ✅ 未改契约；未真机联调 |

**总体：NO-GO（相对"可替代 SwiftUI 正式版"的目标）**。
代码级阻断（PTY 内存、终止语义、会话恢复）已修复且有测试；但 GUI 交互验收、
真实 OpenCode TUI、Intel 真机、签名/公证/更新均未完成，不能宣称产品就绪。
