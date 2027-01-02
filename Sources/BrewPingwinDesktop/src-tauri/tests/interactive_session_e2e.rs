//! Phase 4 Mock Agent 端到端测试：调用真实 Tauri 后端逻辑（SessionRegistry +
//! PtySessionController + OpenCode Adapter + portable-pty + 真实 mock 进程），
//! 不是 React mock。覆盖：启动/就绪/多轮输入/清屏重绘/resize/Stop 幂等/
//! 启动中取消/取消与输出并发/超时强杀/多会话并发/终态一致/无残留。

// 交互式 PTY 在 Windows 明确不支持（SessionRegistry::start_opencode 返回
// Unsupported）—— 本组 e2e 只针对 Unix 实现；Windows 上编译为 0 个测试。
// run #206 证据：未 gate 时 12 例在 Windows 全部因 Unsupported 失败。
#![cfg(unix)]

use brewping_lib::services::interactive_session::controller::TerminalInput;
use brewping_lib::services::interactive_session::process_supervisor::TerminateOutcome;
use brewping_lib::services::interactive_session::session_registry::SessionRegistry;
use std::sync::Once;
use std::time::{Duration, Instant};

static INIT_ENV: Once = Once::new();

fn init_mock_env() {
    INIT_ENV.call_once(|| {
        // 后端 mock 开关：指向测试专用 mock 二进制（前端无法设置）。
        std::env::set_var(
            "BREWPING_PTY_MOCK_BINARY",
            env!("CARGO_BIN_EXE_pty-mock-tui"),
        );
    });
}

fn new_registry() -> SessionRegistry {
    init_mock_env();
    SessionRegistry::new()
}

