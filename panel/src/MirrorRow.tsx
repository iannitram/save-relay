// The two-cloud mirror row (X9, ADR 0012): one line above the game list saying whether both
// clouds agree, with a Sync now button when the second cloud is behind. App.tsx loads
// `mirror-status` and owns `busy`; a `null` status (no second cloud, or the call failed)
// renders nothing.

import type { MirrorStatus } from "./api.ts";
import { Control } from "./control.tsx";

export type { MirrorStatus };

export interface MirrorRowProps {
  /** The `mirror-status` data, or `null` when there is no second cloud (or the call failed). */
  status: MirrorStatus | null;
  /** True while `mirror-sync` runs: the line says `Syncing` and the button is disabled. */
  busy?: boolean;
  onSync: () => void;
}

/** A service key's display name (the words the panel uses, never the key itself). */
export function serviceLabel(service: string): string {
  switch (service) {
    case "dropbox":
      return "Dropbox";
    case "gdrive":
      return "Google Drive";
    case "nextcloud":
      return "Nextcloud";
    default:
      return service;
  }
}

export function MirrorRow({ status, busy, onSync }: MirrorRowProps) {
  if (status === null) return null;
  const inSync = status.games.every((row) => row.verdict === "in_sync") && status.pending.length === 0;
  if (inSync) {
    return (
      <p className="meta">
        {serviceLabel(status.primary)} and {serviceLabel(status.secondary)} are in sync
      </p>
    );
  }
  const waiting = new Set([
    ...status.pending,
    ...status.games.filter((row) => row.verdict !== "in_sync").map((row) => row.game),
  ]).size;
  const line = busy
    ? "Syncing"
    : `${serviceLabel(status.secondary)} is behind: ${waiting} ${waiting === 1 ? "game" : "games"} waiting`;
  return (
    <div className="mirror-row">
      <p className="meta">{line}</p>
      <Control data-focus="mirror-sync" className="btn" disabled={busy} onClick={onSync}>
        Sync now
      </Control>
    </div>
  );
}
