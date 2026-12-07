//! 授权网关：在命令进入 agent 之前判定「放行」还是「挂起等确认」。
//!
//! 与 macOS `Sources/App/ApprovalGate.swift` 行为一致：
//! - 三档模式 `safe`（默认）/ `askAll` / `auto`；
//!   档位**按对话**存放（`Conversation.approval_mode`，创建时固化），
//!   对话未设置时回落到本网关的全局默认值（`~/.brewping/approval.json`）；
//! - `safe` 命中危险模式且不在「总是允许」白名单里 → 挂起；
//! - pending 有效期 300 秒，超时自动作废（缺席不表态 ≠ 默认放行）；
//! - 「总是允许」只接受**已知的** danger code，拒绝未知 code 注入持久化；
//! - 全局档位与白名单落在 `~/.brewping/approval.json`（权限 0600）。
//!
//! 职责单一 —— 只管**判定与队列**，不执行命令。执行动作由调用方
//! （HTTP 层的 `/api/approvals/:id`，或桌面前端）拿到 `Resolution` 后完成，
//! 这样网关不会反向依赖命令执行层，避免循环引用。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::danger_pattern::{self, DangerHit};

/// 授权模式：决定 agent 发起的操作在多大程度上需要用户确认。
///
/// - `Safe`（默认）：只拦截命中危险模式的操作，其余自动放行；
/// - `AskAll`：每一条命令都要确认（供极度谨慎的用户手动升级）；
/// - `Auto`：全程免确认，等同 Claude Code 的 `--dangerously-skip-permissions`。
///
/// 默认落在 `Safe`，是「默认谨慎 + 渐进放权」策略的锚点。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalMode {
    #[serde(rename = "safe")]
    Safe,
    #[serde(rename = "askAll")]
    AskAll,
    #[serde(rename = "auto")]
    Auto,
}

impl Default for ApprovalMode {
    fn default() -> Self {
        ApprovalMode::Safe
    }
}

impl ApprovalMode {
    /// 与 macOS `ApprovalMode.rawValue` / iOS `Mode.rawValue` 完全一致的字符串。
    pub fn as_str(&self) -> &'static str {
        match self {
            ApprovalMode::Safe => "safe",
            ApprovalMode::AskAll => "askAll",
            ApprovalMode::Auto => "auto",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "safe" => Some(ApprovalMode::Safe),
            "askAll" => Some(ApprovalMode::AskAll),
            "auto" => Some(ApprovalMode::Auto),
            _ => None,
        }
    }
}

/// 一条等待用户确认的命令。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingApproval {
    pub id: String,
    pub text: String,
    pub reasons: Vec<DangerHit>,
    /// 序列化为 ISO8601（秒级、UTC），与 macOS `ISO8601DateFormatter()` 输出一致。
    #[serde(serialize_with = "serialize_iso8601")]
    pub created_at: DateTime<Utc>,
    /// 自动作废时刻 = created_at + PENDING_TTL_SECS。桌面 UI 据此显示倒计时，
    /// 无需自己猜 TTL（与 macOS `DesktopPendingApproval.expiresAt` 对齐）。
    #[serde(serialize_with = "serialize_iso8601")]
    pub expires_at: DateTime<Utc>,
    /// 提交时所属的对话：批准后回**同一条对话**执行（对齐 macOS
    /// `ApprovalGate.PendingApproval.conversationID`）。不随 API 暴露。
    #[serde(skip_serializing)]
    pub conversation_id: Option<String>,
}

fn serialize_iso8601<S: serde::Serializer>(
    value: &DateTime<Utc>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&value.to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// 判定结果。
pub enum Decision {
    /// 放行（auto 模式，或 safe 模式下未命中危险、或命中项已被「总是允许」）。
    Allow,
    /// 挂起，等用户确认。
    Pending(PendingApproval),
    /// 同一幂等键已有一条审批走到了终态。重放时**绝不**新建第二条审批、
    /// 也绝不重新执行（HTTP 重试在非 pending 情况下由 CommandStore 兜底，
    /// 这里覆盖的是 pending / denied / expired 阶段的重试）。
    AlreadyResolved(ApprovalOutcome),
}

/// 用户对某条 pending 做出的决定。
#[derive(Debug, Clone)]
pub struct Resolution {
    /// "approve" | "deny" | "always_approve"
    pub action: String,
    /// approve / always_approve 时为挂起的命令正文。
    pub text: Option<String>,
    /// 用于 always_approve 时记入白名单。
    pub reason_codes: Vec<String>,
    /// 批准 / 拒绝后回写的目标对话（提交时记住的归属；缺省回落 active）。
    pub conversation_id: Option<String>,
}

/// 一条审批的**终态**记录：审批从 pending 队列消失之后，客户端还能问「它到底怎么了」。
///
/// 与 macOS `ApprovalGate.ApprovalOutcome` 一一对应。挂起的命令在批准之前
/// **没有 commandId**（真正执行时才生成），所以只凭「审批不见了」分不清
/// 批准执行 / 拒绝 / 超时；客户端早期只能拿对话转录里最新出现的 commandId 去猜，
/// 同一对话里别的设备发一条命令就会认错。这里把
/// `approvalID → 终态 + 实际 commandId` 固定下来，关联变成确定的。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalOutcome {
    pub approval_id: String,
    pub status: ApprovalOutcomeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 记录写入时刻，只用于本地淘汰，不对外暴露（与 macOS 的 `resolvedAt` 同义）。
    #[serde(skip)]
    pub resolved_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalOutcomeStatus {
    /// 已批准并已派发执行。`command_id` 此刻可能已有值，也可能还没挂上（毫秒级窗口）。
    Approved,
    Denied,
    /// 超过 TTL 没人处理，自动作废（缺席不表态 ≠ 默认放行）。
    Expired,
    /// 已批准但执行没起来（对话不存在 / 提交失败等）。`error` 说明原因。
    Failed,
}

impl ApprovalOutcomeStatus {
    /// 与 `GET /api/approvals/{id}` 响应里的 `status` 字符串一致。
    pub fn as_str(&self) -> &'static str {
        match self {
            ApprovalOutcomeStatus::Approved => "approved",
            ApprovalOutcomeStatus::Denied => "denied",
            ApprovalOutcomeStatus::Expired => "expired",
            ApprovalOutcomeStatus::Failed => "failed",
        }
    }
}

