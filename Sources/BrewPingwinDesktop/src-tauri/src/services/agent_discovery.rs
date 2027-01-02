use crate::services::proc::hide_console;
use serde::Serialize;
use std::path::PathBuf;
use std::process::Command;

/// Agent definition from the static catalog.
#[derive(Debug, Clone)]
pub struct AgentDefinition {
    pub id: &'static str,
    pub name: &'static str,
    pub command: &'static str,
    pub version_args: &'static [&'static str],
}

/// Discovered agent with runtime information.
/// Internal representation keeps the executable path for terminal execution.
#[derive(Debug, Clone)]
pub struct AgentEntry {
    pub id: String,
    pub name: String,
    pub installed: bool,
    pub active: bool,
    pub executable: Option<String>,
    pub version: Option<String>,
    /// 运行时（Node 等）是否可用：版本探测失败时用于区分「没装」与「装了但跑不起来」。
    /// `None` = 未做运行时判定（例如未安装的 Agent）。
    pub runtime_available: Option<bool>,
    /// 给用户看的脱敏诊断（不含路径细节/环境变量），例如 Node 运行时缺失。
    pub diagnostic: Option<String>,
}

/// Serializable version for API responses (matches macOS/iOS AgentEntry schema).
#[derive(Debug, Clone, Serialize)]
pub struct AgentEntryApi {
    pub id: String,
    pub name: String,
    pub installed: bool,
    pub active: bool,
    pub executable: bool,
    pub version: Option<String>,
    /// 运行时是否可用；老客户端忽略该字段即可（向后兼容）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_available: Option<bool>,
    /// 脱敏诊断（不包含真实环境变量/凭据）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    /// 用户选定的工作目录；`null` = 未指定（跟随进程当前目录）。
    /// 由 `http_server::handle_agents` / `handle_discovery_refresh` 与 `lib.rs`
    /// 的 Tauri command 从 `WorkdirPrefs` 填充，`From<&AgentEntry>` 保持 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
}

impl From<&AgentEntry> for AgentEntryApi {
    fn from(entry: &AgentEntry) -> Self {
        Self {
            id: entry.id.clone(),
            name: entry.name.clone(),
            installed: entry.installed,
            active: entry.active,
            executable: entry.installed,
            version: entry.version.clone(),
            runtime_available: entry.runtime_available,
            diagnostic: entry.diagnostic.clone(),
            workdir: None,
        }
    }
}

/// Static agent catalog matching macOS Desktop.
const CATALOG: &[AgentDefinition] = &[
    AgentDefinition {
        id: "opencode",
        name: "OpenCode",
        command: "opencode",
        version_args: &["--version"],
    },
    AgentDefinition {
        id: "claude-code",
        name: "Claude Code",
        command: "claude",
        version_args: &["--version"],
    },
    AgentDefinition {
        id: "codex",
        name: "Codex CLI",
        command: "codex",
        version_args: &["--version"],
    },
    AgentDefinition {
        id: "pi",
        name: "pi",
        command: "pi",
        version_args: &["--version"],
    },
];

/// Discover all agents in the catalog.
pub fn discover() -> Vec<AgentEntry> {
    CATALOG.iter().map(|def| discover_one(def)).collect()
}

/// Discover a single agent: locate executable and get version.
fn discover_one(def: &AgentDefinition) -> AgentEntry {
    match locate_command(def.command) {
        Some(path) => {
            let version = get_version(&path, def.version_args);
            // 二进制存在但版本探测失败：区分「Node 运行时缺失」与「其它探测失败」，
            // 绝不能把 `env: node: No such file...` 当成版本号。
            let (runtime_available, diagnostic) =
                classify_probe(version.is_some(), node_runtime_available());
            AgentEntry {
                id: def.id.to_string(),
                name: def.name.to_string(),
                installed: true,
                active: true,
                executable: Some(path),
                version,
                runtime_available,
                diagnostic,
            }
        }
        None => AgentEntry {
            id: def.id.to_string(),
            name: def.name.to_string(),
            installed: false,
            active: false,
            executable: None,
            version: None,
            runtime_available: None,
            diagnostic: None,
        },
    }
}

/// Locate a command on the system PATH.
///
/// On Windows, also checks npm global bin directory for .cmd files.
/// On macOS, searches a **conventional** PATH first (Homebrew / nvm default /
/// `~/.local/bin` …) —— GUI 进程从 Finder 启动时只有 `/usr/bin:/bin:…`，
/// 终端里能用的 CLI 在 App 里会全部"未安装"。
///
/// `pub(crate)`：设置页的环境检测 / 安装引导（`env_setup`）复用同一套定位规则，
/// 保证「检测到」与「执行时用同一个可执行文件」永远一致。
pub(crate) fn locate_command(command: &str) -> Option<String> {
    // Phase 1: PATH search. macOS 走「注入后的 PATH」，与 Swift
    // `SystemCommand.locate(command:)`（which + conventionalSearchPaths）同义。
    if let Some(path) = which_with_augmented_path(command) {
        return Some(path);
    }

    // Phase 2: Check npm global prefix (for tools installed via npm -g)
    if let Some(npm_path) = find_npm_global_command(command) {
        return Some(npm_path);
    }

    // Phase 3: NVM 管理的 node 目录（刚经 NVM 装完 node / npm -g 时，
    // 本进程的 PATH 还是旧的，但版本目录里已经有可执行文件了）
    if let Some(nvm_path) = find_in_nvm_dirs(command) {
        return Some(nvm_path);
    }

    // Phase 4: Check common install locations
    if let Some(local_path) = check_common_locations(command) {
        return Some(local_path);
    }

    None
}

/// 用「注入后的 PATH」做 which 搜索。
///
/// macOS：`conventionalSearchPaths` 在前、进程 PATH 在后 —— 与 Swift 完全一致
/// （交互 shell 里 `.zshrc` 的 `nvm use default` 会把 default 版本插到 PATH 最前，
/// 所以 nvm default 的 bin 必须排在 Homebrew 之前）。
fn which_with_augmented_path(command: &str) -> Option<String> {
    #[cfg(windows)]
    {
        which::which(command)
            .ok()
            .map(|p| p.to_string_lossy().to_string())
    }
    #[cfg(not(windows))]
    {
        let additions = extra_path_dirs();
        let current = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
        let merged = if additions.is_empty() {
            current
        } else {
            format!("{}:{}", additions.join(":"), current)
        };
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
        which::which_in(command, Some(merged), cwd)
            .ok()
            .map(|p| p.to_string_lossy().to_string())
    }
}

