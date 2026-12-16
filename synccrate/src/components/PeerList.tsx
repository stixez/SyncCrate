import { useEffect, useState } from "react";
import { Users, Monitor, X, ChevronDown, ChevronRight, Gamepad2, ArrowUpFromLine, Puzzle } from "lucide-react";
import { useAppStore } from "../stores/useAppStore";
import { formatBytes, formatRelative, plural } from "../lib/utils";
import * as cmd from "../lib/commands";
import { useLogStore } from "../stores/useLogStore";
import { toastError } from "../lib/toast";
import { Badge, LiveDot, Panel, ProgressBar, Toggle, cx } from "./ui";
import { RoomProgressLine, useRoom } from "./RoomProgress";

const PACK_TYPE_LABELS: Record<string, string> = {
  ExpansionPack: "Expansion Packs",
  GamePack: "Game Packs",
  StuffPack: "Stuff Packs",
  Kit: "Kits",
};

/** Host: friends pass files they have on to each other (`crate::room`). */
function PartyToggle() {
  const [on, setOn] = useState<boolean | null>(null);
  useEffect(() => {
    cmd.getPartyMode().then(setOn).catch(() => setOn(true));
  }, []);
  if (on === null) return null;
  return (
    <Toggle
      checked={on}
      onChange={async (v) => {
        setOn(v);
        try {
          await cmd.setPartyMode(v);
        } catch (e) {
          setOn(!v);
          toastError(`Couldn't change Party mode: ${e}`);
        }
      }}
      label={<span className="font-mono text-[11px] uppercase tracking-[0.08em] text-txt-dim">Party mode</span>}
      ariaLabel="Party mode"
      className="items-center"
    />
  );
}

const PARTY_HINT = "Party mode: friends who already have a file pass it on, so you aren't the only one sending. Up to 16 friends can join.";

