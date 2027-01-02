# BrewPing — P1-03.1 Headless Cancellation & Memory Safety Hardening（2027-01-02）

分支 `fix/tauri-desktop-blockers-20261229`（基线 HEAD `2cf2615`，前置 `dd8659a`）。
**最终交付状态（2027-01-02 更新）**：已提交并推送 5 个代码/报告提交，CI 验证 HEAD `fadc467`；CI run `53236442212`（#208）**6/6 全绿**，Windows job 首次真实全通过。本报告最终同步勘误位于该 HEAD 之上（纯文档，不改变代码与 CI 结论）。下文 §6 / §8–§11 已同步至最终实证，早期「未推送 / NOT RUN」为 `d7a8108` 当时快照。

## 1. 原始问题与根因

| # | 问题 | 根因（代码级） |
|---|---|---|
| Q1 | 输出管线事件队列无界 | `command_runner.rs` 用 `tokio::sync::mpsc::unbounded_channel::<ProcEvent>()`：CLI 狂吐 + 消费者慢时队列无限增长（4 MiB 只截断最终字符串，不约束在途队列） |
| Q2 | 陈旧 PID 可被误杀 | 旧 `cancel()` 在锁外按**裸 pid**发信号、且升级线程持裸 pgid 2s；而 `child.wait()`（回收）发生在 `finish()`（移除条目）之前 —— 回收后 pid/pgid 可被 OS 复用 |
| Q3 | 取消与自然完成的边界不清 | `cancel_requested` 布尔标记 + 回收后才读；「已回收但未 finish」窗口内 cancel 仍返回 `Cancelling`（伪成功） |
| Q4 | Windows 终止结果未检查 | `terminate_sync_windows` `let _ = cmd.status()`：权限不足 / taskkill 启动失败也返回 `Cancelling`（伪装成功） |
| Q5 | Windows 进程树测试弱 | 旧 `cancel_kills_process_tree` Windows 分支取消后直接 `break` + 300ms 固定 sleep + 看 done 文件：不证明后代死亡，也不证明取消生效 |
| Q6 | Windows CI 被误诊为「冷编译慢」 | 日志实证（见 §8）：编译仅 **3m58s**（355 crate）；tests 05:02:36 开跑、7s 内 421 ok/5 FAILED；`windows_timewait_recovery_prefers_original_port` **死锁挂起 3h** 直到 job timeout。另有 4 个 Windows 必挂测试（`/bin/sh` harness ×3、`/usr/bin` 断言 ×1）与 1 个旧树测试 |

## 2. 修改文件清单

| 文件 | 变更 |
|---|---|
| `services/proc_control.rs` | **重写**：条目锁线性化状态机（Running / CancelRequested / Exited）、所有权绑定回收 `reap_until_exit`、typed `TerminateResult` / `CancelOutcome::Failed`、Windows taskkill 退出码/stderr 分类、`cancel_all_sync` 锁内兜底、诊断 `debug_phase`、8 例测试（含跨平台三代进程树实测） |
| `services/command_runner.rs` | 有界 `mpsc::channel(256)` + `pump_pipe` 改 `blocking_send`；双读线程（stdout/stderr 各自独立）；主闭包线程改跑 `reap_until_exit`；`test_hooks`（BeforeRegister 确定性屏障）；`accumulate_capped` / `take_complete_lines` 提取；8 例测试 |
| `services/http_server.rs` | `CancelFlow::CancelFailed(String)`；`AlreadyExited` → `wait_terminal_flow`（有界等终态 → 409，不报成功取消）；`working` 重试处理新 outcome；POST cancel 500 映射；5 例新测试（含 BeforeRegister 窗口、double cancel、app-exit、高输出、>4MiB 无换行） |
| `lib.rs` | `cancel_headless_command` 处理 `CancelFailed`（success=false / status=failed / error） |
| `services/agent_discovery.rs` | `build_runtime_path_adds_only_existing_dirs` 改跨平台（不再断言 `/usr/bin` 在 Windows 存在） |
| `services/interactive_session/harness.rs` | 测试模块 `#[cfg(all(test, unix))]`（spawn `/bin/sh`，Windows 无意义） |
| `.github/workflows/ci.yml` | Windows job：`timeout-minutes` 180 → **60**（注释改为日志实证根因）；保留 `rust-cache` |
| `tests/interactive_session_e2e.rs` | 文件头 `#![cfg(unix)]`：Windows `start_opencode` 返回 `Unsupported`，避免 12 例平台不适用失败（run #206 实证） |
| `docs/audits/BrewPing-Tauri-P1-03.1-Cancellation-Hardening-2027-01-02.md` | 本报告（含最终 CI 实证口径） |

