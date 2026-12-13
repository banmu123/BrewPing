//! 模拟交互式 TUI 的子进程（独立实验，非产品代码）。
//!
//! 模式（第一个参数）：
//!   echo            : 逐行回显输入，支持 UTF-8，收到 "quit" 退出（双向通信测试）
//!   tui             : 完整 TUI 行为：ANSI 颜色/光标/清屏/覆盖行/多行重绘，
//!                     跨 chunk 拆开的 "Ask anything"，多轮等待输入（ANSI 状态测试）
//!   resize          : 周期性报告自身感知到的 winsize（行列），用于 resize 测试
//!   tree            : 构造 父→子→孙 进程树并打印 PID，用于进程树清理测试
//!   slow            : 长时间高频输出，用于稳定性/性能与分块边界随机化
//!
//! 所有输出走 stdout（在 PTY 里 = master 可读）。stdin = PTY 输入。

use std::io::{self, BufRead, Write};
use std::time::{Duration, Instant};

fn flush_out(s: &str) {
    print!("{s}");
    let _ = io::stdout().flush();
}

fn chunked(s: &str, pieces: usize, gap_ms: u64) {
    // 把一个字符串切成 pieces 段逐段写，模拟 chunk 边界切分 ANSI/文字。
    let bytes = s.as_bytes();
    let step = if bytes.len() < pieces {
        1
    } else {
        bytes.len() / pieces
    };
    let mut i = 0;
    while i < bytes.len() {
        let end = (i + step).min(bytes.len());
        let part = String::from_utf8_lossy(&bytes[i..end]).to_string();
        flush_out(&part);
        i = end;
        std::thread::sleep(Duration::from_millis(gap_ms));
    }
}

fn mode_echo() {
    flush_out("ECHO_READY\r\n");
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        match line {
            Ok(l) => {
                if l.trim() == "quit" {
                    flush_out("ECHO_BYE\r\n");
                    break;
                }
                flush_out(&format!("ECHO:{l}\r\n"));
            }
            Err(_) => break,
        }
    }
}

fn draw_frame(round: usize) {
    // ANSI: 清屏 + 隐藏光标 + 定位 + 颜色 + 多行绘制 + 覆盖当前行 + 重绘。
    flush_out("\x1b[2J\x1b[H"); // 清屏并归位
    flush_out("\x1b[?25l"); // 隐藏光标
    flush_out("\x1b[1;36mBrewPing Mock TUI\x1b[0m\r\n");
    flush_out(&format!("\x1b[32mround {round}\x1b[0m\r\n"));
    // 覆盖当前行：写入后用 \r 回车 + 清行 + 重写
    flush_out("loading...           ");
    flush_out("\r\x1b[2K");
    flush_out("\x1b[33mready                \x1b[0m\r\n");
}

fn mode_tui() {
    // 第一轮：分块输出一个完整帧（ANSI 序列被切到不同 chunk）。
    chunked("\x1b[2J\x1b[H\x1b[1;36mBrewPing Mock TUI\x1b[0m\r\n", 5, 12);
    std::thread::sleep(Duration::from_millis(60));
    // 多行重绘第二轮（覆盖上一帧）。
    draw_frame(1);
    std::thread::sleep(Duration::from_millis(60));
    // 关键：把 "Ask anything" 拆到不同 chunk，中间插入会被覆盖的中间态文本。
    chunked("\x1b[2K\r\x1b[?25h", 3, 10);
    // 中间态：thinking... 出现在原始流与瞬时屏幕，随后被清行覆盖（模拟 TUI 闪烁）。
    chunked("\x1b[2K\rthinking...", 4, 8);
    std::thread::sleep(Duration::from_millis(40));
    // 最终提示：清行回行首，Ask 与 anything 分处不同 chunk（跨 chunk 拆开），
    // 两者之间不再插清行符，光标连续 → 最终屏幕稳定还原出完整 "Ask anything"。
    chunked("\r\x1b[2KAsk ", 3, 25);
    chunked("anything › ", 4, 25);
    flush_out("\x1b[?25h");

    let stdin = io::stdin();
    let mut round = 1usize;
    for line in stdin.lock().lines() {
        match line {
            Ok(l) => {
                if l.trim() == "quit" {
                    flush_out("\r\n\x1b[0mTUI_BYE\r\n");
                    break;
                }
                round += 1;
                // 回显用户输入（TUI 通常不回显到屏幕文本里，这里显式回显便于验证写入）。
                flush_out(&format!("\r\n\x1b[1;35mYOU: {l}\x1b[0m\r\n"));
                std::thread::sleep(Duration::from_millis(50));
                // 下一轮重绘后再次进入 Ask anything 等待态。
                draw_frame(round);
                chunked("\x1b[2K\rAsk anything › ", 6, 15);
            }
            Err(_) => break,
        }
    }
}

