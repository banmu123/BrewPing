# BrewPing Phase 6A.1 — Runtime PATH 跨平台修复

日期：2026-12-13（状态更新 2026-12-21）　分支：`fix/runtime-path-cross-platform-20261213`
Worktree：`../BrewPing-runtime-path-cross-platform-20261213`

## 1. Git 基线、新分支与提交

- 基线：Phase 6A `a59eca9`（已在远程可见，`fix/macos-finder-agent-runtime-20261213`）
- 新分支：`fix/runtime-path-cross-platform-20261213`，独立 worktree，未动 main/其它 worktree
- 本地提交：
  - `d9d1c66` — PATH 跨平台修复
  - `789a171` — hygiene 检查适配原生标题栏
  - `67392fc` — CI 失败修复（flaky 测试 + Windows 超时）
- ⚠️ 2026-12-21：`67392fc` **尚未推送**（代理 502 / Empty reply），推送后需再跑一次 CI。

## 2. Windows PATH 问题根因

Phase 6A 的 `merge_path_dirs` 用 `base.split(':')`、`build_runtime_path` 用 `join(":")`。
Windows PATH 示例 `C:\Program Files\nodejs;C:\Users\User\scoop\shims;C:\Windows\System32`
会在盘符冒号处被切碎（`C`、`\Program Files\nodejs;...`），PATH 直接损坏。
macOS 上完全测不出来 —— 这是典型的「在一个平台写死分隔符」问题。

## 3. 修复前后示例

| | 结果 |
|---|---|
| 修复前（Windows） | `C:\Program Files\nodejs;C:\Windows\System32` → 被切成 `C` / `\Program Files\nodejs;C` / `\Windows\System32` |
| 修复后（Windows） | `C:\Program Files\nodejs` / `C:\Windows\System32` 两个完整目录 |
| 修复后（macOS） | `/opt/homebrew/bin` / `/usr/bin` / `/bin` 顺序不变 |

## 4. Rust 跨平台实现策略

- 内部表示全部改为 `PathBuf` / `OsString`，不再为了拼接做 lossy UTF-8 转换；
- `std::env::split_paths` 解析、`std::env::join_paths` 回写（不再出现 `':'`/`';'` 字面量）；
- 去重键：Unix 原样；Windows 大小写不敏感 + 分隔符归一，**保留最先出现的原始字符串**；
- `runtime_path_env()` 返回 `OsString`，版本探测 / headless 执行 / 交互式 PTY 共用；
- 行为不变：extra 在前、nvm default 优先、仅保留存在且可搜索目录、不执行 shell 初始化脚本。

## 5. 版本探测审查（run_with_timeout）

- ✅ 检查退出码：非 0 退出不再当作探测成功（即使打印了版本样文本）；
- ✅ stdout/stderr 独立线程边跑边读，每条流上限 16KiB，避免管道写满卡死；
- ✅ 超时 kill + wait，3s 预算不变；单个 Agent 失败不影响其它 Agent；
- ✅ 错误文本/无数字输出一律拒绝，不写进 `version`。

## 6. 新增测试

- Windows（`#[cfg(windows)]`，需 Windows runner 真实执行）：盘符不拆分、分号解析、
  多目录 join 往返、空格/非 ASCII 路径保留、大小写去重保留原始写法、
  原始+扩展都保留、子进程拿到有效 PATH。
- macOS：冒号分隔、nvm default 优先、精简 PATH 补齐、node shim 探测、
  探测超时有界、非 0 退出拒绝、非版本输出拒绝。
- 本地（macOS）：`cargo test --locked` **408 passed / 0 failed / 1 ignored**；
  `cargo check --all-targets`、`tsc --noEmit`、`npm run build` 通过。

## 7. Windows 原生 CI 结果（真实历史）

| 运行 | 结果 | 说明 |
|---|---|---|
| #182（d9d1c66） | failure | hygiene 的「release config」断言仍要求 `decorations:false`，与 Phase 5 原生标题栏冲突；Windows job 在 `cargo test` 步骤被 60min 超时取消 |
| #183（789a171） | failure | hygiene 已修复并通过；macOS Tauri 的 `message_with_conversation_id_routes_explicitly` 偶发失败（本地 1/5 复现）；Windows job 同样在 `cargo test` 被 60min 超时取消 |
| 下一次（67392fc） | ⏳ 待推送后重跑 | 已修 flaky 测试（不再依赖 `list(true)[1]` 排序）+ Windows job timeout 60→120min |

**Windows 原生 socket/PATH 测试尚未得到绿结果** —— 不能用 macOS 模拟结果代替。

## 8. macOS 回归

- LaunchServices 真机启动（隔离 `BREWPING_HOME=/tmp/bp-6a1`、端口 18896）：
  `/api/agents` 仍为 OpenCode `1.18.11` / Codex `0.153.4`（`runtime_available=true`），
  与 Phase 6A 一致，跨平台 PATH 改动没有破坏 Finder 解析。

## 9. 未解决问题

1. 推送 `67392fc`（代理恢复后）并重跑 CI，确认 Windows/macOS/hygiene 全绿；
2. Windows 专属测试只有在 Windows runner 上才算验证；
3. 本机 `cargo fmt --check` 全仓仍有基线遗留差异（未大范围格式化）；
4. Developer ID / 公证 / DMG / updater 密钥仍 BLOCKED（不在本阶段范围）。

## 10. 结论

**CONDITIONAL GO**：代码级修复与 macOS 回归已完成且有证据；Windows 原生 CI 尚未跑出绿结果，
在此之前不能宣称全平台完成。待 `67392fc` 推送并 CI 六项 job 全绿后可转 GO。
