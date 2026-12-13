//! Windows 进程树终止抽象（独立 Spike，非产品代码）。
//!
//! ⚠️ 证据等级：本文件只有【A 官方文档 + B 静态设计】；本机 macOS 无 Windows runner，
//! 【C 交叉编译】由 `cargo check --target x86_64-pc-windows-msvc` 覆盖，
//! 【D 原生运行】**未验证**，不得宣称完成。
//!
//! 设计要点（不复制 Unix process group 语义）：
//! - Windows 没有 setsid/进程组信号；终止整树用 Job Object：
//!   CreateJobObjectW + AssignProcessToJobObject + SetInformationJobObject(JobObjectExtendedLimitInformation,
//!   JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE) → 关闭句柄即杀整树；显式 TerminateJobObject 可立即杀。
//! - 子进程必须在创建后**立即**AssignProcessToJobObject（在它 spawn 更多子进程之前），
//!   否则孙进程不进入 Job → 孤儿。portable-pty 的 spawn_command 不暴露句柄传递时机，
//!   产品集成需在 spawn 前后 hook（见报告 F 节），本 Spike 只定义契约。
//! - Ctrl+C 语义：Windows 无终端 SIGINT 广播；GenerateConsoleCtrlEvent 需进程组，
//!   且 ConPTY 会话行为与 Unix 不同 —— CancelSession 一律走 Job Object，不复用 TerminalInput。

use super::{ProcessTreeTerminator, TerminateConfig, TerminateOutcome};

/// Windows Job Object 终止器骨架（仅类型与契约；原生逻辑需 Windows 实现）。
pub struct WindowsProcessTreeTerminator {
    /// 逻辑 job 标识（真实实现为 HANDLE；Spike 不持有裸句柄）。
    job_id: u64,
    reaped: bool,
    exit_code: Option<u32>,
}

impl WindowsProcessTreeTerminator {
    /// 契约：从一个已创建的 Job Object 标识构造。
    pub fn from_job_id(job_id: u64) -> Self {
        Self {
            job_id,
            reaped: false,
            exit_code: None,
        }
    }

    pub fn job_id(&self) -> u64 {
        self.job_id
    }

    /// 契约：把子进程加入 Job 必须在它产生后代之前完成。
    /// 返回是否成功加入（真实实现调用 AssignProcessToJobObject）。
    pub fn assign_child(&self, _child_handle: *mut std::ffi::c_void) -> bool {
        // 原生实现待 Windows runner；此处仅为契约占位。
        false
    }

    /// 契约：完整终止序列（SetInformationJobObject KILL_ON_CLOSE → TerminateJobObject → 回收）。
    pub fn terminate_full(&mut self, _cfg: &TerminateConfig) -> TerminateOutcome {
        TerminateOutcome::Failed // 无原生实现，明确失败而非假装成功
    }
}

impl ProcessTreeTerminator for WindowsProcessTreeTerminator {
    fn terminate_graceful(&self) -> TerminateOutcome {
        // Windows Job Object 无“优雅终止”信号；需向主进程窗口/控制台发 WM_CLOSE 或
        // GenerateConsoleCtrlEvent，这与 Unix SIGTERM 不等价 —— 由产品层决定，Spike 标 Failed。
        TerminateOutcome::Failed
    }

    fn terminate_force(&self) -> TerminateOutcome {
        // 契约占位：真实实现调用 TerminateJobObject(job, 1)。
        TerminateOutcome::Failed
    }

    fn main_alive(&mut self) -> bool {
        !self.reaped
    }

    fn reap(&mut self) -> Option<u32> {
        self.exit_code
    }

    fn platform_name(&self) -> &'static str {
        "windows"
    }
}
