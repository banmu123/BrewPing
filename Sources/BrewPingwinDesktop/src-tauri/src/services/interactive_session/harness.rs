//! 产品化 PTY harness（移植自 Phase 2 Spike PtyHarness）。
//! reader 线程独立、分块带时间戳；child 包在 Mutex 中以支持共享存活查询。

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, Default)]
pub struct OutputLog {
    pub total_bytes: usize,
    pub raw: Vec<u8>,
}

pub struct PtyHarness {
    master: Box<dyn MasterPty + Send>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
    writer: Option<Box<dyn Write + Send>>,
    log: Arc<Mutex<OutputLog>>,
    reader_done: Arc<AtomicBool>,
    _reader_handle: Option<std::thread::JoinHandle<usize>>,
}

impl PtyHarness {
    pub fn spawn(cmd: CommandBuilder, size: PtySize) -> anyhow::Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(size)?;
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;

        let log = Arc::new(Mutex::new(OutputLog::default()));
        let reader_done = Arc::new(AtomicBool::new(false));
        let log_r = Arc::clone(&log);
        let done_r = Arc::clone(&reader_done);
        let handle = std::thread::Builder::new()
            .name("brewping-pty-reader".into())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                let mut total = 0usize;
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut g = log_r.lock().unwrap();
                            g.raw.extend_from_slice(&buf[..n]);
                            g.total_bytes += n;
                            drop(g);
                            total += n;
                        }
                        Err(_) => break,
                    }
                }
                done_r.store(true, Ordering::SeqCst);
                total
            })?;

        Ok(Self {
            master: pair.master,
            child: Arc::new(Mutex::new(child)),
            writer: Some(writer),
            log,
            reader_done,
            _reader_handle: Some(handle),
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

    pub fn log(&self) -> OutputLog {
        self.log.lock().unwrap().clone()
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

    /// 供 ProcessSupervisor 用的存活判定闭包（查询真实 child，非静态 flag）。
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
}
