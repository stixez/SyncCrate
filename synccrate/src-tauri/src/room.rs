//! The room: everyone in a session and how far their sync is, for the host's
//! and friends' Room panel (LAN-party mode, 0.9).
//!
//! Friends report their own progress to the host (`RoomSync`): between files
//! while a sync runs (the sync holds the stream, so the idle poll can't), and
//! on the idle poll otherwise. The host keeps the latest report per friend,
//! works out speeds itself (a friend's clock and numbers are only claims) and
//! answers with the whole room (`RoomStatus`).
//!
//! Reports come from friends, i.e. untrusted: numbers are clamped, names come
//! from the host's own connection records, and the room is capped.
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Protocol feature: the host answers `RoomSync`.
pub const FEATURE: &str = "room";
/// Friends a party session takes; a normal one stays at `transfer::MAX_PEERS`.
pub const MAX_PARTY_PEERS: usize = 16;
/// Idle poll: often enough for a live room, cheap on a quiet session.
pub const POLL: std::time::Duration = std::time::Duration::from_secs(2);
/// While syncing, between files.
pub const SYNC_POLL: std::time::Duration = std::time::Duration::from_secs(1);
/// A friend whose last report is older than this shows no speed.
const STALE_MS: u64 = 5_000;
/// The host handles one report per friend this often at most.
pub const MIN_REPORT_MS: u64 = 200;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Connected, no sync yet.
    #[default]
    Idle,
    Syncing,
    Done,
    Failed,
    /// A phase a newer version added.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RoomProgress {
    #[serde(default)]
    pub phase: Phase,
    #[serde(default)]
    pub files_done: u64,
    #[serde(default)]
    pub files_total: u64,
    #[serde(default)]
    pub bytes_done: u64,
    #[serde(default)]
    pub bytes_total: u64,
    /// Of `bytes_done`, how much came from other friends (party mode).
    #[serde(default)]
    pub from_friends: u64,
}

