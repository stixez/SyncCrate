import { invoke } from "@tauri-apps/api/core";
import pkg from "../../package.json";
import { demoCompatIssues, demoExtraFolders, demoModIcon, demoModMetas, demoSharedSaves, isDemoMode } from "./demoData";
import type {
  ExtraFolder,
  TrayItem,
  RoomView,
  TrayCcReport,
  SharedSavesView,
  IncomingOffer,
  OutgoingOfferView,
  UpdateReport,
  CompatIssue,
  ChatLog,
  Crew,
  CrewInvite,
  CrewLanHost,
  CrewSet,
  CrewStatus,
  ModMeta,
  FileVersion,
  AutoPullResult,
  AutoBackupConfig,
  BackupInfo,
  ConnectionTestResult,
  FirewallStatus,
  NetworkDiagnostics,
  FileManifest,
  GameDefinition,
  GameInfo,
  InstallResult,
  ModCompatibility,
  ModProfile,
  PeerInfo,
  ProfileComparison,
  Resolution,
  SessionInfo,
  SessionStatus,
  ModPack,
  OpenIntent,
  PackApplyPreview,
  PackApplyResult,
  PackApplyStatus,
  PackComparison,
  PackRevertResult,
  SourceLink,
  SyncFolderPermissions,
  SyncHistoryEntry,
  SyncPlan,
  UndoResult,
  UndoStatus,
} from "./types";

// --- Session ---

export async function startHost(
  name: string,
  usePin?: boolean,
  allowedFolders?: SyncFolderPermissions,
): Promise<SessionInfo> {
  return invoke("start_host", {
    name,
    usePin,
    allowedFolders: allowedFolders ?? null,
  });
}

export async function startJoin(name: string): Promise<PeerInfo[]> {
  return invoke("start_join", { name });
}

export async function connectToPeer(
  peerId: string,
  pin?: string,
): Promise<SessionInfo> {
  return invoke("connect_to_peer", { peerId, pin });
}

export async function disconnect(): Promise<void> {
  return invoke("disconnect");
}

/** Join a host using the join code shown on their screen (addresses + port + PIN). */
export async function connectByCode(code: string, name: string, pin?: string): Promise<SessionInfo> {
  return invoke("connect_by_code", { code, name, pin });
}

/** The host's join code for the current session. */
/** A fresh host PIN (kept for later sessions too); a running session uses it for new joins. */
export async function newHostPin(): Promise<string> {
  return invoke("new_host_pin");
}

export async function getJoinCode(): Promise<string> {
  return invoke("get_join_code");
}

export async function getSessionStatus(): Promise<SessionStatus> {
  return invoke("get_session_status");
}

/** Client only: re-fetch the host's manifest and count files we'd download. */
export async function checkHostUpdates(): Promise<{ files: number; bytes: number }> {
  return invoke("check_host_updates");
}

export async function getCloseToTray(): Promise<boolean> {
  return invoke("get_close_to_tray");
}

export async function setCloseToTray(enabled: boolean): Promise<void> {
  return invoke("set_close_to_tray", { enabled });
}

export async function connectByIp(
  ip: string,
  port: number,
  name: string,
  pin?: string,
): Promise<SessionInfo> {
  return invoke("connect_by_ip", { ip, port, name, pin });
}

export async function disconnectPeer(peerId: string): Promise<void> {
  return invoke("disconnect_peer", { peerId });
}

export type GameArtKind = "cover" | "header" | "hero";

/** Cached Steam art (or the user's custom cover) as a data: URL; null if none. */
export async function getGameArt(gameId: string, kind: GameArtKind): Promise<string | null> {
  return invoke("get_game_art", { gameId, kind });
}

export async function setCustomGameArt(gameId: string, sourcePath: string): Promise<string> {
  return invoke("set_custom_game_art", { gameId, sourcePath });
}

export async function listCustomGameArt(): Promise<string[]> {
  return invoke("list_custom_game_art");
}

export async function clearCustomGameArt(gameId: string): Promise<void> {
  return invoke("clear_custom_game_art", { gameId });
}