/// 一条审批此刻的**原子**快照：挂起中 / 已有终态 / 根本不存在，三者互斥。
///
/// 为什么必须是一次查询：`GET /api/approvals/{id}` 早期先查终态、再查 pending ——
/// 两次独立加锁。若另一台设备正好在这一瞬间批准/拒绝，approval 已从 pending 移出、
/// 终态也已写入，但两次读取分别发生在写入前后，就可能两边都查不到而错误返回 404。
/// 在同一个锁区间里判定三种情形，路径上不存在「既不在 pending、又没有终态」的中间态。
///
/// 与 macOS `ApprovalGate.Snapshot` 一一对应。
pub enum ApprovalSnapshot {
    Pending(PendingApproval),
    Resolved(ApprovalOutcome),
    /// 服务端不认识它（从未见过 / 记录已过期 / 进程重启过）。
    Unknown,
}

/// pending 有效期：超过后自动作废，避免"挂起没人管"的命令永久占坑。
const PENDING_TTL_SECS: i64 = 300;
/// 终态记录保留时长：客户端关掉弹窗后最多跟踪 330s，这里留足余量。
const OUTCOME_TTL_SECS: i64 = 900;
/// 终态记录上限，防止长时间运行后无限增长。
const MAX_OUTCOMES: usize = 256;

#[derive(Default)]
struct Inner {
    mode: ApprovalMode,
    always_allow_codes: HashSet<String>,
    pending: HashMap<String, PendingApproval>,
    /// 客户端幂等键（HTTP `commandId`）→ approvalID。只记录**挂起过**的命令；
    /// 放行命令由 CommandStore 按同一键去重，两侧合起来覆盖所有重试阶段。
    idempotency: HashMap<String, String>,
    /// 已出队的审批终态，按 approvalID 索引。只放内存：pending 队列本身也是内存态，
    /// 进程重启后两者一起消失，客户端拿到 404 后按「结果不可用」收敛。
    outcomes: HashMap<String, ApprovalOutcome>,
}

/// 授权网关。进程内单例（`Arc<ApprovalGate>`），HTTP 层与桌面前端共用同一份状态。
pub struct ApprovalGate {
    inner: Mutex<Inner>,
    path: PathBuf,
    /// pending TTL（秒）。生产恒为 `PENDING_TTL_SECS`；测试可注入负值快速验证过期。
    pending_ttl: i64,
}

impl ApprovalGate {
    /// 使用默认路径 `~/.brewping/approval.json` 构造。
    pub fn new() -> Self {
        Self::with_path(default_path())
    }

    /// 指定持久化路径构造（便于测试与多环境隔离）。
    pub fn with_path(path: PathBuf) -> Self {
        Self::with_ttl(path, PENDING_TTL_SECS)
    }

    /// 测试专用：注入 TTL，避免为了验证 expired 真的睡 5 分钟。
    pub fn with_ttl(path: PathBuf, pending_ttl: i64) -> Self {
        let inner = load_stored(&path);
        Self {
            inner: Mutex::new(inner),
            path,
            pending_ttl,
        }
    }

    // ─── Mode ────────────────────────────────────────────────────────────────

    pub fn mode(&self) -> ApprovalMode {
        self.inner.lock().expect("approval gate poisoned").mode
    }

    pub fn set_mode(&self, new_mode: ApprovalMode) {
        let mut inner = self.inner.lock().expect("approval gate poisoned");
        inner.mode = new_mode;
        persist(&self.path, &inner);
    }

    /// 当前「总是允许」白名单（只读快照，测试与诊断用）。
    pub fn always_allow_codes(&self) -> HashSet<String> {
        self.inner
            .lock()
            .expect("approval gate poisoned")
            .always_allow_codes
            .clone()
    }

    // ─── Check ───────────────────────────────────────────────────────────────

    pub fn check(&self, text: &str) -> Decision {
        self.check_with(text, self.mode(), None)
    }

    /// 按**指定档位**判定。
    ///
    /// 授权档位是**对话级**设置（`Conversation.approval_mode`，创建时固化），
    /// 调用方（HTTP 层）传入该对话的档位；对话未设置时回落到本网关的全局
    /// 默认值。白名单（always allow）保持全局一份 —— 它描述的是
    /// 「这台机器允许哪些危险模式」，与某个对话无关。
    ///
    /// `conversation_id` 随 pending 记住：批准后回同一条对话执行，
    /// 不会落进「当时恰好 active」的别的对话（与 macOS 行为一致）。
    pub fn check_with(
        &self,
        text: &str,
        mode: ApprovalMode,
        conversation_id: Option<&str>,
    ) -> Decision {
        self.check_with_idempotent(text, mode, conversation_id, None)
    }

