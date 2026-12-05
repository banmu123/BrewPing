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
    let (installed, executable, version) = match locate_command(def.command) {
        Some(path) => {
            let ver = get_version(&path, def.version_args);
            (true, Some(path), ver)
        }
        None => (false, None, None),
    };
    AgentEntry {
        id: def.id.to_string(),
        name: def.name.to_string(),
        installed,
        active: installed,
        executable,
        version,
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
        vec![
            format!("{}/bin/{}", prefix, command),
        ]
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

/// Get version string from a command.
///
/// `pub(crate)`：供 `env_setup` 的环境检测复用（同一定位、同一版本提取规则）。
pub(crate) fn get_version(path: &str, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(path);
    cmd.args(args);
    // 启动时 discover() 会对每个 agent 调一次 —— 这里不加标志就是「打开应用满屏 cmd」
    hide_console(&mut cmd);
    let output = cmd.output().ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let raw = if !stdout.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if raw.is_empty() {
        return None;
    }
    Some(extract_version(raw))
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
    let root = std::path::Path::new(&home)
        .join("versions")
        .join("node");
    #[cfg(windows)]
    let root = PathBuf::from(&home);

    let mut dirs: Vec<(String, String)> = std::fs::read_dir(&root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            // 两端都用 v 前缀（v22.14.0）；`node` / `latest` 之类别名目录跳过
            if name.starts_with('v') && name[1..].chars().next().is_some_and(|c| c.is_ascii_digit()) {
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
    paths.push(home.join(".local").join("bin").to_string_lossy().to_string());
    // 其它 Node / CLI 生态的官方安装位置：
    // - `~/.opencode/bin`：opencode 自己的安装脚本装在这里（不是 npm 全局）
    // - `~/.bun/bin`：bun 的全局 bin
    // - volta / fnm（用户可能用它装过 CLI）
    for p in [
        home.join(".opencode").join("bin"),
        home.join(".bun").join("bin"),
        home.join(".volta").join("bin"),
        home.join(".fnm").join("aliases").join("default").join("bin"),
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
                assert!(a.executable.is_some(), "{} installed 但 executable 为空", a.id);
            } else {
                assert!(a.executable.is_none(), "{} 未安装却带 executable 路径", a.id);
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
        });
        let v = serde_json::to_value(&api).unwrap();
        for key in ["id", "name", "installed", "active", "executable", "version"] {
            assert!(v.get(key).is_some(), "缺少字段 {key}");
        }
        assert!(v["executable"].is_boolean(), "executable 必须是布尔，不能是路径字符串");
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
        assert_eq!(sanitized_default_alias("v22.12.0\n"), Some("22.12.0".into()));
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
        assert!(paths.iter().any(|p| p == "/opt/homebrew/bin"), "缺 Apple Silicon Homebrew");
        assert!(paths.iter().any(|p| p == "/usr/local/bin"), "缺 Intel Homebrew");
        let home = dirs::home_dir().unwrap();
        assert!(
            paths.contains(&home.join(".local").join("bin").to_string_lossy().to_string()),
            "缺 ~/.local/bin（Claude Code 原生安装位置）"
        );
        assert!(paths.iter().any(|p| p.ends_with("aliases/default/bin")), "缺 fnm 默认别名 bin");
        // 去重：同一目录不应出现两次（PATH 里重复项会让 which 结果不确定）
        let mut dedup = paths.clone();
        dedup.dedup();
        assert_eq!(dedup.len(), paths.len(), "常规路径不应重复：{paths:?}");
    }

    // TC-AD-12  extra_path_dirs 在 macOS 上也必须非空（否则子进程找不到 CLI）
    #[test]
    fn extra_path_dirs_is_non_empty() {
        assert!(!extra_path_dirs().is_empty(), "extra PATH 不能为空");
    }
}