export async function getAppVersion(): Promise<string> {
  // Demo mode has no backend; show the real version so screenshots don't say "v...".
  if (isDemoMode()) return pkg.version;
  return invoke("get_app_version");
}

export interface StorageUsage {
  folder: string;
  on_disk: number;
  games: { game: string; backups: number; backup_bytes: number; history_versions: number; history_bytes: number }[];
}

export async function storageUsage(): Promise<StorageUsage> {
  if (isDemoMode()) {
    return {
      folder: "C:/Users/you/AppData/Roaming/synccrate",
      on_disk: 3_870_000_000,
      games: [
        { game: "sims4", backups: 6, backup_bytes: 9_400_000_000, history_versions: 42, history_bytes: 310_000_000 },
        { game: "minecraft_java", backups: 2, backup_bytes: 1_200_000_000, history_versions: 5, history_bytes: 48_000_000 },
      ],
    };
  }
  return invoke("storage_usage");
}

/** Delete a game's file history; returns how many versions went. */
export async function clearFileHistory(gameId: string): Promise<number> {
  return invoke("clear_file_history", { gameId });
}

/** Write the Activity log to a .txt/.log file the user picked. */
export async function saveTextFile(dest: string, content: string): Promise<void> {
  return invoke("save_text_file", { dest, content });
}

export async function getSessionPort(): Promise<number> {
  return invoke("get_session_port");
}

/** Show a file in Explorer/Finder, selected. */
export async function revealFile(path: string): Promise<void> {
  return invoke("reveal_file", { path });
}

export async function setSessionPort(port: number): Promise<void> {
  return invoke("set_session_port", { port });
}

export async function checkPortAvailable(port: number): Promise<boolean> {
  return invoke("check_port_available", { port });
}

// --- Files & Games ---

export async function scanFiles(
  game?: string,
  quick?: boolean,
): Promise<FileManifest> {
  return invoke("scan_files", { game: game ?? null, quick: quick ?? true });
}

export async function getGamePath(game: string): Promise<string> {
  return invoke("get_game_path", { game });
}

/** Rejects with a message starting with GAME_PATH_NEEDS_CONFIRMATION when the
 *  folder has none of the game's expected subfolders; retry with `force`. */
export async function setGamePath(game: string, path: string, force?: boolean): Promise<void> {
  return invoke("set_game_path", { game, path, force: force ?? null });
}

export const GAME_PATH_NEEDS_CONFIRMATION = "NEEDS_CONFIRMATION:";

/** Games whose saved folder is missing right now (e.g. unplugged drive). */
export async function getUnavailableGamePaths(): Promise<string[]> {
  if (isDemoMode()) return [];
  return invoke("get_unavailable_game_paths");
}

export async function getActiveGame(): Promise<string> {
  return invoke("get_active_game");
}

export async function setActiveGame(game: string): Promise<void> {
  return invoke("set_active_game", { game });
}

export async function getAllGamePaths(): Promise<Record<string, string | null>> {
  return invoke("get_all_game_paths");
}

/** The OS account name, cleaned like the name field (a first-run default). */
export async function defaultDisplayName(): Promise<string> {
  return invoke("default_display_name");
}

export async function openFolder(path: string): Promise<void> {
  return invoke("open_folder", { path });
}

/** Refused unless `gameId` is the backend's active game. */
export async function toggleMod(
  gameId: string,
  relativePath: string,
  enabled: boolean,
): Promise<string> {
  return invoke("toggle_mod", { gameId, relativePath, enabled });
}

export interface BisectUnit {
  name: string;
  files: string[];
}

export interface BisectView {
  round: number;
  rounds_left: number;
  total: number;
  suspects: number;
  off: number;
  culprit: BisectUnit | null;
  started_at: number;
  errors: string[];
}

/** The running "find a broken mod" search for a game, if any. */
/** Whether "Play" can start this game (Steam install, or The Sims 4's exe). */
/** A saved profile as a modpack (for "Apply this loadout"). */
export async function profileAsPack(id: string): Promise<ModPack> {
  return invoke("profile_as_pack", { id });
}

