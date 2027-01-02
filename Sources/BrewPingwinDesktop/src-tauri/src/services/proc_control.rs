//! Headless 命令的进程注册表与**真实**取消（P1-03 + P1-03.1 加固）。
//!
//! # 为什么需要这个模块
//!
//! 此前 headless 命令的「取消」只是前端概念：子进程句柄困在
//! `spawn_blocking` 闭包的局部变量里，没有任何 `commandId → 进程` 的映射，
//! 取消接口根本无从谈起。本模块提供：
//!
//! 1. **注册表**：`command_id → Arc<ProcEntry>`（pid + 状态机）。
//! 2. **取消**：
//!    - Unix：子进程以**独立进程组** spawn（`process_group(0)`，pgid == pid），
//!      按**整个进程组** SIGTERM → 有界宽限 → SIGKILL（与 PTY supervisor 同语义，
//!      含「绝不对自己进程组发信号」安全闸门）。
//!    - Windows：`taskkill /PID <pid> /T /F`，且**解析其退出码/stderr**给出
//!      typed 结果（成功 / 已退出 / 权限不足 / 启动失败 / 其他失败）；
//!      刻意不引入 Job Object（交互式 PTY 的 Windows 边界不因此扩大）。
//! 3. **排队期取消**：命令还没 spawn 就被取消 → `cancelled_before_start` 标记；
//!    执行器拿串行锁后检查，绝不执行已取消的命令。
//!
//! # 生命周期与竞态的不变量（P1-03.1 核心）
//!
//! 上一版的问题：`cancel()` 在锁外按**裸 pid**发信号，且升级线程持有裸 pgid
//! 长达 2s；而 `child.wait()`（回收）发生在 `finish()`（移除条目）之前 ——
//! 进程被回收后 pid/pgid 可被 OS 复用，晚到的信号可能打到无关进程。
//!
//! 本版用三条不变量消除陈旧 PID：
//!
//! - **I1 唯一回收者**：`child.try_wait()` 只在持有 `Child` 的执行闭包里调用
//!   （[`reap_until_exit`]），且**在条目锁内**判定状态。回收（reap）发生在
//!   锁内 → 从内核视角「进程已回收、pid 可复用」与「phase 变为 Exited」
//!   是同一个线性化点。
//! - **I2 信号只在未回收窗口内发出**：任何信号（初始 TERM / taskkill /
//!   超时升级 SIGKILL）都在 **持有条目锁** 且 **child 尚未被回收** 时发出。
//!   因为回收也必须拿同一把锁：若 cancel 拿到锁，闭包就不可能正在回收，
//!   此时 pid/pgid 仍被内核保留（活着或僵尸），信号不会命中复用者；
//!   若闭包已回收并置 `Exited`，cancel 看到 `Exited` 直接返回 `AlreadyExited`，
//!   **不再发任何信号**。
//! - **I3 取消 vs 自然完成的线性化点 = 条目锁**：
//!   - cancel 先拿锁：`Running → CancelRequested`（发信号）→ 闭包随后回收时
//!     看到 `CancelRequested`，无论退出码是什么都记 `Exited{cancelled:true}`
//!     （取消已确立，自然完成不能覆盖）；
//!   - 闭包先拿锁：回收并记 `Exited{cancelled:false}` → cancel 看到 `Exited`
//!     返回 `AlreadyExited`（自然完成已确立，绝不报告为成功取消）；
//!   - 重复 cancel：`CancelRequested` → `AlreadyCancelling`（不发第二次信号）；
//!   - 终止失败（权限不足 / taskkill 启动失败等）：phase 保持 `Running` 并返回
//!     typed 失败 —— **绝不伪装成取消成功**，且允许用户重试。
//!
//! 升级（TERM 宽限后 SIGKILL）也由闭包的回收轮询驱动（[`reap_until_exit`]）：
//! 它持有 `Child`、在未回收窗口内、持锁发信号 —— 不再有脱离所有权的外部线程。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 取消宽限期（Unix）：SIGTERM 后等待多久升级 SIGKILL。
pub const CANCEL_GRACE: Duration = Duration::from_millis(2000);
/// 回收轮询间隔：兼顾取消/退出响应速度与 CPU（每命令至多一条 10ms 轮询线程）。
pub const REAP_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 平台终止原语的结果（typed；区分「成功 / 已退出 / 权限 / 启动失败 / 其他」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminateResult {
    /// 信号/taskkill 已成功送出（进程可能尚在退出途中，由回收轮询确认）。
    Terminated,
    /// 目标已不存在（Unix ESRCH / taskkill「未找到」）——通常是已自然退出。
    AlreadyExited,
    /// 无权终止（Unix EPERM / Windows Access denied）。
    PermissionDenied,
    /// 终止工具本身启动失败（如 taskkill 无法 spawn）。
    LaunchFailed(String),
    /// 其他终止失败（附诊断原因）。
    Failed(String),
}

