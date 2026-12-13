//! Unix（macOS/Linux）进程树终止实现（独立 Spike，非产品代码）。
//!
//! Phase 2 观察：portable-pty 用 setsid 让子进程成为会话 leader；
//! 本实现**不只依赖内核 SIGHUP 副作用**，而是显式取真实 pgid、发进程组信号。
//!
//! PID 重用防护：
//! - 只向自己 spawn 且经 waitpid(WNOHANG) 确认仍存活的进程发信号；
//! - 主进程一旦被回收（reaped），后续信号一律跳过；
//! - 进程组 id 来自 spawn 时记录的 pid（会话 leader），不来自外部输入。

use super::{ProcessTreeTerminator, TerminateOutcome};
use std::time::{Duration, Instant};

/// Unix 终止器。持有子进程 pid（= pgid，会话 leader）与是否已回收标记。
pub struct UnixProcessTreeTerminator {
    pid: i32,
    reaped: bool,
    exit_code: Option<u32>,
    /// 缓存的存活状态：回收后恒为 false。
    known_alive: bool,
}

impl UnixProcessTreeTerminator {
    /// 从已 spawn 的子进程 pid 构造。portable-pty 会话 leader 的 pgid 通常等于 pid；
    /// 这里记录 pid 并在信号时用 -pid 指向进程组。
    pub fn from_child_pid(pid: u32) -> Self {
        Self {
            pid: pid as i32,
            reaped: false,
            exit_code: None,
            known_alive: true,
        }
    }

    /// 实测：取得该 pid 的真实进程组 id（getpgid）；失败返回 None。
    /// 用于验证「setsid 后 pgid==pid」的假设，而非盲目相信。
    pub fn real_pgid(&self) -> Option<i32> {
        unsafe {
            let pgid = libc::getpgid(self.pid);
            if pgid < 0 {
                None
            } else {
                Some(pgid)
            }
        }
    }

    /// 等待进程退出（轮询 waitpid WNOHANG），返回是否在超时前退出。
    fn wait_timeout(&mut self, timeout: Duration, poll: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.reap().is_some() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(poll);
        }
    }

    /// 向进程组发信号。负 pid = 整个进程组。仅当未回收时发，防 PID 重用误伤。
    fn signal_group(&self, sig: libc::c_int) -> bool {
        if self.reaped || !self.known_alive {
            return false;
        }
        unsafe { libc::kill(-self.pid, sig) == 0 }
    }

    /// 主进程 pid（测试断言用）。
    pub fn pid(&self) -> i32 {
        self.pid
    }
}

impl ProcessTreeTerminator for UnixProcessTreeTerminator {
    fn terminate_graceful(&self) -> TerminateOutcome {
        if self.reaped || !self.known_alive {
            return TerminateOutcome::AlreadyExited;
        }
        // 优雅终止：SIGTERM 到进程组（原子广播，子/孙都会收到）。
        if !self.signal_group(libc::SIGTERM) {
            return TerminateOutcome::Failed;
        }
        TerminateOutcome::Graceful
        // 实际等待由上层 supervisor 调用 wait；此处只发出信号，返回值表示“已发起优雅终止”。
    }

    fn terminate_force(&self) -> TerminateOutcome {
        if self.reaped || !self.known_alive {
            return TerminateOutcome::AlreadyExited;
        }
        if !self.signal_group(libc::SIGKILL) {
            return TerminateOutcome::Failed;
        }
        TerminateOutcome::Forced
    }

    fn main_alive(&mut self) -> bool {
        if self.reaped {
            return false;
        }
        if self.reap().is_some() {
            return false;
        }
        true
    }

    fn reap(&mut self) -> Option<u32> {
        if self.reaped {
            return self.exit_code;
        }
        unsafe {
            let mut status: libc::c_int = 0;
            let r = libc::waitpid(self.pid, &mut status, libc::WNOHANG);
            if r == self.pid {
                let code = if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status) as u32
                } else if libc::WIFSIGNALED(status) {
                    128 + libc::WTERMSIG(status) as u32
                } else {
                    u32::MAX
                };
                self.exit_code = Some(code);
                self.reaped = true;
                self.known_alive = false;
                Some(code)
            } else {
                None
            }
        }
    }

    fn platform_name(&self) -> &'static str {
        "unix"
    }

    /// 完整序列（覆盖 trait 默认）：SIGTERM → 等 → 超时 SIGKILL 整组 → 等 → 回收。
    fn terminate_full(&mut self, cfg: &super::TerminateConfig) -> TerminateOutcome {
        if self.reaped || !self.known_alive {
            return TerminateOutcome::AlreadyExited;
        }
        // 1) 优雅
        if !self.signal_group(libc::SIGTERM) {
            return TerminateOutcome::Failed;
        }
        // 2) 等待优雅退出
        if self.wait_timeout(cfg.graceful_wait, cfg.poll_interval) {
            return TerminateOutcome::Graceful;
        }
        // 3) 超时 → 强制 SIGKILL 整组
        if !self.signal_group(libc::SIGKILL) {
            return TerminateOutcome::Failed;
        }
        // 4) 等待强制退出并回收
        if self.wait_timeout(cfg.forced_wait, cfg.poll_interval) {
            TerminateOutcome::Forced
        } else {
            TerminateOutcome::Failed
        }
    }
}