/** Always skip `path` for this game (or stop). Returns the game's list. */
export async function setAlwaysSkip(gameId: string, path: string, skip: boolean): Promise<string[]> {
  return invoke("set_always_skip", { gameId, path, skip });
}

/** Whether "Play" can start this game (Steam install, or The Sims 4's exe). */
export async function canLaunchGame(gameId: string): Promise<boolean> {
  return invoke("can_launch_game", { gameId });
}
export async function launchGame(gameId: string): Promise<void> {
  return invoke("launch_game", { gameId });
}

/** The running "find a broken mod" search for a game, if any. */
export async function bisectStatus(gameId: string): Promise<BisectView | null> {
  return invoke("bisect_status", { gameId });
}
export async function bisectStart(gameId: string): Promise<BisectView> {
  return invoke("bisect_start", { gameId });
}
export async function bisectAnswer(gameId: string, stillBroken: boolean): Promise<BisectView> {
  return invoke("bisect_answer", { gameId, stillBroken });
}
export async function bisectStop(gameId: string, keepCulpritOff: boolean): Promise<BisectView> {
  return invoke("bisect_stop", { gameId, keepCulpritOff });
}

export interface ToggleOutcome {
  path: string;
  /** Where the file is now (the same path if it was already in that state). */
  new_path: string | null;
  error: string | null;
}

/** `toggleMod` for many files in one call. */
export async function toggleMods(gameId: string, paths: string[], enabled: boolean): Promise<ToggleOutcome[]> {
  return invoke("toggle_mods", { gameId, paths, enabled });
}

// --- Game Registry & Library ---

export async function getGameRegistryCmd(): Promise<GameDefinition[]> {
  return invoke("get_game_registry");
}

export async function getUserLibrary(): Promise<string[]> {
  return invoke("get_user_library");
}

export async function addToLibrary(gameId: string): Promise<void> {
  return invoke("add_to_library", { gameId });
}

export async function removeFromLibrary(gameId: string): Promise<void> {
  return invoke("remove_from_library", { gameId });
}

export async function detectInstalledGames(): Promise<Record<string, string>> {
  return invoke("detect_installed_games");
}

/** Ids of games actually installed (not just a leftover mods/saves folder). */
export async function getInstalledGames(): Promise<string[]> {
  return invoke("get_installed_games");
}

// --- Sync ---

export async function computeSyncPlan(peerId?: string): Promise<SyncPlan> {
  return invoke("compute_sync_plan", { peerId });
}

export async function executeSync(peerId?: string): Promise<void> {
  return invoke("execute_sync", { peerId });
}

export async function resolveConflict(
  path: string,
  resolution: Resolution,
  peerId?: string,
): Promise<SyncPlan> {
  return invoke("resolve_conflict", { path, resolution, peerId });
}

export async function resolveAllConflicts(
  strategy: string,
  peerId?: string,
): Promise<SyncPlan> {
  return invoke("resolve_all_conflicts", { strategy, peerId });
}

export async function updateSyncSelection(
  peerId: string,
  excludedPaths: string[],
): Promise<SyncPlan> {
  return invoke("update_sync_selection", { peerId, excludedPaths });
}

export async function setExcludePatterns(patterns: string[]): Promise<void> {
  return invoke("set_exclude_patterns", { patterns });
}

export async function getExcludePatterns(): Promise<string[]> {
  return invoke("get_exclude_patterns");
}

// --- Profiles ---

export async function listProfiles(): Promise<ModProfile[]> {
  return invoke("list_profiles");
}

export async function saveProfile(
  name: string,
  desc: string,
  icon: string,
  game?: string,
): Promise<ModProfile> {
  return invoke("save_profile", { name, desc, icon, game: game ?? null });
}

export async function loadProfile(id: string): Promise<ProfileComparison> {
  return invoke("load_profile", { id });
}

export async function exportProfile(
  id: string,
  dest: string,
): Promise<void> {
  return invoke("export_profile", { id, dest });
}

export async function importProfile(path: string): Promise<ModProfile> {
  return invoke("import_profile", { path });
}

