import { useEffect, useRef } from "react";
import type { ReactNode } from "react";
import { ArrowUp } from "lucide-react";
import type { TranscriptEntry } from "../../api/types";
import { MarkdownRenderer } from "./markdown-renderer";
import { cn } from "../../lib/utils";
import { CONVERSATION_CONTENT_WIDTH_CLASS } from "../../lib/conversation-layout";
import { useI18n, intlLocale } from "../../i18n";
import type { ApprovalAction, ApprovalCard } from "../../approval/state";

// ─── 消息模型：对话转录是权威数据源（方案 §6.3）──────────────────────────────

export interface ChatMessage {
  id: string;
  role: "user" | "assistant" | "error" | "system";
  text: string;
  /** 消息时间（转录条目的 createdAtMs）；老数据兜底无时间。 */
  createdAtMs?: number;
}

/// 转录条目 → 渲染消息（当前唯一映射；system 条目原样透传为系统行）。
export function fromTranscript(entries: TranscriptEntry[]): ChatMessage[] {
  return entries.map((e) => ({
    id: e.id,
    role: e.role,
    text: e.text,
    createdAtMs: e.createdAtMs,
  }));
}

/** 时间戳文案（对齐参考样式「星期五 20:48」/ "Friday 20:48"），随语言切换。 */
function timeLabel(ms: number | undefined, locale: "zh" | "en"): string | null {
  if (!ms) return null;
  const d = new Date(ms);
  return d.toLocaleString(intlLocale(locale), {
    weekday: "long",
    hour: "2-digit",
    minute: "2-digit",
    hour12: false,
  });
}

// ─── Composer 停靠壳（布局规格 §6.1：landing 与会话页共享同一份 shell 类，R12） ──
// 视觉参照 WorkBuddy：一整块圆角卡片，输入区在上、工具栏一行在下；
// 聚焦时边框转主色，卡片带柔和投影。

export const COMPOSER_SHELL_CLASS =
  "relative shrink-0 bg-background z-[var(--z-composer)] pb-3";

const COMPOSER_CARD_CLASS =
  "rounded-2xl border border-input-border bg-input-field shadow-panel " +
  "transition-colors focus-within:border-primary/45";

const COMPOSER_TEXTAREA_CLASS =
  "w-full resize-none bg-transparent px-4 pt-3.5 pb-1.5 min-h-[72px] max-h-44 " +
  "font-mono text-sm text-foreground placeholder:text-muted-foreground/70 " +
  "focus-visible:outline-none select-text";

// ─── 消息列表（当前对话与历史查看共用） ────────────────────────────────────────

export function MessageList({
  messages,
  isStreaming,
}: {
  messages: ChatMessage[];
  isStreaming: boolean;
}) {
  const { t, locale } = useI18n();
  const lastId = messages.length > 0 ? messages[messages.length - 1].id : "-1";
  return (
    <div className={CONVERSATION_CONTENT_WIDTH_CLASS}>
      {messages.map((msg) =>
        msg.role === "user" ? (
          <div key={msg.id} className="mb-4">
            {/* 时间戳 + 右对齐（参考截图：星期五 20:48 / Friday 20:48） */}
            {timeLabel(msg.createdAtMs, locale) && (
              <div className="mb-1 flex items-center justify-end gap-1.5 text-[10px] text-muted-foreground">
                <span>{timeLabel(msg.createdAtMs, locale)}</span>
                <span className="flex h-5 w-5 items-center justify-center rounded-full bg-primary/15 text-[9px] font-medium text-primary">
                  {t("chat.me")}
                </span>
              </div>
            )}
            <div className="flex justify-end">
              <div className="max-w-[85%] rounded-2xl rounded-br-md bg-secondary px-3.5 py-2.5 text-sm leading-relaxed text-secondary-foreground select-text whitespace-pre-wrap break-words">
                {msg.text}
              </div>
            </div>
          </div>
        ) : msg.role === "error" ? (
          <div
            key={msg.id}
            className="mb-3 select-text font-mono text-xs text-warning break-all"
          >
            {msg.text}
          </div>
        ) : msg.role === "system" ? (
          <div
            key={msg.id}
            className="mb-3 text-center text-[10px] text-muted-foreground/70"
          >
            {msg.text}
          </div>
        ) : (
          // 助手消息：无头像无角标，Markdown 直接通栏排版（对齐参考截图）
          <div key={msg.id} className="mb-5">
            <MarkdownRenderer
              text={msg.text}
              isStreaming={isStreaming && msg.id === lastId}
            />
          </div>
        ),
      )}
    </div>
  );
}

// ─── 对话视图 ────────────────────────────────────────────────────────────────

