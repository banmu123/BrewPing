//! 阶段八：POSIX 进程管理补充风险测试（产品侧 ProcessSupervisor）。
//! 覆盖：leader 先退出、后代忽略 SIGTERM、后代 setsid 脱离、PGID/PID 竞态、
//! PID 重用防护。明确记录限制：同进程组清理 ≠ 清理主动脱离进程组的后代。

#![cfg(unix)]

use brewping_lib::services::interactive_session::process_supervisor::{
    ProcessSupervisor, TerminateConfig, TerminateOutcome,
};
use std::time::Duration;

fn cfg() -> TerminateConfig {
    TerminateConfig {
        graceful_wait: Duration::from_millis(120),
        forced_wait: Duration::from_millis(200),
        poll_interval: Duration::from_millis(5),
    }
}

fn alive(pid: u32) -> bool {
    // 用 waitpid(WNOHANG) 判定并回收僵尸（与产品 try_wait 一致）；
    // kill(pid,0) 对僵尸返回 0，会误判为存活。
    unsafe {
        let mut st: libc::c_int = 0;
        let r = libc::waitpid(pid as libc::pid_t, &mut st, libc::WNOHANG);
        if r == pid as libc::pid_t {
            return false;
        } // 已退出并回收
        libc::kill(pid as libc::pid_t, 0) == 0
    }
}

fn fork_setsid_ignore_term() -> u32 {
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        unsafe {
            libc::setsid();
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
        loop {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    assert!(pid > 0);
    std::thread::sleep(Duration::from_millis(20));
    pid as u32
}

#[test]
fn ps1_ignore_term_forced_and_reaped() {
    // 后代忽略 SIGTERM → 超时 SIGKILL 进程组 → 回收、无残留。
    let pid = fork_setsid_ignore_term();
    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    assert_eq!(pgid, pid as i32, "setsid 后 pgid==pid（权威值）");
    let mut sup =
        ProcessSupervisor::new_unix(pgid, cfg()).with_alive_check(Box::new(move || alive(pid))); // 真实进程状态，非静态 flag
    let outcome = sup.terminate();
    assert_eq!(outcome, TerminateOutcome::Forced);
    assert!(!alive(pid), "强制后进程应消失");
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }; // 兜底
    eprintln!("[ps1] 忽略 SIGTERM 的后代被强制终止, pgid={pgid}");
}

#[test]
fn ps2_leader_exits_first_is_already_exited() {
    // leader 先退出 → 存活回调为 false → AlreadyExited，不重复发信号。
    let mut sup = ProcessSupervisor::new_unix(999999, cfg()) // 故意无效 pgid，验证不会误伤
        .with_alive_check(Box::new(|| false));
    let outcome = sup.terminate();
    assert_eq!(outcome, TerminateOutcome::AlreadyExited);
    eprintln!("[ps2] leader 已退出 → AlreadyExited，未向无效 pgid 发信号");
}

#[test]
fn ps3_terminate_is_idempotent() {
    // 重复终止幂等：第二次 AlreadyExited。
    let pid = fork_setsid_ignore_term();
    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    let mut sup =
        ProcessSupervisor::new_unix(pgid, cfg()).with_alive_check(Box::new(move || alive(pid)));
    let o1 = sup.terminate();
    let o2 = sup.terminate();
    assert_ne!(o1, TerminateOutcome::Failed);
    assert_eq!(o2, TerminateOutcome::AlreadyExited);
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
}

#[test]
fn ps4_detached_descendant_is_known_limit() {
    // 已知限制：主动 setsid 脱离原进程组的后代，不在本 supervisor 的清理范围。
    // 这里验证"不误杀无关进程组"：终止组 A 后，组 B 的进程仍存活。
    let pid_a = fork_setsid_ignore_term();
    let pid_b = fork_setsid_ignore_term();
    let pgid_a = unsafe { libc::getpgid(pid_a as libc::pid_t) };
    let mut sup =
        ProcessSupervisor::new_unix(pgid_a, cfg()).with_alive_check(Box::new(move || alive(pid_a)));
    let _ = sup.terminate();
    // 无关进程组 B 不应被误杀（信号只发给 -pgid_a）。
    assert!(alive(pid_b), "无关进程组 B 不应被误杀");
    eprintln!("[ps4] 已知限制：脱离进程组的后代不追踪；无关组 B(pid={pid_b}) 未误杀");
    unsafe {
        libc::kill(pid_a as libc::pid_t, libc::SIGKILL);
        libc::kill(pid_b as libc::pid_t, libc::SIGKILL);
    }
}

#[test]
fn ps5_pgid_reuse_guard() {
    // PGID 生命周期 / PID 重用防护：终止后再次 terminate 不发送信号。
    let pid = fork_setsid_ignore_term();
    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    let mut sup =
        ProcessSupervisor::new_unix(pgid, cfg()).with_alive_check(Box::new(move || alive(pid)));
    let _ = sup.terminate();
    // 终止后再调用返回 AlreadyExited（不会向可能复用的 pgid 发信号）。
    assert_eq!(sup.terminate(), TerminateOutcome::AlreadyExited);
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    eprintln!("[ps5] 终止后防护生效，pgid={pgid}");
}