## 3. 取消流程对照（旧 → 新）

**旧**：`cancel()` 锁内 set flag → **解锁** → 裸 pid `SIGTERM`/taskkill（结果丢弃）→ 若 Unix 另起**外部线程**持裸 pgid 2s 后 SIGKILL；闭包 `pump stdout 内联 → join stderr → child.wait() → send Exited`；消费者 `finish()` 读 flag。

**新**（不变量见 §5）：

```
提交 → exec_lock → take_cancelled_before_start → set_working → spawn_blocking{
  spawn → [test hook BeforeRegister] → register(pid)→Arc<ProcEntry>
   → take_cancelled_before_start ? cancel_entry_now(entry)
   → 读线程×2 pump_pipe(out/err, Sender(256) blocking_send)
   → 主线程 reap_until_exit(child, entry)：每 10ms 锁内 try_wait / 锁内升级 SIGKILL
   → join 读线程 → blocking_send(Exited)
} → 消费者 rx.recv()（有界队列）→ 尾行/done → finish(entry 移除+读 cancelled) → 终态落库

取消（HTTP/Tauri/退出共用 cancel_entry）：
  锁内判 phase → Running: terminate_initial(pid)【锁内，pid 未回收有效】
     Terminated → phase=CancelRequested → Cancelling (200)
     AlreadyExited → AlreadyExited → 有界等终态 → 409（不报成功取消）
     PermissionDenied/LaunchFailed/Failed → Failed(CancelError) → 500（phase 留 Running 可重试）
  已 CancelRequested → AlreadyCancelling（不重复发信号）→ 200
  已 Exited → AlreadyExited → 409
```

HTTP 对外协议兼容：既有 200 cancelling / 200 cancelled / 409 / 404 语义不变；新增 500（终止失败，之前错误地报 200）。

## 4. 内存上界与 Channel 容量

| 对象 | 上界 | 实现/测试 |
|---|---|---|
| ProcEvent 通道 | **256 条事件**；每事件 ≤ 4096B 管道读块(+≤3B UTF-8 待补) → ≈ **1 MiB** 队列存储 | `PROC_EVENT_CHANNEL_CAPACITY=256`；`mpsc::channel`；`blocking_send` 满则阻塞（反压到子进程管道） |
| stdout/stderr 累积字符串 | 各 4 MiB | `accumulate_capped` + 字符边界截断；转录尾带 `[output truncated: exceeded 4 MiB]` |
| 终端单行 | 64 KiB | `LineMax` 强制切行 + `append_line` 截断 `…[line truncated]` |
| 终端滚动缓冲 | 2000 行 | 丢最旧行，id 单调不减 |
| 行缓冲（无换行） | ≤ 64 KiB + 一个读块 | `take_complete_lines` 超限强制 push `\n` 切行 |

实测证明：`proc_event_channel_capacity_is_actually_bounded`（`max_capacity()==256`，第 257 条 `try_send` 失败）；`stdout_flood_backpressure_blocks_producer_within_capacity`（队列满后 producer 阻塞，`capacity()==0`，消费者 drop 后 3s 内释放）；慢消费者全量送达 2 MiB（out/err 各一）；双流并发 1 MiB×2 无死锁；累积 4 MiB 精确停止；无换行 1.6 MiB 行缓冲有界；UTF-8 逐字节切块还原无损。

## 5. 进程生命周期与竞态关闭证明

三条不变量（`proc_control.rs` 模块头文档化）：

