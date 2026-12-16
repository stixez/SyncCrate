import { useEffect, useRef, useState } from "react";
import { useAppStore } from "../stores/useAppStore";
import * as cmd from "../lib/commands";
import { formatBytes, plural } from "../lib/utils";
import type { RoomMember, RoomView } from "../lib/types";
import { ProgressBar, cx } from "./ui";

const EMPTY: RoomView = { available: false, party: false, you: "", members: [] };

/**
 * The room (`crate::room`), refetched when the backend says it changed. A
 * host with many friends gets several reports a second, so refetches are
 * spaced out; the last change always lands.
 */
export function useRoom(): RoomView {
  const version = useAppStore((s) => s.roomVersion);
  const session = useAppStore((s) => s.session);
  const [room, setRoom] = useState<RoomView>(EMPTY);
  const last = useRef(0);
  // A newer change must not throw away a fetch still on its way (with many
  // friends, changes come faster than a busy backend answers): only an
  // older answer than the newest applied one is dropped, and the session's.
  const seq = useRef(0);
  const applied = useRef(0);
  const session_ = useRef(0);
  const inSession = session?.session_type === "Host" || session?.session_type === "Client";
  const peerCount = session?.peers.length ?? 0;

  useEffect(() => {
    session_.current += 1;
    if (!inSession) setRoom(EMPTY);
  }, [inSession]);

  useEffect(() => {
    if (!inSession) return;
    const wait = Math.max(0, last.current + 500 - Date.now());
    const t = setTimeout(() => {
      last.current = Date.now();
      const mine = ++seq.current;
      const sessionAtStart = session_.current;
      cmd
        .getRoom()
        .then((r) => {
          if (mine < applied.current || sessionAtStart !== session_.current) return;
          applied.current = mine;
          setRoom(r);
        })
        .catch(() => {});
    }, wait);
    // Only the pending timer: a fetch already sent still lands.
    return () => clearTimeout(t);
  }, [version, inSession, peerCount]);
  return room;
}

function formatSpeed(bps: number): string {
  return `${formatBytes(bps)}/s`;
}

/** One friend's sync, in a line: what they're doing, a bar while syncing. */
export function RoomProgressLine({ member, className }: { member: RoomMember; className?: string }) {
  const p = member.progress;
  if (!p) {
    return <p className={cx("font-mono text-[11px] text-txt-muted", className)}>Connected</p>;
  }
  const fromFriends = p.from_friends > 0 ? ` · ${formatBytes(p.from_friends)} from friends` : "";
  if (p.phase === "syncing") {
    const pct = p.bytes_total > 0 ? Math.round((p.bytes_done / p.bytes_total) * 100) : p.files_total > 0 ? Math.round((p.files_done / p.files_total) * 100) : 0;
    return (
      <div className={className}>
        <div className="flex items-center gap-2 font-mono text-[11px] text-txt-dim mb-1.5">
          <span className="flex-1 truncate">
            Syncing <span className="text-txt tabular">{p.files_done}</span> / <span className="tabular">{plural(p.files_total, "file")}</span>
            {fromFriends}
          </span>
          {member.speed > 0 && <span className="shrink-0 tabular">{formatSpeed(member.speed)}</span>}
          <span className="shrink-0 text-neon tabular">{pct}%</span>
        </div>
        <ProgressBar value={pct} ariaLabel={`${member.name}'s sync`} />
      </div>
    );
  }
  if (p.phase === "done") {
    return (
      <p className={cx("font-mono text-[11px] text-status-green", className)}>
        {p.files_total > 0 ? `Up to date · got ${plural(p.files_total, "file")}` : "Up to date"}
        {fromFriends}
      </p>
    );
  }
  if (p.phase === "failed") {
    return (
      <p className={cx("font-mono text-[11px] text-status-red", className)}>
        {`Sync stopped with errors · ${p.files_done} of ${plural(p.files_total, "file")}`}
      </p>
    );
  }
  return <p className={cx("font-mono text-[11px] text-txt-muted", className)}>Connected</p>;
}
