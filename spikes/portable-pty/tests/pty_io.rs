//! 第一组实验：PTY 创建与双向通信（真实 mock-tui 子进程，非 echo 冒充）。
//! 覆盖：创建/进程句柄/读取/写入/UTF-8/CRLF/连续输出/多轮/退出码/reader 线程退出。

use portable_pty::{CommandBuilder, PtySize};
use pty_spike::PtyHarness;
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
fn t1_create_read_write_exit_code() {
    let mut h = PtyHarness::spawn(
        mock_cmd("echo"),
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    // 启动标记
    assert!(wait_for(
        || String::from_utf8_lossy(&h.log().raw).contains("ECHO_READY"),
        Duration::from_secs(3)
    ));
    // 写入 + 回显
    h.write(b"hello world\r").unwrap();
    assert!(wait_for(
        || String::from_utf8_lossy(&h.log().raw).contains("ECHO:hello world"),
        Duration::from_secs(3)
    ));
    // 退出码
    h.write(b"quit\r").unwrap();
    let code = h.wait_code_timeout(Duration::from_secs(3));
    assert_eq!(code, Some(0), "正常退出码应为 0");
    assert!(h.log().total_bytes > 0);
}

#[test]
fn t2_utf8_multibyte_roundtrip() {
    let mut h = PtyHarness::spawn(
        mock_cmd("echo"),
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert!(wait_for(
        || String::from_utf8_lossy(&h.log().raw).contains("ECHO_READY"),
        Duration::from_secs(3)
    ));
    // 中文 + emoji 多字节，验证 PTY 不丢字节、UTF-8 完整。
    let msg = "咖啡☕brewping 多轮";
    let mut line = msg.as_bytes().to_vec();
    line.push(b'\r');
    h.write(&line).unwrap();
    let needle = format!("ECHO:{msg}");
    assert!(
        wait_for(
            || String::from_utf8_lossy(&h.log().raw).contains(&needle),
            Duration::from_secs(3)
        ),
        "UTF-8 回显应完整，实际 raw={:?}",
        String::from_utf8_lossy(&h.log().raw)
    );
    h.write(b"quit\r").unwrap();
    assert_eq!(h.wait_code_timeout(Duration::from_secs(3)), Some(0));
}

#[test]
fn t3_crlf_and_multi_round() {
    let mut h = PtyHarness::spawn(
        mock_cmd("echo"),
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert!(wait_for(
        || String::from_utf8_lossy(&h.log().raw).contains("ECHO_READY"),
        Duration::from_secs(3)
    ));
    for i in 0..5 {
        let line = format!("round-{i}\r");
        h.write(line.as_bytes()).unwrap();
        let needle = format!("ECHO:round-{i}");
        assert!(
            wait_for(
                || String::from_utf8_lossy(&h.log().raw).contains(&needle),
                Duration::from_secs(3)
            ),
            "第 {i} 轮回显缺失"
        );
    }
    h.write(b"quit\r").unwrap();
    assert_eq!(h.wait_code_timeout(Duration::from_secs(3)), Some(0));
    // 分块记录：应有多块（连续输出被拆成多次 read）。
    assert!(h.log().chunks.len() >= 2, "应观察到多个输出分块");
}

#[test]
fn t4_reader_thread_exits_after_child() {
    let mut h = PtyHarness::spawn(
        mock_cmd("echo"),
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert!(wait_for(
        || String::from_utf8_lossy(&h.log().raw).contains("ECHO_READY"),
        Duration::from_secs(3)
    ));
    h.write(b"quit\r").unwrap();
    assert_eq!(h.wait_code_timeout(Duration::from_secs(3)), Some(0));
    assert!(
        wait_for(|| h.reader_finished(), Duration::from_secs(3)),
        "子进程退出后 reader 线程应结束"
    );
    let n = h.join_reader().expect("reader join");
    assert_eq!(n, h.log().total_bytes);
}

#[test]
fn t5_no_blocking_main_thread_during_idle() {
    // 子进程不输出时，主线程仍能推进（reader 在独立线程），用 1s 内多次轮询证明无死锁。
    let h = PtyHarness::spawn(
        mock_cmd("resize"),
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    let start = std::time::Instant::now();
    let mut ticks = 0;
    while start.elapsed() < Duration::from_millis(600) {
        let _ = h.log();
        ticks += 1;
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ticks > 10, "主线程应能持续轮询，不受阻塞读影响");
}
