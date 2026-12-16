//! Party mode, stage 2: friends pass on files they already have
//! (`network::seed_net` is the wire side). The rules:
//!
//! - **Who:** a friend serves only friends on the host's current room roster,
//!   proven by iroh (the connection's key, not a claim), and only over a
//!   direct path: anything through a relay comes from the host instead.
//! - **What:** only content in the host's shared set, asked for by hash. A
//!   request for anything else is refused, so nothing private is reachable.
//! - **Trust:** none needed. The receiver checks every file against the
//!   host's SHA-256 as always; a bad copy fails and comes from the host.
//! - **Where:** friends advertise LAN / private addresses only, so a hostile
//!   friend can't point everyone's app at a public address.
//!
//! Everything here is pure, for tests; `seed_net` does the I/O.
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// The friend-to-friend protocol, on the app's iroh endpoint.
pub const ALPN: &[u8] = b"synccrate/seed/1";
/// Uploads one friend runs at once; more get "busy" and go to the host.
pub const MAX_UPLOADS: usize = 2;
const MAX_ADDRS: usize = 8;
/// A have-list asks about this many files at most (a 64 MB message limit
/// and a 20k-file Mods folder are both far above it).
pub const MAX_HAVE_QUERY: usize = 200_000;
/// A friend that refused or failed a file is not asked for it again, and
/// after this many failures not at all this sync.
const MAX_FAILURES: u32 = 3;
/// "Busy" answers a friend may give in one sync before it's left out: an
/// honest one is busy now and then, one that always is only costs us time.
const MAX_BUSY: u32 = 20;

/// Where friends can reach this friend's seed: its iroh id and LAN
/// addresses (`ip:port`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedInfo {
    pub node: String,
    #[serde(default)]
    pub addrs: Vec<String>,
}

/// LAN, VPN (CGNAT, e.g. Tailscale) and loopback addresses only.
pub fn is_lan_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private() || v4.is_link_local() || v4.is_loopback() || (o[0] == 100 && (64..128).contains(&o[1]))
        }
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments()[0];
            v6.is_loopback() || (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
        }
    }
}

impl SeedInfo {
    /// Valid node id, LAN addresses only (at most `MAX_ADDRS`); None if no
    /// address is left.
    pub fn cleaned(&self) -> Option<SeedInfo> {
        if !crate::crews::is_valid_node_id(&self.node) {
            return None;
        }
        let addrs: Vec<String> = self
            .addrs
            .iter()
            .filter_map(|a| a.parse::<std::net::SocketAddr>().ok())
            .filter(|a| a.port() != 0 && is_lan_ip(a.ip()))
            .take(MAX_ADDRS)
            .map(|a| a.to_string())
            .collect();
        (!addrs.is_empty()).then(|| SeedInfo { node: self.node.clone(), addrs })
    }
}

/// A file's short id for have-lists: the first 8 bytes of its SHA-256. A
/// collision only means asking the wrong friend; the hash check catches it.
pub fn prefix(hash_hex: &str) -> Option<u64> {
    let b = hex::decode(hash_hex.get(..16)?).ok()?;
    Some(u64::from_be_bytes(b.try_into().ok()?))
}

pub fn encode_prefixes(prefixes: &[u64]) -> String {
    use base64::Engine as _;
    let bytes: Vec<u8> = prefixes.iter().flat_map(|p| p.to_le_bytes()).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn decode_prefixes(s: &str) -> Option<Vec<u64>> {
    use base64::Engine as _;
    // Checked before decoding: the length says how big it will be.
    if s.len() / 4 * 3 / 8 > MAX_HAVE_QUERY {
        return None;
    }
    let b = base64::engine::general_purpose::STANDARD.decode(s.as_bytes()).ok()?;
    (b.len() % 8 == 0).then(|| b.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap_or_default())).collect())
}

