//! Tauri Event 桥接与背压（Phase 4）。
//!
//! - SessionEvent → Tauri 事件名 + payload（纯函数，可测试）。
//! - 背压：ScreenSnapshot 合并 —— 一个 pump 周期内只推送最新屏幕状态；
//!   终态事件（Ready/Busy/Cancelled/Exited/Failed）不合并、不丢弃。
//! - 原始字节输出**不**逐块推送给前端（避免无界事件洪流），只推解析后的屏幕快照。

use super::controller::SessionEvent;
use super::ready_detector::ReadyState;
use serde_json::json;

/// 事件名前缀（命名空间，避免与现有 terminal-updated 冲突）。
pub const EVENT_PREFIX: &str = "interactive-session://";

/// 把 SessionEvent 映射为 (事件名, payload)。纯函数。
pub fn to_tauri_event(session_id: &str, ev: &SessionEvent) -> (&'static str, serde_json::Value) {
    match ev {
        SessionEvent::Started { session_id: sid } => {
            ("session-started", json!({ "sessionId": sid }))
        }
        SessionEvent::ScreenUpdated { snapshot, ready } => (
            "session-screen-updated",
            json!({
                "sessionId": session_id,
                "screen": snapshot,
                "ready": ready.as_str(),
            }),
        ),
        SessionEvent::ReadyForInput => (
            "session-ready",
            json!({ "sessionId": session_id, "ready": ReadyState::ReadyForInput.as_str() }),
        ),
        SessionEvent::Busy => (
            "session-busy",
            json!({ "sessionId": session_id, "ready": ReadyState::Busy.as_str() }),
        ),
        SessionEvent::Cancelling => ("session-cancelling", json!({ "sessionId": session_id })),
        SessionEvent::Cancelled { outcome } => (
            "session-cancelled",
            json!({ "sessionId": session_id, "outcome": format!("{outcome:?}").to_lowercase() }),
        ),
        SessionEvent::Exited { code } => (
            "session-exited",
            json!({ "sessionId": session_id, "code": code }),
        ),
        SessionEvent::Failed { reason } => (
            "session-failed",
            json!({ "sessionId": session_id, "reason": reason }),
        ),
    }
}

/// 背压合并：一个 pump 批次的事件 → 需要实际发出的事件（引用切片）。
///
/// 规则：
/// - ScreenUpdated 只保留**最后一个**（最新屏幕快照，合并过时快照）；
/// - ReadyForInput / Busy 若紧随 ScreenUpdated 则保留（它们是终端状态要点）；
/// - 终态/取消类事件全部保留，且若出现则丢弃其之前的 ScreenUpdated（终态优先）。
/// - Started 保留。
pub fn coalesce(events: &[SessionEvent]) -> Vec<&SessionEvent> {
    // 是否批次内出现终态事件。
    let has_terminal = events.iter().any(|e| {
        matches!(
            e,
            SessionEvent::Cancelled { .. }
                | SessionEvent::Exited { .. }
                | SessionEvent::Failed { .. }
        )
    });

    let mut result: Vec<&SessionEvent> = Vec::new();
    let mut last_screen_idx: Option<usize> = None;

    for (i, e) in events.iter().enumerate() {
        match e {
            SessionEvent::ScreenUpdated { .. } => {
                if !has_terminal {
                    last_screen_idx = Some(i);
                }
            }
            SessionEvent::Started { .. }
            | SessionEvent::ReadyForInput
            | SessionEvent::Busy
            | SessionEvent::Cancelling
            | SessionEvent::Cancelled { .. }
            | SessionEvent::Exited { .. }
            | SessionEvent::Failed { .. } => {
                result.push(e);
            }
        }
    }

    if let Some(idx) = last_screen_idx {
        // 把最新的屏幕更新插到状态事件之前（前端先拿到屏幕，再拿到就绪提示）。
        let screen = &events[idx];
        let pos = result
            .iter()
            .position(|e| matches!(e, SessionEvent::ReadyForInput | SessionEvent::Busy))
            .unwrap_or(result.len());
        result.insert(pos, screen);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::interactive_session::terminal_screen::ScreenSnapshot;

    fn snap() -> ScreenSnapshot {
        ScreenSnapshot {
            text: "x".into(),
            rows: 40,
            cols: 120,
            cursor_row: 0,
            cursor_col: 0,
            alternate_screen: false,
            bracketed_paste: false,
            hide_cursor: false,
            raw_bytes: 1,
        }
    }

    #[test]
    fn coalesces_multiple_screen_updates() {
        let events = vec![
            SessionEvent::Started {
                session_id: "s".into(),
            },
            SessionEvent::ScreenUpdated {
                snapshot: snap(),
                ready: ReadyState::Starting,
            },
            SessionEvent::ScreenUpdated {
                snapshot: snap(),
                ready: ReadyState::ReadyForInput,
            },
            SessionEvent::ReadyForInput,
        ];
        let out = coalesce(&events);
        let screens = out
            .iter()
            .filter(|e| matches!(e, SessionEvent::ScreenUpdated { .. }))
            .count();
        assert_eq!(screens, 1, "多个屏幕更新应合并为最新一个");
        assert!(out
            .iter()
            .any(|e| matches!(e, SessionEvent::Started { .. })));
        assert!(out.iter().any(|e| matches!(e, SessionEvent::ReadyForInput)));
    }

    #[test]
    fn terminal_event_drops_stale_screen() {
        let events = vec![
            SessionEvent::ScreenUpdated {
                snapshot: snap(),
                ready: ReadyState::Busy,
            },
            SessionEvent::Cancelled {
                outcome: super::super::process_supervisor::TerminateOutcome::Graceful,
            },
        ];
        let out = coalesce(&events);
        assert!(
            !out.iter()
                .any(|e| matches!(e, SessionEvent::ScreenUpdated { .. })),
            "终态批次应丢弃过时屏幕"
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, SessionEvent::Cancelled { .. })));
    }

    #[test]
    fn event_names_namespaced() {
        let (name, payload) = to_tauri_event("s1", &SessionEvent::ReadyForInput);
        assert_eq!(name, "session-ready");
        assert_eq!(payload["sessionId"], "s1");
    }
}