impl RoomProgress {
    /// Within its own totals, so a friend can't show 900% or more shared
    /// than downloaded.
    pub fn clamped(mut self) -> Self {
        self.files_done = self.files_done.min(self.files_total);
        self.bytes_done = self.bytes_done.min(self.bytes_total);
        self.from_friends = self.from_friends.min(self.bytes_done);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomMember {
    /// The host's id for this friend (`you` in `RoomStatus` says which one
    /// is the reader).
    pub id: String,
    pub name: String,
    /// None: an older version, or no report yet.
    #[serde(default)]
    pub progress: Option<RoomProgress>,
    /// Bytes per second, as the host measured it.
    #[serde(default)]
    pub speed: u64,
    /// Party mode: where friends can get files from this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<crate::seed::SeedInfo>,
}

#[derive(Debug, Clone, Default)]
struct Entry {
    progress: RoomProgress,
    seed: Option<crate::seed::SeedInfo>,
    /// Last report.
    at_ms: u64,
    /// Where the current speed measurement started (bytes, time).
    base: (u64, u64),
    speed: u64,
}

/// Host side: one friend's file being sent right now.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sending {
    pub file_bytes: u64,
    pub speed: u64,
    pub at_ms: u64,
    /// Where the speed measurement started (bytes sent in total, time).
    base: (u64, u64),
    total: u64,
}

impl Sending {
    /// `file_bytes` sent of the current file, `delta` new bytes since the
    /// last note.
    pub fn note(&mut self, file_bytes: u64, delta: u64, now_ms: u64) {
        self.total = self.total.saturating_add(delta);
        self.file_bytes = file_bytes;
        let dt = now_ms.saturating_sub(self.base.1);
        if self.base.1 == 0 {
            self.base = (self.total, now_ms);
        } else if dt >= 500 {
            let now = self.total.saturating_sub(self.base.0).saturating_mul(1000) / dt;
            self.speed = if self.speed == 0 { now } else { (self.speed + now) / 2 };
            self.base = (self.total, now_ms);
        }
        self.at_ms = now_ms;
    }
}

/// Host side: the latest report per friend.
#[derive(Debug, Clone, Default)]
pub struct HostRoom {
    entries: HashMap<String, Entry>,
}

impl HostRoom {
    /// True if the room changed. Reports closer together than
    /// `MIN_REPORT_MS` are dropped (unless the phase changed): a friend
    /// sending them in a loop must not keep the host busy.
    pub fn update(&mut self, peer: &str, progress: RoomProgress, seed: Option<crate::seed::SeedInfo>, now_ms: u64) -> bool {
        let progress = progress.clamped();
        let seed = seed.and_then(|s| s.cleaned());
        let fresh = !self.entries.contains_key(peer);
        let e = self.entries.entry(peer.to_string()).or_default();
        if !fresh && now_ms.saturating_sub(e.at_ms) < MIN_REPORT_MS && progress.phase == e.progress.phase && seed == e.seed {
            return false;
        }
        let before = (e.progress.clone(), e.speed, e.seed.clone());
        e.seed = seed;
        // A new sync starts from zero again: no speed from the old one's bytes.
        let restarted = progress.bytes_done < e.progress.bytes_done || progress.bytes_total != e.progress.bytes_total;
        if fresh || restarted || progress.phase != Phase::Syncing {
            e.speed = 0;
            e.base = (progress.bytes_done, now_ms);
        } else {
            let dt = now_ms.saturating_sub(e.base.1);
            // Shorter than this, one report's rounding is the whole "speed".
            if dt >= 250 {
                let now = progress.bytes_done.saturating_sub(e.base.0).saturating_mul(1000) / dt;
                // Smoothed: one big file then a burst of tiny ones swung it wildly.
                e.speed = if e.speed == 0 { now } else { (e.speed + now) / 2 };
                e.base = (progress.bytes_done, now_ms);
            }
        }
        e.progress = progress;
        e.at_ms = now_ms;
        fresh || before != (e.progress.clone(), e.speed, e.seed.clone())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Drop friends no longer connected: they leave by several paths
    /// (Leave, a lost connection, Remove), and each would need to remember.
    pub fn retain(&mut self, connected: &std::collections::HashSet<&str>) {
        self.entries.retain(|id, _| connected.contains(id.as_str()));
    }

    /// Everyone connected (`peers`: id and name, in display order), with
    /// their latest report. `sending` is what the host itself is sending each
    /// friend right now (bytes into the current file, speed, when): a friend
    /// can only report between files, so during one big file this is what
    /// keeps their line moving.
    pub fn snapshot(&self, peers: &[(String, String)], sending: &HashMap<String, Sending>, party: bool, now_ms: u64) -> Vec<RoomMember> {
        // A seed id two friends claim belongs to neither: one of them would
        // be posing as the other (ids are only claims on a LAN connection).
        // So a member can switch off another's passing-on by claiming its
        // id; the cost is only that those files come from the host.
        let mut claims: HashMap<&str, usize> = HashMap::new();
        for (id, _) in peers {
            if let Some(s) = self.entries.get(id).and_then(|e| e.seed.as_ref()) {
                *claims.entry(s.node.as_str()).or_default() += 1;
            }
        }
        peers
            .iter()
            .take(MAX_PARTY_PEERS)
            .map(|(id, name)| {
                let e = self.entries.get(id);
                let fresh = e.is_some_and(|e| now_ms.saturating_sub(e.at_ms) <= STALE_MS);
                let live = sending.get(id).filter(|s| now_ms.saturating_sub(s.at_ms) <= STALE_MS);
                let mut progress = e.map(|e| e.progress.clone());
                let mut speed = if fresh { e.map_or(0, |e| e.speed) } else { 0 };
                if let (Some(p), Some(s)) = (progress.as_mut(), live) {
                    if p.phase == Phase::Syncing {
                        p.bytes_done = p.bytes_done.saturating_add(s.file_bytes).min(p.bytes_total);
                        speed = s.speed;
                    }
                }
                // Seeds only in Party mode: switching it off stops friends
                // asking each other on their next poll.
                let seed = if party { e.and_then(|e| e.seed.clone()).filter(|s| claims.get(s.node.as_str()) == Some(&1)) } else { None };
                RoomMember { id: id.clone(), name: name.clone(), progress, speed, seed }
            })
            .collect()
    }
}

/// What the Room panel shows, on either side.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RoomView {
    /// The host speaks `RoomSync` (false: an older host, show the plain list).
    pub available: bool,
    pub party: bool,
    /// The reader's id in `members` (empty on the host).
    pub you: String,
    pub members: Vec<RoomMember>,
    /// Party mode: the room's secret (never shown in the UI).
    #[serde(skip)]
    pub token: String,
}

/// A room secret (`RoomStatus::token`).
pub fn new_token() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

/// The host's Party mode switch, read from the config once and then kept
/// here: every friend's report asks for it.
static PARTY: std::sync::OnceLock<std::sync::atomic::AtomicBool> = std::sync::OnceLock::new();

fn party_flag() -> &'static std::sync::atomic::AtomicBool {
    PARTY.get_or_init(|| std::sync::atomic::AtomicBool::new(crate::commands::sync::read_sync_config().party_mode))
}