/// One bit per asked file, in the order asked.
pub fn encode_bits(have: &[bool]) -> String {
    use base64::Engine as _;
    let mut bytes = vec![0u8; have.len().div_ceil(8)];
    for (i, h) in have.iter().enumerate() {
        if *h {
            bytes[i / 8] |= 1 << (i % 8);
        }
    }
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// None unless it covers exactly `n` files.
pub fn decode_bits(s: &str, n: usize) -> Option<Vec<bool>> {
    use base64::Engine as _;
    let b = base64::engine::general_purpose::STANDARD.decode(s.as_bytes()).ok()?;
    (b.len() == n.div_ceil(8)).then(|| (0..n).map(|i| b[i / 8] & (1 << (i % 8)) != 0).collect())
}

/// Which friend to ask for which file, during one sync.
#[derive(Debug, Default)]
pub struct Planner {
    have: HashMap<String, HashSet<u64>>,
    /// (friend, file) pairs that went wrong: never again this sync.
    failed: HashSet<(String, u64)>,
    failures: HashMap<String, u32>,
    /// Files fetched from each friend, to spread the asking.
    served: HashMap<String, u64>,
    /// Our downloads from each friend running now: never more than it serves
    /// at once (`MAX_UPLOADS`), or the rest are refused as busy and come
    /// from the host anyway, one after another.
    in_flight: HashMap<String, usize>,
    busy: HashMap<String, u32>,
}

impl Planner {
    /// What `node` said it has (replaces its last answer).
    pub fn set_have(&mut self, node: &str, have: HashSet<u64>) {
        self.have.insert(node.to_string(), have);
    }

    /// A friend that has `file` and a free slot, the least asked first;
    /// None: the host.
    pub fn pick(&self, file: u64) -> Option<String> {
        self.have
            .iter()
            .filter(|(node, have)| {
                have.contains(&file)
                    && !self.failed.contains(&((*node).clone(), file))
                    && self.failures.get(*node).is_none_or(|n| *n < MAX_FAILURES)
                    && self.in_flight.get(*node).copied().unwrap_or(0) < MAX_UPLOADS
            })
            .min_by_key(|(node, _)| (self.served.get(*node).copied().unwrap_or(0), (*node).clone()))
            .map(|(node, _)| node.clone())
    }

    /// `pick` and hold that friend's slot until `release`.
    pub fn reserve(&mut self, file: u64) -> Option<String> {
        let node = self.pick(file)?;
        *self.in_flight.entry(node.clone()).or_default() += 1;
        Some(node)
    }

    pub fn release(&mut self, node: &str) {
        if let Some(n) = self.in_flight.get_mut(node) {
            *n = n.saturating_sub(1);
        }
    }

    pub fn served(&mut self, node: &str) {
        *self.served.entry(node.to_string()).or_default() += 1;
    }

    /// `node` failed `file` (busy, gone, a bad copy, a dropped link). Busy
    /// only counts for that file: it's free again soon.
    pub fn failed(&mut self, node: &str, file: u64, busy: bool) {
        self.failed.insert((node.to_string(), file));
        if !busy {
            *self.failures.entry(node.to_string()).or_default() += 1;
        } else {
            let n = self.busy.entry(node.to_string()).or_default();
            *n += 1;
            if *n >= MAX_BUSY {
                // Counted as failures from here, so `pick` skips it.
                self.failures.insert(node.to_string(), MAX_FAILURES);
            }
        }
    }

    /// The friend no longer has `file`: not from it again this sync, but no
    /// strike (it said yes, then the player disabled or deleted the file).
    pub fn gone(&mut self, node: &str, file: u64) {
        self.failed.insert((node.to_string(), file));
    }

    /// The friend can't be used at all (unreachable, relay only).
    pub fn drop_friend(&mut self, node: &str) {
        self.have.remove(node);
    }
}

/// Downloads a sync runs ahead of the current one (stage 3): files a friend
/// has, fetched while the loop is on another file. The host still sends one
/// file at a time, as before.
pub const AHEAD: usize = 4;
/// How far ahead the sync looks for such files.
pub const AHEAD_SCAN: usize = 256;

/// Which upcoming downloads to start now: `upcoming` is (action index, local
/// path's match key) in plan order, `has_friend` says whether a friend has
/// it. Never two at once for one destination (names that differ only in
/// case are one file on Windows), nor one for the current file's.
pub fn pick_ahead(upcoming: impl Iterator<Item = (usize, String)>, has_friend: impl Fn(usize) -> bool, in_flight: &HashSet<String>, current: &str, slots: usize) -> Vec<usize> {
    let mut taken: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    if slots == 0 {
        return out;
    }
    // Lazy: the caller's work per file (paths, checks) stops once full.
    for (index, key) in upcoming {
        if key == current || in_flight.contains(&key) || !taken.insert(key) {
            continue;
        }
        if has_friend(index) {
            out.push(index);
            if out.len() >= slots {
                break;
            }
        }
    }
    out
}

/// Party mode: shuffle the downloads among themselves (everything else keeps
/// its place), so friends start on different files and can swap them
/// instead of all waiting on the host for the same first ones.
pub fn shuffle_receives(actions: &mut [crate::state::SyncAction], seed: u64) {
    use crate::state::SyncAction;
    let at: Vec<usize> = actions.iter().enumerate().filter(|(_, a)| matches!(a, SyncAction::ReceiveFromRemote(_))).map(|(i, _)| i).collect();
    // A small xorshift: reproducible from `seed` for tests, no rand state.
    let mut x = seed | 1;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for i in (1..at.len()).rev() {
        let j = (next() % (i as u64 + 1)) as usize;
        actions.swap(at[i], at[j]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{FileInfo, SyncAction};

    const NODE: &str = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";

    #[test]
    fn a_file_a_friend_no_longer_has_is_no_strike() {
        let mut p = Planner::default();
        p.set_have("ann", (1..=10).collect());
        // More "gone" answers than strikes allow: Ann stays usable for the rest.
        for f in 1..=5 {
            p.gone("ann", f);
            assert_eq!(p.pick(f), None, "not that file from her again");
        }
        assert_eq!(p.pick(6).as_deref(), Some("ann"));
        for f in 6..=8 {
            p.failed("ann", f, false);
        }
        assert_eq!(p.pick(9), None, "real failures still drop her");
    }

    #[test]
    fn only_lan_addresses_are_kept() {
        let s = SeedInfo {
            node: NODE.into(),
            addrs: ["192.168.1.20:5000", "8.8.8.8:5000", "10.0.0.2:0", "100.101.1.1:7", "127.0.0.1:9", "[fe80::1]:4", "[2001:db8::1]:4", "nonsense"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        };
        let c = s.cleaned().unwrap();
        assert_eq!(c.addrs, ["192.168.1.20:5000", "100.101.1.1:7", "127.0.0.1:9", "[fe80::1]:4"]);
        assert_eq!(SeedInfo { node: NODE.into(), addrs: vec!["8.8.8.8:1".into()] }.cleaned(), None, "no LAN address: not a seed");
        assert_eq!(SeedInfo { node: "zz".into(), addrs: vec!["10.0.0.1:1".into()] }.cleaned(), None);
        let many = SeedInfo { node: NODE.into(), addrs: (1..50).map(|p| format!("10.0.0.1:{p}")).collect() };
        assert_eq!(many.cleaned().unwrap().addrs.len(), MAX_ADDRS);
    }

    #[test]
    fn prefixes_and_bits_round_trip_and_refuse_junk() {
        let h = "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899";
        assert_eq!(prefix(h), Some(0xaabbccddeeff0011));
        assert_eq!(prefix("abc"), None);
        assert_eq!(prefix("zzbbccddeeff0011"), None);
        let p = vec![1, u64::MAX, 42];
        assert_eq!(decode_prefixes(&encode_prefixes(&p)), Some(p));
        assert_eq!(decode_prefixes("AAAA"), None, "not whole u64s");
        let have = vec![true, false, true, true, false, false, false, false, true];
        assert_eq!(decode_bits(&encode_bits(&have), have.len()), Some(have.clone()));
        assert_eq!(decode_bits(&encode_bits(&have), 3), None, "must cover exactly what was asked");
        let huge = "A".repeat((MAX_HAVE_QUERY + 10) * 8 / 3 * 4);
        assert_eq!(decode_prefixes(&huge), None);
    }

    #[test]
    fn the_planner_spreads_asks_and_never_repeats_a_failure() {
        let mut p = Planner::default();
        p.set_have("a", HashSet::from([1, 2, 3]));
        p.set_have("b", HashSet::from([1, 2]));
        assert_eq!(p.pick(9), None, "nobody has it: the host");
        let first = p.pick(1).unwrap();
        p.served(&first);
        let second = p.pick(2).unwrap();
        assert_ne!(first, second, "the less asked friend goes next");
        p.failed("a", 3, false);
        assert_eq!(p.pick(3), None, "a failed it, b doesn't have it");
        p.failed("b", 1, true);
        p.served("a");
        p.served("a");
        assert_eq!(p.pick(1).as_deref(), Some("a"), "b was busy for this file");
        assert_eq!(p.pick(2).as_deref(), Some("b"), "busy doesn't count against b");
        for f in 10..13 {
            p.failed("a", f, false);
        }
        assert_eq!(p.pick(1), None, "a failed too often");
        p.drop_friend("b");
        assert_eq!(p.pick(2), None);
    }

    #[test]
    fn a_friend_is_never_asked_for_more_than_it_serves_at_once() {
        let mut p = Planner::default();
        p.set_have("a", HashSet::from([1, 2, 3, 4]));
        let held: Vec<String> = (1..=MAX_UPLOADS as u64).map(|f| p.reserve(f).unwrap()).collect();
        assert_eq!(p.reserve(3), None, "a is full: the host");
        p.release(&held[0]);
        assert_eq!(p.reserve(3).as_deref(), Some("a"), "a slot came free");
        p.release("unknown");
    }

    #[test]
    fn a_friend_that_is_always_busy_is_left_out() {
        let mut p = Planner::default();
        p.set_have("a", (0..100).collect());
        for f in 0..MAX_BUSY as u64 - 1 {
            p.failed("a", f, true);
        }
        assert!(p.pick(99).is_some(), "busy now and then is fine");
        p.failed("a", 98, true);
        assert_eq!(p.pick(99), None, "always busy: left out");
    }

    #[test]
    fn running_ahead_skips_busy_destinations_and_files_no_friend_has() {
        let upcoming = [(3, "mods/a.package"), (4, "mods/b.package"), (5, "mods/a.package"), (6, "mods/c.package"), (7, "mods/d.package"), (8, "mods/e.package")];
        let in_flight: HashSet<String> = ["mods/c.package".to_string()].into();
        let owned = || upcoming.iter().map(|(i, k)| (*i, k.to_string()));
        let picked = pick_ahead(owned(), |i| i != 4, &in_flight, "mods/x.package", 3);
        assert_eq!(picked, [3, 7, 8], "b: no friend; a twice: once; c: already running");
        assert_eq!(pick_ahead(owned(), |_| true, &HashSet::new(), "mods/a.package", 10), [4, 6, 7, 8], "never the current file's destination");
        assert!(pick_ahead(owned(), |_| true, &HashSet::new(), "", 0).is_empty());
        // Stops reading the list once full.
        let read = std::cell::Cell::new(0);
        let counted = owned().inspect(|_| read.set(read.get() + 1));
        assert_eq!(pick_ahead(counted, |_| true, &HashSet::new(), "", 1), [3]);
        assert_eq!(read.get(), 1);
    }

    #[test]
    fn shuffling_moves_only_downloads_and_keeps_them_all() {
        let f = |p: &str| FileInfo { relative_path: p.into(), size: 1, hash: String::new(), modified: 0, file_type: "Mod".into() };
        let mut actions: Vec<SyncAction> = (0..20).map(|i| SyncAction::ReceiveFromRemote(f(&format!("r{i}")))).collect();
        actions.insert(5, SyncAction::Delete("gone".into()));
        actions.insert(0, SyncAction::SendToRemote(f("mine")));
        let before = actions.clone();
        shuffle_receives(&mut actions, 7);
        assert!(matches!(&actions[0], SyncAction::SendToRemote(_)));
        assert!(matches!(&actions[6], SyncAction::Delete(_)));
        let names = |a: &[SyncAction]| {
            let mut v: Vec<String> = a.iter().filter_map(|x| if let SyncAction::ReceiveFromRemote(f) = x { Some(f.relative_path.clone()) } else { None }).collect();
            v.sort();
            v
        };
        assert_eq!(names(&actions), names(&before));
        let order = |a: &[SyncAction]| a.iter().filter_map(|x| if let SyncAction::ReceiveFromRemote(f) = x { Some(f.relative_path.clone()) } else { None }).collect::<Vec<_>>();
        assert_ne!(order(&actions), order(&before), "actually shuffled");
        let mut again = before.clone();
        shuffle_receives(&mut again, 8);
        assert_ne!(order(&again), order(&actions), "another friend, another order");
    }
}
