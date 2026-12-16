//! Sims 4 Tray gallery: saved households, lots and rooms, the CC each one
//! uses, and getting what's missing from the host (`crate::sims_tray`).
//! Everything here reads; downloads go through the pack plan and the normal
//! `execute_sync`, so permissions, backups and history apply as usual.
use crate::sims_tray::{self, CcIndex, CcIndexFile, TrayGroup, TrayKind};
use crate::state::{AppState, FileInfo, SessionType};
use serde::Serialize;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

const SIMS4: &str = "sims4";
const TRAY: &str = "Tray/";
const MODS: &str = "Mods/";

#[derive(Debug, Clone, Serialize)]
pub struct TrayItemView {
    /// The instance id in hex, as in the file names.
    pub key: String,
    pub kind: Option<TrayKind>,
    pub name: String,
    pub description: String,
    pub files: Vec<String>,
    pub size: u64,
    pub modified: u64,
    pub has_thumbnail: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CcFile {
    pub path: String,
    pub disabled: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TrayCcView {
    pub key: String,
    /// Your packages this item uses.
    pub used: Vec<CcFile>,
    /// Host packages with CC it uses that you have nowhere.
    pub from_host: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum HostCc {
    /// Not joined to a host.
    None,
    /// The host's SyncCrate is older than 0.9.
    Unsupported,
    Checked { files: usize },
    Failed { message: String },
}

#[derive(Debug, Clone, Serialize)]
pub struct TrayCcReport {
    pub items: Vec<TrayCcView>,
    pub host: HostCc,
}

fn key_of(g: &TrayGroup) -> String {
    format!("{:016x}", g.instance)
}

/// A regular file of at most `max` bytes (never a link: Tray and Mods come
/// from friends).
fn read_capped(path: &Path, max: u64) -> Option<Vec<u8>> {
    let md = std::fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file() && m.len() <= max)?;
    let b = std::fs::read(path).ok()?;
    (b.len() as u64 == md.len()).then_some(b)
}

/// The active Sims 4 folder and its scanned Tray and Mods files; None for
/// any other game.
async fn sims4_files(state: &Arc<Mutex<AppState>>) -> Result<Option<(String, Vec<FileInfo>, Vec<FileInfo>)>, String> {
    let s = state.lock().await;
    if s.active_game != SIMS4 {
        return Ok(None);
    }
    let base = s.active_game_path()?;
    let (mut tray, mut mods) = (Vec::new(), Vec::new());
    for f in s.local_manifest.files.values() {
        if f.relative_path.starts_with(TRAY) {
            tray.push(f.clone());
        } else if f.relative_path.starts_with(MODS) && crate::mod_meta::is_package(&f.relative_path) {
            mods.push(f.clone());
        }
    }
    Ok(Some((base, tray, mods)))
}

fn items(base: &str, tray: &[FileInfo]) -> Vec<TrayItemView> {
    let by_path: std::collections::HashMap<&str, &FileInfo> = tray.iter().map(|f| (f.relative_path.as_str(), f)).collect();
    let paths: Vec<String> = tray.iter().map(|f| f.relative_path.clone()).collect();
    let mut out: Vec<TrayItemView> = sims_tray::group(&paths)
        .into_iter()
        .filter_map(|g| {
            let item = g.item.as_deref()?;
            let bytes = crate::utils::safe_join(base, item).ok().and_then(|p| read_capped(&p, sims_tray::MAX_TRAY_FILE_BYTES))?;
            let meta = sims_tray::read_item_meta(&bytes)?;
            let mut files: Vec<String> = std::iter::once(item.to_string()).chain(g.data.iter().cloned()).chain(g.thumbs.iter().cloned()).collect();
            files.sort();
            let infos = files.iter().filter_map(|p| by_path.get(p.as_str()));
            let (size, modified) = infos.fold((0, 0), |(s, m), f| (s + f.size, m.max(f.modified)));
            Some(TrayItemView {
                key: key_of(&g),
                // The file name has the kind too, for an item whose metadata doesn't.
                kind: meta.kind.or(TrayKind::from_type(g.item_type.into())),
                name: meta.name,
                description: meta.description,
                files,
                size,
                modified,
                has_thumbnail: !g.thumbs.is_empty(),
            })
        })
        .collect();
    out.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.name.cmp(&b.name)));
    out
}

