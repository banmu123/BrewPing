//! OpenTUI 序列稳定性测试（任务第七节）：用 Phase 2 真实脱敏 fixture 验证
//! parser 不崩溃、不阻塞、清屏无残留、resize 后可用、长输出状态正确。
//! 不改写成熟 ANSI parser；只用 vt100 既有能力。

use pty_spike::ready_detector::{ProcessFacts, ReadyDetector, ReadyState};
use pty_spike::terminal_screen::TerminalScreen;
use std::time::{Duration, Instant};

const ALIVE: ProcessFacts = ProcessFacts {
    alive: true,
    exit_code: None,
};
const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/mock_tui/opentui_redacted.seq"
);

fn fixture() -> Vec<u8> {
    std::fs::read(FIXTURE).expect("read fixture")
}

#[test]
fn f01_fixture_parses_without_panic() {
    // 用超时保护，确保不永久阻塞（vt100 process 是同步纯函数，但仍验证耗时合理）。
    let bytes = fixture();
    let start = Instant::now();
    let mut s = TerminalScreen::new(40, 120);
    s.process(&bytes);
    assert!(start.elapsed() < Duration::from_secs(1), "解析不应耗时异常");
    let snap = s.snapshot();
    assert!(
        snap.alternate_screen,
        "fixture 含 ?1049h → alternate screen 生效"
    );
    assert!(
        snap.bracketed_paste,
        "fixture 含 ?2004h → bracketed paste 生效"
    );
    eprintln!(
        "[f01] bytes={} text_len={} alt={} paste={}",
        bytes.len(),
        snap.text.len(),
        snap.alternate_screen,
        snap.bracketed_paste
    );
}

#[test]
fn f02_incomplete_sequence_safe() {
    // 不完整控制序列（ESC 后截断）得到安全处理，不 panic，后续正常序列仍生效。
    let mut s = TerminalScreen::new(40, 120);
    s.process(b"\x1b]11;rgb:000"); // 截断 OSC，无 BEL/ST 结尾
    s.process(b"\x1b[?1049h\x1b[?2004h\x1b[2J\x1b[HAsk anything\xe2\x80\xa6");
    let snap = s.snapshot();
    assert_eq!(
        ReadyDetector::new().evaluate(&snap, ALIVE),
        ReadyState::ReadyForInput
    );
}

#[test]
fn f03_unknown_sequence_does_not_break_stream() {
    // 私有/未知 OSC、DCS 不破坏后续输入输出。
    let mut s = TerminalScreen::new(40, 120);
    s.process(b"\x1b]7501;?\x07\x1b]9999;whatever\x07\x1bP+q4d73\x1b\\");
    s.process(b"\x1b[2J\x1b[HAsk anything\xe2\x80\xa6 \"hello\"");
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::ReadyForInput
    );
}

#[test]
fn f04_clear_screen_removes_old_state() {
    // 清屏后不保留旧屏幕状态：旧标记消失，Ready 不再触发。
    let mut s = TerminalScreen::new(40, 120);
    s.process(&fixture());
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::ReadyForInput
    );
    s.process(b"\x1b[2J\x1b[H"); // 清屏
    s.process(b"now busy rendering results, prompt gone");
    let state = ReadyDetector::new().evaluate(&s.snapshot(), ALIVE);
    assert_ne!(state, ReadyState::ReadyForInput);
}

#[test]
fn f05_split_chunks_randomized() {
    // 随机 chunk 拆分（逐 1~7 字节），fixture 仍能正确解析。
    let bytes = fixture();
    let mut s = TerminalScreen::new(40, 120);
    let mut i = 0usize;
    let mut step = 1usize;
    while i < bytes.len() {
        let end = (i + step).min(bytes.len());
        s.process(&bytes[i..end]);
        i = end;
        step = (step % 7) + 1;
    }
    let snap = s.snapshot();
    assert!(snap.alternate_screen && snap.bracketed_paste);
    eprintln!(
        "[f05] randomized chunks parsed, text_len={}",
        snap.text.len()
    );
}

#[test]
fn f06_resize_repeated_stays_usable() {
    // 反复 resize 后 parser 仍可用，标记仍可识别。
    let mut s = TerminalScreen::new(40, 120);
    s.process(&fixture());
    for (r, c) in [(24, 80), (60, 160), (40, 120), (24, 80)] {
        s.resize(r, c);
        s.process(b"\x1b[2J\x1b[HAsk anything\xe2\x80\xa6");
        assert_eq!(
            ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
            ReadyState::ReadyForInput,
            "resize {r}x{c} 后应仍可识别"
        );
    }
}

#[test]
fn f07_long_output_state_correct() {
    // 长时间输出后状态仍正确：重复 fixture + 重绘，最后停在就绪态。
    let mut s = TerminalScreen::new(40, 120);
    for _ in 0..50 {
        s.process(&fixture());
    }
    s.process(b"\x1b[2J\x1b[HAsk anything\xe2\x80\xa6 final state");
    assert_eq!(
        ReadyDetector::new().evaluate(&s.snapshot(), ALIVE),
        ReadyState::ReadyForInput
    );
    assert!(s.snapshot().raw_bytes > 20_000, "长输出应累计大量字节");
}

#[test]
fn f08_raw_vs_screen_separation() {
    // 明确区分：原始输出含 OSC/序列文本，屏幕状态只含可见内容。
    let mut s = TerminalScreen::new(40, 120);
    s.process(&fixture());
    let snap = s.snapshot();
    assert!(
        !snap.text.contains("]1337;Capabilities"),
        "屏幕状态不应含 OSC 原始内容"
    );
    assert!(!snap.text.contains("?1049h"), "屏幕状态不应含 CSI 原始内容");
}
