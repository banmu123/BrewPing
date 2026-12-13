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

// ─── Phase 5 补充：进程组级终止语义 ─────────────────────────────────────────

/// fork 一个 setsid 的 leader，它再 fork 一个忽略 SIGTERM 的孙进程，然后 leader 立即退出。
/// 返回 (leader_pid, 孙进程 pid)。孙进程 pid 通过管道写回，避免竞态读取。
#[cfg(unix)]
fn fork_leader_with_surviving_grandchild() -> (u32, u32) {
    use std::io::Read;
    let mut fds = [0i32; 2];
    unsafe {
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
    }
    let (rd, wr) = (fds[0], fds[1]);

    let leader = unsafe { libc::fork() };
    if leader == 0 {
        // 子进程：建立新会话（pgid = 自身 pid）
        unsafe {
            libc::close(rd);
            libc::setsid();
        }
        let grandchild = unsafe { libc::fork() };
        if grandchild == 0 {
            // 孙进程：忽略 SIGTERM，长期存活
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
                libc::close(wr);
            }
            loop {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        // 孙进程 pid 写回父测试进程
        let bytes = format!("{}", grandchild).into_bytes();
        unsafe {
            libc::write(wr, bytes.as_ptr() as *const libc::c_void, bytes.len());
            libc::close(wr);
            libc::_exit(0); // leader 立即退出，但孙进程仍在同一进程组
        }
    }
    unsafe { libc::close(wr) };
    let mut buf = [0u8; 32];
    let n = unsafe { libc::read(rd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    let mut reader = std::io::Cursor::new(&buf[..n.max(0) as usize]);
    let mut s = String::new();
    let _ = reader.read_to_string(&mut s);
    unsafe { libc::close(rd) };
    let grandchild: u32 = s.trim().parse().unwrap_or(0);
    // 回收 leader：否则僵尸进程仍占着进程组，会让"组已消失"永远不成立
    // （真实产品里 portable-pty 的 Child::try_wait 会负责 reap）。
    unsafe {
        let mut st: libc::c_int = 0;
        libc::waitpid(leader as libc::pid_t, &mut st, 0);
    }
    (leader as u32, grandchild)
}

#[test]
fn ps6_leader_exit_does_not_shield_process_group() {
    // leader 已退出（alive 回调 false），但孙进程仍在同一进程组：
    // 必须终止整组，而不是 AlreadyExited。
    let (leader, grandchild) = fork_leader_with_surviving_grandchild();
    assert!(grandchild > 0, "应拿到孙进程 pid");
    let pgid = unsafe { libc::getpgid(leader as libc::pid_t) };
    // leader 退出后 getpgid 可能失败，用 leader 自身 pid 作为组 id（setsid 保证相等）
    let pgid = if pgid > 0 { pgid } else { leader as i32 };

    let mut sup = ProcessSupervisor::new_unix(pgid, cfg())
        // 只报告 leader 已退出：正是旧实现会误判 AlreadyExited 的输入
        .with_alive_check(Box::new(|| false));

    let outcome = sup.terminate();
    assert_ne!(
        outcome,
        TerminateOutcome::AlreadyExited,
        "leader 退出不等于组已清空"
    );
    assert_ne!(outcome, TerminateOutcome::Failed, "应有能力清理组内残留");
    // 真实进程状态：孙进程必须消失
    std::thread::sleep(Duration::from_millis(120));
    assert!(!alive(grandchild), "孙进程应被进程组终止清理");
    unsafe { libc::kill(grandchild as libc::pid_t, libc::SIGKILL) };
}

#[test]
fn ps7_failed_signal_keeps_retryable() {
    // 安全闸门：pgid 等于自身进程组 → 拒绝发信号（Failed），且**不得**标记 terminated，
    // 以便后续重试；旧实现第一次就置 terminated，第二次会谎报 AlreadyExited。
    let own = unsafe { libc::getpgrp() };
    let mut sup = ProcessSupervisor::new_unix(own, cfg()).with_alive_check(Box::new(|| true));
    let first = sup.terminate();
    assert_eq!(first, TerminateOutcome::Failed);
    let second = sup.terminate();
    assert_eq!(second, TerminateOutcome::Failed, "失败后必须仍可重试");
}
