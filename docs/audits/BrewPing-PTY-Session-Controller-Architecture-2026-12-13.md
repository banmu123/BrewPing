# BrewPing PTY Session Controller 架构与 Mock 行为验证报告

> 阶段：Phase 3 — 在 Phase 2 `CONDITIONAL GO` 基础上，设计 PTY Session Controller，
> 用确定性 Mock 测试固定「就绪检测」与「取消语义」关键行为。
> 性质：**独立 Spike**，未接入正式 CommandRunner、未改产品代码。
> 基线：Phase 2 提交 `4b7039d`；原始迁移基线 `9f0452a`。

## A. Git 基线与隔离情况

| 项 | 实况 |
|---|---|
| 主工作区 | `/Users/banmu/BrewPing` @ `main` `73f274f…`，全程未切换、未修改；3 个未跟踪项（`.workbuddy/memory/2026-12-07.md`、`2026-12-13.md`、`docs/marketing/`）未触碰 |
| Phase 2 worktree | `/Users/banmu/BrewPing-pty-spike-20261213` @ `4b7039d`，全程未改动 |
| 本阶段 worktree | `/Users/banmu/BrewPing-pty-controller-20261213`，分支 `spike/pty-session-controller-20261213`，基于 `4b7039d` |
| 前提核对 | 新分支/新目录创建前均不存在；`merge-base` 关系确认 `4b7039d` 含 Phase 2 全部历史 |
| 隔离保证 | 所有新增代码/测试/report/fixture 只在本 worktree；`git diff --name-only -- Sources/ .github/` 为空（产品代码零改动） |

## B. Session Controller 架构

### 组件（全部在 `spikes/portable-pty/src/`）

| 组件 | 文件 | 职责 |
|---|---|---|
| `PtySessionController` | `controller.rs` | 统一会话生命周期：start / 泵输出 / 输入 / 取消 / resize / 退出；单点维护状态与事件 |
| `TerminalScreen` | `terminal_screen.rs` | 封装 vt100::Parser，增量消费原始字节，**产出 ScreenSnapshot**（业务层唯一输入） |
| `ReadyDetector` | `ready_detector.rs` | 仅依据 ScreenSnapshot + 进程事实判定就绪状态；不接触原始字节 |
| ProcessSupervisor（平台抽象） | `platform/mod.rs` + `unix.rs` + `windows.rs` | 子进程生命周期、进程树终止、优雅/强制、超时、退出回收 |
| `ScreenSnapshot` | `terminal_screen.rs` | 当前屏幕文本 + 光标 + alternate_screen / bracketed_paste / hide_cursor / mouse 模式 + 原始字节计数（仅诊断） |

### 事件模型 `SessionEvent`

`Started` / `OutputReceived{bytes}` / `ScreenUpdated{ready}` / `ReadyForInput` / `Busy` / `Cancelling` / `Cancelled{outcome}` / `Exited{code}` / `Failed{reason}`。

按实验结论做的调整：
- 增加 `OutputReceived{bytes}`：Phase 2 显示流式增量是核心，需要独立事件（原任务列表未列，但实测需要）。
- `Cancelled` 携带 `TerminateOutcome`（Graceful/Forced/AlreadyExited/Failed），使取消路径可审计。
- 未引入 `Unknown` 事件：`Unknown` 是 ReadyDetector 的内部状态，通过 `ScreenUpdated{ready:Unknown}` 表达，避免事件爆炸（任务提醒"不提前设计大量无用途抽象"）。

### 关键设计决策

1. **业务层不看原始字节**：Phase 2 已证明原始流中的 `Ask anything` 会被清屏/重绘覆盖；`TerminalScreen` 是唯一的字节入口，`ReadyDetector` 只收 `ScreenSnapshot`。
2. **两条取消路径严格分离**：
   - `send_input(TerminalInput::CtrlC)` → 编码 `0x03` 写入 PTY（终端输入；OpenTUI 输入框态可能只清空输入框，Phase 2 oc2 已观察）。
   - `cancel_session()` → ProcessSupervisor 终止进程树（真正的任务取消）。
   两者状态转换不同、事件不同、计数独立（c02 测试实证）。
3. **进程组 id 用权威值**：controller 用 portable-pty `MasterPty::process_group_leader()`（tcgetpgrp）取真实 pgid，不硬编码 `pgid==pid`；pt1 实测普通 spawn 的 pgid≠pid，证明这个谨慎是必要的。
4. **状态终态唯一**：`SessionStatus` 单例收敛（Running/Cancelling/Cancelled/Exited/Failed），重复取消/退出竞态不产生第二个终态事件。
5. **短超时可注入**：`TerminateConfig{graceful_wait, forced_wait, poll_interval}` 全部毫秒级，测试不依赖长 sleep。