export async function deleteProfile(id: string): Promise<void> {
  return invoke("delete_profile", { id });
}

// --- Tags ---

export async function getPredefinedTags(): Promise<string[]> {
  return invoke("get_predefined_tags");
}

export async function getModTags(gameId: string): Promise<Record<string, string[]>> {
  return invoke("get_mod_tags", { gameId });
}

export async function setModTags(
  gameId: string,
  path: string,
  tags: string[],
): Promise<void> {
  return invoke("set_mod_tags", { gameId, path, tags });
}

export async function bulkSetTags(
  gameId: string,
  paths: string[],
  tags: string[],
): Promise<void> {
  return invoke("bulk_set_tags", { gameId, paths, tags });
}

// --- Install ---

export async function installModFiles(
  filePaths: string[],
  game?: string,
): Promise<InstallResult[]> {
  return invoke("install_mod_files", { filePaths, game: game ?? null });
}

export async function confirmInstallDuplicate(
  source: string,
  strategy: "overwrite" | "rename",
  game?: string,
): Promise<InstallResult> {
  return invoke("confirm_install_duplicate", {
    source,
    strategy,
    game: game ?? null,
  });
}

// --- Backup ---

export async function createBackup(
  label: string,
  game?: string,
): Promise<BackupInfo> {
  return invoke("create_backup", { label, game: game ?? null });
}

export async function listBackups(): Promise<BackupInfo[]> {
  return invoke("list_backups");
}

export async function restoreBackup(id: string, exact = false): Promise<import("./types").RestoreResult> {
  return invoke("restore_backup", { id, exact });
}

export async function deleteBackup(id: string): Promise<void> {
  return invoke("delete_backup", { id });
}

export async function renameBackup(
  id: string,
  label: string,
): Promise<void> {
  return invoke("rename_backup", { id, label });
}

// --- Undo last sync ---

export async function getUndoStatus(game?: string): Promise<UndoStatus | null> {
  return invoke("get_undo_status", { game: game ?? null });
}

export async function undoLastSync(game?: string): Promise<UndoResult> {
  return invoke("undo_last_sync", { game: game ?? null });
}

// --- Modpacks ---

export async function createPack(
  name: string,
  description: string,
  game?: string,
  contentTypes?: string[],
  paths?: string[],
  includeJoinCode = false,
): Promise<ModPack> {
  return invoke("create_pack", {
    game: game ?? null,
    contentTypes: contentTypes ?? null,
    paths: paths ?? null,
    name,
    description,
    includeJoinCode,
  });
}

export async function savePack(pack: ModPack, dest: string): Promise<void> {
  return invoke("save_pack", { pack, dest });
}

export async function packToLink(pack: ModPack): Promise<string> {
  return invoke("pack_to_link", { pack });
}

export async function loadPackFile(path: string): Promise<ModPack> {
  return invoke("load_pack_file", { path });
}

export async function loadPackLink(text: string): Promise<ModPack> {
  return invoke("load_pack_link", { text });
}

// Session chat

export async function getChat(): Promise<ChatLog> {
  if (isDemoMode()) return { messages: [], outbox: [], available: false };
  return invoke("get_chat");
}

export async function sendChat(text: string): Promise<ChatLog> {
  return invoke("send_chat", { text });
}

// Crews

export async function listCrews(): Promise<Crew[]> {
  if (isDemoMode()) return [];
  return invoke("list_crews");
}

export async function getLocalNodeId(): Promise<string> {
  return invoke("get_local_node_id");
}

export async function createCrew(name: string, myName: string): Promise<Crew> {
  return invoke("create_crew", { name, myName });
}

export async function renameCrew(id: string, name: string): Promise<Crew> {
  return invoke("rename_crew", { id, name });
}

export async function leaveCrew(id: string): Promise<void> {
  return invoke("leave_crew", { id });
}

export async function crewInviteLink(id: string, myName: string): Promise<string> {
  return invoke("crew_invite_link", { id, myName });
}

export async function previewCrewInvite(text: string): Promise<CrewInvite> {
  return invoke("preview_crew_invite", { text });
}

