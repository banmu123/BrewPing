# BrewPing — Tauri Desktop 全链路阻断 Bug 审查与修复报告（2026-12-29）

分支：`fix/tauri-desktop-blockers-20261229`（基于 `fix/runtime-path-cross-platform-20261213` @ `dd8659a`，
其完整包含任务基线 `feature/tauri-macos-product-readiness-20261213` @ `7b343f7` —— 已验证祖先关系）。
本机 `main` 领先 `origin/main` 的 2 个提交是无关的 audit 报告合并，**全程未触碰 main**。

## 0. 审查结论（Phase 0，只读）

任务要求的 A–H 八个区域逐一对照**当前实际代码**（非历史报告）审查：

| 区域 | 结论 |
|---|---|
| A 生命周期 | ✅ `lifecycle.rs` 启停幂等（两道闸门 + 原端口恢复 + 4 组单测）；退出路径统一走 `shutdown_services_async`；更新钩子 pre/suspend/resume 有 `install_failure_restores_services` 等测试。缺口：headless 命令退出时无清理（→ P1-03 一并修复） |
| B Discovery/PATH | ✅ Phase 6A/6A.1 已修复并保持在基线：探测与执行共用 `runtime_path_env()`、退出码校验、错误文本绝不冒充版本、`classify_probe` 明确 Node 缺失诊断。本轮 Finder 实测复验（见 §3） |
| C 命令执行与取消 | 🚨 **Headless 完全无取消能力**：子进程句柄困在 `spawn_blocking` 闭包里，无 commandId→进程注册表，HTTP/Tauri/前端均无取消入口（任务预判属实）→ 本次修复主体 |
| D 审批 | ✅ `decide()` 原子移除 pending（重复批准返回 None）、TTL 300s、终态记录 + `attach_command` 关联权威、单次锁三态快照 |
| E HTTP/配对 | ✅ Bearer 全覆盖（公开路由仅 pair/status）、时间戳 120s 窗口 + nonce 防重放（有界记忆）、来源+全局双层限速；Windows `SO_EXCLUSIVEADDRUSE`（原生 setsockopt = -5）/ Unix `SO_REUSEADDR` 语义正确；HTTP 始终绑 `0.0.0.0`（IP 变化不断监听） |
| F Interactive PTY | ✅ 有界队列（512×4KiB）+ 背压不丢字节、进程组 TERM→KILL、关闭面板≠停止会话（`active_snapshot` 恢复）、终态防迟到事件覆盖、退出 `cancel_all`；Windows 明确 Unsupported 不伪造 |
| G React/IPC | ✅ 9 个事件监听全部在 cleanup unlisten、`use-update.ts` 处理 disposed 竞态、busy 由 `latestCommandId` 单源驱动、草稿按对话隔离；缺口：无停止按钮（→ 本次补齐） |
| H 安装/签名/更新 | ✅ 三层配置合并自检通过；pubkey 为空是维护者事项（脚本显式警告，不假装可用）；签名/公证凭据缺失属既有 BLOCKED（非代码问题） |

其他发现（未修，属 P2/记录项）：
1. **mDNS 广播地址不随网络切换刷新**（QR/配对信息每次获取时重新探测可自愈；直连 `0.0.0.0` 绑定不受影响）——证据真实但影响面小，按「不做无关重构」原则仅记录；
2. `cargo fmt --check` 全仓约 309 处基线遗留差异（改前就存在），本次仅保证**新增/改动代码**零差异。

## A. 问题清单

### P1-03（阻断，本次修复）：Headless 命令无真实取消
- **文件/位置**：`command_runner.rs`（原 spawn 闭包）、`http_server.rs`（原无 cancel 路由）、前端无停止 UI
- **根因**：`execute_agent_command` 的子进程是 `spawn_blocking` 闭包局部变量，执行完即 drop；没有任何 `commandId → pid` 映射，取消接口无从谈起
- **用户影响**：长任务无法停止，只能等其自然结束或杀整个 App；手机端同样无出口
- **修复**（四层全链路）：
  1. 新模块 `services/proc_control.rs`：注册表（`commandId → CancelHandle(pid+标记)`）；Unix 独立进程组 spawn（`process_group(0)`）+ **进程组** TERM→有界等待→KILL（与 PTY supervisor 同语义，含「绝不对自己进程组发信号」安全闸门）；Windows `taskkill /T /F`（不引入 Job Object）；收尾 `finish()` 与 `cancel()` 同锁互斥（无竞态窗口）；排队期取消 `cancelled_before_start` 标记
  2. `command_runner.rs`：spawn 后立即注册（阻塞闭包内同步完成）；「先注册后查标记」闭合启动窗口竞态；取消终态 `failed/reason=cancelled`（绝不写 "Exit code: -1"）、转录留痕、`latestCommandId` 清空、终端 `Stopped`
  3. `http_server.rs`：新端点 `POST /api/message/{id}/cancel`（共享 `cancel_command_flow`：运行中→kill；排队中→直接写终态；working 未注册→标记+有界重试；已终态→409；未知→404）
  4. 前端：新 Tauri command `cancel_headless_command`；composer 发送钮 busy 时变停止钮；i18n 中英各 +2 key
  5. 应用退出：`shutdown_services_async` 增加 `cancel_all_sync()`（同步终止，升级不依赖会随进程死亡的线程）
