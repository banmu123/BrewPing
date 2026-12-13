//! BrewPing portable-pty Spike 公共测试库（独立实验，非产品代码）。
//!
//! 提供一个 PTY harness：负责 openpty / spawn / 独立 reader 线程（带分块时间戳）、
//! writer、resize、优雅关闭。所有测试复用它，避免各写一套导致结论不可比。

// Phase 3：Session Controller 架构（独立 Spike，非产品代码）。
pub mod controller;
pub mod platform;
pub mod ready_detector;
pub mod terminal_screen;

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::num::NonZero;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 一次分块读取的记录：到达时刻（相对 start）+ 原始字节。
#[derive(Clone, Debug)]
pub struct Chunk {
    pub at_ms: u128,
    pub bytes: Vec<u8>,
}

/// reader 线程收集的原始流快照。
#[derive(Clone, Debug, Default)]
pub struct ReadLog {
    pub chunks: Vec<Chunk>,
    pub total_bytes: usize,
    /// 原始字节按到达顺序拼接（用于 vt100 解析与原始搜索对照）。
    pub raw: Vec<u8>,
}

/// PTY 会话句柄。
pub struct PtyHarness {
    pub master: Box<dyn MasterPty + Send>,
    pub child: Box<dyn Child + Send + Sync>,
    writer: Option<Box<dyn Write + Send>>,
    log: Arc<Mutex<ReadLog>>,
    start: Instant,
    reader_done: Arc<std::sync::atomic::AtomicBool>,
    read_handle: Option<std::thread::JoinHandle<usize>>,
}

impl PtyHarness {
    /// 启动一个 PTY 子进程。slave 在 spawn 后即被 drop（符合 portable-pty 惯例）。
    pub fn spawn(cmd: CommandBuilder, size: PtySize) -> anyhow::Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(size)?;
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;

        let log = Arc::new(Mutex::new(ReadLog::default()));
        let reader_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let log_r = Arc::clone(&log);
        let done_r = Arc::clone(&reader_done);
        let start = Instant::now();

        let read_handle = std::thread::Builder::new()
            .name("pty-spike-reader".into())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                let mut total = 0usize;
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let at = start.elapsed().as_millis();
                            let mut g = log_r.lock().unwrap();
                            g.chunks.push(Chunk {
                                at_ms: at,
                                bytes: buf[..n].to_vec(),
                            });
                            g.raw.extend_from_slice(&buf[..n]);
                            g.total_bytes += n;
                            drop(g);
                            total += n;
                        }
                        Err(_) => break,
                    }
                }
                done_r.store(true, std::sync::atomic::Ordering::SeqCst);
                total
            })?;

        Ok(Self {
            master: pair.master,
            child,
            writer: Some(writer),
            log,
            start,
            reader_done,
            read_handle: Some(read_handle),
        })
    }

    /// 向 PTY 写入字节（UTF-8 由调用方负责）。
    pub fn write(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        let w = self
            .writer
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("writer already dropped"))?;
        w.write_all(bytes)?;
        w.flush()?;
        Ok(())
    }

    /// 显式关闭 writer（用于测试 EOF 语义）。
    pub fn close_writer(&mut self) {
        drop(self.writer.take());
    }

    /// resize 终端尺寸。
    pub fn resize(&mut self, rows: u16, cols: u16) -> anyhow::Result<()> {
        self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
    }

    /// 子进程 pid（portable-pty 的 process_id）。
    pub fn child_pid(&self) -> u32 {
        self.child.process_id().unwrap_or(0)
    }

    /// 前台进程组 leader（tcgetpgrp，Unix），供 ProcessSupervisor 用权威 pgid 构造终止器。
    #[cfg(unix)]
    pub fn process_group_leader(&self) -> Option<i32> {
        self.master.process_group_leader()
    }

    /// 读取当前日志快照。
    pub fn log(&self) -> ReadLog {
        self.log.lock().unwrap().clone()
    }

    pub fn elapsed_ms(&self) -> u128 {
        self.start.elapsed().as_millis()
    }

    pub fn reader_finished(&self) -> bool {
        self.reader_done.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 等待 reader 线程结束（进程退出或 fd 关闭后）。
    pub fn join_reader(&mut self) -> Option<usize> {
        self.read_handle.take().and_then(|h| h.join().ok())
    }

    /// 轮询子进程是否退出，返回原始 exit status（不阻塞）。
    pub fn try_wait_code(&mut self) -> Option<u32> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.exit_code()),
            _ => None,
        }
    }

    /// 阻塞等待退出（带超时轮询，避免永久卡住）。
    pub fn wait_code_timeout(&mut self, timeout: Duration) -> Option<u32> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(code) = self.try_wait_code() {
                return Some(code);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// 用 vt100 解析原始字节，返回屏幕可见文本（不含 SGR 颜色）。
/// Ask anything 检测应基于屏幕状态，而非原始字节搜索。
pub fn screen_text(raw: &[u8], rows: u16, cols: u16) -> String {
    let rows = NonZero::new(rows).unwrap_or(NonZero::new(24).unwrap());
    let cols = NonZero::new(cols).unwrap_or(NonZero::new(80).unwrap());
    let mut parser = vt100::Parser::new(rows, cols, 0);
    parser.process(raw);
    parser.screen().contents()
}

/// 在屏幕状态中检测就绪标记（大小写不敏感），返回是否命中。
pub fn screen_contains(raw: &[u8], rows: u16, cols: u16, needle: &str) -> bool {
    screen_text(raw, rows, cols)
        .to_lowercase()
        .contains(&needle.to_lowercase())
}

/// 原始字节流搜索（旧 Swift 版做法），用于与屏幕状态检测对照。
pub fn raw_contains(raw: &[u8], needle: &str) -> bool {
    String::from_utf8_lossy(raw).contains(needle)
}