#[tauri::command]
pub async fn list_tray_items(state: tauri::State<'_, Arc<Mutex<AppState>>>) -> Result<Vec<TrayItemView>, String> {
    let Some((base, tray, _)) = sims4_files(state.inner()).await? else { return Ok(Vec::new()) };
    tokio::task::spawn_blocking(move || items(&base, &tray)).await.map_err(|e| e.to_string())
}

/// The item's picture as a `data:` URL; None when none of its thumbnails
/// decode (see `sims_tray::decode_thumbnail`).
#[tauri::command]
pub async fn get_tray_thumbnail(state: tauri::State<'_, Arc<Mutex<AppState>>>, key: String) -> Result<Option<String>, String> {
    // One call per card as it scrolls in: only this item's few files, not
    // the whole Tray (and no Mods) copied under the AppState lock.
    let (base, paths) = {
        let s = state.lock().await;
        let Ok(instance) = u64::from_str_radix(&key, 16) else { return Ok(None) };
        if s.active_game != SIMS4 {
            return Ok(None);
        }
        // By parsed id, not by text: a name without the leading zeros (made
        // by a tool, not the game) still groups into this item.
        let paths: Vec<String> = s
            .local_manifest
            .files
            .keys()
            .filter(|p| {
                p.strip_prefix(TRAY)
                    .and_then(|rest| sims_tray::parse_file_name(rest.rsplit('/').next().unwrap_or(rest)))
                    .is_some_and(|f| f.instance == instance)
            })
            .cloned()
            .collect();
        (s.active_game_path()?, paths)
    };
    tokio::task::spawn_blocking(move || {
        use base64::Engine as _;
        let g = sims_tray::group(&paths).into_iter().find(|g| key_of(g) == key)?;
        g.thumbs.iter().find_map(|t| {
            let bytes = read_capped(&crate::utils::safe_join(&base, t).ok()?, sims_tray::MAX_THUMBNAIL_BYTES)?;
            let jpeg = sims_tray::decode_thumbnail(&bytes)?;
            Some(format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(jpeg)))
        })
    })
    .await
    .map_err(|e| e.to_string())
}

/// Index of `files` (Mods packages), each read through the package cache.
fn local_index(base: &str, files: &[FileInfo]) -> CcIndex {
    use rayon::prelude::*;
    let ids: Vec<(String, Vec<u64>)> = files
        .par_iter()
        .filter_map(|f| {
            let path = crate::utils::safe_join(base, &f.relative_path).ok()?;
            Some((f.relative_path.clone(), crate::mod_meta::package_cc_ids(&path).to_vec()))
        })
        .collect();
    CcIndex::from_files(ids)
}

/// The host's last index, by what it was built from (folder, file list
/// generation, permissions), and whether a build is running.
type HostIndexKey = (String, u64, usize, String);
static HOST_INDEX: std::sync::Mutex<Option<(HostIndexKey, Arc<Vec<CcIndexFile>>)>> = std::sync::Mutex::new(None);
static BUILDING: std::sync::Mutex<Option<HostIndexKey>> = std::sync::Mutex::new(None);
/// How long a request waits for a build before answering "not ready".
static READY_WAIT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(2_000);

#[cfg(test)]
pub fn set_ready_wait_ms(ms: u64) {
    READY_WAIT_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

fn cached(key: &HostIndexKey) -> Option<Arc<Vec<CcIndexFile>>> {
    HOST_INDEX.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(k, _)| k == key).map(|(_, v)| v.clone())
}

