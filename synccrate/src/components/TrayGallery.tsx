import { useEffect, useMemo, useRef, useState } from "react";
import { AlertTriangle, Download, Home, LayoutGrid, Loader2, RefreshCw, Search, Sofa, Users, X } from "lucide-react";
import { useAppStore } from "../stores/useAppStore";
import { useLogStore } from "../stores/useLogStore";
import { Badge, Banner, Button, EmptyState, Input, Panel, SectionHeader, cx } from "./ui";
import * as cmd from "../lib/commands";
import { toastError } from "../lib/toast";
import { friendlyError } from "../lib/errors";
import { fileName, formatBytes, formatDate, plural } from "../lib/utils";
import type { HostCc, TrayCcView, TrayItem } from "../lib/types";

type Kind = "all" | "household" | "lot" | "room";

const KINDS: { id: Kind; label: string }[] = [
  { id: "all", label: "All" },
  { id: "household", label: "Households" },
  { id: "lot", label: "Lots" },
  { id: "room", label: "Rooms" },
];

const KIND_LABEL: Record<string, string> = { household: "Household", lot: "Lot", room: "Room" };

function KindIcon({ kind, size }: { kind: TrayItem["kind"]; size: number }) {
  if (kind === "household") return <Users size={size} />;
  if (kind === "room") return <Sofa size={size} />;
  return <Home size={size} />;
}

/** The picture loads once the card scrolls into view: a big Tray holds hundreds. */
function useThumbnail(item: TrayItem) {
  const ref = useRef<HTMLSpanElement>(null);
  const [url, setUrl] = useState<string | null>(null);
  useEffect(() => {
    const el = ref.current;
    if (!el || !item.has_thumbnail) return;
    let cancelled = false;
    const io = new IntersectionObserver((entries) => {
      if (!entries.some((e) => e.isIntersecting)) return;
      io.disconnect();
      cmd.getTrayThumbnail(item.key).then((u) => !cancelled && setUrl(u)).catch(() => {});
    });
    io.observe(el);
    return () => {
      cancelled = true;
      io.disconnect();
    };
  }, [item.key, item.has_thumbnail]);
  return { ref, url };
}

function Card({ item, cc, checking, selected, onSelect }: { item: TrayItem; cc?: TrayCcView; checking: boolean; selected: boolean; onSelect: () => void }) {
  const { ref, url } = useThumbnail(item);
  const missing = cc?.from_host.length ?? 0;
  return (
    <button
      type="button"
      onClick={onSelect}
      aria-pressed={selected}
      className={cx("group flex flex-col text-left border bg-bg-2 transition-colors min-w-0", selected ? "border-neon bg-neon/6" : "border-border hover:border-neon/60")}
    >
      <span ref={ref} className="relative grid place-items-center aspect-[3/2] overflow-hidden bg-bg border-b border-border">
        {url ? (
          <img src={url} alt="" className="w-full h-full object-cover" draggable={false} />
        ) : (
          <span className="grid place-items-center w-12 h-12 border border-line-hi text-txt-dim">
            <KindIcon kind={item.kind} size={22} />
          </span>
        )}
        {missing > 0 && (
          <span className="absolute top-1.5 right-1.5">
            <Badge tone="amber" title="CC the host has that you don't">{`${missing} missing`}</Badge>
          </span>
        )}
      </span>
      <span className="flex flex-col gap-1 px-2 py-1.5 min-w-0">
        <span className="text-[12px] leading-tight font-medium truncate text-txt">{item.name || "Unnamed"}</span>
        <span className="flex items-center justify-between gap-2 font-mono text-[10px] text-txt-muted tabular">
          <span>{item.kind ? KIND_LABEL[item.kind] : "Item"}</span>
          <span>{cc ? plural(cc.used.length, "CC file") : checking ? "Checking..." : ""}</span>
        </span>
      </span>
    </button>
  );
}

function hostLine(host: HostCc | null, hosting: boolean): { tone: "info" | "warn"; title: string; body?: string } | null {
  // Null: the first check is still running (it can wait on the host).
  if (!host) return null;
  if (host === "none" && hosting) return { tone: "info", title: "You're hosting: friends who join can get the CC their Tray items are missing from you.", body: "Here you see the CC from your own Mods folder that each item uses." };
  if (host === "none") return { tone: "info", title: "Join a host to see which missing CC they can send you.", body: "Without a host, this shows the CC from your own Mods folder that each item uses." };
  if (host === "unsupported") return { tone: "warn", title: "The host's SyncCrate is too old to check Tray items.", body: "Ask them to update to 0.9 or newer." };
  if ("failed" in host) return { tone: "warn", title: "Couldn't get the host's CC list.", body: host.failed.message };
  return null;
}

