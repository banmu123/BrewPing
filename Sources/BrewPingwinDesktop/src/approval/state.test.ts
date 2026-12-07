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
  isAwaiting,
  isTerminal,
  markDeciding,
  type ApprovalAction,
  type ApprovalCard,
} from './state.ts';
import type { ApprovalDecisionDTO, PendingSubmitOutcome } from '../api/types.ts';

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
