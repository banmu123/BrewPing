//! 就绪检测状态机确定性单测（13 场景，任务第四节）。
//! 核心：ReadyDetector 只看当前屏幕快照，不看原始流。清除的 Ask anything 不再触发 Ready。

use pty_spike::ready_detector::{ProcessFacts, ReadyDetector, ReadyState};
use pty_spike::terminal_screen::TerminalScreen;

const ALIVE: ProcessFacts = ProcessFacts {
    alive: true,
    exit_code: None,
};
const DEAD: ProcessFacts = ProcessFacts {
    alive: false,
    exit_code: Some(0),
};
const R: u16 = 40;
const C: u16 = 120;

fn screen_from(bytes: &[u8]) -> TerminalScreen {
    let mut s = TerminalScreen::new(R, C);
    s.process(bytes);
    s
}

/// 模拟 OpenTUI 就绪屏幕：alternate screen + bracketed paste + Ask anything… + 输入框。
fn opentui_ready_bytes() -> Vec<u8> {
    let mut v = b"\x1b[?1049h\x1b[?2004h".to_vec();
    v.extend_from_slice(b"\x1b[1;1HOpenCode v2.3.2\r\n");
    v.extend_from_slice(b"Ask anything\xe2\x80\xa6 \"What is the tech stack?\"\r\n");
    v.extend_from_slice(b"\xe2\x9d\xaf "); // ❯ 提示符
    v
}

#[test]
fn s01_ask_anything_normal() {
    let s = screen_from(&opentui_ready_bytes());
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::ReadyForInput
    );
}

#[test]
fn s02_ask_anything_across_chunks() {
    let mut s = TerminalScreen::new(R, C);
    let bytes = opentui_ready_bytes();
    // 逐字节喂入（最严苛 chunk 边界），仍应正确还原。
    for b in &bytes {
        s.process(&[*b]);
    }
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::ReadyForInput
    );
}

#[test]
fn s03_ask_anything_in_cleared_history() {
    // 先显示 Ask anything，再清屏重绘成忙碌态 → 当前屏幕无标记，不得 Ready。
    let mut s = TerminalScreen::new(R, C);
    s.process(&opentui_ready_bytes());
    s.process(b"\x1b[2J\x1b[H\x1b[1;1Hthinking... working on it");
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::Busy
    );
}

#[test]
fn s04_raw_has_marker_but_screen_not() {
    // 原始字节流拼起来有 "Ask anything"，但被 \x1b[2K 覆盖 → 当前屏幕没有。
    // 这是 Phase 2 证明的旧版误判场景；本检测器基于屏幕快照，不会误判。
    let mut s = TerminalScreen::new(R, C);
    s.process(b"Ask anything\r\n");
    s.process(b"\x1b[2K\r\x1b[1;1Hnow rendering result, no prompt here");
    let snap = s.snapshot();
    assert!(
        !snap.text.to_lowercase().contains("ask anything"),
        "当前屏幕不应含已覆盖标记"
    );
    let state = ReadyDetector::new().evaluate(&snap, ALIVE);
    assert_ne!(state, ReadyState::ReadyForInput, "不得因历史输出误判 Ready");
}

#[test]
fn s05_input_echo_present() {
    // 屏幕有输入回显、无就绪标记 → 不判 Ready（保守 Unknown/Busy）。
    let mut s = TerminalScreen::new(R, C);
    s.process(b"\x1b[?1049h\x1b[?2004h");
    s.process(b"\x1b[1;1Hyou typed: hello world");
    let state = ReadyDetector::new().evaluate(&s.snapshot(), ALIVE);
    assert!(!matches!(state, ReadyState::ReadyForInput));
}

#[test]
fn s06_tui_redraw_still_ready() {
    // 重绘后再次显示 Ask anything → 仍应 Ready（当前屏幕为准，不累积历史）。
    let mut s = TerminalScreen::new(R, C);
    s.process(&opentui_ready_bytes());
    s.process(b"\x1b[2J\x1b[H"); // 清屏
    s.process(&opentui_ready_bytes()); // 重绘就绪态
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::ReadyForInput
    );
}

#[test]
fn s07_alternate_screen_toggle() {
    // alternate screen 切换本身不改变就绪判定，只看当前屏幕文本。
    let mut s = TerminalScreen::new(R, C);
    s.process(&opentui_ready_bytes());
    assert!(s.snapshot().alternate_screen);
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::ReadyForInput
    );
    // 退出 alternate screen 并回到无标记主屏 → Unknown/Starting，不再 Ready。
    s.process(b"\x1b[?1049l\x1b[2J\x1b[Hmain screen");
    let state = ReadyDetector::new().evaluate(&s.snapshot(), ALIVE);
    assert_ne!(state, ReadyState::ReadyForInput);
}

#[test]
fn s08_unknown_control_sequence_does_not_break() {
    // 不认识的 OSC / DCS 序列不应破坏后续屏幕文本解析。
    let mut s = TerminalScreen::new(R, C);
    s.process(b"\x1bP+q4d73\x1b\\"); // DCS query
    s.process(b"\x1b]9999;unknown-osc\x07"); // 未知 OSC
    s.process(&opentui_ready_bytes());
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::ReadyForInput
    );
}

#[test]
fn s09_osc_split_across_chunks() {
    let mut s = TerminalScreen::new(R, C);
    let osc = b"\x1b]11;rgb:0000/0000/0000\x07";
    for (i, b) in osc.iter().enumerate() {
        s.process(&[*b]);
        if i == 5 {
            s.process(&opentui_ready_bytes()[..10]);
        } // 插入其它 chunk
    }
    s.process(b"\x1b[1;1HAsk anything\xe2\x80\xa6");
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::ReadyForInput
    );
}

#[test]
fn s10_kitty_keyboard_sequence() {
    let mut s = TerminalScreen::new(R, C);
    s.process(b"\x1b[>0q\x1b[?2031h\x1b[?u"); // Kitty keyboard protocol
    s.process(b"\x1b[1;1HAsk anything\xe2\x80\xa6");
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::ReadyForInput
    );
}

#[test]
fn s11_non_ascii_marker_and_text() {
    let mut s = TerminalScreen::new(R, C);
    s.process("Ask anything… 咖啡☕ 输入框".as_bytes());
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::ReadyForInput
    );
}

#[test]
fn s12_empty_screen_is_starting() {
    let s = TerminalScreen::new(R, C);
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::Starting
    );
}

#[test]
fn s13_process_exited_overrides_screen() {
    // 屏幕仍显示 Ask anything，但进程已退出 → Exited 优先，避免残留屏幕误判 Ready。
    let s = screen_from(&opentui_ready_bytes());
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), DEAD),
        ReadyState::Exited
    );
}

#[test]
fn s14_busy_marker_over_ready_marker() {
    // 忙碌特征优先于就绪标记（重绘瞬间的保守判定）。
    let mut s = TerminalScreen::new(R, C);
    s.process(b"Ask anything... thinking... ");
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::Busy
    );
}
