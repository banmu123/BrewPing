//! Headless 命令的进程注册表与**真实**取消（P1-03）。
//!
//! # 为什么需要这个模块
//!
//! 此前 headless 命令的「取消」只是前端概念：子进程句柄困在
//! `spawn_blocking` 闭包的局部变量里，没有任何 `commandId → 进程` 的映射，
//! 取消接口根本无从谈起 —— 点「停止」最多清掉 UI 的 busy 状态，进程照跑。
//!
//! 本模块补齐三块能力：
//!
//! 1. **注册表**：`command_id → CancelHandle`（pid + 取消标记）。
//!    spawn 成功后立即注册（在阻塞闭包内同步完成），收尾时原子取走
//!    「是否被取消过」并移除 —— 与 `cancel()` 互斥，不存在竞态窗口。
//! 2. **取消**：
//!    - Unix：子进程以**独立进程组** spawn（`process_group(0)`，pgid == pid），
//!      终止按**整个进程组**进行：SIGTERM → 有界等待 → SIGKILL。
//!      与 `interactive_session::process_supervisor` 同一套语义，绝不误伤
//!      App 自己所在的进程组。
//!    - Windows：`taskkill /PID <pid> /T /F`（系统自带、树级强杀）。
//!      刻意**不引入** Job Object：交互式 PTY 在 Windows 的已知边界不因
//!      headless 取消而扩大（任务 §2-F）。
//! 3. **排队期取消**：命令还没 spawn 就被取消 → 写入
//!    `cancelled_before_start` 标记；执行器拿到串行锁后检查，**绝不执行
//!    已取消的命令**（也不覆盖取消方已写入的终态）。
//!
//! # 竞态设计（取消 vs 自然完成 vs 启动窗口）
//!
//! - 取消标记**先于** kill 信号设置 → 收尾时 `finish()` 读到的标记必然
//!   覆盖本次运行（Exited 事件只可能在标记之后到达）。
//! - `finish()` 在锁内「取出标记 + 移除条目」原子完成：cancel 在收尾后
//!   到达 → `NotRunning` → 调用方按命令当前状态回答（已终态 / 未知）。
//! - spawn 与 register 之间的启动窗口：闭包内 **先 register 再
//!   `take_cancelled_before_start()`**；取消请求若落在注册前，会被这条
//!   检查接住并立即终止刚 spawn 的子进程。HTTP/Tauri 取消入口对
//!   `working && 未注册` 的命令走「标记 + 有界重试」，同样闭合。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// 注册表里的一条取消句柄：pid + 是否已请求取消。
pub struct CancelHandle {
    pid: u32,
    cancel_requested: AtomicBool,
}

impl CancelHandle {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_cancel_requested(&self) -> bool {
        self.cancel_requested.load(Ordering::SeqCst)
    }

    fn request_cancel(&self) -> bool {
        // 返回交换前的值：false = 本次是第一次请求；true = 之前已请求过。
        !self.cancel_requested.swap(true, Ordering::SeqCst)
    }
}

/// 取消请求的处置结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// 已发起终止（Unix：TERM 已发 + 升级线程已布置；Windows：taskkill 已执行）。
    /// 进程确认退出由执行链收尾（管道 EOF → wait 返回 → 终态落库）。
    Cancelling,
    /// 之前已经取消过（幂等重入），本轮未重复发信号。
    AlreadyCancelling,
    /// 该命令此刻没有可终止的进程。调用方按命令当前状态决定：
    /// 排队期取消 / 已终态 / 未知命令。
    NotRunning,
}

/// Headless 运行进程注册表（进程内单例，挂在 `AppState`）。
///
/// `Clone` 共享同一份底层状态（Arc），执行闭包与 HTTP/Tauri 入口都持有句柄。
#[derive(Clone, Default)]
pub struct HeadlessProcRegistry {
    running: Arc<Mutex<HashMap<String, Arc<CancelHandle>>>>,
    /// 排队期（尚未 spawn）就被取消的命令：执行器拿锁后检查并取走。
    cancelled_before_start: Arc<Mutex<HashSet<String>>>,
}

