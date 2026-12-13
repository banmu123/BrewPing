//! 第十三组实验：性能与稳定性记录（真实实测，不虚构）。
//! 连续 20 次启动/退出、长输出、分块边界随机化、非 ASCII、异常退出、重复取消。
//! 所有指标来自实际计时；测试只断言“不崩溃/无残留”，指标打印供报告引用。

use portable_pty::{CommandBuilder, PtySize};
use pty_spike::PtyHarness;
use std::time::{Duration, Instant};

fn echo_cmd() -> CommandBuilder {
    let mut c = CommandBuilder::new(env!("CARGO_BIN_EXE_mock-tui"));
    c.arg("echo");
    c.env("TERM", "xterm-256color");
    c
}

fn wait_for<F: Fn() -> bool>(pred: F, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    pred()
}

#[test]
fn p1_twenty_start_exit_cycles() {
    let mut create_ms = Vec::new();
    let mut first_byte_ms = Vec::new();
    let mut exit_ms = Vec::new();
    for i in 0..20 {
        let t0 = Instant::now();
        let mut h = PtyHarness::spawn(
            echo_cmd(),
            PtySize {
                rows: 40,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            },
        )
        .unwrap();
        create_ms.push(t0.elapsed().as_millis());
        let t1 = Instant::now();
        assert!(
            wait_for(|| h.log().total_bytes > 0, Duration::from_secs(3)),
            "第 {i} 次未收到首字节"
        );
        first_byte_ms.push(t1.elapsed().as_millis());
        // 非 ASCII + 分块边界随机化：每轮写不同长度的多字节串。
        let pad = "咖啡☕".repeat((i % 4) + 1);
        h.write(format!("{pad}\r").as_bytes()).unwrap();
        let t2 = Instant::now();
        h.write(b"quit\r").unwrap();
        assert_eq!(
            h.wait_code_timeout(Duration::from_secs(3)),
            Some(0),
            "第 {i} 次退出码异常"
        );
        exit_ms.push(t2.elapsed().as_millis());
    }
    let avg = |v: &Vec<u128>| v.iter().sum::<u128>() / v.len() as u128;
    let max = |v: &Vec<u128>| *v.iter().max().unwrap();
    eprintln!("[perf] 20 次循环: PTY创建 avg={}ms max={}ms | 首字节 avg={}ms max={}ms | 退出 avg={}ms max={}ms",
        avg(&create_ms), max(&create_ms), avg(&first_byte_ms), max(&first_byte_ms), avg(&exit_ms), max(&exit_ms));
}

#[test]
fn p2_long_output_and_chunk_delay() {
    let mut c = CommandBuilder::new(env!("CARGO_BIN_EXE_mock-tui"));
    c.arg("slow");
    c.env("TERM", "xterm-256color");
    let start = Instant::now();
    let mut h = PtyHarness::spawn(
        c,
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert_eq!(h.wait_code_timeout(Duration::from_secs(10)), Some(0));
    let log = h.log();
    // 分块到达间隔统计（相邻 chunk 的时间差）。
    let mut gaps = Vec::new();
    for w in log.chunks.windows(2) {
        gaps.push(w[1].at_ms.saturating_sub(w[0].at_ms));
    }
    eprintln!(
        "[perf] 长输出: 总时长={}ms bytes={} chunks={} 平均块间隔={}ms 最大块间隔={}ms",
        start.elapsed().as_millis(),
        log.total_bytes,
        log.chunks.len(),
        if gaps.is_empty() {
            0
        } else {
            gaps.iter().sum::<u128>() / gaps.len() as u128
        },
        gaps.iter().max().copied().unwrap_or(0)
    );
    assert!(log.total_bytes > 1000, "长时间输出应产生大量字节");
    let raw_str = String::from_utf8_lossy(&log.raw).to_string();
    let head: String = raw_str.chars().take(80).collect();
    eprintln!(
        "[perf] 非ASCII检查: 含界={} 含替换符U+FFFD={} 头部={:?}",
        raw_str.contains("界"),
        raw_str.contains('\u{fffd}'),
        head
    );
    assert!(raw_str.contains("界"), "mock 输出的非 ASCII 字符应完整到达");
    // UTF-8 边界：raw 字节拼接本身应无损；逐 chunk lossy 才可能有替换符，故只校验 raw 拼接无 U+FFFD。
    assert!(
        !raw_str.contains('\u{fffd}'),
        "原始字节拼接不应因切分产生替换符"
    );
}

#[test]
fn p3_repeated_cancel_no_leak() {
    // 重复取消不应导致句柄释放崩溃或残留。
    for _ in 0..5 {
        let mut h = PtyHarness::spawn(
            echo_cmd(),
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
        for _ in 0..3 {
            h.write(&[0x03]).ok(); // 重复 Ctrl+C
        }
        assert!(
            h.wait_code_timeout(Duration::from_secs(3)).is_some(),
            "重复取消后应能回收"
        );
        assert!(wait_for(|| h.reader_finished(), Duration::from_secs(3)));
    }
    eprintln!("[perf] 5 轮重复取消：全部回收，reader 均结束");
}
