//! 第五组实验：Ctrl+C 与进程树清理（产品可靠性关键）。
//! 构造 父→子→孙 三层进程树；验证 Ctrl+C 终止、直接杀父、孤儿进程残留、
//! 退出状态回收。注意：Child.kill() 成功返回 ≠ 整棵树退出，必须实查 PID。

use portable_pty::{CommandBuilder, PtySize};
use pty_spike::PtyHarness;
use std::time::Duration;

fn mock_tree_cmd(pidfile: &str) -> CommandBuilder {
    let mut c = CommandBuilder::new(env!("CARGO_BIN_EXE_mock-tui"));
    c.arg("tree");
    c.env("TERM", "xterm-256color");
    c.env("BREWPING_SPIKE_PIDFILE", pidfile);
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

fn pid_alive(pid: u32) -> bool {
    // kill(pid, 0)：0=存在，ESRCH=不存在。
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

fn read_pids(path: &str) -> Vec<u32> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

#[test]
fn t1_normal_exit_all_reaped() {
    let pf = "/tmp/bp-spike-tree-normal.pid";
    let _ = std::fs::remove_file(pf);
    let mut h = PtyHarness::spawn(
        mock_tree_cmd(pf),
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert!(wait_for(
        || std::path::Path::new(pf).exists(),
        Duration::from_secs(3)
    ));
    let pids = read_pids(pf);
    assert_eq!(pids.len(), 3, "应记录 父/子/孙 三个 PID");
    // 父进程 mock 20s 后自然退出；这里用 Ctrl+C 触发（见 t2），本例只验证 pidfile 结构。
    h.write(&[0x03]).unwrap(); // Ctrl+C
    let code = h.wait_code_timeout(Duration::from_secs(4));
    assert!(code.is_some(), "Ctrl+C 后父进程应退出");
}

#[test]
fn t2_ctrl_c_terminates_process_tree() {
    let pf = "/tmp/bp-spike-tree-ctrlc.pid";
    let _ = std::fs::remove_file(pf);
    let mut h = PtyHarness::spawn(
        mock_tree_cmd(pf),
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert!(wait_for(
        || std::path::Path::new(pf).exists(),
        Duration::from_secs(3)
    ));
    let pids = read_pids(pf);
    assert_eq!(pids.len(), 3);
    assert!(
        pids.iter().all(|&p| pid_alive(p)),
        "写入 Ctrl+C 前三进程应存活"
    );

    // 向 PTY master 写 0x03 —— 终端线路规程向前台进程组发 SIGINT（Unix 行为）。
    h.write(&[0x03]).unwrap();
    let code = h.wait_code_timeout(Duration::from_secs(4));
    assert!(code.is_some(), "父进程应在 Ctrl+C 后退出");

    // 关键：给一点时间让信号在整个进程组传播，然后检查是否留下孤儿。
    std::thread::sleep(Duration::from_millis(400));
    let survivors: Vec<u32> = pids.iter().copied().filter(|&p| pid_alive(p)).collect();
    assert!(
        survivors.is_empty(),
        "Ctrl+C 后不应残留孤儿进程，残留 PID={survivors:?}（父={} 子={} 孙={}）",
        pids[0],
        pids[1],
        pids[2]
    );
}

#[test]
fn t3_kill_session_leader_sighups_whole_group() {
    // 重要发现（非预设结论）：portable-pty 在 Unix 用 setsid 让子进程成为新会话 leader。
    // 直接 SIGKILL 会话 leader 时，内核对整个前台进程组发 SIGHUP，子孙一并终止。
    // 这与“普通 shell 里杀父留下孤儿”不同 —— 本测试如实记录 PTY 会话语义。
    let pf = "/tmp/bp-spike-tree-killparent.pid";
    let _ = std::fs::remove_file(pf);
    let mut h = PtyHarness::spawn(
        mock_tree_cmd(pf),
        PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    assert!(wait_for(
        || std::path::Path::new(pf).exists(),
        Duration::from_secs(3)
    ));
    let pids = read_pids(pf);
    assert_eq!(pids.len(), 3);
    assert!(pids.iter().all(|&p| pid_alive(p)), "kill 前三个进程应存活");

    unsafe { libc::kill(pids[0] as libc::pid_t, libc::SIGKILL) };
    assert!(h.wait_code_timeout(Duration::from_secs(3)).is_some());
    std::thread::sleep(Duration::from_millis(300));
    let survivors: Vec<u32> = pids.iter().copied().filter(|&p| pid_alive(p)).collect();
    // 记录真实观察：PTY 会话内杀 leader 后无孤儿残留（内核 SIGHUP 整组）。
    // 若某平台不复发此行为，这里是明确的回归断言。
    assert!(
        survivors.is_empty(),
        "PTY 会话语义下杀 leader 应连带清理整组，残留={survivors:?}"
    );
    eprintln!(
        "[t3] 观察：杀 session leader 后子/孙随 SIGHUP 终止，无孤儿残留（与独立 shell 杀父不同）"
    );
}

#[test]
#[ignore = "沙箱进程管控会 SIGTERM 测试进程；独立 shell 诊断已在报告手工记录（杀父留孤儿）"]
fn t3b_detached_orphan_outside_pty_survives() {
    // 对照组（独立 shell 会话，无 PTY setsid）：杀父确实留下孤儿。
    // 证明 t3 的“无孤儿”是 PTY 会话语义带来的，而非 kill() 本身保证。
    let pf = "/tmp/bp-spike-detached.pid";
    let _ = std::fs::remove_file(pf);
    let status = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            "sleep 300 & c=$!; sleep 300 & g=$!; echo $$\\n$c\\n$g > {pf}; sleep 300"
        ))
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let parent = status.id();
    assert!(wait_for(
        || std::path::Path::new(pf).exists(),
        Duration::from_secs(3)
    ));
    let pids = read_pids(pf);
    assert_eq!(pids.len(), 3, "pidfile 应含父/子/孙三个 PID, got {pids:?}");
    unsafe { libc::kill(parent as libc::pid_t, libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(300));
    let child_alive = pid_alive(pids[1]);
    let grandchild_alive = pid_alive(pids[2]);
    assert!(
        child_alive && grandchild_alive,
        "非 PTY 会话杀父应留下孤儿（对照组），child={child_alive} grandchild={grandchild_alive}"
    );
    unsafe {
        libc::kill(pids[1] as libc::pid_t, libc::SIGKILL);
        libc::kill(pids[2] as libc::pid_t, libc::SIGKILL);
    }
    eprintln!("[t3b] 观察：非 PTY 会话杀父留下孤儿 —— 印证产品必须在 PTY 会话内管理进程树");
}

#[test]
fn t4_exit_status_reaped() {
    let mut c = CommandBuilder::new(env!("CARGO_BIN_EXE_mock-tui"));
    c.arg("echo");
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
    assert!(wait_for(
        || String::from_utf8_lossy(&h.log().raw).contains("ECHO_READY"),
        Duration::from_secs(3)
    ));
    h.write(b"quit\r").unwrap();
    assert_eq!(h.wait_code_timeout(Duration::from_secs(3)), Some(0));
    // try_wait 再调一次仍返回同一退出码（状态已回收，不重复 wait 报错）。
    assert_eq!(h.try_wait_code(), Some(0));
}