/**
 * Sims 4 Tray: saved households, lots and rooms, the CC each uses, and the
 * host's CC for what's missing. Downloads become a normal sync plan
 * (reviewed on the Dashboard), like a modpack's "Get missing files".
 */
export default function TrayGallery() {
  const session = useAppStore((s) => s.session);
  const manifest = useAppStore((s) => s.manifest);
  const setSyncPlan = useAppStore((s) => s.setSyncPlan);
  const setPage = useAppStore((s) => s.setPage);
  const addLog = useLogStore((s) => s.addLog);

  const [items, setItems] = useState<TrayItem[] | null>(null);
  const [cc, setCc] = useState<Map<string, TrayCcView>>(new Map());
  const [host, setHost] = useState<HostCc | null>(null);
  const [checking, setChecking] = useState(false);
  const [planning, setPlanning] = useState(false);
  const [kind, setKind] = useState<Kind>("all");
  const [query, setQuery] = useState("");
  const [selectedKey, setSelectedKey] = useState<string | null>(null);
  const isClient = session?.session_type === "Client";
  const isHost = session?.session_type === "Host";
  // Checks overlap (a rescan lands while "Check again" runs): only the
  // newest one's answer counts, and only it stops the spinner.
  const checkSeq = useRef(0);

  const check = async (refreshHost: boolean) => {
    const seq = ++checkSeq.current;
    setChecking(true);
    try {
      const report = await cmd.checkTrayCc(null, refreshHost);
      if (seq !== checkSeq.current) return;
      setCc(new Map(report.items.map((i) => [i.key, i])));
      setHost(report.host);
    } catch (e) {
      if (seq === checkSeq.current) toastError(`Couldn't check the CC: ${friendlyError(e)}`);
    } finally {
      if (seq === checkSeq.current) setChecking(false);
    }
  };

  // Rescans hand over a new manifest (same files keep the same object). A
  // sync rescans several times in a row, and each check re-reads every Tray
  // item, so wait for them to settle.
  useEffect(() => {
    let cancelled = false;
    const t = setTimeout(
      () =>
        cmd
          .listTrayItems()
          .then((list) => {
            if (cancelled) return;
            setItems(list);
            if (list.length) check(false);
          })
          .catch((e) => !cancelled && (setItems([]), toastError(`Couldn't read the Tray folder: ${friendlyError(e)}`))),
      items === null ? 0 : 1500,
    );
    return () => {
      cancelled = true;
      clearTimeout(t);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [manifest, isClient]);

  const shown = useMemo(() => {
    const q = query.trim().toLowerCase();
    return (items ?? []).filter((i) => (kind === "all" || i.kind === kind) && (!q || i.name.toLowerCase().includes(q)));
  }, [items, kind, query]);
  const selected = items?.find((i) => i.key === selectedKey) ?? null;
  const selectedCc = selected ? cc.get(selected.key) : undefined;
  const missingAll = useMemo(() => [...cc.values()].filter((v) => v.from_host.length > 0), [cc]);
  const missingFiles = useMemo(() => new Set(missingAll.flatMap((v) => v.from_host)).size, [missingAll]);

  const getFromHost = async (keys: string[], label: string) => {
    setPlanning(true);
    try {
      const plan = await cmd.planTrayCc(keys);
      setSyncPlan(plan);
      const unavailable = plan.pack_unavailable?.length ?? 0;
      addLog(`CC for ${label}: ${plural(plan.actions.length, "file")} to sync${unavailable ? `, ${unavailable} unavailable from this host` : ""}`, "info");
      setPage("dashboard");
    } catch (e) {
      toastError(`Couldn't prepare the sync: ${friendlyError(e)}`);
    } finally {
      setPlanning(false);
    }
  };

  const banner = hostLine(host, isHost);

  return (
    <div className="space-y-5">
      <SectionHeader
        label={<><b>// Sims 4</b> &nbsp;saved households, lots and rooms</>}
        title={<>Tray <span className="text-neon">gallery</span></>}
        description="See the CC each saved item uses. When you're joined to a host, SyncCrate finds the CC they have that you're missing, so a friend's lot or Sim shows up right."
        actions={
          <>
            {isClient && missingFiles > 0 && (
              <Button variant="primary" icon={planning ? <Loader2 size={14} className="animate-spin" /> : <Download size={14} />} disabled={planning} onClick={() => getFromHost(missingAll.map((v) => v.key), plural(missingAll.length, "Tray item"))}>
                {`Get ${plural(missingFiles, "missing file")}`}
              </Button>
            )}
            <Button icon={<RefreshCw size={14} className={checking ? "animate-spin" : undefined} />} disabled={checking || !items?.length} onClick={() => check(true)}>
              Check again
            </Button>
          </>
        }
      />

      {items && items.length > 0 && banner && (
        <Banner tone={banner.tone} icon={<AlertTriangle size={14} />} title={banner.title}>
          {banner.body && <p className="text-xs">{banner.body}</p>}
        </Banner>
      )}

      {items === null ? (
        <Banner tone="info" icon={<Loader2 size={14} className="animate-spin" />} title="Reading your Tray folder..." />
      ) : items.length === 0 ? (
        <EmptyState
          icon={<LayoutGrid size={18} />}
          label="// Tray is empty"
          title="No saved households, lots or rooms"
          description="Save something to your Library in the game (or sync a friend's Tray folder) and it shows up here."
        />
      ) : (
        <>
          <div className="flex items-center gap-2 flex-wrap">
            {KINDS.map((k) => (
              <button
                key={k.id}
                type="button"
                onClick={() => setKind(k.id)}
                aria-pressed={kind === k.id}
                className={cx("tag", kind === k.id ? "text-neon border-neon/60" : "text-txt-muted hover:text-txt")}
              >
                {k.label}
              </button>
            ))}
            <div className="ml-auto w-56">
              <Input size="sm" icon={<Search size={13} />} placeholder="Search by name" value={query} onChange={(e) => setQuery(e.target.value)} aria-label="Search Tray items" />
            </div>
          </div>

          <div className={cx("grid gap-5", selected && "lg:grid-cols-[minmax(0,1fr)_340px]")}>
            <div className="grid gap-2.5 grid-cols-[repeat(auto-fill,minmax(170px,1fr))] content-start">
              {shown.map((item) => (
                <Card key={item.key} item={item} cc={cc.get(item.key)} checking={checking} selected={item.key === selectedKey} onSelect={() => setSelectedKey(item.key === selectedKey ? null : item.key)} />
              ))}
              {shown.length === 0 && <p className="text-sm text-txt-dim">Nothing matches.</p>}
            </div>

            {selected && (
              <Panel
                title={selected.name || "Unnamed"}
                label={`// ${selected.kind ? KIND_LABEL[selected.kind] : "Item"}`}
                actions={
                  <button type="button" onClick={() => setSelectedKey(null)} className="p-1 text-txt-muted hover:text-txt" aria-label="Close details">
                    <X size={14} />
                  </button>
                }
                className="self-start lg:sticky lg:top-4"
              >
                <div className="flex flex-col gap-4 text-sm">
                  {selected.description && <p className="text-txt-dim whitespace-pre-line break-words">{selected.description}</p>}
                  <p className="font-mono text-[11px] text-txt-muted">
                    {formatBytes(selected.size)} · saved {formatDate(selected.modified)}
                  </p>
                  {!selectedCc ? (
                    <p className="text-txt-dim">{checking ? "Checking the CC..." : "Not checked yet."}</p>
                  ) : (
                    <>
                      {selectedCc.from_host.length > 0 && (
                        <div className="flex flex-col gap-2">
                          <p className="hud-label">{`// Missing, the host has it (${selectedCc.from_host.length})`}</p>
                          <ul className="flex flex-col gap-0.5">
                            {selectedCc.from_host.map((p) => (
                              <li key={p} className="font-mono text-[11px] text-amber truncate" title={p}>{fileName(p)}</li>
                            ))}
                          </ul>
                          <Button size="sm" variant="primary" icon={<Download size={13} />} disabled={planning || !isClient} onClick={() => getFromHost([selected.key], `"${selected.name}"`)}>
                            {`Get ${plural(selectedCc.from_host.length, "file")} from the host`}
                          </Button>
                        </div>
                      )}
                      <div className="flex flex-col gap-2">
                        <p className="hud-label">{`// CC you have (${selectedCc.used.length})`}</p>
                        {selectedCc.used.length === 0 ? (
                          <p className="text-txt-dim text-xs">None found. It may use only game content, or CC nobody here has.</p>
                        ) : (
                          <ul className="flex flex-col gap-0.5 max-h-72 overflow-y-auto">
                            {selectedCc.used.map((f) => (
                              <li key={f.path} className={cx("font-mono text-[11px] truncate", f.disabled ? "text-txt-muted" : "text-txt-dim")} title={f.path}>
                                {fileName(f.path).replace(/\.disabled$/i, "")}
                                {f.disabled && " (off)"}
                              </li>
                            ))}
                          </ul>
                        )}
                      </div>
                      <p className="text-[11px] text-txt-muted">Default replacements can show up here too: they reuse the game's own ids.</p>
                    </>
                  )}
                </div>
              </Panel>
            )}
          </div>
        </>
      )}
    </div>
  );
}