pub fn party_mode() -> bool {
    party_flag().load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_party_mode(on: bool) {
    party_flag().store(on, std::sync::atomic::Ordering::Relaxed);
}

/// How many friends a session takes: more in Party mode, where friends
/// carry part of the host's upload.
pub fn max_peers(normal: usize) -> usize {
    if party_mode() { MAX_PARTY_PEERS.max(normal) } else { normal }
}

/// Client side: a room from the host, sanitised (it is a peer too).
pub fn clean_members(members: Vec<RoomMember>) -> Vec<RoomMember> {
    members
        .into_iter()
        .take(MAX_PARTY_PEERS)
        .map(|m| RoomMember {
            id: m.id.chars().take(64).collect(),
            name: crate::chat::clean_name(&m.name),
            progress: m.progress.map(RoomProgress::clamped),
            speed: m.speed,
            seed: m.seed.and_then(|s| s.cleaned()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syncing(done: u64, total: u64) -> RoomProgress {
        RoomProgress { phase: Phase::Syncing, files_done: 1, files_total: 10, bytes_done: done, bytes_total: total, from_friends: 0 }
    }

    #[test]
    fn reports_are_clamped_to_their_totals() {
        let p = RoomProgress { phase: Phase::Syncing, files_done: 99, files_total: 3, bytes_done: 9_000, bytes_total: 100, from_friends: 5_000 }.clamped();
        assert_eq!((p.files_done, p.bytes_done, p.from_friends), (3, 100, 100));
    }

    #[test]
    fn speed_is_measured_by_the_host_and_resets_on_a_new_sync() {
        let mut room = HostRoom::default();
        room.update("a", syncing(0, 10_000_000), None, 1_000);
        room.update("a", syncing(2_000_000, 10_000_000), None, 2_000);
        let speed = |room: &HostRoom, now| room.snapshot(&[("a".into(), "Ann".into())], &HashMap::new(), true, now)[0].speed;
        assert_eq!(speed(&room, 2_000), 2_000_000);
        room.update("a", syncing(4_000_000, 10_000_000), None, 3_000);
        assert_eq!(speed(&room, 3_000), 2_000_000, "smoothed");
        assert_eq!(speed(&room, 3_000 + STALE_MS + 1), 0, "no recent report, no speed");

        room.update("a", syncing(0, 5_000), None, 4_000);
        assert_eq!(speed(&room, 4_000), 0, "a new sync starts over");
        room.update("a", RoomProgress { phase: Phase::Done, ..syncing(5_000, 5_000) }, None, 5_000);
        assert_eq!(speed(&room, 5_000), 0);
    }

    #[test]
    fn reports_in_a_tight_loop_are_dropped_but_a_phase_change_never_is() {
        let mut room = HostRoom::default();
        assert!(room.update("a", syncing(0, 1_000_000), None, 1_000));
        assert!(!room.update("a", syncing(500_000, 1_000_000), None, 1_010), "10 ms later: dropped");
        let m = &room.snapshot(&[("a".into(), "Ann".into())], &HashMap::new(), true, 1_010)[0];
        assert_eq!((m.progress.as_ref().unwrap().bytes_done, m.speed), (0, 0));
        let done = RoomProgress { phase: Phase::Done, ..syncing(1_000_000, 1_000_000) };
        assert!(room.update("a", done.clone(), None, 1_020), "the end of a sync always lands");
        assert!(!room.update("a", done, None, 2_000), "nothing changed: no event");
    }

    #[test]
    fn the_hosts_own_sending_keeps_a_big_file_live() {
        let mut room = HostRoom::default();
        room.update("a", syncing(1_000, 10_000_000), None, 1_000);
        let mut s = Sending::default();
        s.note(0, 0, 1_000);
        s.note(2_000_000, 2_000_000, 2_000);
        let sending = HashMap::from([("a".to_string(), s)]);
        let peers = [("a".to_string(), "Ann".to_string())];
        let m = &room.snapshot(&peers, &sending, true, 2_000)[0];
        assert_eq!(m.progress.as_ref().unwrap().bytes_done, 2_001_000, "report + bytes into the current file");
        assert_eq!(m.speed, 2_000_000);
        let later = &room.snapshot(&peers, &sending, true, 2_000 + STALE_MS + 1)[0];
        assert_eq!((later.progress.as_ref().unwrap().bytes_done, later.speed), (1_000, 0), "nothing sent lately: the report alone");
        room.update("a", RoomProgress { phase: Phase::Done, ..syncing(10_000_000, 10_000_000) }, None, 2_100);
        assert_eq!(room.snapshot(&peers, &sending, true, 2_100)[0].progress.as_ref().unwrap().bytes_done, 10_000_000, "never past the total");
    }

    #[test]
    fn snapshot_lists_everyone_connected_in_order_and_forgets_who_left() {
        let mut room = HostRoom::default();
        room.update("b", syncing(1, 2), None, 1_000);
        room.update("gone", syncing(1, 2), None, 1_000);
        room.retain(&["b"].into_iter().collect());
        let peers = vec![("a".to_string(), "Ann".to_string()), ("b".to_string(), "Bo".to_string())];
        let snap = room.snapshot(&peers, &HashMap::new(), true, 1_000);
        assert_eq!(snap.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["Ann", "Bo"]);
        assert!(snap[0].progress.is_none(), "no report yet (or an older version)");
        assert!(snap[1].progress.is_some());
        assert!(room.entries.get("gone").is_none());
    }

    #[test]
    fn a_phase_from_a_newer_version_still_parses() {
        let p: RoomProgress = serde_json::from_str(r#"{"phase":"seeding","files_done":1}"#).unwrap();
        assert_eq!((p.phase, p.files_done), (Phase::Unknown, 1));
        let p: RoomProgress = serde_json::from_str("{}").unwrap();
        assert_eq!(p, RoomProgress::default());
    }

    #[test]
    fn a_room_from_the_host_is_capped_and_cleaned() {
        let many: Vec<RoomMember> = (0..40)
            .map(|i| RoomMember { id: "x".repeat(500), name: format!("Friend\n{i}"), progress: Some(RoomProgress { files_done: 9, files_total: 1, ..Default::default() }), speed: 1, seed: Some(crate::seed::SeedInfo { node: "bad".into(), addrs: vec!["10.0.0.1:1".into()] }) })
            .collect();
        let clean = clean_members(many);
        assert_eq!(clean.len(), MAX_PARTY_PEERS);
        assert_eq!(clean[0].id.len(), 64);
        assert!(!clean[0].name.contains('\n'));
        assert_eq!(clean[0].progress.as_ref().unwrap().files_done, 1);
        assert_eq!(clean[0].seed, None, "a bad seed is dropped");
    }

    #[test]
    fn seeds_are_shared_only_in_party_mode_and_cleaned() {
        const NODE: &str = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        let mut room = HostRoom::default();
        let seed = crate::seed::SeedInfo { node: NODE.into(), addrs: vec!["8.8.8.8:1".into(), "192.168.0.5:4000".into()] };
        room.update("a", syncing(0, 1), Some(seed), 1_000);
        let peers = [("a".to_string(), "Ann".to_string())];
        let on = &room.snapshot(&peers, &HashMap::new(), true, 1_000)[0];
        assert_eq!(on.seed.as_ref().unwrap().addrs, ["192.168.0.5:4000"]);
        assert_eq!(room.snapshot(&peers, &HashMap::new(), false, 1_000)[0].seed, None);

        // Bo claims Ann's id: neither is used (one of them is lying).
        room.update("b", syncing(0, 1), Some(crate::seed::SeedInfo { node: NODE.into(), addrs: vec!["192.168.0.9:4000".into()] }), 1_000);
        let both = [("a".to_string(), "Ann".to_string()), ("b".to_string(), "Bo".to_string())];
        assert!(room.snapshot(&both, &HashMap::new(), true, 1_000).iter().all(|m| m.seed.is_none()));
    }
}