## C. 就绪检测状态机

`ReadyDetector::evaluate(ScreenSnapshot, ProcessFacts) -> ReadyState`，纯函数、无内部状态。

| 状态 | 判定规则 |
|---|---|
| `Exited` | 进程已退出（**优先**，避免残留屏幕误判 Ready） |
| `Busy` | 屏幕含忙碌特征（thinking/working/generating/esc to interrupt…）；**优先于就绪标记**（重绘瞬间保守） |
| `ReadyForInput` | 当前屏幕含 `Ask anything`（兼容真实 TUI 的 `Ask anything…` 省略号） |
| `Unknown` | bracketed paste 开启、光标非零、屏幕有内容但无就绪标记（用户输入中/未知业务态） |
| `Starting` | 空屏幕（尚未渲染） |
| `Failed` | 由上层显式注入（spawn/读取错误），非屏幕可判定 |

**修复 Phase 2 缺陷**：旧 Swift 与 Phase 2 原始流做法都是"历史输出子串搜索"，会被已清除的 `Ask anything` 误触发。本检测器只看当前屏幕：s03（清除后 Busy）、s04（原始流有标记但屏幕无 → 不 Ready）、f04（清屏后不保留旧状态）三个测试共同锁定此行为。

**确定性单测（14 例，全绿，0 耗时）**：覆盖任务要求的 13 场景 + busy 优先级：
s01 正常、s02 跨 chunk、s03 已清除历史、s04 原始流有/屏幕无、s05 输入回显、s06 重绘、s07 alternate screen 切换、s08 未知控制序列、s09 OSC 跨 chunk、s10 Kitty、s11 非 ASCII、s12 空屏、s13 进程提前退出、s14 忙碌优先。

## D. ANSI / OpenTUI 屏幕识别

- `TerminalScreen` 用 vt100 0.18.1（成熟解析器），**没有**为 OpenTUI 私有序列改写解析器。
- 脱敏 fixture `fixtures/mock_tui/opentui_redacted.seq`：586 字节 / 55 个真实 ESC，取自 Phase 2 真实 OpenCode 抓取，含 OSC 10/11、OSC 99/1337/7501/66、Kitty keyboard（`>0q`/`?2031h`/`?u`）、alternate screen（`?1049h`）、bracketed paste（`?2004h`）、mouse（`?1000/1002/1003/1006h`）、DCS 查询、`Ask anything…`。提示词/路径已脱敏。
- 稳定性测试 8/8 全绿：f01 fixture 解析（alt+paste 生效）、f02 不完整序列安全、f03 未知序列不破坏流、f04 清屏无残留、f05 随机 chunk 拆分、f06 反复 resize 后可用、f07 长输出（50×fixture）状态正确、f08 原始输出与屏幕状态明确分离（屏幕文本不含 OSC/CSI 原始串）。

**观察到的解析器能力边界**：vt100 不解释 OSC 语义（如颜色查询），但能安全跳过、不破坏后续屏幕渲染——这正是"不认识的控制序列不会破坏 IO"的要求。真实 OpenCode 完整 TUI 复原仍以 Phase 2 真机截图为准，本阶段用脱敏 fixture 固定行为。

## E. POSIX 取消和进程树回收

`UnixProcessTreeTerminator::terminate_full` 序列（**由实验确定，非文档猜测**）：

1. 取真实 pgid（`tcgetpgrp`，或从 spawn 传入的权威值）；
2. `SIGTERM` 到 `−pgid`（整个进程组）；
3. 轮询 `waitpid(WNOHANG)` 等 `graceful_wait`；
4. 超时 → `SIGKILL` 到 `−pgid`；
5. 等 `forced_wait` 并回收主进程；
6. `reap()` 幂等，退出码缓存。

**PID 重用 / 竞态防护**：只在"未回收且已知存活"时发信号；主进程一旦 `reap`，后续 `terminate_*` 一律返回 `AlreadyExited`，不向可能复用同一 id 的无关进程发信号（pt5 实证）。