- **I1 唯一回收者**：`child.try_wait()` 只在 `reap_until_exit`（持 `Child` 的闭包线程）且**持条目锁**时调用；「内核回收完成、pid 可复用」与「phase→Exited」同一线性化点（锁内）。
- **I2 信号仅在未回收窗口内、持锁发出**：初始 TERM/taskkill（cancel_entry 持锁）、SIGKILL 升级（reap_until_exit 持锁）、退出兜底（force_kill_locked 持锁）。回收也需同一把锁 → cancel 持锁时闭包不可能正在回收，pid 仍被内核保留（活着或僵尸）；若闭包已回收并置 Exited，cancel 只回 AlreadyExited 不发信号。**无任何裸 pid 锁外信号，无脱离所有权的升级线程**。
- **I3 取消 vs 自然完成线性化点 = 条目锁**：
  - cancel 先得锁 → `Running→CancelRequested` → 闭包随后回收记 `Exited{cancelled:true}`（退出码 0 也不覆盖；TC-PC-03 trap 脚本实证）；
  - 闭包先得锁 → `Exited{cancelled:false}` → cancel 得 `AlreadyExited`（TC-PC-02 实证 → HTTP 409 非 200）；
  - 重复取消：`CancelRequested` → `AlreadyCancelling`，不再发第二次信号（TC-PC-01）；
  - 终止失败：phase 保持 `Running`，返回 typed `Failed(PermissionDenied|LaunchFailed|Other)` → HTTP 500；**不伪装成功**，可重试；
  - 启动窗口：闭包 `register → take_cancelled_before_start → cancel_entry_now`（同锁状态机）；确定性屏障测试 TC-HT-CXL4 实证。
- **父子孙 / 孤儿**：Unix `process_group(0)` 组信号；Windows `taskkill /T /F` 树杀。父先退、子孙仍存：组/树语义覆盖；升级只由持 Child 的闭包在未回收窗口发起。
- **退出路径** `cancel_all_sync`：`cancel_entry` 锁内 TERM/taskkill → 有界等 Exited（≤1.2s，回收闭包协作）→ 仍未退出则锁内 `force_kill`（SIGKILL/再 taskkill，阻断回收保 pid 有效）→ 再等 ≤0.6s。同步完成，不依赖背景线程存活。

## 6. 进程树终止测试结果

| 平台 | 测试 | 结果 |
|---|---|---|
| macOS（本机实跑） | `proc_control::cancel_kills_whole_process_tree_and_spares_unrelated`：root sh → 中间 sh → 孙 sleep(pid 落盘)，另起邻居进程；取消后 OS 级 `kill(pid,0)` 轮询证实 root 死 / **孙死** / done 未出现 / **邻居存活** | **PASS** |
| macOS（本机实跑） | `cancel_all_sync_terminates_and_waits_for_exit` / `cancelled_phase_overrides_graceful_exit_code` / `natural_exit_then_late_cancel_is_already_exited` 等 7 例 | **PASS** |
| Windows（CI #208 runner 实跑） | 同一 `cancel_kills_whole_process_tree_and_spares_unrelated` 的 Windows 分支：cmd → powershell(Start-Process) → ping；`tasklist /FI "PID eq"` 逐 PID 验活；taskkill 退出码分类 | **PASS**（`02:36:44.679Z ok`，见 #208 Windows 日志） |
| Windows（CI #208 runner 实跑） | `windows_timewait_recovery_prefers_original_port`（多线程 runtime 修复）、`build_runtime_path_adds_only_existing_dirs`、3 例 harness gate 及 `interactive_session_e2e` `#![cfg(unix)]` | **PASS**（lib 437 passed / 0 failed / 1 ignored，PTY e2e 编译为 0 例） |

## 7. 新增测试用例与数量

**+15**（较 P1-03 基线 419→434 lib passed；最终 CI #208 实测：macOS lib 435 + 12 PTY e2e + 7 supervisor = **454 passed / 0 failed**，Windows lib **437 passed / 0 failed**；均 1 ignored）：

