// 审批卡片的纯状态机（P1.1）。
//
// 🚨 这里只做状态收敛，不判断命令是否安全、不启动 Agent。安全判定完全在 Rust 门卫。
// 纯函数 + 注入的异步裁决函数，让测试用 Deferred 控制竞态，不用 sleep。

import type {
  ApprovalDecisionDTO,
  ApprovalStatus,
  DangerReason,
  PendingApprovalDTO,
  PendingSubmitOutcome,
} from "../api/types";

/// 卡片状态。注意 `approvedAwaitingCommand` 是**中间态**：
/// 审批已批准，但 Rust 还没把真实 commandId 关联进来（`attach_command` 之前）。
/// 它既不是可再次裁决的状态，也不是可以删除的终态。
export type ApprovalCardStatus =
  | "awaitingApproval"
  | "pending"
  | "approvedAwaitingCommand"
  | ApprovalStatus;

export interface ApprovalCard {
  approvalId: string;
  conversationId: string | null;
  text: string;
  reasons: DangerReason[];
  expiresAt: string;
  status: ApprovalCardStatus;
  /** 只有 `approved` 且后端已关联真实 commandId 时才有值。 */
  commandId: string | null;
  error: string | null;
  /** 裁决请求在途：重复点击直接忽略。 */
  deciding: boolean;
  /** 进入 approvedAwaitingCommand 的时刻，用于诊断关联耗时；其它状态为 null。 */
  approvedAtMs: number | null;
}

function cardFromPending(dto: PendingApprovalDTO): ApprovalCard {
  return {
    approvalId: dto.approvalId,
    conversationId: dto.conversationId,
    text: dto.text,
    reasons: dto.reasons,
    expiresAt: dto.expiresAt,
    status: "awaitingApproval",
    commandId: null,
    error: null,
    deciding: false,
    approvedAtMs: null,
  };
}

export function cardFromSubmit(dto: PendingSubmitOutcome): ApprovalCard {
  return cardFromPending(dto);
}

export function isAwaiting(card: ApprovalCard): boolean {
  return card.status === "awaitingApproval" || card.status === "pending";
}

/// 已批准但还在等 commandId。必须继续轮询，不能删除，也不能再次显示审批按钮。
export function isApprovedAwaitingCommand(card: ApprovalCard): boolean {
  return card.status === "approvedAwaitingCommand";
}

/// 已批准（含中间态）：任何迟到的 pending 快照都不得把它回退。
export function isApproved(card: ApprovalCard): boolean {
  return card.status === "approved" || isApprovedAwaitingCommand(card);
}

/// 需要继续向后端查快照的卡片：等待裁决，或已批准但还没拿到 commandId。
export function needsStatusPolling(card: ApprovalCard): boolean {
  return isAwaiting(card) || isApprovedAwaitingCommand(card);
}

/// 真正终态：只有 approved **且已关联 commandId** 才算完成。
export function isTerminal(card: ApprovalCard): boolean {
  return (card.status === "approved" && !!card.commandId)
    || isStickyFailure(card);
}

/// 不可恢复的失败终态：留痕后即可从卡片列表移除（对话转录已有说明）。
export function isStickyFailure(card: ApprovalCard): boolean {
  return card.status === "denied" || card.status === "expired" || card.status === "failed";
}

/** 只有 approved + 真实 commandId 才允许进入普通命令轮询。 */
export function canEnterRunning(card: ApprovalCard): boolean {
  return card.status === "approved" && !!card.commandId;
}

/// 后端待审批列表 → 卡片，按 `approvalId` 合并去重。
///
/// - 只**新增**后端有、本地没有的 pending；本地已有卡片的状态一律不覆盖
///   （deciding / 已批准中间态 / 终态都不能被一次列表刷新改写）。
/// - 后端列表为空不代表本地卡片应被删除：已批准中间态本来就不在 pending 队列，
///   终态由 `approval_status` 快照决定。
export function mergePending(
  cards: ApprovalCard[],
  pending: PendingApprovalDTO[],
): ApprovalCard[] {
  const seen = new Set(cards.map((card) => card.approvalId));
  const added: ApprovalCard[] = [];
  for (const dto of pending) {
    if (seen.has(dto.approvalId)) continue;
    seen.add(dto.approvalId);
    added.push(cardFromPending(dto));
  }
  return added.length === 0 ? cards : [...cards, ...added];
}

/// 应用一次裁决 / 轮询快照。规则：
/// - denied / expired / failed / approved(有 commandId) 是粘性终态，迟到快照不改写；
/// - approved 但 commandId 为空 → 进入中间态，继续轮询；
/// - pending 快照不得把已批准（含中间态）回退成 awaiting，也不得清掉在途标记。
export function applyDecision(
  card: ApprovalCard,
  decision: ApprovalDecisionDTO,
): ApprovalCard {
  if (card.approvalId !== decision.approvalId) return card;
  if (isTerminal(card)) return card;

  if (decision.status === "pending") {
    if (isApproved(card)) return card;
    // 在途裁决不因一次刷新被解除（否则按钮会在请求未返回时重新可点）。
    if (card.status === "awaitingApproval" && !card.deciding) return card;
    return { ...card, status: "awaitingApproval" };
  }

  if (decision.status === "approved") {
    if (decision.commandId) {
      return {
        ...card,
        status: "approved",
        commandId: decision.commandId,
        conversationId: decision.conversationId ?? card.conversationId,
        error: decision.error ?? null,
        deciding: false,
        approvedAtMs: card.approvedAtMs ?? Date.now(),
      };
    }
    return {
      ...card,
      status: "approvedAwaitingCommand",
      commandId: null,
      conversationId: decision.conversationId ?? card.conversationId,
      error: decision.error ?? null,
      deciding: false,
      approvedAtMs: card.approvedAtMs ?? Date.now(),
    };
  }

  return {
    ...card,
    status: decision.status,
    commandId: decision.commandId ?? null,
    conversationId: decision.conversationId ?? card.conversationId,
    error: decision.error ?? null,
    deciding: false,
    approvedAtMs: null,
  };
}

export type ApprovalAction = "approve" | "always_approve" | "deny";

/// 发出裁决前先写 UI：卡片进入在途态，重复点击立刻被 `decideCard` 拒绝。
export function markDeciding(card: ApprovalCard, deciding: boolean): ApprovalCard {
  if (!isAwaiting(card)) return card;
  return { ...card, deciding };
}

/// 唯一裁决入口：在途或已终态时不重复调用后端，避免重复执行。
export async function decideCard(
  card: ApprovalCard,
  action: ApprovalAction,
  decide: (id: string, action: ApprovalAction) => Promise<ApprovalDecisionDTO>,
): Promise<ApprovalCard> {
  if (card.deciding || !isAwaiting(card)) return card;
  const inFlight: ApprovalCard = { ...card, deciding: true };
  try {
    const decision = await decide(card.approvalId, action);
    return applyDecision(inFlight, decision);
  } catch (error) {
    return { ...inFlight, deciding: false, error: String(error) };
  }
}

/// 用快照收敛跨客户端裁决（iPhone / Watch 已处理时桌面卡片自动关闭）。
export function applySnapshot(
  cards: ApprovalCard[],
  decision: ApprovalDecisionDTO | null,
): ApprovalCard[] {
  if (!decision) return cards;
  return cards.map((card) => applyDecision(card, decision));
}