/// Find a command in npm's global bin directory.
fn find_npm_global_command(command: &str) -> Option<String> {
    let mut cmd = Command::new("npm");
    cmd.args(["config", "get", "prefix"]);
    // npm 在 Windows 上是 npm.cmd → 不加标志会弹黑框
    hide_console(&mut cmd);
    let output = cmd.output().ok()?;
    let prefix = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if prefix.is_empty() {
        return None;
    }

    let candidates: Vec<String> = if cfg!(windows) {
        vec![
            format!("{}\\{}\\{}.cmd", prefix, "node_modules\\.bin", command),
            format!("{}\\{}\\{}.exe", prefix, "node_modules\\.bin", command),
            format!("{}\\{}", prefix, command),
        ]
    } else {
        vec![format!("{}/bin/{}", prefix, command)]
    };

    for candidate in &candidates {
        if std::path::Path::new(candidate).exists() {
            return Some(candidate.clone());
        }
    }
    None
}

/// Check common installation locations.
fn check_common_locations(command: &str) -> Option<String> {
    let home = dirs::home_dir()?;
    let candidates: Vec<String> = if cfg!(windows) {
        let local_app = std::env::var("LOCALAPPDATA").ok()?;
        let app_data = std::env::var("APPDATA").ok()?;
        vec![
            format!("{}\\Programs\\{}\\{}.exe", local_app, command, command),
            format!("{}\\npm\\{}.cmd", app_data, command),
            format!("{}\\.local\\bin\\{}.exe", home.display(), command),
            format!("{}\\scoop\\shims\\{}.exe", home.display(), command),
        ]
    } else {
        vec![
            format!("{}/.local/bin/{}", home.display(), command),
            format!("/usr/local/bin/{}", command),
            format!("/opt/homebrew/bin/{}", command),
        ]
    };

    for candidate in &candidates {
        if std::path::Path::new(candidate).exists() {
            return Some(candidate.clone());
        }
    }
    None
}

/// 版本探测超时：GUI 启动路径上不能被一个卡住的 CLI 拖死。
const VERSION_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// 去重用的键：Windows 大小写不敏感、分隔符统一；Unix 原样。
/// 只用于比较，**不替换**实际返回的路径（保留原始字符串）。
fn path_key(p: &std::path::Path) -> String {
    #[cfg(windows)]
    {
        p.to_string_lossy().replace('/', "\\").to_lowercase()
    }
    #[cfg(not(windows))]
    {
        p.to_string_lossy().to_string()
    }
}

/// 合并 PATH：`extra` 在前、`base` 在后，按目录去重且保序。
///
/// ★ 跨平台：必须用 `std::env::split_paths` 解析，**不能** `base.split(':')` ——
/// Windows 的 `C:\Program Files\nodejs;C:\...` 会被盘符冒号切碎。
/// 内部用 PathBuf/OsString，避免为拼接做 lossy UTF-8 转换。
pub(crate) fn merge_path_entries(
    extra: &[std::path::PathBuf],
    base: &std::ffi::OsStr,
) -> Vec<std::path::PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for dir in extra.iter().cloned().chain(std::env::split_paths(base)) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if seen.insert(path_key(&dir)) {
            out.push(dir);
        }
    }
    out
}

/// GUI 进程真正使用的 PATH（OsString，交给子进程时不做编码转换）。
///
/// 组成：`extra_path_dirs()`（nvm default bin → Homebrew → … → 其它 nvm 版本）
/// 在前，当前进程 PATH 在后；只保留**实际存在的目录**。
/// 不执行任何 shell 初始化脚本，因此 Finder 启动也可预测。
pub(crate) fn runtime_path_env() -> std::ffi::OsString {
    let base =
        std::env::var_os("PATH").unwrap_or_else(|| std::ffi::OsString::from("/usr/bin:/bin"));
    let extra: Vec<std::path::PathBuf> = extra_path_dirs().into_iter().map(Into::into).collect();
    build_runtime_path(&extra, &base, |p| p.is_dir() && dir_is_searchable(p))
}

/// 纯函数版：合并 + 去重 + 只保留 `keep` 认可的目录，用 `join_paths` 拼回。
/// 测试可注入临时目录与自己的存在性判定，不依赖真实环境。
pub(crate) fn build_runtime_path(
    extra: &[std::path::PathBuf],
    base: &std::ffi::OsStr,
    keep: impl Fn(&std::path::Path) -> bool,
) -> std::ffi::OsString {
    let filtered: Vec<std::path::PathBuf> = merge_path_entries(extra, base)
        .into_iter()
        .filter(|dir| keep(dir))
        .collect();
    // join_paths 在某个条目内部含分隔符时会失败：此时退回 base，至少不产生坏 PATH。
    std::env::join_paths(filtered).unwrap_or_else(|_| base.to_os_string())
}

#[cfg(unix)]
fn dir_is_searchable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(windows)]
fn dir_is_searchable(p: &std::path::Path) -> bool {
    p.is_dir()
}

/// 单条流最多读多少字节：防止某个 CLI 疯狂打日志把内存打爆。
const MAX_PROBE_STREAM_BYTES: u64 = 16 * 1024;

