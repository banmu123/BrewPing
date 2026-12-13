//! 第六组实验：异步与线程模型评估（对齐 Tauri Tokio 运行时）。
//! 验证：reader 在独立线程不阻塞主线程；多并发 PTY 互不干扰；writer 生命周期；
//! 用户取消能向 PTY 发中断；reader 退出后状态可通知上层。

use portable_pty::{CommandBuilder, PtySize};
use pty_spike::PtyHarness;
use std::sync::mpsc;
use std::time::Duration;

fn echo_cmd() -> CommandBuilder {
    let mut c = CommandBuilder::new(env!("CARGO_BIN_EXE_mock-tui"));
    c.arg("echo");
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
fn t1_concurrent_pty_sessions_isolated() {
    // 3 个并发会话，各自写入专属标记，互不串扰。
    const N: usize = 3;
    let mut hs = Vec::new();
    for _ in 0..N {
        hs.push(
            PtyHarness::spawn(
                echo_cmd(),
                PtySize {
                    rows: 40,
                    cols: 120,
                    pixel_width: 0,
                    pixel_height: 0,
                },
            )
            .unwrap(),
        );
    }
    for (i, h) in hs.iter_mut().enumerate() {
        let tag = format!("session-{i}");
        h.write(format!("{tag}\r").as_bytes()).unwrap();
    }
    for (i, h) in hs.iter().enumerate() {
        let tag = format!("ECHO:session-{i}");
        assert!(
            wait_for(
                || String::from_utf8_lossy(&h.log().raw).contains(&tag),
                Duration::from_secs(3)
            ),
            "会话 {i} 未收到自己的回显（可能串扰）"
        );
    }
    // 确认会话 i 不含其它会话标记。
    for (i, h) in hs.iter().enumerate() {
        let raw = String::from_utf8_lossy(&h.log().raw).to_string();
        for j in 0..N {
            if i != j {
                assert!(
                    !raw.contains(&format!("ECHO:session-{j}")),
                    "会话 {i} 串入了会话 {j} 的数据"
                );
            }
        }
    }
    for h in hs.iter_mut() {
        h.write(b"quit\r").ok();
        let _ = h.wait_code_timeout(Duration::from_secs(3));
    }
}

#[test]
fn t2_cancel_via_ctrl_c_wakes_state() {
    // 用户取消：向 PTY 写 Ctrl+C，reader/child 均能感知并结束（通知上层状态机）。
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
    h.write(&[0x03]).unwrap();
    assert!(
        h.wait_code_timeout(Duration::from_secs(3)).is_some(),
        "Ctrl+C 应使子进程退出"
    );
    assert!(
        wait_for(|| h.reader_finished(), Duration::from_secs(3)),
        "reader 应结束（可通知上层）"
    );
}

#[test]
fn t3_writer_drop_closes_input() {
    // writer 生命周期：显式 drop writer 后，后续 write 应报错（而非静默成功）。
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
    h.close_writer();
    assert!(
        h.write(b"after-close\r").is_err(),
        "writer 关闭后写入应失败（生命周期明确）"
    );
    let _ = h.wait_code_timeout(Duration::from_secs(3));
}

#[test]
fn t4_reader_event_sink_pattern() {
    // 模拟“reader 线程用 channel 通知上层状态机”的推荐架构（不接入产品）。
    let (tx, rx) = mpsc::channel::<String>();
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
    // 上层轮询 raw 变化后通过 channel 发事件；这里验证 channel 模型可用。
    let mut last_len = 0usize;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut events = 0;
    while std::time::Instant::now() < deadline {
        let len = h.log().total_bytes;
        if len > last_len {
            tx.send(format!("delta:{}", len - last_len)).unwrap();
            last_len = len;
            events += 1;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    h.write(b"quit\r").ok();
    let _ = h.wait_code_timeout(Duration::from_secs(3));
    drop(tx);
    let received: Vec<String> = rx.into_iter().collect();
    assert_eq!(received.len(), events);
    assert!(!received.is_empty(), "应至少产生一次增量事件");
}