- `command_runner::tests` ×8：通道容量上界、stdout 背压阻塞、stdout 慢消费全量、stderr 慢消费全量、双流并发无死锁、4 MiB 累积停止、无换行行缓冲有界、UTF-8 逐字节切分还原。
- `proc_control::tests` ×8（重写；旧 6 例中 4 例保留语义更新 + 新 4 类）：幂等+回收定格、自然退出→晚到 cancel=AlreadyExited、取消优先于优雅 exit0、不存在进程=AlreadyExited、排队标记一次性、三代树+邻居、退出 cancel_all_sync、缺失进程快速处理。
- `http_server::tests` ×5：BeforeRegister 窗口取消（确定性屏障）、double cancel、app-exit cancel_all_sync 端到端、2100 行双流高输出（终端 ≤2000 行 + 转录完成）、>4 MiB 无换行巨量输出（unix，截断标记 4 MiB 上界 + 64 KiB 单行上界）。
- 修复旧测试：`build_runtime_path_adds_only_existing_dirs`（跨平台）、harness 3 例 gate unix、`windows_timewait_recovery_prefers_original_port` 多线程 runtime。

## 8. CI Run 真实结果

**诊断阶段（只读分析，未产生新 run）**：

| Job | #201 (52666029719, head `0b1991d`) | #202 (52682845793, head `2cf2615`) |
|---|---|---|
| Repository hygiene | success | success |
| Android | success | success |
| Swift core | success | **cancelled**（15.0min，GitHub macOS runner 排队上限） |
| iOS + watchOS | success | **cancelled**（同上） |
| macOS desktop (Tauri) | success | **cancelled**（同上） |
| Windows desktop | **cancelled**：Rust tests ~103min 被 120min 超时砍 | **cancelled**：Rust tests 挂起至 180min 超时 |

**#201/#202 Windows 日志（同一组证据）**：
- 缓存：`Cache Key: v0-rust-windows-Windows_NT-x64-4e92d04a-c0b1ca30`；`Restore Key: v0-rust-windows-Windows_NT-x64-4e92d04a`；输入含 **rustc 1.100.1 x86_64-pc-windows-msvc + `CARGO_INCREMENTAL` + lockfiles（`.cargo/config.toml`, `Cargo.lock`, `Cargo.toml`）** → restore 0.4s **`No cache found.`**（首跑 miss）；job 被取消 → `Post Cache` 步骤 **skipped → 缓存从未保存**；缓存路径含 `target/`（dev+release 产物同缓存）。
- 编译：`Compiling` 355 个 crate，`04:58:38 → 05:02:36 = 3m58s`（Finished test profile 4m31s）→ **不是编译慢**。
- 测试：`05:02:36 running 428 tests`；~7s 内 421 ok / 5 FAILED / 1 ignored；`05:03:37` 报 `windows_timewait_recovery_prefers_original_port has been running for over 60 seconds` → 之后无任何测试进展直到 180min job 超时。FAILED：`build_runtime_path_adds_only_existing_dirs`、`harness::{drain_empty_returns_fast,drain_is_incremental,output_queue_is_bounded}`、`proc_control::cancel_kills_process_tree`。
- 后续步骤（Cargo check / Cargo release build / NSIS+MSI）在两次 run 中均 `skipped`（从未执行）。Cargo check 复用 test 编译的 dev 产物（同 target 增量）；**release build 是独立 profile 需冷编译**（`cargo build --release`；非测试产物）→ rust-cache 命中后 dev+release 均可复用。
**交付阶段（推送后 CI 实测）**：

| Run | Head | 结果 | 关键证据 |
|---|---|---|---|
| #206 (`53234111645`) | `d7a8108` | 5/6 绿，Windows 失败 | Windows lib 437 passed / 12 FAILED：PTY e2e 12 例因 `Unsupported` 全挂 → `tests/interactive_session_e2e.rs` 加 `#![cfg(unix)]` |
| #207 (`53235360101`) | `9ff4998` | 5/6 绿，Windows 失败 | Windows 仅 1 例 `cancel_flow_is_idempotent` 调度竞态（taskkill 秒杀后合法 `AlreadyExited`）→ 接受 `{AlreadyCancelling, AlreadyExited}` + 补 Unix `trap '' TERM` 确定性宽限期用例 |
| **#208 (`53236442212`)** | **`fadc467`** | **6/6 success** | Windows 11.0min 全绿：Rust tests 3.0m（**437 passed / 0 failed / 1 ignored**，含三代进程树、BeforeRegister、高输出/4MiB 截断）、Cargo check 1.0m、release 4.2m、NSIS/MSI 1.8m、Post Cache 0.4m；macOS desktop 12.7min（lib 435 + 12 PTY e2e + 7 supervisor 全通过）；其余 4 job 全绿 |