impl HeadlessProcRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// spawn 成功后注册（在阻塞闭包内同步调用）。重复注册以最后一次为准。
    pub fn register(&self, command_id: &str, pid: u32) {
        let mut map = self.running.lock().expect("headless registry poisoned");
        map.insert(
            command_id.to_string(),
            Arc::new(CancelHandle {
                pid,
                cancel_requested: AtomicBool::new(false),
            }),
        );
    }

    /// 收尾专用：原子地取出「是否被取消过」并移除条目。
    ///
    /// 与 [`cancel`](Self::cancel) 在同一把锁上互斥 —— 取消要么完整地发生在
    /// finish 之前（标记被读到），要么完整地发生在之后（NotRunning），
    /// 不存在「标记被设置但读不到」的窗口。
    pub fn finish(&self, command_id: &str) -> bool {
        let mut map = self.running.lock().expect("headless registry poisoned");
        match map.remove(command_id) {
            Some(handle) => handle.is_cancel_requested(),
            None => false,
        }
    }

    /// 对运行中的命令发起取消。
    pub fn cancel(&self, command_id: &str) -> CancelOutcome {
        let pid = {
            let map = self.running.lock().expect("headless registry poisoned");
            let Some(handle) = map.get(command_id) else {
                return CancelOutcome::NotRunning;
            };
            if !handle.request_cancel() {
                return CancelOutcome::AlreadyCancelling;
            }
            handle.pid()
        };
        initiate_termination(pid);
        CancelOutcome::Cancelling
    }

    /// 闭包内部路径：spawn 前就收到取消（启动窗口竞态）→ 标记后由闭包自行终止。
    /// 条目必须已注册（先 register 再调用），否则是调用方 bug —— 静默忽略。
    pub fn mark_cancelled(&self, command_id: &str) {
        let map = self.running.lock().expect("headless registry poisoned");
        if let Some(handle) = map.get(command_id) {
            handle.request_cancel();
        }
    }

    /// 标记「排队期取消」（命令尚未 spawn）。
    pub fn mark_cancelled_before_start(&self, command_id: &str) {
        self.cancelled_before_start
            .lock()
            .expect("headless registry poisoned")
            .insert(command_id.to_string());
    }

    /// 执行器拿锁后检查并**取走**排队期取消标记（一次性）。
    pub fn take_cancelled_before_start(&self, command_id: &str) -> bool {
        self.cancelled_before_start
            .lock()
            .expect("headless registry poisoned")
            .remove(command_id)
    }

    /// 应用退出：同步终止全部运行中的命令树（有界等待，不留孤儿）。
    ///
    /// 退出路径必须**同步**完成终止 —— 升级线程随进程死亡，异步布置的
    /// SIGKILL 可能永远没有机会执行。当前执行链有串行锁，运行中的命令
    /// 至多一条，这里的耗时上界是单条命令的优雅等待。
    pub fn cancel_all_sync(&self) -> Vec<(String, bool)> {
        let entries: Vec<(String, Arc<CancelHandle>)> = {
            let mut map = self.running.lock().expect("headless registry poisoned");
            map.drain().collect()
        };
        let mut out = Vec::new();
        for (id, handle) in entries {
            handle.request_cancel();
            terminate_sync(handle.pid());
            out.push((id, true));
        }
        out
    }

    /// 当前注册的命令数（观测 / 测试用）。
    pub fn running_count(&self) -> usize {
        self.running
            .lock()
            .expect("headless registry poisoned")
            .len()
    }
}

// ─── 平台终止实现 ─────────────────────────────────────────────────────────────

/// 发起终止（取消入口用）：Unix 发 TERM 并布置升级线程；Windows 直接 taskkill 强杀。
fn initiate_termination(pid: u32) {
    #[cfg(windows)]
    {
        terminate_sync_windows(pid);
    }
    #[cfg(not(windows))]
    {
        let pgid = pid as i32;
        match signal_group(pgid, libc::SIGTERM) {
            Ok(()) => {}
            // 组已消失：进程已退出，无需升级。
            Err(SignalErr::Gone) => return,
            Err(SignalErr::Other) => return,
        }
        // 升级线程：有界等待后对仍存活的进程组发 SIGKILL。
        // 不持有任何锁；应用若在等待期间退出，cancel_all_sync 的同步路径兜底。
        std::thread::Builder::new()
            .name("brewping-headless-cancel-escalate".into())
            .spawn(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2000);
                while group_alive(pgid) {
                    if std::time::Instant::now() >= deadline {
                        let _ = signal_group(pgid, libc::SIGKILL);
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            })
            .ok();
    }
}

