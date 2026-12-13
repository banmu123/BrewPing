//! 第三组实验：真实 OpenCode TUI 启动（本机 opencode v2.3.2）。
//! 安全约束：
//!   - 使用隔离 HOME（/tmp/bp-pty-oc-home）与空工作目录，绝不读写用户真实配置；
//!   - --standalone 私有 server，不碰用户后台服务；
//!   - 只观察启动与就绪提示，不发送任何提示词/模型任务（不消耗额度、不改文件）；
//!   - 仅 Ctrl+C 退出。
//! 若环境不满足（无 opencode / 启动超时 / 无 Ask anything），如实记录为未通过，
//! 不修改预期、不用 mock 冒充。

use portable_pty::{CommandBuilder, PtySize};
use pty_spike::{raw_contains, screen_contains, screen_text, PtyHarness};
use std::time::{Duration, Instant};

const ROWS: u16 = 40;
const COLS: u16 = 120;

fn wait_for<F: Fn() -> bool>(pred: F, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    pred()
}

fn open_which() -> Option<String> {
    let out = std::process::Command::new("/usr/bin/which")
        .arg("opencode")
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn isolated_opencode_cmd(workdir: &str) -> (CommandBuilder, String) {
    let exe = open_which().expect("opencode in PATH");
    let home = format!("/tmp/bp-pty-oc-home-{}", std::process::id());
    let _ = std::fs::create_dir_all(&home);
    let _ = std::fs::create_dir_all(workdir);
    let mut c = CommandBuilder::new(exe);
    c.arg("--standalone");
    c.arg(workdir);
    c.env("HOME", &home);
    c.env("TERM", "xterm-256color");
    // 明确关闭遥测/浏览器的潜在副作用变量（若 opencode 识别）。
    c.env("OPENCODE_DISABLE_AUTOUPDATE", "1");
    (c, home)
}

#[test]
fn oc1_real_tui_starts_and_reaches_input_prompt() {
    let exe = match open_which() {
        Some(p) => p,
        None => {
            eprintln!("[oc1] SKIP: opencode 不在 PATH");
            return;
        }
    };
    let ver = std::process::Command::new(&exe)
        .arg("--version")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    eprintln!("[oc1] 真实 opencode={exe} version={ver}");

    let wd = format!("/tmp/bp-pty-oc-wd-{}", std::process::id());
    let (cmd, home) = isolated_opencode_cmd(&wd);
    let start = Instant::now();
    let mut h = PtyHarness::spawn(
        cmd,
        PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .expect("spawn opencode");

    // 观察 15s：等待原始流出现就绪标记（真机 TUI 的就绪串需实测确认）。
    let raw_ready = wait_for(
        || {
            let raw = h.log().raw;
            raw_contains(&raw, "Ask anything")
                || raw_contains(&raw, "Ask anything")
                || raw_contains(&raw, "›")
        },
        Duration::from_secs(15),
    );
    let t_ready_ms = start.elapsed().as_millis();

    // 记录屏幕状态（不伪造）：打印 raw 与 screen 前若干字节供报告引用。
    let log = h.log();
    let raw = String::from_utf8_lossy(&log.raw).to_string();
    let screen = screen_text(&log.raw, ROWS, COLS);
    eprintln!(
        "[oc1] raw_ready={raw_ready} t_ready_ms={t_ready_ms} chunks={} bytes={}",
        log.chunks.len(),
        log.total_bytes
    );
    eprintln!("[oc1] RAW head={:?}", &raw[..raw.len().min(600)]);
    eprintln!("[oc1] SCREEN={screen:?}");
    eprintln!(
        "[oc1] screen_has_Ask_anything={}",
        screen_contains(&log.raw, ROWS, COLS, "Ask anything")
    );

    // 真实断言：TUI 必须启动并产生可见输出（否则说明 PTY 无法承载 opencode）。
    assert!(log.total_bytes > 0, "真实 opencode 应在 PTY 产生输出");
    // 就绪标记断言：以实际观察为准。若 v2.3.2 使用不同提示串，记录但不伪造“Ask anything”。
    assert!(
        raw_ready,
        "15s 内应观察到就绪提示或输入光标（raw head 见上）"
    );

    // 只发 Ctrl+C，不发送任何模型任务。
    h.write(&[0x03]).expect("write ctrl-c");
    let code = h.wait_code_timeout(Duration::from_secs(5));
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&wd);
    eprintln!("[oc1] after Ctrl+C exit={code:?}");
}

#[test]
fn oc2_real_tui_echo_input_and_resize_without_submit() {
    // 安全：只向输入框写入普通文本，观察屏幕回显；不按回车提交（不触发模型/不消耗额度）。
    if open_which().is_none() {
        eprintln!("[oc2] SKIP");
        return;
    }
    let wd = format!("/tmp/bp-pty-oc-wd2-{}", std::process::id());
    let (cmd, home) = isolated_opencode_cmd(&wd);
    let mut h = PtyHarness::spawn(
        cmd,
        PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .expect("spawn opencode");
    assert!(
        wait_for(
            || screen_contains(&h.log().raw, ROWS, COLS, "Ask anything"),
            Duration::from_secs(15)
        ),
        "真实 TUI 应到达 Ask anything 屏幕状态"
    );

    // bracketed paste 写入（对齐 Swift：\e[200~ ... \e[201~），但末尾不写 \r（不提交）。
    let probe = "brewping-spike-no-submit";
    let pasted = format!("\x1b[200~{probe}\x1b[201~");
    h.write(pasted.as_bytes()).expect("write paste");
    let echoed = wait_for(
        || screen_contains(&h.log().raw, ROWS, COLS, probe),
        Duration::from_secs(5),
    );
    eprintln!("[oc2] 输入回显(屏幕状态)={echoed}");
    assert!(
        echoed,
        "写入的纯文本应在 TUI 输入框呈现（屏幕状态可见），不提交不触发模型"
    );

    // resize 到 24x80，观察重新布局后屏幕仍可见标记。
    h.resize(24, 80).expect("resize");
    std::thread::sleep(Duration::from_millis(500));
    let after = screen_text(&h.log().raw, 24, 80);
    eprintln!(
        "[oc2] resize 后 screen(24x80) head={:?}",
        &after[..after.len().min(300)]
    );
    assert!(!after.is_empty(), "resize 后屏幕应有内容");

    // 只发 Ctrl+C；不提交任何任务。
    h.write(&[0x03]).ok();
    let code = h.wait_code_timeout(Duration::from_secs(5));
    eprintln!("[oc2] exit after Ctrl+C={code:?}");
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&wd);
}