**setsid 语义验证**：pt3 用 `fork()+setsid()` 构造独立会话 leader（忽略 SIGTERM），实测 `pgid==pid`，`terminate_full` 走 `Forced` 路径成功回收、无残留。pt1 同时证明非 PTY 会话下普通 spawn 的子进程 pgid **不等于** pid（实测 child pid=37943、pgid=37885）——所以产品必须用权威 pgid，不能假设。

**不依赖内核 SIGHUP 副作用**：Phase 2 观察到杀 session leader 会触发内核 SIGHUP 整组；本实现显式发组信号，不把该副作用当唯一保证。

## F. Windows ProcessTreeTerminator 设计

统一 trait `ProcessTreeTerminator`（`terminate_full` 默认两步退化 / `terminate_graceful` / `terminate_force` / `main_alive` / `reap`）。

| 维度 | Unix 实现 | Windows 实现（契约，原生未实测） |
|---|---|---|
| 机制 | 进程组信号（SIGTERM/SIGKILL −pgid） | Job Object：`CreateJobObjectW` + `AssignProcessToJobObject` + `SetInformationJobObject(KILL_ON_JOB_CLOSE)` + `TerminateJobObject` |
| 优雅终止 | SIGTERM 组广播 | 无等价信号；需 `WM_CLOSE` / `GenerateConsoleCtrlEvent`，**语义不等价**，由产品层决定 |
| 强制终止 | SIGKILL 组广播 | `TerminateJobObject` |
| 关键约束 | 用真实 pgid | 子进程必须在产生后代**前**加入 Job（`portable-pty::spawn_command` 不暴露该时机，产品集成需 hook） |
| 可共享 | trait 接口、TerminateConfig、TerminateOutcome、终态状态机 | 同左 |
| 必须平台化 | 信号处理、pgid | Job Object、控制台事件、句柄传递 |

`portable-pty` 负责 PTY 创建/读写/resize；进程树终止（尤其 Job Object 时机）由进程管理层承担。

**证据等级严格区分**：A 官方文档支持 ✅；B 源码静态检查 ✅（crate 含 `src/win/conpty.rs`、`psuedocon.rs`）；C 交叉类型检查 ✅（`cargo check --target x86_64-pc-windows-msvc` 通过，含本阶段新增 controller/platform 模块）；D Windows 原生运行 ❌ **未验证**（本机 macOS）。Windows 终止器方法在本 Spike 中返回 `Failed` 占位，明确不假装成功。

## G. 并发和异常竞态

`cancellation.rs`（11 场景）+ `stability.rs` 覆盖：

| 场景 | 结果 |
|---|---|
| Ctrl+C 输入 vs 会话取消分离（c02） | ✅ Ctrl+C 不产生取消事件、不增 cancel_count |
| 重复取消（c05/c11） | ✅ cancel_count=1，Cancelled 事件仅一次 |
| 父进程提前退出后取消（c06） | ✅ AlreadyExited，终态 Exited |
| 启动过程中取消（c08） | ✅ 正常 Cancelled |
| Reader 活跃时取消（c09） | ✅ 进程终止后 reader 结束 |
| Writer 写入时取消（c10） | ✅ 无 panic |
| 正常退出与取消并发（c12） | ✅ 终态唯一（实测 outcome=Graceful, final=Cancelled） |
| 句柄最终释放（c13） | ✅ reader 线程结束 |
| 5 并发会话（st5） | ✅ 全部启动并取消，无串扰 |
| 无死锁 / 无无限等待 / 无孤儿 | ✅ 全部短超时内收敛；st3 20×强杀残留=0 |

取消回调不重复执行、资源不重复释放（幂等由 `reap()` 缓存 + `status` 终态保证）。

## H. 全部回归测试结果

| 测试组 | 阶段 | 结果 |
|---|---|---|
| ansi_screen | Phase 2 | 4 passed |
| opencode_smoke（真实 OpenCode，不提交任务） | Phase 2 | 2 passed |
| perf | Phase 2 | 3 passed |
| process_lifecycle | Phase 2 | 4 passed / 1 ignored（非 PTY 对照，沙箱进程管控） |
| pty_io | Phase 2 | 5 passed |
| resize | Phase 2 | 3 passed |
| thread_model | Phase 2 | 4 passed |
| ready_detector | Phase 3 | 14 passed |
| cancellation | Phase 3 | 11 passed |
| process_tree | Phase 3 | 5 passed |
| opentui_fixtures | Phase 3 | 8 passed |
| stability | Phase 3 | 6 passed |

**合计 69 passed / 1 ignored / 0 failed**。`cargo fmt --check` clean；Windows 目标 `cargo check` 通过。Phase 2 原有测试全部继续通过（无回归）。