export function ChatView({
  messages,
  agentName,
  isBusy,
  draft,
  onDraftChange,
  onSend,
  composerToolbar,
  composerTopBar,
  approvalCards = [],
  onDecideApproval,
}: {
  /** 权威转录（后端 conversation store），不再从终端行推导 */
  messages: ChatMessage[];
  agentName: string;
  /** 调度指针 / 终端状态驱动（方案 §6.4：latest_command_id 在飞 = busy） */
  isBusy: boolean;
  /** 输入草稿按对话隔离（App 层 Record<convId, string>），切换不丢失 */
  draft: string;
  onDraftChange: (text: string) => void;
  onSend: (text: string) => Promise<void>;
  /** composer 内的工具栏（agent / 模型 / 授权切换） */
  composerToolbar?: ReactNode;
  /** composer 卡片上方的独立条（工作目录选择），与卡片同宽 */
  composerTopBar?: ReactNode;
  /** 当前对话待确认 / 已裁决的审批卡片（pending 阶段不显示思考动画） */
  approvalCards?: ApprovalCard[];
  onDecideApproval?: (id: string, action: ApprovalAction) => void;
}) {
  const { t, locale } = useI18n();
  const isStreaming =
    isBusy &&
    messages.length > 0 &&
    messages[messages.length - 1].role === "assistant";
  // agent 正在跑但还没有 assistant 输出 → 显示"正在思考"占位
  const showThinking =
    isBusy && (messages.length === 0 || messages[messages.length - 1].role !== "assistant");
  const scrollRef = useRef<HTMLDivElement>(null);

  // 新消息 / 流式增长 → 贴底
  useEffect(() => {
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [messages, showThinking]);

  const canSend = draft.trim().length > 0 && !isBusy;

  const submit = async () => {
    const text = draft.trim();
    if (!text || isBusy) return;
    onDraftChange("");
    await onSend(text);
  };

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {/* 消息滚动区：全幅容器（规格 §3 铁律 1），行内各自进列（铁律 2） */}
      {messages.length === 0 && !showThinking && approvalCards.length === 0 ? (
        <LandingGreeting agentName={agentName} />
      ) : (
        <div ref={scrollRef} className="min-h-0 flex-1 overflow-y-auto py-4">
          <MessageList messages={messages} isStreaming={isStreaming} />
          {approvalCards.map((card) => (
            <ApprovalCardView
              key={card.approvalId}
              card={card}
              zh={locale === "zh"}
              onDecide={onDecideApproval}
            />
          ))}
          {/* 思考指示器必须在同一内容列容器内（否则贴到全宽容器最左，与回复文字错位） */}
          {showThinking && (
            <div className={CONVERSATION_CONTENT_WIDTH_CLASS}>
              <div className="mb-4 flex items-center gap-2 text-xs text-muted-foreground">
                <span className="thinking-dot" />
                <span>{t("chat.thinking", { agent: agentName })}</span>
              </div>
            </div>
          )}
        </div>
      )}

      {/* Composer 停靠区（§6.1 壳类）：一整块圆角卡片 = 输入区 + 内嵌工具栏行 */}
      <div className={COMPOSER_SHELL_CLASS}>
        <div className={CONVERSATION_CONTENT_WIDTH_CLASS}>
          {/* 卡片上方独立条：工作目录展示与选择 */}
          {composerTopBar}
          <div className={COMPOSER_CARD_CLASS}>
            <textarea
              value={draft}
              onChange={(e) => onDraftChange(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
                  e.preventDefault();
                  void submit();
                }
              }}
              placeholder={t("chat.placeholder", { agent: agentName })}
              rows={2}
              className={COMPOSER_TEXTAREA_CLASS}
            />
            {/* 工具栏行：左侧 agent / 模型 / 授权，右侧终端开关 + 圆形发送钮 */}
            <div className="flex items-center gap-0.5 px-2 pb-2">
              {composerToolbar}
              <button
                type="button"
                aria-label={t("chat.send")}
                title={t("chat.sendTitle")}
                disabled={!canSend}
                onClick={() => void submit()}
                className={cn(
                  "ml-auto flex h-8 w-8 shrink-0 items-center justify-center rounded-full transition-colors",
                  canSend
                    ? "bg-primary text-primary-foreground hover:bg-primary/90 shadow-xs"
                    : "bg-muted text-muted-foreground/60 cursor-not-allowed",
                )}
              >
                <ArrowUp size={16} strokeWidth={2.4} />
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}

// ─── 空态 Landing（布局规格 §6：问候区垂直居中 + composer 共享停靠壳） ─────────