export async function joinCrew(invite: CrewInvite, myName: string): Promise<Crew> {
  return invoke("join_crew", { invite, myName });
}

export async function setCrewMemberRemoved(crewId: string, nodeId: string, removed: boolean): Promise<Crew> {
  return invoke("set_crew_member_removed", { crewId, nodeId, removed });
}

export async function publishCrewSet(crewId: string, contentTypes: string[] | undefined, myName: string): Promise<CrewSet> {
  return invoke("publish_crew_set", { crewId, contentTypes, myName });
}

export async function crewStatus(crewId: string): Promise<CrewStatus> {
  return invoke("crew_status", { crewId });
}

export async function scanCrewHosts(): Promise<CrewLanHost[]> {
  return invoke("scan_crew_hosts");
}

/** Returns immediately; the outcome arrives via peer-connected / connection-failed. */
export async function connectCrew(crewId: string, nodeId: string | undefined, name: string, pin?: string): Promise<SessionInfo> {
  return invoke("connect_crew", { crewId, nodeId, name, pin });
}

/** Names, versions, authors and icons from mods' own metadata files (active game only). */
export async function getModMetadata(game: string): Promise<ModMeta[]> {
  if (isDemoMode()) return demoModMetas(game);
  return invoke("get_mod_metadata", { game });
}

/** Ask Modrinth / Thunderstore / SMAPI / CurseForge for newer versions (only on the user's click). */
export async function checkModUpdates(game: string): Promise<UpdateReport> {
  return invoke("check_mod_updates", { game });
}

/** Drop the CurseForge logo links the last check left in the backend (the Content page closed). */
export async function forgetCurseforgeResults(): Promise<void> {
  if (isDemoMode()) return;
  return invoke("forget_curseforge_results");
}

/** What Discord shows on the user's profile; null clears it (src-tauri/src/discord.rs). */
export interface DiscordPresence {
  details: string;
  state: string;
  start: number | null;
}

export async function setDiscordPresence(presence: DiscordPresence | null): Promise<void> {
  if (isDemoMode()) return;
  return invoke("set_discord_presence", { presence });
}

export async function getModIcon(key: string): Promise<string | null> {
  if (isDemoMode()) return demoModIcon(key);
  return invoke("get_mod_icon", { key });
}

/** Previous versions of files syncs replaced or deleted, newest first. */
export async function listFileHistory(game: string, path?: string): Promise<FileVersion[]> {
  if (isDemoMode()) return [];
  return invoke("list_file_history", { game, path });
}

export async function restoreFileVersion(game: string, id: string): Promise<FileVersion> {
  return invoke("restore_file_version", { game, id });
}

export async function getKeepFileHistory(): Promise<boolean> {
  return invoke("get_keep_file_history");
}

export async function setKeepFileHistory(enabled: boolean): Promise<void> {
  return invoke("set_keep_file_history", { enabled });
}

/** "Stay in sync": pull the host's new, non-script files (never replaces or deletes). */
export async function autoPull(): Promise<AutoPullResult> {
  return invoke("auto_pull");
}

/** Library games hidden from the sidebar (still configured). */
export async function getHiddenGames(): Promise<string[]> {
  if (isDemoMode()) return [];
  return invoke("get_hidden_games");
}

export async function setGameHidden(gameId: string, hidden: boolean): Promise<string[]> {
  return invoke("set_game_hidden", { gameId, hidden });
}

/** This PC's Steam Workshop subscriptions for the game, named where the mod says
 * (`names: false` skips reading each mod's info when only the ids matter). */
export async function getWorkshopItems(game: string, names = true): Promise<import("./types").WorkshopItem[]> {
  if (isDemoMode()) return [];
  return invoke("get_workshop_items", { game, names });
}

/** Friend side: tell the host our Workshop subscriptions again (after subscribing). */
export async function shareWorkshopItems(): Promise<void> {
  if (isDemoMode()) return;
  return invoke("share_workshop_items");
}

/** Opens a Workshop item's page in the Steam app. */
export async function openWorkshopItem(id: string): Promise<void> {
  return invoke("open_workshop_item", { id });
}

