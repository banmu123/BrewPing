//! PtySessionController：统一 PTY 会话生命周期（独立 Spike，非产品代码）。
//!
//! 核心设计（Phase 2 结论落地）：
//! 1. 业务层只依赖 TerminalScreen 的屏幕快照，ReadyDetector 不看原始字节；
//! 2. **两条取消路径严格分离**：
//!    - send_input(TerminalInput::CtrlC) → 写入 PTY（OpenTUI 输入框态可能只清输入，非退出）
//!    - cancel_session() → ProcessSupervisor 主动终止进程树（真正的任务取消）
//! 3. SessionEvent 是唯一对外事件流；状态由 controller 单点维护，终态唯一。

use crate::platform::{ProcessTreeTerminator, TerminateConfig, TerminateOutcome};
use crate::ready_detector::{ProcessFacts, ReadyDetector, ReadyState};
use crate::terminal_screen::TerminalScreen;
use crate::PtyHarness;
use portable_pty::CommandBuilder;
use std::time::Duration;

/// 写入 PTY 的输入事件（TerminalInput）。Ctrl+C 是「终端输入」，不是会话取消。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalInput {
    Text(String),
    /// bracketed paste：\e[200~ text \e[201~
    Paste(String),
    Enter,
    CtrlC,
    Escape,
    ArrowUp,
    ArrowDown,
}

impl TerminalInput {
    /// 编码为写入 PTY 的字节。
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

/// 统一会话事件。按任务要求划分，且区分 TerminalInput 触发的屏幕变化与会话级取消事件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    Started,
    OutputReceived {
        bytes: u64,
    },
    ScreenUpdated {
        ready: ReadyState,
    },
    ReadyForInput,
    Busy,
    Cancelling,
    /// 任务取消完成（由 cancel_session 路径产生）。
    Cancelled {
        outcome: TerminateOutcome,
    },
    /// 子进程自然退出（非取消路径）。
    Exited {
        code: Option<u32>,
    },
    Failed {
        reason: String,
    },
}

/// 会话最终状态（唯一、收敛）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionStatus {
    Running,
    Cancelling,
    Cancelled,
    Exited,
    Failed,
}

/// Controller 状态快照，供测试与上层读取。
#[derive(Clone, Debug)]
pub struct ControllerState {
    pub status: SessionStatus,
    pub ready: ReadyState,
    pub events: Vec<SessionEvent>,
    pub cancel_count: u32,
    pub exit_code: Option<u32>,
}

/// PtySessionController 的最小可运行原型。
/// 持有 PtyHarness（读写）、TerminalScreen（屏幕）、ReadyDetector（判定）。
/// 进程树终止通过注入的 terminator（平台抽象）完成，便于单测替换。
pub struct PtySessionController<S: ProcessTreeTerminator> {
    pub harness: PtyHarness,
    screen: TerminalScreen,
    detector: ReadyDetector,
    terminator: Option<S>,
    state: ControllerState,
    terminate_cfg: TerminateConfig,
}