function LandingGreeting({ agentName }: { agentName: string }) {
  const { t } = useI18n();
  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-auto px-4">
      <div className="flex flex-1 flex-col items-center justify-center gap-5">
        <span className="text-3xl">☕</span>
        <h1 className="text-center text-4xl font-semibold tracking-tight text-foreground">
          {t("chat.standby", { agent: agentName })}
        </h1>
        <p className="text-center text-sm text-muted-foreground">
          {t("chat.landingHint")}
        </p>
      </div>
    </div>
  );
}

// ─── 审批卡片（P1.1）────────────────────────────────────────────────────────
// pending 阶段只显示命令正文与命中原因，绝不显示思考动画；按钮只发裁决请求，
// 由后端唯一裁决服务执行，UI 不判断命令安全性、不直接启动 Agent。

function ApprovalCardView({
  card,
  zh,
  onDecide,
}: {
  card: ApprovalCard;
  zh: boolean;
  onDecide?: (id: string, action: ApprovalAction) => void;
}) {
  const awaiting = card.status === "awaitingApproval" || card.status === "pending";
  const linking = card.status === "approvedAwaitingCommand";
  const waitMs = linking && card.approvedAtMs ? Date.now() - card.approvedAtMs : 0;
  const waitSeconds = Math.max(0, Math.floor(waitMs / 1000));
  const title = awaiting
    ? zh ? "命令需要确认" : "Command needs approval"
    : linking
      ? zh ? "已批准，正在关联执行任务" : "Approved — linking execution task"
      : card.status === "approved"
        ? zh ? "已批准" : "Approved"
        : card.status === "denied"
          ? zh ? "已拒绝" : "Denied"
          : card.status === "expired"
            ? zh ? "已过期" : "Expired"
            : zh ? "执行失败" : "Failed";

  return (
    <div className={CONVERSATION_CONTENT_WIDTH_CLASS}>
      <div className="mb-4 rounded-xl border border-warning/40 bg-warning/5 p-3.5">
        <div className="mb-2 flex items-center justify-between gap-3">
          <span className="text-xs font-semibold text-warning">{title}</span>
          <span className="font-mono text-[10px] text-muted-foreground">
            {card.approvalId}
          </span>
        </div>
        <pre className="mb-2 max-h-32 overflow-auto whitespace-pre-wrap break-all rounded-lg bg-background/70 p-2.5 font-mono text-xs text-foreground">
          {card.text}
        </pre>
        {card.reasons.length > 0 && (
          <div className="mb-3 flex flex-wrap gap-1.5">
            {card.reasons.map((reason) => (
              <span
                key={reason.code}
                className="rounded-md bg-warning/15 px-2 py-0.5 font-mono text-[10px] text-warning"
                title={reason.detail || reason.code}
              >
                {reason.code}
              </span>
            ))}
          </div>
        )}
        {card.error && (
          <div className="mb-2 text-[11px] text-destructive">{card.error}</div>
        )}
        {awaiting ? (
          <div className="flex flex-wrap items-center gap-2">
            <button
              type="button"
              disabled={card.deciding || !onDecide}
              className="rounded-lg bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground disabled:opacity-50"
              onClick={() => onDecide?.(card.approvalId, "approve")}
            >
              {zh ? "允许一次" : "Approve Once"}
            </button>
            <button
              type="button"
              disabled={card.deciding || !onDecide}
              className="rounded-lg border border-border px-3 py-1.5 text-xs disabled:opacity-50"
              onClick={() => onDecide?.(card.approvalId, "always_approve")}
            >
              {zh ? "总是允许该类型" : "Always Allow This Type"}
            </button>
            <button
              type="button"
              disabled={card.deciding || !onDecide}
              className="rounded-lg border border-destructive/50 px-3 py-1.5 text-xs text-destructive disabled:opacity-50"
              onClick={() => onDecide?.(card.approvalId, "deny")}
            >
              {zh ? "拒绝" : "Deny"}
            </button>
            <span className="ml-auto text-[10px] text-muted-foreground">
              {new Date(card.expiresAt).toLocaleTimeString()}
            </span>
          </div>
        ) : linking ? (
          // 关联窗口通常只有毫秒级；超过 5 秒给出可诊断耗时，不静默丢弃、也不提示重发。
          <div className="flex flex-wrap items-center gap-2 text-[10px] text-muted-foreground">
            <span className="inline-block h-1.5 w-1.5 animate-pulse rounded-full bg-warning" />
            <span>
              {zh ? "等待执行任务关联" : "Waiting for execution task"}
              {waitSeconds >= 5 ? ` · ${waitSeconds}s` : ""}
            </span>
            <span className="font-mono">{card.approvalId}</span>
          </div>
        ) : (
          card.commandId && (
            <div className="font-mono text-[10px] text-muted-foreground">
              {card.commandId}
            </div>
          )
        )}
      </div>
    </div>
  );
}