    /// 与 `check_with` 同一套判定，额外接受客户端幂等键。
    ///
    /// 🚨 审批判定只允许发生一次：同一 `client_command_id` 的重放在 pending 阶段
    /// 返回同一条审批，在已裁决阶段返回终态 —— 绝不新建第二条 pending、更不执行两次。
    pub fn check_with_idempotent(
        &self,
        text: &str,
        mode: ApprovalMode,
        conversation_id: Option<&str>,
        client_key: Option<&str>,
    ) -> Decision {
        let mut inner = self.inner.lock().expect("approval gate poisoned");
        prune_expired(&mut inner, self.pending_ttl);
        let key = client_key.map(str::trim).filter(|k| !k.is_empty());
        if let (Some(key), Some(id)) = (
            key,
            key.and_then(|k| inner.idempotency.get(k).cloned()),
        ) {
            if let Some(outcome) = inner.outcomes.get(&id) {
                return Decision::AlreadyResolved(outcome.clone());
            }
            if let Some(approval) = inner.pending.get(&id) {
                return Decision::Pending(approval.clone());
            }
            inner.idempotency.remove(key);
        }
        let decision = check_locked(&mut inner, text, mode, conversation_id, self.pending_ttl);
        if let (Decision::Pending(approval), Some(key)) = (&decision, key) {
            inner.idempotency.insert(key.to_string(), approval.id.clone());
        }
        decision
    }

    // ─── Pending queue ───────────────────────────────────────────────────────

    pub fn pending_approvals(&self) -> Vec<PendingApproval> {
        let mut inner = self.inner.lock().expect("approval gate poisoned");
        prune_expired(&mut inner, self.pending_ttl);
        let mut list: Vec<PendingApproval> = inner.pending.values().cloned().collect();
        list.sort_by_key(|a| a.created_at);
        list
    }

    pub fn pending_approval(&self, id: &str) -> Option<PendingApproval> {
        self.inner
            .lock()
            .expect("approval gate poisoned")
            .pending
            .get(id)
            .cloned()
    }

    // ─── Outcome（审批终态）────────────────────────────────────────────────

    /// 这条审批现在的处境。**只加一次锁**，调用方不该再把 pending / outcome 分开查。
    ///
    /// 会顺带清理过期 pending —— 一条挂起到 TTL 之外的审批在这里被记为 `expired`，
    /// 客户端因此能收到「超时」这个明确终态，而不是干等她自己的看门狗。
    pub fn snapshot(&self, id: &str) -> ApprovalSnapshot {
        let mut inner = self.inner.lock().expect("approval gate poisoned");
        prune_expired(&mut inner, self.pending_ttl);
        if let Some(outcome) = inner.outcomes.get(id) {
            return ApprovalSnapshot::Resolved(outcome.clone());
        }
        if let Some(approval) = inner.pending.get(id) {
            return ApprovalSnapshot::Pending(approval.clone());
        }
        ApprovalSnapshot::Unknown
    }

    /// 仅取终态（不关心是否还挂着）。内部复用 `snapshot`，保证只有一条判定路径。
    pub fn outcome(&self, id: &str) -> Option<ApprovalOutcome> {
        match self.snapshot(id) {
            ApprovalSnapshot::Resolved(outcome) => Some(outcome),
            _ => None,
        }
    }

    /// 批准后命令真正派发成功：把**实际** commandId 补进终态记录。
    ///
    /// 这是「审批 → 命令」关联的唯一权威来源。客户端拿到它就直接轮询该 commandId，
    /// 不再靠「对话里最新出现的 commandId」猜（同一对话多设备并发时会认错）。
    pub fn attach_command(&self, id: &str, command_id: &str, conversation_id: Option<&str>) {
        let mut inner = self.inner.lock().expect("approval gate poisoned");
        let Some(record) = inner.outcomes.get_mut(id) else {
            return;
        };
        record.command_id = Some(command_id.to_string());
        record.resolved_at = Utc::now();
        if let Some(conv) = conversation_id {
            if !conv.is_empty() {
                record.conversation_id = Some(conv.to_string());
            }
        }
    }

    /// 批准了但执行没起来：明确记成 `failed`，别让客户端一直等到看门狗超时。
    pub fn mark_failed(&self, id: &str, error: &str) {
        let mut inner = self.inner.lock().expect("approval gate poisoned");
        if let Some(record) = inner.outcomes.get_mut(id) {
            record.status = ApprovalOutcomeStatus::Failed;
            record.error = Some(error.to_string());
            record.resolved_at = Utc::now();
        }
    }

    // ─── Decide ──────────────────────────────────────────────────────────────

    /// 用户对某条 pending 做出决定。返回 `Resolution`，由调用方决定是否执行正文。
    /// 未知 id / 已过期 / 已处理 返回 `None`。
    ///
    /// 无论走到哪个分支，都会留下一条终态记录 —— 这样「弹窗被关掉」的客户端
    /// 仍能靠 `approvalID` 查到确定的结论，而不是靠猜。
    pub fn decide(&self, id: &str, action: &str) -> Option<Resolution> {
        let mut inner = self.inner.lock().expect("approval gate poisoned");
        // 先清理过期项：TTL 之外本来就不该再被执行（早期实现的 TTL 只在列表查询时生效）。
        prune_expired(&mut inner, self.pending_ttl);
        let approval = inner.pending.remove(id)?;
        let reason_codes: Vec<String> = approval.reasons.iter().map(|r| r.code.clone()).collect();

        match action {
            "deny" => {
                record_outcome(&mut inner, &approval, ApprovalOutcomeStatus::Denied, None);
                Some(Resolution {
                    action: "deny".to_string(),
                    text: None,
                    reason_codes,
                    conversation_id: approval.conversation_id.clone(),
                })
            }
            "approve" => {
                record_outcome(&mut inner, &approval, ApprovalOutcomeStatus::Approved, None);
                Some(Resolution {
                    action: "approve".to_string(),
                    text: Some(approval.text),
                    reason_codes,
                    conversation_id: approval.conversation_id.clone(),
                })
            }
            "always_approve" => {
                // 只白名单化"已知的" danger code，拒绝未知 code 注入持久化。
                let known = danger_pattern::known_codes();
                for code in &reason_codes {
                    if known.contains(code) {
                        inner.always_allow_codes.insert(code.clone());
                    }
                }
                persist(&self.path, &inner);
                record_outcome(&mut inner, &approval, ApprovalOutcomeStatus::Approved, None);
                Some(Resolution {
                    action: "always_approve".to_string(),
                    text: Some(approval.text),
                    reason_codes,
                    conversation_id: approval.conversation_id,
                })
            }
            // 与 macOS 一致：未知 action 也会消费掉这条 pending，并返回 None。
            // 但它没有产生任何执行 —— 记成 failed，客户端才不会误以为"批准了"。
            _ => {
                record_outcome(
                    &mut inner,
                    &approval,
                    ApprovalOutcomeStatus::Failed,
                    Some(format!("unknown action: {action}")),
                );
                None
            }
        }
    }
}

