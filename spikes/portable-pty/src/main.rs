//! portable-pty 0.9.0 API 探针 + 最小双向通信演示（非产品代码）。
//! 用法：cargo run --bin pty-probe -- <executable> [args...]

use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::io::{Read, Write};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: pty-probe <executable> [args...]");
        std::process::exit(2);
    }
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("openpty");

    let mut cmd = CommandBuilder::new(&args[0]);
    for a in &args[1..] {
        cmd.arg(a);
    }
    cmd.env("TERM", "xterm-256color");

    let mut child = pair.slave.spawn_command(cmd).expect("spawn");
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().expect("clone reader");
    let mut writer = pair.master.take_writer().expect("take writer");

    // 读取线程：确认退出后能结束。
    let read_handle = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut total = 0usize;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    print!("{}", String::from_utf8_lossy(&buf[..n]));
                    let _ = std::io::stdout().flush();
                }
                Err(e) => {
                    eprintln!("\n[reader err] {e}");
                    break;
                }
            }
        }
        total
    });

    // 若有额外参数则写入一行输入（演示 writer）。
    if args.len() > 1 && args[1] == "--probe-write" {
        writer.write_all(b"hello-from-pty\r").expect("write");
        writer.flush().expect("flush");
    }
    drop(writer);

    let status = child.wait().expect("wait");
    let total = read_handle.join().expect("reader join");
    eprintln!(
        "\n[probe] exit={:?} bytes_read={}",
        status.exit_code(),
        total
    );
}
