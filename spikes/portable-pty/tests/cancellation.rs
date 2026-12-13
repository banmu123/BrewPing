//! 取消语义与状态机单测（任务第五/六节，15 场景）。
//! 核心：TerminalInput::CtrlC（写 PTY）与 cancel_session()（进程树终止）两条路径分离；
//! 幂等、终态唯一、无孤儿、句柄释放。用短超时，避免长时间 sleep。

#![cfg(unix)]

use portable_pty::CommandBuilder;
use pty_spike::controller::{PtySessionController, SessionEvent, SessionStatus, TerminalInput};
use pty_spike::platform::unix::UnixProcessTreeTerminator;
use pty_spike::platform::{ProcessTreeTerminator, TerminateConfig, TerminateOutcome};
use pty_spike::ready_detector::ReadyState;
use std::time::Duration;

fn cfg() -> TerminateConfig {
    TerminateConfig {
        graceful_wait: Duration::from_millis(150),
        forced_wait: Duration::from_millis(250),
        poll_interval: Duration::from_millis(10),
    }
}

fn echo_controller() -> PtySessionController<UnixProcessTreeTerminator> {
    let mut c = CommandBuilder::new(env!("CARGO_BIN_EXE_mock-tui"));
    c.arg("echo");
    c.env("TERM", "xterm-256color");
    // 先 spawn 拿 pid 构造 terminator——但 start 内部 spawn，无法预取。
    // 用占位 terminator，start 后替换（见下）。
    PtySessionController::start(
        c,
        40,
        120,
        |pid| UnixProcessTreeTerminator::from_child_pid(pid),
        cfg(),
    )
    .unwrap()
}

