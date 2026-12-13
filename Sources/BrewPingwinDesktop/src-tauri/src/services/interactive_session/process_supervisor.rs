//! 产品化进程树终止器（移植自 Phase 3 Spike platform）。
//!
//! 职责边界：portable-pty 负责 PTY/子进程创建读写；本模块负责进程树终止。
//! - Unix：用权威 pgid（tcgetpgrp）→ SIGTERM 进程组 → 等 → 超时 SIGKILL 进程组。
//! - Windows：Job Object 尚未实现，保持 Failed 占位；交互式功能在 Windows 默认关闭。
//!
//! 重要限制（任务第八阶段）：同一进程组的清理 ≠ 能清理所有主动 setsid 脱离的后代。
//! 对脱离进程组的后代，本实现**不追踪、不误杀无关进程**，显式记录为已知限制。
//! 不依赖内核 SIGHUP 副作用作为唯一保证。

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminateOutcome {
    Graceful,
    Forced,
    AlreadyExited,
    Failed,
    /// 平台不支持交互式终止（Windows：Job Object 未实现）。
    UnsupportedPlatform,
}

#[derive(Clone, Copy, Debug)]
pub struct TerminateConfig {
    pub graceful_wait: Duration,
    pub forced_wait: Duration,
    pub poll_interval: Duration,
}

impl Default for TerminateConfig {
    fn default() -> Self {
        Self {
            graceful_wait: Duration::from_millis(800),
            forced_wait: Duration::from_millis(600),
            poll_interval: Duration::from_millis(10),
        }
    }
}

/// 进程存活判定回调（由 controller 提供，基于其持有的 Child）。
type AliveFn = Box<dyn Fn() -> bool + Send + Sync>;

/// 进程树终止器。持有 pgid（Unix）与存活回调；不持有 Child，避免重复 wait。
pub struct ProcessSupervisor {
    /// Unix 进程组 id；Windows 为 0（不可用）。
    pgid: i32,
    alive: Option<AliveFn>,
    cfg: TerminateConfig,
    /// 本 supervisor 是否已执行过终止（幂等）。
    terminated: bool,
}

impl ProcessSupervisor {
    /// Unix：从权威 pgid 构造。
    #[cfg(unix)]
    pub fn new_unix(pgid: i32, cfg: TerminateConfig) -> Self {
        Self {
            pgid,
            alive: None,
            cfg,
            terminated: false,
        }
    }

    /// 注入存活回调（controller 在拿到 Child 后设置）。
    pub fn with_alive_check(mut self, f: AliveFn) -> Self {
        self.alive = Some(f);
        self
    }

    /// Windows：平台不支持占位。
    #[cfg(windows)]
    pub fn new_unsupported(cfg: TerminateConfig) -> Self {
        Self {
            pgid: 0,
            alive: None,
            cfg,
            terminated: false,
        }
    }

    /// macOS/Linux 之外的 Unix 也按 Unix 处理（测试环境）。
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn new_unsupported(_cfg: TerminateConfig) -> Self {
        Self {
            pgid: 0,
            alive: None,
            cfg: TerminateConfig::default(),
            terminated: false,
        }
    }

    fn still_alive(&self) -> bool {
        self.alive.as_ref().map(|f| f()).unwrap_or(false)
    }

    /// 完整终止序列。幂等：已终止返回 AlreadyExited。
    pub fn terminate(&mut self) -> TerminateOutcome {
        if self.terminated {
            return TerminateOutcome::AlreadyExited;
        }
        self.terminated = true;

        #[cfg(windows)]
        {
            return TerminateOutcome::UnsupportedPlatform;
        }
        #[cfg(not(windows))]
        {
            if !self.still_alive() {
                return TerminateOutcome::AlreadyExited;
            }
            // 1) 优雅：SIGTERM 到整个进程组。
            if !signal_group(self.pgid, libc::SIGTERM) {
                return TerminateOutcome::Failed;
            }
            // 2) 等待优雅退出。
            if wait_until_dead(&self.alive, self.cfg.graceful_wait, self.cfg.poll_interval) {
                return TerminateOutcome::Graceful;
            }
            // 3) 超时：SIGKILL 整个进程组。
            if !signal_group(self.pgid, libc::SIGKILL) {
                return TerminateOutcome::Failed;
            }
            // 4) 等待强制退出。
            if wait_until_dead(&self.alive, self.cfg.forced_wait, self.cfg.poll_interval) {
                TerminateOutcome::Forced
            } else {
                TerminateOutcome::Failed
            }
        }
    }
}

#[cfg(unix)]
fn signal_group(pgid: i32, sig: libc::c_int) -> bool {
    if pgid <= 0 {
        return false;
    }
    unsafe { libc::kill(-pgid, sig) == 0 }
}

#[cfg(unix)]
fn wait_until_dead(alive: &Option<AliveFn>, timeout: Duration, poll: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let is_alive = alive.as_ref().map(|f| f()).unwrap_or(false);
        if !is_alive {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(poll);
    }
}

/// 供 controller 用：等待子进程退出并回收（非取消路径），带超时轮询。
pub fn wait_exit_timeout<F: Fn() -> bool>(alive: F, timeout: Duration, poll: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !alive() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(poll);
    }
}
