# BrewPing Tauri PTY 适配层最小产品集成报告（Phase 4）

> 阶段：Phase 4 — 把 Phase 2/3 已验证的 PTY Session Controller 能力，以独立适配层接入 Tauri 产品，
> 先完成 **Mock Agent 完整闭环**。不进行真实模型多轮任务，不删除 headless，不替换整个 CommandRunner。
> 基线：Phase 3 提交 `2b86fad`（父 `4b7039d`）；原始 Tauri checkpoint `9f0452a`。
> 性质：产品代码**仅在本独立分支**修改；实验 Spike 保留、不删除、不覆盖。

## A. Git 基线与工作区隔离

| 项 | 实况 |
|---|---|
| main | `/Users/banmu/BrewPing` @ `73f274f`，全程未切换、未修改；3 个未跟踪项（`.workbuddy/memory/2026-12-07.md`、`2026-12-13.md`、`docs/marketing/`）未触碰 |
| Phase 2 worktree | `/Users/banmu/BrewPing-pty-spike-20261213` @ `4b7039d`，未改 |
| Phase 3 worktree | `/Users/banmu/BrewPing-pty-controller-20261213` @ `2b86fad`，未改 |
| 集成分支 | `feature/tauri-pty-session-integration-20261213`，worktree `/Users/banmu/BrewPing-pty-integration-20261213`，基于 `2b86fad` |
| 祖先核实 | `2b86fad` 父 = `4b7039d`；`git merge-base --is-ancestor 9f0452a 2b86fad` = 0（成立）；与任务记录一致，无差异 |
| 隔离保证 | 新增/修改只在集成 worktree；`git diff -- ios/ Sources/App/ Android/` 为空；设备/配对/路径数据文件零改动 |

## B. Spike 与产品适配层映射

| Spike 能力 | 产品目标模块 | 是否需要调整 |
|---|---|---|
| `TerminalScreen`（vt100 快照） | `services/interactive_session/terminal_screen.rs` | ✅ 加 serde（面向前端）、raw_bytes 饱和加；逻辑原样 |
| `ReadyDetector`（纯函数） | `services/interactive_session/ready_detector.rs` | ✅ **改为可注入 `ReadyPolicy`**：OpenCode 语义移出通用层，通用层只做退出优先 + 策略 + Starting/Unknown |
| `PtySessionController` | `services/interactive_session/controller.rs` | ✅ 产品化：session_id、面向前端 SessionSnapshot、终态锁、错误脱敏；pump 由 Registry 后台任务驱动（Spike 是调用方泵） |
| `ProcessTreeTerminator` | `services/interactive_session/process_supervisor.rs` | ✅ 重构为"持有 pgid + 存活回调"的 supervisor（不持有 Child，避免与 harness 重复 wait）；Windows 占位 Failed |
| `SessionEvent` | `services/interactive_session/events.rs` | ✅ 加背压合并（coalesce）+ Tauri 事件映射；原始字节不逐块推前端 |
| （Spike 无） | `services/interactive_session/session_registry.rs` | 🆕 新增：多会话、唯一 ID、终态拒绝输入、取消幂等、查询 |
| （Spike 无） | `services/interactive_session/opencode_adapter.rs` | 🆕 新增：OpenCode 专属就绪策略 + 安全启动命令构建（后端权威路径） |
| （Spike PtyHarness） | `services/interactive_session/harness.rs` | ✅ 产品化：child 包 Mutex 支持共享存活查询；`alive_checker()` 用 try_wait（含 reap） |

**未移植**：Spike 里的 `events: Vec<SessionEvent>` 累积日志（产品用事件流替代，避免无界增长）；Spike 的测试专用 probe（产品用 e2e 集成测试）。

## C. Session Registry 设计

- `SessionRegistry` 持有 `Mutex<HashMap<String, PtySessionController>>`，所有会话串行访问，**不共享终端解析状态**。
- 会话 ID 由后端 `uuid::Uuid::v4()` 生成（`ipty_<hex>`）；前端不能指定。
- `start_opencode` / `write_input` / `resize` / `cancel` / `status` / `pump_all` / `cancel_all` / `reap_finished`。
- 终态会话拒绝普通输入（返回明确错误）；取消幂等（`cancel` 二次调用 `AlreadyExited`）。
- `reap_finished` 清理已终止且 reader 结束的会话，释放资源。
- 应用退出（`shutdown_services_async`）调用 `cancel_all`，取消全部交互会话。

