// 交互式 PTY 终端面板（Phase 4，实验功能，默认关闭）。
// 最小独立渲染区：不改动现有对话/终端 UI；屏幕用纯文本节点渲染（无 innerHTML）。
import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { Square, X, SquareTerminal } from "lucide-react";
import { useI18n } from "../i18n";
import {
  startInteractive,
  writeInteractiveInput,
  resizeInteractive,
  cancelInteractive,
  INTERACTIVE_EVENT_PREFIX,
  type ScreenSnapshot,
  type ReadyState,
  type TerminateOutcome,
} from "../api/interactive";

const COPY = {
  zh: {
    title: "OpenCode 交互终端（实验）",
    start: "启动交互会话",
    starting: "正在启动…",
    ready: "等待输入",
    busy: "执行中…",
    unknown: "连接中…",
    cancelling: "正在停止…",
    cancelled: "已停止",
    cancelFailed: "停止失败，请重试",
    exited: "进程已退出",
    failed: "会话失败",
    placeholder: "输入命令，按发送写入（不会自动提交给模型）",
    send: "写入",
    stop: "停止任务",
    close: "关闭面板",
    noSession: "会话未启动",
    hint: "交互模式与普通输出分开显示；仅实验开关开启时可用。",
  },
  en: {
    title: "OpenCode Interactive Terminal (experimental)",
    start: "Start interactive session",
    starting: "Starting…",
    ready: "Awaiting input",
    busy: "Working…",
    unknown: "Connecting…",
    cancelling: "Stopping…",
    cancelled: "Stopped",
    cancelFailed: "Stop failed, please retry",
    exited: "Process exited",
    failed: "Session failed",
    placeholder: "Type input; Send writes it (no auto-submit to the model)",
    send: "Write",
    stop: "Stop task",
    close: "Close panel",
    noSession: "Session not started",
    hint: "Interactive mode is shown separately from normal output; available only with the experimental flag on.",
  },
} as const;

type Phase = "idle" | "starting" | "running" | "cancelling" | "cancelled" | "cancelFailed" | "exited" | "failed";

const TERMINAL_PHASES: Phase[] = ["cancelled", "exited", "failed", "cancelFailed"];

export function InteractiveTerminal({ onClose }: { onClose: () => void }) {
  const { locale } = useI18n();
  const t = COPY[locale];
  const [sessionId, setSessionId] = useState<string | null>(null);
  const [phase, setPhase] = useState<Phase>("idle");
  const [ready, setReady] = useState<ReadyState>("starting");
  const [screen, setScreen] = useState<ScreenSnapshot | null>(null);
  const [input, setInput] = useState("");
  const [error, setError] = useState<string | null>(null);
  const screenRef = useRef<HTMLPreElement>(null);
  const terminalRef = useRef<HTMLDivElement>(null);

  // 终态锁：终态后忽略迟到的屏幕/就绪事件，避免覆盖最终状态。
  const terminalRefState = useRef(false);
  useEffect(() => {
    terminalRefState.current = TERMINAL_PHASES.includes(phase);
  }, [phase]);

  const expectedRows = 36;
  const expectedCols = 120;

  // 事件订阅：只处理当前 sessionId 的事件（防止操纵其他会话）。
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
    (async () => {
      for (const name of events) {
        const un = await listen<Record<string, unknown>>(
          `${INTERACTIVE_EVENT_PREFIX}${name}`,
          (event) => {
            if (!active) return;
            const sid = event.payload?.sessionId as string | undefined;
            if (!sid || sid !== sessionId) return; // sessionId 过滤
            if (terminalRefState.current && name !== "session-cancelled") return; // 终态锁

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
  }, [sessionId]);

  // 屏幕自动贴底。
  useEffect(() => {
    if (screenRef.current) screenRef.current.scrollTop = screenRef.current.scrollHeight;
  }, [screen]);

  const handleStart = useCallback(async () => {
    setError(null);
    setPhase("starting");
    try {
      const id = await startInteractive(expectedRows, expectedCols);
      setSessionId(id);
      setPhase("running");
    } catch (e) {
      setPhase("failed");
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  const handleWrite = useCallback(async () => {
    if (!sessionId || TERMINAL_PHASES.includes(phase) || phase === "cancelling") return;
    const text = input;
    setInput("");
    try {
      await writeInteractiveInput(sessionId, { kind: "paste", text });
      await writeInteractiveInput(sessionId, { kind: "enter" });
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, [sessionId, input, phase]);

  // 停止路由：交互会话一律走 cancel_session（不是 Ctrl+C，不清空文本伪造停止）。
  const handleStop = useCallback(async () => {
    if (!sessionId || TERMINAL_PHASES.includes(phase) || phase === "cancelling") return;
    setPhase("cancelling");
    try {
      const outcome = await cancelInteractive(sessionId);
      const ok = outcome === "graceful" || outcome === "forced" || outcome === "alreadyExited";
      setPhase(ok ? "cancelled" : "cancelFailed");
    } catch (e) {
      setPhase("cancelFailed");
      setError(e instanceof Error ? e.message : String(e));
    }
  }, [sessionId, phase]);

  // resize：按容器宽度粗算列数（钳制在后端允许范围），跨窗口变化触发。
  useEffect(() => {
    if (!sessionId || TERMINAL_PHASES.includes(phase)) return;
    const el = terminalRef.current;
    if (!el) return;
    const doResize = () => {
      const cols = Math.max(20, Math.min(300, Math.floor(el.clientWidth / 9)));
      const rows = Math.max(10, Math.min(100, expectedRows));
      void resizeInteractive(sessionId, rows, cols).catch(() => undefined);
    };
    doResize();
    const ro = new ResizeObserver(doResize);
    ro.observe(el);
    return () => ro.disconnect();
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

  return (
    <div className="interactive-terminal" ref={terminalRef}>
      <div className="interactive-terminal__head">
        <SquareTerminal size={16} />
        <span>{t.title}</span>
        <button className="icon-btn" title={t.close} onClick={onClose}><X size={16} /></button>
      </div>
      <div className="interactive-terminal__status" data-phase={phase}>{statusText}</div>
      {error && <div className="interactive-terminal__error">{error}</div>}
      <pre className="interactive-terminal__screen" ref={screenRef}>
        {screen ? screen.text : t.noSession}
      </pre>
      <div className="interactive-terminal__input">
        <input
          value={input}
          placeholder={t.placeholder}
          disabled={!sessionId || TERMINAL_PHASES.includes(phase) || phase === "cancelling"}
          onChange={(e) => setInput(e.target.value)}
          onKeyDown={(e) => { if (e.key === "Enter") void handleWrite(); }}
        />
        <button
          disabled={!sessionId || TERMINAL_PHASES.includes(phase) || phase === "cancelling" || input.length === 0}
          onClick={() => void handleWrite()}
        >{t.send}</button>
        <button
          className="interactive-terminal__stop"
          disabled={!sessionId || TERMINAL_PHASES.includes(phase) || phase === "cancelling"}
          onClick={() => void handleStop()}
        ><Square size={13} /> {t.stop}</button>
      </div>
      {!sessionId && <button className="interactive-terminal__start" onClick={() => void handleStart()}>{t.start}</button>}
      <div className="interactive-terminal__hint">{t.hint}</div>
    </div>
  );
}