impl<S: ProcessTreeTerminator> PtySessionController<S> {
    /// 启动会话：spawn 子进程 + 初始化屏幕。
    /// `terminator_factory` 在拿到真实子进程 pid 后调用，避免向占位/错误 pid 发信号。
    pub fn start<F>(
        cmd: CommandBuilder,
        rows: u16,
        cols: u16,
        terminator_factory: F,
        terminate_cfg: TerminateConfig,
    ) -> anyhow::Result<Self>
    where
        F: FnOnce(u32) -> S,
    {
        let harness = PtyHarness::spawn(
            cmd,
            portable_pty::PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            },
        )?;
        // 进程组 id：Unix 用 tcgetpgrp 的权威值，退化用子进程 pid（Windows 无此概念）。
        #[cfg(unix)]
        let group_id: u32 = harness
            .process_group_leader()
            .map(|g| g as u32)
            .unwrap_or_else(|| harness.child_pid());
        #[cfg(not(unix))]
        let group_id: u32 = harness.child_pid();
        let terminator = terminator_factory(group_id);
        let mut state = ControllerState {
            status: SessionStatus::Running,
            ready: ReadyState::Starting,
            events: vec![SessionEvent::Started],
            cancel_count: 0,
            exit_code: None,
        };
        state.events.push(SessionEvent::OutputReceived { bytes: 0 });
        Ok(Self {
            harness,
            screen: TerminalScreen::new(rows, cols),
            detector: ReadyDetector::new(),
            terminator: Some(terminator),
            state,
            terminate_cfg,
        })
    }

    /// 泵一次输出：读取 Harness 新收集的分块，喂给屏幕，更新就绪状态。
    /// 返回是否产生了 ScreenUpdated 事件。
    pub fn pump_screen(&mut self) -> bool {
        let log = self.harness.log();
        // 增量：只处理尚未喂入的字节（按 total_bytes 记录位置）。
        let already = self.screen.raw_bytes() as usize;
        if log.total_bytes > already {
            let new_bytes = &log.raw[already..];
            self.screen.process(new_bytes);
            self.state.events.push(SessionEvent::OutputReceived {
                bytes: log.total_bytes as u64,
            });
        }
        let snap = self.screen.snapshot();
        let alive = self.harness.try_wait_code().is_none();
        let next = self.detector.evaluate(
            &snap,
            ProcessFacts {
                alive,
                exit_code: None,
            },
        );
        let changed = next != self.state.ready;
        self.state.ready = next;
        if changed {
            self.state
                .events
                .push(SessionEvent::ScreenUpdated { ready: next });
            match next {
                ReadyState::ReadyForInput => self.state.events.push(SessionEvent::ReadyForInput),
                ReadyState::Busy => self.state.events.push(SessionEvent::Busy),
                ReadyState::Exited => {
                    self.state.status = SessionStatus::Exited;
                }
                _ => {}
            }
        }
        changed
    }

    /// 路径 A：向 PTY 发送终端输入（含 Ctrl+C）。这不改变会话取消状态。
    pub fn send_input(&mut self, input: TerminalInput) -> anyhow::Result<()> {
        if self.state.status != SessionStatus::Running {
            anyhow::bail!("session not running");
        }
        self.harness.write(&input.encode())
    }

    /// 路径 B：取消会话 —— ProcessSupervisor 终止进程树。与 send_input 完全分离。
    /// 幂等：重复取消不重复发信号、不重复产生 Cancelled 事件。
    pub fn cancel_session(&mut self) -> TerminateOutcome {
        if self.state.status == SessionStatus::Cancelled
            || self.state.status == SessionStatus::Failed
            || self.state.status == SessionStatus::Exited
        {
            return TerminateOutcome::AlreadyExited;
        }
        self.state.cancel_count += 1;
        self.state.status = SessionStatus::Cancelling;
        self.state.events.push(SessionEvent::Cancelling);

        let Some(term) = self.terminator.as_mut() else {
            self.state.status = SessionStatus::Failed;
            self.state.events.push(SessionEvent::Failed {
                reason: "no terminator".into(),
            });
            return TerminateOutcome::Failed;
        };

        // 按配置的完整终止序列：优雅 → 超时 → 强制 → 回收（Unix 覆盖，Windows 走 trait 退化默认）。
        let outcome = term.terminate_full(&self.terminate_cfg);
        let _ = term.reap();

        self.state.status = match outcome {
            TerminateOutcome::Graceful
            | TerminateOutcome::Forced
            | TerminateOutcome::AlreadyExited => SessionStatus::Cancelled,
            TerminateOutcome::Failed => SessionStatus::Failed,
        };
        self.state.events.push(SessionEvent::Cancelled { outcome });
        outcome
    }

    /// resize 终端（屏幕与 PTY 同步）。
    pub fn resize(&mut self, rows: u16, cols: u16) -> anyhow::Result<()> {
        self.harness.resize(rows, cols)?;
        self.screen.resize(rows, cols);
        Ok(())
    }

    /// 当前屏幕快照（供测试/上层；业务判定请用 ready_state）。
    pub fn snapshot(&self) -> crate::terminal_screen::ScreenSnapshot {
        self.screen.snapshot()
    }

    pub fn state(&self) -> &ControllerState {
        &self.state
    }
    pub fn status(&self) -> SessionStatus {
        self.state.status
    }
    pub fn ready_state(&self) -> ReadyState {
        self.state.ready
    }
    pub fn events(&self) -> &[SessionEvent] {
        &self.state.events
    }

    /// 等待子进程自然退出并回收（非取消路径），带超时。
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<u32> {
        let code = self.harness.wait_code_timeout(timeout);
        if let Some(c) = code {
            if self.state.status == SessionStatus::Running {
                self.state.status = SessionStatus::Exited;
                self.state.exit_code = Some(c);
                self.state.ready = ReadyState::Exited;
                self.state
                    .events
                    .push(SessionEvent::Exited { code: Some(c) });
            }
        }
        code
    }

    /// reader 是否已结束（生命周期验证用）。
    pub fn reader_finished(&self) -> bool {
        self.harness.reader_finished()
    }
}
