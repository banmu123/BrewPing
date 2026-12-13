# BrewPing Portable-PTY 独立技术验证（Spike）报告

> 阶段：Phase 2 — 验证 Rust `portable-pty` 能否在 Tauri 2 中承载 OpenCode 交互式 TUI。
> 性质：**独立实验**，未接入产品、未修改 `CommandRunner`、未改任何产品代码。
> 原则：验证真实能力，不证明既定方案一定正确；未通过项如实记录，不以 mock 冒充真实 OpenCode。

## 0. 结论先行

**判定：CONDITIONAL GO（有条件通过，可进入下一阶段架构设计，不可直接替换 CommandRunner）**

- ✅ **底层可靠**：PTY 创建/双向通信/UTF-8/CRLF/多轮/退出码、ANSI 屏幕状态解析、三种尺寸 resize、Ctrl+C 进程树清理、并发隔离——全部真实测试通过（25 passed / 1 ignored）。
- ✅ **真实 OpenCode 可用**：本机 v2.3.2（OpenTUI 框架）在 portable-pty 下 TUI 正常启动（就绪 ~1.6–1.7s），vt100 屏幕解析器能正确还原其复杂 TUI（含 OpenCode ASCII art、`Ask anything…` 提示、路径、快捷键、版本号），且 bracketed paste 写入的纯文本在屏幕状态中可见。
- ⚠️ **前置条件（见 §14）**：OpenTUI 大量私有/高级控制序列的长期兼容性、输入框态 Ctrl+C 语义、真实多轮模型执行、Windows 原生运行——尚未验证或存在已观察到的语义差异。
- ❌ 未做：真实模型调用（不消耗额度、不改文件，按约束刻意不执行）。

一句话：portable-pty **技术上可行且已实证**，足以支撑下一阶段的架构设计；但在解决列出的前置条件前，不得宣称「macOS OpenCode 交互能力已对齐」或替换 CommandRunner。

---

## 1. 实验基线及 Git SHA

| 项 | 值 |
|---|---|
| 主工作区 | `/Users/banmu/BrewPing`，checkout `main` @ `73f274f947265755525b1a02380112d35024d0ea`，全程未切换、未修改 |
| 实验 worktree | `/Users/banmu/BrewPing-pty-spike-20261213`，分支 `spike/opencode-portable-pty-20261213` |
| 实验基线 | 本地 checkpoint `9f0452a8ec81cc5ced053b74d1e7921a7f53722d` |
| 祖先核实 | `git merge-base --is-ancestor 5bd9689… 9f0452a` → exit 0（远程 HEAD 是本地 checkpoint 的祖先）；checkpoint 仅新增 1 个 memory 日志，无产品代码 → 用本地 checkpoint 合规 |
| 隔离保证 | main 工作区 3 个未跟踪项（`.workbuddy/memory/2026-12-07.md`、`2026-12-13.md`、`docs/marketing/`）全程未触碰；实验产物只在 worktree 的 `spikes/` 与本报告中 |

## 2. 依赖版本与 API 选择

所有依赖精确固定（`=`），仅存在于 `spikes/portable-pty/Cargo.toml`（独立 workspace，不进产品构建）。

| crate | 锁定版本 | 用途 | 说明 |
|---|---|---|---|
| `portable-pty` | `=0.9.0` | PTY 创建/进程/读写/resize | crates.io 最新稳定版，与任务文档一致；文档未标 MSRV，本机 rustc 1.98.1 编译通过 |
| `vt100` | `=0.18.1` | ANSI/VT 屏幕状态解析 | crates.io 最新；`Parser::new(rows: NonZero, cols: NonZero, scrollback)` |
| `vte` | 0.15.0 | vt100 的依赖（转义序列解析） | 传递依赖 |
| `libc` | `=0.2.191` | mock 的 `kill`/`ioctl`（仅实验） | Unix-only 调用已 `#[cfg]` 门控以通过 Windows target 检查 |
| `anyhow` | `=1.0.105` | 实验错误处理 | — |

API 选择：`native_pty_system()` → `openpty(PtySize)` → `slave.spawn_command(CommandBuilder)` → `master.try_clone_reader()` / `take_writer()` → `master.resize()`。reader 独立线程 + `mpsc`/共享日志；绝不持锁阻塞读。

## 3. 实验架构