/// 同步终止（退出路径用）：TERM → 有界等待 → KILL，绝不把升级交给后台线程。
fn terminate_sync(pid: u32) {
    #[cfg(windows)]
    {
        terminate_sync_windows(pid);
    }
    #[cfg(not(windows))]
    {
        let pgid = pid as i32;
        match signal_group(pgid, libc::SIGTERM) {
            Err(SignalErr::Gone) => return,
            Err(SignalErr::Other) => return,
            Ok(()) => {}
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(800);
        while group_alive(pgid) {
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if group_alive(pgid) {
            let _ = signal_group(pgid, libc::SIGKILL);
            let kill_deadline = std::time::Instant::now() + std::time::Duration::from_millis(600);
            while group_alive(pgid) {
                if std::time::Instant::now() >= kill_deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

/// 立即强杀（spawn 即取消的启动窗口路径用，无宽限期）。
pub fn terminate_pid_now(pid: u32) {
    #[cfg(windows)]
    {
        terminate_sync_windows(pid);
    }
    #[cfg(not(windows))]
    {
        let _ = signal_group(pid as i32, libc::SIGKILL);
    }
}

#[cfg(windows)]
fn terminate_sync_windows(pid: u32) {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    crate::services::proc::hide_console(&mut cmd);
    // 同步等待 taskkill 完成（强杀通常几十 ms）；失败（进程已死等）忽略。
    let _ = cmd.status();
}

// ─── Unix 进程组信号（与 interactive_session::process_supervisor 同语义）──────

#[cfg(unix)]
enum SignalErr {
    /// 进程组已不存在（ESRCH）——视为「已经结束」。
    Gone,
    /// 其他错误（EPERM 等）：不能当作成功。
    Other,
}

#[cfg(unix)]
fn signal_group(pgid: i32, sig: libc::c_int) -> Result<(), SignalErr> {
    // 安全闸门：绝不对自己所在的进程组发信号（会杀掉 App 本身）。
    // headless 子进程以 process_group(0) spawn，pgid == 子 pid ≠ 本进程组，
    // 这里是防御性断言，与 PTY supervisor 保持同一纪律。
    if pgid <= 1 || pgid == unsafe { libc::getpgrp() } {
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

/// 进程组是否仍有存活成员（kill(-pgid, 0)：0 或 EPERM 都表示存在）。
#[cfg(unix)]
fn group_alive(pgid: i32) -> bool {
    if pgid <= 1 {
        return false;
    }
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

// ─── 测试 ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// 与 command_runner 的 spawn 点同款：独立进程组。
    fn spawn_with_group(program: &str, args: &[&str]) -> std::process::Child {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        cmd.spawn().expect("spawn test child")
    }

    // TC-PC-01  注册 → 取消 → 幂等 → finish 读到标记
    #[test]
    fn cancel_flow_is_idempotent_and_flag_visible_to_finish() {
        let reg = HeadlessProcRegistry::new();
        reg.register("c1", 4_000_000_000); // pid 只需非零（本例不发真实信号）
                                           // 真实 pid 4e9 不存在 → Unix 升级线程立刻发现组消失并退出，无副作用。
        assert_eq!(reg.cancel("c1"), CancelOutcome::Cancelling);
        assert_eq!(reg.cancel("c1"), CancelOutcome::AlreadyCancelling);
        assert_eq!(reg.running_count(), 1, "取消不移除条目，收尾才移除");
        assert!(reg.finish("c1"), "finish 必须读到取消标记");
        assert_eq!(reg.running_count(), 0);
        assert_eq!(reg.cancel("c1"), CancelOutcome::NotRunning);
        assert!(!reg.finish("c1"), "重复 finish 返回 false");
    }

    // TC-PC-02  未取消就收尾：finish 返回 false
    #[test]
    fn finish_without_cancel_returns_false() {
        let reg = HeadlessProcRegistry::new();
        reg.register("c2", 4_000_000_001);
        assert!(!reg.finish("c2"));
    }

    // TC-PC-03  排队期取消：标记可被取走，且只取一次
    #[test]
    fn cancelled_before_start_is_one_shot() {
        let reg = HeadlessProcRegistry::new();
        assert!(!reg.take_cancelled_before_start("c3"));
        reg.mark_cancelled_before_start("c3");
        assert!(reg.take_cancelled_before_start("c3"));
        assert!(!reg.take_cancelled_before_start("c3"));
    }

    // TC-PC-04  mark_cancelled（闭包路径）只对已注册条目生效
    #[test]
    fn mark_cancelled_requires_registration() {
        let reg = HeadlessProcRegistry::new();
        reg.mark_cancelled("ghost"); // 未注册：静默忽略，不得 panic
        assert!(!reg.finish("ghost"));
        reg.register("c4", 4_000_000_002);
        reg.mark_cancelled("c4");
        assert!(reg.finish("c4"));
    }

    // TC-PC-05  ★ 真实进程树终止：取消后「完成标记」绝不能被写下。
    //           Unix 额外断言进程组整体消失（孙进程一并终止）。
    #[test]
    fn cancel_kills_process_tree() {
        let dir = std::env::temp_dir().join(format!(
            "brewping-procctrl-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let started = dir.join("started");
        let done = dir.join("done");
        let started_str = started.to_string_lossy().to_string();
        let done_str = done.to_string_lossy().to_string();

        #[cfg(unix)]
        let mut child = spawn_with_group(
            "/bin/sh",
            &[
                "-c",
                &format!("touch '{started_str}'; sleep 30; touch '{done_str}'"),
            ],
        );
        #[cfg(windows)]
        let mut child = spawn_with_group(
            "cmd",
            &[&format!(
                "/C type nul > \"{started_str}\" && ping -n 31 127.0.0.1 >nul && type nul > \"{done_str}\""
            )],
        );

        let reg = HeadlessProcRegistry::new();
        reg.register("tree", child.id());
        // 先等子进程真正跑起来（started 标记出现）再取消 —— 否则可能在
        // sh 尚未执行 touch 时就终止，started 断言失去意义。
        let started_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !started.exists() {
            if std::time::Instant::now() >= started_deadline {
                panic!("子进程未在 5s 内启动");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(reg.cancel("tree"), CancelOutcome::Cancelling);

        // 有界等待：进程应死透（done 不得出现）。
        // 🚨 轮询中必须不断回收 leader 僵尸：被终止的 sh 在 wait() 之前是
        // 僵尸，`kill(-pgid, 0)` 对僵尸仍返回 0（存活）—— 不回收的话
        // group_alive 永远为真（生产路径由执行闭包的 child.wait() 回收）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let _ = child.try_wait();
            #[cfg(unix)]
            {
                if !group_alive(child.id() as i32) {
                    break;
                }
            }
            #[cfg(windows)]
            {
                // Windows 无轻量存活探测：靠超时 + done 文件缺失断言。
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("进程组 5s 内未被终止");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // 给内核一点时间传播终止，再断言 done 永远不会出现。
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(started.exists(), "子进程应已执行到 started 标记");
        assert!(!done.exists(), "取消后子进程不得继续执行到 done 标记");
        #[cfg(unix)]
        {
            assert!(
                !group_alive(child.id() as i32),
                "Unix 上进程组（含 sleep 孙进程）必须整体消失"
            );
        }
        let _ = child.wait(); // 回收僵尸
        let _ = std::fs::remove_dir_all(&dir);
    }

    // TC-PC-06  cancel_all_sync 清空注册表
    #[test]
    fn cancel_all_sync_drains_registry() {
        let reg = HeadlessProcRegistry::new();
        // pid 不存在 → 各平台的终止调用都是无害空操作。
        reg.register("a", 4_000_000_003);
        let drained = reg.cancel_all_sync();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0, "a");
        assert_eq!(reg.running_count(), 0);
    }
}
