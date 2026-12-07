// 审批卡片的纯状态机（P1.1）。
//
// 🚨 这里只做状态收敛，不判断命令是否安全、不启动 Agent。安全判定完全在 Rust 门卫。
// 纯函数 + 注入的异步裁决函数，让测试用 Deferred 控制竞态，不用 sleep。

import type {
  ApprovalDecisionDTO,
  ApprovalStatus,
  DangerReason,
  PendingSubmitOutcome,
} from "../api/types";

export type ApprovalCardStatus = "awaitingApproval" | ApprovalStatus;

export interface ApprovalCard {
  approvalId: string;
  conversationId: string | null;
  text: string;
  reasons: DangerReason[];
  expiresAt: string;
  status: ApprovalCardStatus;
  /** 只有 `approve` 返回真实 commandId 后才有值。pending 阶段必须是 null。 */
  commandId: string | null;
  error: string | null;
  /** 裁决请求在途：重复点击直接忽略。 */
  deciding: boolean;
}

export function cardFromSubmit(dto: PendingSubmitOutcome): ApprovalCard {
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
  };
}

export function isAwaiting(card: ApprovalCard): boolean {
  return card.status === "awaitingApproval" || card.status === "pending";
}

export function isTerminal(card: ApprovalCard): boolean {
  return card.status === "approved" || card.status === "denied"
    || card.status === "expired" || card.status === "failed";
}

/** 只有 approved + 真实 commandId 才允许进入普通命令轮询。 */
export function canEnterRunning(card: ApprovalCard): boolean {
  return card.status === "approved" && !!card.commandId;
}

/// 应用一次裁决 / 轮询快照。终态是粘性的：迟到、重复的响应不会改写结果，
/// 也不会把已 denied / expired 的卡片改回 approved。
export function applyDecision(
  card: ApprovalCard,
  decision: ApprovalDecisionDTO,
): ApprovalCard {
  if (card.approvalId !== decision.approvalId) return card;
  if (isTerminal(card)) return card;
  if (decision.status === "pending") {
    return { ...card, status: "awaitingApproval", deciding: false };
  }
  return {
    ...card,
    status: decision.status,
    commandId: decision.commandId ?? null,
    conversationId: decision.conversationId ?? card.conversationId,
    error: decision.error ?? null,
    deciding: false,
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