## D. Tauri IPC

| 命令 | 参数 | 安全约束 |
|---|---|---|
| `start_opencode_interactive` | 仅 `rows`/`cols`（可选，范围钳制） | 实验开关 `BREWPING_INTERACTIVE_PTY_EXPERIMENTAL=1` 默认关闭；可执行文件从 `agent_discovery` 的 opencode 条目取，前端零输入 |
| `write_opencode_input` | `sessionId` + 结构化 `InteractiveInputDto`（tag 枚举） | 不接受任意字节/控制序列；终态拒绝 |
| `resize_opencode_terminal` | `sessionId`/`rows`/`cols` | rows 10–100、cols 20–300 校验 |
| `cancel_opencode_interactive` | `sessionId` | 幂等；返回真实 `TerminateOutcome` |
| `get_interactive_session_status` | `sessionId` | 只读快照 |

**不暴露任意命令执行 IPC**；未新增 `shell:allow-execute`（capabilities 仅原有 `shell:allow-open`）。启动命令由 `opencode_adapter::build_interactive_launch` 用 `CommandBuilder::new(后端解析的绝对路径)` 构建，不经 shell、不拼接字符串。Mock 模式仅由后端环境变量 `BREWPING_PTY_MOCK_BINARY` 开启（前端无法设置）。

## E. Event 桥接与背压

- `events.rs` 的 `to_tauri_event` 把 SessionEvent 映射为 `interactive-session://session-*` 事件（namespace 避免与现有 `terminal-updated` 冲突）。
- `coalesce` 背压：一个 pump 批次的多个 `ScreenUpdated` 只保留**最新一个**（合并过时快照）；终态/取消事件不合并、不丢弃；终态批次丢弃过时屏幕。
- **原始 PTY 字节不逐块推 WebView**——只推 vt100 解析后的屏幕快照，避免无界事件洪流。
- 原始输出保留策略：仅 `TerminalScreen.raw_bytes` 计数（不持久化原文），无无限缓冲。
- 桥接任务：`tauri::async_runtime::spawn` 周期 100ms，pump 放 `spawn_blocking`（PTY reader 已在独立线程，不阻塞 async runtime）。
- 终态一致性：前端与后端都做终态锁——后端 `pump()` 对 Cancelled/Exited/Failed 不再产出事件；前端 `TERMINAL_PHASES` 锁忽略迟到事件。

## F. 前端交互

- 新增 `components/interactive-terminal.tsx` 独立浮层面板；App.tsx 仅加 1 个按钮 + 1 处条件渲染（最小改动，不破坏现有对话/终端 UI）。
- 屏幕用 `<pre>` **文本节点**渲染，无 `dangerouslySetInnerHTML`；交互模式与普通 headless 输出明确分离。
- 展示：启动中 / 就绪 / 忙碌 / 取消中 / 取消成功 / 取消失败 / 进程异常退出 / 会话失败；命令输入 + 写入；Stop 按钮；resize（`ResizeObserver` + 范围钳制）；自动贴底滚动。
- 中英文案内置且键集合一致（组件自带 zh/en 表，跟随 `useI18n().locale`）。
- 事件订阅按 `sessionId` 过滤（不能操纵其它会话）。

## G. Stop 到 cancel_session 的完整调用链

```
用户点 Stop
  → handleStop()（前端，终态/取消中禁用，防重复）
  → cancel_opencode_interactive IPC（sessionId）
  → SessionRegistry::cancel(sessionId)（幂等）
  → PtySessionController::cancel()
  → ProcessSupervisor::terminate()
  → SIGTERM 进程组 → 等 graceful_wait → 超时 SIGKILL 进程组 → reap
  → TerminateOutcome（Graceful/Forced/AlreadyExited/Failed/UnsupportedPlatform）
  → 前端据 outcome 显示"已停止 / 停止失败"（不提前显示成功）
```

