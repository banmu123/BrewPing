// 交互式 PTY 终端面板（Phase 5：可恢复会话 + 显式发送 + 真实 resize）。
//
// 三条硬约束：
// 1. 关闭面板 ≠ 停止会话：重新打开 / WebView reload 时先向后端要活动会话快照，
//    有则恢复（sessionId / screen / ready / status），绝不再起一个 OpenCode；
// 2. 事件订阅先于会话启动，且**快照是状态权威**：start 之后立刻读一次快照补齐
//    早期事件，避免错过 Ready / ScreenUpdated；
// 3. 输入必须"用户显式发送"才写回车；未 Ready / Busy / 终态一律拒绝，
//    写入失败时保留用户输入。
import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { Square, X, SquareTerminal, CornerDownLeft, Eraser, ArrowUp, ArrowDown } from "lucide-react";
import { useI18n } from "../i18n";
import {
  startInteractive,
  writeInteractiveInput,
  resizeInteractive,
  cancelInteractive,
  getActiveInteractiveSession,
  getInteractiveStatus,
  INTERACTIVE_EVENT_PREFIX,
  type ScreenSnapshot,
  type ReadyState,
  type SessionSnapshot,
  type TerminateOutcome,
} from "../api/interactive";

const COPY = {
  zh: {
    title: "OpenCode 交互终端（实验）",
    start: "启动交互会话",
    resumeHint: "已恢复正在运行的交互会话（关闭面板不会停止它）",
    starting: "正在启动…",
    ready: "等待输入",
    busy: "执行中…",
    unknown: "连接中…",
    cancelling: "正在停止…",
    cancelled: "已停止",
    cancelFailed: "停止失败：进程可能仍存活，请重试",
    exited: "进程已退出",
    failed: "会话失败",
    placeholder: "输入文本；点「发送」写入终端并回车（等同在 OpenCode 中提交给模型）",
    send: "发送（回车）",
    sendDisabledBusy: "OpenCode 正在执行，暂不能发送",
    sendDisabledNotReady: "OpenCode 尚未就绪，暂不能发送",
    stop: "停止任务",
    stopHint: "结束整个进程组（不是 Ctrl+C）",
    interrupt: "终端 Ctrl+C",
    interruptHint: "只向终端写 Ctrl+C，不结束会话",
    clearInput: "清空输入",
    close: "关闭面板（会话继续运行）",
    noSession: "会话未启动",
    hint: "关闭面板不会停止会话；重新打开会自动恢复。仅实验开关开启时可用。",
  },
  en: {
    title: "OpenCode Interactive Terminal (experimental)",
    start: "Start interactive session",
    resumeHint: "Resumed a running session (closing the panel never stops it)",
    starting: "Starting…",
    ready: "Awaiting input",
    busy: "Working…",
    unknown: "Connecting…",
    cancelling: "Stopping…",
    cancelled: "Stopped",
    cancelFailed: "Stop failed: the process may still be alive, please retry",
    exited: "Process exited",
    failed: "Session failed",
    placeholder: "Type text; Send writes it to the terminal and presses Enter (submits in OpenCode)",
    send: "Send (Enter)",
    sendDisabledBusy: "OpenCode is working; sending is disabled",
    sendDisabledNotReady: "OpenCode is not ready yet; sending is disabled",
    stop: "Stop task",
    stopHint: "Terminates the whole process group (not Ctrl+C)",
    interrupt: "Terminal Ctrl+C",
    interruptHint: "Writes Ctrl+C to the terminal only; does not end the session",
    clearInput: "Clear input",
    close: "Close panel (session keeps running)",
    noSession: "Session not started",
    hint: "Closing the panel does not stop the session; reopening resumes it. Available only with the experimental flag on.",
  },
} as const;

type Phase =
  | "idle"
  | "starting"
  | "running"
  | "cancelling"
  | "cancelled"
  | "cancelFailed"
  | "exited"
  | "failed";

const TERMINAL_PHASES: Phase[] = ["cancelled", "exited", "failed"];

const FALLBACK_CELL_WIDTH = 8;
const FALLBACK_LINE_HEIGHT = 17;

function phaseFromStatus(status: SessionSnapshot["status"]): Phase {
  switch (status) {
    case "running":
      return "running";
    case "cancelling":
      return "cancelling";
    case "cancelled":
      return "cancelled";
    case "exited":
      return "exited";
    case "failed":
      return "failed";
    default:
      return "running";
  }
}