impl Default for ApprovalGate {
    fn default() -> Self {
        Self::new()
    }
}

// ─── Internals ───────────────────────────────────────────────────────────────

/// 单次加锁内的判定本体。`check_with` 与 `check_with_idempotent` 共用，
/// 避免「HTTP 先 check 一次、submit 再 check 一次」的双判定漂移。
fn check_locked(
    inner: &mut Inner,
    text: &str,
    mode: ApprovalMode,
    conversation_id: Option<&str>,
    pending_ttl: i64,
) -> Decision {
    match mode {
        ApprovalMode::Auto => Decision::Allow,
        ApprovalMode::AskAll => Decision::Pending(make_pending(
            inner,
            text,
            vec![DangerHit {
                code: "ask_all".to_string(),
                detail: String::new(),
            }],
            conversation_id,
            pending_ttl,
        )),
        ApprovalMode::Safe => {
            let hits: Vec<DangerHit> = danger_pattern::detect(text)
                .into_iter()
                .filter(|hit| !inner.always_allow_codes.contains(&hit.code))
                .collect();
            if hits.is_empty() {
                Decision::Allow
            } else {
                Decision::Pending(make_pending(inner, text, hits, conversation_id, pending_ttl))
            }
        }
    }
}

fn make_pending(
    inner: &mut Inner,
    text: &str,
    reasons: Vec<DangerHit>,
    conversation_id: Option<&str>,
    pending_ttl: i64,
) -> PendingApproval {
    let now = Utc::now();
    let approval = PendingApproval {
        id: format!("apv_{}", Uuid::new_v4().simple()),
        text: text.to_string(),
        reasons,
        created_at: now,
        expires_at: now + Duration::seconds(pending_ttl),
        conversation_id: conversation_id.map(|c| c.to_string()),
    };
    inner.pending.insert(approval.id.clone(), approval.clone());
    approval
}

fn prune_expired(inner: &mut Inner, pending_ttl: i64) {
    let now = Utc::now();
    // 1) 过期 pending → 记为 expired（这一步让超时对客户端可见）
    let cutoff = now - Duration::seconds(pending_ttl);
    let expired: Vec<String> = inner
        .pending
        .iter()
        .filter(|(_, a)| a.created_at <= cutoff)
        .map(|(id, _)| id.clone())
        .collect();
    for id in expired {
        if let Some(approval) = inner.pending.remove(&id) {
            inner.outcomes.insert(
                id.clone(),
                ApprovalOutcome {
                    approval_id: id,
                    status: ApprovalOutcomeStatus::Expired,
                    command_id: None,
                    conversation_id: approval.conversation_id,
                    error: None,
                    resolved_at: now,
                },
            );
        }
    }
    // 幂等索引只保留仍可查询到的审批（pending 或终态）；终态被淘汰后重放视为新请求。
    inner
        .idempotency
        .retain(|_, id| inner.pending.contains_key(id) || inner.outcomes.contains_key(id));
    // 2) 终态记录按时间淘汰，并按条数封顶，避免长时间运行后无限增长
    let outcome_cutoff = now - Duration::seconds(OUTCOME_TTL_SECS);
    inner.outcomes.retain(|_, r| r.resolved_at > outcome_cutoff);
    if inner.outcomes.len() > MAX_OUTCOMES {
        let mut by_age: Vec<(DateTime<Utc>, String)> = inner
            .outcomes
            .iter()
            .map(|(id, r)| (r.resolved_at, id.clone()))
            .collect();
        by_age.sort_by(|a, b| a.0.cmp(&b.0));
        let excess = inner.outcomes.len() - MAX_OUTCOMES;
        for (_, id) in by_age.into_iter().take(excess) {
            inner.outcomes.remove(&id);
        }
    }
}

fn record_outcome(
    inner: &mut Inner,
    approval: &PendingApproval,
    status: ApprovalOutcomeStatus,
    error: Option<String>,
) {
    inner.outcomes.insert(
        approval.id.clone(),
        ApprovalOutcome {
            approval_id: approval.id.clone(),
            status,
            command_id: None,
            conversation_id: approval.conversation_id.clone(),
            error,
            resolved_at: Utc::now(),
        },
    );
}

// ─── Persistence ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stored {
    mode: ApprovalMode,
    #[serde(rename = "alwaysAllowCodes")]
    always_allow_codes: HashSet<String>,
}

/// 默认落盘位置：`~/.brewping/approval.json`（与 device.json / pairing.json 同目录）。
fn default_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".brewping")
        .join("approval.json")
}

fn load_stored(path: &PathBuf) -> Inner {
    let mut inner = Inner::default();
    let Ok(data) = std::fs::read_to_string(path) else {
        return inner;
    };
    let Ok(stored) = serde_json::from_str::<Stored>(&data) else {
        return inner;
    };
    // 白名单只保留仍然存在的已知 code，防止规则表变更后残留失效项。
    let known = danger_pattern::known_codes();
    inner.mode = stored.mode;
    inner.always_allow_codes = stored
        .always_allow_codes
        .into_iter()
        .filter(|code| known.contains(code))
        .collect();
    inner
}

