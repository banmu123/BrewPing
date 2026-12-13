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
    /// 取消进行中（重复点击）——**不是**成功，前端应保持"正在停止"。
    InProgress,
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

    /// 完整终止序列。
    ///
    /// 语义修正（Phase 5）：
    /// - `terminated` **只在实际成功结束后**置位；首次信号失败时保持 false，
    ///   允许重试 —— 不再"第一次就假装 AlreadyExited"。
    /// - 存活判定用「leader 或进程组内仍有进程」，leader 退出 ≠ 组已清空。
    /// - 结束后**再次确认**进程组消失；仍在 → `Failed`（绝不谎报 Cancelled）。
    pub fn terminate(&mut self) -> TerminateOutcome {
        if self.terminated {
            return TerminateOutcome::AlreadyExited;
        }

        #[cfg(windows)]
        {
            return TerminateOutcome::UnsupportedPlatform;
        }
        #[cfg(not(windows))]
        {
            if !self.group_alive() {
                self.terminated = true;
                return TerminateOutcome::AlreadyExited;
            }
            // 安全闸门：绝不能对自己所在的进程组发信号（会杀掉 App 本身）。
            if self.pgid <= 1 || self.pgid == unsafe { libc::getpgrp() } {
                return TerminateOutcome::Failed;
            }
            // 1) 优雅：SIGTERM 到整个进程组。ESRCH 表示组已消失 → 成功。
            match signal_group(self.pgid, libc::SIGTERM) {
                Ok(()) => {}
                Err(SignalErr::Gone) => {
                    self.terminated = true;
                    return TerminateOutcome::AlreadyExited;
                }
                Err(SignalErr::Other) => return TerminateOutcome::Failed,
            }
            // 2) 等待整组退出（不是只看 leader）。
            if self.wait_group_gone(self.cfg.graceful_wait) {
                self.terminated = true;
                return TerminateOutcome::Graceful;
            }
            // 3) 超时：SIGKILL 整个进程组。
            match signal_group(self.pgid, libc::SIGKILL) {
                Ok(()) => {}
                Err(SignalErr::Gone) => {
                    self.terminated = true;
                    return TerminateOutcome::Graceful;
                }
                Err(SignalErr::Other) => return TerminateOutcome::Failed,
            }
            // 4) 等待强制退出。**必须组内无残留**才算成功。
            if self.wait_group_gone(self.cfg.forced_wait) {
                self.terminated = true;
                TerminateOutcome::Forced
            } else {
                TerminateOutcome::Failed
            }
        }
    }

    /// 进程组是否还有活着的进程（含 leader 尚未回收的情况）。
    ///
    /// `kill(-pgid, 0)`：0 表示"组内至少有一个进程"；EPERM 也表示存在（只是无权限）；
    /// ESRCH 表示组已不存在。leader 的 `try_wait` 单独算，因为僵尸在被回收前
    /// 仍占着 pid（`kill` 对僵尸返回 0，但我们已经 reap 掉了）。
    #[cfg(unix)]
    fn group_alive(&self) -> bool {
        if self.pgid <= 0 {
            return self.still_alive();
        }
        if self.still_alive() {
            return true;
        }
        let rc = unsafe { libc::kill(-self.pgid, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    fn group_alive(&self) -> bool {
        self.still_alive()
    }

    #[cfg(unix)]
    fn wait_group_gone(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !self.group_alive() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(self.cfg.poll_interval);
        }
    }
}

#[cfg(unix)]
enum SignalErr {
    /// 进程组已不存在（ESRCH）——是可接受的"已经结束"。
    Gone,
    /// 其他错误（EPERM 等）：不能当作成功。
    Other,
}

#[cfg(unix)]
fn signal_group(pgid: i32, sig: libc::c_int) -> Result<(), SignalErr> {
    if pgid <= 1 {
        return Err(SignalErr::Other);
    }
    let rc = unsafe { libc::kill(-pgid, sig) };
    if rc == 0 {
        return Ok(());
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Err(SignalErr::Gone),
        _ => Err(SignalErr::Other),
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
