//! 产品化 PTY harness（Phase 5 重写输出管道）。
//!
//! # 为什么不再用 `OutputLog.raw`
//!
//! Phase 4 的 reader 线程把**全部**原始字节追加进 `Vec<u8>`，`pump()` 每秒 10 次
//! `log()` 时再 `clone()` 整份 Vec —— 内存随会话时长线性增长，CPU 随累计输出线性
//! 恶化（长时间 TUI 会话必然越来越卡）。Phase 5 改成：
//!
//! - reader 线程把读到的块放进**有界** `sync_channel`（容量 `QUEUE_CHUNKS` × 4KiB）；
//! - `pump()` 每次只 **drain 已就绪的块**（上限 `MAX_CHUNKS_PER_PUMP`），处理完即丢；
//! - 队列满时 reader **阻塞**（反压到 PTY 内核缓冲），而不是丢弃字节 ——
//!   丢弃会让 VT 解析状态（alternate screen / 光标 / bracketed paste）损坏。
//!
//! 因此内存上界 ≈ 队列容量 + 单次 drain 的临时量，与运行时长无关。
//! `total_bytes` 仍单调累计（仅计数，不保存字节），用于判断「有没有新输出」。

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};

/// 读取块大小（与 Phase 4 一致）。
const CHUNK: usize = 4096;
/// 队列最多缓存的块数：约 2 MiB，足以吸收一次大 TUI 重绘，又不至于无界。
const QUEUE_CHUNKS: usize = 512;
/// 单次 pump 最多消费的块数，避免一次 drain 长时间占用注册表锁。
const MAX_CHUNKS_PER_PUMP: usize = 64;

