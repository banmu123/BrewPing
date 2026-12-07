//! 命令提交与审批裁决的**唯一**业务入口。
//!
//! 🚨 四条入口（Windows Tauri Desktop / Windows HTTP / Windows 建对话首条消息 /
//! 批准后的执行）都必须经过这里。门卫只在 `submit_with_approval` 里判定一次，
//! 绝不出现「HTTP check 一次 → submit 再 check 一次」的双重判定。
//!
//! `pending` 分支不解析执行目标、不注册 CommandStore、不写转录、不 spawn 子进程、
//! 也不生成假 commandId —— 只有 `decide_approval` 拿到用户裁决后才执行一次。

use axum::http::StatusCode;
use serde::Serialize;

use super::approval_gate::{
    ApprovalMode, ApprovalOutcome, ApprovalOutcomeStatus, Decision, PendingApproval,
};
use super::danger_pattern::DangerHit;
use super::http_server::{self, AppState};
use super::command_runner;

/// 提交结果。**typed DTO**：Tauri 桌面端按 `kind` 分派，不再用裸 conversationId
/// 或错误字符串猜命令是否开始执行。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SubmitOutcome {
    /// 已放行并派发执行，`commandId` 是真实 id。
    Submitted {
        #[serde(rename = "conversationId")]
        conversation_id: String,
        #[serde(rename = "commandId")]
        command_id: String,
        status: String,
    },
    /// 挂等确认：没有 commandId、没有执行任务。
    #[serde(rename = "pendingApproval")]
    PendingApproval {
        #[serde(rename = "approvalId")]
        approval_id: String,
        #[serde(rename = "conversationId")]
        conversation_id: Option<String>,
        text: String,
        reasons: Vec<DangerHit>,
        #[serde(rename = "createdAt")]
        created_at: String,
        #[serde(rename = "expiresAt")]
        expires_at: String,
    },
    /// 同幂等键的重放：审批已有终态，不新建、不执行。
    Resolved {
        #[serde(rename = "approvalId")]
        approval_id: String,
        status: String,
        #[serde(rename = "commandId")]
        command_id: Option<String>,
        #[serde(rename = "conversationId")]
        conversation_id: Option<String>,
        error: Option<String>,
    },
}

/// 一条审批的裁决结果（HTTP 与 Tauri 共用）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalDecision {
    #[serde(rename = "approvalId")]
    pub approval_id: String,
    /// `approved` | `denied` | `expired` | `failed`
    pub status: String,
    #[serde(rename = "commandId")]
    pub command_id: Option<String>,
    #[serde(rename = "conversationId")]
    pub conversation_id: Option<String>,
    pub error: Option<String>,
}

fn outcome_to_decision(outcome: ApprovalOutcome) -> ApprovalDecision {
    ApprovalDecision {
        approval_id: outcome.approval_id,
        status: outcome.status.as_str().to_string(),
        command_id: outcome.command_id,
        conversation_id: outcome.conversation_id,
        error: outcome.error,
    }
}

fn approval_to_outcome(approval: &PendingApproval) -> SubmitOutcome {
    SubmitOutcome::PendingApproval {
        approval_id: approval.id.clone(),
        conversation_id: approval.conversation_id.clone(),
        text: approval.text.clone(),
        reasons: approval.reasons.clone(),
        created_at: approval.created_at.to_rfc3339_opts(
            chrono::SecondsFormat::Secs,
            true,
        ),
        expires_at: approval.expires_at.to_rfc3339_opts(
            chrono::SecondsFormat::Secs,
            true,
        ),
    }
}

/// 统一提交：判定 → （放行时）执行。
///
/// `client_command_id` 是客户端幂等键；`mode` 由调用方按对话级档位解析后传入，
/// 保证「谁发起都用同一档位、同一门卫」。
pub async fn submit_with_approval(
    state: &AppState,
    text: &str,
    conversation_id: Option<&str>,
    mode: ApprovalMode,
    source: Option<&str>,
    client_command_id: Option<&str>,
) -> Result<SubmitOutcome, StatusCode> {
    if text.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    match state.approval.check_with_idempotent(
        text,
        mode,
        conversation_id,
        client_command_id,
    ) {
        Decision::Allow => {
            let response = http_server::submit_command(
                state,
                text,
                conversation_id,
                None,
                source,
                client_command_id,
            )
            .await?;
            Ok(SubmitOutcome::Submitted {
                conversation_id: response
                    .session_id
                    .clone()
                    .or_else(|| conversation_id.map(str::to_string))
                    .unwrap_or_default(),
                command_id: response.command_id.clone().unwrap_or_default(),
                status: response.status.clone().unwrap_or_else(|| "queued".to_string()),
            })
        }
        Decision::Pending(approval) => Ok(approval_to_outcome(&approval)),
        Decision::AlreadyResolved(outcome) => Ok(SubmitOutcome::Resolved {
            approval_id: outcome.approval_id.clone(),
            status: outcome.status.as_str().to_string(),
            command_id: outcome.command_id.clone(),
            conversation_id: outcome.conversation_id.clone(),
            error: outcome.error.clone(),
        }),
    }
}

