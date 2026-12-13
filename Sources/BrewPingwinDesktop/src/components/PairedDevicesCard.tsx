import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useI18n } from "../i18n";

type PairedDevice = {
  id: string; name: string; platform: string; createdAt: string;
  lastSeenAt: string; lastAddress: string | null; revokedAt: string | null;
};
type Snapshot = {
  devices: PairedDevice[];
  legacy: { createdAt: string; revokedAt: string | null } | null;
};

export function PairedDevicesCard({ onAccessChanged }: { onAccessChanged?: () => void } = {}) {
  const { t } = useI18n();
  const [snapshot, setSnapshot] = useState<Snapshot | null>(null);
  const [loadError, setLoadError] = useState(false);
  const [actionError, setActionError] = useState(false);
  const [pending, setPending] = useState(false);
  const [confirmation, setConfirmation] = useState<string | null>(null);
  const cancelButton = useRef<HTMLButtonElement>(null);
  const epoch = useRef(0);
  const mounted = useRef(false);
  const busy = useRef(false);

  const refresh = useCallback(async () => {
    const ticket = ++epoch.current;
    try {
      const next = await invoke<Snapshot>("get_paired_devices");
      if (mounted.current && ticket === epoch.current) {
        setSnapshot(next);
        setLoadError(false);
      }
    } catch {
      if (mounted.current && ticket === epoch.current) setLoadError(true);
    }
  }, []);

  useEffect(() => {
    mounted.current = true;
    void refresh();
    const timer = setInterval(() => { if (!busy.current) void refresh(); }, 5000);
    return () => { mounted.current = false; ++epoch.current; clearInterval(timer); };
  }, [refresh]);

  useEffect(() => { if (confirmation) cancelButton.current?.focus(); }, [confirmation]);

  const revoke = async () => {
    const id = confirmation;
    if (busy.current || !id) return;
    busy.current = true;
    setConfirmation(null);
    ++epoch.current; // A pre-mutation response cannot replace the post-revocation snapshot.
    setPending(true);
    setActionError(false);
    try {
      if (id === "all") await invoke("revoke_all_paired_devices");
      else if (!await invoke<boolean>("revoke_paired_device", { id })) throw new Error("not found");
      await refresh();
      onAccessChanged?.();
    } catch {
      if (mounted.current) setActionError(true);
    } finally {
      busy.current = false;
      if (mounted.current) setPending(false);
    }
  };

  return <section className="rounded-lg border border-border bg-card p-3">
    <div className="mb-2 flex items-center justify-between gap-2">
      <h3 className="text-xs font-semibold">{t("devices.title")}</h3>
      <button type="button" disabled={pending} onClick={() => { setActionError(false); void refresh(); }} className="text-xs underline disabled:opacity-50">{t("common.refresh")}</button>
    </div>
    <p className="mb-2 text-xs text-muted-foreground">{t("devices.hint")}</p>
    {(loadError || actionError) && <p role="alert" className="mb-2 text-xs text-red-600">{t("devices.error")}</p>}
    {snapshot && <>
      {snapshot.devices.length === 0 && <p className="text-xs text-muted-foreground">{t("devices.empty")}</p>}
      <ul className="divide-y divide-border">
        {snapshot.devices.map(device => <li key={device.id} className="flex items-start justify-between gap-3 py-2">
          <div className="min-w-0 text-xs">
            <div className="break-words font-medium">{device.name}</div>
            <div className="text-muted-foreground">{device.platform} · {new Date(device.lastSeenAt).toLocaleString()}</div>
          </div>
          {device.revokedAt ? <span className="text-xs text-muted-foreground">{t("devices.revoked")}</span>
            : <button type="button" disabled={pending} onClick={() => setConfirmation(device.id)} className="shrink-0 text-xs underline disabled:opacity-50">{t("devices.revoke")}</button>}
        </li>)}
      </ul>
      {snapshot.legacy && <div className="mt-2 border-t border-border pt-2 text-xs">
        <div className="flex justify-between gap-2"><span>{t("devices.legacy")}</span>
          {snapshot.legacy.revokedAt ? <span>{t("devices.revoked")}</span>
            : <button type="button" disabled={pending} onClick={() => setConfirmation("legacy")} className="underline disabled:opacity-50">{t("devices.revoke")}</button>}
        </div>
        <p className="mt-1 text-muted-foreground">{t("devices.legacyHint")}</p>
      </div>}
      {(snapshot.devices.some(d => !d.revokedAt) || snapshot.legacy && !snapshot.legacy.revokedAt) &&
        <button type="button" disabled={pending} onClick={() => setConfirmation("all")} className="mt-3 text-xs underline disabled:opacity-50">{t("devices.revokeAll")}</button>}
    </>}
    {confirmation && <div role="group" aria-label={t("devices.confirm")} className="mt-3 rounded-md border border-border p-3 text-xs" onKeyDown={event => {
      if (event.key === "Escape") { event.stopPropagation(); setConfirmation(null); }
    }}>
      <strong>{confirmation === "all" ? t("devices.revokeAll") : confirmation === "legacy" ? t("devices.legacy") : snapshot?.devices.find(d => d.id === confirmation)?.name}</strong>
      <p className="mt-1">{t("devices.confirm")}</p>
      {(confirmation === "legacy" || confirmation === "all" && snapshot?.legacy && !snapshot.legacy.revokedAt) && <p className="mt-1">{t("devices.legacyHint")}</p>}
      <div className="mt-2 flex gap-3">
        <button ref={cancelButton} type="button" onClick={() => setConfirmation(null)} className="underline">{t("devices.cancel")}</button>
        <button type="button" onClick={() => void revoke()} className="text-red-600 underline">{t("devices.revoke")}</button>
      </div>
    </div>}
  </section>;
}