/** Problems that stop the active game's mods from loading (missing loader, Sims 4 settings/placement). */
export async function checkCompat(game: string): Promise<CompatIssue[]> {
  if (isDemoMode()) return demoCompatIssues(game);
  return invoke("check_compat", { game });
}

/** Resolves to what was done (for the toast), or null for a plain "fixed". */
export async function fixCompatIssue(game: string, fix: string): Promise<string | null> {
  return invoke("fix_compat_issue", { game, fix });
}

// Offers: friends propose files, the host accepts (src-tauri/src/offers.rs)

export async function offerFiles(paths: string[]): Promise<OutgoingOfferView["offer"]> {
  return invoke("offer_files", { paths });
}

export async function cancelOffer(): Promise<void> {
  return invoke("cancel_offer");
}

export async function getOutgoingOffer(): Promise<OutgoingOfferView> {
  if (isDemoMode()) return { available: false, offer: null };
  return invoke("get_outgoing_offer");
}

export async function getSharedSaves(game: string): Promise<SharedSavesView> {
  if (isDemoMode()) return demoSharedSaves(game);
  return invoke("get_shared_saves", { game });
}

export async function shareSave(crew: string, game: string, unit: string): Promise<void> {
  return invoke("share_save", { crew, game, unit });
}

export async function unshareSave(crew: string, game: string, unit: string): Promise<void> {
  return invoke("unshare_save", { crew, game, unit });
}

export async function setSavePlaying(crew: string, game: string, unit: string, playing: boolean): Promise<void> {
  return invoke("set_save_playing", { crew, game, unit, playing });
}

export async function takeOverSave(crew: string, game: string, unit: string): Promise<void> {
  return invoke("take_over_save", { crew, game, unit });
}

/** Resolves to how many files were downloaded. */
export async function takeSave(crew: string, game: string, unit: string): Promise<number> {
  return invoke("take_save", { crew, game, unit });
}

export async function giveSave(crew: string, game: string, unit: string): Promise<void> {
  return invoke("give_save", { crew, game, unit });
}

// "Share as a link": mods the host points friends to the creator for instead
// of copying them (src-tauri/src/source_links.rs). Demo mode keeps them in memory.
const demoLinks = new Map<string, SourceLink[]>();

export async function getSourceLinks(game: string): Promise<SourceLink[]> {
  if (isDemoMode()) return demoLinks.get(game) ?? [];
  return invoke("get_source_links", { game });
}

/** Adds the link, or replaces the one with the same prefix. Resolves to the game's links. */
export async function setSourceLink(game: string, prefix: string, url: string, label: string | null): Promise<SourceLink[]> {
  if (isDemoMode()) {
    if (!/^https:\/\/\S+$/i.test(url.trim())) throw "Use a full https:// link (up to 300 characters, no spaces).";
    const rest = (demoLinks.get(game) ?? []).filter((l) => l.prefix.toLowerCase() !== prefix.toLowerCase());
    const links = [...rest, { prefix, url: url.trim(), label }];
    demoLinks.set(game, links);
    return links;
  }
  return invoke("set_source_link", { game, prefix, url, label });
}

export async function removeSourceLink(game: string, prefix: string): Promise<SourceLink[]> {
  if (isDemoMode()) {
    const links = (demoLinks.get(game) ?? []).filter((l) => l.prefix.toLowerCase() !== prefix.toLowerCase());
    demoLinks.set(game, links);
    return links;
  }
  return invoke("remove_source_link", { game, prefix });
}

export async function getExtraFolders(game: string): Promise<ExtraFolder[]> {
  if (isDemoMode()) return demoExtraFolders(game);
  return invoke("get_extra_folders", { game });
}

/** `path: null` goes back to finding the folder automatically. */
export async function setExtraFolder(game: string, ctId: string, path: string | null): Promise<ExtraFolder[]> {
  return invoke("set_extra_folder", { game, ctId, path });
}

/** Where a file of the active game really is (`@<id>/` paths are outside the game folder). */
export async function resolveContentPath(relativePath: string): Promise<string> {
  return invoke("resolve_content_path", { relativePath });
}

