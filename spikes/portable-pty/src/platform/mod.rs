//! 平台进程树终止抽象（独立 Spike，非产品代码）。
//!
//! 设计边界：
//! - portable-pty 负责创建 PTY 与子进程，不负责进程树终止；
//! - 进程树终止由本 trait 承担，Unix 用进程组信号，Windows 用 Job Object；
//! - 两套实现不能互相假设语义一致。

use std::time::Duration;

/// 终止结果，供上层状态机消费。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminateOutcome {
    /// 优雅终止成功（进程在超时前自行退出）。
    Graceful,
    /// 优雅终止超时后强制终止成功。
    Forced,
    /// 进程此前已退出（无需终止）。
    AlreadyExited,
    /// 终止失败（信号发送失败 / 平台不支持 / 无法确认回收）。
    Failed,
}

/// 终止配置：短超时、可注入，避免不可预测的长时间 sleep。
#[derive(Clone, Copy, Debug)]
pub struct TerminateConfig {
    pub graceful_wait: Duration,
    pub forced_wait: Duration,
    pub poll_interval: Duration,
}

impl Default for TerminateConfig {
    fn default() -> Self {
        Self {
            graceful_wait: Duration::from_millis(300),
            forced_wait: Duration::from_millis(500),
            poll_interval: Duration::from_millis(10),
        }
    }
}

/// 进程树终止器接口。平台实现见 unix.rs / windows.rs。
pub trait ProcessTreeTerminator {
    /// 完整终止序列：优雅 → 等超时 → 强制 → 回收。
    /// 默认实现退化两步；Unix 覆盖为精确序列（见 unix.rs）。
    fn terminate_full(&mut self, _cfg: &TerminateConfig) -> TerminateOutcome {
        let g = self.terminate_graceful();
        if matches!(
            g,
            TerminateOutcome::Graceful | TerminateOutcome::AlreadyExited
        ) {
            g
        } else {
            self.terminate_force()
        }
    }

    /// 优雅终止整棵进程树（Unix: SIGTERM 进程组；Windows: Job Object 设置关闭）。
    fn terminate_graceful(&self) -> TerminateOutcome;

    /// 强制终止整棵进程树（Unix: SIGKILL 进程组；Windows: TerminateJobObject）。
    fn terminate_force(&self) -> TerminateOutcome;

    /// 主进程是否仍存活（回收前检查，避免重复 wait）。
    fn main_alive(&mut self) -> bool;

    /// 回收主进程退出码（幂等；重复调用返回同一值）。
    fn reap(&mut self) -> Option<u32>;

    /// 平台标识（用于报告与测试断言）。
    fn platform_name(&self) -> &'static str;
}

#[cfg(unix)]
pub mod unix;
#[cfg(unix)]
pub use unix::UnixProcessTreeTerminator;

// Windows 模块是纯 Rust 契约（无 Win32 调用），在所有平台编译，便于 macOS 上验证接口与证据边界。
pub mod windows;
pub use windows::WindowsProcessTreeTerminator;
