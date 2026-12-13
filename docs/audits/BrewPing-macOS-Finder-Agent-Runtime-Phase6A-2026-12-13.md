# BrewPing Phase 6A — macOS Finder Agent Runtime Resolution

日期：2026-12-13　分支：`fix/macos-finder-agent-runtime-20261213`
Worktree：`../BrewPing-finder-agent-runtime-20261213`（独立）

> 证据等级：`[代码]` / `[单测]` / `[集成]` / `[CI]` / `[原生构建]` / `[Finder GUI]` / `[真机]`。
> 未达到的等级不冒充。

## 1. Git 基线与提交

- 基线：`feature/tauri-macos-product-readiness-20261213` = `7b343f7`（未改 main、未动 Phase 2-4 worktree）
- 本阶段提交：见文末 `git log`（改动集中在 `agent_discovery.rs` / `command_runner.rs` / `opencode_adapter.rs` + 本文档）

## 2. 根因

`get_version()` 直接用 `Command::new(path)` 执行版本探测，**没有注入** GUI 解析后的 PATH。
Finder/LaunchServices 启动的进程只有 `/usr/bin:/bin:…`，`#!/usr/bin/env node` 的 Codex shim
因此报 `env: node: No such file or directory`，而这段错误文本又被 `extract_version` 当成版本号返回。

实际执行路径（headless）此前已注入 `extra_path_dirs`，但**探测与执行不是同一份 PATH**，
且探测没有超时、没有区分「没装」与「装了但运行时缺失」。

## 3. PATH 解析策略（`runtime_path_env`）

顺序（前者优先）：

1. 当前进程 PATH 中已有项（保留，不覆盖）
2. NVM **default 版本** 的 `bin`（`~/.nvm/alias/default` 存在且对应版本目录存在时）
3. `/opt/homebrew/bin`（Apple Silicon）
4. `/usr/local/bin`（Intel Homebrew / 手工安装）
5. `/opt/local/bin`（MacPorts，本机不存在时被过滤）
6. `~/.local/bin`
7. `~/.opencode/bin`、`~/.bun/bin`
8. Volta `~/.volta/bin`；fnm `~/.fnm/aliases/default/bin` 与
   `~/Library/Application Support/fnm/aliases/default/bin`；mise `~/.local/share/mise/shims`
9. 其余 NVM 版本目录（semver 降序）

规则：

- 按**目录**去重、顺序确定（`merge_path_dirs` 纯函数）；
- 只保留**实际存在且可搜索**（`mode & 0o111`）的目录；
- 不执行任何 shell 初始化脚本（不 `source ~/.zshrc`），Finder 启动可预测；
- 探测与执行共用同一函数：`get_version()`、`command_runner` 的 headless spawn、
  交互式 PTY 的 `CommandBuilder` 全部改为 `runtime_path_env()`。

## 4. NVM / Node 发现策略

- 根目录：`NVM_DIR` → `~/.nvm`（不跑 `nvm` shell 函数）；
- 默认版本：读 `~/.nvm/alias/default`，只接受**纯 semver**（`lts/*` 等复合别名忽略）；
- 多版本：default 优先，其余 semver 降序（`ordered_nvm_version_dirs`，已有单测覆盖）；
- **本机真实情况**：`alias/default` 指向 `22.12.0`，但 `versions/node` 只有 `v22.23.x`（别名已过期）
  → 解析不到 default，退回 semver 降序；同时 `/opt/homebrew/bin/node` 存在，最终由 Homebrew 命中。
  这是"别名过期"的真实边界，已在报告记录，不静默假设。

## 5. Agent 探测结果的数据语义

`AgentEntry` / `AgentEntryApi` 新增（`serde(skip_serializing_if=Option::is_none)`，老客户端可忽略）：

- `runtime_available: Option<bool>`
- `diagnostic: Option<String>`（脱敏，不含路径/环境变量/凭据）

规则：

- 有版本 → `version=实际版本`、`runtime_available=true`；
- 无版本但 node 可用 → `version=null`、`runtime_available=true`、`diagnostic=版本探测失败`；
- 无版本且 node 缺失 → `version=null`、`runtime_available=false`、
  `diagnostic="Node.js runtime not found in GUI environment"`；