fn persist(path: &PathBuf, inner: &Inner) {
    let stored = Stored {
        mode: inner.mode,
        always_allow_codes: inner.always_allow_codes.clone(),
    };
    let Ok(data) = serde_json::to_string_pretty(&stored) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(path, data).is_err() {
        return;
    }
    restrict_permissions(path);
}

/// 只有当前用户可读：approval.json 描述了这台机器的放行策略。
#[cfg(unix)]
fn restrict_permissions(path: &PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

/// Windows 上没有 POSIX 权限位，文件默认落在用户 profile 下（仅当前用户可访问）。
#[cfg(not(unix))]
fn restrict_permissions(_path: &PathBuf) {}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个用例用独立临时文件，避免相互污染真实 `~/.brewping`。
    fn temp_path(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("brewping-approval-test-{}-{}.json", tag, Uuid::new_v4().simple()));
        path
    }

    fn gate(tag: &str) -> (ApprovalGate, PathBuf) {
        let path = temp_path(tag);
        (ApprovalGate::with_path(path.clone()), path)
    }

    // TC-AG-01  默认模式必须是 safe（默认谨慎）
    #[test]
    fn defaults_to_safe_mode() {
        let (g, path) = gate("default");
        assert_eq!(g.mode(), ApprovalMode::Safe);
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-02  safe 模式下危险命令挂起，普通命令放行
    #[test]
    fn safe_mode_pends_only_dangerous_commands() {
        let (g, path) = gate("safe");
        assert!(matches!(g.check("帮我看看 README"), Decision::Allow));
        match g.check("rm -rf /") {
            Decision::Pending(a) => {
                assert!(a.id.starts_with("apv_"));
                assert_eq!(a.text, "rm -rf /");
                assert!(a.reasons.iter().any(|r| r.code == "rm_root"));
            }
            Decision::Allow => panic!("危险命令必须挂起"),
            Decision::AlreadyResolved(_) => panic!("不应返回终态"),
        }
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-03  askAll 模式下任何命令都挂起，reason code 为 ask_all
    #[test]
    fn ask_all_mode_pends_everything() {
        let (g, path) = gate("askall");
        g.set_mode(ApprovalMode::AskAll);
        match g.check("ls -la") {
            Decision::Pending(a) => {
                assert_eq!(a.reasons.len(), 1);
                assert_eq!(a.reasons[0].code, "ask_all");
            }
            Decision::Allow => panic!("askAll 模式下必须挂起"),
            Decision::AlreadyResolved(_) => panic!("不应返回终态"),
        }
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-04  auto 模式下一律放行，包括危险命令
    #[test]
    fn auto_mode_allows_everything() {
        let (g, path) = gate("auto");
        g.set_mode(ApprovalMode::Auto);
        assert!(matches!(g.check("rm -rf /"), Decision::Allow));
        assert!(g.pending_approvals().is_empty());
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-05  approve 会返回正文并清空 pending
    #[test]
    fn approve_returns_text_and_clears_pending() {
        let (g, path) = gate("approve");
        let id = match g.check("sudo reboot") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        assert_eq!(g.pending_approvals().len(), 1);

        let r = g.decide(&id, "approve").expect("approve 应成功");
        assert_eq!(r.action, "approve");
        assert_eq!(r.text.as_deref(), Some("sudo reboot"));
        assert!(g.pending_approvals().is_empty(), "处理后 pending 必须清空");
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-06  deny 不返回正文
    #[test]
    fn deny_returns_no_text() {
        let (g, path) = gate("deny");
        let id = match g.check("git reset --hard HEAD~3") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        let r = g.decide(&id, "deny").expect("deny 应成功");
        assert_eq!(r.action, "deny");
        assert!(r.text.is_none());
        assert_eq!(r.reason_codes, vec!["git_reset_hard".to_string()]);
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-07  always_approve 写入白名单并持久化，同一 code 不再挂起
    #[test]
    fn always_approve_persists_whitelist() {
        let (g, path) = gate("always");
        let id = match g.check("sudo apt update") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        let r = g.decide(&id, "always_approve").expect("always_approve 应成功");
        assert_eq!(r.action, "always_approve");
        assert!(g.always_allow_codes().contains("sudo"));

        // 重新加载同一个文件，白名单必须还在
        let reloaded = ApprovalGate::with_path(path.clone());
        assert!(reloaded.always_allow_codes().contains("sudo"));
        assert!(
            matches!(reloaded.check("sudo apt update"), Decision::Allow),
            "白名单内的 code 不应再挂起"
        );
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-08  ask_all 不是已知 code，绝不允许被写入白名单
    #[test]
    fn always_approve_rejects_unknown_code() {
        let (g, path) = gate("unknown");
        g.set_mode(ApprovalMode::AskAll);
        let id = match g.check("hello") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        g.decide(&id, "always_approve").expect("应返回 resolution");
        assert!(
            !g.always_allow_codes().contains("ask_all"),
            "ask_all 不是已知 danger code，不得进入白名单"
        );
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-09  边界：未知 id / 旧的 id 返回 None
    #[test]
    fn decide_unknown_id_returns_none() {
        let (g, path) = gate("unknownid");
        assert!(g.decide("apv_does_not_exist", "approve").is_none());
        // 同一条 pending 只能被消费一次
        let id = match g.check("chmod 777 /") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        assert!(g.decide(&id, "approve").is_some());
        assert!(g.decide(&id, "approve").is_none(), "重复处理应返回 None");
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-10  边界：未知 action 消费 pending 且不返回 resolution（对齐 macOS）
    #[test]
    fn decide_unknown_action_consumes_pending() {
        let (g, path) = gate("unknownaction");
        let id = match g.check("dd if=/dev/zero of=/dev/sda") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        assert!(g.decide(&id, "banana").is_none());
        assert!(g.pending_approvals().is_empty());
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-11  模式持久化：切换后重新加载仍是新模式
    #[test]
    fn mode_is_persisted() {
        let (g, path) = gate("modepersist");
        g.set_mode(ApprovalMode::AskAll);
        let reloaded = ApprovalGate::with_path(path.clone());
        assert_eq!(reloaded.mode(), ApprovalMode::AskAll);
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-12  契约：mode 的字符串形式必须与 iOS 端一致
    #[test]
    fn mode_raw_values_match_ios_contract() {
        assert_eq!(ApprovalMode::Safe.as_str(), "safe");
        assert_eq!(ApprovalMode::AskAll.as_str(), "askAll");
        assert_eq!(ApprovalMode::Auto.as_str(), "auto");
        assert_eq!(ApprovalMode::parse("askAll"), Some(ApprovalMode::AskAll));
        assert_eq!(ApprovalMode::parse("bogus"), None);

        let json = serde_json::to_value(ApprovalMode::AskAll).unwrap();
        assert_eq!(json, serde_json::json!("askAll"));
    }

    // TC-AG-13  契约：pending 序列化字段名与 iOS 解码结构一致
    #[test]
    fn pending_serializes_with_expected_keys() {
        let (g, path) = gate("serialize");
        let approval = match g.check("DROP TABLE users;") {
            Decision::Pending(a) => a,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        let v = serde_json::to_value(&approval).unwrap();
        assert!(v["id"].is_string());
        assert_eq!(v["text"], "DROP TABLE users;");
        assert!(v["createdAt"].is_string());
        assert_eq!(v["reasons"][0]["code"], "drop_table");
        assert_eq!(v["reasons"][0]["detail"], "DROP TABLE");
        assert!(v.get("created_at").is_none(), "不应输出 snake_case 键名");
        // createdAt 必须是秒级 UTC ISO8601，形如 2026-09-11T12:00:00Z
        let created = v["createdAt"].as_str().unwrap();
        assert!(created.ends_with('Z'), "createdAt 应以 Z 结尾: {created}");
        assert!(chrono::DateTime::parse_from_rfc3339(created).is_ok());
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-14  过期 pending 在列表查询时被清理（缺席不表态 ≠ 默认放行）
    #[test]
    fn expired_pending_is_pruned() {
        let (g, path) = gate("prune");
        let id = match g.check("rm -rf /tmp/x") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        // 直接构造一条已过期的 pending，模拟"挂起半天没人管"
        {
            let mut inner = g.inner.lock().unwrap();
            if let Some(a) = inner.pending.get_mut(&id) {
                a.created_at = Utc::now() - Duration::seconds(PENDING_TTL_SECS + 60);
            }
        }
        assert!(g.pending_approvals().is_empty(), "过期 pending 应被清理");
        assert!(g.decide(&id, "approve").is_none(), "过期 pending 不得被执行");
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-15  对话级档位：check_with 用「传入的」档位判定，与网关全局档位解耦
    #[test]
    fn check_with_uses_the_passed_mode() {
        let (g, path) = gate("checkwith");
        // 网关全局是 safe（默认），但对话 A 固化了 auto → 危险命令放行
        assert!(matches!(
            g.check_with("rm -rf /", ApprovalMode::Auto, Some("conv_a")),
            Decision::Allow
        ));
        // 对话 B 固化了 askAll → 连普通命令也挂起
        assert!(matches!(
            g.check_with("ls -la", ApprovalMode::AskAll, Some("conv_b")),
            Decision::Pending(_)
        ));
        // 显式传档位不得改动网关自身的全局档位
        assert_eq!(g.mode(), ApprovalMode::Safe);
        // 全局档位被改后，显式入参依然是唯一依据
        g.set_mode(ApprovalMode::Auto);
        assert!(matches!(
            g.check_with("rm -rf /", ApprovalMode::Safe, Some("conv_b")),
            Decision::Pending(_)
        ));
        // 无参 check 仍走全局档位（旧行为不变）
        assert!(matches!(g.check("rm -rf /"), Decision::Allow));
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-16  pending 记住提交时所属对话：批准 / 拒绝后回同一条对话执行，
    //           不会落进「当时恰好 active」的别的对话（对齐 macOS 行为）
    #[test]
    fn pending_remembers_conversation_id() {
        let (g, path) = gate("convscope");
        let id = match g.check_with("rm -rf /tmp/x", ApprovalMode::Safe, Some("conv_42")) {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        // approve → Resolution 带上提交时的对话，执行回 conv_42
        let resolution = g.decide(&id, "approve").expect("approve 应有决议");
        assert_eq!(resolution.action, "approve");
        assert_eq!(resolution.conversation_id.as_deref(), Some("conv_42"));
        // deny 同样带回归属（转录留痕要写进同一条对话）
        let id2 = match g.check_with("DROP TABLE users;", ApprovalMode::Safe, Some("conv_43")) {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        let resolution2 = g.decide(&id2, "deny").expect("deny 应有决议");
        assert_eq!(resolution2.action, "deny");
        assert_eq!(resolution2.conversation_id.as_deref(), Some("conv_43"));
        // 缺省（桌面 Tauri 路径 / 旧调用方）→ None，HTTP 层回落 active 对话
        let id3 = match g.check_with("rm -rf /tmp/y", ApprovalMode::Safe, None) {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        let resolution3 = g.decide(&id3, "approve").expect("approve 应有决议");
        assert!(resolution3.conversation_id.is_none());
        let _ = std::fs::remove_file(path);
    }

    // ─── 审批终态记录（approvalID → 实际 commandId）──────────────────────────

    // TC-AG-17  批准后立刻有终态（approved），attach 之后才带 commandId
    #[test]
    fn approve_records_outcome_and_attach_binds_command_id() {
        let (g, path) = gate("outcome-approve");
        let id = match g.check_with("rm -rf /tmp/x", ApprovalMode::Safe, Some("conv_7")) {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        assert!(g.outcome(&id).is_none(), "还挂着的时候没有终态");

        g.decide(&id, "approve").expect("approve 应有决议");
        let outcome = g.outcome(&id).expect("批准后必须有终态");
        assert_eq!(outcome.status, ApprovalOutcomeStatus::Approved);
        assert!(
            outcome.command_id.is_none(),
            "commandId 要等执行真正起来才挂上"
        );
        assert_eq!(outcome.conversation_id.as_deref(), Some("conv_7"));

        g.attach_command(&id, "cmd_42", Some("conv_7"));
        let outcome = g.outcome(&id).expect("attach 后终态仍在");
        assert_eq!(outcome.command_id.as_deref(), Some("cmd_42"));
        assert_eq!(outcome.conversation_id.as_deref(), Some("conv_7"));
        let _ = std::fs::remove_file(path);
    }

    // P1.1.1-B  snapshot 必须能表达「已批准但 commandId 还没关联」的中间态，
    //            并在 attach 后返回同一 approvalId 与真实 commandId。
    #[test]
    fn snapshot_reports_approved_without_then_with_command_id() {
        let (g, path) = gate("outcome-approve-window");
        let id = match g.check("rm -rf /tmp/x") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        g.decide(&id, "approve").expect("approve 应有决议");

        match g.snapshot(&id) {
            ApprovalSnapshot::Resolved(outcome) => {
                assert_eq!(outcome.status, ApprovalOutcomeStatus::Approved);
                assert!(outcome.command_id.is_none(), "关联前 snapshot 必须是 approved + null");
            }
            _ => panic!("批准后 snapshot 必须返回终态"),
        }

        g.attach_command(&id, "cmd_window", Some("conv_7"));
        match g.snapshot(&id) {
            ApprovalSnapshot::Resolved(outcome) => {
                assert_eq!(outcome.approval_id, id);
                assert_eq!(outcome.status, ApprovalOutcomeStatus::Approved);
                assert_eq!(outcome.command_id.as_deref(), Some("cmd_window"));
            }
            _ => panic!("attach 后 snapshot 必须仍返回同一审批"),
        }
        let _ = std::fs::remove_file(path);
    }

    // P1.1.1-B  拒绝是粘性终态：同一 approvalId 不能再被批准。
    #[test]
    fn denied_approval_cannot_be_approved_again() {
        let (g, path) = gate("outcome-deny-sticky");
        let id = match g.check("git reset --hard HEAD~2") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        g.decide(&id, "deny").expect("deny 应有决议");
        assert!(g.decide(&id, "approve").is_none(), "已拒绝的审批不能再批准");
        let outcome = g.outcome(&id).expect("拒绝终态必须保留");
        assert_eq!(outcome.status, ApprovalOutcomeStatus::Denied);
        assert!(outcome.command_id.is_none());
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-18  拒绝 → denied，且绝不带 commandId
    #[test]
    fn deny_records_denied_outcome() {
        let (g, path) = gate("outcome-deny");
        let id = match g.check("git reset --hard HEAD~2") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        g.decide(&id, "deny").expect("deny 应有决议");
        let outcome = g.outcome(&id).expect("拒绝也必须有终态");
        assert_eq!(outcome.status, ApprovalOutcomeStatus::Denied);
        assert!(outcome.command_id.is_none());
        assert!(g.pending_approval(&id).is_none());
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-19  超时 → expired，且过期后不能再被批准（TTL 真正生效）
    #[test]
    fn expired_approval_records_expired_and_cannot_be_approved() {
        let (g, path) = gate("outcome-expired");
        let id = match g.check("chmod 777 /etc/passwd") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        {
            let mut inner = g.inner.lock().unwrap();
            if let Some(a) = inner.pending.get_mut(&id) {
                a.created_at = Utc::now() - Duration::seconds(PENDING_TTL_SECS + 60);
            }
        }
        // 查询（或 decide）都会先清理过期项，并留下 expired 终态
        assert!(g.decide(&id, "approve").is_none(), "过期审批不得被执行");
        let outcome = g.outcome(&id).expect("超时也要有终态");
        assert_eq!(outcome.status, ApprovalOutcomeStatus::Expired);
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-20  未知 action 消费 pending，但记为 failed（不能显示成"批准了"）
    #[test]
    fn unknown_action_records_failed_outcome() {
        let (g, path) = gate("outcome-unknown-action");
        let id = match g.check("sudo reboot") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        assert!(g.decide(&id, "banana").is_none());
        let outcome = g.outcome(&id).expect("未知 action 也要有终态");
        assert_eq!(outcome.status, ApprovalOutcomeStatus::Failed);
        assert!(outcome
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("banana"));
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-21  批准了但执行失败 → failed（客户端不必干等到看门狗超时）
    #[test]
    fn mark_failed_overrides_approved_outcome() {
        let (g, path) = gate("outcome-failed");
        let id = match g.check("rm -rf /tmp/x") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        g.decide(&id, "approve").expect("approve 应有决议");
        g.mark_failed(&id, "conversation not found");
        let outcome = g.outcome(&id).unwrap();
        assert_eq!(outcome.status, ApprovalOutcomeStatus::Failed);
        assert_eq!(outcome.error.as_deref(), Some("conversation not found"));
        assert!(outcome.command_id.is_none());
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-22  多条审批各自独立：同一对话里别的命令不得把结果串过来
    #[test]
    fn concurrent_approvals_keep_independent_outcomes() {
        let (g, path) = gate("outcome-concurrent");
        let mine = match g.check_with("rm -rf /tmp/a", ApprovalMode::Safe, Some("conv_shared")) {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        let theirs = match g.check_with("rm -rf /tmp/b", ApprovalMode::Safe, Some("conv_shared")) {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        let third = match g.check_with("sudo reboot", ApprovalMode::Safe, None) {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        assert_ne!(mine, theirs);

        g.decide(&theirs, "approve").expect("approve 应有决议");
        g.attach_command(&theirs, "cmd_theirs", Some("conv_shared"));
        g.decide(&mine, "deny").expect("deny 应有决议");
        g.decide(&third, "approve").expect("approve 应有决议");
        g.attach_command(&third, "cmd_third", None);

        assert_eq!(
            g.outcome(&theirs).unwrap().command_id.as_deref(),
            Some("cmd_theirs")
        );
        assert_eq!(g.outcome(&mine).unwrap().status, ApprovalOutcomeStatus::Denied);
        assert!(g.outcome(&mine).unwrap().command_id.is_none());
        assert_eq!(
            g.outcome(&third).unwrap().command_id.as_deref(),
            Some("cmd_third")
        );
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-23  为不存在的审批 attach 不得凭空造记录
    #[test]
    fn attach_unknown_approval_is_noop() {
        let (g, path) = gate("outcome-unknown-id");
        g.attach_command("apv_does_not_exist", "cmd_x", None);
        assert!(g.outcome("apv_does_not_exist").is_none());
        let _ = std::fs::remove_file(path);
    }

    // ─── 原子快照（GET /api/approvals/{id} 的唯一数据来源）──────────────────

    // TC-AG-24  一次查询即可区分 pending / resolved / unknown
    #[test]
    fn snapshot_reports_pending_resolved_and_unknown() {
        let (g, path) = gate("snapshot-states");
        let id = match g.check("rm -rf /tmp/x") {
            Decision::Pending(a) => a.id,
            Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
        };
        match g.snapshot(&id) {
            ApprovalSnapshot::Pending(a) => assert_eq!(a.id, id),
            _ => panic!("挂在队列里应报 Pending"),
        }
        match g.snapshot("apv_ghost") {
            ApprovalSnapshot::Unknown => {}
            _ => panic!("不存在的审批必须是 Unknown"),
        }

        g.decide(&id, "approve").expect("approve 应有决议");
        g.attach_command(&id, "cmd_1", Some("conv_1"));
        match g.snapshot(&id) {
            ApprovalSnapshot::Resolved(o) => {
                assert_eq!(o.status, ApprovalOutcomeStatus::Approved);
                assert_eq!(o.command_id.as_deref(), Some("cmd_1"));
                assert_eq!(o.conversation_id.as_deref(), Some("conv_1"));
            }
            _ => panic!("批准后应报 Resolved"),
        }
        let _ = std::fs::remove_file(path);
    }

    // TC-AG-25  竞态：另一台设备在不停查询的同时批准 —— 快照绝不出现 Unknown
    //
    // 断言的是**不变量**而非概率：只要审批创建过，任何时刻的快照都只能是
    // Pending 或 Resolved。Unknown 意味着外部观察到了「已从 pending 移出、
    // 终态又还没被看见」的中间态 —— 旧实现（两次独立加锁）正是这样返回 404 的。
    #[test]
    fn concurrent_decision_never_exposes_unknown_state() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        for round in 0..20usize {
            let (g, path) = gate("snapshot-race");
            let gate = Arc::new(g);
            let id = match gate.check("rm -rf /tmp/x") {
                Decision::Pending(a) => a.id,
                Decision::Allow => panic!("应挂起"),
            Decision::AlreadyResolved(_) => panic!("check/check_with 不应返回终态"),
            };
            let saw_unknown = Arc::new(AtomicBool::new(false));
            let mut handles = Vec::new();

            for _ in 0..4 {
                let gate = Arc::clone(&gate);
                let flag = Arc::clone(&saw_unknown);
                let id = id.clone();
                handles.push(std::thread::spawn(move || {
                    for _ in 0..100 {
                        if let ApprovalSnapshot::Unknown = gate.snapshot(&id) {
                            flag.store(true, Ordering::SeqCst);
                        }
                    }
                }));
            }
            {
                let gate = Arc::clone(&gate);
                let id = id.clone();
                handles.push(std::thread::spawn(move || {
                    let _ = gate.decide(&id, "approve");
                    gate.attach_command(&id, &format!("cmd_race{round}"), Some("conv_race"));
                }));
            }
            for handle in handles {
                handle.join().expect("线程不应 panic");
            }

            assert!(
                !saw_unknown.load(Ordering::SeqCst),
                "审批状态切换期间不得出现 Unknown（端点会回 404）"
            );
            let expected = format!("cmd_race{round}");
            match gate.snapshot(&id) {
                ApprovalSnapshot::Resolved(o) => {
                    assert_eq!(o.command_id.as_deref(), Some(expected.as_str()));
                }
                _ => panic!("竞态结束后必须能读到终态"),
            }
            let _ = std::fs::remove_file(path);
        }
    }

    // TC-AG-26  状态词表必须与 macOS `ApprovalOutcome.Status.rawValue` 一致（两端客户端共用）
    #[test]
    fn outcome_status_strings_match_macos_contract() {
        assert_eq!(ApprovalOutcomeStatus::Approved.as_str(), "approved");
        assert_eq!(ApprovalOutcomeStatus::Denied.as_str(), "denied");
        assert_eq!(ApprovalOutcomeStatus::Expired.as_str(), "expired");
        assert_eq!(ApprovalOutcomeStatus::Failed.as_str(), "failed");
    }
}
