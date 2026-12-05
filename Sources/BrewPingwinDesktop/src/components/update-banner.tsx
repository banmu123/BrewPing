import { useEffect, useState } from "react";
import { Download, Loader2, RefreshCw, X } from "lucide-react";
import type { UpdateSnapshot } from "../api/update";
import { Button } from "./ui/button";
import { cn } from "../lib/utils";
import { useI18n } from "../i18n";

interface Props {
  snapshot: UpdateSnapshot | null;
  onCheck: () => void | Promise<void>;
  onDownload: () => void | Promise<void>;
  onInstall: () => void | Promise<void>;
  onDismiss: (version: string) => void | Promise<void>;
  onReset: () => void | Promise<void>;
  onRelaunch: () => void | Promise<void>;
}

/**
 * 主窗口顶部的更新提醒条。
 *
 * 设计约束（对齐 BrewPhase）：
 * - **不是弹窗**：占一行、随内容流走，不遮内容、不抢焦点；
 * - 用户点「稍后提醒」后该版本不再出现（但设置页仍显示，且更高版本会重新提醒）；
 * - 安装中/下载中给出明确状态，进度条不做假动画（真实字节数来自后端）。
 */
export function UpdateBanner({
  snapshot,
  onCheck,
  onDownload,
  onInstall,
  onDismiss,
  onReset,
  onRelaunch,
}: Props) {
  const { t } = useI18n();
  const [expanded, setExpanded] = useState(false);
  // 退出前后端要一点时间落盘/停服务：按钮立即禁用，避免连点第二次安装。
  const [installRequested, setInstallRequested] = useState(false);

  useEffect(() => {
    if (snapshot?.phase !== "installing") setInstallRequested(false);
  }, [snapshot?.phase]);

  if (!snapshot) return null;
  const { phase, available, progress, error } = snapshot;
  if (phase === "unsupported") return null;
  if (phase === "up-to-date" || phase === "idle" || phase === "checking") return null;
  if (snapshot.suppressed) return null;

  const version = available?.version ?? "";
  const percent = progress?.percent ?? null;
  const indeterminate = phase === "downloading" && percent === null;
  const canRetry = phase === "error" && snapshot.canRetryDownload;

  const tone =
    phase === "error"
      ? "border-destructive/30 bg-destructive/8"
      : "border-primary/25 bg-primary/8";

  return (
    <div
      className={cn(
        "flex shrink-0 flex-wrap items-center gap-x-2 gap-y-1 border-b px-4 py-1.5",
        tone,
      )}
      // 不抢焦点：提醒条本身不可聚焦，只有按钮可点
      role="status"
      aria-live="polite"
    >
      {phase === "installing" ? (
        <>
          <Loader2 size={12} className="animate-spin text-primary" />
          <span className="text-[11px] text-foreground/85">{t("update.installing")}</span>
        </>
      ) : phase === "downloaded" ? (
        <>
          <Download size={12} className="text-primary" />
          <span className="text-[11px] text-foreground/85">
            {t("update.downloaded", { version })}
          </span>
          <Button
            variant="ghost"
            size="sm"
            className="ml-auto h-6 px-2 text-[10px]"
            disabled={installRequested}
            onClick={() => void onReset()}
            title={t("update.notNowHint")}
          >
            {t("update.notNow")}
          </Button>
          <Button
            size="sm"
            className="h-6 px-2.5 text-[10px]"
            disabled={installRequested}
            onClick={() => {
              setInstallRequested(true);
              void onInstall();
            }}
          >
            {installRequested ? (
              <Loader2 size={10} className="animate-spin" />
            ) : null}
            {t("update.installRestart")}
          </Button>
        </>
      ) : phase === "downloading" ? (
        <>
          <Download size={12} className="text-primary" />
          <span className="shrink-0 text-[11px] text-foreground/85">
            {percent != null ? t("update.downloadingPct", { pct: percent }) : t("update.downloading")}
          </span>
          <div className="h-1 min-w-24 flex-1 overflow-hidden rounded-full bg-primary/15">
            <div
              className={cn(
                "h-full rounded-full bg-primary transition-[width] duration-200",
                indeterminate && "animate-pulse",
              )}
              style={{ width: indeterminate ? "35%" : `${percent ?? 0}%` }}
            />
          </div>
          <span className="shrink-0 text-[9px] text-muted-foreground">
            {t("update.keepUsing")}
          </span>
        </>
      ) : phase === "error" ? (
        <>
          <span className="min-w-0 flex-1 truncate text-[11px] text-destructive" title={error ?? ""}>
            {error ?? t("update.failed")}
          </span>
          {snapshot.error?.includes("重启失败") && (
            <Button
              variant="outline"
              size="sm"
              className="h-6 px-2.5 text-[10px]"
              onClick={() => void onRelaunch()}
            >
              {t("update.restartNow")}
            </Button>
          )}
          <Button
            variant="outline"
            size="sm"
            className="h-6 px-2.5 text-[10px]"
            onClick={() => void (canRetry ? onDownload() : onCheck())}
          >
            <RefreshCw size={10} />
            {canRetry ? t("update.retry") : t("update.checkAgain")}
          </Button>
        </>
      ) : (
        <>
          <span className="shrink-0 text-[11px] font-medium text-foreground">
            {t("update.available", { version })}
          </span>
          <span className="shrink-0 text-[10px] text-muted-foreground">
            {t("update.current", { version: snapshot.currentVersion })}
          </span>
          {available?.notes && (
            <button
              type="button"
              className="min-w-0 max-w-[42%] truncate text-left text-[10px] text-muted-foreground underline-offset-2 hover:underline"
              title={expanded ? t("update.hideNotes") : t("update.showNotes")}
              onClick={() => setExpanded((v) => !v)}
            >
              {available.notes.replace(/\s+/g, " ")}
            </button>
          )}
          <div className="ml-auto flex shrink-0 items-center gap-1">
            <Button
              variant="ghost"
              size="sm"
              className="h-6 gap-1 px-2 text-[10px]"
              onClick={() => void onDismiss(version)}
            >
              <X size={10} />
              {t("update.later")}
            </Button>
            <Button size="sm" className="h-6 px-2.5 text-[10px]" onClick={() => void onDownload()}>
              <Download size={10} />
              {t("update.updateNow")}
            </Button>
          </div>
        </>
      )}

      {expanded && available?.notes && phase === "available" && (
        <pre className="mt-1 w-full whitespace-pre-wrap break-words rounded-md bg-background/70 p-2 text-[10px] leading-relaxed text-foreground/80">
          {available.notes}
        </pre>
      )}
    </div>
  );
}