- `TerminalInput::CtrlC` 仅写 PTY（终端输入），**不是**任务取消；未把它当唯一取消机制。
- 不清空终端文本伪造停止；不在取消未完成时显示已取消；终态后拒绝继续输入。
- 既有 headless 执行（其它 Agent / `opencode run`）的 Stop 语义未改。

## H. POSIX 进程管理补充测试

`tests/process_supervisor_posix.rs`（5/5 通过）：
- ps1 忽略 SIGTERM → 超时 SIGKILL 进程组 → 回收、无残留；
- ps2 leader 先退出 → AlreadyExited，不向无效 pgid 发信号；
- ps3 重复终止幂等；
- ps4 **已知限制**：主动 setsid 脱离原进程组的后代不在清理范围，验证"不误杀无关进程组 B"；
- ps5 PGID/PID 重用防护：终止后再调用返回 AlreadyExited，不向可能复用的 pgid 发信号。

诊断发现（已固化进测试）：存活判定必须用 `try_wait()`（含 reap），`kill(pid,0)` 对僵尸误判存活。产品 `harness::alive_checker()` 用 `try_wait()`，正确。**不依赖内核 SIGHUP 副作用**。

## I. Mock Agent 端到端结果

`tests/interactive_session_e2e.rs`（9/9 通过）——调用**真实 Tauri 后端逻辑**（SessionRegistry + Controller + OpenCode Adapter + portable-pty + 真实 mock 进程），非 React mock。覆盖任务第九阶段 20 项中的可测项：

| 场景 | 用例 | 结果 |
|---|---|---|
| 启动 Mock Agent + 识别 ReadyForInput | e2e_01 | ✅ |
| 多次输入 / 多轮输出（重绘覆盖历史，按轮次推进验证） | e2e_02 | ✅ |
| 终端 resize（24×80 / 60×160 同步屏幕） | e2e_03 | ✅ |
| 终态拒绝输入 / 用户 Stop | e2e_04 | ✅ |
| 连续 Stop 幂等 | e2e_05 | ✅ |
| 启动时取消 | e2e_06 | ✅ |
| 多 Session 并发 + 隔离（不串扰） | e2e_07 | ✅ |
| 终态不被迟到事件覆盖 | e2e_08 | ✅ |
| 退出取消全部会话 | e2e_09 | ✅ |

**未在此环境实测**（真实 GUI/WebView 相关）：前端关闭窗口 / 重新打开、WebView 重载后状态恢复、reader 异常退出时前端表现、Stop 按钮真实点击——这些依赖 Tauri GUI runner，本阶段以 IPC 层 + 事件映射单测覆盖其后端逻辑，GUI 行为标**未验证**。

## J. 其他 Agent 兼容性

`command_runner.rs`、`http_server.rs` 零改动；`headless_args` 的 claude-code / codex / pi / opencode(`run`) 参数原样（git diff 确认）。headless 路径保持工作；`cargo test --locked` 原有 397 例全绿无回归。**实现未修改，影响未引入**——不宣称这些 Agent 做了新的真实运行测试。

## K. Windows 未完成能力

- `SessionRegistry::start_opencode` 在 `#[cfg(windows)]` 明确返回 `Unsupported`（交互式默认 headless）。
- `ProcessSupervisor::new_unsupported` 在 Windows 终止返回 `UnsupportedPlatform`/`Failed`，**不伪造取消成功**。
- Job Object 设计（未实现）：`CreateJobObject` + `AssignProcessToJobObject`（子进程产生后代前完成）+ `KILL_ON_JOB_CLOSE` + `TerminateJobObject` + 句柄释放 + 已存在 Job 处理。
- 证据等级：A 文档 ✅ / B 静态 ✅ / C 交叉编译 ❌ 本机 `ring` crate 的 C 代码编译失败（`assert.h` 缺失——缺 Windows SDK headers，产品既有 rustls 依赖导致，非本轮代码）/ D 原生运行 ❌ **未验证**。Windows 交互能力**未标记完成**。

## L. 安全和数据保护