/// Host side of `CcIndexRequest`: the shared, enabled Sims 4 packages the
/// host would serve in its manifest (empty for any other game), and whether
/// it's still being built. A cold 20k-package Mods folder takes minutes, so
/// it's built in the background and the friend asks again: answering only
/// when done kept the friend's stream (chat, syncs) waiting all that time.
pub(crate) async fn host_cc_index(state: &Arc<Mutex<AppState>>) -> (Vec<CcIndexFile>, bool) {
    let Some((key, files)) = host_index_input(state).await else { return (Vec::new(), false) };
    if let Some(ready) = cached(&key) {
        return ((*ready).clone(), false);
    }
    let start = {
        let mut b = BUILDING.lock().unwrap_or_else(|e| e.into_inner());
        let start = b.as_ref() != Some(&key);
        if start {
            *b = Some(key.clone());
        }
        start
    };
    if start {
        let (k, base) = (key.clone(), key.0.clone());
        tokio::task::spawn_blocking(move || {
            let built = Arc::new(local_index(&base, &files).encode());
            *HOST_INDEX.lock().unwrap_or_else(|e| e.into_inner()) = Some((k.clone(), built));
            let mut b = BUILDING.lock().unwrap_or_else(|e| e.into_inner());
            if b.as_ref() == Some(&k) {
                *b = None;
            }
        });
    }
    let wait = std::time::Duration::from_millis(READY_WAIT_MS.load(std::sync::atomic::Ordering::Relaxed));
    let started = std::time::Instant::now();
    loop {
        if let Some(ready) = cached(&key) {
            return ((*ready).clone(), false);
        }
        if started.elapsed() >= wait {
            return (Vec::new(), true);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

async fn host_index_input(state: &Arc<Mutex<AppState>>) -> Option<(HostIndexKey, Vec<FileInfo>)> {
    {
        let s = state.lock().await;
        if s.active_game != SIMS4 {
            return None;
        }
        let base = s.active_game_path().ok()?;
        let files: Vec<FileInfo> = s
            .local_manifest
            .files
            .values()
            .filter(|f| {
                f.relative_path.starts_with(MODS)
                    && f.relative_path.to_ascii_lowercase().ends_with(".package")
                    && s.is_file_info_allowed(f)
            })
            .cloned()
            .collect();
        // Permissions change what's shared without a rescan.
        let perms = format!("{:?}", { let mut p: Vec<_> = s.folder_permissions.iter().collect(); p.sort(); p });
        let key = (base, s.local_manifest.generated_at, files.len(), perms);
        Some((key, files))
    }
}

/// The CC `data` (an item's data files) uses: the local packages, and the
/// host's for ids no local package has. Pure, for tests.
pub(crate) fn match_item(key: String, data: &[Vec<u8>], local: &CcIndex, host: Option<&CcIndex>, local_paths: &HashSet<String>) -> TrayCcView {
    let known = |id: u64| local.contains(id) || host.is_some_and(|h| h.contains(id));
    let ids: BTreeSet<u64> = data.iter().flat_map(|b| sims_tray::referenced_ids(b, known)).collect();
    let mut used = BTreeSet::new();
    let mut from_host = BTreeSet::new();
    for id in ids {
        if local.contains(id) {
            used.extend(local.files_with(id).map(str::to_string));
        } else if let Some(h) = host {
            // A file you have under the same name but older, without this id,
            // would be a conflict, not a download: leave it to a normal sync.
            from_host.extend(h.files_with(id).filter(|p| !local_paths.contains(&crate::sync::diff::match_key(p))).map(str::to_string));
        }
    }
    TrayCcView {
        key,
        used: used.into_iter().map(|path| CcFile { disabled: crate::sync::diff::is_disabled_path(&path), path }).collect(),
        from_host: from_host.into_iter().collect(),
    }
}

/// The host's index: cached for the session, fetched on first use or when
/// `refresh` asks. A failure is cached too: the request holds the stream
/// (chat, the next sync) for up to its timeout, so only "Check again" retries.
async fn host_index(state: &Arc<Mutex<AppState>>, refresh: bool) -> (HostCc, Option<Arc<CcIndex>>) {
    // One fetch at a time: a check that comes in meanwhile (a rescan) waits
    // and takes its answer instead of sending the host another request.
    static FETCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static FETCHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seen = FETCHED.load(std::sync::atomic::Ordering::SeqCst);
    let _fetch = FETCH.lock().await;
    let refresh = refresh && FETCHED.load(std::sync::atomic::Ordering::SeqCst) == seen;
    let peer_id = {
        let s = state.lock().await;
        if s.session_type != SessionType::Client || s.active_game != SIMS4 {
            return (HostCc::None, None);
        }
        let Some(peer_id) = s.connections.keys().next().cloned() else { return (HostCc::None, None) };
        if !s.tray_cc_available {
            return (HostCc::Unsupported, None);
        }
        if !refresh {
            if let Some(index) = &s.host_cc_index {
                return (HostCc::Checked { files: index.files.len() }, Some(index.clone()));
            }
            if let Some(message) = &s.host_cc_error {
                return (HostCc::Failed { message: message.clone() }, None);
            }
        }
        peer_id
    };
    let result = match crate::network::transfer::request_cc_index(state, &peer_id).await {
        Ok(files) => Ok(Arc::new(tokio::task::spawn_blocking(move || CcIndex::decode(files)).await.unwrap_or_default())),
        Err(message) => Err(message),
    };
    let mut s = state.lock().await;
    // Left (maybe joined someone else) while it ran: this answer is about
    // another session, and the new one starts with an empty cache.
    if s.session_type != SessionType::Client || !s.connections.contains_key(&peer_id) {
        return (HostCc::None, None);
    }
    FETCHED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    match result {
        Ok(index) => {
            s.host_cc_index = Some(index.clone());
            s.host_cc_error = None;
            (HostCc::Checked { files: index.files.len() }, Some(index))
        }
        Err(message) => {
            s.host_cc_index = None;
            s.host_cc_error = Some(message.clone());
            (HostCc::Failed { message }, None)
        }
    }
}

/// The CC every item in `keys` (all items when None) uses, and what the
/// host could add. `refresh_host` asks the host again (after it added CC).
#[tauri::command]
pub async fn check_tray_cc(state: tauri::State<'_, Arc<Mutex<AppState>>>, keys: Option<Vec<String>>, refresh_host: bool) -> Result<TrayCcReport, String> {
    check_tray_cc_inner(state.inner(), keys, refresh_host).await
}

pub(crate) async fn check_tray_cc_inner(state: &Arc<Mutex<AppState>>, keys: Option<Vec<String>>, refresh_host: bool) -> Result<TrayCcReport, String> {
    let Some((base, tray, mods)) = sims4_files(state).await? else { return Ok(TrayCcReport { items: Vec::new(), host: HostCc::None }) };
    let (host, host_index) = host_index(state, refresh_host).await;
    let items = tokio::task::spawn_blocking(move || {
        let local = local_index(&base, &mods);
        let local_paths: HashSet<String> = mods.iter().map(|f| crate::sync::diff::match_key(&f.relative_path)).collect();
        let paths: Vec<String> = tray.into_iter().map(|f| f.relative_path).collect();
        let wanted: Option<HashSet<String>> = keys.map(|k| k.into_iter().collect());
        sims_tray::group(&paths)
            .into_iter()
            .filter(|g| wanted.as_ref().is_none_or(|w| w.contains(&key_of(g))))
            .map(|g| {
                let data: Vec<Vec<u8>> = g
                    .data
                    .iter()
                    .filter_map(|d| read_capped(&crate::utils::safe_join(&base, d).ok()?, sims_tray::MAX_TRAY_FILE_BYTES))
                    .collect();
                match_item(key_of(&g), &data, &local, host_index.as_deref(), &local_paths)
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(TrayCcReport { items, host })
}

/// A sync plan that downloads the host's CC these items are missing, as a
/// pack (`modpack::compute_pack_sync_plan`); run it with `execute_sync`.
#[tauri::command]
pub async fn plan_tray_cc(state: tauri::State<'_, Arc<Mutex<AppState>>>, keys: Vec<String>, peer_id: Option<String>) -> Result<crate::state::SyncPlan, String> {
    plan_tray_cc_inner(state.inner(), keys, peer_id).await
}

pub(crate) async fn plan_tray_cc_inner(state: &Arc<Mutex<AppState>>, keys: Vec<String>, peer_id: Option<String>) -> Result<crate::state::SyncPlan, String> {
    let report = check_tray_cc_inner(state, Some(keys), false).await?;
    let wanted: BTreeSet<String> = report.items.into_iter().flat_map(|i| i.from_host).collect();
    if wanted.is_empty() {
        return Err("The host has no CC these items are missing.".to_string());
    }
    // The CC list can be newer than the file list from when we joined ("Check
    // again" after the host added CC): without a fresh one, those files fell
    // out of the plan without a word.
    let id = state.lock().await.resolve_peer_id(peer_id.clone())?;
    crate::network::transfer::refresh_remote_manifest(state, &id).await?;
    let (files, gone) = {
        let s = state.lock().await;
        let conn = s.connections.get(&id).ok_or("Peer disconnected")?;
        let remote = conn.remote_manifest.as_ref().ok_or("No remote manifest available. Connect to a host first.")?;
        let (mut files, mut gone) = (Vec::new(), Vec::new());
        for p in &wanted {
            // Files the host shares only as a link go in too: the pack plan
            // turns them into "get it from the creator".
            let found = remote.files.get(p).map(|f| (f.size, f.hash.clone())).or_else(|| conn.remote_links.iter().find(|l| &l.path == p).map(|l| (l.size, l.hash.clone())));
            match found {
                Some((size, hash)) => files.push(crate::state::PackFile { relative_path: p.clone(), size, hash, url: None, label: None }),
                None => gone.push(p.clone()),
            }
        }
        (files, gone)
    };
    let pack = crate::state::ModPack {
        format_version: crate::commands::modpack::FORMAT_VERSION,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        game_id: SIMS4.to_string(),
        name: "Tray CC".to_string(),
        description: String::new(),
        author: String::new(),
        created_at: crate::utils::timestamp_now(),
        content_types: vec!["mods".to_string()],
        join: None,
        files,
    };
    let mut plan = crate::commands::modpack::compute_pack_sync_plan_inner(state, Some(id.clone()), pack).await?;
    if !gone.is_empty() {
        // The host stopped sharing these since its CC list: say so, like the
        // pack plan does for files a host doesn't have.
        plan.pack_unavailable.extend(gone);
        if let Some(stored) = state.lock().await.connections.get_mut(&id).and_then(|c| c.sync_plan.as_mut()) {
            stored.pack_unavailable = plan.pack_unavailable.clone();
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sims_tray::tests::encode_varint;

    const A: u64 = 0x8A12_3456_789A_BCDE;
    const B: u64 = 0x0852_54E6_CDD8_C3DA;
    const C: u64 = 0x9999_0000_1111_2222;

    fn household(ids: &[u64]) -> Vec<u8> {
        let mut b = vec![2, 0, 0, 0];
        for id in ids {
            b.push(0x20);
            encode_varint(*id, &mut b);
        }
        b
    }

    #[test]
    fn items_use_local_cc_and_the_host_fills_the_gaps() {
        let local = CcIndex::from_files([("Mods/a.package".to_string(), vec![A]), ("Mods/old.package.disabled".to_string(), vec![B])]);
        let host = CcIndex::from_files([
            ("Mods/a.package".to_string(), vec![A]),
            ("Mods/c.package".to_string(), vec![C]),
            ("Mods/c_merged.package".to_string(), vec![C, B]),
        ]);
        let local_paths: HashSet<String> = ["mods/a.package".to_string()].into();
        let data = [household(&[A, B]), C.to_le_bytes().to_vec()];
        let v = match_item("k".into(), &data, &local, Some(&host), &local_paths);
        assert_eq!(v.used, vec![CcFile { path: "Mods/a.package".into(), disabled: false }, CcFile { path: "Mods/old.package.disabled".into(), disabled: true }]);
        assert_eq!(v.from_host, ["Mods/c.package", "Mods/c_merged.package"], "B is local already, C isn't");

        let alone = match_item("k".into(), &data, &local, None, &local_paths);
        assert!(alone.from_host.is_empty() && alone.used.len() == 2);
    }

    #[test]
    fn a_host_file_you_have_by_name_is_not_offered() {
        let local = CcIndex::default();
        let host = CcIndex::from_files([("Mods/C.package".to_string(), vec![C])]);
        let local_paths: HashSet<String> = [crate::sync::diff::match_key("Mods/c.package")].into();
        let v = match_item("k".into(), &[household(&[C])], &local, Some(&host), &local_paths);
        assert!(v.from_host.is_empty());
    }

    #[test]
    fn items_group_name_and_sort_newest_first() {
        let dir = crate::testutil::temp_dir("tray-items");
        let tray = dir.join("Tray");
        std::fs::create_dir(&tray).unwrap();
        let mut infos = Vec::new();
        for (i, (kind, name, modified)) in [(1u64, "Carter", 10u64), (2, "Café", 20)].into_iter().enumerate() {
            let inst = format!("0x{:016x}", 0x51726df2f021c + i as u64);
            for (file, bytes) in [
                (format!("0x{kind:08x}!{inst}.trayitem"), sims_tray::tests::trayitem(kind, name, "")),
                (format!("0x00000002!{inst}.hhi"), vec![1, 2, 3]),
            ] {
                std::fs::write(tray.join(&file), &bytes).unwrap();
                infos.push(FileInfo { relative_path: format!("Tray/{file}"), size: bytes.len() as u64, hash: String::new(), modified, file_type: "Tray".into() });
            }
        }
        let got = items(dir.to_str().unwrap(), &infos);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.iter().map(|i| (i.name.as_str(), i.kind)).collect::<Vec<_>>(), [("Café", Some(TrayKind::Lot)), ("Carter", Some(TrayKind::Household))]);
        assert_eq!(got[0].files.len(), 2);
        assert!(got[0].has_thumbnail);
    }

    /// The gallery on a real Sims 4 folder, read only (it walks the folder
    /// itself instead of scanning, which can create folders):
    /// `SYNCCRATE_REAL_SIMS4=<folder> ~/.synccrate_test.sh real_sims4 -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_sims4_folder() {
        let Ok(base) = std::env::var("SYNCCRATE_REAL_SIMS4") else { return };
        let walk = |sub: &str, keep: &dyn Fn(&str) -> bool| -> Vec<FileInfo> {
            walkdir::WalkDir::new(Path::new(&base).join(sub))
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file())
                .filter_map(|e| {
                    let rel = e.path().strip_prefix(&base).ok()?.to_string_lossy().replace('\\', "/");
                    let md = e.metadata().ok()?;
                    let modified = md.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
                    keep(&rel).then(|| FileInfo { relative_path: rel, size: md.len(), hash: String::new(), modified, file_type: String::new() })
                })
                .collect()
        };
        let t = std::time::Instant::now();
        let tray = walk("Tray", &|_| true);
        let mods = walk("Mods", &|p| crate::mod_meta::is_package(p));
        eprintln!("walked: {} tray files, {} packages in {:.1?}", tray.len(), mods.len(), t.elapsed());

        let t = std::time::Instant::now();
        let list = items(&base, &tray);
        eprintln!("items: {} in {:.1?}", list.len(), t.elapsed());
        let mut kinds = std::collections::BTreeMap::new();
        for i in &list {
            *kinds.entry(format!("{:?}", i.kind)).or_insert(0) += 1;
        }
        eprintln!("kinds: {kinds:?}");
        let unnamed = list.iter().filter(|i| i.name.trim().is_empty()).count();
        eprintln!("unnamed: {unnamed}; first names: {:?}", list.iter().take(8).map(|i| i.name.as_str()).collect::<Vec<_>>());

        let paths: Vec<String> = tray.iter().map(|f| f.relative_path.clone()).collect();
        let groups = sims_tray::group(&paths);
        let (mut with_thumbs, mut decoded) = (0, 0);
        for g in groups.iter().filter(|g| g.item.is_some()) {
            if g.thumbs.is_empty() {
                continue;
            }
            with_thumbs += 1;
            if g.thumbs.iter().any(|t| read_capped(&Path::new(&base).join(t), sims_tray::MAX_TRAY_FILE_BYTES).and_then(|b| sims_tray::decode_thumbnail(&b)).is_some()) {
                decoded += 1;
            }
        }
        eprintln!("thumbnails: {decoded} of {with_thumbs} items with thumbnail files decode");

        let t = std::time::Instant::now();
        let local = local_index(&base, &mods);
        eprintln!("CC index: {} packages with CC ids in {:.1?}", local.files.len(), t.elapsed());
        let local_paths: HashSet<String> = mods.iter().map(|f| crate::sync::diff::match_key(&f.relative_path)).collect();
        let t = std::time::Instant::now();
        let mut uses: Vec<(String, usize)> = Vec::new();
        for g in groups.iter().filter(|g| g.item.is_some()) {
            let data: Vec<Vec<u8>> = g.data.iter().filter_map(|d| read_capped(&Path::new(&base).join(d), sims_tray::MAX_TRAY_FILE_BYTES)).collect();
            let v = match_item(key_of(g), &data, &local, None, &local_paths);
            assert!(v.from_host.is_empty(), "no host: nothing from it");
            let name = list.iter().find(|i| i.key == v.key).map(|i| i.name.clone()).unwrap_or_default();
            uses.push((name, v.used.len()));
        }
        eprintln!("matched {} items in {:.1?}", uses.len(), t.elapsed());
        let none = uses.iter().filter(|(_, n)| *n == 0).count();
        uses.sort_by(|a, b| b.1.cmp(&a.1));
        eprintln!("items using no CC: {none}; most CC: {:?}", &uses[..uses.len().min(6)]);
        assert_eq!(uses.len(), list.len(), "every listed item was matched");
    }
}
