//! 产品化 PtySessionController（移植自 Phase 3 Spike，产品化调整）。
//!
//! - 持有 PtyHarness（reader 已在独立线程）+ TerminalScreen + ReadyDetector + ProcessSupervisor。
//! - 事件由 `pump()` 产出并交给 Registry 的后台任务桥接到 Tauri（不在本层阻塞 UI）。
//! - 两条取消路径分离：send_input(CtrlC) 写 PTY；cancel() 走 ProcessSupervisor。
//! - 终态唯一、取消幂等；错误原因脱敏（不含 API Key / 环境变量）。

use super::harness::PtyHarness;
use super::process_supervisor::{ProcessSupervisor, TerminateConfig, TerminateOutcome};
use super::ready_detector::{ProcessFacts, ReadyDetector, ReadyState};
use super::terminal_screen::{ScreenSnapshot, TerminalScreen};
use portable_pty::CommandBuilder;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalInput {
    Text(String),
    Paste(String),
    Enter,
    CtrlC,
    Escape,
    ArrowUp,
    ArrowDown,
}

impl TerminalInput {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            TerminalInput::Text(s) => s.as_bytes().to_vec(),
            TerminalInput::Paste(s) => {
                let mut v = b"\x1b[200~".to_vec();
                v.extend_from_slice(s.as_bytes());
                v.extend_from_slice(b"\x1b[201~");
                v
            }
            TerminalInput::Enter => b"\r".to_vec(),
            TerminalInput::CtrlC => vec![0x03],
            TerminalInput::Escape => vec![0x1b],
            TerminalInput::ArrowUp => b"\x1b[A".to_vec(),
            TerminalInput::ArrowDown => b"\x1b[B".to_vec(),
        }
    }
}

/// 会话事件（桥接到 Tauri Event）。
#[derive(Clone, Debug)]
pub enum SessionEvent {
    Started {
        session_id: String,
    },
    ScreenUpdated {
        snapshot: ScreenSnapshot,
        ready: ReadyState,
    },
    ReadyForInput,
    Busy,
    Cancelling,
    Cancelled {
        outcome: TerminateOutcome,
    },
    Exited {
        code: Option<u32>,
    },
    Failed {
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionStatus {
    Running,
    Cancelling,
    Cancelled,
    Exited,
    Failed,
}

/// 面向前端的会话状态快照。
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    pub session_id: String,
    pub status: SessionStatus,
    pub ready: ReadyState,
    pub screen: ScreenSnapshot,
    pub cancel_count: u32,
}

/// 产品化会话控制器。
pub struct PtySessionController {
    pub session_id: String,
    harness: PtyHarness,
    screen: TerminalScreen,
    detector: ReadyDetector,
    supervisor: ProcessSupervisor,
    status: SessionStatus,
    ready: ReadyState,
    cancel_count: u32,
    exit_code: Option<u32>,
    /// 上一次推送的 ready，用于避免重复事件。
    last_ready: ReadyState,
}

impl PtySessionController {
    /// 启动会话。opencode_path / mock 由后端决定；detector policy 由 Adapter 注入。
    pub fn start(
        session_id: String,
        cmd: CommandBuilder,
        rows: u16,
        cols: u16,
        detector: ReadyDetector,
        cfg: TerminateConfig,
    ) -> Result<Self, String> {
        let harness = PtyHarness::spawn(
            cmd,
            portable_pty::PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            },
        )
        .map_err(|e| sanitize_error("spawn failed", &e))?;

        // 权威 pgid（tcgetpgrp），不硬编码 pid==pgid。
        #[cfg(unix)]
        let pgid = harness
            .process_group_leader()
            .unwrap_or_else(|| harness.child_pid().unwrap_or(0) as i32);
        #[cfg(not(unix))]
        let pgid = 0i32;

        // 存活回调查询 harness 里真实的 child（唯一 reap 点，避免重复 wait 冲突）。
        let alive_arc = harness.alive_checker();
        let alive_cb: Box<dyn Fn() -> bool + Send + Sync> = Box::new(move || alive_arc());
        #[cfg(unix)]
        let supervisor = ProcessSupervisor::new_unix(pgid, cfg).with_alive_check(alive_cb);
        #[cfg(windows)]
        let supervisor = ProcessSupervisor::new_unsupported(cfg).with_alive_check(alive_cb);

        Ok(Self {
            session_id,
            harness,
            screen: TerminalScreen::new(rows, cols),
            detector,
            supervisor,
            status: SessionStatus::Running,
            ready: ReadyState::Starting,
            cancel_count: 0,
            exit_code: None,
            last_ready: ReadyState::Starting,
        })
    }