## 9. 缓存结论

#202：**未命中**（`No cache found`）、**未保存**（post step skipped，job cancelled）→ `swatinem/rust-cache` 在失败/取消 job 不写缓存，这是此前“加了缓存仍慢”假象的一部分。

#208：restore 仍 `No cache found`（首次成功 run）；**`Post Cache cargo build artifacts` success，真实保存 1,164,429,122 B（≈1.08 GiB）**，key `v0-rust-windows-Windows_NT-x64-4e92d04a-c0b1ca30`，restore key `v0-rust-windows-Windows_NT-x64-4e92d04a`（含 rustc 1.100.1、CARGO_INCREMENTAL、`.cargo/config.toml` / `Cargo.lock` / `Cargo.toml`，缓存路径含 `target/`）。**缓存命中复用效果 NOT VERIFIED**（需后续 run 实证）。

## 10. NOT RUN 与剩余风险

- **已在 CI #208 验证**：Windows 全部修复（多线程 runtime、agent_discovery 测试、harness gate、`interactive_session_e2e` 平台 gate、新 `proc_control` 三代进程树测试、`taskkill` 退出码分类、cmd+PowerShell 树脚本）；Windows 缓存保存；NSIS/MSI 测试打包；macOS Rust tests + release build + test bundle。
- **NOT VERIFIED**：缓存命中复用（需后续 run）；带签名凭据的正式 Windows/macOS 发行包（runner 用 no-signing test bundle，凭据由维护者配置）；macOS GUI/键盘/托盘/mDNS 交互（本轮未改 UI 层，前轮已有真实 GUI HTTP 链路实测记录）。
- 剩余风险：`cancel_all_sync` 在闭包线程被永久挂起时的兜底为锁内强杀（已实现但该极端路径未实测）；终端最坏内存 = 2000 行 × 64 KiB ≈ 128 MiB（有界但偏大，属既有行级语义未改）；HTTP `wait_terminal_flow` 5s 熔断后返回 409 `working`（极端路径）；中继/共享令牌无设备级吊销（属远程实验路径，与本次 headless 取消无关）。
- 停止条件评估：均未触发 — PID 生命周期在现有架构内由「所有权 + 条目锁」闭合（无需 Job Object 架构调整）；有界通道经 8 例单测证明无死锁；取消/自然完成线性化唯一（条目锁）；退出路径同步强杀兜底已实现。

## 11. 最终 Git 状态

- 分支 `fix/tauri-desktop-blockers-20261229`，CI 验证 HEAD **`fadc467`**（`fix(test): 消除 Windows 上 proc_control 幂等断言的调度竞态`），已与 `origin/fix/tauri-desktop-blockers-20261229` 同步；本报告最终口径勘误提交位于其上（纯文档，不改变已验证代码）。
- 提交链：`3fb19c1`（P1-03.1 核心加固）→ `8e82657`（Windows 测试修复 + timeout 180→60）→ `d7a8108`（本报告初版）→ `9ff4998`（`#![cfg(unix)]`）→ `fadc467`（幂等断言竞态修正）。
- 核心加固 diff：`7 files changed, +1504 / −359`（`proc_control.rs`、`command_runner.rs`、`http_server.rs`、`lib.rs`、`agent_discovery.rs`、`harness.rs`、`ci.yml`），另含 `tests/interactive_session_e2e.rs` 与本报告；`git diff --check` 无空白错误；`cargo fmt --check` 仅余基线既有差异（本轮文件 0 差异）。
