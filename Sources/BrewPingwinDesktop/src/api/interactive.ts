// 交互式 PTY 会话 IPC 封装（Phase 4，实验功能，默认关闭）。
// 安全：前端只能传结构化输入与 sessionId；不能指定可执行文件/命令/任意字节。
import { invoke } from "@tauri-apps/api/core";

export interface ScreenSnapshot {
  text: string;
  rows: number;
  cols: number;
  cursorRow: number;
  cursorCol: number;
  alternateScreen: boolean;
  bracketedPaste: boolean;
  hideCursor: boolean;
  rawBytes: number;
}

export type ReadyState =
  | "starting"
  | "readyForInput"
  | "busy"
  | "unknown"
  | "exited"
  | "failed";

export type SessionStatus = "running" | "cancelling" | "cancelled" | "exited" | "failed";

export interface SessionSnapshot {
  sessionId: string;
  status: SessionStatus;
  ready: ReadyState;
  screen: ScreenSnapshot;
  cancelCount: number;
}

export type TerminateOutcome =
  | "graceful"
  | "forced"
  | "alreadyExited"
  | "failed"
  | "inProgress"
  | "unsupportedPlatform";

export type InteractiveInput =
  | { kind: "text"; text: string }
  | { kind: "paste"; text: string }
  | { kind: "enter" }
  | { kind: "ctrlC" }
  | { kind: "escape" }
  | { kind: "arrowUp" }
  | { kind: "arrowDown" };

export async function startInteractive(
  rows?: number,
  cols?: number,
): Promise<string> {
  return invoke<string>("start_opencode_interactive", { rows: rows ?? null, cols: cols ?? null });
}

export async function writeInteractiveInput(
  sessionId: string,
  input: InteractiveInput,
): Promise<void> {
  return invoke<void>("write_opencode_input", { sessionId, input });
}

export async function resizeInteractive(
  sessionId: string,
  rows: number,
  cols: number,
): Promise<void> {
  return invoke<void>("resize_opencode_terminal", { sessionId, rows, cols });
}

export async function cancelInteractive(sessionId: string): Promise<TerminateOutcome> {
  return invoke<TerminateOutcome>("cancel_opencode_interactive", { sessionId });
}

export async function getInteractiveStatus(sessionId: string): Promise<SessionSnapshot> {
  return invoke<SessionSnapshot>("get_interactive_session_status", { sessionId });
}

/**
 * 可恢复的活动交互会话（Phase 5）。
 *
 * 关闭面板 ≠ 停止会话：重新打开 / WebView reload 后先问后端要快照，
 * 有活动会话就恢复，绝不重复启动一个新的 OpenCode。
 */
export async function getActiveInteractiveSession(): Promise<SessionSnapshot | null> {
  return invoke<SessionSnapshot | null>("get_active_interactive_session");
}

export const INTERACTIVE_EVENT_PREFIX = "interactive-session://";