export function InteractiveTerminal({ onClose }: { onClose: () => void }) {
  const { locale } = useI18n();
  const t = COPY[locale];
  const [sessionId, setSessionId] = useState<string | null>(null);
  const [phase, setPhase] = useState<Phase>("idle");
  const [ready, setReady] = useState<ReadyState>("starting");
  const [screen, setScreen] = useState<ScreenSnapshot | null>(null);
  const [input, setInput] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [resumed, setResumed] = useState(false);

  const screenRef = useRef<HTMLPreElement>(null);
  const terminalRef = useRef<HTMLDivElement>(null);
  // 事件回调在 effect 里只注册一次，用 ref 读取最新 session/终态，避免闭包过期。
  const sessionRef = useRef<string | null>(null);
  const terminalRefState = useRef(false);

  useEffect(() => {
    terminalRefState.current = TERMINAL_PHASES.includes(phase);
  }, [phase]);

  const applySnapshot = useCallback((snap: SessionSnapshot) => {
    sessionRef.current = snap.sessionId;
    setSessionId(snap.sessionId);
    setScreen(snap.screen);
    setReady(snap.ready);
    const p = phaseFromStatus(snap.status);
    setPhase(p);
  }, []);

  // 1) 先订阅（挂载即订阅，不依赖 sessionId）——避免 start 返回后才注册而漏掉早期事件。
  useEffect(() => {
    let active = true;
    const unlisteners: Array<() => void> = [];
    const events = [
      "session-screen-updated",
      "session-ready",
      "session-busy",
      "session-cancelling",
      "session-cancelled",
      "session-exited",
      "session-failed",
    ];
    void (async () => {
      for (const name of events) {
        const un = await listen<Record<string, unknown>>(
          `${INTERACTIVE_EVENT_PREFIX}${name}`,
          (event) => {
            if (!active) return;
            const sid = event.payload?.sessionId as string | undefined;
            // 严格 sessionId 过滤：不属于当前会话的事件一律忽略。
            if (!sid || sid !== sessionRef.current) return;
            if (terminalRefState.current) return; // 终态不被迟到事件覆盖

            switch (name) {
              case "session-screen-updated": {
                const snap = event.payload.screen as ScreenSnapshot | undefined;
                if (snap) setScreen(snap);
                const r = event.payload.ready as ReadyState | undefined;
                if (r) setReady(r);
                break;
              }
              case "session-ready":
                setReady("readyForInput");
                break;
              case "session-busy":
                setReady("busy");
                break;
              case "session-cancelling":
                setPhase("cancelling");
                break;
              case "session-cancelled": {
                const outcome = event.payload.outcome as TerminateOutcome | undefined;
                if (outcome === "inProgress") {
                  setPhase("cancelling");
                  break;
                }
                const ok = outcome === "graceful" || outcome === "forced" || outcome === "alreadyExited";
                setPhase(ok ? "cancelled" : "cancelFailed");
                break;
              }
              case "session-exited":
                setPhase("exited");
                break;
              case "session-failed":
                setPhase("failed");
                setError((event.payload.reason as string) ?? "session failed");
                break;
            }
          },
        );
        unlisteners.push(un);
      }
    })();
    return () => {
      active = false;
      unlisteners.forEach((u) => u());
    };
  }, []);

  // 2) 挂载即恢复：有活动会话就接管，不重复启动。
  useEffect(() => {
    let cancelled = false;
    void (async () => {
      try {
        const snap = await getActiveInteractiveSession();
        if (!cancelled && snap) {
          applySnapshot(snap);
          setResumed(true);
        }
      } catch {
        // 查询失败不阻塞新会话；界面保持 idle。
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [applySnapshot]);

  // 屏幕自动贴底。
  useEffect(() => {
    if (screenRef.current) screenRef.current.scrollTop = screenRef.current.scrollHeight;
  }, [screen]);

  // 3) 启动：先拿一次权威快照补齐早期事件（订阅已在挂载时完成）。
  const handleStart = useCallback(async () => {
    if (sessionRef.current) return; // 已有会话（含刚恢复的）→ 不重复启动
    setError(null);
    setPhase("starting");
    try {
      const id = await startInteractive();
      sessionRef.current = id;
      setSessionId(id);
      const snap = await getInteractiveStatus(id);
      applySnapshot(snap);
      setPhase("running");
    } catch (e) {
      setPhase("failed");
      setError(e instanceof Error ? e.message : String(e));
    }
  }, [applySnapshot]);

  const canSend = phase === "running" && ready === "readyForInput" && !!sessionId;

  // 4) 显式发送：文本 + 回车。失败时**保留**输入，不静默丢弃。
  const handleSend = useCallback(async () => {
    const id = sessionRef.current;
    if (!id || input.length === 0) return;
    if (!canSend) return;
    try {
      await writeInteractiveInput(id, { kind: "paste", text: input });
      await writeInteractiveInput(id, { kind: "enter" });
      setInput("");
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, [input, canSend]);

  const handleKey = useCallback(
    async (kind: "escape" | "arrowUp" | "arrowDown" | "ctrlC") => {
      const id = sessionRef.current;
      if (!id || phase !== "running") return;
      try {
        await writeInteractiveInput(id, { kind });
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e));
      }
    },
    [phase],
  );

  // 5) 停止：走进程组终止；InProgress 保持"正在停止"，不谎报成功。
  const handleStop = useCallback(async () => {
    const id = sessionRef.current;
    if (!id || TERMINAL_PHASES.includes(phase)) return;
    if (phase === "cancelling") return;
    setPhase("cancelling");
    try {
      const outcome = await cancelInteractive(id);
      if (outcome === "inProgress") {
        setPhase("cancelling");
        return;
      }
      const ok = outcome === "graceful" || outcome === "forced" || outcome === "alreadyExited";
      setPhase(ok ? "cancelled" : "cancelFailed");
      if (!ok) setError(outcome);
    } catch (e) {
      setPhase("cancelFailed");
      setError(e instanceof Error ? e.message : String(e));
    }
  }, [phase]);

  // 6) resize：按容器真实宽高与字体单元格尺寸计算行列，不用固定 36 行。
  useEffect(() => {
    if (!sessionId || TERMINAL_PHASES.includes(phase)) return;
    const el = screenRef.current;
    if (!el) return;
    let timer: number | undefined;
    const measureCell = () => {
      const style = window.getComputedStyle(el);
      const canvas = document.createElement("canvas");
      const ctx = canvas.getContext("2d");
      if (ctx) {
        ctx.font = `${style.fontSize} ${style.fontFamily}`;
        const w = ctx.measureText("MMMMMMMMMM").width / 10;
        if (w > 0) return { w, h: parseFloat(style.lineHeight) || FALLBACK_LINE_HEIGHT };
      }
      return { w: FALLBACK_CELL_WIDTH, h: FALLBACK_LINE_HEIGHT };
    };
    const doResize = () => {
      const cell = measureCell();
      const cols = Math.max(20, Math.min(300, Math.floor(el.clientWidth / cell.w)));
      const rows = Math.max(10, Math.min(100, Math.floor(el.clientHeight / cell.h)));
      void resizeInteractive(sessionId, rows, cols).catch(() => undefined);
    };
    // 去抖：窗口拖动会连续触发 ResizeObserver。
    const schedule = () => {
      if (timer) window.clearTimeout(timer);
      timer = window.setTimeout(doResize, 120);
    };
    schedule();
    const ro = new ResizeObserver(schedule);
    ro.observe(el);
    return () => {
      ro.disconnect();
      if (timer) window.clearTimeout(timer);
    };
  }, [sessionId, phase]);

  const statusText =
    phase === "idle" ? t.noSession
    : phase === "starting" ? t.starting
    : phase === "cancelling" ? t.cancelling
    : phase === "cancelled" ? t.cancelled
    : phase === "cancelFailed" ? t.cancelFailed
    : phase === "exited" ? t.exited
    : phase === "failed" ? t.failed
    : ready === "readyForInput" ? t.ready
    : ready === "busy" ? t.busy
    : ready === "starting" ? t.starting
    : t.unknown;

  const sendTitle = !canSend
    ? ready === "busy"
      ? t.sendDisabledBusy
      : t.sendDisabledNotReady
    : t.placeholder;

  return (
    <div className="interactive-terminal" ref={terminalRef}>
      <div className="interactive-terminal__head">
        <SquareTerminal size={16} />
        <span>{t.title}</span>
        <button className="icon-btn" title={t.close} onClick={onClose}><X size={16} /></button>
      </div>
      <div className="interactive-terminal__status" data-phase={phase}>{statusText}</div>
      {resumed && <div className="interactive-terminal__resumed">{t.resumeHint}</div>}
      {error && <div className="interactive-terminal__error">{error}</div>}
      <pre className="interactive-terminal__screen" ref={screenRef}>
        {screen ? screen.text : t.noSession}
      </pre>
      <div className="interactive-terminal__input">
        <input
          value={input}
          placeholder={t.placeholder}
          disabled={!sessionId || TERMINAL_PHASES.includes(phase)}
          onChange={(e) => setInput(e.target.value)}
          onKeyDown={(e) => {
            // Enter 不再自动发送：必须点按钮，避免"输入即提交"的误解。
            if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) void handleSend();
          }}
        />
        <button disabled={!canSend || input.length === 0} title={sendTitle} onClick={() => void handleSend()}>
          <CornerDownLeft size={13} /> {t.send}
        </button>
        <button
          className="icon-btn"
          title={t.clearInput}
          disabled={input.length === 0}
          onClick={() => setInput("")}
        ><Eraser size={13} /></button>
        <button
          className="interactive-terminal__stop"
          disabled={!sessionId || TERMINAL_PHASES.includes(phase) || phase === "cancelling"}
          title={t.stopHint}
          onClick={() => void handleStop()}
        ><Square size={13} /> {t.stop}</button>
      </div>
      <div className="interactive-terminal__keys">
        <button disabled={!sessionId || phase !== "running"} title={t.interruptHint} onClick={() => void handleKey("ctrlC")}>Ctrl+C</button>
        <button disabled={!sessionId || phase !== "running"} onClick={() => void handleKey("escape")}>Esc</button>
        <button disabled={!sessionId || phase !== "running"} onClick={() => void handleKey("arrowUp")}><ArrowUp size={12} /></button>
        <button disabled={!sessionId || phase !== "running"} onClick={() => void handleKey("arrowDown")}><ArrowDown size={12} /></button>
      </div>
      {!sessionId && <button className="interactive-terminal__start" onClick={() => void handleStart()}>{t.start}</button>}
      <div className="interactive-terminal__hint">{t.hint}</div>
    </div>
  );
}