## I. 性能与稳定性

真实实测（来自 `perf` / `stability` 的 `--nocapture` 输出）：

| 指标 | 实测值 |
|---|---|
| 20× PTY 启动/退出 | ok=20 fail=0 |
| 20× 正常取消 | ok=20 fail=0，reader 退出 20/20 |
| 20× 超时强制取消（忽略 SIGTERM） | forced=20，残留孤儿=0 |
| 10× resize | ok=10/10 |
| 5 并发会话 | 全部 Cancelled，无串扰 |
| 长输出 | 退出码 0，raw_bytes 79225 |
| 就绪检测 14 例 | 0 耗时（纯函数） |
| CPU / 内存占用 | **未测**（沙箱无可靠采样工具，不虚构） |

## J. 尚未验证的风险

1. **真实多轮模型调用**：按任务约束本阶段不执行；提交→回复→再提交闭环未验证。
2. **Windows 原生运行**：仅 A/B/C 级证据；Job Object 终止、ConPTY resize/中断、子进程加入 Job 的时机均未原生实测。
3. **OpenTUI 全量私有序列长稳**：用脱敏 fixture 固定了主要序列的稳定性，但真实 OpenCode 长时间交互下的复杂重绘未在本阶段做真机长稳。
4. **Ctrl+C 在输入框态的产品语义**：Phase 2 oc2 观察到写入后 Ctrl+C 5s 未退出（可能只清空输入框）；本阶段从架构上分离了 CancelSession，但真实产品需要在收到用户"停止"时确保走 `cancel_session` 而非仅写 Ctrl+C。
5. **reader→上层事件桥接**：本 Spike 的 controller 用轮询泵屏；产品接入 Tokio 时需改为 reader 线程通过 channel 通知（Phase 2 thread_model 已验证该模式可行，但未接入 controller）。
6. **PID 重用极端竞态**：本实现用"回收后不再发信号"防护，但 pgid 复用发生在"检查存活"与"发信号"之间的极窄窗口需产品侧进一步加固（如 pidfd / 句柄）。

## K. 下一阶段产品集成建议

1. 在独立分支实现 `PtySessionController` 与现有 `CommandRunner` 的适配层，**保留 headless `opencode run` 作为可回退路径**，不直接替换。
2. 产品接入时把 reader 改为 channel 通知 + `spawn_blocking`，controller 只消费事件；就绪检测走 `ScreenSnapshot`（本 Spike 已固定行为）。
3. 用户"停止任务"按钮统一调用 `cancel_session()`；Ctrl+C 仅作为终端输入保留，不作为任务取消。
4. Windows 侧并行实现 Job Object 终止器与"子进程加入 Job"的 spawn hook，等 Windows runner 到位后做 D 级原生验证。
5. 在获得明确模型调用授权后，单独做真实 OpenCode 多轮闭环验证（不消耗额度时不执行）。

---

## 最终明确回答

- **Session Controller 架构是否可以进入产品集成评审？** 可以。组件边界、事件模型、两条取消路径、就绪检测状态机均已用确定性测试固定，69 passed 且 Phase 2 无回归；但评审通过后仍按 K 节在小步分支集成，不直接替换 CommandRunner。
- **OpenCode 就绪检测是否已经可靠？** 在"仅依据当前屏幕快照"这一维度已可靠（14 例 + fixture 8 例锁定了清除/重绘/跨 chunk/未知序列）。真实 OpenCode 全量长稳与产品级 Tokio 桥接仍未验证，故是"机制可靠、集成待测"。
- **用户取消任务是否已经有可靠机制？** macOS/POSIX 已有可靠机制：权威 pgid + 优雅→超时→强制进程组终止 + 回收幂等 + PID 重用防护，20×强杀残留 0；且与 Ctrl+C 输入分离。Windows 尚无原生实现。
- **Windows 是否仍然存在独立实现工作？** 是。Job Object 终止器、子进程加入 Job 的 spawn hook、ConPTY resize/中断、D 级原生验证均待做；Spike 只交付了平台抽象契约。
- **进入真实多轮模型验证前还缺少什么？** ① 明确的模型调用授权与安全隔离环境；② 产品侧 Tokio reader→事件桥接（Spike 用轮询）；③ 用户停止按钮接到 `cancel_session()` 的确认；④ Windows 若纳入同批验证还需原生 Job Object 实现。Spike 层面无阻塞。