- capabilities 未扩大（`shell:allow-open` 原有；无 `shell:allow-execute`）。
- 新增代码只读 `BREWPING_PTY_MOCK_BINARY`（测试路径，非密钥）；无 API Key/token/password 读取或打印；`sanitize_error` 只输出固定前缀 + 错误类别。
- 不把 PTY 原始输出无限持久化（只计数）；不上传输入到服务器；保持本地优先。
- 配对数据 / device / 路径格式 / iOS/watchOS 协议零改动（git diff 确认）。
- 测试使用独立进程与 mock 二进制，未用正式用户目录；`~/.brewping` 未写入。

## M. CI 与构建结果

| 检查 | 结果 |
|---|---|
| `cargo test --locked` | ✅ 397 passed / 0 failed / 1 ignored（基线 ignore） |
| e2e 集成测试 | ✅ 9 passed |
| POSIX 补充测试 | ✅ 5 passed |
| `cargo check --locked --all-targets` | ✅ 通过 |
| 新增文件 `rustfmt --check` | ✅ clean（仅本轮新增文件，未全仓格式化） |
| `npm ci` | ✅ |
| `npm run build`（含 tsc） | ✅ tsc 0 error；vite 产物正常 |
| Windows 交叉编译 | ❌ 环境限制（ring/assert.h，缺 Windows SDK），非本轮代码 |
| macOS Tauri 测试构建 | ⚠️ 未做完整 `tauri build`（前端已构建、后端已 check/test；GUI runner 未启动） |
| 独立 BREWPING_HOME/PORT | 本阶段无网络服务改动，未额外验证（沿用 Phase 1/2 隔离证据） |

## N. 尚未解决的风险

1. **真实 OpenCode 多轮模型执行未测**（本阶段按约束不触发模型调用）；GO 仅代表 Mock 闭环。
2. **GUI/WebView 行为未实测**：关闭窗口、重载恢复、Stop 真实点击、reader 异常前端表现（依赖 GUI runner）。
3. Windows Job Object 未实现、交叉编译因环境受限未完成。
4. 脱离进程组的后代不追踪（已知限制，不误杀无关进程，但不保证清理所有逃逸后代）。
5. 交互式功能仅实验开关开启时可用，尚未决定产品侧如何暴露开关（设置页/隐藏入口）。
6. macOS Tauri 完整打包与真机（iPhone/Watch）联调未在本阶段做。

## O. 下一阶段建议

在独立分支做 **真实 OpenCode 安全多轮验证**（明确授权 + 独立环境 + 不消耗用户额度），同时把 GUI runner 下的 Stop/重载/关闭窗口行为纳入真实验收；Windows 侧等原生 runner 到位后实现 Job Object 并做 D 级验证。在此之前，交互式通道保持默认关闭 + headless 回退，不替换 CommandRunner、不并入 main。

---

## 验收闸门逐条结论

1. headless 路径保持工作 ✅（397 例回归通过）
2. OpenCode Interactive 默认关闭 ✅（实验开关 + Windows Unsupported）
3. Tauri 能启动真实 PTY 子进程 ✅（e2e_01 真实 portable-pty + mock）
4. Mock TUI 进入 ReadyForInput ✅（e2e_01）
5. 屏幕状态推送前端 ✅（events 映射 + coalesce 单测；GUI 渲染未实测）
6. 输入写入对应 PTY ✅（e2e_02/e2e_07）
7. Stop 真正停止会话 ✅（e2e_04/05 + POSIX ps1）
8. 取消结果与实际进程一致 ✅（TerminateOutcome 由 supervisor 实际结果决定）
9. Reader/Writer 资源释放 ✅（reap_finished + 退出 cancel_all）
10. 不出现重复终态 ✅（e2e_08 + 终态锁）
11. 不产生无界输出缓冲 ✅（只推屏幕快照 + raw_bytes 计数）
12. 其他三个 Agent 路径不变 ✅（git diff 零改动）
13. Windows 默认 headless ✅（cfg(windows) Unsupported）
14. 正式用户数据未受影响 ✅（git diff + 隔离测试）
15. 产品代码仅在独立分支修改 ✅（三工作区未动）

**GO 含义**：本阶段已获得 Mock Agent → Tauri 后端的完整可测闭环（9 e2e + 5 POSIX 全绿）。**不宣称真实 OpenCode 多轮交互已通过**；GUI 与 Windows 仍有明确未验证项。
