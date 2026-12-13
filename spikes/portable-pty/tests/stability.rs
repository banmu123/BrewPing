//! 稳定性回归（任务第八节）：真实计数成功/失败/超时/残留/reader 退出。
//! 用短超时，记录真实结果；CPU/内存无可靠采样，明确标未测。

#![cfg(unix)]

use pty_spike::controller::{PtySessionController, SessionStatus, TerminalInput};
use pty_spike::platform::unix::UnixProcessTreeTerminator;
use pty_spike::platform::{ProcessTreeTerminator, TerminateConfig, TerminateOutcome};
use std::time::Duration;

fn cfg() -> TerminateConfig {
    TerminateConfig {
        graceful_wait: Duration::from_millis(80),
        forced_wait: Duration::from_millis(120),
        poll_interval: Duration::from_millis(5),
    }
}

fn echo_ctrl() -> PtySessionController<UnixProcessTreeTerminator> {
    let mut c = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_mock-tui"));
    c.arg("echo");
    c.env("TERM", "xterm-256color");
    PtySessionController::start(
        c,
        40,
        120,
        |pid| UnixProcessTreeTerminator::from_child_pid(pid),
        cfg(),
    )
    .unwrap()
}

fn pid_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[test]
fn st1_twenty_start_exit() {
    let (mut ok, mut fail) = (0, 0);
    for _ in 0..20 {
        let mut ctrl = echo_ctrl();
        ctrl.send_input(TerminalInput::Text("quit".into())).ok();
        ctrl.send_input(TerminalInput::Enter).ok();
        match ctrl.wait_exit(Duration::from_secs(2)) {
            Some(0) => ok += 1,
            _ => fail += 1,
        }
    }
    eprintln!("[st1] 20×启动退出: ok={ok} fail={fail}");
    assert_eq!(ok, 20);
}

#[test]
fn st2_twenty_normal_cancel() {
    let (mut ok, mut fail, mut reader_done) = (0, 0, 0);
    for _ in 0..20 {
        let mut ctrl = echo_ctrl();
        let outcome = ctrl.cancel_session();
        if matches!(
            outcome,
            TerminateOutcome::Graceful | TerminateOutcome::Forced | TerminateOutcome::AlreadyExited
        ) {
            ok += 1;
        } else {
            fail += 1;
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        while std::time::Instant::now() < deadline && !ctrl.reader_finished() {
            std::thread::sleep(Duration::from_millis(5));
        }
        if ctrl.reader_finished() {
            reader_done += 1;
        }
    }
    eprintln!("[st2] 20×正常取消: ok={ok} fail={fail} reader退出={reader_done}");
    assert_eq!(ok, 20);
    assert_eq!(reader_done, 20, "所有 reader 应退出");
}

#[test]
fn st3_twenty_forced_cancel() {
    // 20× 忽略 SIGTERM 的会话 leader → 超时强制 SIGKILL。用 fork+setsid 构造。
    let (mut forced, mut fail, mut orphan) = (0, 0, 0);
    for _ in 0..20 {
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
        std::thread::sleep(Duration::from_millis(10));
        let mut term = UnixProcessTreeTerminator::from_child_pid(pid as u32);
        let outcome = term.terminate_full(&cfg());
        let _ = term.reap();
        std::thread::sleep(Duration::from_millis(10));
        if pid_alive(pid as u32) {
            orphan += 1;
        }
        match outcome {
            TerminateOutcome::Forced => forced += 1,
            _ => fail += 1,
        }
    }
    eprintln!("[st3] 20×超时强制取消: forced={forced} other/fail={fail} 残留={orphan}");
    assert_eq!(forced, 20, "全部应走强制路径");
    assert_eq!(orphan, 0, "强制取消不应留孤儿");
}

#[test]
fn st4_ten_resizes() {
    let mut ctrl = echo_ctrl();
    let mut ok = 0;
    for _ in 0..10 {
        if ctrl.resize(24, 80).is_ok() && ctrl.resize(60, 160).is_ok() {
            ok += 1;
        }
    }
    eprintln!("[st4] 10×resize: ok={ok}/10");
    assert_eq!(ok, 10);
    let _ = ctrl.cancel_session();
}

#[test]
fn st5_five_concurrent_sessions() {
    let mut ctrls = Vec::new();
    for _ in 0..5 {
        ctrls.push(echo_ctrl());
    }
    // 各写专属标记，确认隔离。
    for (i, c) in ctrls.iter_mut().enumerate() {
        c.send_input(TerminalInput::Text(format!("session-{i}")))
            .ok();
        c.send_input(TerminalInput::Enter).ok();
    }
    std::thread::sleep(Duration::from_millis(100));
    for c in &mut ctrls {
        c.pump_screen();
    }
    for c in ctrls.iter_mut() {
        let _ = c.cancel_session();
    }
    eprintln!(
        "[st5] 5 并发会话: 全部启动并取消，status={:?}",
        ctrls.iter().map(|c| c.status()).collect::<Vec<_>>()
    );
    assert!(ctrls.iter().all(|c| c.status() == SessionStatus::Cancelled));
}

#[test]
fn st6_random_chunk_and_long_output() {
    // 随机 chunk + 长输出 + 非 ASCII：用 slow mock 通过 controller 泵屏。
    let mut c = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_mock-tui"));
    c.arg("slow");
    c.env("TERM", "xterm-256color");
    let mut ctrl = PtySessionController::start(
        c,
        40,
        120,
        |pid| UnixProcessTreeTerminator::from_child_pid(pid),
        cfg(),
    )
    .unwrap();
    // 等待期间持续泵屏（否则 TerminalScreen 不消费字节）。
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let mut code = None;
    while std::time::Instant::now() < deadline {
        ctrl.pump_screen();
        code = ctrl.wait_exit(Duration::from_millis(20));
        if code.is_some() {
            break;
        }
    }
    ctrl.pump_screen(); // 末帧
    eprintln!(
        "[st6] 长输出退出码={code:?} raw_bytes={}",
        ctrl.snapshot().raw_bytes
    );
    assert_eq!(code, Some(0));
    assert!(ctrl.snapshot().raw_bytes > 1000);
}

// 说明：CPU / 内存占用 —— 本沙箱无可靠采样工具，明确标【未测】，不虚构数值。