/// 用带超时的 `spawn` 跑探测命令，返回 `(是否成功退出, 合并输出)`。
///
/// - stdout/stderr 各由独立线程读取，**边跑边读**，避免管道写满导致子进程卡死；
/// - 每条流最多读 16KiB（超出丢弃，不影响版本解析）；
/// - 超时 / 读线程异常 → kill + wait，绝不无限等待；非 0 退出码不算成功。
fn run_with_timeout(
    program: &str,
    args: &[&str],
    path_env: Option<&std::ffi::OsStr>,
    timeout: std::time::Duration,
) -> Option<(bool, String)> {
    use std::io::Read;
    use std::process::Stdio;
    let mut cmd = Command::new(program);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(path) = path_env {
        cmd.env("PATH", path);
    }
    hide_console(&mut cmd);
    let mut child = cmd.spawn().ok()?;

    let read_bounded = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(p) = pipe {
                let _ = p.take(MAX_PROBE_STREAM_BYTES).read_to_end(&mut buf);
            }
            buf
        })
    };
    let out_thread = read_bounded(
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let err_thread = read_bounded(
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );

    let deadline = std::time::Instant::now() + timeout;
    let success = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return None; // 超时：按探测失败处理，绝不阻塞 GUI
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return None;
            }
        }
    };

    let mut out = String::from_utf8_lossy(&out_thread.join().unwrap_or_default()).to_string();
    out.push_str(&String::from_utf8_lossy(
        &err_thread.join().unwrap_or_default(),
    ));
    Some((success, out.trim().to_string()))
}

/// 判断探测输出是不是「运行时缺失」类错误（不能当版本号）。
fn looks_like_runtime_error(raw: &str) -> bool {
    let lower = raw.to_lowercase();
    lower.contains("no such file or directory")
        || lower.contains("command not found")
        || lower.contains("not found")
        || lower.starts_with("env:")
        || lower.contains("cannot find module")
}

/// 用指定 PATH 探测版本（测试可直接注入 PATH）。
pub(crate) fn probe_version_with_path(
    path: &str,
    args: &[&str],
    path_env: &std::ffi::OsStr,
    timeout: std::time::Duration,
) -> Option<String> {
    let (success, raw) = run_with_timeout(path, args, Some(path_env), timeout)?;
    // 非 0 退出码不能算探测成功（CLI 失败时也常打印一些文本）。
    if !success || looks_like_runtime_error(&raw) {
        return None;
    }
    let version = extract_version(&raw);
    // 纯错误文本（无数字）也不当版本号
    if !version.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(version)
}

/// Get version string from a command.
///
/// `pub(crate)`：供 `env_setup` 的环境检测复用（同一定位、同一版本提取规则）。
///
/// ★ Phase 6A：必须用 **GUI 解析后的 PATH** 执行，否则 `#!/usr/bin/env node`
/// 的 shim（Codex CLI）会报 `env: node: No such file or directory`。
pub(crate) fn get_version(path: &str, args: &[&str]) -> Option<String> {
    probe_version_with_path(path, args, &runtime_path_env(), VERSION_PROBE_TIMEOUT)
}

/// 探测结果分类（纯函数，便于断言语义）。
///
/// - 有版本 → runtime 可用，无诊断；
/// - 无版本但 node 在 → runtime 可用，诊断"探测失败"（不把错误文本当版本）；
/// - 无版本且 node 缺失 → runtime 不可用，明确提示 Node 缺失。
pub(crate) fn classify_probe(
    has_version: bool,
    node_available: bool,
) -> (Option<bool>, Option<String>) {
    if has_version {
        (Some(true), None)
    } else if node_available {
        (
            Some(true),
            Some(
                "version probe failed (runtime present, command did not report a version)"
                    .to_string(),
            ),
        )
    } else {
        (
            Some(false),
            Some("Node.js runtime not found in GUI environment".to_string()),
        )
    }
}

/// Node 运行时是否可用（用同一份 GUI PATH 探测）。
pub(crate) fn node_runtime_available() -> bool {
    let path_env = runtime_path_env();
    let Some(node) = which_in_path("node", path_env.as_os_str()) else {
        return false;
    };
    probe_version_with_path(&node, &["--version"], &path_env, VERSION_PROBE_TIMEOUT).is_some()
}

fn which_in_path(command: &str, path_env: &std::ffi::OsStr) -> Option<String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    which::which_in(command, Some(path_env.to_os_string()), cwd)
        .ok()
        .map(|p| p.to_string_lossy().to_string())
}

/// Extract a clean version string from raw command output.
fn extract_version(raw: &str) -> String {
    // Take the first line
    let first_line = raw.lines().next().unwrap_or(raw);
    // Try to find a version pattern like X.Y.Z
    let chars = first_line.char_indices().collect::<Vec<_>>();
    for (i, c) in chars.iter() {
        if c.is_ascii_digit() {
            let rest = &first_line[*i..];
            // 版本体 = 数字与点；一旦出现 `-` / `+`（pre-release / build metadata），
            // 其后允许字母数字，直到空格、换行或其它分隔符为止。
            // 例：`1.2.3-beta.1` → 全量保留；`1.2.3+build5 (sha abc)` → 到空格为止。
            let mut end = 0usize;
            let mut in_suffix = false;
            for (idx, ch) in rest.char_indices() {
                let allowed = if ch.is_ascii_digit() || ch == '.' {
                    true
                } else if ch == '-' || ch == '+' {
                    in_suffix = true;
                    true
                } else if in_suffix && ch.is_ascii_alphanumeric() {
                    true
                } else {
                    false
                };
                if !allowed {
                    break;
                }
                end = idx + ch.len_utf8();
            }
            if end > 0 {
                return rest[..end].to_string();
            }
        }
    }
    first_line.to_string()
}

// ─── NVM / PATH 辅助（设置页「环境与 CLI」区块共用）────────────────────────────

/// nvm 的安装根目录。
///
/// - Windows：`NVM_HOME` env → 注册表（HKCU/HKLM）→ `nvm root` 输出；
/// - macOS/Linux：`NVM_DIR` env → `~/.nvm`（官方 install.sh 的默认位置）。
///
/// 刚在本会话里装完 NVM 时，进程 env 与 PATH 都不会刷新，必须落回磁盘探测；
/// `nvm root` 是最后兜底（要 spawn 一个进程，代价最高）。
pub(crate) fn nvm_home() -> Option<String> {
    let env_var = if cfg!(windows) { "NVM_HOME" } else { "NVM_DIR" };
    if let Ok(home) = std::env::var(env_var) {
        if !home.trim().is_empty() {
            return Some(home.trim().to_string());
        }
    }
    platform_nvm_home()
}