- **附带内存治理**（C 区域「大量输出造成内存增长」）：stdout/stderr 累积上限 4 MiB（超限截断并在转录带 `[output truncated]` 标记）；终端滚动缓冲上限 2000 行；单行 64 KiB 截断（按字符边界）
- **是否涉 API 契约**：新增端点/新增 Tauri command/新增事件负载不变；老客户端零影响
- **是否涉数据迁移**：否（转录条目照旧）
- **兼容性风险**：终端历史行超 2000 会被丢弃（此前无界）；单命令输出超 4 MiB 被截断（此前无界且会 OOM）

### P1-01：发布配置自检
**已在基线修复**（commit `789a171`）。本次实测验证：`node Scripts/check-tauri-release-config.mjs` → **EXIT=0 PASS**，断言已是 `decorations===true && titleBarStyle==="Overlay" && hiddenTitle===true`（原生红黄绿），Windows/BID 隔离/三层合并断言全在。

### P1-02：Finder 下 PATH 与 Node Runtime
**已在基线修复**（Phase 6A `6509967` + 6A.1 `d9d1c66`）。本轮 Finder/LaunchServices 实测复验：Codex `0.179.0`（与 CLI 一致）、OpenCode `1.18.11`、未安装 agent `installed=false`，错误文本未混入 version。

### P1-04：OpenCode 真实 PTY 闭环
后端能力在基线已完备：12 例 PTY e2e（start/ready/输入/多轮/resize/取消/启动期取消/退出清理/恢复/终态保护/并发隔离/有界输出）+ 7 例 POSIX supervisor 全部通过。本轮以真实 GUI 进程 + 真实 opencode 完成终端之外的 headless 闭环（见 §3）；**TUI 键鼠交互与 WebView reload 恢复 = NOT VERIFIED**（环境无辅助功能权限，如实标注，不冒充）。

## B. 修复记录

修改文件（+673/-21）：

| 文件 | 变更 |
|---|---|
| `services/proc_control.rs`（新，~460 行） | 注册表 + 跨平台进程树终止 + 6 组单测/树杀实测 |
| `services/command_runner.rs` | 独立进程组 spawn、注册/启动窗口检查、取消终态、流累积上限、排队取消跳过 |
| `services/http_server.rs` | `POST /api/message/{id}/cancel`、`cancel_command_flow`、`status_of/conversation_of`、AppState 新字段、3 组端到端取消测试 |
| `services/terminal_state.rs` | 2000 行滚动缓冲 + 64 KiB 单行截断 + 2 组新测试 |
| `services/lifecycle.rs` / `mod.rs` | AppState 构造点补字段 / 模块注册 |
| `lib.rs` | `cancel_headless_command` 命令 + invoke 注册 + 退出时 `cancel_all_sync` |
| 前端 `tauri.ts` / `chat-view.tsx` / `App.tsx` / `locales.ts` | `cancelCommand` API、停止按钮（busy 时替换发送钮）、`onStop` 接线、中英文案 |
| `.github/workflows/ci.yml` | push 分支白名单加入本修复分支 |

## C. 测试证据

| 项 | 结果 |
|---|---|
| `npm ci` | **PASS** |
| `npx tsc --noEmit` | **PASS**（退出码 0） |
| `npm run build` | **PASS**（vite 构建；chunk 大小警告为既有基线） |
| `cargo test --locked --no-fail-fast` | **PASS：438 通过 / 0 失败 / 2 ignored**（lib 419 + PTY e2e 12 + supervisor 7；含本次新增 11 例取消/缓冲测试） |
| `cargo check --locked --all-targets` | **PASS** |
| `cargo fmt --check` | **PARTIAL（基线遗留）**：新增/改动代码零差异；全仓 309 处改前遗留未顺手重排（避免无关重构） |
| `cargo build --release --locked` | **PASS**（1m54s） |
| `npx tauri build --config tauri.macos.conf.json --bundles app` | **PASS**（ad-hoc 签名；公证凭据缺失 = 既有 BLOCKED） |
| `check-desktop-version.mjs` / `check-tauri-release-config.mjs` / `check-update-channel.mjs` / `check-workflow-injection.mjs` / `updater-manifest.mjs --self-test` | **全部 PASS（EXIT=0）** |
| Windows 构建/安装包 | **BLOCKED → CI 实测：Windows job 两次被超时取消（见 §D CI 修复）**——本机非 Windows；macOS job 的同构 Rust 测试全绿 |

### 真实运行验证矩阵（macOS，真实 .app 经 LaunchServices `open -n` 启动，LSEnvironment 隔离 BREWPING_HOME=/tmp/bp-gui-6c、BREWPING_PORT=18898）