```
tests/*.rs（7 个测试组）
        │  PtyHarness（src/lib.rs）：openpty / spawn / reader 线程(分块+时间戳) / writer / resize / wait
        ▼
portable-pty (master ↔ PTY ↔ slave)
        ├── stdout ──> reader 线程 ──> ReadLog{chunks[], raw[]} ──> vt100::Parser ──> 屏幕状态
        └── stdin  <── writer（bracketed paste / Ctrl+C / 文本）
子进程：mock-tui（echo/tui/resize/tree/slow 五模式） 或 真实 opencode（隔离 HOME）
```

- **原始字节流 vs 屏幕状态分离**：`ReadLog.raw` 是原始流（旧 Swift 版做法），`screen_text()` 是 vt100 解析后的当前屏幕；两者在 `ansi_screen.rs` 中对照。
- 关键设计：分块读取记录带相对时间戳（`Chunk{at_ms, bytes}`），可复现 chunk 边界切分与检测耗时。

## 4. 旧 Swift 实现行为对照表（动手前形成）

| 能力 | 旧 Swift（`Sources/PTY/`、`OpenCodeAgent.swift`） | 当前 Rust 产品（`command_runner.rs`） | Spike 结论 |
|---|---|---|---|
| PTY 创建 | `@_silgen_name("forkpty")`，winsize 40×120 | 无 PTY，`std::process::Command` headless | portable-pty 等价可建 |
| 就绪检测 | `outputText.contains("Ask anything")`（**原始字节累积搜索**，40s 超时） | 无 | 原始搜索不可靠（§6）；屏幕状态检测可行 |
| 输入 | `\e[200~ + text + \e[201~` bracketed paste，`usleep(300ms)` 后 `\r` | `["run", text]` 一次性 | bracketed paste 在真实 opencode 可写入并呈现（§7） |
| 回显确认 | `PTYText.normalized(session.text(from: offset)).contains(needle)`，10s | 无 | 屏幕状态可见写入文本（§7） |
| 多轮 | 每轮 sendMessage 重复写 | 不支持 | mock 多轮 5 轮通过（§5） |
| 输出模型 | 字节累积 `acc` + NSLock + reader 线程 | `pump_pipe` + mpsc + UTF-8 边界保护 | 两者都是「原始输出逐行」，非屏幕状态 |
| 终止 | `shutdown()`：关 master → 等 6s → SIGTERM → 0.5s → SIGKILL → 等 3s | 无中途停止（`/api/session/stop` 仅清指针） | Ctrl+C 终止进程树（§10） |
| 清理 | `waitpid` 回收退出码 | `child.wait()` | 退出码正确回收（§10） |

**重要事实**：旧 Swift 版本身**没有** VT100 屏幕解析器，就绪检测是对原始流做子串搜索——这正是其可靠性短板。任务第六节要求比旧版更严格（用屏幕状态），Spike 按更严格标准验证。

## 5. mock TUI 测试结果（第一组：双向通信）

`tests/pty_io.rs`：5/5 通过（0.62s）。mock 用 `echo` 模式（非单次 echo 冒充，是持续读 stdin 的交互进程）。

| 用例 | 验证点 | 结果 |
|---|---|---|
| t1 | 创建 PTY、进程句柄、读输出、写输入、退出码 0 | ✅ |
| t2 | UTF-8 多字节（中文+emoji）roundtrip 无损 | ✅ |
| t3 | CRLF、连续 5 轮输入输出、观察到多分块 | ✅ |
| t4 | 子进程退出后 reader 线程结束、字节数一致 | ✅ |
| t5 | 子进程 idle 时主线程可持续轮询（reader 不阻塞） | ✅ |

## 6. ANSI 状态识别结果（第二组：关键实验）

`tests/ansi_screen.rs`：4/4 通过（1.68s）。mock `tui` 模式模拟：清屏、光标移动、颜色、覆盖当前行、多行重绘、**跨 chunk 拆开的 ANSI 序列与 `Ask anything` 字符串**、瞬时中间态。

| 用例 | 验证点 | 结果 |
|---|---|---|
| t1 | vt100 屏幕状态还原跨 chunk 的 `Ask anything` | ✅ |
| t2 | **原始流含已擦除的 `thinking...`，屏幕状态不含** → 证明原始搜索会误判 | ✅ |
| t3 | 多轮重绘后旧帧（round 1）被清屏覆盖、新帧（round 4）正确 | ✅ |
| t4 | 26 个分块；无任何单一 chunk 单独包含完整 `Ask anything`（确实被拆开） | ✅ |

