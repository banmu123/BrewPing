//! 第四组实验：终端尺寸变化（40x120 / 24x80 / 60x160）。
//! 不只检查 resize API 返回成功，而是观察 mock 子进程真实感知到的行列（TIOCGWINSZ）
//! 及 resize 后 Ask anything 是否仍可识别、输入是否正常。

use portable_pty::{CommandBuilder, PtySize};
use pty_spike::{screen_contains, PtyHarness};
use std::time::Duration;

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
fn t1_resize_child_senses_all_sizes() {
    let mut h = PtyHarness::spawn(
        mock_cmd("resize"),
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    // mock 首帧报告初始尺寸
    assert!(wait_for(
        || String::from_utf8_lossy(&h.log().raw).contains("SIZE 40x120"),
        Duration::from_secs(3)
    ));

    for (rows, cols) in [(24u16, 80u16), (60, 160), (40, 120)] {
        h.resize(rows, cols).unwrap();
        let needle = format!("RESIZE {rows}x{cols}");
        assert!(
            wait_for(
                || String::from_utf8_lossy(&h.log().raw).contains(&needle),
                Duration::from_secs(3)
            ),
            "子进程应感知 resize 到 {rows}x{cols}，实际 raw={:?}",
            String::from_utf8_lossy(&h.log().raw)
        );
    }
    // 子进程跑满 8s 后自行退出；无需 kill。
    let _ = h.wait_code_timeout(Duration::from_secs(10));
}

#[test]
fn t2_repeated_resize_no_corruption() {
    let mut h = PtyHarness::spawn(
        mock_cmd("resize"),
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert!(wait_for(
        || String::from_utf8_lossy(&h.log().raw).contains("SIZE 40x120"),
        Duration::from_secs(3)
    ));
    // 连续 10 次 rapid resize，不应 panic / 不该无响应。
    for i in 0..10 {
        let (r, c) = if i % 2 == 0 { (24, 80) } else { (60, 160) };
        h.resize(r, c).unwrap();
        std::thread::sleep(Duration::from_millis(40));
    }
    // 最终仍能报告一次 resize（证明 reader/child 仍活着、未卡死）。
    h.resize(40, 120).unwrap();
    assert!(wait_for(
        || String::from_utf8_lossy(&h.log().raw).contains("RESIZE 40x120"),
        Duration::from_secs(3)
    ));
    let _ = h.wait_code_timeout(Duration::from_secs(10));
}

#[test]
fn t3_ask_anything_survives_resize_and_input() {
    // 用 tui mock：resize 后 Ask anything 仍能在屏幕状态中识别，且写入仍生效。
    let mut h = PtyHarness::spawn(
        mock_cmd("tui"),
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert!(wait_for(
        || screen_contains(&h.log().raw, 40, 120, "Ask anything"),
        Duration::from_secs(5)
    ));
    h.resize(24, 80).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    // 用新尺寸（24x80）解析屏幕，标记应仍可识别。
    assert!(wait_for(
        || screen_contains(&h.log().raw, 24, 80, "Ask anything"),
        Duration::from_secs(3)
    ));
    // resize 后写入仍触发多轮回显。
    h.write(b"after-resize\r").unwrap();
    assert!(
        wait_for(
            || String::from_utf8_lossy(&h.log().raw).contains("YOU: after-resize"),
            Duration::from_secs(3)
        ),
        "resize 后输入应仍生效"
    );
    h.write(b"quit\r").unwrap();
    let _ = h.wait_code_timeout(Duration::from_secs(3));
}
