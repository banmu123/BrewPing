'use strict';
// 运行：node --experimental-strip-types --test src/approval/state.test.ts
//
// 用 Deferred 控制异步裁决，不靠 sleep 制造竞态。

import test from 'node:test';
import assert from 'node:assert/strict';

import {
  applyDecision,
  applySnapshot,
  canEnterRunning,
  cardFromSubmit,
  decideCard,
  isApprovedAwaitingCommand,
  isAwaiting,
  isTerminal,
  markDeciding,
  mergePending,
  needsStatusPolling,
  type ApprovalAction,
  type ApprovalCard,
} from './state.ts';
import type {
  ApprovalDecisionDTO,
  PendingApprovalDTO,
  PendingSubmitOutcome,
} from '../api/types.ts';

function pending(): PendingSubmitOutcome {
  return {
    kind: 'pendingApproval',
    approvalId: 'apv_1',
    conversationId: 'conv_1',
    text: 'sudo rm -rf /tmp/x',
    reasons: [{ code: 'sudo', detail: 'sudo' }],
    expiresAt: '2026-12-07T12:00:00Z',
  };
}

function decision(
  status: ApprovalDecisionDTO['status'],
  commandId: string | null = null,
): ApprovalDecisionDTO {
  return {
    approvalId: 'apv_1',
    status,
    commandId,
    conversationId: 'conv_1',
    error: null,
  };
}

class Deferred<T> {
  resolve!: (value: T) => void;
  reject!: (error: unknown) => void;
  readonly promise = new Promise<T>((resolve, reject) => {
    this.resolve = resolve;
    this.reject = reject;
  });
}

test('pending 结果只生成 awaitingApproval 卡片，没有 commandId，也不进入执行态', () => {
  const card = cardFromSubmit(pending());
  assert.equal(card.approvalId, 'apv_1');
  assert.equal(card.conversationId, 'conv_1');
  assert.equal(card.text, 'sudo rm -rf /tmp/x');
  assert.equal(card.status, 'awaitingApproval');
  assert.equal(card.commandId, null);
  assert.equal(isAwaiting(card), true);
  assert.equal(canEnterRunning(card), false);
});

test('裁决在途时重复点击不会二次调用后端；resolve 后才进入执行态', async () => {
  const card = cardFromSubmit(pending());
  const gate = new Deferred<ApprovalDecisionDTO>();
  let calls = 0;
  const decide = (_id: string, _action: ApprovalAction) => {
    calls += 1;
    return gate.promise;
  };

  const first = decideCard(card, 'approve', decide);
  assert.equal(calls, 1, '首次点击调用一次');
  const inFlightCard = markDeciding(card, true);

  const duplicate = await decideCard(inFlightCard, 'approve', decide);
  assert.equal(calls, 1, '在途重复点击不调用后端');
  assert.equal(duplicate, inFlightCard, '在途重复点击返回原卡片');

  gate.resolve(decision('approved', 'cmd_real_1'));
  const approved = await first;
  assert.equal(approved.status, 'approved');
  assert.equal(approved.commandId, 'cmd_real_1');
  assert.equal(canEnterRunning(approved), true, '真实 commandId 到位才进入执行');
});

test('deny / expired / failed 都是终态，不能进入执行态', () => {
  const card = cardFromSubmit(pending());
  for (const status of ['denied', 'expired', 'failed'] as const) {
    const result = applyDecision(card, decision(status));
    assert.equal(result.status, status);
    assert.equal(isTerminal(result), true);
    assert.equal(canEnterRunning(result), false);
  }
});

test('迟到 / 重复的 approve 不能把已拒绝或已过期的卡片改回执行态', () => {
  const denied = applyDecision(cardFromSubmit(pending()), decision('denied'));
  const late = applyDecision(denied, decision('approved', 'cmd_late'));
  assert.equal(late, denied);
  assert.equal(late.commandId, null);

  const expired = applyDecision(cardFromSubmit(pending()), decision('expired'));
  const late2 = applyDecision(expired, decision('approved', 'cmd_late2'));
  assert.equal(late2, expired);
});

test('iPhone / Watch 先在另一端批准时，桌面卡片靠快照收敛到真实 commandId', () => {
  const card: ApprovalCard = { ...cardFromSubmit(pending()), deciding: true };
  const cards = applySnapshot([card], decision('approved', 'cmd_from_phone'));
  assert.equal(cards[0].status, 'approved');
  assert.equal(cards[0].commandId, 'cmd_from_phone');
  assert.equal(cards[0].deciding, false, '在途请求收敛后解除，避免 UI 永久禁用');
  assert.equal(canEnterRunning(cards[0]), true);
});

test('裁决请求失败时保留 awaitingApproval 并记录error，可重试', async () => {
  const gate = new Deferred<ApprovalDecisionDTO>();
  const attempt = decideCard(cardFromSubmit(pending()), 'approve', () => gate.promise);
  gate.reject(new Error('offline'));
  const failed = await attempt;
  assert.equal(failed.status, 'awaitingApproval');
  assert.equal(failed.deciding, false);
  assert.match(failed.error ?? '', /offline/);
});