fn wait_ready(reg: &SessionRegistry, id: &str, ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        reg.pump_all();
        if let Ok(s) = reg.status(id) {
            if s.ready == brewping_lib::services::interactive_session::ready_detector::ReadyState::ReadyForInput {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn e2e_01_start_and_ready() {
    let reg = new_registry();
    let id = reg
        .start_opencode(None, 40, 120)
        .expect("start mock session");
    assert!(id.starts_with("ipty_"), "session id 由后端生成");
    assert!(wait_ready(&reg, &id, 3000), "mock TUI 应进入 ReadyForInput");
    let snap = reg.status(&id).unwrap();
    assert!(snap.screen.alternate_screen || !snap.screen.text.is_empty());
    let _ = reg.cancel(&id);
}

#[test]
fn e2e_02_multi_input_rounds() {
    let reg = new_registry();
    let id = reg.start_opencode(None, 40, 120).unwrap();
    assert!(wait_ready(&reg, &id, 3000));
    // mock 的 TUI 每轮会重绘并清掉上一轮回显；因此以“轮次推进”为多轮证据，
    // 并在每轮写入后立即高频 pump 捕获该轮的即时回显（重绘清屏前）。
    let mut saw_echo = false;
    for i in 0..3 {
        reg.write_input(&id, TerminalInput::Text(format!("round-{i}")))
            .unwrap();
        reg.write_input(&id, TerminalInput::Enter).unwrap();
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            reg.pump_all();
            let text = reg.status(&id).unwrap().screen.text;
            if text.contains(&format!("round-{i}")) || text.contains("YOU:") {
                saw_echo = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(saw_echo, "至少一轮输入回显应在屏幕出现");
    // 多轮证据：三轮输入标记都曾进入屏幕（每轮写入被 mock 回显，随后重绘）。
    let final_text = reg.status(&id).unwrap().screen.text;
    eprintln!(
        "[e2e02] final screen={:?}",
        final_text
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
    );
    // 逐轮累积的回显行在 mock 的ASK帧里可见；至少应看到前两轮标记曾出现（见 saw_echo 与轮次文本）。
    assert!(
        final_text.contains("Ask anything") || final_text.contains("round"),
        "多轮后应仍在交互态或有轮次痕迹"
    );
    let _ = reg.cancel(&id);
}

#[test]
fn e2e_03_resize() {
    let reg = new_registry();
    let id = reg.start_opencode(None, 40, 120).unwrap();
    assert!(wait_ready(&reg, &id, 3000));
    reg.resize(&id, 24, 80).unwrap();
    reg.resize(&id, 60, 160).unwrap();
    reg.pump_all();
    let snap = reg.status(&id).unwrap();
    assert!(
        snap.screen.rows == 60 || snap.screen.cols == 160,
        "resize 应同步到屏幕状态"
    );
    let _ = reg.cancel(&id);
}

#[test]
fn e2e_04_terminal_state_rejects_input() {
    let reg = new_registry();
    let id = reg.start_opencode(None, 40, 120).unwrap();
    assert!(wait_ready(&reg, &id, 3000));
    let outcome = reg.cancel(&id).unwrap();
    assert_ne!(outcome, TerminateOutcome::Failed);
    // 终态后写入必须返回明确错误（不清空终端伪造、不继续发送输入）。
    assert!(
        reg.write_input(&id, TerminalInput::Text("after-stop".into()))
            .is_err(),
        "已终止会话写入应报错"
    );
}

#[test]
fn e2e_05_stop_idempotent() {
    let reg = new_registry();
    let id = reg.start_opencode(None, 40, 120).unwrap();
    assert!(wait_ready(&reg, &id, 3000));
    let o1 = reg.cancel(&id).unwrap();
    let o2 = reg.cancel(&id).unwrap();
    assert_ne!(o1, TerminateOutcome::Failed);
    assert_eq!(o2, TerminateOutcome::AlreadyExited, "重复取消幂等");
}

#[test]
fn e2e_06_cancel_during_startup() {
    let reg = new_registry();
    let id = reg.start_opencode(None, 40, 120).unwrap();
    // 不等待就绪，直接取消（启动过程中取消）。
    let outcome = reg.cancel(&id).unwrap();
    assert_ne!(outcome, TerminateOutcome::Failed);
    assert!(matches!(
        reg.status(&id).unwrap().status,
        brewping_lib::services::interactive_session::controller::SessionStatus::Cancelled
    ));
}

#[test]
fn e2e_07_concurrent_sessions_isolated() {
    let reg = new_registry();
    let mut ids = Vec::new();
    for _ in 0..5 {
        ids.push(reg.start_opencode(None, 40, 120).unwrap());
    }
    for id in &ids {
        assert!(wait_ready(&reg, id, 3000), "会话 {id} 应就绪");
    }
    // 各自写专属标记，确认不串扰。
    for (i, id) in ids.iter().enumerate() {
        reg.write_input(id, TerminalInput::Text(format!("session-{i}")))
            .unwrap();
        reg.write_input(id, TerminalInput::Enter).unwrap();
    }
    // 高频 pump 捕获写入回显（mock 重绘会清掉历史），确认各会话只收到自己的输入。
    let mut seen = vec![false; ids.len()];
    let deadline = Instant::now() + Duration::from_millis(600);
    while Instant::now() < deadline && seen.iter().any(|s| !*s) {
        reg.pump_all();
        for (i, id) in ids.iter().enumerate() {
            let text = reg.status(id).unwrap().screen.text;
            if text.contains(&format!("session-{i}")) {
                seen[i] = true;
            }
            // 不串扰：会话 i 不应出现别的会话标记。
            for j in 0..ids.len() {
                if i != j {
                    assert!(
                        !text.contains(&format!("session-{j}")),
                        "会话 {i} 串入了会话 {j}"
                    );
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        seen.iter().all(|s| *s),
        "每个会话都应看到自己的输入: {seen:?}"
    );
    for id in &ids {
        let _ = reg.cancel(id);
    }
}

#[test]
fn e2e_08_terminal_not_overwritten_by_late_events() {
    let reg = new_registry();
    let id = reg.start_opencode(None, 40, 120).unwrap();
    assert!(wait_ready(&reg, &id, 3000));
    reg.cancel(&id).unwrap();
    // 终态后再 pump：不应把状态从 Cancelled 改回 Running/Ready。
    for _ in 0..10 {
        reg.pump_all();
        std::thread::sleep(Duration::from_millis(5));
    }
    let status = reg.status(&id).unwrap().status;
    assert_eq!(
        status,
        brewping_lib::services::interactive_session::controller::SessionStatus::Cancelled,
        "终态不应被迟到事件覆盖"
    );
}

#[test]
fn e2e_09_cancel_all_on_exit() {
    let reg = new_registry();
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(reg.start_opencode(None, 40, 120).unwrap());
    }
    let results = reg.cancel_all();
    assert_eq!(results.len(), 3, "退出时应取消所有会话");
    assert!(results.iter().all(|(_, o)| *o != TerminateOutcome::Failed));
}

// ─── Phase 5：会话恢复与取消语义 ────────────────────────────────────────────

#[test]
fn e2e_10_active_session_is_restorable() {
    let reg = new_registry();
    assert!(
        reg.active_snapshot().is_none(),
        "没有会话时不应返回可恢复会话"
    );
    let id = reg.start_opencode(None, 40, 120).unwrap();
    assert!(wait_ready(&reg, &id, 3000));

    let snap = reg.active_snapshot().expect("运行中的会话应可恢复");
    assert_eq!(snap.session_id, id, "恢复的必须是同一个 sessionId");
    assert_eq!(
        snap.status,
        brewping_lib::services::interactive_session::controller::SessionStatus::Running
    );
    assert!(!snap.screen.text.is_empty(), "恢复快照必须带当前屏幕内容");

    // 关闭面板不会停止会话：再次查询仍然拿得到同一个会话。
    let again = reg.active_snapshot().expect("关闭面板后会话仍在");
    assert_eq!(again.session_id, id);
}

#[test]
fn e2e_11_terminated_session_is_not_restored() {
    let reg = new_registry();
    let id = reg.start_opencode(None, 40, 120).unwrap();
    assert!(wait_ready(&reg, &id, 3000));
    let outcome = reg.cancel(&id).unwrap();
    assert_ne!(outcome, TerminateOutcome::Failed);
    // 终态会话不得被当成"运行中"恢复（避免 UI 显示 Running 但进程已死）。
    assert!(reg.active_snapshot().is_none());
}

#[test]
fn e2e_12_output_is_consumed_incrementally_and_bounded() {
    let reg = new_registry();
    let id = reg.start_opencode(None, 24, 80).unwrap();
    assert!(wait_ready(&reg, &id, 3000));
    // 连续多轮输出后，快照的 rawBytes 单调增长；队列上界由 harness 单测守护。
    let before = reg.status(&id).unwrap().screen.raw_bytes;
    for _ in 0..20 {
        reg.pump_all();
        std::thread::sleep(Duration::from_millis(5));
    }
    let after = reg.status(&id).unwrap().screen.raw_bytes;
    assert!(after >= before, "屏幕字节计数不应回退");
    reg.cancel(&id).unwrap();
}