/** Host: trust a friend who says they have the newest copy. */
export async function acceptSaveCopy(crew: string, game: string, unit: string): Promise<void> {
  return invoke("accept_save_copy", { crew, game, unit });
}

export async function getIncomingOffers(): Promise<IncomingOffer[]> {
  if (isDemoMode()) return [];
  return invoke("get_incoming_offers");
}

export async function decideOffer(peerId: string, accept: string[], decline: string[]): Promise<IncomingOffer> {
  return invoke("decide_offer", { peerId, accept, decline });
}

/** Drain links/files opened from outside the app (queued by the backend). */
export async function takeOpenIntents(): Promise<OpenIntent[]> {
  return invoke("take_open_intents");
}

export async function comparePack(pack: ModPack): Promise<PackComparison> {
  return invoke("compare_pack", { pack });
}

export async function computePackSyncPlan(pack: ModPack, peerId?: string): Promise<SyncPlan> {
  return invoke("compute_pack_sync_plan", { peerId: peerId ?? null, pack });
}

export async function previewPackApply(pack: ModPack): Promise<PackApplyPreview> {
  return invoke("preview_pack_apply", { pack });
}

/** The disable/re-enable step; refused while pack files are still missing. */
export async function applyPackExact(pack: ModPack, preview: PackApplyPreview): Promise<PackApplyResult> {
  return invoke("apply_pack_exact", { pack, preview });
}

export async function getPackApplyStatus(game?: string): Promise<PackApplyStatus | null> {
  return invoke("get_pack_apply_status", { game: game ?? null });
}

export async function revertPackApply(game?: string): Promise<PackRevertResult> {
  return invoke("revert_pack_apply", { game: game ?? null });
}

// --- Auto-Backup Config ---

export async function getAutoBackupConfig(): Promise<AutoBackupConfig> {
  return invoke("get_auto_backup_config");
}

export async function setAutoBackupConfig(
  beforeSync: boolean,
  scheduled: boolean,
  intervalHours: number,
  maxCount: number,
): Promise<void> {
  return invoke("set_auto_backup_config", {
    beforeSync,
    scheduled,
    intervalHours,
    maxCount,
  });
}

// --- Transfer Speed Limit ---

export async function getTransferSpeedLimit(): Promise<number> {
  return invoke("get_transfer_speed_limit");
}

export async function setTransferSpeedLimit(limit: number): Promise<void> {
  return invoke("set_transfer_speed_limit", { limit });
}

// --- Sync History ---

export async function getSyncHistory(): Promise<SyncHistoryEntry[]> {
  return invoke("get_sync_history");
}

export async function clearSyncHistory(): Promise<void> {
  return invoke("clear_sync_history");
}

/** Median bytes/sec of recent syncs, or null when there is no usable history. */
export async function getTypicalTransferSpeed(): Promise<number | null> {
  return invoke("get_typical_transfer_speed");
}

export async function getClearCacheAfterSync(): Promise<boolean> {
  return invoke("get_clear_cache_after_sync");
}

export async function setClearCacheAfterSync(enabled: boolean): Promise<void> {
  return invoke("set_clear_cache_after_sync", { enabled });
}

// --- Game state ---

export async function checkGameRunning(game?: string): Promise<boolean> {
  return invoke("check_game_running", { game: game ?? null });
}

// --- Packs ---

export async function detectPacks(game?: string): Promise<GameInfo> {
  return invoke("detect_packs", { game: game ?? null });
}

export async function getGameInfo(game?: string): Promise<GameInfo> {
  return invoke("get_game_info", { game: game ?? null });
}

export async function checkCompatibility(
  game?: string,
): Promise<ModCompatibility[]> {
  return invoke("check_compatibility", { game: game ?? null });
}

// --- Network / OS integration ---

export async function getFirewallStatus(): Promise<FirewallStatus> {
  return invoke("get_firewall_status");
}

/** Replaces SyncCrate's Windows Firewall rules with inbound allow rules (one UAC prompt). */
export async function fixFirewall(): Promise<FirewallStatus> {
  return invoke("fix_firewall");
}

