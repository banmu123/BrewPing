//! 第二组实验：真实 ANSI/TUI 状态（关键实验）。
//! 验证：vt100 屏幕状态解析能否正确还原被清屏/重绘/覆盖/跨 chunk 拆分的 TUI；
//! 对比「原始字节搜索 Ask anything」与「屏幕状态检测」的差异。

use portable_pty::{CommandBuilder, PtySize};
use pty_spike::{raw_contains, screen_contains, screen_text, PtyHarness};
use std::time::Duration;

const ROWS: u16 = 40;
const COLS: u16 = 120;

fn mock_cmd(mode: &str) -> CommandBuilder {
    let mut c = CommandBuilder::new(env!("CARGO_BIN_EXE_mock-tui"));
    c.arg(mode);
    c.env("TERM", "xterm-256color");
    c
}

fn wait_for<F: Fn() -> bool>(pred: F, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    pred()
}

#[test]
fn t1_screen_state_restores_ask_anything() {
    let mut h = PtyHarness::spawn(
        mock_cmd("tui"),
        PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    // 等到屏幕状态出现 Ask anything（mock 故意把它拆到多个 chunk，且中间有重绘覆盖）。
    let ok = wait_for(
        || {
            let log = h.log();
            screen_contains(&log.raw, ROWS, COLS, "Ask anything")
        },
        Duration::from_secs(5),
    );
    assert!(ok, "vt100 屏幕状态应还原跨 chunk 的 Ask anything");

    let log = h.log();
    let screen = screen_text(&log.raw, ROWS, COLS);
    // 屏幕文本里不应残留被 clear-line 覆盖的中间态 thinking...（若解析器正确应用 \x1b[2K）。
    assert!(
        !screen.contains("thinking..."),
        "被覆盖的中间态不应残留在最终屏幕：{screen:?}"
    );
    assert!(
        screen.contains("ready"),
        "最终帧应包含 ready 状态：{screen:?}"
    );
    h.write(b"quit\r").unwrap();
    let _ = h.wait_code_timeout(Duration::from_secs(3));
}

#[test]
fn t2_raw_stream_vs_screen_state_difference() {
    // 证明「原始字节累积搜索」不可靠：thinking... 出现在原始流，但不在最终屏幕。
    let mut h = PtyHarness::spawn(
        mock_cmd("tui"),
        PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert!(wait_for(
        || screen_contains(&h.log().raw, ROWS, COLS, "Ask anything"),
        Duration::from_secs(5)
    ));
    let log = h.log();
    let raw_hit_thinking = raw_contains(&log.raw, "thinking...");
    let screen_hit_thinking = screen_contains(&log.raw, ROWS, COLS, "thinking...");
    assert!(
        raw_hit_thinking,
        "原始流里应能看到 thinking...（TUI 曾短暂写它）"
    );
    assert!(
        !screen_hit_thinking,
        "最终屏幕不应有 thinking...（已被 \x1b[2K 覆盖）"
    );
    // 这是核心结论：若直接搜原始流做状态判定，会把已擦除内容误判为当前状态。
    h.write(b"quit\r").unwrap();
    let _ = h.wait_code_timeout(Duration::from_secs(3));
}

#[test]
fn t3_ansi_redraw_overwrites_previous_frame() {
    let mut h = PtyHarness::spawn(
        mock_cmd("tui"),
        PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert!(wait_for(
        || screen_contains(&h.log().raw, ROWS, COLS, "Ask anything"),
        Duration::from_secs(5)
    ));
    // 连续 write 触发多轮重绘，round 递增，旧的 round 数字应被清屏覆盖。
    for _ in 0..3 {
        h.write(b"next\r").unwrap();
        std::thread::sleep(Duration::from_millis(250));
    }
    let log = h.log();
    let screen = screen_text(&log.raw, ROWS, COLS);
    assert!(screen.contains("round 4"), "应重绘到第 4 轮：{screen:?}");
    assert!(
        !screen.contains("round 1"),
        "旧帧 round 1 应被 \x1b[2J 清屏覆盖：{screen:?}"
    );
    h.write(b"quit\r").unwrap();
    let _ = h.wait_code_timeout(Duration::from_secs(3));
}

#[test]
fn t4_chunk_record_shows_split_ansi_and_marker() {
    let mut h = PtyHarness::spawn(
        mock_cmd("tui"),
        PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert!(wait_for(
        || screen_contains(&h.log().raw, ROWS, COLS, "Ask anything"),
        Duration::from_secs(5)
    ));
    let log = h.log();
    // 分块记录数量应显著 > 1，证明 ANSI 与标记确实跨 chunk 到达（不是一次性整帧）。
    assert!(
        log.chunks.len() >= 8,
        "应观察到多个分块（含拆开的 ANSI/标记），实际={} ",
        log.chunks.len()
    );
    // 拼回后屏幕能识别；逐块单独解析则未必——这正是必须有屏幕状态机的原因。
    let mut any_single_chunk_has_marker = false;
    for c in &log.chunks {
        if screen_contains(&c.bytes, ROWS, COLS, "Ask anything") {
            any_single_chunk_has_marker = true;
        }
    }
    assert!(
        !any_single_chunk_has_marker,
        "没有任何单一 chunk 单独包含完整 Ask anything（它被拆开了）"
    );
    h.write(b"quit\r").unwrap();
    let _ = h.wait_code_timeout(Duration::from_secs(3));
}