/// 统一裁决：deny 只回状态；approve / always_approve 复用同一个执行入口，
/// 并把真实 commandId 回写进终态（审批 → 命令的唯一权威关联）。
pub async fn decide_approval(
    state: &AppState,
    id: &str,
    action: &str,
    source: Option<&str>,
) -> Result<ApprovalDecision, StatusCode> {
    let Some(resolution) = state.approval.decide(id, action) else {
        // 重复裁决 / 迟到响应：pending 已经被消费。返回终态而不是 404，
        // 这样重复的 approve 不会触发第二次执行，客户端也能收敛。
        return state
            .approval
            .outcome(id)
            .map(outcome_to_decision)
            .ok_or(StatusCode::NOT_FOUND);
    };

    match resolution.action.as_str() {
        "deny" => {
            if let Some(conv_id) = resolution.conversation_id.as_deref() {
                command_runner::append_to_conversation(
                    state,
                    conv_id,
                    "system",
                    "Command denied by user.",
                    None,
                    None,
                )
                .await;
            }
            Ok(ApprovalDecision {
                approval_id: id.to_string(),
                status: "denied".to_string(),
                command_id: None,
                conversation_id: resolution.conversation_id,
                error: None,
            })
        }
        "approve" | "always_approve" => {
            let Some(text) = resolution.text else {
                state
                    .approval
                    .mark_failed(id, "approval has no command text");
                return Err(StatusCode::CONFLICT);
            };
            let result = http_server::submit_command(
                state,
                &text,
                resolution.conversation_id.as_deref(),
                None,
                source,
                None,
            )
            .await;
            match result {
                Ok(response) => {
                    let conversation = resolution
                        .conversation_id
                        .as_deref()
                        .or(response.session_id.as_deref());
                    if let Some(command_id) = response.command_id.as_deref() {
                        state.approval.attach_command(id, command_id, conversation);
                    }
                    Ok(ApprovalDecision {
                        approval_id: id.to_string(),
                        status: "approved".to_string(),
                        command_id: response.command_id,
                        conversation_id: conversation.map(str::to_string),
                        error: None,
                    })
                }
                Err(status) => {
                    state
                        .approval
                        .mark_failed(id, &format!("submit failed (HTTP {})", status.as_u16()));
                    Err(status)
                }
            }
        }
        _ => Err(StatusCode::BAD_REQUEST),
    }
}

/// 桌面 UI 轮询单条审批：跨客户端（iPhone / Watch）裁决后收敛。
pub fn approval_status(state: &AppState, id: &str) -> Option<ApprovalDecision> {
    match state.approval.snapshot(id) {
        super::approval_gate::ApprovalSnapshot::Resolved(outcome) => {
            Some(outcome_to_decision(outcome))
        }
        super::approval_gate::ApprovalSnapshot::Pending(approval) => Some(ApprovalDecision {
            approval_id: approval.id,
            status: "pending".to_string(),
            command_id: None,
            conversation_id: approval.conversation_id,
            error: None,
        }),
        super::approval_gate::ApprovalSnapshot::Unknown => None,
    }
}

/// 供调用方按对话解析档位（避免各入口各写一份回落规则）。
pub fn effective_mode(state: &AppState, conversation_id: Option<&str>) -> ApprovalMode {
    conversation_id
        .and_then(|id| state.conversations.get(id))
        .and_then(|conv| conv.approval_mode.as_deref().and_then(ApprovalMode::parse))
        .unwrap_or_else(|| state.approval.mode())
}

/// 供测试断言：终态是否已落库（不暴露内部 Mutex）。
pub fn outcome_status(state: &AppState, id: &str) -> Option<ApprovalOutcomeStatus> {
    state.approval.outcome(id).map(|o| o.status)
}