- **绝不**把 `env: node: ...` 之类错误文本写进 `version`；
- 未安装的 Agent 不输出这两个字段。

iOS / Android 客户端未引用这两个字段（`grep` 无命中），新增字段为向后兼容扩展；
`version: null` 原本就是合法值（未安装时就是 null）。

## 6. 自动化测试

新增 7 例（`agent_discovery::tests`，均使用临时目录 + mock 脚本，不调用真实模型）：

| 用例 | 断言 |
|---|---|
| TC-6A-01 | PATH 已有 Node 目录时去重，不重复追加 |
| TC-6A-02 | Finder 式精简 PATH 下补上存在目录、剔除不存在目录 |
| TC-6A-03 | NVM 多版本时 default 别名优先，其余 semver 降序 |
| TC-6A-04 | Node 缺失时 shim 的错误文本**不会**变成版本号，`runtime_available=false` |
| TC-6A-05 | PATH 补上 node 后，同一 shim 能探测出 `0.44.0` |
| TC-6A-06 | 探测超时有界（sleep 5s 的脚本，200ms 预算内返回，且 <2s） |
| TC-6A-07 | 非版本输出（permission denied）被拒绝 |

全量：`cargo test --locked` **407 passed / 0 failed**（400 → 407）；
`cargo check --all-targets` 通过；`npm ci` / `tsc --noEmit` / `npm run build` 通过。
`cargo fmt --check` 对**本次修改的文件**通过；全仓仍存在基线未格式化的无关差异（未顺手改）。

## 7. Finder / LaunchServices 实测

方法：构建 `.app` → 临时在 Info.plist 注入 `LSEnvironment`（隔离 `BREWPING_HOME=/tmp/bp-6a`、
`BREWPING_PORT=18895`）→ `open -n` 真实 LaunchServices 启动 → 用测试 home 的配对令牌
调用 `GET /api/agents`。

| 项 | Phase 5（修复前） | 本阶段（修复后） |
|---|---|---|
| OpenCode | `1.18.11` | `1.18.11`，`runtime_available=true` |
| Codex CLI | `version="env: node: No such file or directory"` | **`version="0.153.4"`**，`runtime_available=true` |
| Claude Code / pi | 未安装 | 未安装（`version=null`，无新字段） |

其它实测：

- `GET /api/status` = online；`deviceId` 退出重启前后一致（`bp_mac_affcc8fd`）；
- 托盘「退出」→ 进程归 0、18895 端口关闭；重启后检测结果稳定；
- 未向真实 Codex/OpenCode 发送任何模型任务（仅 `--version` 探测）。

## 8. 未验证 / 已知边界

1. **真实 Codex 执行**（非 `--version`）未跑：按约束不发送模型任务；执行路径与探测共用
   `runtime_path_env()` 属 `[代码]` 级证据，未做真实任务验证；
2. NVM 默认别名过期（`22.12.0` 不存在）时依赖 Homebrew 命中；若用户机器两者都没有，
   `runtime_available=false` + 诊断文案，属预期降级；
3. `lts/*` 等复合别名无法静态解析（文档记录，未实现 shell 解析）；
4. Bonjour：本阶段未单独抓包验证（Phase 5 有 `mDNS broadcasting started` 日志证据）；
5. iOS / Android 真机未联调（只做了 API 契约的静态检查）；
6. `cargo fmt --check` 全仓仍有基线差异（非本阶段引入）。

## 9. 结论

**GO（限 Phase 6A 范围：Agent Runtime Discovery）**。

- Finder 启动下 Codex 已能拿到真实版本，错误文本不再冒充版本号；
- 探测与执行共用同一份 PATH，有超时与诊断语义，有 7 例自动化测试；
- 不影响 headless / Windows（Windows 分支走原 PATH 注入逻辑，`runtime_path_env` 在 Windows
  只做去重+存在性过滤，不改变原有 npm/scoop 目录来源）。

发布（签名/公证/DMG/Updater）不在本阶段范围，状态仍为 BLOCKED（见 Phase 5 报告）。