#[cfg(not(windows))]
fn winsize_now() -> (u16, u16) {
    #[repr(C)]
    struct Ws {
        row: u16,
        col: u16,
        xp: u16,
        yp: u16,
    }
    let mut ws = Ws {
        row: 0,
        col: 0,
        xp: 0,
        yp: 0,
    };
    // TIOCGWINSZ 常量按平台区分（macOS 与 Linux 不同）。
    #[cfg(target_os = "macos")]
    const TIOCGWINSZ: libc::c_ulong = 0x4008_7468;
    #[cfg(target_os = "linux")]
    const TIOCGWINSZ: libc::c_ulong = 0x5413;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    const TIOCGWINSZ: libc::c_ulong = 0x5413;
    unsafe {
        if libc::ioctl(0, TIOCGWINSZ, &mut ws as *mut Ws) == 0 {
            (ws.row, ws.col)
        } else {
            (0, 0)
        }
    }
}

// Windows 无 libc::ioctl；resize 感知在 Windows 需 ConPTY API，本 mock 仅 Unix 实现。
#[cfg(windows)]
fn winsize_now() -> (u16, u16) {
    (0, 0)
}

fn mode_resize() {
    let (mut last_r, mut last_c) = winsize_now();
    flush_out(&format!("SIZE {last_r}x{last_c}\r\n"));
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        std::thread::sleep(Duration::from_millis(30));
        let (r, c) = winsize_now();
        if r != last_r || c != last_c {
            flush_out(&format!("RESIZE {r}x{c}\r\n"));
            // resize 后重绘一帧，便于验证重布局。
            flush_out(&format!("\x1b[2J\x1b[H\x1b[36mFRAME {r}x{c}\x1b[0m\r\n"));
            last_r = r;
            last_c = c;
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    flush_out("RESIZE_BYE\r\n");
}

fn mode_tree() {
    // 父进程（本进程）→ 直接子进程 → 孙进程，构造三层进程树。
    // 打印所有 PID 到 stdout，并写入 BREWPING_SPIKE_PIDFILE（若提供）供测试读取。
    let pidfile = std::env::var("BREWPING_SPIKE_PIDFILE").unwrap_or_default();
    let me = std::process::id();
    flush_out(&format!("TREE_ROOT {me}\r\n"));

    // 子进程：一个持久 sleep 进程（不做 exec，PID 稳定）。
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("300")
        .spawn()
        .expect("spawn child");
    let child_id = child.id();
    // 孙进程：由另一个独立 sleep 充当，记录其 PID（父子关系通过 PPID 体现）。
    let grandchild = std::process::Command::new("/bin/sleep")
        .arg("300")
        .spawn()
        .expect("spawn grandchild");
    let grandchild_pid = grandchild.id();

    flush_out(&format!("TREE_CHILD {child_id}\r\n"));
    flush_out(&format!("TREE_GRANDCHILD {grandchild_pid}\r\n"));
    if !pidfile.is_empty() {
        let _ = std::fs::write(&pidfile, format!("{me}\n{child_id}\n{grandchild_pid}\n"));
    }

    // 父进程等待 stdin 或超时；Ctrl+C (SIGINT) 默认终止整个前台进程组。
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.wait();
    flush_out("TREE_BYE\r\n");
}

fn mode_slow() {
    let start = Instant::now();
    let mut i = 0usize;
    while start.elapsed() < Duration::from_secs(6) {
        // 非 ASCII + ANSI + 随机边界的长输出
        let pad = "界".repeat((i % 7) + 1);
        flush_out(&format!("\x1b[32mline {i} {pad}\x1b[0m\r\n"));
        i += 1;
        std::thread::sleep(Duration::from_millis((i % 5) as u64));
    }
    flush_out("SLOW_BYE\r\n");
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "echo".into());
    // 关闭 stdin/stdout 缓冲干扰：PTY 下 stdout 行缓冲，flush_out 已手动 flush。
    match mode.as_str() {
        "echo" => mode_echo(),
        "tui" => mode_tui(),
        "resize" => mode_resize(),
        "tree" => mode_tree(),
        "slow" => mode_slow(),
        other => {
            eprintln!("unknown mode: {other}");
            std::process::exit(2);
        }
    }
}
