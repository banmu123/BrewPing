//! 产品化就绪检测：通用状态机 + 可注入的就绪策略（移植自 Phase 3 Spike）。
//!
//! 关键边界（任务第四节）：OpenCode 特定的 "Ask anything" / bracketed paste / busy 词
//! **不写在本通用层**，由 `opencode_adapter::OpenCodeReadyPolicy` 通过 `ReadyPolicy` 注入。
//! 通用层只做：进程退出优先 → 策略判定 → 空屏 Starting → 其余 Unknown。

use super::terminal_screen::ScreenSnapshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReadyState {
    Starting,
    ReadyForInput,
    Busy,
    Unknown,
    Exited,
    Failed,
}

impl ReadyState {
    /// 前端展示用稳定字符串（事件名/状态字段统一）。
    pub fn as_str(&self) -> &'static str {
        match self {
            ReadyState::Starting => "starting",
            ReadyState::ReadyForInput => "readyForInput",
            ReadyState::Busy => "busy",
            ReadyState::Unknown => "unknown",
            ReadyState::Exited => "exited",
            ReadyState::Failed => "failed",
        }
    }
}

/// 进程侧最小事实（由 controller 从子进程状态提供）。
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessFacts {
    pub alive: bool,
    pub exit_code: Option<u32>,
}

/// 就绪判定策略。由具体 Agent Adapter 实现；通用 detector 不内置任何 Agent 语义。
pub trait ReadyPolicy: Send + Sync {
    /// 给定当前屏幕快照，返回该 Agent 是否已就绪 / 忙碌；None = 无法判定（→ Unknown）。
    fn classify(&self, snap: &ScreenSnapshot) -> Option<ReadyState>;
}

/// 无策略（默认）：所有非空屏幕都判 Unknown。用于尚未接入 Agent 语义的场景。
pub struct NoopReadyPolicy;
impl ReadyPolicy for NoopReadyPolicy {
    fn classify(&self, _snap: &ScreenSnapshot) -> Option<ReadyState> {
        None
    }
}

/// 通用就绪检测器，无内部状态、纯函数式，便于确定性测试。
pub struct ReadyDetector {
    policy: Box<dyn ReadyPolicy>,
}

impl ReadyDetector {
    pub fn new(policy: Box<dyn ReadyPolicy>) -> Self {
        Self { policy }
    }

    /// 判定顺序：Exited（进程退出优先）→ 策略 → Starting（空屏）→ Unknown。
    pub fn evaluate(&self, snap: &ScreenSnapshot, proc: ProcessFacts) -> ReadyState {
        if !proc.alive {
            return ReadyState::Exited;
        }
        if let Some(s) = self.policy.classify(snap) {
            // 策略不能覆盖终态语义（防止 Adapter 误报 Exited/Failed 造成终态矛盾）。
            return match s {
                ReadyState::ReadyForInput | ReadyState::Busy | ReadyState::Unknown => s,
                _ => ReadyState::Unknown,
            };
        }
        if snap.text.trim().is_empty() {
            ReadyState::Starting
        } else {
            ReadyState::Unknown
        }
    }
}