/// 平台兜底探测（不读 env）。
#[cfg(not(windows))]
fn platform_nvm_home() -> Option<String> {
    // 官方 install.sh 把 nvm 装在 ~/.nvm，即使没 source 过也一定在磁盘上
    let dir = dirs::home_dir()?.join(".nvm");
    dir.is_dir().then(|| dir.to_string_lossy().to_string())
}

#[cfg(windows)]
fn platform_nvm_home() -> Option<String> {
    for (root, sub) in [
        (winreg::enums::HKEY_CURRENT_USER, "Environment"),
        (
            winreg::enums::HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
    ] {
        if let Ok(key) = winreg::RegKey::predef(root).open_subkey(sub) {
            if let Ok::<String, _>(home) = key.get_value("NVM_HOME") {
                if !home.trim().is_empty() {
                    return Some(home.trim().to_string());
                }
            }
        }
    }
    parse_nvm_root_output(&run_capture("nvm", &["root"]))
}

/// nvm 的活动版本目录。**仅 nvm-windows 有这个概念**
/// （`NVM_SYMLINK`，默认 `C:\Program Files\nodejs`）；
/// macOS 的 nvm 是 shell 函数 + PATH 前缀，没有 symlink。
#[cfg(windows)]
pub(crate) fn nvm_symlink() -> Option<String> {
    if let Ok(dir) = std::env::var("NVM_SYMLINK") {
        if !dir.trim().is_empty() {
            return Some(dir.trim().to_string());
        }
    }
    for (root, sub) in [
        (winreg::enums::HKEY_CURRENT_USER, "Environment"),
        (
            winreg::enums::HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
    ] {
        if let Ok(key) = winreg::RegKey::predef(root).open_subkey(sub) {
            if let Ok::<String, _>(dir) = key.get_value("NVM_SYMLINK") {
                if !dir.trim().is_empty() {
                    return Some(dir.trim().to_string());
                }
            }
        }
    }
    None
}

#[cfg(not(windows))]
pub(crate) fn nvm_symlink() -> Option<String> {
    None
}

/// 解析 `nvm root` 的输出（`Current Root: D:\programs\nvm`）。
fn parse_nvm_root_output(output: &str) -> Option<String> {
    for line in output.lines() {
        if let Some(rest) = line.trim().strip_prefix("Current Root:") {
            let dir = rest.trim();
            if !dir.is_empty() {
                return Some(dir.to_string());
            }
        }
    }
    None
}

/// nvm 管理的各 node 版本目录，名称降序（新版本在前）。
///
/// - Windows：`%NVM_HOME%\v*`（每个版本目录里直接是 `node.exe`）；
/// - macOS：`~/.nvm/versions/node/v*`（每个版本目录下还有 `bin/`）。
pub(crate) fn nvm_version_dirs() -> Vec<String> {
    let Some(home) = nvm_home() else {
        return Vec::new();
    };
    #[cfg(not(windows))]
    let root = std::path::Path::new(&home).join("versions").join("node");
    #[cfg(windows)]
    let root = PathBuf::from(&home);

    let mut dirs: Vec<(String, String)> = std::fs::read_dir(&root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            // 两端都用 v 前缀（v22.14.0）；`node` / `latest` 之类别名目录跳过
            if name.starts_with('v') && name[1..].chars().next().is_some_and(|c| c.is_ascii_digit())
            {
                Some((name, entry.path().to_string_lossy().to_string()))
            } else {
                None
            }
        })
        .collect();
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    dirs.into_iter().map(|(_, path)| path).collect()
}

/// nvm 目录下查找某个命令。
///
/// - Windows：`<版本目录>\<command>.cmd|.exe|<command>`；
/// - macOS：`<版本目录>/bin/<command>`（nvm 的可执行文件在 `bin/` 下）。
fn find_in_nvm_dirs(command: &str) -> Option<String> {
    let mut dirs = Vec::new();
    if let Some(symlink) = nvm_symlink() {
        dirs.push(symlink);
    }
    dirs.extend(nvm_version_dirs());
    if let Some(home) = nvm_home() {
        dirs.push(home);
    }
    for dir in dirs {
        #[cfg(windows)]
        let candidates = [
            format!(r"{dir}\{command}.cmd"),
            format!(r"{dir}\{command}.exe"),
            format!(r"{dir}\{command}"),
        ];
        #[cfg(not(windows))]
        let candidates = [format!("{dir}/bin/{command}")];

        for candidate in candidates {
            if std::path::Path::new(&candidate).exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// spawn 子进程时应注入的额外 PATH 目录（排重、过滤空串）。
///
/// 本进程 PATH 过期（刚装完 NVM/CLI、或 GUI 从 Dock 启动）时，靠它保证
/// 「终端里能用 ⇒ App 里也能用」。
pub(crate) fn extra_path_dirs() -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();

    #[cfg(not(windows))]
    {
        // ★ macOS：与 Swift `SystemCommand.conventionalSearchPaths()` 同一套顺序。
        // 注意这里**不跑** `npm config get prefix`：该函数会在每次 locate 时被调用，
        // spawn 一个 node 进程（数百毫秒）会把启动探测拖成秒级；
        // npm 全局目录由 locate_command 的 Phase 2 单独处理。
        dirs.extend(conventional_search_paths());
    }

    #[cfg(windows)]
    {
        if let Some(home) = dirs::home_dir() {
            dirs.push(format!(r"{}\.local\bin", home.display()));
            dirs.push(format!(r"{}\scoop\shims", home.display()));
        }
        if let Ok(app_data) = std::env::var("APPDATA") {
            dirs.push(format!(r"{app_data}\npm"));
        }
        if let Some(symlink) = nvm_symlink() {
            dirs.push(symlink);
        }
        dirs.extend(nvm_version_dirs());
        if let Some(home) = nvm_home() {
            dirs.push(home);
        }
    }

    let mut seen = std::collections::HashSet::new();
    dirs.into_iter()
        .filter(|d| !d.trim().is_empty() && seen.insert(d.clone()))
        .collect()
}

// ─── macOS 常规搜索路径 ──────────────────────────────────────────────────────

/// 与 Swift `SystemCommand.conventionalSearchPaths()` **逐条对齐**的目录顺序。
///
/// 顺序敏感的原因：GUI 进程的 PATH 必须与用户的终端一致。交互 shell 里
/// `.zshrc` 的 `nvm use default` 会把 default 版本的 bin 插到 PATH 最前，
/// 所以 nvm default 的 bin 要排第一，其次 Homebrew，再是其余 nvm 版本。
///
/// 实测反例（Swift 注释里的真实事故）：Homebrew Cask 装的 claude-code 2.1.71
/// 曾压过 nvm 里的 2.1.261（终端实际使用后者）。
#[cfg(not(windows))]
pub(crate) fn conventional_search_paths() -> Vec<String> {
    let home = dirs::home_dir().unwrap_or_default();
    let nvm_dir = nvm_home()
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".nvm"));
    let versions_dir = nvm_dir.join("versions").join("node");

    let default_alias = std::fs::read_to_string(nvm_dir.join("alias").join("default"))
        .ok()
        .and_then(|raw| sanitized_default_alias(&raw));

    let names = dir_names(&versions_dir);
    let ordered = ordered_nvm_version_dirs(&names, default_alias.as_deref());

    let mut default_bin: Option<String> = None;
    let mut other_bins: Vec<String> = Vec::new();
    for name in ordered {
        let bin = versions_dir.join(&name).join("bin");
        if !bin.is_dir() {
            continue;
        }
        let bin = bin.to_string_lossy().to_string();
        match &default_bin {
            None if default_alias
                .as_deref()
                .is_some_and(|alias| name.trim_start_matches('v') == alias) =>
            {
                default_bin = Some(bin)
            }
            _ => other_bins.push(bin),
        }
    }

    let mut paths: Vec<String> = Vec::new();
    if let Some(bin) = default_bin {
        paths.push(bin); // 终端语义：nvm default 的工具优先
    }
    for p in [
        "/opt/homebrew/bin", // Apple Silicon Homebrew
        "/usr/local/bin",    // Intel Homebrew / 手工安装
    ] {
        paths.push(p.to_string());
    }
    paths.push(
        home.join(".local")
            .join("bin")
            .to_string_lossy()
            .to_string(),
    );
    // 其它 Node / CLI 生态的官方安装位置：
    // - `~/.opencode/bin`：opencode 自己的安装脚本装在这里（不是 npm 全局）
    // - `~/.bun/bin`：bun 的全局 bin
    // - volta / fnm（用户可能用它装过 CLI）
    for p in [
        home.join(".opencode").join("bin"),
        home.join(".bun").join("bin"),
        home.join(".volta").join("bin"),
        home.join(".fnm")
            .join("aliases")
            .join("default")
            .join("bin"),
        home.join("Library")
            .join("Application Support")
            .join("fnm")
            .join("aliases")
            .join("default")
            .join("bin"),
    ] {
        paths.push(p.to_string_lossy().to_string());
    }
    paths.extend(other_bins);

    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|p| !p.trim().is_empty() && seen.insert(p.clone()))
        .collect()
}

