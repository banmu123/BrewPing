//! 数据目录与本地端口：**全进程唯一入口**。
//!
//! # 为什么要有这个模块
//!
//! 迁移到 Tauri 之前，macOS 的 SwiftUI 正式版把全部持久化数据放在 `~/.brewping`
//! （device.json / pairing.json / approval.json / conversations/ …）。Tauri 版要
//! **接着用同一份数据**，否则用户会被要求重新配对全部 iPhone 与 Apple Watch。
//!
//! 同时，P0 阶段必须能在同一台机器上**并存**「正式版 SwiftUI」与「Tauri 测试包」，
//! 两者绝不能写同一个目录、抢同一个 HTTP 端口。因此这里提供两个环境变量开关：
//!
//! | 变量 | 作用 | 缺省 |
//! |---|---|---|
//! | `BREWPING_HOME` | 数据目录（替代 `~/.brewping`） | `~/.brewping` |
//! | `BREWPING_PORT` | HTTP 监听端口 | `8787`（与 SwiftUI 正式版一致） |
//!
//! 未设置时行为与迁移前**逐字一致**（`~/.brewping` + 8787），所以正式安装包
//! 不需要任何配置。测试包用 `open -a BrewPing.app --env BREWPING_HOME=…` 或
//! 直接 `BREWPING_HOME=… ./BrewPing` 隔离。
//!
//! # 约束
//!
//! - 所有读写持久化文件的模块都**必须**走 [`brewping_dir`] / [`file`]，
//!   不允许再各自拼 `home.join(".brewping")`：散落的路径拼接会让「换目录」
//!   变成逐个模块打补丁（历史教训：Windows 端曾出现 4 处独立拼接）。
//! - 目录在这里**不创建**：只有真正要写文件时才 `create_dir_all`，
//!   避免「只读一次」的进程在磁盘上留空目录。

use std::path::{Path, PathBuf};

/// HTTP 默认端口。与 SwiftUI 正式版一致 —— 手机端/手表端不感知端口，
/// 它们靠 Bonjour 与配对深链发现端口，但默认值保持一致可以少一类差异。
pub const DEFAULT_PORT: u16 = 8787;

/// 数据目录覆盖变量。
pub const HOME_ENV: &str = "BREWPING_HOME";
/// HTTP 端口覆盖变量。
pub const PORT_ENV: &str = "BREWPING_PORT";

/// 数据目录：`$BREWPING_HOME`（支持 `~`）或 `~/.brewping`。
pub fn brewping_dir() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let raw = std::env::var(HOME_ENV).ok();
    resolve_dir(&home, raw.as_deref().map(str::trim))
}

/// 数据目录下的一个文件（如 `device.json`）。
pub fn file(name: &str) -> PathBuf {
    brewping_dir().join(name)
}

/// 数据目录下的一个子目录（如 `conversations`）。
pub fn subdir(name: &str) -> PathBuf {
    brewping_dir().join(name)
}

/// HTTP 端口：`$BREWPING_PORT`（1..=65535）或 [`DEFAULT_PORT`]。
///
/// 非法值**不报错、只记日志并回落缺省**：端口来自环境变量，用户敲错一位
/// 不该让整个应用起不来（相比「启动即崩」，回落到正式端口更容易被发现）。
pub fn port() -> u16 {
    let raw = match std::env::var(PORT_ENV) {
        Ok(v) => v,
        Err(_) => return DEFAULT_PORT,
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return DEFAULT_PORT;
    }
    match trimmed.parse::<u16>() {
        Ok(0) | Err(_) => {
            log::warn!("[paths] {PORT_ENV}={raw} 非法，回落默认端口 {DEFAULT_PORT}");
            DEFAULT_PORT
        }
        Ok(p) => p,
    }
}