    /// 泵一次：把新输出喂给屏幕，更新就绪状态，返回需要推送的事件。
    /// 由 Registry 后台任务调用；不在 UI 线程阻塞。
    pub fn pump(&mut self) -> Vec<SessionEvent> {
        let mut out = Vec::new();
        // Phase 5：按块增量消费（每次最多 MAX_CHUNKS_PER_PUMP 块），处理完即丢；
        // 不再 clone 整份历史输出（Phase 4 的 O(累计输出) 每次 pump 已移除）。
        let chunks = self.harness.drain_chunks();
        let got_output = !chunks.is_empty();
        for chunk in chunks {
            self.screen.process(&chunk);
        }

        let alive = self.harness.try_wait_code().is_none();
        let snap = self.screen.snapshot();
        let next = self.detector.evaluate(
            &snap,
            ProcessFacts {
                alive,
                exit_code: None,
            },
        );

        // 终态一致性：一旦终态，不再回退到运行状态。
        if matches!(
            self.status,
            SessionStatus::Cancelled | SessionStatus::Exited | SessionStatus::Failed
        ) {
            return out;
        }

        if got_output && next == self.last_ready {
            // 输出在变但就绪态没变（例如 TUI 持续重绘）也要推快照，
            // 否则界面会停在第一帧。
            out.push(SessionEvent::ScreenUpdated {
                snapshot: snap.clone(),
                ready: next,
            });
        }
        if next != self.last_ready {
            out.push(SessionEvent::ScreenUpdated {
                snapshot: snap.clone(),
                ready: next,
            });
            match next {
                ReadyState::ReadyForInput => out.push(SessionEvent::ReadyForInput),
                ReadyState::Busy => out.push(SessionEvent::Busy),
                ReadyState::Exited => {
                    // 自然退出（非取消路径）。
                    self.status = SessionStatus::Exited;
                    self.exit_code = self.harness.try_wait_code();
                    out.push(SessionEvent::Exited {
                        code: self.exit_code,
                    });
                }
                _ => {}
            }
            self.last_ready = next;
            self.ready = next;
        }
        out
    }

    /// 路径 A：终端输入（含 Ctrl+C）。终态后拒绝写入。
    pub fn send_input(&mut self, input: TerminalInput) -> Result<(), String> {
        if self.status != SessionStatus::Running {
            return Err("session is not running".to_string());
        }
        self.harness
            .write(&input.encode())
            .map_err(|e| sanitize_error("input write failed", &e))
    }

    /// 路径 B：取消会话（真正的任务取消），幂等。
    pub fn cancel(&mut self) -> TerminateOutcome {
        // 只有真正结束的会话才直接 AlreadyExited；Failed 允许重试（上次信号可能失败），
        // Cancelling 期间重复点击返回 InProgress（不能谎报"已停止"）。
        if matches!(
            self.status,
            SessionStatus::Cancelled | SessionStatus::Exited
        ) {
            return TerminateOutcome::AlreadyExited;
        }
        if self.status == SessionStatus::Cancelling {
            return TerminateOutcome::InProgress;
        }
        self.cancel_count += 1;
        self.status = SessionStatus::Cancelling;
        let outcome = self.supervisor.terminate();
        self.status = match outcome {
            TerminateOutcome::Graceful
            | TerminateOutcome::Forced
            | TerminateOutcome::AlreadyExited => SessionStatus::Cancelled,
            // 理论上不可达（Cancelling 已在入口拦截），保持状态机自洽。
            TerminateOutcome::InProgress => SessionStatus::Cancelling,
            TerminateOutcome::Failed | TerminateOutcome::UnsupportedPlatform => {
                SessionStatus::Failed
            }
        };
        outcome
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<(), String> {
        self.harness
            .resize(rows, cols)
            .map_err(|e| sanitize_error("resize failed", &e))?;
        self.screen.resize(rows, cols);
        Ok(())
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            session_id: self.session_id.clone(),
            status: self.status,
            ready: self.ready,
            screen: self.screen.snapshot(),
            cancel_count: self.cancel_count,
        }
    }

    pub fn status(&self) -> SessionStatus {
        self.status
    }
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status,
            SessionStatus::Cancelled | SessionStatus::Exited | SessionStatus::Failed
        )
    }
    pub fn reader_finished(&self) -> bool {
        self.harness.reader_finished()
    }

    /// 等待自然退出（后台任务用）。
    pub fn wait_exit(&self, timeout: Duration) -> bool {
        super::process_supervisor::wait_exit_timeout(
            || self.harness.try_wait_code().is_some(),
            timeout,
            Duration::from_millis(20),
        )
    }
}

/// 错误脱敏：只保留固定前缀 + 错误类别，不拼入原始 e（可能含路径/环境变量/敏感参数）。
fn sanitize_error(prefix: &str, e: &(impl std::fmt::Display + ?Sized)) -> String {
    let msg = e.to_string().to_lowercase();
    let kind = if msg.contains("not found") || msg.contains("no such file") {
        "not_found"
    } else if msg.contains("permission") || msg.contains("denied") {
        "permission_denied"
    } else {
        "io_error"
    };
    format!("{prefix}: {kind}")
}