/// 取消失败原因（对外暴露的 typed 分类）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelError {
    PermissionDenied,
    LaunchFailed(String),
    Other(String),
}

impl CancelError {
    pub fn describe(&self) -> String {
        match self {
            CancelError::PermissionDenied => "permission denied while terminating process".into(),
            CancelError::LaunchFailed(m) => format!("failed to start termination tool: {m}"),
            CancelError::Other(m) => format!("failed to terminate process: {m}"),
        }
    }
}

/// 取消请求的处置结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// 终止已发起（Unix：TERM 已送达，宽限后由回收轮询升级 SIGKILL；
    /// Windows：taskkill /T /F 已成功）。终态由执行链收尾。
    Cancelling,
    /// 之前已经取消过（幂等重入）——不重复发信号。
    AlreadyCancelling,
    /// 进程已退出/已回收（自然完成已确立，或内核报告不存在）——
    /// 调用方按命令状态回答（409 等），**不得**报告为成功取消。
    AlreadyExited,
    /// 终止失败（权限不足 / taskkill 启动失败 / 其他）。命令仍在运行，
    /// 可重试；**绝不伪装成取消成功**。
    Failed(CancelError),
    /// 该命令此刻没有注册的运行进程。调用方按命令状态决定：
    /// 排队期取消 / 未知命令。
    NotRunning,
}

/// 注册表条目状态机（迁移全部发生在条目锁内）。
#[derive(Debug, Clone, Copy)]
enum Phase {
    /// 运行中（含「已 spawn 未注册」窗口之外的一切存活态）。
    Running,
    /// 取消已确立：初始终止已成功送出；`kill_sent` 标记升级信号是否已发出。
    CancelRequested {
        term_sent_at: Instant,
        kill_sent: bool,
    },
    /// 进程已被回收（`cancelled` 在回收的同一线性化点定格）。
    Exited { cancelled: bool },
}

struct EntryState {
    phase: Phase,
}

/// 注册表里的一条进程条目（`pid` 不可变；`state` 由条目锁保护）。
pub struct ProcEntry {
    pid: u32,
    state: Mutex<EntryState>,
}

impl ProcEntry {
    pub fn pid(&self) -> u32 {
        self.pid
    }
}

/// Headless 运行进程注册表（进程内单例，挂在 `AppState`）。
///
/// `Clone` 共享同一份底层状态（Arc），执行闭包与 HTTP/Tauri 入口都持有句柄。
#[derive(Clone, Default)]
pub struct HeadlessProcRegistry {
    running: Arc<Mutex<HashMap<String, Arc<ProcEntry>>>>,
    /// 排队期（尚未 spawn）就被取消的命令：执行器拿锁后检查并取走。
    cancelled_before_start: Arc<Mutex<HashSet<String>>>,
}