test('未知 approvalId 的快照不影响其他卡片', () => {
  const card = cardFromSubmit(pending());
  const other: ApprovalDecisionDTO = { ...decision('denied'), approvalId: 'apv_other' };
  const cards = applySnapshot([card], other);
  assert.equal(cards[0], card);
});


// ─── P1.1.1-A：后端 pending 列表恢复 ───────────────────────────────────────

function pendingDTO(approvalId: string, text = 'sudo reboot'): PendingApprovalDTO {
  return {
    approvalId,
    conversationId: 'conv_1',
    text,
    reasons: [{ code: 'sudo', detail: 'sudo' }],
    expiresAt: '2026-12-07T12:00:00Z',
  };
}

test('本地无卡片时，后端返回的 pending 也能生成卡片', () => {
  const cards = mergePending([], [pendingDTO('apv_phone_1')]);
  assert.equal(cards.length, 1);
  assert.equal(cards[0].approvalId, 'apv_phone_1');
  assert.equal(cards[0].status, 'awaitingApproval');
  assert.equal(cards[0].commandId, null);
});

test('后端连续返回同一个 approvalId 不产生重复卡片', () => {
  const once = mergePending([], [pendingDTO('apv_dup')]);
  const twice = mergePending(once, [pendingDTO('apv_dup')]);
  assert.equal(twice.length, 1);
  assert.equal(twice, once, '无新增时保持原引用，避免无意义重渲染');
});

test('两条不同 pending 都能展示', () => {
  const cards = mergePending([], [pendingDTO('apv_a'), pendingDTO('apv_b')]);
  assert.deepEqual(cards.map((c) => c.approvalId).sort(), ['apv_a', 'apv_b']);
});

test('合并列表不会覆盖在途裁决中的卡片状态', () => {
  const deciding = markDeciding(cardFromSubmit(pending()), true);
  const merged = mergePending([deciding], [pendingDTO('apv_1')]);
  assert.equal(merged.length, 1);
  assert.equal(merged[0].deciding, true, '列表刷新不得解除在途态');

  const refreshed = applyDecision(merged[0], decision('pending'));
  assert.equal(refreshed.deciding, true, 'pending 快照同样不得清掉在途标记');
  assert.equal(refreshed.status, 'awaitingApproval');
});

// ─── P1.1.1-B：approved 但 commandId 尚未返回 ──────────────────────────────

test('approved + commandId=null 保留为中间态，不删除、不再显示审批按钮', () => {
  const card = applyDecision(cardFromSubmit(pending()), decision('approved', null));
  assert.equal(card.status, 'approvedAwaitingCommand');
  assert.equal(card.commandId, null);
  assert.equal(isTerminal(card), false, '没有 commandId 不能当终态删除');
  assert.equal(isAwaiting(card), false, '不能再次显示允许/拒绝按钮');
  assert.equal(isApprovedAwaitingCommand(card), true);
  assert.equal(needsStatusPolling(card), true, '必须继续轮询等待关联');
  assert.equal(canEnterRunning(card), false);
});

test('随后拿到真实 commandId 时更新同一张卡片并进入执行态', () => {
  const waiting = applyDecision(cardFromSubmit(pending()), decision('approved', null));
  const linked = applyDecision(waiting, decision('approved', 'cmd_late_ok'));
  assert.equal(linked.approvalId, waiting.approvalId);
  assert.equal(linked.status, 'approved');
  assert.equal(linked.commandId, 'cmd_late_ok');
  assert.equal(isTerminal(linked), true);
  assert.equal(canEnterRunning(linked), true);
});

test('approved 中间态不会再次触发 approve 请求', async () => {
  const waiting = applyDecision(cardFromSubmit(pending()), decision('approved', null));
  let calls = 0;
  const result = await decideCard(waiting, 'approve', () => {
    calls += 1;
    return Promise.resolve(decision('approved', 'cmd_should_not_happen'));
  });
  assert.equal(calls, 0, '已批准的命令不得再次裁决 / 再次执行');
  assert.equal(result, waiting);
});

test('迟到的 pending 快照不能把已批准（含中间态）回退成 awaiting', () => {
  const waiting = applyDecision(cardFromSubmit(pending()), decision('approved', null));
  const latePending = applyDecision(waiting, decision('pending'));
  assert.equal(latePending, waiting);
  assert.equal(latePending.status, 'approvedAwaitingCommand');

  const denied = applyDecision(cardFromSubmit(pending()), decision('denied'));
  assert.equal(applyDecision(denied, decision('pending')), denied);
});

test('denied / expired / failed 不会被旧 pending 快照覆盖', () => {
  for (const status of ['denied', 'expired', 'failed'] as const) {
    const terminal = applyDecision(cardFromSubmit(pending()), decision(status));
    assert.equal(applyDecision(terminal, decision('pending')), terminal);
    assert.equal(isTerminal(terminal), true);
  }
});