pub struct PtyHarness {
    master: Box<dyn MasterPty + Send>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
    writer: Option<Box<dyn Write + Send>>,
    /// 有界通道：reader → pump。满则 reader 阻塞（背压），绝不丢字节。
    rx: Receiver<Vec<u8>>,
    /// 已读出的总字节数（只计数）。
    total_bytes: Arc<AtomicUsize>,
    /// 队列中尚未消费的字节数（用于资源上界观测）。
    queued_bytes: Arc<AtomicUsize>,
    reader_done: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl PtyHarness {
    pub fn spawn(cmd: CommandBuilder, size: PtySize) -> anyhow::Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(size)?;
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;

        let (tx, rx) = sync_channel::<Vec<u8>>(QUEUE_CHUNKS);
        let total_bytes = Arc::new(AtomicUsize::new(0));
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let reader_done = Arc::new(AtomicBool::new(false));
        let total_r = Arc::clone(&total_bytes);
        let queued_r = Arc::clone(&queued_bytes);
        let done_r = Arc::clone(&reader_done);
        let reader = std::thread::Builder::new()
            .name("brewping-pty-reader".into())
            .spawn(move || {
                let mut buf = [0u8; CHUNK];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let chunk = buf[..n].to_vec();
                            // 先记账再发送：即使 send 阻塞，计数也反映真实读入量。
                            total_r.fetch_add(n, Ordering::Relaxed);
                            queued_r.fetch_add(n, Ordering::Relaxed);
                            if tx.send(chunk).is_err() {
                                // 接收端已 drop（会话被丢弃）→ 退出线程。
                                queued_r.fetch_sub(n, Ordering::Relaxed);
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                done_r.store(true, Ordering::SeqCst);
            })?;

        Ok(Self {
            master: pair.master,
            child: Arc::new(Mutex::new(child)),
            writer: Some(writer),
            rx,
            total_bytes,
            queued_bytes,
            reader_done,
            reader: Some(reader),
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let w = self
            .writer
            .as_mut()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "writer closed"))?;
        w.write_all(bytes)?;
        w.flush()
    }

    pub fn resize(&self, rows: u16, cols: u16) -> anyhow::Result<()> {
        self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
    }

    /// 消费已就绪的输出块（最多 `MAX_CHUNKS_PER_PUMP` 个）。
    ///
    /// 返回字节块，调用方必须按顺序喂给 `TerminalScreen` 后丢弃 ——
    /// 本层**不保留历史**。
    pub fn drain_chunks(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for _ in 0..MAX_CHUNKS_PER_PUMP {
            match self.rx.try_recv() {
                Ok(chunk) => {
                    self.queued_bytes.fetch_sub(chunk.len(), Ordering::Relaxed);
                    out.push(chunk);
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        out
    }

    /// 已读出的累计字节数（单调递增，仅计数）。
    pub fn total_bytes(&self) -> usize {
        self.total_bytes.load(Ordering::Relaxed)
    }

    /// 队列中尚未消费的字节数（资源上界观测用）。
    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes.load(Ordering::Relaxed)
    }

    /// 队列容量上界（字节），供测试/报告断言。
    pub fn queue_capacity_bytes(&self) -> usize {
        QUEUE_CHUNKS * CHUNK
    }

    pub fn child_pid(&self) -> Option<u32> {
        self.child.lock().unwrap().process_id()
    }

    /// 非阻塞存活查询 + 回收（返回 exit code，若已退出）。
    pub fn try_wait_code(&self) -> Option<u32> {
        let mut c = self.child.lock().unwrap();
        match c.try_wait() {
            Ok(Some(status)) => Some(status.exit_code()),
            _ => None,
        }
    }

    pub fn reader_finished(&self) -> bool {
        self.reader_done.load(Ordering::SeqCst)
    }

    /// 供 ProcessSupervisor 用的 leader 存活判定（只代表**主进程**，不代表进程组）。
    pub fn alive_checker(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let child = Arc::clone(&self.child);
        Arc::new(move || {
            let mut c = child.lock().unwrap();
            match c.try_wait() {
                Ok(Some(_)) => false,
                _ => true,
            }
        })
    }

    /// Unix 权威进程组 id（tcgetpgrp）。
    #[cfg(unix)]
    pub fn process_group_leader(&self) -> Option<i32> {
        self.master.process_group_leader()
    }

    /// 显式关停 reader 线程（会话被丢弃时调用；不阻塞超过 `timeout`）。
    pub fn shutdown_reader(&mut self) {
        // 关闭 master 的写端/读端会让 read 返回 0/err；先尝试 join 一小段时间，
        // 不做无限等待（reader 可能仍阻塞在 send 上，但接收端仍在则不会）。
        if let Some(handle) = self.reader.take() {
            let _ = std::thread::spawn(move || {
                let _ = handle.join();
            });
        }
    }
}

impl Drop for PtyHarness {
    fn drop(&mut self) {
        // Drop 时接收端消失：reader 的 `send` 会返回 Err 并自行退出。
        // 不 join（避免在持有注册表锁的线程里等 IO），线程资源随之释放。
        self.reader.take();
    }
}

// 本组测试 spawn `/bin/sh` + `head /dev/zero`：仅 Unix 有意义。
// Windows runner 没有 /bin/sh —— 未 gate 会让 3 个测试在 Windows 必挂
// （run #201/#202 实证），且属于平台边界而非产品缺陷。
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use portable_pty::CommandBuilder;
    use std::time::{Duration, Instant};

    fn spawn_shell() -> PtyHarness {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        // 快速产生约 2MB 原始字节（不用 shell 循环：并发负载下 shell 生成会拖慢测试）
        cmd.arg("head -c 2000000 /dev/zero");
        PtyHarness::spawn(
            cmd,
            PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
        )
        .expect("spawn")
    }

    // TC-HS5-01  ★ 有界：队列容量固定，读入远超容量也不线性增长内存
    #[test]
    fn output_queue_is_bounded() {
        let mut h = spawn_shell();
        let mut drained = 0usize;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let chunks = h.drain_chunks();
            drained += chunks.iter().map(|c| c.len()).sum::<usize>();
            // 任意时刻，未消费队列不得超过容量上界
            assert!(
                h.queued_bytes() <= h.queue_capacity_bytes(),
                "队列 {} 超过上界 {}",
                h.queued_bytes(),
                h.queue_capacity_bytes()
            );
            // reader 结束且已消费到累计计数才算真正排空（避免在最后几块上提前退出）。
            if h.reader_finished() && drained == h.total_bytes() {
                break;
            }
            if Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(drained > 500_000, "应读入大量输出，实际 {drained}");
        assert_eq!(drained, h.total_bytes(), "累计计数应等于消费总量");
    }

    // TC-HS5-02  增量消费：每次 drain 不会重复返回旧块
    #[test]
    fn drain_is_incremental() {
        let mut h = spawn_shell();
        let mut first_total = 0usize;
        // sh 启动 + 首次输出可能超过几十毫秒，等到有数据再断言（最多 3s）。
        let deadline = Instant::now() + Duration::from_secs(3);
        while first_total == 0 && Instant::now() < deadline {
            first_total += h.drain_chunks().iter().map(|c| c.len()).sum::<usize>();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(first_total > 0, "3s 内应读到首批输出");
        // 后续 drain 只应拿到新数据；总量不超过 reader 总计数
        let mut second = 0usize;
        for _ in 0..20 {
            second += h.drain_chunks().iter().map(|c| c.len()).sum::<usize>();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(first_total + second <= h.total_bytes());
    }

    // TC-HS5-03  空会话 drain 不阻塞、返回空
    #[test]
    fn drain_empty_returns_fast() {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("sleep 0.05");
        let mut h = PtyHarness::spawn(
            cmd,
            PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
        )
        .unwrap();
        let start = Instant::now();
        let first = h.drain_chunks();
        assert!(start.elapsed() < Duration::from_millis(50));
        assert!(first.iter().all(|c| !c.is_empty()));
    }
}