impl HeadlessProcRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// spawn 成功后注册（在持有 Child 的执行闭包内同步调用）。返回条目句柄。
    pub fn register(&self, command_id: &str, pid: u32) -> Arc<ProcEntry> {
        let entry = Arc::new(ProcEntry {
            pid,
            state: Mutex::new(EntryState {
                phase: Phase::Running,
            }),
        });
        let mut map = self.running.lock().expect("headless registry poisoned");
        map.insert(command_id.to_string(), Arc::clone(&entry));
        entry
    }

    fn lookup(&self, command_id: &str) -> Option<Arc<ProcEntry>> {
        self.running
            .lock()
            .expect("headless registry poisoned")
            .get(command_id)
            .cloned()
    }

    /// 收尾专用：移除条目并返回「是否被取消过」。
    ///
    /// 只由执行链在收到 Exited 事件后调用（此时回收已完成、phase 已是
    /// `Exited`）；与 `cancel()` 在条目锁上互斥。重复 finish 返回 false。
    pub fn finish(&self, command_id: &str) -> bool {
        let entry = {
            let mut map = self.running.lock().expect("headless registry poisoned");
            map.remove(command_id)
        };
        match entry {
            Some(entry) => {
                let st = entry.state.lock().expect("proc entry poisoned");
                is_cancelled_phase(&st.phase)
            }
            None => false,
        }
    }

    /// 对运行中的命令发起取消（HTTP / Tauri / 退出路径共用）。
    pub fn cancel(&self, command_id: &str) -> CancelOutcome {
        let Some(entry) = self.lookup(command_id) else {
            return CancelOutcome::NotRunning;
        };
        cancel_entry(&entry)
    }

    /// 执行闭包专用（启动窗口）：spawn 前就收到取消标记 → 对刚 spawn 的进程
    /// 立即走取消（此时闭包持有 `Child` 未回收，pid 有效）。
    pub(crate) fn cancel_entry_now(&self, entry: &ProcEntry) -> CancelOutcome {
        cancel_entry(entry)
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
    /// 与 [`cancel`](Self::cancel) 同一套锁内终止语义，但**同步等待回收**：
    /// 退出路径不能把升级交给随进程死亡的线程。正常情况下降级顺序由回收
    /// 闭包协作完成（它持 Child 回收）；若闭包线程迟迟不回收，本函数在
    /// 锁内（阻断回收，保证 pid 有效）直接发 SIGKILL / taskkill 兜底。
    ///
    /// 返回 `(command_id, 是否确认已退出)`；条目不在此移除（`finish` 负责）。
    pub fn cancel_all_sync(&self) -> Vec<(String, bool)> {
        let entries: Vec<(String, Arc<ProcEntry>)> = {
            let map = self.running.lock().expect("headless registry poisoned");
            map.iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        let mut out = Vec::new();
        for (id, entry) in entries {
            let first = cancel_entry(&entry);
            let mut exited = matches!(first, CancelOutcome::AlreadyExited);
            // 已确认退出/不存在 → 无需等待；其余（含 Failed：可能 TERM 失败）继续走强制兜底。
            if !exited {
                exited = wait_phase_exited(&entry, Duration::from_millis(1200));
            }
            if !exited {
                force_kill_locked(&entry);
                exited = wait_phase_exited(&entry, Duration::from_millis(600));
            }
            out.push((id, exited));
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

    /// 诊断/测试观测：`running` / `cancelling` / `exited` / `exited_cancelled`。
    pub fn debug_phase(&self, command_id: &str) -> Option<&'static str> {
        let entry = self.lookup(command_id)?;
        let st = entry.state.lock().expect("proc entry poisoned");
        Some(match st.phase {
            Phase::Running => "running",
            Phase::CancelRequested { .. } => "cancelling",
            Phase::Exited { cancelled: true } => "exited_cancelled",
            Phase::Exited { cancelled: false } => "exited",
        })
    }
}

fn is_cancelled_phase(phase: &Phase) -> bool {
    matches!(
        phase,
        Phase::CancelRequested { .. } | Phase::Exited { cancelled: true }
    )
}

/// 取消状态机（**持条目锁**完成整个判定与初始信号 —— 见模块头 I2/I3）。
fn cancel_entry(entry: &ProcEntry) -> CancelOutcome {
    let mut st = entry.state.lock().expect("proc entry poisoned");
    match st.phase {
        Phase::Exited { .. } => return CancelOutcome::AlreadyExited,
        Phase::CancelRequested { .. } => return CancelOutcome::AlreadyCancelling,
        Phase::Running => {}
    }
    // 持有条目锁 → 回收闭包无法抢到锁执行 try_wait → pid/pgid 仍被内核保留。
    match terminate_initial(entry.pid) {
        TerminateResult::Terminated => {
            st.phase = Phase::CancelRequested {
                term_sent_at: Instant::now(),
                kill_sent: false,
            };
            CancelOutcome::Cancelling
        }
        // 目标已不存在：不动 phase（闭包紧接着会回收并记 Exited{cancelled:false}）。
        TerminateResult::AlreadyExited => CancelOutcome::AlreadyExited,
        TerminateResult::PermissionDenied => CancelOutcome::Failed(CancelError::PermissionDenied),
        TerminateResult::LaunchFailed(m) => CancelOutcome::Failed(CancelError::LaunchFailed(m)),
        TerminateResult::Failed(m) => CancelOutcome::Failed(CancelError::Other(m)),
    }
}

/// 锁内置 `Exited` 后等待（退出路径用）：轮询条目状态，不持有锁睡眠。
fn wait_phase_exited(entry: &ProcEntry, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        {
            let st = entry.state.lock().expect("proc entry poisoned");
            if matches!(st.phase, Phase::Exited { .. }) {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(REAP_POLL_INTERVAL);
    }
}

/// 兜底强杀（退出路径）：**锁内**发 SIGKILL/taskkill —— 阻断回收保证 pid 有效；
/// 即便相位已是 Exited 也没关系（锁内判定后跳过，绝不命中复用 pid）。
fn force_kill_locked(entry: &ProcEntry) {
    let st = entry.state.lock().expect("proc entry poisoned");
    if matches!(st.phase, Phase::Exited { .. }) {
        return;
    }
    escalate_now(entry.pid);
}

/// 由**持有 `Child` 的执行闭包**调用：轮询回收 + 取消升级（见模块头 I1/I2）。
///
/// 这是 `child.try_wait()` 的**唯一**调用点。每次拿条目锁后才回收/升级：
/// - `try_wait` 返回 `Some`：在锁内把 phase 定格为 `Exited{cancelled}` 并返回退出码；
/// - 仍存活且处于 `CancelRequested` 且超过宽限期且未升级过：锁内发 SIGKILL
///   （或 Windows 再跑一次 taskkill）—— 此时尚未回收，pid 有效。
///
/// 返回 `Ok(exit_code)` 或 `Err(wait_error)`。无论取消与否都由本函数回收进程，
/// 不留僵尸；取消不改变回收路径。
pub fn reap_until_exit(child: &mut std::process::Child, entry: &ProcEntry) -> Result<i32, String> {
    loop {
        let mut st = entry.state.lock().expect("proc entry poisoned");
        match child.try_wait() {
            Ok(Some(status)) => {
                // 与 cancel 的线性化点：锁内定稿（取消已确立 → cancelled 优先；
                // 取消未发生 → 自然完成，之后晚到的 cancel 只会得到 AlreadyExited）。
                let cancelled = is_cancelled_phase(&st.phase);
                st.phase = Phase::Exited { cancelled };
                return Ok(status.code().unwrap_or(-1));
            }
            Ok(None) => {
                if let Phase::CancelRequested {
                    term_sent_at,
                    kill_sent,
                } = &mut st.phase
                {
                    if !*kill_sent && term_sent_at.elapsed() >= CANCEL_GRACE {
                        // 未回收窗口内、锁内升级：pid/pgid 仍被内核保留（见 I2）。
                        escalate_now(entry.pid);
                        *kill_sent = true;
                    }
                }
            }
            Err(e) => {
                let cancelled = is_cancelled_phase(&st.phase);
                st.phase = Phase::Exited { cancelled };
                return Err(format!("Failed to wait process: {e}"));
            }
        }
        drop(st);
        std::thread::sleep(REAP_POLL_INTERVAL);
    }
}

// ─── 平台终止实现 ─────────────────────────────────────────────────────────────

/// 初始终止（cancel 入口用，持条目锁调用）。
#[cfg(unix)]
fn terminate_initial(pid: u32) -> TerminateResult {
    match signal_group(pid as i32, libc::SIGTERM) {
        Ok(()) => TerminateResult::Terminated,
        Err(SignalErr::Gone) => TerminateResult::AlreadyExited,
        Err(SignalErr::Denied) => TerminateResult::PermissionDenied,
        Err(SignalErr::Other(m)) => TerminateResult::Failed(m),
    }
}

/// 升级终止（宽限期后 SIGKILL / 再次 taskkill；持条目锁且未回收时调用）。
#[cfg(unix)]
fn escalate_now(pid: u32) {
    let _ = signal_group(pid as i32, libc::SIGKILL);
}

#[cfg(windows)]
fn terminate_initial(pid: u32) -> TerminateResult {
    terminate_windows_tree(pid)
}

#[cfg(windows)]
fn escalate_now(pid: u32) {
    // Windows 的 taskkill /F 本就是强杀；宽限后仍未退出说明首次未杀成
    // （例如瞬时的进程创建/退出交错），重试一次。
    let _ = terminate_windows_tree(pid);
}

/// Windows：`taskkill /PID <pid> /T /F` —— 解析退出码与 stderr 得到 typed 结果。
///
/// 退出码约定：0 = 成功；128 = 进程未找到（已退出）；其余视为失败，
/// 并按 stderr 文本区分「权限不足（Access is denied / 拒绝访问）」与其他失败。
#[cfg(windows)]
fn terminate_windows_tree(pid: u32) -> TerminateResult {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    crate::services::proc::hide_console(&mut cmd);
    match cmd.output() {
        Err(e) => TerminateResult::LaunchFailed(format!("failed to start taskkill: {e}")),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
            match out.status.code() {
                Some(0) => TerminateResult::Terminated,
                Some(128) => TerminateResult::AlreadyExited,
                Some(code) => {
                    if stderr.contains("access is denied") || stderr.contains("拒绝访问") {
                        TerminateResult::PermissionDenied
                    } else if stderr.contains("not found") || stderr.contains("没有找到") {
                        TerminateResult::AlreadyExited
                    } else {
                        let detail: String = stderr.trim().chars().take(160).collect();
                        TerminateResult::Failed(format!(
                            "taskkill exited with code {code}: {detail}"
                        ))
                    }
                }
                None => TerminateResult::Failed("taskkill terminated by signal".into()),
            }
        }
    }
}

// ─── Unix 进程组信号（与 interactive_session::process_supervisor 同语义）──────

#[cfg(unix)]
enum SignalErr {
    /// 进程组已不存在（ESRCH）——视为「已经结束」。
    Gone,
    /// 无权限（EPERM）。
    Denied,
    /// 其他错误（附 errno 诊断）。
    Other(String),
}

#[cfg(unix)]
fn signal_group(pgid: i32, sig: libc::c_int) -> Result<(), SignalErr> {
    // 安全闸门：绝不对自己所在的进程组发信号（会杀掉 App 本身）。
    // headless 子进程以 process_group(0) spawn，pgid == 子 pid ≠ 本进程组，
    // 这里是防御性断言，与 PTY supervisor 保持同一纪律。
    if pgid <= 1 || pgid == unsafe { libc::getpgrp() } {
        return Err(SignalErr::Other(format!(
            "refusing to signal pid/pgid {pgid} (own group or invalid)"
        )));
    }
    let rc = unsafe { libc::kill(-pgid, sig) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Err(SignalErr::Gone),
        Some(libc::EPERM) => Err(SignalErr::Denied),
        _ => Err(SignalErr::Other(format!(
            "kill(-{pgid}, {sig}) failed: {err}"
        ))),
    }
}

// ─── 测试 ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    /// 与 command_runner 的 spawn 点同款：独立进程组（Unix）。
    fn spawn_with_group(program: &str, args: &[&str]) -> Child {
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

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "brewping-proc-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 有界轮询等待条件成立（不靠固定 sleep 猜）。
    fn wait_until(timeout: Duration, what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            if cond() {
                return;
            }
            if Instant::now() >= deadline {
                panic!("timeout waiting for: {what}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn pid_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        let rc = unsafe { libc::kill(pid as i32, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    #[cfg(windows)]
    fn pid_alive(pid: u32) -> bool {
        use std::process::Command;
        // tasklist CSV 的 PID 列带引号（如 "1234"）；无匹配时输出 INFO 行。
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .expect("tasklist should run");
        let text = String::from_utf8_lossy(&out.stdout);
        text.contains(&format!("\"{pid}\""))
    }

    // TC-PC-01  取消状态机（真实进程）：Cancelling → 幂等 → finish 读取消标记；
    //           回收闭包按 CancelRequested 定格 cancelled 终态。
    #[test]
    fn cancel_flow_is_idempotent_and_records_cancelled() {
        #[cfg(unix)]
        let mut child = spawn_with_group("/bin/sh", &["-c", "sleep 30"]);
        #[cfg(windows)]
        let mut child = spawn_with_group("cmd", &["/C", "ping -n 31 127.0.0.1 >nul"]);

        let reg = HeadlessProcRegistry::new();
        let entry = reg.register("c1", child.id());

        // 回收闭包线程（与生产执行闭包同款：唯一调用 reap_until_exit 的地方）。
        let reaper = {
            let entry = Arc::clone(&entry);
            let waiter = std::thread::spawn(move || reap_until_exit(&mut child, &entry));
            waiter
        };

        assert_eq!(reg.cancel("c1"), CancelOutcome::Cancelling);
        // 第二次取消：进程可能仍在退出途中（AlreadyCancelling）或已被回收
        // （AlreadyExited，尤其 Windows taskkill /F 秒杀）—— 两者都是合法幂等
        // 结果；唯一禁止的是再次 Cancelling（重复发信号）或 Failed。
        let second = reg.cancel("c1");
        assert!(
            matches!(
                second,
                CancelOutcome::AlreadyCancelling | CancelOutcome::AlreadyExited
            ),
            "重复 cancel 必须幂等（不得重复发信号）: {second:?}"
        );
        assert_eq!(reg.running_count(), 1, "取消不移除条目，收尾才移除");

        let code = reaper.join().expect("reaper thread");
        assert!(code.is_ok(), "回收必须成功: {code:?}");
        assert_eq!(reg.debug_phase("c1"), Some("exited_cancelled"));
        assert!(reg.finish("c1"), "finish 必须读到 cancelled");
        assert_eq!(reg.running_count(), 0);
        assert_eq!(reg.cancel("c1"), CancelOutcome::NotRunning);
        assert!(!reg.finish("c1"), "重复 finish 返回 false");
    }

    // TC-PC-01b（Unix 确定性）：宽限期内（进程忽略 TERM、仍存活）第二次取消
    //             **必然**是 AlreadyCancelling（不依赖调度运气）；随后宽限期到
    //             升级 SIGKILL 完成回收，终态 cancelled。
    #[cfg(unix)]
    #[test]
    fn already_cancelling_is_reported_during_grace_period() {
        // 忽略 TERM 且循环续命：组 TERM 只杀掉当前 sleep，sh 仍存活直到 SIGKILL。
        // 先等 started 标记（trap 已安装）再取消 —— 否则 TERM 可能赶在 sh 执行
        // 脚本前到达（默认动作直接杀死），测试就成了调度竞态。
        let dir = temp_dir("grace");
        let started = dir.join("started");
        let script = dir.join("ignore-term.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ntrap '' TERM\ntouch '{}'\nwhile :; do sleep 1; done\n",
                started.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut child = spawn_with_group("/bin/sh", &[&script.to_string_lossy()]);
        let reg = HeadlessProcRegistry::new();
        let entry = reg.register("c1b", child.id());
        let reaper = {
            let entry = Arc::clone(&entry);
            std::thread::spawn(move || reap_until_exit(&mut child, &entry))
        };
        wait_until(Duration::from_secs(5), "trap installed", || {
            started.exists()
        });
        let t0 = Instant::now();
        assert_eq!(reg.cancel("c1b"), CancelOutcome::Cancelling);
        assert_eq!(
            reg.cancel("c1b"),
            CancelOutcome::AlreadyCancelling,
            "宽限期内进程仍存活 → 第二次取消必须是 AlreadyCancelling"
        );
        // 回收线程在 2s 宽限后由 SIGKILL 升级终止进程。
        let code = reaper.join().expect("reaper thread");
        assert!(code.is_ok());
        assert!(
            t0.elapsed() >= Duration::from_millis(1500),
            "必须经过宽限期才升级 SIGKILL（实际 {:?}）",
            t0.elapsed()
        );
        assert_eq!(reg.debug_phase("c1b"), Some("exited_cancelled"));
        assert!(reg.finish("c1b"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // TC-PC-02  未取消自然退出：reap 记 Exited{cancelled:false}，finish false；
    //           之后晚到的 cancel 得 AlreadyExited（自然完成确立后绝不报成功取消）。
    #[test]
    fn natural_exit_then_late_cancel_is_already_exited() {
        #[cfg(unix)]
        let mut child = spawn_with_group("/bin/sh", &["-c", "exit 0"]);
        #[cfg(windows)]
        let mut child = spawn_with_group("cmd", &["/C", "exit 0"]);

        let reg = HeadlessProcRegistry::new();
        let entry = reg.register("c2", child.id());
        let code = reap_until_exit(&mut child, &entry).expect("reap");
        assert_eq!(code, 0);
        assert_eq!(reg.debug_phase("c2"), Some("exited"));
        assert_eq!(
            reg.cancel("c2"),
            CancelOutcome::AlreadyExited,
            "自然完成已确立 → cancel 不得报告为成功取消"
        );
        assert!(!reg.finish("c2"), "自然完成 finish 必须是 false");
        assert_eq!(reg.running_count(), 0);
    }

    // TC-PC-03  ★ 取消已确立后，**自然退出码 0 也不能覆盖 cancelled 终态**。
    //           脚本优雅捕获 TERM 后 exit 0：回收得到的退出码是 0，但 phase
    //           已是 CancelRequested → 回收在同一线性化点记 cancelled=true。
    #[cfg(unix)]
    #[test]
    fn cancelled_phase_overrides_graceful_exit_code() {
        let dir = temp_dir("trap");
        let started = dir.join("started");
        let script = dir.join("trap.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ntrap 'exit 0' TERM\ntouch '{}'\nsleep 30 &\nwait $!\n",
                started.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut child = spawn_with_group("/bin/sh", &[&script.to_string_lossy()]);
        let reg = HeadlessProcRegistry::new();
        let entry = reg.register("c3", child.id());

        // 等 trap 安装 + 进入 wait（started 出现）再取消 —— 保证 TERM 被优雅捕获。
        wait_until(Duration::from_secs(5), "trap installed", || {
            started.exists()
        });
        assert_eq!(reg.cancel("c3"), CancelOutcome::Cancelling);

        let code = reap_until_exit(&mut child, &entry).expect("reap");
        assert_eq!(code, 0, "优雅捕获 TERM 的脚本以退出码 0 自然结束");
        assert_eq!(
            reg.debug_phase("c3"),
            Some("exited_cancelled"),
            "取消已确立（先拿到条目锁）→ 退出码 0 也不得覆盖 cancelled"
        );
        assert!(reg.finish("c3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // TC-PC-04  取消「已不存在」的进程：typed AlreadyExited；不伪装成功。
    #[test]
    fn cancel_nonexistent_process_reports_already_exited() {
        let reg = HeadlessProcRegistry::new();
        // 3_999_999：i32 范围内、macOS pid_max(99998) 之外、Windows 也几乎不可能存在。
        reg.register("ghost", 3_999_999);
        assert_eq!(reg.cancel("ghost"), CancelOutcome::AlreadyExited);
        assert!(!reg.finish("ghost"));
    }

    // TC-PC-05  排队期取消标记：一次性
    #[test]
    fn cancelled_before_start_is_one_shot() {
        let reg = HeadlessProcRegistry::new();
        assert!(!reg.take_cancelled_before_start("q1"));
        reg.mark_cancelled_before_start("q1");
        assert!(reg.take_cancelled_before_start("q1"));
        assert!(!reg.take_cancelled_before_start("q1"));
    }

    // TC-PC-06  ★ 跨平台**进程树**真实终止（父子孙三代 + 不误伤邻居 + 无孤儿）：
    //  - 证据 = OS 级存活查询（Unix kill(pid,0)；Windows tasklist），不是固定 sleep；
    //  - 父（root）、子（中间 shell/powershell）、孙（sleep/ping）逐一声明并验证死亡；
    //  - done 标记不得出现（证明未执行到脚本后续命令）；
    //  - 无关邻居进程必须仍存活（进程组/tree 隔离，不误杀）。
    #[test]
    fn cancel_kills_whole_process_tree_and_spares_unrelated() {
        let dir = temp_dir("tree");
        let started = dir.join("started");
        let child_pid_file = dir.join("child.pid");
        let done = dir.join("done");

        // 邻居进程（必须存活）：与目标树无关、独立启动。
        #[cfg(unix)]
        let mut neighbor = spawn_with_group("/bin/sh", &["-c", "sleep 30"]);
        #[cfg(windows)]
        let mut neighbor = spawn_with_group("cmd", &["/C", "ping -n 31 127.0.0.1 >nul"]);

        // 目标树脚本：root → 中间进程 → 孙进程(sleep/ping, pid 写入文件) → done。
        let root: Child = {
            #[cfg(unix)]
            {
                let script = dir.join("tree.sh");
                let body = format!(
                    "#!/bin/sh\n\
                     touch '{started}'\n\
                     sh -c 'sleep 30 & echo $! > \"{child_pid}\"; wait' &\n\
                     wait\n\
                     touch '{done}'\n",
                    started = started.display(),
                    child_pid = child_pid_file.display(),
                    done = done.display(),
                );
                std::fs::write(&script, body).unwrap();
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
                spawn_with_group("/bin/sh", &[&script.to_string_lossy()])
            }
            #[cfg(windows)]
            {
                let script = dir.join("tree.cmd");
                let body = format!(
                    "@echo off\r\n\
                     type nul > \"{started}\"\r\n\
                     powershell -NoProfile -ExecutionPolicy Bypass -Command \"$p = Start-Process -FilePath ping -ArgumentList '-n','31','127.0.0.1' -WindowStyle Hidden -PassThru; Set-Content -LiteralPath '{child_pid}' -Value $p.Id; $p.WaitForExit(); New-Item -LiteralPath '{done}' -ItemType File -Force | Out-Null\"\r\n",
                    started = started.display(),
                    child_pid = child_pid_file.display(),
                    done = done.display(),
                );
                std::fs::write(&script, body.as_bytes()).unwrap();
                spawn_with_group("cmd", &["/C", &script.to_string_lossy()])
            }
        };
        let root_pid = root.id();
        let mut root = root;

        let reg = HeadlessProcRegistry::new();
        let entry = reg.register("tree", root_pid);

        // 等：root 起到 started，且孙进程 pid 已写入文件（说明三代都已真实存在）。
        wait_until(Duration::from_secs(15), "started marker", || {
            started.exists()
        });
        wait_until(Duration::from_secs(15), "grandchild pid file", || {
            std::fs::metadata(&child_pid_file)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        });
        let grandchild_pid: u32 = std::fs::read_to_string(&child_pid_file)
            .unwrap()
            .trim()
            .parse()
            .expect("grandchild pid");
        assert!(pid_alive(grandchild_pid), "孙进程应在运行");
        assert!(pid_alive(root_pid), "父进程应在运行");

        // 取消（真实终止整棵树）
        assert_eq!(reg.cancel("tree"), CancelOutcome::Cancelling);

        // 回收 root（生产里由执行闭包做；本测试模拟回收闭包）。
        let code = reap_until_exit(&mut root, &entry).expect("reap root");
        let _ = code;
        assert_eq!(reg.debug_phase("tree"), Some("exited_cancelled"));

        // 父进程已被回收 → 必然退出。
        wait_until(Duration::from_secs(10), "root dead", || {
            !pid_alive(root_pid)
        });
        // ★ 后代必须真实死亡（OS 查询，而不是等固定 sleep 后看文件）。
        wait_until(Duration::from_secs(10), "grandchild dead", || {
            !pid_alive(grandchild_pid)
        });
        // done 标记不得出现（脚本没执行到那一步）。
        assert!(!done.exists(), "取消后不得继续执行到 done 标记");
        // 邻居进程不受影响（进程组/tree 隔离精确）。
        assert!(pid_alive(neighbor.id()), "无关邻居进程必须存活（不得误杀）");

        // 清理
        let _ = neighbor.kill();
        let _ = neighbor.wait();
        assert!(reg.finish("tree"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // TC-PC-07  退出路径：cancel_all_sync 发起终止 + 等回收；条目由 finish 移除。
    #[test]
    fn cancel_all_sync_terminates_and_waits_for_exit() {
        #[cfg(unix)]
        let mut child = spawn_with_group("/bin/sh", &["-c", "sleep 30"]);
        #[cfg(windows)]
        let mut child = spawn_with_group("cmd", &["/C", "ping -n 31 127.0.0.1 >nul"]);

        let reg = HeadlessProcRegistry::new();
        let entry = reg.register("a", child.id());
        let reaper = {
            let entry = Arc::clone(&entry);
            std::thread::spawn(move || reap_until_exit(&mut child, &entry))
        };

        let drained = reg.cancel_all_sync();
        assert_eq!(drained, vec![("a".to_string(), true)], "应确认进程已退出");
        let _ = reaper.join();
        assert_eq!(reg.debug_phase("a"), Some("exited_cancelled"));
        assert!(reg.finish("a"));
        assert_eq!(reg.running_count(), 0);
    }

    // TC-PC-08  cancel_all_sync 对「已不存在」条目：立刻视为已退出、不阻塞。
    #[test]
    fn cancel_all_sync_handles_missing_process_quickly() {
        let reg = HeadlessProcRegistry::new();
        reg.register("gone", 3_999_999);
        let t0 = Instant::now();
        let drained = reg.cancel_all_sync();
        assert_eq!(drained, vec![("gone".to_string(), true)]);
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "不存在进程不应等待"
        );
    }
}
