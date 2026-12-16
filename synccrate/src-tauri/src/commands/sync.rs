use crate::event_sink::{self, Events};
use crate::commands::undo::{RecordedFile, SyncRecord};
use crate::network::transfer;
use crate::state::{AppState, ConflictPair, FileInfo, ReplaceTarget, Resolution, SyncAction, SyncPlan};
use crate::sync::diff;
use crate::utils;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct SyncCheckpoint {
    game: String,
    peer_id: String,
    plan_hash: String,
    completed_files: Vec<String>,
    total_files: u64,
    total_bytes: u64,
    started_at: u64,
}

/// Set by `cancel_sync`; checked between files in `run_sync`. Only one sync
/// runs at a time in practice (clients pull from a single host).
pub(crate) static CANCEL_SYNC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether Cancel was clicked, without consuming it (`run_sync` does that
/// between files).
pub(crate) fn cancel_requested() -> bool {
    CANCEL_SYNC.load(std::sync::atomic::Ordering::SeqCst)
}

/// Ask the running sync to stop after the current file. Never interrupts a
/// file the host is sending (the peer stream must stay in sync); downloads
/// from friends in Party mode stop at once (their own streams), and files
/// not started yet are skipped. The resume checkpoint is kept so the next
/// sync continues where this one stopped.
#[tauri::command]
pub async fn cancel_sync(state: tauri::State<'_, Arc<Mutex<AppState>>>) -> Result<bool, String> {
    cancel_sync_inner(state.inner()).await
}

pub(crate) async fn cancel_sync_inner(state: &Arc<Mutex<AppState>>) -> Result<bool, String> {
    let syncing = state.lock().await.is_any_syncing();
    if syncing {
        CANCEL_SYNC.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    Ok(syncing)
}

fn checkpoint_path() -> std::path::PathBuf {
    utils::config_root().join("synccrate").join("sync_progress.json")
}

fn read_checkpoint() -> Option<SyncCheckpoint> {
    let path = checkpoint_path();
    if path.exists() {
        if let Ok(data) = std::fs::read_to_string(&path) {
            return serde_json::from_str(&data).ok();
        }
    }
    None
}

fn write_checkpoint(checkpoint: &SyncCheckpoint) {
    // Atomic: a half-written checkpoint lost the resume.
    let _ = utils::write_json_atomic(&checkpoint_path(), checkpoint);
}

/// Writes the resume checkpoint at most every `EVERY` seconds (plus once
/// after the loop). Rewriting the whole, growing list after every file made
/// a 50k-file sync quadratic, and so did every 100 files (150k files meant
/// ~1,500 rewrites of up to 6 MB); losing the last few seconds of entries on
/// a crash only means those files are found already present on resume.
///
/// Auto-pulls (`enabled: false`) keep no checkpoint: they re-diff on the next
/// poll anyway, and writing one clobbered a cancelled manual sync's.
struct CheckpointWriter {
    last: std::time::Instant,
    pending: usize,
    enabled: bool,
    /// Paths already listed (carried over from a resumed attempt): without
    /// this every cancel/resume appended them again.
    seen: HashSet<String>,
}

impl CheckpointWriter {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(5);

    fn new(checkpoint: &SyncCheckpoint, enabled: bool) -> Self {
        let seen = checkpoint.completed_files.iter().cloned().collect();
        Self { last: std::time::Instant::now(), pending: 0, enabled, seen }
    }

    fn file_done(&mut self, checkpoint: &mut SyncCheckpoint, path: &str) {
        if self.seen.insert(path.to_string()) {
            checkpoint.completed_files.push(path.to_string());
        }
        self.pending += 1;
        if self.last.elapsed() >= Self::EVERY {
            self.flush(checkpoint);
        }
    }

    fn flush(&mut self, checkpoint: &SyncCheckpoint) {
        if self.enabled {
            write_checkpoint(checkpoint);
        }
        self.pending = 0;
        self.last = std::time::Instant::now();
    }
}

fn delete_checkpoint() {
    let path = checkpoint_path();
    let _ = std::fs::remove_file(&path);
}

const SYNC_RUNNING: &str = "A sync is already running. Wait for it to finish";

#[tauri::command]
pub async fn compute_sync_plan(
    state: tauri::State<'_, Arc<Mutex<AppState>>>,
    peer_id: Option<String>,
) -> Result<SyncPlan, String> {
    compute_sync_plan_inner(state.inner(), peer_id).await
}

pub(crate) async fn compute_sync_plan_inner(
    state: &Arc<Mutex<AppState>>,
    peer_id: Option<String>,
) -> Result<SyncPlan, String> {
    let (resolved_id, plan) = plan_for_peer(state, peer_id).await?;
    let mut app_state = state.lock().await;
    if app_state.is_any_syncing() {
        return Err(SYNC_RUNNING.to_string());
    }
    if app_state.active_game != plan.game_id {
        return Err("The active game changed while comparing. Compare again.".to_string());
    }
    // Store plan on the peer connection
    let conn = app_state
        .connections
        .get_mut(&resolved_id)
        .ok_or("Peer disconnected")?;
    conn.sync_plan = Some(plan.clone());
    Ok(plan)
}

/// A fresh plan against the peer, without storing it: stay-in-sync decides
/// afterwards whether it may (the user can open their own plan meanwhile).
/// Returns the resolved peer id with the plan.
pub(crate) async fn plan_for_peer(
    state: &Arc<Mutex<AppState>>,
    peer_id: Option<String>,
) -> Result<(String, SyncPlan), String> {
    // Diffing needs real hashes: a local manifest from a quick scan has empty
    // hashes, which would turn every file both sides have into a "conflict".
    // An empty manifest may simply never have been scanned (or was dropped on
    // a path change); diffing it would make every host file look new.
    let needs_rehash = {
        let app_state = state.lock().await;
        if app_state.is_any_syncing() {
            return Err(SYNC_RUNNING.to_string());
        }
        let files = &app_state.local_manifest.files;
        files.is_empty() || files.values().any(|f| f.hash.is_empty())
    };
    if needs_rehash {
        crate::commands::files::scan_files_inner(state, None, true).await?;
    }

    // The UI shows a peer as connected before the manifest exchange finishes;
    // clicking Compare & Sync in that window failed with "No remote manifest".
    // Wait briefly (lock released) for the message loop to store it.
    for _ in 0..30 {
        {
            let app_state = state.lock().await;
            let id = app_state.resolve_peer_id(peer_id.clone())?;
            match app_state.connections.get(&id) {
                Some(conn) if conn.remote_manifest.is_some() => break,
                Some(_) => {}
                None => return Err("Peer disconnected".to_string()),
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    // Snapshot under the lock, compute without it: cloning, diffing and
    // filtering 150k files held the AppState mutex for about a second, which
    // froze every other command and the host loop's 250 ms polls.
    let snapshot = {
        let app_state = state.lock().await;
        // A sync may have started while we were scanning; replacing its plan
        // now would desync the progress UI from what's actually running.
        if app_state.is_any_syncing() {
            return Err(SYNC_RUNNING.to_string());
        }
        let resolved_id = app_state.resolve_peer_id(peer_id)?;
        let active_game = app_state.active_game.clone();
        let base_path = app_state.active_game_path()?;
        let content_types = crate::commands::files::get_game_def(&app_state.game_registry, &active_game)
            .map(|g| g.content_types.clone())
            .ok_or_else(|| format!("Game '{}' not found in registry", active_game))?;
        let conn = app_state.connections.get(&resolved_id).ok_or("Peer not found")?;
        let remote = conn
            .remote_manifest
            .clone()
            .ok_or("No remote manifest available. Connect to a peer first.")?;
        PlanInputs {
            resolved_id,
            active_game,
            base_path,
            content_types,
            host_game: conn.info.game_id.clone(),
            remote,
            links: conn.remote_links.clone(),
            local: app_state.local_manifest.clone(),
            permissions: app_state.folder_permissions.clone(),
            shared_saves: crate::handoff::shared_units(app_state.crews.crews.iter(), &app_state.active_game),
        }
    };
    let resolved_id = snapshot.resolved_id.clone();
    let plan = tokio::task::spawn_blocking(move || build_plan(snapshot)).await.map_err(|e| e.to_string())?;
    Ok((resolved_id, plan))
}

/// What `build_plan` needs, copied out of AppState.
struct PlanInputs {
    resolved_id: String,
    active_game: String,
    base_path: String,
    content_types: Vec<crate::registry::ContentType>,
    host_game: Option<String>,
    remote: crate::state::FileManifest,
    /// Host files shared only as a link to their creator.
    links: Vec<crate::source_links::LinkedFile>,
    local: crate::state::FileManifest,
    permissions: crate::state::SyncFolderPermissions,
    /// Saves the crew takes turns on: they only move by take and give.
    shared_saves: std::collections::HashSet<String>,
}

/// The sync plan for a snapshot (no locks; runs on a blocking thread).
fn build_plan(input: PlanInputs) -> SyncPlan {
    let PlanInputs { resolved_id, active_game, base_path, content_types, host_game, mut remote, links, mut local, permissions, shared_saves } = input;
    // A shared save's host copy is often older than the holder's: "use
    // theirs" here would overwrite the newer game.
    if !shared_saves.is_empty() {
        remote.files.retain(|p, _| !crate::handoff::is_shared(&content_types, &shared_saves, p));
        local.files.retain(|p, _| !crate::handoff::is_shared(&content_types, &shared_saves, p));
    }

    // Never plan downloads outside this game's content folders, whatever the
    // host sends (hosts older than 0.5.6 don't say which game they share).
    let remote_total = remote.files.len();
    let skipped_foreign = diff::drop_foreign(&mut remote, &content_types);
    let unreceivable = diff::drop_unreceivable(&mut remote, &content_types);
    // Saves outside the game folder (`ContentType::roots`) whose folder this
    // PC doesn't have yet: every download would fail.
    let homeless: Vec<String> = remote
        .files
        .keys()
        .filter(|p| crate::registry::is_external_path(p) && crate::utils::content_path(&base_path, p).is_none())
        .cloned()
        .collect();
    for p in &homeless {
        remote.files.remove(p);
    }

    let mut plan = diff::compute_diff(&local, &remote);
    let mut links = diff::accepted_links(&links, &content_types);
    // A content type the friend chose not to sync isn't offered as links either.
    links.retain(|l| {
        permissions.is_empty()
            || diff::content_type_for(&content_types, &l.path).map_or(true, |(ct, _)| crate::state::is_file_allowed(&permissions, &ct.id))
    });
    diff::apply_source_links(&mut plan, &links, &local);
    plan.delete_hashes = plan
        .actions
        .iter()
        .filter_map(|a| match a {
            SyncAction::Delete(p) => local.files.get(p).filter(|f| !f.hash.is_empty()).map(|f| (p.clone(), f.hash.clone())),
            _ => None,
        })
        .collect();
    drop(local);
    drop(remote);
    plan.game_id = active_game;
    plan.base_path = base_path;
    plan.skipped_foreign = skipped_foreign;
    plan.warning = diff::foreign_warning(host_game.as_deref(), skipped_foreign, remote_total);
    let blocked = (!unreceivable.is_empty()).then(|| {
        format!(
            "{} of the host's files can't be saved on this PC (blocked file types, names Windows can't use, or files over 2 GB) and were skipped, e.g. {}.",
            unreceivable.len(),
            unreceivable[0]
        )
    });
    let no_folder = (!homeless.is_empty()).then(|| {
        format!(
            "{} of the host's files go in a folder outside the game that this PC doesn't have yet (usually saves), so they were skipped. Start the game once, or set the folder in Settings, then compare again.",
            homeless.len()
        )
    });
    plan.notice = match (blocked, no_folder) {
        (Some(a), Some(b)) => Some(format!("{a} {b}")),
        (a, b) => a.or(b),
    };
    if !unreceivable.is_empty() {
        log::warn!("Skipped {} host file(s) this PC can't write: {:?}", unreceivable.len(), &unreceivable[..unreceivable.len().min(10)]);
    }
    plan.host_game = host_game;
    if skipped_foreign > 0 {
        log::warn!("Skipped {} host file(s) outside this game's content folders", skipped_foreign);
    }

    // Pull-only model: drop SendToRemote actions (uploads to the host aren't
    // supported by the transfer protocol). Clients download; the host serves.
    diff::retain_pull_only(&mut plan);

    // Filter out actions for content types disabled by folder permissions.
    // Permissions are keyed by content type ID; map each file through its
    // path + file_type (same rule as AppState::is_file_info_allowed).
    let allowed = |f: &crate::state::FileInfo| {
        permissions.is_empty()
            || crate::state::content_id_for_file(&f.relative_path, &f.file_type, &content_types)
                .map_or(true, |id| crate::state::is_file_allowed(&permissions, &id))
    };
    plan.actions.retain(|action| match action {
        SyncAction::SendToRemote(f) => allowed(f),
        SyncAction::ReceiveFromRemote(f) => allowed(f),
        SyncAction::Conflict { remote, .. } => allowed(remote),
        SyncAction::Delete(_) => true,
    });

    // Apply stored exclude patterns and the game's always-skip list to
    // pre-populate the excluded list
    let config = read_sync_config();
    let skips = config.always_skip.get(&plan.game_id).cloned().unwrap_or_default();
    if !config.exclude_patterns.is_empty() || !skips.is_empty() {
        let paths: Vec<&str> = plan.actions.iter().map(action_path).collect();
        (plan.excluded, plan.always_skipped) = preselect_excluded(&paths, &config.exclude_patterns, &skips);
    }
    let excluded: HashSet<&str> = plan.excluded.iter().map(String::as_str).collect();
    plan.total_bytes = plan
        .actions
        .iter()
        .filter(|action| !excluded.contains(action_path(action)))
        .map(|action| match action {
            SyncAction::SendToRemote(f) => f.size,
            SyncAction::ReceiveFromRemote(f) => f.size,
            SyncAction::Conflict { local, remote } => local.size.max(remote.size),
            SyncAction::Delete(_) => 0,
        })
        .sum();
    drop(excluded);

    // Hash of the full plan, before conflict resolution. It is stored on the
    // plan and reused by run_sync for the checkpoint, so a conflict-resolved
    // plan still matches its checkpoint if the sync is interrupted again.
    let plan_hash = diff::compute_plan_hash(&plan);
    plan.plan_hash = Some(plan_hash.clone());

    // Resume: files a previous (interrupted) attempt completed are no longer
    // dropped from the plan on the checkpoint's word. That trusted a list
    // without checking the files, so a file deleted or changed since was
    // silently skipped. Instead each receive checks its destination first and
    // skips the download when the file is already there with the expected
    // hash (see transfer::receive_file). The count is informational.
    let mut resumed_files: u64 = 0;
    if let Some(checkpoint) = read_checkpoint() {
        if checkpoint.game == plan.game_id
            && checkpoint.peer_id == resolved_id
            && checkpoint.plan_hash == plan_hash
            && !checkpoint.completed_files.is_empty()
        {
            let completed: HashSet<&str> = checkpoint.completed_files.iter().map(|s| s.as_str()).collect();
            resumed_files = plan
                .actions
                .iter()
                .filter(|a| matches!(a, SyncAction::ReceiveFromRemote(f) if completed.contains(f.relative_path.as_str())))
                .count() as u64;
            log::info!("Resuming sync: {} files may already be complete", resumed_files);
        } else {
            delete_checkpoint();
        }
    }
    plan.resumed_files = resumed_files;
    plan
}

/// The path an action is about (for exclusions and totals).
fn action_path(action: &SyncAction) -> &str {
    match action {
        SyncAction::SendToRemote(f) => &f.relative_path,
        SyncAction::ReceiveFromRemote(f) => &f.relative_path,
        SyncAction::Conflict { local, .. } => &local.relative_path,
        SyncAction::Delete(p) => p,
    }
}

#[tauri::command]
pub async fn execute_sync(
    state: tauri::State<'_, Arc<Mutex<AppState>>>,
    app: tauri::AppHandle,
    peer_id: Option<String>,
) -> Result<(), String> {
    execute_sync_inner(state.inner(), event_sink::from_app(&app), peer_id).await
}

pub(crate) async fn execute_sync_inner(
    state: &Arc<Mutex<AppState>>,
    events: Events,
    peer_id: Option<String>,
) -> Result<(), String> {
    let (plan, base_path, resolved_id, content_types) = {
        let mut app_state = state.lock().await;
        let resolved_id = app_state.resolve_peer_id(peer_id)?;
        let base = app_state.active_game_path()?;
        let active_game = app_state.active_game.clone();
        let content_types = crate::commands::files::get_game_def(&app_state.game_registry, &active_game)
            .map(|g| g.content_types.clone())
            .unwrap_or_default();
        if app_state.is_any_syncing() {
            return Err("Sync is already in progress".to_string());
        }
        if crate::commands::backup::restore_in_progress() {
            return Err("A backup is being restored. Sync again when it's done.".to_string());
        }

        let shared = crate::handoff::shared_units(app_state.crews.crews.iter(), &active_game);
        let conn = app_state
            .connections
            .get_mut(&resolved_id)
            .ok_or("Peer not found")?;

        let mut plan = conn.sync_plan.take().ok_or("No sync plan computed.")?;
        // A save shared after Compare: this sync must not move it either.
        if !shared.is_empty() {
            plan.actions.retain(|a| !crate::handoff::is_shared(&content_types, &shared, crate::handoff::action_path(a)));
        }

        // The plan was computed against one game folder; the active game or its
        // path may have changed since. Drop the plan rather than run it here.
        if let Some(msg) = diff::plan_target_mismatch(&plan, &active_game, &base) {
            return Err(msg);
        }

        let has_conflicts = plan.actions.iter().any(|a| matches!(a, SyncAction::Conflict { .. }));
        if has_conflicts {
            conn.sync_plan = Some(plan);
            return Err("Resolve all conflicts before syncing".to_string());
        }

        conn.is_syncing = true;
        // A stale request from an earlier sync must not cancel this one.
        CANCEL_SYNC.store(false, std::sync::atomic::Ordering::SeqCst);
        (plan, base, resolved_id, content_types)
    };

    {
        let base = base_path.clone();
        let content_types = content_types.clone();
        let recovered = tokio::task::spawn_blocking(move || recover_keep_temps(&base, &content_types))
            .await
            .unwrap_or(0);
        if recovered > 0 {
            log::warn!("Restored {} local file(s) left aside by an interrupted keep-both", recovered);
        }
    }

    // Back up only the local files this sync will overwrite or delete (a full
    // copy took minutes and gigabytes before every sync). If that fails, stop:
    // the user asked for a way back, so don't replace files without one.
    // Its id (if a backup was made) is recorded so "undo last sync" can put
    // replaced/deleted files back from it.
    let mut presync_backup_id: Option<String> = None;
    if read_sync_config().auto_backup_before_sync {
        let targets = crate::commands::backup::presync_targets(&plan);
        if !targets.is_empty() {
            let backup = crate::commands::backup::create_presync_backup(
                &events,
                plan.game_id.clone(),
                base_path.clone(),
                content_types.clone(),
                targets,
            )
            .await;
            match backup {
                Ok(info) => presync_backup_id = info.map(|i| i.id),
                Err(e) => {
                    log::warn!("Pre-sync backup failed: {}", e);
                    let mut app_state = state.lock().await;
                    if let Some(conn) = app_state.connections.get_mut(&resolved_id) {
                        conn.is_syncing = false;
                        // Keep the plan so the user can retry without comparing again.
                        if conn.sync_plan.is_none() {
                            conn.sync_plan = Some(plan);
                        }
                    }
                    return Err(format!(
                        "Backup before sync failed: {}. Nothing was changed. Free up space or fix the problem, or turn off \"Back up before sync\" in Settings.",
                        e
                    ));
                }
            }
        }
    }

    // Keep the versions this sync will replace or delete (best-effort; see
    // `commands::history`). Only the ones it really changes are kept after.
    let mut history_capture: Option<String> = None;
    // Files the capture couldn't keep: reported with the sync's problems.
    let mut history_not_kept: Vec<String> = Vec::new();
    if read_sync_config().keep_file_history {
        let targets = crate::commands::backup::presync_targets(&plan);
        if !targets.is_empty() {
            let peer = state.lock().await.connections.get(&resolved_id).map(|c| c.info.name.clone()).unwrap_or_default();
            let capture_id = uuid::Uuid::new_v4().to_string();
            let (game, base, id, backup, cts) = (plan.game_id.clone(), base_path.clone(), capture_id.clone(), presync_backup_id.clone(), content_types.clone());
            let captured = tokio::task::spawn_blocking(move || {
                let root = crate::utils::backups_dir();
                let now = crate::utils::timestamp_now();
                match backup {
                    // "Back up before sync" already copied exactly these files
                    // into the store: index those objects instead of reading
                    // and hashing every file a second time.
                    Some(backup_id) => crate::commands::history::begin_capture_from_backup(&root, &game, &base, &backup_id, &cts, &targets, &peer, &id, now),
                    None => crate::commands::history::begin_capture_detailed(&root, &game, &base, &targets, &peer, &id, now),
                }
            })
            .await;
            match captured {
                Ok(Ok((_, failed))) => {
                    history_capture = Some(capture_id);
                    history_not_kept = failed;
                }
                Ok(Err(e)) => log::warn!("File history capture failed: {}", e),
                Err(e) => log::warn!("File history capture failed: {}", e),
            }
        }
    }

    let result = run_sync(state, &events, &plan, &base_path, &resolved_id, presync_backup_id, history_capture, history_not_kept).await;
    {
        // Stopped before reporting how it ended (`run_sync` reports Done,
        // Failed or Idle for a cancel itself): the room must not show this
        // friend "syncing" for the rest of the session.
        let mut st = state.lock().await;
        if result.is_err() && st.room_local.0.phase == crate::room::Phase::Syncing {
            let mut p = st.room_local.0.clone();
            p.phase = crate::room::Phase::Failed;
            crate::network::room_net::set_local(&mut st, p);
        }
    }

    {
        let mut app_state = state.lock().await;
        if let Some(conn) = app_state.connections.get_mut(&resolved_id) {
            conn.is_syncing = false;
        }
    }

    result
}

/// Put back local files that an interrupted "keep both" (in versions that
/// moved the local copy aside while downloading) left as
/// `<name>.synccrate-keep-<ts>.tmp`, when `<name>` is missing. Only walks the
/// game's content folders (never follows links); returns how many were restored.
fn recover_keep_temps(base: &str, content_types: &[crate::registry::ContentType]) -> usize {
    let mut restored = 0;
    for ct in content_types {
        let Some(dir) = crate::utils::ct_dir(base, ct) else { continue };
        if !dir.is_dir() {
            continue;
        }
        let mut walker = walkdir::WalkDir::new(&dir).follow_links(false);
        if !ct.recursive {
            walker = walker.max_depth(1);
        }
        for entry in walker.into_iter().filter_map(|e| e.ok()) {
            if entry.path_is_symlink() || !entry.file_type().is_file() {
                continue;
            }
            let name = entry.file_name().to_str().unwrap_or("");
            let Some(original) = diff::keep_tmp_original(name) else {
                // Download / restore temps from a crash: nothing to recover
                // (the real file was never replaced). Old ones only, in case
                // a restore is writing one right now.
                let stale = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(600));
                if diff::is_synccrate_temp(name) && stale {
                    let _ = std::fs::remove_file(entry.path());
                }
                continue;
            };
            let target = entry.path().with_file_name(original);
            if target.exists() {
                log::warn!(
                    "Leftover keep-both temp {} kept: {} exists",
                    entry.path().display(),
                    target.display()
                );
            } else if std::fs::rename(entry.path(), &target).is_ok() {
                restored += 1;
            }
        }
    }
    restored
}

/// Which host file to request, where to write it and what it may replace, for
/// one `ReceiveFromRemote` of the plan.
pub(crate) fn receive_target(plan: &SyncPlan, file: &FileInfo) -> (String, String, transfer::ReplacePolicy) {
    // Keep-both: the action carries the new local name; the host only knows the
    // real path. The name was chosen to exist neither locally nor on the host.
    if let Some(remote_path) = plan.keep_both.get(&file.relative_path) {
        return (
            remote_path.clone(),
            file.relative_path.clone(),
            transfer::ReplacePolicy::MustNotExist,
        );
    }
    if let Some(target) = plan.use_theirs.get(&file.relative_path) {
        return (
            file.relative_path.clone(),
            target.local_path.clone(),
            transfer::ReplacePolicy::ReplaceIfHash(target.local_hash.clone()),
        );
    }
    (
        file.relative_path.clone(),
        file.relative_path.clone(),
        transfer::ReplacePolicy::MustNotExist,
    )
}

/// Error returned by `execute_sync` when the user cancelled (the UI matches on it).
pub const SYNC_CANCELLED: &str = "Sync cancelled";

/// Modified time (ms since the epoch) of a file just written, or 0 if it
/// can't be read (never fails the sync over it — undo would just skip that
/// file's match check later).
fn mtime_ms_of(path: &std::path::Path) -> i64 {
    std::fs::metadata(path).ok().and_then(|m| crate::commands::backup::mtime_ms(&m)).unwrap_or(0)
}

/// The same plan resumed after a cancel: both attempts' changes in one
/// record, so undo reverts all of it. The first attempt's presync backup
/// stays the record's backup; files only the resumed part replaced come
/// back from file history. None when it isn't a resume of that record.
fn merge_resumed_record(prev: &SyncRecord, new: &SyncRecord) -> Option<SyncRecord> {
    if prev.plan_hash.is_none() || prev.plan_hash != new.plan_hash || prev.game != new.game || prev.base_path != new.base_path {
        return None;
    }
    let mut merged = prev.clone();
    merged.sync_id = new.sync_id.clone();
    merged.created_at = new.created_at;
    if merged.presync_backup_id.is_none() {
        merged.presync_backup_id = new.presync_backup_id.clone();
    }
    let key = |p: &str| crate::sync::diff::match_key(p);
    for f in &new.added {
        if !merged.added.iter().any(|a| key(&a.relative_path) == key(&f.relative_path)) {
            merged.added.push(f.clone());
        }
    }
    for f in &new.replaced {
        if !merged.replaced.iter().any(|a| key(&a.relative_path) == key(&f.relative_path)) {
            merged.replaced.push(f.clone());
        }
    }
    for p in &new.deleted {
        if !merged.deleted.iter().any(|d| key(d) == key(p)) {
            merged.deleted.push(p.clone());
        }
    }
    for v in &new.history_versions {
        if !merged.history_versions.iter().any(|h| key(&h.path) == key(&v.path)) {
            merged.history_versions.push(v.clone());
        }
    }
    Some(merged)
}

/// An auto-pull's additions folded into the previous record for the same
/// folder (kept as-is otherwise: a record for another folder can't be undone
/// here anyway, so the new one replaces it).
fn merge_auto_pull_record(prev: SyncRecord, new: SyncRecord) -> SyncRecord {
    if prev.base_path != new.base_path || prev.game != new.game {
        return new;
    }
    let mut merged = prev;
    merged.created_at = new.created_at;
    for f in new.added {
        if !merged.added.iter().any(|a| a.relative_path == f.relative_path) {
            merged.added.push(f);
        }
    }
    merged
}

async fn run_sync(
    state: &Arc<Mutex<AppState>>,
    app: &Events,
    plan: &SyncPlan,
    base_path: &str,
    peer_id: &str,
    presync_backup_id: Option<String>,
    history_capture: Option<String>,
    history_not_kept: Vec<String>,
) -> Result<(), String> {
    // A set: `Vec::contains` per action was quadratic with big selections.
    let excluded: HashSet<&str> = plan.excluded.iter().map(String::as_str).collect();
    let total_files = plan.actions.iter()
        .filter(|action| {
            let path = match action {
                SyncAction::SendToRemote(f) => Some(&f.relative_path),
                SyncAction::ReceiveFromRemote(f) => Some(&f.relative_path),
                SyncAction::Conflict { local, .. } => Some(&local.relative_path),
                SyncAction::Delete(p) => Some(p),
            };
            path.map_or(true, |p| !excluded.contains(p.as_str()))
        })
        .count() as u64;
    // What each file to delete looked like at Compare (recorded in the plan):
    // replacements were checked against it, deletes weren't, so a file
    // edited after Compare was deleted anyway.
    let planned_hashes: &HashMap<String, String> = &plan.delete_hashes;
    let mut files_done = 0u64;
    // One progress event per file re-rendered the dashboard hundreds of times
    // a second on folders of small files; ~10 a second (and the last file
    // always) looks the same.
    let mut last_progress: Option<std::time::Instant> = None;
    let mut bytes_done = 0u64;
    let mut sync_errors: Vec<String> = Vec::new();
    // Not failures (every file may have synced): reported separately, so a
    // fully successful sync isn't called failed.
    let sync_warnings: Vec<String> = history_not_kept
        .iter()
        .map(|p| format!("{p}: couldn't keep the old version in file history before replacing it"))
        .collect();
    let mut files_received = 0u64;
    let started = std::time::Instant::now();
    let state_arc = state.clone();
    // Party mode: friends who already have a file pass it on
    // (`network::seed_net`). Downloads go in a shuffled order then, so
    // friends start on different files and can swap them.
    let seeds = if plan.actions.iter().any(|a| matches!(a, SyncAction::ReceiveFromRemote(_))) {
        crate::network::seed_net::SeedSession::start(state).await
    } else {
        None
    };
    let shuffled: Option<Vec<SyncAction>> = seeds.as_ref().map(|_| {
        let mut actions = plan.actions.clone();
        crate::seed::shuffle_receives(&mut actions, rand::random::<u64>());
        actions
    });
    let actions: &[SyncAction] = shuffled.as_deref().unwrap_or(&plan.actions);
    let from_friends = || seeds.as_ref().map_or(0, |s| s.from_friends.load(std::sync::atomic::Ordering::Relaxed));
    let room_progress = |phase, files_done, bytes_done| crate::room::RoomProgress {
        phase,
        files_done,
        files_total: total_files,
        bytes_done,
        bytes_total: plan.total_bytes,
        from_friends: from_friends(),
    };
    crate::network::room_net::set_local(&mut *state.lock().await, room_progress(crate::room::Phase::Syncing, 0, 0));
    let mut last_room_poll: Option<std::time::Instant> = None;

    let plan_hash = plan
        .plan_hash
        .clone()
        .unwrap_or_else(|| diff::compute_plan_hash(plan));
    let (game_id, content_types) = {
        let app_state = state.lock().await;
        let cts = crate::commands::files::get_game_def(&app_state.game_registry, &app_state.active_game)
            .map(|g| g.content_types.clone())
            .unwrap_or_default();
        (app_state.active_game.clone(), cts)
    };
    // When resuming, carry over the files already completed by the previous
    // attempt so a second interruption doesn't forget them.
    let previously_completed = read_checkpoint()
        .filter(|cp| cp.game == game_id && cp.peer_id == peer_id && cp.plan_hash == plan_hash)
        .map(|cp| cp.completed_files)
        .unwrap_or_default();
    let mut checkpoint = SyncCheckpoint {
        game: game_id.clone(),
        peer_id: peer_id.to_string(),
        plan_hash,
        completed_files: previously_completed,
        total_files,
        total_bytes: plan.total_bytes,
        started_at: crate::utils::timestamp_now(),
    };
    let mut checkpoint_writer = CheckpointWriter::new(&checkpoint, !plan.auto_pull);
    checkpoint_writer.flush(&checkpoint);
    let mut cancelled = false;

    // What this sync actually wrote, for "undo last sync" — only files an
    // action *completed on*, never ones only planned. Added: new downloads
    // and "keep both" `_remote` copies (undone by deleting). Replaced: "use
    // theirs" overwrites (undone by restoring the presync backup). Deleted:
    // successful `Delete` actions (same, restored from the presync backup).
    let mut undo_added: Vec<RecordedFile> = Vec::new();
    let mut undo_replaced: Vec<RecordedFile> = Vec::new();
    let mut undo_deleted: Vec<String> = Vec::new();
    // Party mode: downloads already running ahead of the loop, by action
    // index (`seed::AHEAD`), with their destination's match key. The loop
    // still takes every result in plan order and books it as before.
    let mut ahead: HashMap<usize, (String, u64, tokio::task::JoinHandle<Result<bool, String>>)> = HashMap::new();
    // Party mode: each download's destination (match key) and whether it may
    // be written at all, worked out once, and the downloads per destination.
    // A file is never started ahead of an earlier one to the same place
    // (names differing only in case are one file on Windows): the result is
    // then the same as a plain sync's.
    let dests: Vec<Option<(String, bool)>> = if seeds.is_some() {
        actions
            .iter()
            .map(|a| match a {
                SyncAction::ReceiveFromRemote(f) => {
                    let (remote, local, _) = receive_target(plan, f);
                    Some((diff::match_key(&local), diff::path_accepted_by(&content_types, &local) && diff::path_accepted_by(&content_types, &remote)))
                }
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut by_dest: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, d) in dests.iter().enumerate() {
        if let Some((k, _)) = d {
            by_dest.entry(k.as_str()).or_default().push(i);
        }
    }

    for (index, action) in actions.iter().enumerate() {
        if !cancelled && CANCEL_SYNC.swap(false, std::sync::atomic::Ordering::SeqCst) {
            cancelled = true;
        }
        if cancelled && !ahead.is_empty() {
            // The downloads still running must see it too (a friend's stops
            // at once, and none falls back to the host): set again until
            // they're booked, cleared after the loop.
            CANCEL_SYNC.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if cancelled {
            // Nothing new starts, but downloads already running ahead still
            // finish (or stop) and are booked below: a file they wrote must
            // be in the undo record and the checkpoint.
            if ahead.is_empty() {
                break;
            }
            if !ahead.contains_key(&index) {
                continue;
            }
        }
        // Downloads ahead count as soon as they're done, not at their turn
        // (the bar lagged, then jumped).
        let (ahead_files, ahead_bytes) = ahead.values().filter(|(_, _, t)| t.is_finished()).fold((0u64, 0u64), |(n, b), (_, s, _)| (n + 1, b + s));
        crate::network::room_net::set_local(&mut *state.lock().await, room_progress(crate::room::Phase::Syncing, files_done + ahead_files, bytes_done + ahead_bytes));
        crate::network::room_net::sync_poll(state, app, peer_id, &mut last_room_poll).await;
        let action_path = match action {
            SyncAction::SendToRemote(f) => Some(&f.relative_path),
            SyncAction::ReceiveFromRemote(f) => Some(&f.relative_path),
            SyncAction::Conflict { local, .. } => Some(&local.relative_path),
            SyncAction::Delete(p) => Some(p),
        };
        if let Some(path) = action_path {
            if excluded.contains(path.as_str()) {
                continue;
            }
        }

        match action {
            SyncAction::ReceiveFromRemote(file_info) => {
                let (remote_path, local_path, policy) = receive_target(plan, file_info);
                // Last line of defence, whatever built the plan (a host's
                // manifest, a pack, a crew set, stay-in-sync): never write
                // outside this game's content folders. A crafted manifest entry
                // whose path differed from its key used to slip past the
                // content-folder filter and could drop e.g. a proxy DLL next
                // to a game's exe.
                if !diff::path_accepted_by(&content_types, &local_path) || !diff::path_accepted_by(&content_types, &remote_path) {
                    files_done += 1;
                    sync_errors.push(format!("{}: outside this game's content folders, skipped", file_info.relative_path));
                    continue;
                }
                // `policy` is moved into the request below; this is the same
                // condition `receive_target` used to choose it (replace vs.
                // new), kept here for the undo record.
                let is_replace = plan.use_theirs.contains_key(&file_info.relative_path);
                let running_ahead = ahead.contains_key(&index);
                let friend = match &seeds {
                    Some(session) if !running_ahead && !cancelled => {
                        if session.have_due() {
                            let remaining: Vec<String> = actions[index..]
                                .iter()
                                .filter_map(|a| match a {
                                    SyncAction::ReceiveFromRemote(f) if !f.hash.is_empty() && !excluded.contains(f.relative_path.as_str()) => Some(f.hash.clone()),
                                    _ => None,
                                })
                                .collect();
                            session.refresh_have(remaining).await;
                        }
                        session.hold(&file_info.hash)
                    }
                    _ => None,
                };
                // Start the next few files a friend has, so they arrive while
                // this one does.
                if let (Some(session), false) = (&seeds, cancelled) {
                    let slots = crate::seed::AHEAD.saturating_sub(ahead.len());
                    if slots > 0 {
                        let in_flight: HashSet<String> = ahead.values().map(|(k, _, _)| k.clone()).collect();
                        let upcoming = actions
                            .iter()
                            .enumerate()
                            .skip(index + 1)
                            .take(crate::seed::AHEAD_SCAN)
                            .filter_map(|(j, a)| match (a, &dests[j]) {
                                // `accepted`: the same check the loop makes at its turn,
                                // so nothing outside the content folders is ever started.
                                (SyncAction::ReceiveFromRemote(f), Some((key, true))) if !ahead.contains_key(&j) && !f.hash.is_empty() && !excluded.contains(f.relative_path.as_str()) => {
                                    // An earlier download to the same place, not started
                                    // yet, goes first.
                                    let earlier = by_dest.get(key.as_str()).is_some_and(|at| at.iter().any(|&k| k > index && k < j && !ahead.contains_key(&k)));
                                    (!earlier && session.can_pick(&f.hash)).then(|| (j, key.clone()))
                                }
                                _ => None,
                            });
                        // `upcoming` holds only files a free friend has.
                        let chosen = crate::seed::pick_ahead(upcoming, |_| true, &in_flight, &diff::match_key(&local_path), slots);
                        for j in chosen {
                            let SyncAction::ReceiveFromRemote(f) = &actions[j] else { continue };
                            let Some(hold) = session.hold(&f.hash) else { continue };
                            let (remote, local, policy) = receive_target(plan, f);
                            let key = diff::match_key(&local);
                            let f_size = f.size;
                            let (st, pid, base, f) = (state.clone(), peer_id.to_string(), base_path.to_string(), f.clone());
                            let task = tokio::spawn(async move {
                                // Released when the task ends, a panic included.
                                let hold = hold;
                                transfer::receive_file(
                                    &st,
                                    &pid,
                                    &base,
                                    transfer::ReceiveRequest {
                                        remote_path: &remote,
                                        local_path: &local,
                                        expected_hash: &f.hash,
                                        expected_size: Some(f.size),
                                        policy,
                                        modified_secs: Some(f.modified),
                                        seed: Some((hold.session.as_ref(), hold.node.as_str())),
                                    },
                                )
                                .await
                            });
                            ahead.insert(j, (key, f_size, task));
                        }
                    }
                }
                let result = match ahead.remove(&index) {
                    Some((_, _, task)) => task.await.unwrap_or_else(|e| Err(format!("Download stopped: {e}"))),
                    None => {
                        // A file ahead may write the same destination (a name
                        // differing only in case, which no friend had for this
                        // one, so the lookahead never compared them): let it
                        // finish first, as the plain order would.
                        let key = diff::match_key(&local_path);
                        while ahead.values().any(|(k, _, t)| *k == key && !t.is_finished()) {
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                        let started = std::time::Instant::now();
                        let r = transfer::receive_file(
                            &state_arc,
                            peer_id,
                            base_path,
                            transfer::ReceiveRequest {
                                remote_path: &remote_path,
                                local_path: &local_path,
                                expected_hash: &file_info.hash,
                                expected_size: Some(file_info.size),
                                policy,
                                modified_secs: Some(file_info.modified),
                                seed: friend.as_ref().map(|h| (h.session.as_ref(), h.node.as_str())),
                            },
                        )
                        .await;
                        // The host's speed, which a friend must keep up with
                        // (`SeedSession::limits`). Only real downloads count.
                        if let (Some(session), None, Ok(true)) = (&seeds, &friend, &r) {
                            session.host_done(file_info.size, started.elapsed());
                        }
                        r
                    }
                };
                drop(friend);
                // Friends in a Party-mode room can get it from us now, before
                // a rescan has its hash. Whenever we're in one, not only when
                // someone else seeds: the first friend to sync (alone) used to
                // record nothing, so friends who came later got it all from
                // the host.
                if result.is_ok() && !file_info.hash.is_empty() {
                    let mut st = state.lock().await;
                    if crate::network::seed_net::our_seed(&st).is_some() {
                        st.seedable.insert(file_info.hash.clone(), local_path.clone());
                    }
                }
                match result {
                    // Already there with the right content: nothing was
                    // written, so it isn't this sync's to undo (recording it
                    // as "added" let undo delete a file the user had).
                    Ok(false) => {
                        files_done += 1;
                        bytes_done += file_info.size;
                        checkpoint_writer.file_done(&mut checkpoint, &file_info.relative_path);
                    }
                    Ok(true) => {
                        files_done += 1;
                        files_received += 1;
                        bytes_done += file_info.size;
                        checkpoint_writer.file_done(&mut checkpoint, &file_info.relative_path);
                        let mtime_ms = crate::utils::safe_join(base_path, &local_path)
                            .map(|p| mtime_ms_of(&p))
                            .unwrap_or(0);
                        let recorded = RecordedFile {
                            relative_path: local_path.clone(),
                            size: file_info.size,
                            mtime_ms,
                            hash: file_info.hash.clone(),
                        };
                        if is_replace {
                            undo_replaced.push(recorded);
                        } else {
                            undo_added.push(recorded);
                        }
                    }
                    // Stopped by Cancel before it started (Party mode): not a
                    // failure, and the next sync gets it.
                    // A file that never started counts the sync as cancelled
                    // (Cancel during the last one would otherwise read "done").
                    Err(e) if e == SYNC_CANCELLED => cancelled = true,
                    Err(e) => {
                        files_done += 1;
                        sync_errors.push(format!("{}: {}", file_info.relative_path, crate::utils::plain_io_error(&e)));
                        let _ = app.emit(
                            "sync-error",
                            serde_json::json!({"message": format!("Failed to receive {}: {}", file_info.relative_path, e)}),
                        );
                    }
                }
                let due = last_progress.map_or(true, |t| t.elapsed() >= std::time::Duration::from_millis(100));
                if due || files_done as usize >= total_files as usize {
                    last_progress = Some(std::time::Instant::now());
                    let _ = app.emit(
                    "sync-progress",
                    serde_json::json!({
                        "file": file_info.relative_path,
                        "bytes_sent": bytes_done,
                        "bytes_total": plan.total_bytes,
                        "files_done": files_done,
                        "files_total": total_files,
                        "peer_id": peer_id,
                    }),
                );
                }
            }
            SyncAction::SendToRemote(file_info) => {
                files_done += 1;
                bytes_done += file_info.size;
                // Throttled like receives: nothing is transferred here, so a
                // plan of thousands of sends fired thousands of events at once.
                let due = last_progress.map_or(true, |t| t.elapsed() >= std::time::Duration::from_millis(100));
                if due || files_done as usize >= total_files as usize {
                    last_progress = Some(std::time::Instant::now());
                    let _ = app.emit(
                        "sync-progress",
                        serde_json::json!({
                            "file": file_info.relative_path,
                            "bytes_sent": bytes_done,
                            "bytes_total": plan.total_bytes,
                            "files_done": files_done,
                            "files_total": total_files,
                            "peer_id": peer_id,
                        }),
                    );
                }
            }
            SyncAction::Delete(path) if !diff::path_accepted_by(&content_types, path) => {
                files_done += 1;
                sync_errors.push(format!("Delete {}: outside this game's content folders, skipped", path));
            }
            SyncAction::Delete(path) => {
                match crate::utils::safe_join(base_path, path) {
                    Ok(full_path) => {
                        let want = planned_hashes.get(path).filter(|h| !h.is_empty()).cloned();
                        let changed = match want {
                            Some(want) => {
                                let p = full_path.clone();
                                tokio::task::spawn_blocking(move || crate::commands::files::compute_file_hash(&p).is_ok_and(|h| h != want))
                                    .await
                                    .unwrap_or(true)
                            }
                            None => false,
                        };
                        if changed {
                            sync_errors.push(format!("Delete {}: changed since you compared, so it was left alone", path));
                        } else if let Err(e) = tokio::fs::remove_file(&full_path).await {
                            sync_errors.push(format!("Delete {}: {}", path, crate::utils::plain_io_error(&e.to_string())));
                        } else {
                            checkpoint_writer.file_done(&mut checkpoint, path);
                            undo_deleted.push(path.clone());
                        }
                    }
                    Err(e) => {
                        sync_errors.push(format!("Delete {}: path rejected: {}", path, e));
                    }
                }
                files_done += 1;
            }
            SyncAction::Conflict { .. } => {}
        }
    }
    // Whatever the throttled writer hasn't saved yet (a cancelled sync resumes from this).
    checkpoint_writer.flush(&checkpoint);

    // Only overwrite the last-sync record if this sync actually changed a
    // file — a no-op sync (e.g. everything failed, or there was nothing to
    // do) leaves whatever's undoable from before alone.
    let mut history_versions = Vec::new();
    if let Some(capture_id) = history_capture {
        let replaced: Vec<String> = undo_replaced.iter().map(|f| f.relative_path.clone()).collect();
        let deleted = undo_deleted.clone();
        let (game, root) = (game_id.clone(), crate::utils::backups_dir());
        let done = tokio::task::spawn_blocking(move || {
            crate::commands::history::finish(&root, &game, &capture_id, &replaced, &deleted, crate::utils::timestamp_now())
        })
        .await;
        match done.map_err(|e| e.to_string()) {
            Ok(Ok(kept)) => history_versions = kept,
            Ok(Err(e)) | Err(e) => log::warn!("File history: {}", e),
        }
    }

    // For the "what's new" card: this sync's own changes (the record below
    // may be merged with an earlier one). Capped; the counts are exact.
    const LISTED: usize = 500;
    let changes = serde_json::json!({
        "added": undo_added.iter().take(LISTED).map(|f| &f.relative_path).collect::<Vec<_>>(),
        "updated": undo_replaced.iter().take(LISTED).map(|f| &f.relative_path).collect::<Vec<_>>(),
        "removed": undo_deleted.iter().take(LISTED).collect::<Vec<_>>(),
        "added_count": undo_added.len(),
        "updated_count": undo_replaced.len(),
        "removed_count": undo_deleted.len(),
    });
    let mut undo_record = SyncRecord {
        sync_id: uuid::Uuid::new_v4().to_string(),
        created_at: crate::utils::timestamp_now(),
        game: game_id,
        base_path: base_path.to_string(),
        presync_backup_id,
        added: undo_added,
        replaced: undo_replaced,
        deleted: undo_deleted,
        history_versions,
        plan_hash: plan.plan_hash.clone(),
    };
    if !plan.auto_pull {
        if let Some(prev) = crate::commands::undo::read_record(&undo_record.game) {
            if let Some(merged) = merge_resumed_record(&prev, &undo_record) {
                undo_record = merged;
            }
        }
    }
    let mut keep_record = false;
    if plan.auto_pull {
        // A stay-in-sync pull only adds files. Replacing the record would make
        // the user's last real sync (its replacements, deletions and presync
        // backup) impossible to undo; extend it instead.
        match crate::commands::undo::read_record_strict(&undo_record.game) {
            Ok(Some(prev)) => undo_record = merge_auto_pull_record(prev, undo_record),
            Ok(None) => {}
            Err(e) => {
                log::warn!("{e}; keeping the previous undo record");
                keep_record = true;
            }
        }
    }
    if !undo_record.is_empty() && !keep_record {
        crate::commands::undo::write_record(&undo_record);
    }

    let duration_ms = started.elapsed().as_millis() as u64;

    if files_received > 0 && read_sync_config().clear_cache_after_sync {
        clear_post_sync_caches(state, app, base_path).await;
    }

    if let Some(s) = &seeds {
        let mut st = state.lock().await;
        st.seed_last_parallel = s.max_in_flight.load(std::sync::atomic::Ordering::SeqCst);
        st.seed_last_busy = s.busy.load(std::sync::atomic::Ordering::SeqCst);
        st.seed_last_failed = s.failed.load(std::sync::atomic::Ordering::SeqCst);
        st.seed_last_errors = s.errors.lock().unwrap_or_else(|e| e.into_inner()).clone();
    }
    // Every download started ahead is booked at its turn; one left over
    // would mean a file written outside the undo record, so wait for it
    // rather than let it run on after the sync.
    if !ahead.is_empty() {
        log::warn!("Party mode: {} download(s) ahead were never booked", ahead.len());
        for (_, (_, _, task)) in ahead.drain() {
            let _ = task.await;
        }
    }
    if cancelled {
        // Set again for the downloads ahead (above); this sync is over.
        CANCEL_SYNC.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    let phase = if cancelled {
        crate::room::Phase::Idle
    } else if sync_errors.is_empty() {
        crate::room::Phase::Done
    } else {
        crate::room::Phase::Failed
    };
    crate::network::room_net::set_local(&mut *state.lock().await, room_progress(phase, files_done, bytes_done));

    let _ = app.emit(
        "sync-complete",
        serde_json::json!({
            "files_synced": files_done,
            "total_bytes": plan.total_bytes,
            "errors": sync_errors,
            "warnings": sync_warnings,
            "peer_id": peer_id,
            "cancelled": cancelled,
            "changes": changes,
            "auto_pull": plan.auto_pull,
        }),
    );

    // A cancelled sync keeps its checkpoint so the next plan resumes.
    if !cancelled {
        if !plan.auto_pull {
            delete_checkpoint();
        }
        if files_received > 0 || !sync_errors.is_empty() {
            // Announced in the session chat on the next poll, and the host
            // shows it next to this friend (with any failures).
            let mut st = state.lock().await;
            st.chat.pending_synced = Some(files_received as u64);
            st.chat.pending_failed = sync_errors.len() as u64;
            st.chat.pending_seq += 1;
        }
    }

    // Record sync history
    {
        let app_state = state.lock().await;
        let peer_name = app_state.connections.get(peer_id)
            .map(|c| c.info.name.clone())
            .unwrap_or_else(|| "Unknown".to_string());
        let game = app_state.active_game.clone();
        let has_receives = plan.actions.iter().any(|a| matches!(a, SyncAction::ReceiveFromRemote(_)));
        let has_sends = plan.actions.iter().any(|a| matches!(a, SyncAction::SendToRemote(_)));
        let direction = match (has_receives, has_sends) {
            (true, true) => "bidirectional",
            (true, false) => "received",
            (false, true) => "sent",
            _ => "none",
        }.to_string();
        append_sync_history(SyncHistoryEntry {
            timestamp: crate::utils::timestamp_now(),
            game,
            peer_name,
            files_synced: files_done,
            total_bytes: plan.total_bytes,
            errors: sync_errors.clone(),
            direction,
            duration_ms,
            cancelled,
        });
    }

    if cancelled {
        return Err(SYNC_CANCELLED.to_string());
    }
    if !sync_errors.is_empty() {
        return Err(format!("{} file(s) failed to sync", sync_errors.len()));
    }

    Ok(())
}

/// Delete the active game's registry `post_sync_delete` files (stale caches the
/// game would otherwise keep using, e.g. Sims 4 localthumbcache.package).
async fn clear_post_sync_caches(
    state: &Arc<Mutex<AppState>>,
    app: &Events,
    base_path: &str,
) {
    let targets = {
        let app_state = state.lock().await;
        app_state
            .game_registry
            .games
            .iter()
            .find(|g| g.id == app_state.active_game)
            .map(|g| g.post_sync_delete.clone())
            .unwrap_or_default()
    };
    let mut deleted = Vec::new();
    for rel in targets {
        let Ok(full) = utils::safe_join(base_path, &rel) else {
            log::warn!("Rejected post-sync delete path: {}", rel);
            continue;
        };
        match tokio::fs::remove_file(&full).await {
            Ok(()) => deleted.push(rel),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("Failed to clear cache {}: {}", rel, e),
        }
    }
    if !deleted.is_empty() {
        log::info!("Cleared game caches after sync: {:?}", deleted);
        let _ = app.emit("caches-cleared", serde_json::json!({ "files": deleted }));
    }
}

/// Apply (or change) the resolution of the conflict whose local path is
/// `local_path`. Returns false when there is no such conflict.
///
/// The conflict pair is remembered in `resolved_conflicts`, so re-resolving
/// (e.g. KeepBoth -> UseTheirs) first removes the earlier resolution's
/// download instead of queueing both. `taken` says whether a keep-both name
/// collides with an existing local or host file (by match key).
pub(crate) fn apply_resolution(
    plan: &mut SyncPlan,
    local_path: &str,
    resolution: Resolution,
    taken: impl Fn(&str) -> bool,
) -> Result<bool, String> {
    let pair = plan
        .actions
        .iter()
        .find_map(|a| match a {
            SyncAction::Conflict { local, remote } if local.relative_path == local_path => {
                Some(ConflictPair { local: local.clone(), remote: remote.clone() })
            }
            _ => None,
        })
        .or_else(|| plan.resolved_conflicts.get(local_path).cloned());
    let Some(pair) = pair else { return Ok(false) };
    let remote_path = pair.remote.relative_path.clone();

    // Undo an earlier resolution of this conflict.
    let old_keep_both: Vec<String> = plan
        .keep_both
        .iter()
        .filter(|(_, orig)| **orig == remote_path)
        .map(|(renamed, _)| renamed.clone())
        .collect();
    let had_use_theirs = plan
        .use_theirs
        .get(&remote_path)
        .map_or(false, |t| t.local_path == local_path);
    plan.actions.retain(|action| match action {
        SyncAction::Conflict { local, .. } => local.relative_path != local_path,
        SyncAction::ReceiveFromRemote(f) => {
            !old_keep_both.contains(&f.relative_path) && !(had_use_theirs && f.relative_path == remote_path)
        }
        _ => true,
    });
    for renamed in &old_keep_both {
        plan.keep_both.remove(renamed);
    }
    if had_use_theirs {
        plan.use_theirs.remove(&remote_path);
    }

    match resolution {
        Resolution::KeepMine => {}
        Resolution::UseTheirs => {
            // Written to the *local* path (keeps the user's case and disabled
            // state) and only if the local file is unchanged since the compare.
            plan.use_theirs.insert(
                remote_path.clone(),
                ReplaceTarget {
                    local_path: local_path.to_string(),
                    local_hash: pair.local.hash.clone(),
                },
            );
            plan.actions.push(SyncAction::ReceiveFromRemote(pair.remote.clone()));
        }
        Resolution::KeepBoth => {
            let pending: std::collections::HashSet<String> =
                plan.keep_both.keys().map(|k| diff::match_key(k)).collect();
            let name = diff::keep_both_name(local_path, |c| {
                taken(c) || pending.contains(&diff::match_key(c))
            })
            .ok_or_else(|| format!("No free name to keep both copies of {}", local_path))?;
            let mut renamed = pair.remote.clone();
            renamed.relative_path = name.clone();
            // The host has no file under the new name — remember which real
            // path to request (see receive_target).
            plan.keep_both.insert(name, remote_path);
            plan.actions.push(SyncAction::ReceiveFromRemote(renamed));
        }
    }
    plan.resolved_conflicts.insert(local_path.to_string(), pair);
    Ok(true)
}

#[tauri::command]
pub async fn resolve_conflict(
    state: tauri::State<'_, Arc<Mutex<AppState>>>,
    path: String,
    resolution: Resolution,
    peer_id: Option<String>,
) -> Result<SyncPlan, String> {
    resolve_conflict_inner(state.inner(), path, resolution, peer_id).await
}

pub(crate) async fn resolve_conflict_inner(
    state: &Arc<Mutex<AppState>>,
    path: String,
    resolution: Resolution,
    peer_id: Option<String>,
) -> Result<SyncPlan, String> {
    let mut app_state = state.lock().await;

    let resolved_id = app_state.resolve_peer_id(peer_id)?;
    let local_keys: std::collections::HashSet<String> = app_state
        .local_manifest
        .files
        .keys()
        .map(|k| diff::match_key(k))
        .collect();

    let conn = app_state
        .connections
        .get_mut(&resolved_id)
        .ok_or("Peer not found")?;

    if conn.is_syncing {
        return Err("Cannot resolve conflicts while sync is in progress".to_string());
    }

    let remote_keys: std::collections::HashSet<String> = conn
        .remote_manifest
        .as_ref()
        .map(|m| m.files.keys().map(|k| diff::match_key(k)).collect())
        .unwrap_or_default();

    let plan = conn.sync_plan.as_mut().ok_or("No sync plan available")?;
    let base_path = plan.base_path.clone();
    apply_resolution(plan, &path, resolution, |candidate| {
        let key = diff::match_key(candidate);
        local_keys.contains(&key)
            || remote_keys.contains(&key)
            || utils::safe_join(&base_path, candidate).map_or(true, |p| p.exists())
    })?;
    Ok(plan.clone())
}

#[tauri::command]
pub async fn resolve_all_conflicts(
    state: tauri::State<'_, Arc<Mutex<AppState>>>,
    strategy: String,
    peer_id: Option<String>,
) -> Result<SyncPlan, String> {
    resolve_all_conflicts_inner(state.inner(), strategy, peer_id).await
}

pub(crate) async fn resolve_all_conflicts_inner(
    state: &Arc<Mutex<AppState>>,
    strategy: String,
    peer_id: Option<String>,
) -> Result<SyncPlan, String> {
    if strategy != "use_newest" {
        return Err(format!("Unknown strategy: {}", strategy));
    }

    let mut app_state = state.lock().await;
    let resolved_id = app_state.resolve_peer_id(peer_id)?;

    let conn = app_state
        .connections
        .get_mut(&resolved_id)
        .ok_or("Peer not found")?;

    if conn.is_syncing {
        return Err("Cannot resolve conflicts while sync is in progress".to_string());
    }

    let plan = conn.sync_plan.as_mut().ok_or("No sync plan available")?;
    let decisions: Vec<(String, Resolution)> = plan
        .actions
        .iter()
        .filter_map(|a| match a {
            SyncAction::Conflict { local, remote } => {
                Some((local.relative_path.clone(), keep_newer_resolution(local, remote)))
            }
            _ => None,
        })
        .collect();
    for (path, resolution) in decisions {
        // Keep-mine / use-theirs never pick a new name, so nothing is "taken".
        apply_resolution(plan, &path, resolution, |_| true)?;
    }
    Ok(plan.clone())
}

/// "Keep newer" decision for one conflict: the remote copy wins only when it
/// is strictly newer; local-newer and equal timestamps keep the local file.
pub(crate) fn keep_newer_resolution(local: &FileInfo, remote: &FileInfo) -> Resolution {
    if remote.modified > local.modified {
        Resolution::UseTheirs
    } else {
        Resolution::KeepMine
    }
}

// --- Selective Sync helpers ---

pub(crate) fn glob_matches(pattern: &str, path: &str) -> bool {
    // `*` / `?` wildcards, case-insensitive (the host's spelling of a path
    // often differs from what the user typed: "Mods/wickedwhims/..."). A
    // pattern without a `/` also matches the file name in any folder.
    let pattern = pattern.replace('\\', "/");
    let path = path.replace('\\', "/");
    let name = path.rsplit('/').next().unwrap_or(&path);
    crate::sync::diff::wildcard_match(&pattern, &path) || (!pattern.contains('/') && crate::sync::diff::wildcard_match(&pattern, name))
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct SyncConfig {
    #[serde(default)]
    pub exclude_patterns: Vec<String>,
    #[serde(default)]
    pub auto_backup_before_sync: bool,
    #[serde(default)]
    pub auto_backup_scheduled: bool,
    #[serde(default = "default_backup_interval")]
    pub auto_backup_interval_hours: u32,
    #[serde(default = "default_backup_max_count")]
    pub auto_backup_max_count: u32,
    /// Transfer speed limit in bytes/sec. 0 = unlimited.
    #[serde(default)]
    pub transfer_speed_limit: u64,
    /// Delete the game's registry `post_sync_delete` files (e.g. Sims 4
    /// localthumbcache.package) after a sync that received files.
    #[serde(default = "default_true")]
    pub clear_cache_after_sync: bool,
    /// Hide to the system tray instead of quitting when the main window is closed.
    #[serde(default)]
    pub close_to_tray: bool,
    /// Keep the previous version of every file a sync replaces or deletes
    /// (`commands::history`).
    #[serde(default = "default_true")]
    pub keep_file_history: bool,
    /// Per game: files never to sync (exact paths, any case). Unticking a
    /// plan row only lasted for that compare, and a pattern in Settings
    /// applied to every game.
    #[serde(default)]
    pub always_skip: std::collections::HashMap<String, Vec<String>>,
    /// The hosting port picked in Settings (lost on restart before).
    #[serde(default)]
    pub session_port: Option<u16>,
    /// Hosting: friends pass files they already have on to each other
    /// (`crate::room`), and a session takes `room::MAX_PARTY_PEERS`.
    #[serde(default = "default_true")]
    pub party_mode: bool,
}

/// Per game, so a list can't grow without bound.
const MAX_ALWAYS_SKIP: usize = 5000;

fn default_true() -> bool { true }
fn default_backup_interval() -> u32 { 4 }
fn default_backup_max_count() -> u32 { 5 }

// Manual Default so it agrees with the serde defaults. The derived Default gave
// interval 0 / max_count 0, which was persisted by any setter that started from
// a missing config file (e.g. set_exclude_patterns) — max_count 0 makes
// prune_auto_backups delete every auto-backup, including the one just created.
impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            exclude_patterns: Vec::new(),
            auto_backup_before_sync: false,
            auto_backup_scheduled: false,
            auto_backup_interval_hours: default_backup_interval(),
            auto_backup_max_count: default_backup_max_count(),
            transfer_speed_limit: 0,
            clear_cache_after_sync: true,
            close_to_tray: false,
            keep_file_history: true,
            always_skip: std::collections::HashMap::new(),
            session_port: None,
            party_mode: true,
        }
    }
}

pub fn read_sync_config() -> SyncConfig {
    utils::read_json_strict(&utils::sync_config_path()).ok().flatten().unwrap_or_default()
}

/// Change the saved settings. One change at a time (two setters used to each
/// read the old file, and one change was lost), and never from defaults
/// standing in for a file that couldn't be read: flipping one toggle then
/// wiped the exclude patterns, backup schedule and every other setting.
pub(crate) fn update_sync_config(change: impl FnOnce(&mut SyncConfig)) -> Result<(), String> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = utils::sync_config_path();
    let mut config: SyncConfig = utils::read_json_strict(&path)?.unwrap_or_default();
    change(&mut config);
    utils::write_json_atomic(&path, &config)
}

pub(crate) fn read_exclude_patterns() -> Vec<String> {
    read_sync_config().exclude_patterns
}

/// The plan's pre-unticked files: those matching an exclude pattern or on the
/// game's always-skip list (any case). Returns (excluded, always skipped).
fn preselect_excluded(paths: &[&str], patterns: &[String], always_skip: &[String]) -> (Vec<String>, Vec<String>) {
    let skips: HashSet<String> = always_skip.iter().map(|p| p.to_lowercase()).collect();
    let (mut excluded, mut always) = (Vec::new(), Vec::new());
    for path in paths {
        let skipped = skips.contains(&path.to_lowercase());
        if skipped {
            always.push(path.to_string());
        }
        if skipped || patterns.iter().any(|pat| glob_matches(pat, path)) {
            excluded.push(path.to_string());
        }
    }
    (excluded, always)
}

/// Add `path` to (or take it off) the active game's always-skip list.
/// Returns the game's list.
#[tauri::command]
pub async fn set_always_skip(
    state: tauri::State<'_, Arc<Mutex<AppState>>>,
    game_id: String,
    path: String,
    skip: bool,
) -> Result<Vec<String>, String> {
    crate::utils::validate_relative(&path)?;
    let game = {
        let st = state.lock().await;
        crate::commands::files::resolve_game(&st, &game_id)?
    };
    let mut list = Vec::new();
    update_sync_config(|config| {
        let entry = config.always_skip.entry(game.clone()).or_default();
        entry.retain(|p| !p.eq_ignore_ascii_case(&path));
        if skip && entry.len() < MAX_ALWAYS_SKIP {
            entry.push(path.clone());
        }
        list = entry.clone();
        if entry.is_empty() {
            config.always_skip.remove(&game);
        }
    })?;
    // The open plan says so right away (a row's badge).
    let mut st = state.lock().await;
    for conn in st.connections.values_mut() {
        if let Some(plan) = conn.sync_plan.as_mut().filter(|p| p.game_id == game) {
            plan.always_skipped.retain(|p| !p.eq_ignore_ascii_case(&path));
            if skip {
                plan.always_skipped.push(path.clone());
            }
        }
    }
    Ok(list)
}

#[tauri::command]
pub async fn update_sync_selection(
    state: tauri::State<'_, Arc<Mutex<AppState>>>,
    peer_id: String,
    excluded_paths: Vec<String>,
) -> Result<SyncPlan, String> {
    let mut app_state = state.lock().await;

    let conn = app_state
        .connections
        .get_mut(&peer_id)
        .ok_or("Peer not found")?;

    if conn.is_syncing {
        return Err("Cannot modify selection while sync is in progress".to_string());
    }

    if let Some(ref mut plan) = conn.sync_plan {
        plan.excluded = excluded_paths;

        let excluded: HashSet<String> = plan.excluded.iter().cloned().collect();
        let total: u64 = plan
            .actions
            .iter()
            .filter(|action| {
                let path = match action {
                    SyncAction::SendToRemote(f) => &f.relative_path,
                    SyncAction::ReceiveFromRemote(f) => &f.relative_path,
                    SyncAction::Conflict { local, .. } => &local.relative_path,
                    SyncAction::Delete(_) => return true,
                };
                !excluded.contains(path)
            })
            .map(|action| match action {
                SyncAction::SendToRemote(f) => f.size,
                SyncAction::ReceiveFromRemote(f) => f.size,
                SyncAction::Conflict { local, remote } => local.size.max(remote.size),
                SyncAction::Delete(_) => 0,
            })
            .sum();
        plan.total_bytes = total;
    }

    conn.sync_plan
        .clone()
        .ok_or_else(|| "No sync plan available".to_string())
}

#[tauri::command]
pub async fn set_exclude_patterns(patterns: Vec<String>) -> Result<(), String> {
    if patterns.len() > 100 {
        return Err("Too many exclude patterns (max 100)".to_string());
    }
    for pat in &patterns {
        if pat.len() > 256 {
            return Err("Pattern too long (max 256 characters)".to_string());
        }
        if pat.contains("..") || pat.contains('\0') {
            return Err("Invalid pattern: contains path traversal or null bytes".to_string());
        }
    }

    update_sync_config(|config| {
        config.exclude_patterns = patterns;
    })
}

#[tauri::command]
pub async fn get_exclude_patterns() -> Result<Vec<String>, String> {
    Ok(read_exclude_patterns())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_writer_lists_each_file_once() {
        let mut cp = SyncCheckpoint {
            game: "g".into(),
            peer_id: "p".into(),
            plan_hash: "h".into(),
            completed_files: vec!["Mods/a.package".into()],
            total_files: 3,
            total_bytes: 3,
            started_at: 0,
        };
        // Disabled (an auto-pull): never touches the real checkpoint file.
        let mut w = CheckpointWriter::new(&cp, false);
        w.file_done(&mut cp, "Mods/a.package");
        w.file_done(&mut cp, "Mods/b.package");
        w.file_done(&mut cp, "Mods/b.package");
        assert_eq!(cp.completed_files, vec!["Mods/a.package".to_string(), "Mods/b.package".to_string()]);
    }

    #[test]
    fn a_resumed_sync_extends_the_first_attempts_record() {
        use crate::commands::undo::{KeptVersion, RecordedFile, SyncRecord};
        let f = |p: &str| RecordedFile { relative_path: p.into(), size: 1, mtime_ms: 1, hash: "h".into() };
        let rec = |id: &str, plan: Option<&str>, replaced: Vec<RecordedFile>, backup: Option<&str>| SyncRecord {
            sync_id: id.into(), created_at: 1, game: "sims4".into(), base_path: "C:/g".into(),
            presync_backup_id: backup.map(str::to_string), added: vec![], replaced, deleted: vec![],
            history_versions: vec![KeptVersion { path: format!("Mods/{id}.package"), hash: "x".into(), mtime_ms: None }],
            plan_hash: plan.map(str::to_string),
        };
        let first = rec("one", Some("P"), vec![f("Mods/one.package")], Some("b1"));
        let resumed = rec("two", Some("P"), vec![f("Mods/two.package")], Some("b2"));
        let m = merge_resumed_record(&first, &resumed).expect("same plan: merged");
        let paths: Vec<&str> = m.replaced.iter().map(|r| r.relative_path.as_str()).collect();
        assert_eq!(paths, ["Mods/one.package", "Mods/two.package"]);
        assert_eq!(m.presync_backup_id.as_deref(), Some("b1"), "the first backup holds the first part");
        assert_eq!(m.history_versions.len(), 2, "the resumed part comes back from history");
        assert!(merge_resumed_record(&first, &rec("three", Some("Q"), vec![], None)).is_none(), "another plan replaces the record");
        assert!(merge_resumed_record(&rec("old", None, vec![], None), &resumed).is_none(), "records from before plan hashes");
    }

    #[test]
    fn auto_pull_record_merges_into_the_same_folder_only() {
        use crate::commands::undo::{RecordedFile, SyncRecord};
        let f = |p: &str| RecordedFile { relative_path: p.into(), size: 1, mtime_ms: 1, hash: "h".into() };
        let rec = |id: &str, base: &str, added: Vec<RecordedFile>, replaced: Vec<RecordedFile>| SyncRecord {
            sync_id: id.into(), created_at: 1, game: "sims4".into(), base_path: base.into(),
            presync_backup_id: Some("b".into()), added, replaced, deleted: vec!["Mods/gone.package".into()], history_versions: vec![], plan_hash: None,
        };
        let prev = rec("manual", "C:/g", vec![f("Mods/a.package")], vec![f("Mods/r.package")]);
        let new = rec("auto", "C:/g", vec![f("Mods/a.package"), f("Mods/b.package")], vec![]);
        let m = merge_auto_pull_record(prev.clone(), new);
        assert_eq!(m.sync_id, "manual");
        assert_eq!(m.replaced.len(), 1);
        assert_eq!(m.deleted.len(), 1);
        assert_eq!(m.presync_backup_id.as_deref(), Some("b"));
        assert_eq!(m.added.iter().map(|x| x.relative_path.as_str()).collect::<Vec<_>>(), vec!["Mods/a.package", "Mods/b.package"]);
        let other = rec("auto", "D:/elsewhere", vec![f("Mods/c.package")], vec![]);
        assert_eq!(merge_auto_pull_record(prev, other).sync_id, "auto", "a record for another folder isn't merged");
    }

    #[test]
    fn test_glob_matches_wildcard_all() {
        assert!(glob_matches("*", "anything/goes/here.txt"));
    }

    #[test]
    fn test_glob_matches_extension() {
        assert!(glob_matches("*.ts4script", "Mods/drama.ts4script"));
        assert!(glob_matches("*.package", "Mods/sub/cc.package"));
        assert!(!glob_matches("*.ts4script", "Mods/cc.package"));
    }

    #[test]
    fn test_glob_matches_prefix() {
        assert!(glob_matches("Mods/*", "Mods/file.package"));
        assert!(glob_matches("Mods/*", "Mods/sub/deep.package"));
        assert!(!glob_matches("Mods/*", "Saves/game.save"));
    }

    #[test]
    fn test_glob_matches_exact() {
        assert!(glob_matches("Mods/specific.package", "Mods/specific.package"));
        assert!(!glob_matches("Mods/specific.package", "Mods/other.package"));
    }

    #[test]
    fn test_glob_matches_ignores_case_and_matches_names() {
        assert!(glob_matches("Mods/WickedWhims/*", "Mods/wickedwhims/core.package"));
        assert!(glob_matches("*.package", "Mods/X.PACKAGE"));
        assert!(glob_matches("readme.txt", "Mods/SomeMod/ReadMe.txt"), "a bare name matches in any folder");
        assert!(!glob_matches("Mods/readme.txt", "Mods/SomeMod/readme.txt"), "a path stays a path");
        assert!(glob_matches("Mods/*/big_*.package", "Mods/Hair/big_bun.package"));
    }

    #[test]
    fn test_glob_matches_backslash_normalization() {
        assert!(glob_matches("Mods\\*", "Mods/file.package"));
        assert!(glob_matches("Mods/*", "Mods\\file.package"));
    }

    // --- SyncConfig tests ---

    #[test]
    fn test_sync_config_default_has_zero_speed_limit() {
        let config = SyncConfig::default();
        assert_eq!(config.transfer_speed_limit, 0);
        assert!(!config.auto_backup_before_sync);
        assert!(!config.auto_backup_scheduled);
        // Default must agree with the serde defaults (never 0 — see impl Default)
        assert_eq!(config.auto_backup_interval_hours, 4);
        assert_eq!(config.auto_backup_max_count, 5);
    }

    #[test]
    fn test_sync_config_default_matches_serde_defaults() {
        let from_empty: SyncConfig = serde_json::from_str(r#"{"exclude_patterns": []}"#).unwrap();
        let def = SyncConfig::default();
        assert_eq!(from_empty.auto_backup_interval_hours, def.auto_backup_interval_hours);
        assert_eq!(from_empty.auto_backup_max_count, def.auto_backup_max_count);
    }

    #[test]
    fn always_skipped_files_start_unticked_whatever_their_case() {
        let (excluded, always) = preselect_excluded(
            &["Mods/a.package", "Mods/b.ts4script", "Saves/s.save"],
            &["*.ts4script".to_string()],
            &["mods/A.package".to_string()],
        );
        assert_eq!(excluded, ["Mods/a.package", "Mods/b.ts4script"]);
        assert_eq!(always, ["Mods/a.package"], "only the listed one says 'always'");
    }

    #[test]
    fn test_sync_config_roundtrip_with_speed_limit() {
        let config = SyncConfig {
            exclude_patterns: vec!["*.tmp".to_string()],
            auto_backup_before_sync: true,
            auto_backup_scheduled: false,
            auto_backup_interval_hours: 4,
            auto_backup_max_count: 5,
            transfer_speed_limit: 10_485_760, // 10 MB/s
            clear_cache_after_sync: false,
            close_to_tray: true,
            keep_file_history: false,
            always_skip: Default::default(),
            session_port: None,
            party_mode: true,
        };
        let json = serde_json::to_string(&config).expect("serialize");
        let parsed: SyncConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.transfer_speed_limit, 10_485_760);
        assert_eq!(parsed.exclude_patterns, vec!["*.tmp"]);
        assert!(parsed.auto_backup_before_sync);
        assert!(!parsed.keep_file_history);
        // Older config files have no such field: history is on for them.
        let old: SyncConfig = serde_json::from_str("{}").unwrap();
        assert!(old.keep_file_history);
    }

    #[test]
    fn test_sync_config_missing_speed_limit_defaults_to_zero() {
        // Simulates loading a config file from before speed limit was added
        let json = r#"{"exclude_patterns": [], "auto_backup_before_sync": false}"#;
        let config: SyncConfig = serde_json::from_str(json).expect("deserialize");
        assert_eq!(config.transfer_speed_limit, 0);
    }

    // --- SyncHistoryEntry tests ---

    #[test]
    fn test_sync_history_entry_roundtrip() {
        let entry = SyncHistoryEntry {
            timestamp: 1711548000,
            game: "sims4".to_string(),
            peer_name: "Alice".to_string(),
            files_synced: 42,
            total_bytes: 1073741824,
            errors: vec![],
            direction: "received".to_string(),
            duration_ms: 0,
            cancelled: false,
        };
        let json = serde_json::to_string(&entry).expect("serialize");
        let parsed: SyncHistoryEntry = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.game, "sims4");
        assert_eq!(parsed.peer_name, "Alice");
        assert_eq!(parsed.files_synced, 42);
        assert_eq!(parsed.total_bytes, 1073741824);
        assert!(parsed.errors.is_empty());
        assert_eq!(parsed.direction, "received");
    }

    #[test]
    fn test_sync_history_entry_with_errors() {
        let entry = SyncHistoryEntry {
            timestamp: 1711548000,
            game: "terraria".to_string(),
            peer_name: "Bob".to_string(),
            files_synced: 10,
            total_bytes: 5000,
            errors: vec!["Mods/broken.tmod: hash mismatch".to_string()],
            direction: "bidirectional".to_string(),
            duration_ms: 0,
            cancelled: false,
        };
        let json = serde_json::to_string(&entry).expect("serialize");
        let parsed: SyncHistoryEntry = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.errors.len(), 1);
        assert!(parsed.errors[0].contains("hash mismatch"));
    }

    #[test]
    fn test_sync_config_clear_cache_defaults_true() {
        let config: SyncConfig = serde_json::from_str(r#"{"exclude_patterns": []}"#).unwrap();
        assert!(config.clear_cache_after_sync);
        assert!(SyncConfig::default().clear_cache_after_sync);
    }

    #[test]
    fn test_sync_history_entry_missing_duration_defaults_zero() {
        let json = r#"{"timestamp":1,"game":"sims4","peer_name":"A","files_synced":1,"total_bytes":10,"errors":[],"direction":"received"}"#;
        let parsed: SyncHistoryEntry = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.duration_ms, 0);
    }

    fn hist(bytes: u64, ms: u64) -> SyncHistoryEntry {
        SyncHistoryEntry {
            timestamp: 0,
            game: "sims4".to_string(),
            peer_name: "A".to_string(),
            files_synced: 1,
            total_bytes: bytes,
            errors: vec![],
            direction: "received".to_string(),
            duration_ms: ms,
            cancelled: false,
        }
    }

    #[test]
    fn test_keep_newer_resolution() {
        let f = |modified: u64| FileInfo {
            relative_path: "Mods/a.package".into(),
            size: 1,
            hash: "h".into(),
            modified,
            file_type: "Mod".into(),
        };
        assert_eq!(keep_newer_resolution(&f(200), &f(100)), Resolution::KeepMine);
        assert_eq!(keep_newer_resolution(&f(100), &f(200)), Resolution::UseTheirs);
        assert_eq!(keep_newer_resolution(&f(100), &f(100)), Resolution::KeepMine);
    }

    #[test]
    fn test_typical_speed_none_without_usable_history() {
        assert_eq!(typical_speed(&[], 5), None);
        assert_eq!(typical_speed(&[hist(100, 0), hist(0, 1000)], 5), None);
    }

    #[test]
    fn test_typical_speed_median_of_recent() {
        // 1000 B/s, 3000 B/s, 2000 B/s -> median 2000
        let h = vec![hist(1000, 1000), hist(3000, 1000), hist(2000, 1000)];
        assert_eq!(typical_speed(&h, 5), Some(2000));
        // Even count averages the middle two
        let h = vec![hist(1000, 1000), hist(3000, 1000)];
        assert_eq!(typical_speed(&h, 5), Some(2000));
    }

    #[test]
    fn test_typical_speed_uses_only_last_n() {
        // Oldest entries are slow; only the last 2 (fast) should count.
        let h = vec![hist(1, 1000), hist(1, 1000), hist(1, 1000), hist(8000, 1000), hist(8000, 1000)];
        assert_eq!(typical_speed(&h, 2), Some(8000));
        // Unusable entries are skipped, not counted toward the sample.
        let h = vec![hist(4000, 1000), hist(100, 0)];
        assert_eq!(typical_speed(&h, 1), Some(4000));
    }

    // --- Conflict resolution / receive targets ---

    fn fi(path: &str, hash: &str) -> FileInfo {
        FileInfo {
            relative_path: path.into(),
            size: 1,
            hash: hash.into(),
            modified: 0,
            file_type: "Mod".into(),
        }
    }

    fn conflict_plan(local: &str, remote: &str) -> SyncPlan {
        SyncPlan {
            actions: vec![SyncAction::Conflict { local: fi(local, "mine"), remote: fi(remote, "theirs") }],
            game_id: "sims4".into(),
            base_path: "C:/Game".into(),
            ..Default::default()
        }
    }

    fn receives(plan: &SyncPlan) -> Vec<String> {
        plan.actions
            .iter()
            .filter_map(|a| match a {
                SyncAction::ReceiveFromRemote(f) => Some(f.relative_path.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn use_theirs_writes_to_the_local_disabled_path_if_unchanged() {
        let mut plan = conflict_plan("Mods/x.package.disabled", "Mods/x.package");
        assert!(apply_resolution(&mut plan, "Mods/x.package.disabled", Resolution::UseTheirs, |_| false).unwrap());
        assert_eq!(receives(&plan), vec!["Mods/x.package"]);
        let recv = match &plan.actions[0] { SyncAction::ReceiveFromRemote(f) => f.clone(), _ => unreachable!() };
        let (remote, local, policy) = receive_target(&plan, &recv);
        assert_eq!(remote, "Mods/x.package");
        assert_eq!(local, "Mods/x.package.disabled");
        assert_eq!(policy, transfer::ReplacePolicy::ReplaceIfHash("mine".into()));
    }

    #[test]
    fn plain_receive_never_replaces() {
        let plan = SyncPlan::default();
        let (remote, local, policy) = receive_target(&plan, &fi("Mods/a.package", "h"));
        assert_eq!((remote.as_str(), local.as_str()), ("Mods/a.package", "Mods/a.package"));
        assert_eq!(policy, transfer::ReplacePolicy::MustNotExist);
    }

    #[test]
    fn keep_both_picks_a_free_name_and_re_resolving_replaces_it() {
        let mut plan = conflict_plan("Mods/x.package", "Mods/x.package");
        // `x_remote.package` exists on the host: using it would hijack that download.
        let taken = |c: &str| crate::sync::diff::match_key(c) == "mods/x_remote.package";
        apply_resolution(&mut plan, "Mods/x.package", Resolution::KeepBoth, taken).unwrap();
        assert_eq!(receives(&plan), vec!["Mods/x_remote2.package"]);
        let recv = fi("Mods/x_remote2.package", "theirs");
        let (remote, local, policy) = receive_target(&plan, &recv);
        assert_eq!((remote.as_str(), local.as_str()), ("Mods/x.package", "Mods/x_remote2.package"));
        assert_eq!(policy, transfer::ReplacePolicy::MustNotExist);

        // Change of mind: only the new resolution's download stays queued.
        apply_resolution(&mut plan, "Mods/x.package", Resolution::UseTheirs, taken).unwrap();
        assert_eq!(receives(&plan), vec!["Mods/x.package"]);
        assert!(plan.keep_both.is_empty());
        apply_resolution(&mut plan, "Mods/x.package", Resolution::KeepMine, taken).unwrap();
        assert!(plan.actions.is_empty());
        assert!(plan.use_theirs.is_empty());
        assert!(!apply_resolution(&mut plan, "Mods/other.package", Resolution::KeepMine, taken).unwrap());
    }

    #[test]
    fn keep_both_suffix_goes_before_package_disabled() {
        let mut plan = conflict_plan("Mods/x.package.disabled", "Mods/x.package");
        apply_resolution(&mut plan, "Mods/x.package.disabled", Resolution::KeepBoth, |_| false).unwrap();
        assert_eq!(receives(&plan), vec!["Mods/x_remote.package.disabled"]);
    }

    #[test]
    fn recover_keep_temps_restores_missing_originals_only() {
        let base = std::env::temp_dir().join(format!("synccrate-keep-{}", uuid::Uuid::new_v4()));
        let mods = base.join("Mods").join("CC");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(mods.join("a.package.synccrate-keep-123.tmp"), b"mine").unwrap();
        std::fs::write(mods.join("b.package"), b"current").unwrap();
        std::fs::write(mods.join("b.package.synccrate-keep-456.tmp"), b"old").unwrap();
        let def = crate::registry::load_registry().games.into_iter().find(|g| g.id == "sims4").unwrap();
        let restored = recover_keep_temps(&base.to_string_lossy(), &def.content_types);
        assert_eq!(restored, 1);
        assert_eq!(std::fs::read(mods.join("a.package")).unwrap(), b"mine");
        assert_eq!(std::fs::read(mods.join("b.package")).unwrap(), b"current");
        assert!(mods.join("b.package.synccrate-keep-456.tmp").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dangerous_extension_sees_through_disabled_suffix() {
        assert!(utils::is_dangerous_extension("Mods/evil.exe"));
        assert!(utils::is_dangerous_extension("Mods/evil.EXE.disabled"));
        assert!(!utils::is_dangerous_extension("Mods/hair.package.disabled"));
        assert!(!utils::is_dangerous_extension("Mods/README"));
    }

    // --- SyncCheckpoint tests ---

    #[test]
    fn test_sync_checkpoint_roundtrip() {
        let cp = SyncCheckpoint {
            game: "sims4".to_string(),
            peer_id: "abc-123".to_string(),
            plan_hash: "deadbeef".to_string(),
            completed_files: vec!["Mods/a.package".to_string(), "Mods/b.package".to_string()],
            total_files: 10,
            total_bytes: 50000,
            started_at: 1711548000,
        };
        let json = serde_json::to_string(&cp).expect("serialize");
        let parsed: SyncCheckpoint = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.completed_files.len(), 2);
        assert_eq!(parsed.plan_hash, "deadbeef");
        assert_eq!(parsed.total_files, 10);
    }
}

#[tauri::command]
pub async fn get_auto_backup_config() -> Result<serde_json::Value, String> {
    let config = read_sync_config();
    Ok(serde_json::json!({
        "auto_backup_before_sync": config.auto_backup_before_sync,
        "auto_backup_scheduled": config.auto_backup_scheduled,
        "auto_backup_interval_hours": config.auto_backup_interval_hours,
        "auto_backup_max_count": config.auto_backup_max_count,
    }))
}

#[tauri::command]
pub async fn set_auto_backup_config(
    before_sync: bool,
    scheduled: bool,
    interval_hours: u32,
    max_count: u32,
) -> Result<(), String> {
    if !(1..=24).contains(&interval_hours) {
        return Err("Interval must be 1-24 hours".to_string());
    }
    if !(1..=20).contains(&max_count) {
        return Err("Max count must be 1-20".to_string());
    }

    update_sync_config(|config| {
        config.auto_backup_before_sync = before_sync;
        config.auto_backup_scheduled = scheduled;
        config.auto_backup_interval_hours = interval_hours;
        config.auto_backup_max_count = max_count;
    })
}

// --- Transfer speed limit ---

#[tauri::command]
pub async fn get_transfer_speed_limit() -> Result<u64, String> {
    Ok(read_sync_config().transfer_speed_limit)
}

#[tauri::command]
pub async fn set_transfer_speed_limit(limit: u64) -> Result<(), String> {
    update_sync_config(|config| {
        config.transfer_speed_limit = limit;
    })?;
    // Applies to the next chunk of every running upload, not just new ones.
    crate::network::limiter::set_rate(limit);
    Ok(())
}

#[tauri::command]
pub async fn get_clear_cache_after_sync() -> Result<bool, String> {
    Ok(read_sync_config().clear_cache_after_sync)
}

#[tauri::command]
pub async fn set_clear_cache_after_sync(enabled: bool) -> Result<(), String> {
    update_sync_config(|config| {
        config.clear_cache_after_sync = enabled;
    })
}

#[tauri::command]
pub async fn get_keep_file_history() -> Result<bool, String> {
    Ok(read_sync_config().keep_file_history)
}

#[tauri::command]
pub async fn set_keep_file_history(enabled: bool) -> Result<(), String> {
    update_sync_config(|config| {
        config.keep_file_history = enabled;
    })
}

/// Read the current transfer speed limit (called from transfer layer).
pub fn get_speed_limit() -> u64 {
    read_sync_config().transfer_speed_limit
}

// --- Sync history ---

#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct SyncHistoryEntry {
    pub timestamp: u64,
    pub game: String,
    pub peer_name: String,
    pub files_synced: u64,
    pub total_bytes: u64,
    pub errors: Vec<String>,
    pub direction: String,
    /// Wall-clock transfer time; 0 for entries recorded before this existed.
    #[serde(default)]
    pub duration_ms: u64,
    /// The user stopped the sync before it finished.
    #[serde(default)]
    pub cancelled: bool,
}

fn sync_history_path() -> std::path::PathBuf {
    utils::config_root().join("synccrate").join("sync_history.json")
}

pub fn append_sync_history(entry: SyncHistoryEntry) {
    let path = sync_history_path();
    let mut history: Vec<SyncHistoryEntry> = match utils::read_json_strict(&path) {
        Ok(h) => h.unwrap_or_default(),
        Err(e) => {
            log::warn!("{e}; not adding to the sync history");
            return;
        }
    };
    history.push(entry);
    // Keep last 100 entries
    if history.len() > 100 {
        history = history.split_off(history.len() - 100);
    }
    if let Err(e) = utils::write_json_atomic(&path, &history) {
        log::warn!("{e}");
    }
}

#[tauri::command]
pub async fn get_sync_history() -> Result<Vec<SyncHistoryEntry>, String> {
    let path = sync_history_path();
    if path.exists() {
        let data = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let history: Vec<SyncHistoryEntry> = serde_json::from_str(&data).map_err(|e| e.to_string())?;
        Ok(history)
    } else {
        Ok(Vec::new())
    }
}

/// Median bytes/sec over the most recent `sample` history entries that have a
/// measured duration and moved data. `None` when there is no usable history.
pub(crate) fn typical_speed(history: &[SyncHistoryEntry], sample: usize) -> Option<u64> {
    let mut speeds: Vec<u64> = history
        .iter()
        .rev()
        .filter(|e| e.duration_ms > 0 && e.total_bytes > 0)
        .take(sample)
        .map(|e| (e.total_bytes as u128 * 1000 / e.duration_ms as u128) as u64)
        .collect();
    if speeds.is_empty() {
        return None;
    }
    speeds.sort_unstable();
    let mid = speeds.len() / 2;
    Some(if speeds.len() % 2 == 0 {
        (speeds[mid - 1] + speeds[mid]) / 2
    } else {
        speeds[mid]
    })
}

/// Typical transfer speed (bytes/sec) from recent syncs, for the pre-sync estimate.
#[tauri::command]
pub async fn get_typical_transfer_speed() -> Result<Option<u64>, String> {
    let history = get_sync_history().await.unwrap_or_default();
    Ok(typical_speed(&history, 5))
}

#[tauri::command]
pub async fn clear_sync_history() -> Result<(), String> {
    let path = sync_history_path();
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}