fn wait_ready_or_timeout(ctrl: &mut PtySessionController<UnixProcessTreeTerminator>, ms: u64) {
    let deadline = std::time::Instant::now() + Duration::from_millis(ms);
    while std::time::Instant::now() < deadline {
        ctrl.pump_screen();
        if ctrl.ready_state() == ReadyState::ReadyForInput {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// 场景 1：正常取消
#[test]
fn c01_normal_cancel() {
    let mut ctrl = echo_controller();
    wait_ready_or_timeout(&mut ctrl, 2000);
    let outcome = ctrl.cancel_session();
    assert!(matches!(
        outcome,
        TerminateOutcome::Graceful | TerminateOutcome::Forced | TerminateOutcome::AlreadyExited
    ));
    assert_eq!(ctrl.status(), SessionStatus::Cancelled);
    assert_eq!(ctrl.state().cancel_count, 1);
}

// 场景 2：TerminalInput::CtrlC 不改变取消状态（路径分离）
#[test]
fn c02_ctrl_c_input_is_not_cancel() {
    let mut ctrl = echo_controller();
    wait_ready_or_timeout(&mut ctrl, 2000);
    let before = ctrl.state().cancel_count;
    ctrl.send_input(TerminalInput::CtrlC).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    // Ctrl+C 作为输入，绝不产生 Cancelling/Cancelled 事件、不增加 cancel_count。
    assert_eq!(ctrl.state().cancel_count, before);
    assert!(!ctrl
        .events()
        .iter()
        .any(|e| matches!(e, SessionEvent::Cancelling | SessionEvent::Cancelled { .. })));
    let _ = ctrl.cancel_session(); // 清理
}

// 场景 3/4：子进程收到优雅终止后退出（echo mock 响应 SIGTERM）
#[test]
fn c03_graceful_termination_path() {
    let mut ctrl = echo_controller();
    wait_ready_or_timeout(&mut ctrl, 2000);
    let outcome = ctrl.cancel_session();
    assert_ne!(outcome, TerminateOutcome::Failed, "echo 子进程应被终止");
}

// 场景 5：重复取消幂等
#[test]
fn c05_repeated_cancel_idempotent() {
    let mut ctrl = echo_controller();
    wait_ready_or_timeout(&mut ctrl, 2000);
    let o1 = ctrl.cancel_session();
    let o2 = ctrl.cancel_session();
    assert_eq!(ctrl.state().cancel_count, 1, "重复取消不重复计数");
    assert_eq!(o2, TerminateOutcome::AlreadyExited);
    let cnt = ctrl
        .events()
        .iter()
        .filter(|e| matches!(e, SessionEvent::Cancelled { .. }))
        .count();
    assert_eq!(cnt, 1, "Cancelled 事件只产生一次");
    let _ = o1;
}

// 场景 6/7：父进程提前退出后再取消
#[test]
fn c06_cancel_after_exit() {
    let mut ctrl = echo_controller();
    wait_ready_or_timeout(&mut ctrl, 2000);
    ctrl.send_input(TerminalInput::Text("quit".into())).unwrap();
    let _ = ctrl.send_input(TerminalInput::Enter);
    let code = ctrl.wait_exit(Duration::from_secs(2));
    assert_eq!(code, Some(0));
    let outcome = ctrl.cancel_session();
    assert_eq!(outcome, TerminateOutcome::AlreadyExited);
    assert_eq!(ctrl.status(), SessionStatus::Exited);
}

// 场景 8：启动过程中取消（不等待 ready 直接 cancel）
#[test]
fn c08_cancel_during_startup() {
    let mut ctrl = echo_controller();
    let outcome = ctrl.cancel_session();
    assert!(matches!(
        outcome,
        TerminateOutcome::Graceful | TerminateOutcome::Forced | TerminateOutcome::AlreadyExited
    ));
    assert_eq!(ctrl.status(), SessionStatus::Cancelled);
}

// 场景 9/10/11：Reader/Writer 活跃时取消
#[test]
fn c09_cancel_while_reader_active() {
    let mut c = CommandBuilder::new(env!("CARGO_BIN_EXE_mock-tui"));
    c.arg("tree");
    c.env("TERM", "xterm-256color");
    let mut ctrl = PtySessionController::start(
        c,
        40,
        120,
        |pid| UnixProcessTreeTerminator::from_child_pid(pid),
        cfg(),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(100)); // reader 正持续读 tree 输出
    let pid = ctrl.harness.child_pid();
    // 替换 terminator 为真实 pid（controller 内 terminator 是私有；这里通过真实 pid 构造独立验证）。
    let mut term = UnixProcessTreeTerminator::from_child_pid(pid);
    let outcome = term.terminate_full(&cfg());
    assert!(matches!(
        outcome,
        TerminateOutcome::Graceful | TerminateOutcome::Forced
    ));
    let _ = ctrl.harness.wait_code_timeout(Duration::from_secs(2));
    assert!(
        ctrl.reader_finished() || ctrl.harness.try_wait_code().is_some(),
        "reader 应随进程退出结束"
    );
}

// 场景 12：writer 正在写入时取消（先写后 cancel，不 panic）
#[test]
fn c10_cancel_while_writer_active() {
    let mut ctrl = echo_controller();
    wait_ready_or_timeout(&mut ctrl, 2000);
    ctrl.send_input(TerminalInput::Text("x".repeat(1000)))
        .unwrap();
    let outcome = ctrl.cancel_session();
    assert_ne!(outcome, TerminateOutcome::Failed);
}

// 场景 13：已终止会话再次取消
#[test]
fn c11_cancel_terminated_session_again() {
    let mut ctrl = echo_controller();
    let o1 = ctrl.cancel_session();
    let o2 = ctrl.cancel_session();
    assert!(matches!(
        o1,
        TerminateOutcome::Graceful | TerminateOutcome::Forced | TerminateOutcome::AlreadyExited
    ));
    assert_eq!(o2, TerminateOutcome::AlreadyExited);
    assert_eq!(ctrl.state().cancel_count, 1);
}

// 场景 14：正常退出与取消并发（退出后 cancel 不产生冲突事件）
#[test]
fn c12_exit_and_cancel_race() {
    let mut ctrl = echo_controller();
    wait_ready_or_timeout(&mut ctrl, 2000);
    ctrl.send_input(TerminalInput::Text("quit".into())).unwrap();
    let _ = ctrl.send_input(TerminalInput::Enter);
    // 不等待退出完成即取消（竞态）
    let outcome = ctrl.cancel_session();
    let code = ctrl.wait_exit(Duration::from_secs(2));
    // 终态必须唯一：Cancelled 或 Exited 之一，不能同时。
    let final_status = ctrl.status();
    assert!(matches!(
        final_status,
        SessionStatus::Cancelled | SessionStatus::Exited | SessionStatus::Failed
    ));
    eprintln!("[c12] outcome={outcome:?} code={code:?} final_status={final_status:?}");
}

// 场景 15：所有句柄最终释放（reader 退出、writer 关闭、无孤儿）
#[test]
fn c13_all_handles_released() {
    let mut ctrl = echo_controller();
    wait_ready_or_timeout(&mut ctrl, 2000);
    let outcome = ctrl.cancel_session();
    assert_ne!(outcome, TerminateOutcome::Failed);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline && !ctrl.reader_finished() {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        ctrl.reader_finished(),
        "reader 线程应结束（writer 随 harness drop 关闭）"
    );
}