/// 目录下的条目名（不存在时返回空）。
#[cfg(not(windows))]
fn dir_names(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect()
}

/// 纯函数：nvm 版本目录名 → semver 三元组（`v22.14.0` / `22.14.0` 都认）。
pub(crate) fn node_version_components(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.trim().trim_start_matches('v');
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    Some((
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ))
}

/// 纯函数：`~/.nvm/alias/default` 的内容 → 纯数字版本（`22.12.0`）。
///
/// 复合别名（`lts/hydrogen`、`iojs`）返回 None —— 它们只能由 shell 内的
/// `nvm use` 解析，静态 PATH 排序处理不了。
pub(crate) fn sanitized_default_alias(raw: &str) -> Option<String> {
    let mut alias = raw.trim();
    if alias.is_empty() {
        return None;
    }
    alias = alias.strip_prefix('v').unwrap_or(alias);
    node_version_components(alias).map(|_| alias.to_string())
}

/// 纯函数：nvm 版本目录名 → PATH 追加顺序。
/// default 别名版本排最前，其余 semver 降序；无法解析的目录名垫底。
pub(crate) fn ordered_nvm_version_dirs(
    contents: &[String],
    default_version: Option<&str>,
) -> Vec<String> {
    let mut parsed: Vec<((u32, u32, u32), String)> = Vec::new();
    let mut unparsed: Vec<String> = Vec::new();
    for name in contents {
        match node_version_components(name) {
            Some(c) => parsed.push((c, name.clone())),
            None => unparsed.push(name.clone()),
        }
    }
    parsed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut names: Vec<String> = parsed.into_iter().map(|(_, n)| n).collect();
    if let Some(default) = default_version {
        if let Some(idx) = names
            .iter()
            .position(|n| n.trim_start_matches('v') == default)
        {
            let hit = names.remove(idx);
            names.insert(0, hit);
        }
    }
    names.extend(unparsed);
    names
}

/// 目录里的静态定义（名称 + CLI 命令名），供 `env_setup` 组装安装规格。
pub(crate) fn catalog_definition(agent_id: &str) -> Option<(&'static str, &'static str)> {
    CATALOG
        .iter()
        .find(|def| def.id == agent_id)
        .map(|def| (def.name, def.command))
}