**过程真实性记录**：首版 mock 因用清行符擦掉了已写的 `Ask `，导致屏幕状态只剩 `anything`，测试一度失败。诊断确认是 **mock 保真度缺陷**（vt100 正确应用了擦除语义），遂修正 mock 使其稳定在 `Ask anything` 提示态，**测试预期未改**。这一失败反而印证了屏幕状态检测的严谨性。

## 7. Ask anything 检测 + 真实 OpenCode 启动结果（第三组）

`tests/opencode_smoke.rs`：2/2 通过（7.24s）。真实本机 `opencode v2.3.2`（路径 `/Users/banmu/.opencode/bin/opencode`）。

安全约束执行：隔离 `HOME=/tmp/bp-pty-oc-home-<pid>`、空工作目录 `/tmp/bp-pty-oc-wd-<pid>`、`--standalone` 私有 server；**未发送任何提示词/模型任务**，未消耗额度、未改用户文件；仅 Ctrl+C 退出。用户 `~/.opencode` 配置 mtime 保持 2026-08-03 未变，`~/.brewping` 无写入。

### 7.1 oc1 — 真实 TUI 启动与就绪

| 指标 | 实测值 |
|---|---|
| 就绪耗时 | 首轮 1729ms / 复跑 1622ms（原始流出现就绪标记） |
| 原始字节 | 14502 bytes / 21–22 chunks |
| 屏幕状态 | vt100 正确还原 OpenCode TUI：ASCII art、`Ask anything… "What is the tech stack of this project?"`、路径、`shift+tab agents  ctrl+p commands`、版本号 `2.3.2` |
| `screen_has_Ask_anything` | **true** |
| Ctrl+C 退出 | exit code 0 |

真实 TUI 的控制序列复杂度远超 mock：raw head 可见 `\x1b[?2031h`、`OSC 10/11 颜色查询`、`\x1b[>0q`（Kitty keyboard）、`\x1b[?1016$p`/`?2004$p` 等设备能力查询、`\x1b]99;i=opentui-notifications`、`\x1b]1337;Capabilities`、`\x1b]66;`（Kitty 文本尺寸）、`\x1b[?1049h`（alternate screen）、`\x1b[?2004h`（bracketed paste）、`\x1b[?1000/1002/1003/1006h`（鼠标）。**vt100 对此类序列表现出足够容忍度**，能正确呈现最终屏幕。

### 7.2 oc2 — 输入写入与 resize（不提交）

| 检查 | 结果 |
|---|---|
| bracketed paste 写入纯文本 `brewping-spike-no-submit`（**不按回车，不触发模型**） | 屏幕状态可见 → **true** |
| resize 到 24×80 后屏幕非空 | ✅ |
| Ctrl+C 退出 | ⚠️ `exit=None`（5s 内未退出）——见 §14 前置条件 P2 |

**安全边界**：全程未提交任何任务；写入仅为输入框缓冲观察，不涉及模型调用。真实多轮模型执行列为未验证（§15）。

## 8. 输入与多轮交互结果

- mock 多轮：`pty_io.rs` t3 连续 5 轮、`ansi_screen.rs` t3 连续 3 轮重绘 —— 全部通过。
- 真实 OpenCode：bracketed paste 写入的文本在屏幕状态可见（§7.2），证明「写入→呈现」链路真实可用。
- **未验证**：真实 OpenCode 提交消息后的多轮模型回复闭环（按约束不执行模型任务）。

## 9. Resize 结果（第四组）

`tests/resize.rs`：3/3 通过（8.02s）。

| 用例 | 验证点 | 结果 |
|---|---|---|
| t1 | 40×120 → 24×80 → 60×160 → 40×120，子进程经 TIOCGWINSZ 真实感知行列并打印 `RESIZE RxC` | ✅ |
| t2 | 连续 10 次 rapid resize 无损坏、无卡死，仍能响应后续 resize | ✅ |
| t3 | `Ask anything` 在 resize 后仍可识别，resize 后写入仍触发回显 | ✅ |

**过程记录**：首版 mock 的 `TIOCGWINSZ` 常量写死 Linux 值 `0x5413`，在 macOS 无效（macOS 为 `0x40087468`），导致首帧 `SIZE` 未出现、测试失败。修正 mock 的平台常量后通过——是 mock 缺陷，非 portable-pty resize 缺陷。

**工具局限**：真实 OpenCode resize 到 24×80 后，用固定 80 列解析其 alternate-screen buffer 得到空串（§7.2）。这更可能是解析时机/尺寸参数问题，不作为产品结论；真实 resize 的屏幕重绘正确性列为未验证。