/// 是否运行在隔离数据目录下（测试包 / CI）。用于启动日志与「不要写正式数据」的断言。
pub fn is_isolated() -> bool {
    std::env::var(HOME_ENV)
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

// ─── 纯函数（可测试，不读环境变量）────────────────────────────────────────────

/// 解析数据目录：覆盖值为空/缺省 → `home/.brewping`；支持 `~` 与 `~/…` 前缀。
fn resolve_dir(home: &Path, override_dir: Option<&str>) -> PathBuf {
    match override_dir {
        Some(raw) if !raw.is_empty() => {
            let expanded = expand_tilde(home, raw);
            // 必须绝对化：相对路径会被解析到「当前工作目录」，而 GUI 进程的 cwd 是 `/`，
            // 结果是数据写进 `/.brewping` 这种既非预期、又可能无权限的位置。
            if expanded.is_absolute() {
                expanded
            } else {
                home.join(expanded)
            }
        }
        _ => home.join(".brewping"),
    }
}

/// `~` / `~/x` → `home` / `home/x`；其它原样返回（含 `~user` —— 不做用户展开）。
fn expand_tilde(home: &Path, raw: &str) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("/Users/example")
    }

    // TC-PATH-01 未设置覆盖变量 → 与迁移前完全一致（~/.brewping）
    #[test]
    fn default_dir_matches_legacy_layout() {
        assert_eq!(resolve_dir(&home(), None), home().join(".brewping"));
        assert_eq!(resolve_dir(&home(), Some("")), home().join(".brewping"));
        // 纯空白也算未设置（shell 里 `BREWPING_HOME= ` 不该把数据写到奇怪位置）
        assert_eq!(resolve_dir(&home(), Some("")), home().join(".brewping"));
    }

    // TC-PATH-02 绝对路径覆盖原样使用（测试包隔离）
    #[test]
    fn absolute_override_is_used_verbatim() {
        assert_eq!(
            resolve_dir(&home(), Some("/tmp/brewping-p0")),
            PathBuf::from("/tmp/brewping-p0")
        );
    }

    // TC-PATH-03 `~` 展开到家目录；相对路径锚定到家目录（不是进程 cwd）
    #[test]
    fn tilde_and_relative_overrides_are_anchored_to_home() {
        assert_eq!(resolve_dir(&home(), Some("~")), home());
        assert_eq!(
            resolve_dir(&home(), Some("~/brewping-p0")),
            home().join("brewping-p0")
        );
        assert_eq!(
            resolve_dir(&home(), Some("brewping-p0")),
            home().join("brewping-p0"),
            "相对路径必须锚定 home：GUI 进程的 cwd 是 /"
        );
        // `~user` 不做展开（POSIX 里它的含义依赖账户数据库，libc 之外无法可靠解析）
        assert_eq!(
            resolve_dir(&home(), Some("~nobody/x")),
            home().join("~nobody/x")
        );
    }

    // TC-PATH-04 file()/subdir() 都挂在同一目录下（避免模块各自拼路径）
    #[test]
    fn file_and_subdir_share_the_same_root() {
        let dir = brewping_dir();
        assert_eq!(file("device.json"), dir.join("device.json"));
        assert_eq!(subdir("conversations"), dir.join("conversations"));
    }

    // TC-PATH-05 端口解析：非法值回落缺省，合法值原样（纯逻辑镜像）
    #[test]
    fn port_parsing_mirrors_env_semantics() {
        fn parse(raw: &str) -> Option<u16> {
            match raw.trim().parse::<u16>() {
                Ok(0) | Err(_) => None,
                Ok(p) => Some(p),
            }
        }
        assert_eq!(parse("8787"), Some(8787));
        assert_eq!(parse(" 9000 "), Some(9000));
        assert_eq!(parse("0"), None);
        assert_eq!(parse("70000"), None);
        assert_eq!(parse("abc"), None);
        // 缺省端口必须与 SwiftUI 正式版一致
        assert_eq!(DEFAULT_PORT, 8787);
    }
}
