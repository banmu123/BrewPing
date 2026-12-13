//! OpenCode 交互适配层：只负责 OpenCode 的交互式启动与协议语义。
//!
//! 边界：
//! - "Ask anything" 就绪判定、busy 词、bracketed paste、快捷键 —— 全部在这里，
//!   不进入通用 PtySessionController / ReadyDetector。
//! - 启动命令由**后端**根据 agent_discovery 的可执行路径构建；前端不能指定可执行文件、
//!   不能指定 shell 命令、不能传任意参数。
//! - Mock 闭环：仅当后端进程环境变量 `BREWPING_PTY_MOCK_BINARY` 存在时，
//!   用该内置 mock 替代 opencode（前端无法设置该变量）；用于 Phase 4 端到端测试。

use super::ready_detector::{ReadyPolicy, ReadyState};
use super::terminal_screen::ScreenSnapshot;
use portable_pty::CommandBuilder;

/// OpenCode 就绪提示（真实 TUI 为 `Ask anything…`）。
const READY_MARKER: &str = "ask anything";
/// 忙碌特征（与 Phase 3 Spike 一致）。
const BUSY_MARKERS: &[&str] = &[
    "thinking",
    "working",
    "generating",
    "processing…",
    "esc to interrupt",
];

/// OpenCode 就绪策略：实现 ReadyPolicy。只依据当前屏幕快照。
pub struct OpenCodeReadyPolicy;
impl ReadyPolicy for OpenCodeReadyPolicy {
    fn classify(&self, snap: &ScreenSnapshot) -> Option<ReadyState> {
        let lower = snap.text.to_lowercase();
        if BUSY_MARKERS.iter().any(|m| lower.contains(m)) {
            return Some(ReadyState::Busy);
        }
        if lower.contains(READY_MARKER) {
            return Some(ReadyState::ReadyForInput);
        }
        if snap.bracketed_paste && snap.cursor_col > 0 && !snap.text.trim().is_empty() {
            return Some(ReadyState::Unknown);
        }
        None
    }
}

/// 交互式启动规格：后端构建，前端零输入。
pub struct LaunchSpec {
    pub command: CommandBuilder,
    pub label: &'static str,
}

/// 构建 OpenCode 交互式启动命令。
///
/// - `mock_mode`：仅由后端根据环境变量决定；为 true 时启动内置 mock（不带任何模型任务）。
/// - `opencode_path`：来自 agent_discovery 的已验证可执行路径；mock 模式下忽略。
///
/// 注意：交互式启动**不附带任何用户文本**（不触发模型调用）；用户消息在会话就绪后
/// 通过 write_opencode_input 单独写入，由用户显式提交。
pub fn build_interactive_launch(
    opencode_path: Option<&str>,
    mock_mode: bool,
) -> Result<LaunchSpec, String> {
    let mut cmd = if mock_mode {
        let mock = std::env::var("BREWPING_PTY_MOCK_BINARY")
            .map_err(|_| "mock binary not configured".to_string())?;
        // 安全：路径来自后端进程环境变量（启动 injected），非前端 IPC 参数。
        // 仅传固定参数 "tui"（mock 的交互模式），不传任意用户输入。
        let mut c = CommandBuilder::new(mock);
        c.arg("tui");
        c
    } else {
        let path = opencode_path
            .map(str::to_string)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| "opencode executable not found — install OpenCode first".to_string())?;
        // 安全：直接以绝对路径启动，不经过 shell，不拼接任何字符串命令。
        CommandBuilder::new(path)
    };
    cmd.env("TERM", "xterm-256color");
    // 与 headless / 版本探测共用同一份 GUI PATH：TUI 内部若 spawn node 子进程，
    // 也能在 Finder 启动的环境下解析到运行时。
    cmd.env("PATH", crate::services::agent_discovery::runtime_path_env());
    Ok(LaunchSpec {
        command: cmd,
        label: if mock_mode { "mock-tui" } else { "opencode" },
    })
}

/// 后端是否启用 mock 模式（前端不可设置）。
pub fn mock_mode_enabled() -> bool {
    std::env::var_os("BREWPING_PTY_MOCK_BINARY").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::interactive_session::terminal_screen::TerminalScreen;

    #[test]
    fn policy_ready_and_busy() {
        let mut s = TerminalScreen::new(40, 120);
        s.process(b"Ask anything\xe2\x80\xa6 \"prompt\"");
        let p = OpenCodeReadyPolicy;
        assert_eq!(p.classify(&s.snapshot()), Some(ReadyState::ReadyForInput));
        s.process(b"\x1b[2J\x1b[Hthinking...");
        assert_eq!(p.classify(&s.snapshot()), Some(ReadyState::Busy));
    }

    #[test]
    fn no_path_no_mock_is_error() {
        // 未启用 mock、无路径 → 明确错误（不静默回退、不接受任意路径）。
        let r = build_interactive_launch(None, false);
        assert!(r.is_err());
    }
}