| 矩阵项 | 结果 | 证据 |
|---|---|---|
| LaunchServices/Finder 启动 | **PASS** | `open -n` 后 HTTP online，隔离目录生成 device/pairing 数据 |
| Finder 下发现 Codex/OpenCode | **PASS** | codex 0.179.0 / opencode 1.18.11 / 未装 agent=false |
| 无 OpenCode 时其他 Agent 正常 | **PASS（等价证据）** | claude/pi 未安装不影响 opencode/codex 发现与执行 |
| HTTP 服务启动 | **PASS** | `/api/status` online |
| Bonjour 广播 | **NOT VERIFIED** | dns-sd 在本会话沙箱无输出；Phase 6A 有启动日志证据 + lifecycle 单测 |
| 手机配对 | **NOT VERIFIED** | 无真机；配对令牌走测试 home 内部令牌 |
| safe/askAll/auto 审批 | **PASS** | 真实 GUI 进程内：危险命令→pending（recursive_delete）→approve→真实执行（opencode 实际删除隔离目录内目标）→outcome `approved`+commandId |
| Headless 任务发送/输出 | **PASS（真实模型）** | 「请只回复两个字：完成」→ opencode 真实回复「完成」→ completed |
| **Headless 取消（真实进程树）** | **PASS** | 长任务流式中→cancel→run 进程 81825 消失；**用户无关的 4 个 opencode 服务进程完好**（进程组隔离精准）；终态 failed/cancelled + 转录留痕 + latestCommandId=None |
| OpenCode PTY 交互 / WebView reload 恢复 | **NOT VERIFIED** | 本会话无辅助功能权限（osascript -10004）、截屏全黑，无法驱动键鼠/观察 UI；后端有 12 例 e2e 覆盖 |
| Cmd+W 隐藏 / 托盘恢复 / Cmd+Q 退出 | **NOT VERIFIED** | 同上（外部无法合成键鼠/菜单事件）；退出清理逻辑有 `cancel_all_sync` 单测 + PTY e2e_09 |
| 单实例 | **PASS** | 第二次 `open -n` 后进程数保持 1 |
| 异常退出恢复 | **NOT VERIFIED（本轮）** | Phase 5 有历史实测 |
| 更新前暂停/失败恢复 | **PASS（自动化）** | `install_failure_restores_services` 等单测；真实更新流需发布环境（既有 BLOCKED） |
| Intel | **NOT VERIFIED** | 无 Intel 真机；未宣称交叉编译通过 |

「NOT VERIFIED」全部为**环境能力边界**（无辅助功能权限/锁屏/无真机/无 Windows/无签名凭据），已如实标注，绝不冒充。

## D. Git 交付

- 分支：`fix/tauri-desktop-blockers-20261229`（独立 worktree `/Users/banmu/BrewPing-desktop-blockers-20261229`，基于 `dd8659a`）
- 修改前 HEAD：`dd8659a`；提交后见下方 commit 列表
- `git diff --stat`：11 文件，+673/−21（另有新增 proc_control.rs ≈460 行与本报告）
- 推送与 CI：见当日日志/会话总结（推送后于 Actions 确认 macOS/Windows/Swift/iOS/Android/Hygiene 六 job）
- **CI 已知修复项**：任务引用的 Run `49116979408`（Repository Hygiene「Tauri release config resolves correctly」）的失败由 `789a171` 修复且已在 origin；本分支在**最新基线**上该脚本本地实测 PASS。

### CI 实测记录（本分支 push 触发）

**Run `52666029719`（head `0b1991d`）**：

| Job | 结论 |
|---|---|
| Repository Hygiene（含 Tauri release config 自检） | **success** |
| iOS + watchOS | **success** |
| Swift core | **success** |
| Android | **success** |
| macOS desktop (Tauri) · Rust tests + build | **success**（15/15 steps） |
| Windows desktop (Tauri) | **cancelled** —— 「Rust tests」步骤 ~103min 时撞 job 的 120min 上限 |

**Windows 超时根因与修复**（`fix(ci)` 提交）：
- 两次实测证据：run `49129834295`（上轮分支，timeout 60min）Rust tests 59.3min 被砍；本 run（timeout 120min）Rust tests ~103min 再次被砍。Windows runner **无 cargo 缓存**，每次全量冷编译 tauri 全家桶 dev-deps，其后还有 cargo check、release 构建、NSIS/MSI —— 总和超过 120min。
- 修复：windows job 加 `Swatinem/rust-cache@v2`（workspaces=src-tauri，key 含 Cargo.lock/rustc 版本，消除冷编译根因）+ `timeout-minutes: 120→180`（覆盖首次写缓存 run 的极端水位）。macOS job 已稳定全绿（~25min），按「无证据不动」不加缓存。
- 修复后重跑结果见当日会话记录/Actions 页。

## 停止条件核对

未触发 1–6 任一停止条件：无数据迁移风险、未动 iOS/watchOS 协议、未改配对/鉴权模型、签名凭据缺失属既有 BLOCKED（非本次修复引入）、GUI 验证受限处如实标注、Windows 执行链路未动（仅经其取消入口覆盖）。