export default function PeerList() {
  const session = useAppStore((s) => s.session);
  const gameInfo = useAppStore((s) => s.gameInfo);
  const peerDownloadProgress = useAppStore((s) => s.peerDownloadProgress);
  const addLog = useLogStore((s) => s.addLog);
  const [expandedPeer, setExpandedPeer] = useState<string | null>(null);
  const [confirmKick, setConfirmKick] = useState<string | null>(null);

  const isHost = session?.session_type === "Host";
  const room = useRoom();
  const memberFor = (id: string) => room.members.find((m) => m.id === id);

  const handleKick = async (peerId: string, peerName: string) => {
    try {
      await cmd.disconnectPeer(peerId);
      addLog(`Removed ${peerName} from the session`, "info");
    } catch (e) {
      // They left meanwhile: that's what the user wanted anyway.
      if (/not found|No connection for peer/i.test(String(e))) {
        addLog(`${peerName} had already left`, "info");
        return;
      }
      addLog(`Couldn't remove ${peerName}: ${e}`, "error");
      toastError(`Couldn't remove ${peerName}: ${e}`);
    }
  };

  if (!session || session.peers.length === 0) {
    return (
      <Panel label="// Session" title="Who's connected" icon={<Users size={15} className="text-txt-muted" />} actions={isHost ? <span title={PARTY_HINT}><PartyToggle /></span> : undefined}>
        <p className="font-mono text-[11px] text-txt-muted flex items-center gap-2">
          <LiveDot tone="idle" />
          {isHost ? "Nobody has joined yet. Send your join code (above) to a friend and they'll show up here." : "Not connected yet."}
        </p>
      </Panel>
    );
  }

  const localPacks = gameInfo?.installed_packs ?? [];
  const hasLocalPacks = localPacks.length > 0;
  const localPackCodes = new Set(localPacks.map((p) => p.id.code));

  return (
    <Panel
      label="// Session"
      title="Who's connected"
      icon={<Users size={15} className="text-neon" />}
      actions={
        <span className="flex items-center gap-4">
          {isHost && <span title={PARTY_HINT}><PartyToggle /></span>}
          <Badge tone="neon" dot>{session.peers.length} online</Badge>
        </span>
      }
      bodyClassName="px-0! pb-0!"
    >
      <div className="border-t border-border">
        {session.peers.map((peer) => {
          const peerPacks = peer.game_info?.installed_packs ?? [];
          const peerPackCount = peerPacks.length;
          const isExpanded = expandedPeer === peer.id;

          const dlProgress = peerDownloadProgress[peer.id];
          const isDownloading = dlProgress && dlProgress.file;
          const dlPercent = isDownloading && dlProgress.file_bytes_total > 0
            ? Math.round((dlProgress.file_bytes_sent / dlProgress.file_bytes_total) * 100)
            : 0;

          return (
            <div key={peer.id} className="px-5 py-3 border-b border-border last:border-b-0">
              <div className="flex items-center gap-3">
                <div className="w-9 h-9 shrink-0 grid place-items-center border border-line-hi bg-bg">
                  <Monitor size={15} className="text-accent-light" />
                </div>
                <div className="flex-1 min-w-0">
                  <p className="text-sm font-medium truncate flex items-center gap-2">
                    <LiveDot />
                    {peer.name}
                  </p>
                  <p className="font-mono text-[11px] text-txt-muted truncate mt-0.5">
                    {/^[0-9a-f.:]+$/i.test(peer.ip) ? (peer.port > 0 ? `${peer.ip}:${peer.port}` : peer.ip) : `${peer.ip} (via join code)`}
                    {isHost && peer.last_sync && (
                      <span className={cx("ml-2", peer.last_sync.failed > 0 ? "text-status-red" : "text-status-green")}>
                        {peer.last_sync.failed > 0
                          ? `· synced ${peer.last_sync.files}, ${peer.last_sync.failed} failed`
                          : `· synced ${peer.last_sync.files} file${peer.last_sync.files !== 1 ? "s" : ""}`}{" "}
                        {formatRelative(peer.last_sync.at)}
                      </span>
                    )}
                  </p>
                </div>
                {peer.game_info?.game_version && (() => {
                  // A different game patch breaks script mods; it looked the same as a match.
                  const mine = gameInfo?.game_version;
                  const differs = !!mine && mine !== peer.game_info.game_version;
                  return (
                    <Badge tone={differs ? "amber" : "neon"} icon={<Gamepad2 size={10} />} title={differs ? `Different game patch than yours (v${mine}): script mods may break for one of you.` : "Same game version as yours"}>
                      v{peer.game_info.game_version}
                    </Badge>
                  );
                })()}
                {isHost && peer.workshop_missing != null && (peer.workshop_missing > 0 ? (
                  <Badge tone="amber" icon={<Puzzle size={10} />} title={`${peer.name} isn't subscribed to ${peer.workshop_missing} of your Workshop mods. Their Content page lists them with Open in Steam.`}>
                    {peer.workshop_missing} Workshop
                  </Badge>
                ) : (
                  <Badge tone="neon" icon={<Puzzle size={10} />} title="Subscribed to all of your Workshop mods">Workshop ✓</Badge>
                ))}
                <span className="font-mono text-[11px] text-txt-dim tabular whitespace-nowrap">
                  <span className="text-txt">{peer.mod_count}</span> files
                </span>
                {peerPackCount > 0 && (
                  <button
                    onClick={() => setExpandedPeer(isExpanded ? null : peer.id)}
                    aria-expanded={isExpanded}
                    className="font-mono text-[11px] text-txt-dim hover:text-neon flex items-center gap-0.5 transition-colors whitespace-nowrap"
                  >
                    <span className="text-txt">{peerPackCount}</span>&nbsp;packs
                    {isExpanded ? <ChevronDown size={11} /> : <ChevronRight size={11} />}
                  </button>
                )}
                {isHost && confirmKick === peer.id ? (
                  <span className="flex items-center gap-1.5 ml-1">
                    <button onClick={() => { setConfirmKick(null); handleKick(peer.id, peer.name); }} className="h-7 px-2 font-mono text-[10.5px] uppercase tracking-[0.08em] border border-status-red/60 text-status-red hover:bg-status-red/10">
                      Remove
                    </button>
                    <button onClick={() => setConfirmKick(null)} className="h-7 px-2 font-mono text-[10.5px] uppercase tracking-[0.08em] text-txt-muted hover:text-txt">
                      Cancel
                    </button>
                  </span>
                ) : isHost && (
                  <button
                    // One click removed a friend, mid-download even.
                    onClick={() => setConfirmKick(peer.id)}
                    title="Remove from session"
                    aria-label={`Remove ${peer.name} from the session`}
                    className="ml-1 w-7 h-7 grid place-items-center border border-transparent text-txt-muted hover:text-status-red hover:border-status-red/50 hover:bg-status-red/10 transition-colors"
                  >
                    <X size={14} />
                  </button>
                )}
              </div>
              {isHost && isDownloading && (
                <div className="mt-2.5 ml-12">
                  <div className="flex items-center gap-2 font-mono text-[11px] text-txt-dim mb-1.5">
                    <ArrowUpFromLine size={11} className="text-neon shrink-0" />
                    <span className="truncate flex-1" title={dlProgress.file!}>
                      Sending: <span className="text-txt">{dlProgress.file!.split(/[/\\]/).pop()}</span>
                    </span>
                    <span className="shrink-0 tabular">
                      {formatBytes(dlProgress.file_bytes_sent)} / {formatBytes(dlProgress.file_bytes_total)}
                    </span>
                    <span className="shrink-0 text-neon tabular">{dlPercent}%</span>
                  </div>
                  <ProgressBar value={dlPercent} ariaLabel={`${peer.name}'s download`} />
                  {dlProgress.files_sent > 0 && (
                    <p className="font-mono text-[10px] text-txt-muted mt-1">
                      {plural(dlProgress.files_sent, "file")} sent
                    </p>
                  )}
                </div>
              )}
              {isHost && (() => {
                const m = memberFor(peer.id);
                return m?.progress && m.progress.phase !== "idle" ? <RoomProgressLine member={m} className="mt-2 ml-12" /> : null;
              })()}
              {isHost && !isDownloading && dlProgress && dlProgress.files_sent > 0 && (
                <div className="mt-2 ml-12 flex items-center gap-2 font-mono text-[11px] text-txt-dim">
                  <ArrowUpFromLine size={11} className="text-status-green" />
                  <span>{plural(dlProgress.files_sent, "file")} sent</span>
                </div>
              )}
              {isExpanded && peerPackCount > 0 && (
                <div className="mt-3 ml-12 space-y-2.5">
                  {!hasLocalPacks && (
                    <p className="font-mono text-[10.5px] text-txt-muted">
                      Detect your packs on the Dashboard to compare
                    </p>
                  )}
                  {Object.entries(
                    peerPacks.reduce<Record<string, typeof peerPacks>>((acc, p) => {
                      const key = p.id.pack_type;
                      if (!acc[key]) acc[key] = [];
                      acc[key].push(p);
                      return acc;
                    }, {})
                  ).map(([type, packs]) => (
                    <div key={type}>
                      <p className="hud-label mb-1">{PACK_TYPE_LABELS[type] ?? type}</p>
                      <div className="flex flex-wrap gap-1">
                        {packs.map((p) => {
                          const youHaveIt = !hasLocalPacks || localPackCodes.has(p.id.code);
                          return (
                            <span
                              key={p.id.code}
                              className={cx(
                                "inline-block px-2 py-0.5 text-[11px] border",
                                youHaveIt
                                  ? "bg-bg border-border text-txt-dim"
                                  : "bg-amber/10 border-amber/40 text-amber",
                              )}
                              title={
                                !hasLocalPacks
                                  ? "Detect your packs to compare"
                                  : youHaveIt
                                    ? "You have this pack"
                                    : "You don't have this pack"
                              }
                            >
                              {p.name}
                            </span>
                          );
                        })}
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </div>
          );
        })}
        {!isHost && room.available && room.members.length > 0 && (
          <div className="border-t border-border px-5 py-3">
            <p className="hud-label mb-2">{`// Room · ${plural(room.members.length, "friend")}${room.party ? " · Party mode" : ""}`}</p>
            <ul className="flex flex-col gap-2.5">
              {room.members.map((m) => (
                <li key={m.id} className="min-w-0">
                  <p className="text-sm truncate flex items-center gap-2">
                    {m.name}
                    {m.id === room.you && <Badge tone="neutral">You</Badge>}
                  </p>
                  <RoomProgressLine member={m} className="mt-1" />
                </li>
              ))}
            </ul>
          </div>
        )}
      </div>
    </Panel>
  );
}
