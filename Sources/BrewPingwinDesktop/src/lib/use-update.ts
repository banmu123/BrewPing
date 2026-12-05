import { useCallback, useEffect, useState } from "react";
import {
  checkForUpdates,
  dismissUpdate,
  downloadUpdate,
  getUpdateState,
  installUpdate,
  onUpdateState,
  resetUpdate,
  relaunchApp,
  type UpdateSnapshot,
} from "../api/update";

/**
 * 唯一的更新状态消费点。
 *
 * 状态本体在 Rust（`services/update_service.rs`）；这里只做三件事：
 * 挂载时取一次快照、订阅 `update-state-changed` 整体替换、把操作转发成命令。
 * **不要**在组件里自己推导阶段（那会变成第二份状态）。
 */
export function useUpdate() {
  const [snapshot, setSnapshot] = useState<UpdateSnapshot | null>(null);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    void (async () => {
      const initial = await getUpdateState();
      if (disposed) return;
      setSnapshot(initial);
      unlisten = await onUpdateState((next) => {
        if (!disposed) setSnapshot(next);
      });
      if (disposed && unlisten) unlisten();
    })();
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  const check = useCallback(async () => {
    setSnapshot(await checkForUpdates(true));
  }, []);
  const download = useCallback(async () => {
    setSnapshot(await downloadUpdate());
  }, []);
  const install = useCallback(async () => {
    setSnapshot(await installUpdate());
  }, []);
  const dismiss = useCallback(async (version: string) => {
    setSnapshot(await dismissUpdate(version));
  }, []);
  const reset = useCallback(async () => {
    setSnapshot(await resetUpdate());
  }, []);

  return {
    snapshot,
    check,
    download,
    install,
    dismiss,
    reset,
    relaunch: relaunchApp,
    busy:
      snapshot?.phase === "checking" ||
      snapshot?.phase === "downloading" ||
      snapshot?.phase === "installing",
  };
}