export async function isElevated(): Promise<boolean> {
  return invoke("is_elevated");
}

/** Relaunches SyncCrate as administrator and exits this instance. */
export async function restartAsAdmin(): Promise<void> {
  return invoke("restart_as_admin");
}

export async function checkGamePathWritable(): Promise<boolean> {
  return invoke("check_game_path_writable");
}

export async function getNetworkDiagnostics(): Promise<NetworkDiagnostics> {
  return invoke("get_network_diagnostics");
}

export async function testConnection(ip: string, port: number): Promise<ConnectionTestResult> {
  return invoke("test_connection", { ip, port });
}

/** Plain-text report for bug reports; the backend scrubs codes, PINs, IPs,
 * names and the home folder. Nothing leaves the PC. */
export async function diagnosticsReport(
  log: { timestamp: number; level: string; message: string }[],
  stayInSync: boolean,
  discord: boolean,
  names: string[],
): Promise<string> {
  return invoke("diagnostics_report", { log, stayInSync, discord, names });
}

// --- Content maintenance ---

/** Mods still in a legacy `_Disabled/` folder (loaded anyway by The Sims). */
export async function countLegacyDisabled(game?: string): Promise<number> {
  return invoke("count_legacy_disabled", { game: game ?? null });
}

/** Move legacy `_Disabled/<rel>` mods to `<rel>.disabled`. */
export async function migrateLegacyDisabled(game?: string): Promise<import("./types").LegacyMigrationResult> {
  return invoke("migrate_legacy_disabled", { game: game ?? null });
}

/** Hashed scan + groups of identical files. */
export async function findDuplicates(game?: string): Promise<import("./types").DuplicateGroup[]> {
  return invoke("find_duplicates", { game: game ?? null });
}

/** Delete files inside the active game's content folders. `keep` maps each
 *  duplicate being deleted to the copy that stays (re-verified by the backend). */
export async function deleteModFiles(
  gameId: string,
  paths: string[],
  keep?: Record<string, string>,
): Promise<import("./types").DeleteResult> {
  return invoke("delete_mod_files", { gameId, paths, keep: keep ?? null });
}

/** Unix seconds of the last game patch (games with version detection only). */
export async function getGamePatchTime(game?: string): Promise<number | null> {
  return invoke("get_game_patch_time", { game: game ?? null });
}

/** Script mods of the active game older than its last patch. */
export async function getOutdatedScripts(gameId: string): Promise<import("./types").OutdatedScripts> {
  return invoke("get_outdated_scripts", { gameId });
}

/** Stop the running sync after the current file. Resolves false if nothing was syncing. */
export async function cancelSync(): Promise<boolean> {
  return invoke("cancel_sync");
}

export async function listTrayItems(): Promise<TrayItem[]> {
  if (isDemoMode()) return [];
  return invoke("list_tray_items");
}

/** The item's picture as a data: URL, or null when none decodes. */
export async function getTrayThumbnail(key: string): Promise<string | null> {
  return invoke("get_tray_thumbnail", { key });
}

/** CC the items use (all when `keys` is null); `refreshHost` asks the host again. */
export async function checkTrayCc(keys: string[] | null, refreshHost = false): Promise<TrayCcReport> {
  if (isDemoMode()) return { items: [], host: "none" };
  return invoke("check_tray_cc", { keys, refreshHost });
}

/** A sync plan for the host's CC these items are missing; run it like any plan. */
export async function planTrayCc(keys: string[], peerId?: string): Promise<SyncPlan> {
  return invoke("plan_tray_cc", { keys, peerId: peerId ?? null });
}

export async function getRoom(): Promise<RoomView> {
  if (isDemoMode()) return { available: false, party: true, you: "", members: [] };
  return invoke("get_room");
}

export async function getPartyMode(): Promise<boolean> {
  if (isDemoMode()) return true;
  return invoke("get_party_mode");
}

export async function setPartyMode(on: boolean): Promise<void> {
  return invoke("set_party_mode", { on });
}
