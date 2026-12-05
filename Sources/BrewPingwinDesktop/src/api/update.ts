// 应用内更新（前端只读快照 + 发命令；状态机在 Rust：services/update_service.rs）
//
// 设计约束：
//  1. **不在这里维护任何更新状态** —— 阶段/进度/错误全部来自后端快照，
//     否则会和 Rust 各存一份、迟早互相矛盾；
//  2. 不接收也不传递 URL / 安装包路径 / 签名信息：更新源固定在 tauri.conf.json，
//     签名由 updater 插件校验，前端没有能力也不应该有；
//  3. `@tauri-apps/plugin-process` 只用于「安装成功但自动重启失败」的兜底重启。
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { relaunch as pluginRelaunch } from "@tauri-apps/plugin-process";

/** 更新状态机的九个阶段（与 Rust `UpdatePhase` 一一对应）。 */
export type UpdatePhase =
  | "idle"
  | "checking"
  | "up-to-date"
  | "available"
  | "downloading"
  | "downloaded"
  | "installing"
  | "error"
  | "unsupported";

export interface AvailableUpdate {
  version: string;
  currentVersion: string;
  /** 更新说明（manifest 的 notes，可能是 Markdown）。 */
  notes: string | null;
  /** 发布时刻（ISO8601）。 */
  date: string | null;
}

export interface DownloadProgress {
  downloaded: number;
  total: number | null;
  /** 0–100；总长未知时 null（显示不确定进度）。 */
  percent: number | null;
}

export interface UpdateSnapshot {
  phase: UpdatePhase;
  currentVersion: string;
  available: AvailableUpdate | null;
  progress: DownloadProgress | null;
  error: string | null;
  /** 用户点过「稍后提醒」的版本。 */
  dismissedVersion: string | null;
  /** `available` 是否正是被忽略的版本 → 隐藏横幅，但设置页仍可见。 */
  suppressed: boolean;
  lastCheckedAt: string | null;
  devMode: boolean;
  /** 本构建能否接收更新（未配置 pubkey 时为 false）。 */
  supported: boolean;
  unsupportedReason: string | null;
  canCheck: boolean;
  canDownload: boolean;
  canInstall: boolean;
  canRetryDownload: boolean;
}

const EMPTY: UpdateSnapshot = {
  phase: "idle",
  currentVersion: "",
  available: null,
  progress: null,
  error: null,
  dismissedVersion: null,
  suppressed: false,
  lastCheckedAt: null,
  devMode: false,
  supported: true,
  unsupportedReason: null,
  canCheck: true,
  canDownload: false,
  canInstall: false,
  canRetryDownload: false,
};

export async function getUpdateState(): Promise<UpdateSnapshot> {
  try {
    return await invoke<UpdateSnapshot>("get_update_state");
  } catch {
    // 命令不存在（老构建 / 非桌面环境）时按「不支持」处理，不要让界面崩
    return { ...EMPTY, phase: "unsupported", supported: false };
  }
}

/** 检查更新。`manual = true` 绕过 24h 自动检查缓存。 */
export async function checkForUpdates(manual = true): Promise<UpdateSnapshot> {
  return invoke<UpdateSnapshot>("check_for_updates", { manual });
}

export async function downloadUpdate(): Promise<UpdateSnapshot> {
  return invoke<UpdateSnapshot>("download_update");
}

export async function installUpdate(): Promise<UpdateSnapshot> {
  return invoke<UpdateSnapshot>("install_update");
}

/**
 * 明确放弃当前更新（清 pending 与已下载字节）。
 *
 * 这是「下载完成后想重新检查」的唯一合法出口之一 —— 后端在 `downloaded`
 * 状态下会冻结检查，避免把待安装的更新冲掉。
 */
export async function resetUpdate(): Promise<UpdateSnapshot> {
  return invoke<UpdateSnapshot>("reset_update");
}

/** 「稍后提醒」：记住该版本，更高版本仍会提醒。 */
export async function dismissUpdate(version: string): Promise<UpdateSnapshot> {
  return invoke<UpdateSnapshot>("dismiss_update", { version });
}

/** 兜底重启（仅 macOS 自动重启失败时使用）。 */
export async function relaunchApp(): Promise<void> {
  try {
    await invoke("relaunch_app");
  } catch {
    await pluginRelaunch();
  }
}

/** 订阅后端状态广播；返回取消订阅函数。 */
export async function onUpdateState(
  handler: (snapshot: UpdateSnapshot) => void,
): Promise<UnlistenFn> {
  return listen<UpdateSnapshot>("update-state-changed", (event) => handler(event.payload));
}

/** 界面文案用的阶段判断（不做状态存储）。 */
export function isUpdatePending(phase: UpdatePhase): boolean {
  return phase === "available" || phase === "downloading" || phase === "downloaded";
}