/// 捕获式运行一个命令（stdout+stderr 合并、trim），失败返回 None。
pub(crate) fn run_capture(program: &str, args: &[&str]) -> String {
    let mut cmd = Command::new(program);
    cmd.args(args);
    // 供 nvm / 环境检测复用，同样不能弹窗
    hide_console(&mut cmd);
    cmd.output()
        .map(|out| {
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            text.trim().to_string()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    // TC-AD-01  版本号提取：常见 semver 形态
    #[test]
    fn extract_version_parses_semver() {
        assert_eq!(extract_version("1.2.3"), "1.2.3");
        assert_eq!(extract_version("opencode 1.2.3"), "1.2.3");
        assert_eq!(extract_version("v0.10.4"), "0.10.4");
        assert_eq!(extract_version("1.2.3-beta.1"), "1.2.3-beta.1");
        assert_eq!(extract_version("1.2.3+build5 (sha abc)"), "1.2.3+build5");
        assert_eq!(extract_version("1.2.3\nsecond line"), "1.2.3");
    }

    // TC-AD-02  边界：无数字 / 空串 / 多行，回退到首行
    #[test]
    fn extract_version_falls_back_to_first_line() {
        assert_eq!(extract_version("no digits here"), "no digits here");
        assert_eq!(extract_version("a\nb"), "a");
        assert_eq!(extract_version(""), "");
    }

    // TC-AD-03  目录完整性：id 唯一且全部映射
    #[test]
    fn discover_returns_full_catalog_with_unique_ids() {
        let agents = discover();
        assert_eq!(agents.len(), CATALOG.len());
        let mut ids: Vec<&str> = agents.iter().map(|a| a.id.as_str()).collect();
        ids.sort();
        let mut dedup = ids.clone();
        dedup.dedup();
        assert_eq!(ids.len(), dedup.len(), "agent id 必须唯一");
        assert!(agents.iter().any(|a| a.id == "opencode"));
        assert!(agents.iter().any(|a| a.id == "claude-code"));
        assert!(agents.iter().any(|a| a.id == "codex"));
        assert!(agents.iter().any(|a| a.id == "pi"));
    }

    // TC-AD-04  一致性：installed 与 executable 必须同时成立或同时缺失
    #[test]
    fn installed_implies_executable_path() {
        for a in discover() {
            if a.installed {
                assert!(
                    a.executable.is_some(),
                    "{} installed 但 executable 为空",
                    a.id
                );
            } else {
                assert!(
                    a.executable.is_none(),
                    "{} 未安装却带 executable 路径",
                    a.id
                );
            }
        }
    }

    // TC-AD-05  API 投影：executable 必须是布尔且等于 installed（对齐移动端契约）
    #[test]
    fn api_projection_reports_executable_as_bool() {
        let installed = AgentEntry {
            id: "opencode".into(),
            name: "OpenCode".into(),
            installed: true,
            active: true,
            executable: Some("C:/npm/opencode.cmd".into()),
            version: Some("1.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        };
        let api = AgentEntryApi::from(&installed);
        assert!(api.executable);
        assert_eq!(api.version.as_deref(), Some("1.0.0"));

        let missing = AgentEntry {
            id: "pi".into(),
            name: "pi".into(),
            installed: false,
            executable: None,
            version: None,
            ..installed.clone()
        };
        let api = AgentEntryApi::from(&missing);
        assert!(!api.executable, "未安装时 executable 必须为 false");
        assert!(api.version.is_none());
    }

    // TC-AD-06  序列化契约：字段名必须与前端 types.ts 完全一致
    #[test]
    fn api_entry_serializes_with_expected_keys() {
        let api = AgentEntryApi::from(&AgentEntry {
            id: "codex".into(),
            name: "Codex CLI".into(),
            installed: true,
            active: false,
            executable: Some("codex".into()),
            version: Some("2.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        });
        let v = serde_json::to_value(&api).unwrap();
        for key in ["id", "name", "installed", "active", "executable", "version"] {
            assert!(v.get(key).is_some(), "缺少字段 {key}");
        }
        assert!(
            v["executable"].is_boolean(),
            "executable 必须是布尔，不能是路径字符串"
        );
    }

    // TC-AD-07  `nvm root` 输出解析（nvm-windows 可装在自定义位置，如 D:\programs\nvm）
    #[test]
    fn parse_nvm_root_output_extracts_dir() {
        assert_eq!(
            parse_nvm_root_output("Current Root: D:\\programs\\nvm"),
            Some("D:\\programs\\nvm".to_string())
        );
        assert_eq!(
            parse_nvm_root_output("\r\nCurrent Root: C:\\Users\\czk\\AppData\\Roaming\\nvm\r\n\r\nNVM_SYMLINK - C:\\Program Files\\nodejs"),
            Some("C:\\Users\\czk\\AppData\\Roaming\\nvm".to_string()),
            "必须取 Current Root: 后的目录，不被后续行干扰"
        );
        assert_eq!(parse_nvm_root_output("nvm 1.2.2"), None);
        assert_eq!(parse_nvm_root_output(""), None);
    }

    // TC-AD-08  semver 解析：v 前缀 / 裸版本 / 非 semver 别名
    #[test]
    fn node_version_components_parses_semver_only() {
        assert_eq!(node_version_components("v22.14.0"), Some((22, 14, 0)));
        assert_eq!(node_version_components("18.20.3"), Some((18, 20, 3)));
        assert_eq!(node_version_components("lts"), None);
        assert_eq!(node_version_components("lts/hydrogen"), None);
        assert_eq!(node_version_components("22.14"), None);
        assert_eq!(node_version_components(""), None);
    }

    // TC-AD-09  nvm default 别名：只接受可静态比较的数字版本
    #[test]
    fn default_alias_only_accepts_numeric_versions() {
        assert_eq!(
            sanitized_default_alias("v22.12.0\n"),
            Some("22.12.0".into())
        );
        assert_eq!(sanitized_default_alias("22.12.0"), Some("22.12.0".into()));
        assert_eq!(sanitized_default_alias("lts/hydrogen"), None);
        assert_eq!(sanitized_default_alias("  "), None);
    }

    // TC-AD-10  ★ PATH 顺序：default 版本排最前，其余 semver 降序，别名目录垫底
    #[test]
    fn ordered_nvm_dirs_puts_default_first() {
        let contents = vec![
            "v18.20.3".to_string(),
            "v22.14.0".to_string(),
            "v20.11.1".to_string(),
            "latest".to_string(),
        ];
        assert_eq!(
            ordered_nvm_version_dirs(&contents, Some("20.11.1")),
            vec!["v20.11.1", "v22.14.0", "v18.20.3", "latest"],
            "default 必须第一（终端语义），其余降序，不可解析的垫底"
        );
        // 无 default 别名：纯降序
        assert_eq!(
            ordered_nvm_version_dirs(&contents, None),
            vec!["v22.14.0", "v20.11.1", "v18.20.3", "latest"]
        );
        // default 指向不存在的版本：不 panic，仍按降序
        assert_eq!(
            ordered_nvm_version_dirs(&contents, Some("99.0.0")),
            vec!["v22.14.0", "v20.11.1", "v18.20.3", "latest"]
        );
    }

    // TC-AD-11  ★ macOS 常规路径必须包含 Homebrew 与 ~/.local/bin
    //   （Finder 启动的 GUI 进程 PATH 里没有这两处，漏了就"未安装"）
    #[cfg(not(windows))]
    #[test]
    fn conventional_paths_cover_macos_install_locations() {
        let paths = conventional_search_paths();
        assert!(
            paths.iter().any(|p| p == "/opt/homebrew/bin"),
            "缺 Apple Silicon Homebrew"
        );
        assert!(
            paths.iter().any(|p| p == "/usr/local/bin"),
            "缺 Intel Homebrew"
        );
        let home = dirs::home_dir().unwrap();
        assert!(
            paths.contains(
                &home
                    .join(".local")
                    .join("bin")
                    .to_string_lossy()
                    .to_string()
            ),
            "缺 ~/.local/bin（Claude Code 原生安装位置）"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("aliases/default/bin")),
            "缺 fnm 默认别名 bin"
        );
        // 去重：同一目录不应出现两次（PATH 里重复项会让 which 结果不确定）
        let mut dedup = paths.clone();
        dedup.dedup();
        assert_eq!(dedup.len(), paths.len(), "常规路径不应重复：{paths:?}");
    }

    // ─── Phase 6A：Finder 环境运行时解析 ─────────────────────────────────────

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "brewping-6a-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn write_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    // TC-6A-01  PATH 已包含 Node 目录时不会重复追加（用 split_paths 语义）
    #[test]
    fn merge_path_dedupes_existing_node_dir() {
        let base = std::env::join_paths(["/opt/homebrew/bin", "/usr/bin", "/bin"]).unwrap();
        let extra = vec![
            std::path::PathBuf::from("/opt/homebrew/bin"),
            std::path::PathBuf::from("/usr/bin"),
        ];
        let merged = merge_path_entries(&extra, &base);
        let rendered: Vec<String> = merged
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert_eq!(rendered, vec!["/opt/homebrew/bin", "/usr/bin", "/bin"]);
    }

    // TC-6A-02  Finder 式精简 PATH：补上存在的目录，跳过不存在的。
    //           ⚠️ 跨平台：基准目录同样用真实存在的临时目录（不假设 /usr/bin 在
    //           Windows 存在 —— 旧版断言 rendered.contains("/usr/bin") 在
    //           Windows runner 上必挂，run #201/#202 实证）。
    #[test]
    fn build_runtime_path_adds_only_existing_dirs() {
        let a = tmpdir("exists-a");
        let b = tmpdir("missing-b");
        std::fs::remove_dir_all(&b).unwrap();
        let c = tmpdir("exists-c");
        let extra = vec![a.clone(), b.clone()];
        let base = std::env::join_paths([c.clone()]).unwrap();
        let path = build_runtime_path(&extra, &base, |p| p.is_dir());
        let rendered = path.to_string_lossy().to_string();
        assert!(rendered.starts_with(&a.to_string_lossy().to_string()));
        assert!(rendered.contains(&c.to_string_lossy().to_string()));
        assert!(!rendered.contains(&b.to_string_lossy().to_string()));
    }

    // ─── Phase 6A.1：Windows PATH 语义（只在 Windows runner 真实编译/运行）───

    // TC-6A1-W01  盘符冒号不能被当分隔符
    #[cfg(windows)]
    #[test]
    fn windows_drive_letter_is_not_split() {
        let base = std::ffi::OsStr::new(r"C:\Program Files\nodejs;C:\Windows\System32");
        let merged = merge_path_entries(&[], base);
        assert_eq!(merged.len(), 2, "必须是 2 个目录，而不是被盘符冒号切碎");
        assert_eq!(merged[0].to_string_lossy(), r"C:\Program Files\nodejs");
    }

    // TC-6A1-W02  分号解析 + 空格保留
    #[cfg(windows)]
    #[test]
    fn windows_semicolon_and_spaces_preserved() {
        let base = std::ffi::OsStr::new(r"C:\Program Files\nodejs;C:\Tools\My App");
        let merged = merge_path_entries(&[], base);
        assert_eq!(merged.len(), 2);
        assert!(merged[0].to_string_lossy().contains("Program Files"));
        assert!(merged[1].to_string_lossy().contains("My App"));
    }

    // TC-6A1-W03  多目录拼接（join_paths 回写后仍可正确 split）
    #[cfg(windows)]
    #[test]
    fn windows_join_roundtrip() {
        let extra = vec![
            std::path::PathBuf::from(r"C:\nodejs"),
            std::path::PathBuf::from(r"C:\Users\User\scoop\shims"),
        ];
        let base = std::ffi::OsStr::new(r"C:\Windows\System32;C:\Windows");
        let joined = build_runtime_path(&extra, base, |_| true);
        let parts: Vec<_> = std::env::split_paths(&joined).collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0].to_string_lossy(), r"C:\nodejs");
    }

    // TC-6A1-W04  非 ASCII 用户目录保留
    #[cfg(windows)]
    #[test]
    fn windows_non_ascii_path_preserved() {
        let extra = vec![std::path::PathBuf::from(
            r"C:\Users\张三\AppData\Roaming\npm",
        )];
        let base = std::ffi::OsStr::new(r"C:\Windows\System32");
        let joined = build_runtime_path(&extra, base, |_| true);
        let rendered = joined.to_string_lossy();
        assert!(
            rendered.contains("张三"),
            "非 ASCII 路径不得丢失：{rendered}"
        );
    }

    // TC-6A1-W05  大小写不敏感去重，且保留原始写法
    #[cfg(windows)]
    #[test]
    fn windows_dedupe_is_case_insensitive() {
        let extra = vec![std::path::PathBuf::from(r"C:\Tools\Node")];
        let base = std::ffi::OsStr::new(r"c:\tools\node;C:\Windows");
        let merged = merge_path_entries(&extra, base);
        assert_eq!(merged.len(), 2, "大小写不同应视为同一目录");
        assert_eq!(
            merged[0].to_string_lossy(),
            r"C:\Tools\Node",
            "保留最先出现的原始写法"
        );
    }

    // TC-6A1-W06  原始 PATH 与扩展 PATH 都保留
    #[cfg(windows)]
    #[test]
    fn windows_keeps_original_and_extra() {
        let extra = vec![std::path::PathBuf::from(r"C:\nodejs")];
        let base = std::ffi::OsStr::new(r"C:\Windows\System32");
        let joined = build_runtime_path(&extra, base, |_| true);
        let rendered = joined.to_string_lossy();
        assert!(rendered.contains(r"C:\nodejs"));
        assert!(rendered.contains(r"C:\Windows\System32"));
    }

    // TC-6A1-W07  子进程能拿到有效 PATH（真实 spawn cmd）
    #[cfg(windows)]
    #[test]
    fn windows_child_process_receives_path() {
        use std::process::Command;
        let path = runtime_path_env();
        let out = Command::new("cmd")
            .args(["/C", "echo %PATH%"])
            .env("PATH", &path)
            .output()
            .expect("spawn cmd");
        let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
        assert!(out.status.success());
        assert!(!text.trim().is_empty(), "子进程 PATH 不应为空");
        assert!(text.contains("windows"), "应包含系统目录：{text}");
    }

    // TC-6A1-W08  非 0 退出码不得当作探测成功
    #[cfg(unix)]
    #[test]
    fn non_zero_exit_is_not_success() {
        let dir = tmpdir("exit1");
        let bin = write_script(&dir, "fake", "#!/bin/sh\necho '1.2.3'\nexit 1\n");
        let out = probe_version_with_path(
            &bin.to_string_lossy(),
            &[],
            std::ffi::OsStr::new(&dir.to_string_lossy().to_string()),
            std::time::Duration::from_secs(2),
        );
        assert!(out.is_none(), "退出码非 0 不能返回版本");
    }

    // TC-6A-03  NVM 多版本：default 别名优先，其余 semver 降序
    #[test]
    fn nvm_default_version_wins_over_newer() {
        let names = vec![
            "v18.20.0".to_string(),
            "v20.10.0".to_string(),
            "v22.1.0".to_string(),
        ];
        let ordered = ordered_nvm_version_dirs(&names, Some("20.10.0"));
        assert_eq!(ordered[0], "v20.10.0", "default 别名版本必须排最前");
        assert_eq!(ordered[1], "v22.1.0");
        assert_eq!(ordered[2], "v18.20.0");
    }

    // TC-6A-04  Node 缺失时，shim 的错误文本不得成为版本号
    #[cfg(unix)]
    #[test]
    fn missing_node_never_becomes_version_text() {
        let dir = tmpdir("no-node");
        let codex = write_script(
            &dir,
            "codex",
            "#!/bin/sh\necho 'env: node: No such file or directory'\nexit 127\n",
        );
        let out = probe_version_with_path(
            &codex.to_string_lossy(),
            &["--version"],
            std::ffi::OsStr::new(&dir.to_string_lossy().to_string()), // PATH 里没有 node
            std::time::Duration::from_secs(2),
        );
        assert!(out.is_none(), "错误文本不能当版本号：{out:?}");
        let (runtime, diag) = classify_probe(false, false);
        assert_eq!(runtime, Some(false));
        assert!(diag.unwrap().contains("Node.js runtime not found"));
    }

    // TC-6A-05  PATH 里补上 node 后，同一个 shim 能探测出版本
    #[cfg(unix)]
    #[test]
    fn shim_resolves_with_node_on_path() {
        let dir = tmpdir("with-node");
        write_script(&dir, "node", "#!/bin/sh\necho v22.14.0\n");
        let codex = write_script(
            &dir,
            "codex",
            "#!/bin/sh\nif ! command -v node >/dev/null 2>&1; then echo 'env: node: No such file or directory'; exit 127; fi\necho 'codex-cli 0.44.0'\n",
        );
        let out = probe_version_with_path(
            &codex.to_string_lossy(),
            &["--version"],
            std::ffi::OsStr::new(&dir.to_string_lossy().to_string()),
            std::time::Duration::from_secs(2),
        );
        assert_eq!(out.as_deref(), Some("0.44.0"));
    }

    // TC-6A-06  探测超时必须返回 None 且不阻塞（脚本 sleep 5s，预算 200ms）
    #[cfg(unix)]
    #[test]
    fn probe_timeout_is_bounded() {
        let dir = tmpdir("timeout");
        let slow = write_script(&dir, "slow", "#!/bin/sh\nsleep 5\necho 1.0.0\n");
        let started = std::time::Instant::now();
        let out = probe_version_with_path(
            &slow.to_string_lossy(),
            &[],
            std::ffi::OsStr::new(&dir.to_string_lossy().to_string()),
            std::time::Duration::from_millis(200),
        );
        assert!(out.is_none());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "探测必须在超时后立刻返回，实际 {:?}",
            started.elapsed()
        );
    }

    // TC-6A-07  没有数字的输出（权限错误等）也不当版本号
    #[cfg(unix)]
    #[test]
    fn non_version_output_is_rejected() {
        let dir = tmpdir("no-version");
        let bin = write_script(&dir, "weird", "#!/bin/sh\necho 'permission denied'\n");
        assert!(probe_version_with_path(
            &bin.to_string_lossy(),
            &[],
            std::ffi::OsStr::new(&dir.to_string_lossy().to_string()),
            std::time::Duration::from_secs(2),
        )
        .is_none());
    }

    // TC-AD-12  extra_path_dirs 在 macOS 上也必须非空（否则子进程找不到 CLI）
    #[test]
    fn extra_path_dirs_is_non_empty() {
        assert!(!extra_path_dirs().is_empty(), "extra PATH 不能为空");
    }
}
