//! Session Registry：管理所有交互式会话（产品化，Phase 4）。
//!
//! 要求：唯一 ID（后端生成）、状态独立、终态拒绝输入、取消幂等、异常释放、
//! 支持查询。所有会话用 Mutex 串行访问，避免共享终端解析状态。

use super::controller::{PtySessionController, SessionEvent, SessionSnapshot, TerminalInput};
use super::opencode_adapter::{build_interactive_launch, mock_mode_enabled, OpenCodeReadyPolicy};
use super::process_supervisor::TerminateConfig;
use super::ready_detector::ReadyDetector;
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug)]
pub enum SessionRegistryError {
    NotFound(String),
    Terminal(String),
    Spawn(String),
    Unsupported(String),
}

impl SessionRegistryError {
    pub fn message(&self) -> String {
        match self {
            SessionRegistryError::NotFound(_) => "session not found".into(),
            SessionRegistryError::Terminal(_) => "session is not running (terminal state)".into(),
            SessionRegistryError::Spawn(m) => m.clone(),
            SessionRegistryError::Unsupported(m) => m.clone(),
        }
    }
}

pub struct SessionRegistry {
    sessions: Mutex<HashMap<String, PtySessionController>>,
    /// 最近一次启动的会话 id（用于"重新打开面板时恢复哪一个"）。
    last_started: Mutex<Option<String>>,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            last_started: Mutex::new(None),
        }
    }

    /// 启动一个交互式会话。session_id 由后端生成（uuid v4）。
    /// opencode_path 来自 agent_discovery（后端权威）；前端无法指定可执行文件。
    pub fn start_opencode(
        &self,
        opencode_path: Option<&str>,
        rows: u16,
        cols: u16,
    ) -> Result<String, SessionRegistryError> {
        // Windows：交互式 Job Object 未实现，明确不支持（默认 headless）。
        #[cfg(windows)]
        return Err(SessionRegistryError::Unsupported(
            "interactive PTY is not supported on Windows yet; use headless mode".into(),
        ));

        let mock = mock_mode_enabled();
        let spec =
            build_interactive_launch(opencode_path, mock).map_err(SessionRegistryError::Spawn)?;

        let id = format!("ipty_{}", uuid::Uuid::new_v4().simple());
        let detector = ReadyDetector::new(Box::new(OpenCodeReadyPolicy));
        let ctrl = PtySessionController::start(
            id.clone(),
            spec.command,
            rows,
            cols,
            detector,
            TerminateConfig::default(),
        )
        .map_err(SessionRegistryError::Spawn)?;

        let mut map = self.sessions.lock().unwrap();
        map.insert(id.clone(), ctrl);
        *self.last_started.lock().unwrap() = Some(id.clone());
        Ok(id)
    }

    /// 向指定会话写入终端输入（仅运行态；终态拒绝）。
    pub fn write_input(
        &self,
        session_id: &str,
        input: TerminalInput,
    ) -> Result<(), SessionRegistryError> {
        let mut map = self.sessions.lock().unwrap();
        let ctrl = map
            .get_mut(session_id)
            .ok_or_else(|| SessionRegistryError::NotFound(session_id.into()))?;
        ctrl.send_input(input)
            .map_err(|_| SessionRegistryError::Terminal(session_id.into()))
    }

    /// resize（范围校验在 IPC 层完成）。
    pub fn resize(
        &self,
        session_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(), SessionRegistryError> {
        let mut map = self.sessions.lock().unwrap();
        let ctrl = map
            .get_mut(session_id)
            .ok_or_else(|| SessionRegistryError::NotFound(session_id.into()))?;
        ctrl.resize(rows, cols)
            .map_err(|_| SessionRegistryError::Terminal(session_id.into()))
    }

    /// 取消会话（幂等）。返回实际终止结果（前端据此显示成功/失败）。
    pub fn cancel(
        &self,
        session_id: &str,
    ) -> Result<super::process_supervisor::TerminateOutcome, SessionRegistryError> {
        let mut map = self.sessions.lock().unwrap();
        let ctrl = map
            .get_mut(session_id)
            .ok_or_else(|| SessionRegistryError::NotFound(session_id.into()))?;
        Ok(ctrl.cancel())
    }

    /// 查询会话快照。
    pub fn status(&self, session_id: &str) -> Result<SessionSnapshot, SessionRegistryError> {
        let map = self.sessions.lock().unwrap();
        let ctrl = map
            .get(session_id)
            .ok_or_else(|| SessionRegistryError::NotFound(session_id.into()))?;
        Ok(ctrl.snapshot())
    }

    /// 可恢复的活动会话：优先返回最近启动且**非终态**的会话。
    ///
    /// 产品语义（Phase 5）：关闭面板 ≠ 停止会话。前端重新挂载时先问这里，
    /// 有活动会话就恢复它，绝不重复启动一个新的 OpenCode。
    pub fn active_snapshot(&self) -> Option<SessionSnapshot> {
        let map = self.sessions.lock().unwrap();
        let last = self.last_started.lock().unwrap().clone();
        if let Some(id) = last {
            if let Some(ctrl) = map.get(&id) {
                if !ctrl.is_terminal() {
                    return Some(ctrl.snapshot());
                }
            }
        }
        // 最近一个已结束（比如用户刚停掉）则不恢复；避免旧会话被当成运行中。
        None
    }

    /// 泵所有会话的输出，返回 (session_id, events) 列表。
    /// 只对运行态会话泵；终态会话不再产生输出事件（防止迟到事件覆盖终态）。
    pub fn pump_all(&self) -> Vec<(String, Vec<SessionEvent>)> {
        let mut map = self.sessions.lock().unwrap();
        let mut result = Vec::new();
        for (id, ctrl) in map.iter_mut() {
            if ctrl.is_terminal() {
                continue;
            }
            let events = ctrl.pump();
            if !events.is_empty() {
                result.push((id.clone(), events));
            }
        }
        result
    }

    /// 取消所有会话（应用退出时调用）。返回会话 id → 终止结果。
    pub fn cancel_all(&self) -> Vec<(String, super::process_supervisor::TerminateOutcome)> {
        let mut map = self.sessions.lock().unwrap();
        let ids: Vec<String> = map.keys().cloned().collect();
        let mut out = Vec::new();
        for id in ids {
            if let Some(ctrl) = map.get_mut(&id) {
                out.push((id, ctrl.cancel()));
            }
        }
        out
    }

    /// 清理已终止且 reader 结束的会话（释放资源）。
    pub fn reap_finished(&self) -> usize {
        let mut map = self.sessions.lock().unwrap();
        let before = map.len();
        map.retain(|_, c| !(c.is_terminal() && c.reader_finished()));
        before - map.len()
    }
}