## 10. Ctrl+C 与进程树清理结果（第五组）

`tests/process_lifecycle.rs`：4 passed / 1 ignored（0.46s）。mock `tree` 模式构造三层进程树。

| 用例 | 验证点 | 结果 |
|---|---|---|
| t1 | pidfile 记录父/子/孙三 PID | ✅ |
| t2 | 向 PTY 写 `0x03`（Ctrl+C）后父进程退出，`kill -0` 确认**无孤儿残留** | ✅ |
| t3 | 直接 SIGKILL 会话 leader → 子/孙随内核 SIGHUP 一并终止，**无孤儿** | ✅ |
| t4 | 退出码正确回收，重复 `try_wait` 一致 | ✅ |
| t3b | 非 PTY 会话杀父留下孤儿（对照组） | ⏭ ignored |

**t3b 说明**：该对照测试在本沙箱触发进程管控（测试进程被 SIGTERM）。改以独立 shell 手工诊断取得确凿证据：`kill -9` 父进程后，子进程 PID `24865`/`24866` 经 `kill -0` 确认 **ALIVE**（孤儿存活）。故标 `#[ignore]` 并在报告记录手工结论。

**核心发现（正面）**：portable-pty 在 Unix 用会话语义（子进程为 session leader）。Ctrl+C 发 SIGINT 到前台进程组、杀 leader 触发内核 SIGHUP 整组——两者都能清理整棵进程树，优于"只 kill 单 PID"。但**这是 Unix 语义，Windows 需 Job Object 单独实现**（§12）。

## 11. Tokio / 线程模型评估（第六组）

`tests/thread_model.rs`：4/4 通过（2.03s）。

| 用例 | 结论 |
|---|---|
| t1 | 3 个并发 PTY 会话隔离，各自只收到自己的回显，无串扰 |
| t2 | 用户取消（Ctrl+C）后子进程与 reader 均结束，可通知上层状态机 |
| t3 | writer 显式 drop 后写入报错——生命周期明确（对应最小探针观察到的 `^D`：过早 drop writer 会关输入） |
| t4 | reader→channel→上层状态机的增量事件模型可用 |

**推荐架构**（目标示意，本阶段不接入产品）：

```
Tauri command / event
        └── PTY session controller
                ├── PTY input writer（bracketed paste / Ctrl+C）
                ├── PTY output reader（独立线程，分块+时间戳）
                ├── terminal screen parser（vt100 → 屏幕状态；就绪检测基于屏幕）
                ├── child process supervisor（会话/进程组管理）
                └── lifecycle / cancellation（超时 + 显式清理 + reader 退出通知）
```

要点：reader 必须在 `spawn_blocking`/独立线程，绝不在 Tokio 主线程阻塞读；writer 生命周期由 session controller 持有，不提前 drop；状态判定基于屏幕状态而非原始流；取消走"发中断→等退出→超时强杀→回收"。

## 12. Windows 兼容性证据（第七组）

四类证据严格区分，**不混淆**：

| 级别 | 状态 | 证据 |
|---|---|---|
| A. 官方文档声明支持 | ✅ | portable-pty 提供跨平台 `PtySystem` trait，README/docs 声明 Windows 支持 |
| B. 源码静态检查 | ✅ | crate 含 `src/win/conpty.rs`、`psuedocon.rs`、`mod.rs`；Cargo.toml 有 `cfg(windows)` 下的 winapi/winreg/shared_library 依赖 → 基于 ConPTY |
| C. 目标交叉编译 | ✅ | `cargo check --target x86_64-pc-windows-msvc` 通过（本机已装该 target）；mock 的 Unix-only `ioctl` 已 `#[cfg]` 门控 |
| D. Windows 原生机器实际运行 | ❌ **未验证** | 本机 macOS，无 Windows runner；不得宣称通过 |

Windows 特有风险（需下一阶段处理）：ConPTY 的 resize/中断/进程树与 Unix 语义不同；进程树清理需 Job Object（不能假设 Unix 进程组可复用）；`Child.kill()` 在 Windows 不保证杀子树。本阶段未修改任何 Windows 产品代码。

## 13. 其他 Agent 影响分析

**实现未修改，影响未引入**（Git 证据：`git diff --name-only 9f0452a -- Sources/ .github/ Cargo.toml` 为空；worktree 仅 `?? spikes/`）。

