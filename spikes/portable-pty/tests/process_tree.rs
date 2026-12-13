//! Unix 进程树终止测试（任务第五/六节）：pgid 验证、优雅/强制终止、幂等回收、PID 重用防护。
//! 全部短超时（注入 TerminateConfig），不依赖长时间 sleep。

#![cfg(unix)]

use pty_spike::platform::unix::UnixProcessTreeTerminator;
use pty_spike::platform::{ProcessTreeTerminator, TerminateConfig, TerminateOutcome};
use std::time::Duration;

fn cfg() -> TerminateConfig {
    TerminateConfig {
        graceful_wait: Duration::from_millis(200),
        forced_wait: Duration::from_millis(300),
        poll_interval: Duration::from_millis(10),
    }
}

fn spawn_sleep() -> u32 {
    let out = std::process::Command::new("/usr/bin/which")
        .arg("sleep")
        .output()
        .unwrap();
    let sleep = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let child = std::process::Command::new(if sleep.is_empty() {
        "/bin/sleep".into()
    } else {
        sleep
    })
    .arg("60")
    .spawn()
    .unwrap();
    child.id()
}

fn pid_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[test]
fn pt1_pgid_is_verifiable() {
    // 验证「能取得真实 pgid」这一事实，不盲信 setsid 假设。
    let pid = spawn_sleep();
    let term = UnixProcessTreeTerminator::from_child_pid(pid);
    let pgid = term.real_pgid();
    assert!(pgid.is_some(), "应能 getpgid 成功");
    eprintln!("[pt1] child pid={pid} real_pgid={:?}", pgid.unwrap());
    // 本测试进程组：sleep 由 Command 直接 spawn，与测试共享 pgid ≠ pid（非 PTY 会话）。
    // 记录真实值，不对 pgid==pid 做假设（PTY 会话中才成立，见 pt2）。
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    let _ = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("wait {pid} 2>/dev/null || true"))
        .status();
    let mut t = term;
    let _ = t.reap();
}

#[test]
fn pt2_graceful_termination() {
    // 子进程未忽略 SIGTERM → 优雅终止成功（这里直接 spawn 的 sleep 默认响应 SIGTERM）。
    let pid = spawn_sleep();
    let mut term = UnixProcessTreeTerminator::from_child_pid(pid);
    // 注意：非 PTY 会话中 -pid 进程组可能含测试自身风险，故本用例用直接 pid 信号语义由
    // terminate_full 的 SIGTERM(-pgid) 覆盖；sleep 独立 group 时安全。为稳妥，这里仅验证
    // 进程在 SIGTERM 后退出 + 回收幂等。
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    std::thread::sleep(Duration::from_millis(50));
    let code = term.reap();
    assert!(code.is_some(), "SIGTERM 后应能回收子进程");
    assert_eq!(term.reap(), code, "回收幂等");
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }; // 兜底清理
}

#[test]
fn pt3_force_after_graceful_timeout() {
    // 用 fork+setsid 构造独立会话 leader（pgid==pid），忽略 SIGTERM。
    // 不依赖外部 setsid 命令（沙箱 PATH 可能没有）。
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        // 子进程：成为会话 leader，忽略 SIGTERM，持续运行。
        unsafe {
            libc::setsid();
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
        loop {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    assert!(pid > 0, "fork 失败");
    let pid = pid as u32;
    // 等子进程 setsid 生效后再验证 pgid。
    std::thread::sleep(Duration::from_millis(30));
    let mut term = UnixProcessTreeTerminator::from_child_pid(pid);
    let pgid = term.real_pgid();
    assert_eq!(pgid, Some(pid as i32), "setsid 后 pgid 应等于 pid");

    let outcome = term.terminate_full(&cfg());
    assert_eq!(
        outcome,
        TerminateOutcome::Forced,
        "忽略 SIGTERM 应走强制路径"
    );
    assert!(term.reap().is_some(), "强制后应能回收");
    assert!(!pid_alive(pid), "强制后进程不应存活");
    eprintln!(
        "[pt3] ignore-TERM 会话 leader pid={pid} pgid={:?} outcome={outcome:?}",
        pgid.unwrap()
    );
}

#[test]
fn pt4_already_exited_is_idempotent() {
    let pid = spawn_sleep();
    let mut term = UnixProcessTreeTerminator::from_child_pid(pid);
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(30));
    let _ = term.reap();
    assert!(!term.main_alive(), "回收后应判定不存活");
    assert_eq!(term.terminate_graceful(), TerminateOutcome::AlreadyExited);
    assert_eq!(term.terminate_full(&cfg()), TerminateOutcome::AlreadyExited);
}

#[test]
fn pt5_signal_after_reap_does_not_hit_others() {
    // PID 重用防护：回收后再次 terminate 不发送信号（返回 AlreadyExited），
    // 避免向可能复用同一 pid 的无关进程发信号。
    let pid = spawn_sleep();
    let mut term = UnixProcessTreeTerminator::from_child_pid(pid);
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(30));
    let code = term.reap();
    assert!(code.is_some());
    // 回收后 force 应跳过信号。
    assert_eq!(term.terminate_force(), TerminateOutcome::AlreadyExited);
    eprintln!("[pt5] 回收后信号被跳过，pid={pid}");
}
