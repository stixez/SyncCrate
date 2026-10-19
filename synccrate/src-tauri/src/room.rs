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
}

#[derive(Debug, Clone, Default)]
struct Entry {
    progress: RoomProgress,
    /// Last report.
    at_ms: u64,
    /// Where the current speed measurement started (bytes, time).
    base: (u64, u64),
    speed: u64,
}

/// Host side: the latest report per friend.
#[derive(Debug, Clone, Default)]
pub struct HostRoom {
    entries: HashMap<String, Entry>,
}

impl HostRoom {
    pub fn update(&mut self, peer: &str, progress: RoomProgress, now_ms: u64) {
        let progress = progress.clamped();
        let fresh = !self.entries.contains_key(peer);
        let e = self.entries.entry(peer.to_string()).or_default();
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
    }

    /// Drop friends no longer connected: they leave by several paths
    /// (Leave, a lost connection, Remove), and each would need to remember.
    pub fn retain(&mut self, connected: &std::collections::HashSet<&str>) {
        self.entries.retain(|id, _| connected.contains(id.as_str()));
    }

    /// Everyone connected (`peers`: id and name, in display order), with
    /// their latest report.
    pub fn snapshot(&self, peers: &[(String, String)], now_ms: u64) -> Vec<RoomMember> {
        peers
            .iter()
            .take(MAX_PARTY_PEERS)
            .map(|(id, name)| {
                let e = self.entries.get(id);
                let fresh = e.is_some_and(|e| now_ms.saturating_sub(e.at_ms) <= STALE_MS);
                RoomMember {
                    id: id.clone(),
                    name: name.clone(),
                    progress: e.map(|e| e.progress.clone()),
                    speed: if fresh { e.map_or(0, |e| e.speed) } else { 0 },
                }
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
        room.update("a", syncing(0, 10_000_000), 1_000);
        room.update("a", syncing(2_000_000, 10_000_000), 2_000);
        let speed = |room: &HostRoom, now| room.snapshot(&[("a".into(), "Ann".into())], now)[0].speed;
        assert_eq!(speed(&room, 2_000), 2_000_000);
        room.update("a", syncing(4_000_000, 10_000_000), 3_000);
        assert_eq!(speed(&room, 3_000), 2_000_000, "smoothed");
        assert_eq!(speed(&room, 3_000 + STALE_MS + 1), 0, "no recent report, no speed");

        room.update("a", syncing(0, 5_000), 4_000);
        assert_eq!(speed(&room, 4_000), 0, "a new sync starts over");
        room.update("a", RoomProgress { phase: Phase::Done, ..syncing(5_000, 5_000) }, 5_000);
        assert_eq!(speed(&room, 5_000), 0);
    }

    #[test]
    fn reports_too_close_together_keep_counts_but_not_a_bogus_speed() {
        let mut room = HostRoom::default();
        room.update("a", syncing(0, 1_000_000), 1_000);
        room.update("a", syncing(500_000, 1_000_000), 1_010);
        let m = &room.snapshot(&[("a".into(), "Ann".into())], 1_010)[0];
        assert_eq!(m.progress.as_ref().unwrap().bytes_done, 500_000);
        assert_eq!(m.speed, 0, "10 ms is too short to measure");
    }

    #[test]
    fn snapshot_lists_everyone_connected_in_order_and_forgets_who_left() {
        let mut room = HostRoom::default();
        room.update("b", syncing(1, 2), 1_000);
        room.update("gone", syncing(1, 2), 1_000);
        room.retain(&["b"].into_iter().collect());
        let peers = vec![("a".to_string(), "Ann".to_string()), ("b".to_string(), "Bo".to_string())];
        let snap = room.snapshot(&peers, 1_000);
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
            .map(|i| RoomMember { id: "x".repeat(500), name: format!("Friend\n{i}"), progress: Some(RoomProgress { files_done: 9, files_total: 1, ..Default::default() }), speed: 1 })
            .collect();
        let clean = clean_members(many);
        assert_eq!(clean.len(), MAX_PARTY_PEERS);
        assert_eq!(clean[0].id.len(), 64);
        assert!(!clean[0].name.contains('\n'));
        assert_eq!(clean[0].progress.as_ref().unwrap().files_done, 1);
    }
}
