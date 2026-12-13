//! ReadyDetector：仅依据「当前屏幕快照」判断 Agent 是否等待用户输入（独立 Spike）。
//!
//! 修复 Phase 2 已证明的缺陷：原始输出出现 `Ask anything` 可能被清屏/重绘覆盖，
//! 因此本检测器**只接受 ScreenSnapshot**，不接触原始字节流。
//! 真实 OpenCode v2.3.2（OpenTUI）特征：alternate screen + bracketed paste + `Ask anything…`
//! 提示 + 输入框区域；本检测器把这些作为联合信号，而非单一文本。

use crate::terminal_screen::ScreenSnapshot;

/// OpenCode 就绪提示（真实屏幕显示为 `Ask anything…`，省略号是 U+2026）。
/// 用「Ask anything」子串匹配，兼容旧 Swift 与真实 TUI。
const READY_MARKER: &str = "ask anything";

/// 表示「正在处理任务/思考」的屏幕特征（出现这些则不判定 Ready）。
const BUSY_MARKERS: &[&str] = &[
    "thinking",
    "working",
    "generating",
    "processing…",
    "esc to interrupt",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadyState {
    /// 会话已启动，尚未观察到就绪屏幕。
    Starting,
    /// 当前屏幕处于等待用户输入状态。
    ReadyForInput,
    /// Agent 正在处理任务（屏幕显示忙碌特征，或输入框已有用户输入且未提交）。
    Busy,
    /// 无法从当前屏幕判定（如空屏幕、未知 TUI）。
    Unknown,
    /// 子进程已退出。
    Exited,
    /// 会话失败（ spawn/读取错误等，由上层写入）。
    Failed,
}

/// 进程侧输入（与屏幕无关的最小事实），由 ProcessSupervisor 提供。
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessFacts {
    pub alive: bool,
    /// 退出码；alive=false 时有效。
    pub exit_code: Option<u32>,
}

/// 就绪检测器。无状态判定：给定当前快照与进程事实，输出唯一状态。
/// 这样可确定性单测，且不受历史输出污染。
pub struct ReadyDetector;

impl ReadyDetector {
    pub fn new() -> Self {
        Self
    }

    /// 根据当前屏幕快照判定状态。
    ///
    /// 判定顺序（重要）：
    /// 1. 进程已退出 → Exited（优先，避免用残留屏幕误判 Ready）。
    /// 2. 屏幕有忙碌特征 → Busy。
    /// 3. 屏幕有就绪标记 → ReadyForInput（可叠加 alternate_screen/bracketed 作为可信度，但不强制，兼容非 alternate TUI）。
    /// 4. 屏幕非空但无可识别标记 → Unknown。
    /// 5. 空屏幕 → Starting（尚未渲染）。
    pub fn evaluate(&self, snap: &ScreenSnapshot, proc: ProcessFacts) -> ReadyState {
        if !proc.alive {
            return ReadyState::Exited;
        }

        let text_lower = snap.text.to_lowercase();

        // 忙碌特征优先于就绪标记：TUI 重绘瞬间可能同时残留二者，忙碌态更安全。
        if BUSY_MARKERS.iter().any(|m| text_lower.contains(m)) {
            return ReadyState::Busy;
        }

        if text_lower.contains(READY_MARKER) {
            return ReadyState::ReadyForInput;
        }

        // 输入框已有用户输入（光标所在行非标记行且屏幕含输入回显特征）时，保守判 Busy
        // —— 这是 Phase 2 oc2 观察到的「写入后状态变化」；本检测不把它当 Ready。
        if snap.bracketed_paste && snap.cursor_col > 0 && !snap.text.trim().is_empty() {
            // 无 READY_MARKER 但处于 bracketed paste 且有内容：可能用户输入中，未知业务态。
            return ReadyState::Unknown;
        }

        if snap.text.trim().is_empty() {
            ReadyState::Starting
        } else {
            ReadyState::Unknown
        }
    }

    /// 失败态由上层显式注入（spawn/读取错误），非屏幕可判定。
    pub fn failed() -> ReadyState {
        ReadyState::Failed
    }
}

impl Default for ReadyDetector {
    fn default() -> Self {
        Self::new()
    }
}
