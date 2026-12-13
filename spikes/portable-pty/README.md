# BrewPing portable-pty 独立技术验证工程

> 独立实验（Spike），**不属于** Tauri 产品构建；依赖只在本包 `Cargo.toml` 声明。
> 验证 `portable-pty` 能否在 Tauri 2 中承载 OpenCode 交互式 TUI。
> 完整结论见 `docs/audits/BrewPing-Portable-PTY-Spike-2026-12-13.md`。

## 依赖（精确固定）

- `portable-pty = "=0.9.0"`（PTY / 进程 / 读写 / resize）
- `vt100 = "=0.18.1"`（ANSI 屏幕状态解析）
- `libc = "=0.2.191"`、`anyhow = "=1.0.105"`（实验辅助）

## 结构

```
src/lib.rs              PtyHarness：openpty/spawn/reader 线程(分块+时间戳)/writer/resize/wait
                        + 屏幕状态解析函数 screen_text/screen_contains/raw_contains
src/main.rs             pty-probe：最小 API 探针（双向通信演示）
src/bin/mock_tui.rs     mock TUI：echo / tui / resize / tree / slow 五模式
tests/pty_io.rs         第一组：PTY 创建与双向通信
tests/ansi_screen.rs    第二组：ANSI 屏幕状态（关键）
tests/opencode_smoke.rs 第三组：真实 OpenCode 启动（隔离，不提交任务）
tests/resize.rs         第四组：终端尺寸变化
tests/process_lifecycle.rs 第五组：Ctrl+C 与进程树清理
tests/thread_model.rs   第六组：Tokio/线程模型
tests/perf.rs           第十三组：性能与稳定性
```

## 运行

```bash
cd spikes/portable-pty
cargo test                                   # 25 passed / 1 ignored
cargo test -- --nocapture                    # 查看真实指标输出
cargo fmt --check
cargo check --target x86_64-pc-windows-msvc   # Windows 交叉类型检查（需该 target）

# 最小探针
cargo run --bin pty-probe -- /bin/sh -c 'echo hi; exit 7'

# 真实 OpenCode（隔离 HOME + 空工作目录 + --standalone；只观察，不提交任务）
cargo test --test opencode_smoke -- --nocapture
```

## 安全约束

- 真实 OpenCode 测试使用独立 `HOME=/tmp/bp-pty-oc-home-<pid>` 与空工作目录，不读写用户真实配置；
- 只做 bracketed paste 写入观察，**不按回车提交**，不触发模型、不消耗额度、不改用户文件；
- 结束仅发 Ctrl+C；隔离目录测试后清理。

## 判定

**CONDITIONAL GO**：底层可靠、真实 OpenCode TUI 可用；前置条件（OpenTUI 序列稳定性、输入框态中断语义、真实多轮、Windows 原生）见报告 §15。本阶段不接入产品。