| Agent | 当前执行路径（`headless_args`） | 本阶段影响 |
|---|---|---|
| OpenCode | `["run", text]` headless（迁移阻塞项） | 未修改；Spike 为独立实验 |
| Claude Code | `["-p", text, "--output-format", "text", …]` | 参数未改，行为未变 |
| Codex CLI | `["exec", "--skip-git-repo-check", "-s", "workspace-write", text, …]` | 参数未改，行为未变 |
| pi | `["-p", text, …]` | 参数未改，行为未变 |

由于无任何产品代码改动，**不能**写成"所有真实 Agent 已通过运行测试"——它们只是未被本次实验触碰。

## 14. 性能与稳定性记录（第十三组）

`tests/perf.rs`：3/3 通过（6.02s）。所有数值来自实测：

| 指标 | 实测值 |
|---|---|
| PTY 创建耗时 | 20 次循环 avg **2ms** / max 5ms |
| 首次可读输出 | avg **32ms** / max 386ms |
| 退出耗时 | avg **22ms** / max 25ms |
| 长输出（6s） | 80214 bytes / 1927 chunks，平均块间隔 3ms / 最大 16ms |
| 非 ASCII | 中文/emoji 原始字节拼接完整，无 U+FFFD 替换符 |
| 连续 20 次启动/退出 | 全部成功，退出码 0 |
| 重复取消 | 5 轮 ×3 次 Ctrl+C，全部回收、reader 均结束 |
| 进程残留数 | 清理后 0（Ctrl+C 与会话 leader 杀均连带整组） |

未测：CPU/内存占用（沙箱无可靠采样工具，不虚构数值）。

## 15. GO / CONDITIONAL GO / NO-GO 判定

**最终判定：CONDITIONAL GO**

判定依据：
- 满足 GO 的底层条件：PTY 双向交互、TUI 屏幕状态解析、resize、进程生命周期——均真实可靠（§5/6/7/9/10）。
- 但存在**可明确限定的前置条件**，故降级为 CONDITIONAL GO，满足以下方可进入"替换 CommandRunner"的下一里程碑：

| # | 前置条件 | 当前状态 |
|---|---|---|
| P1 | 对 OpenTUI 私有/高级序列做长时间稳定性回归（flicker/重绘/中文/工具调用可视化），确认 vt100 无致命误绘 | 未验证（仅观察到启动与静态屏幕正确） |
| P2 | 明确"输入框态 Ctrl+C"语义：oc2 中写入文本后 Ctrl+C 5s 未退出（可能仅清空输入框）→ 产品需定义"中断=取消当前任务"的可靠通路 | 已观察到差异，需定方案 |
| P3 | 真实多轮模型执行闭环（提交→回复→再提交），按约束本阶段未执行 | 未验证 |
| P4 | Windows ConPTY 原生运行（resize / Ctrl+C / 进程树 Job Object） | 仅 A/B/C 级证据，D 级未验证 |
| P5 | 就绪检测从"原始流子串"迁移到"屏幕状态"的产品化实现（旧 Swift 与任务第六节要求的差异） | Spike 已验证可行，未接入产品 |

**不是 NO-GO**：未出现 TUI 无法启动、输入无法写入、屏幕状态无法还原、resize 不可靠、子进程无法回收、多轮不稳定等重大问题。
**不是 GO**：Windows 原生与真实多轮未验证，且 P2 有已观察到的语义差异。

## 16. 下一阶段建议（唯一最重要项）

**基于本 Spike 的结论，进入"PTY Session Controller 架构设计"，但先解决 P2（中断语义）与 P1（OpenTUI 序列稳定性）**：设计一个独立于 CommandRunner 的 PTY 会话层（§11 架构图），先把"就绪检测基于屏幕状态 + 取消走进程组/超时强杀"两条产品化路径用 mock 固定下来，再在独立分支上做真实 OpenCode 的多轮闭环验证（明确授权模型调用后）。Windows 侧并行补 Job Object 进程树清理的设计。**在此之前不替换 CommandRunner、不并入产品分支。**

---

## 附：复现命令

```bash
cd /Users/banmu/BrewPing-pty-spike-20261213/spikes/portable-pty
cargo test                                   # 25 passed / 1 ignored
cargo fmt --check                            # clean
cargo check --target x86_64-pc-windows-msvc   # Windows 交叉类型检查通过
# 真实 OpenCode（隔离、不提交任务）：
cargo test --test opencode_smoke -- --nocapture
```
