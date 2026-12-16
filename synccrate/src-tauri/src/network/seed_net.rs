//! Party mode on the wire (`crate::seed` has the rules): friends serve each
//! other files over iroh (`seed::ALPN`), and a sync asks friends before the
//! host. One request per QUIC stream, so a stuck or bad answer only costs
//! that file, which then comes from the host.
//!
//! A friend serving is exposed to the other room members, so every request
//! is bounded: message size, streams per connection, connections per friend,
//! and time (a friend that stops reading or sending is cut off).
use crate::event_sink::Events;
use crate::network::protocol::{self, Message};
use crate::network::stream::PeerStream;
use crate::seed::{self, Planner, SeedInfo};
use crate::state::{AppState, SessionType};
use base64::Engine as _;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// Friends' connections served at once, and per friend: one member must not
/// be able to take every slot.
const MAX_SERVED_CONNECTIONS: usize = 32;
const MAX_CONNECTIONS_PER_FRIEND: usize = 2;
/// Requests one connection runs at once; more wait (QUIC flow control then
/// holds the sender back).
const MAX_STREAMS_PER_CONNECTION: usize = 4;
/// A have-list of `seed::MAX_HAVE_QUERY` files is ~2.2 MB; nothing a friend
/// sends us needs more. The host protocol's 64 MB cap would let a member
/// make us buffer gigabytes over a few streams.
const MAX_SEED_MESSAGE: usize = 4 * 1024 * 1024;
/// A friend's connection with no request for this long is closed (short in
/// tests, so a transfer outlasting it is quick to set up).
const IDLE: Duration = if cfg!(test) { Duration::from_secs(1) } else { Duration::from_secs(60) };

/// Tests: bytes per second each friend upload is paced to (0 = no pacing).
/// Seeding isn't under Max upload speed, so tests slow it here.
#[cfg(test)]
pub static TEST_PACE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const CONNECT_WAIT: Duration = Duration::from_secs(3);
const REPLY_WAIT: Duration = Duration::from_secs(5);
/// A whole answer (not just its first byte) within this: a friend could
/// otherwise trickle a padded 4 MB reply for half an hour.
const ASK_DEADLINE: Duration = Duration::from_secs(15);
/// How often a sync asks friends again what they have.
const HAVE_REFRESH: Duration = Duration::from_secs(5);
const CHUNK: usize = 65536;
const NOT_IN_ROOM: &str = "not in this room";
/// Why a friend closed a connection at once. Both can pass (a full slot
/// frees up, a roster catches up), so the asker treats them like busy.
const CLOSE_NOT_IN_ROOM: u32 = 1;
const CLOSE_BUSY: u32 = 3;
/// Closed for being idle: the asker may have sent a request just as it
/// closed, and dials again instead of counting a failure.
const CLOSE_IDLE: u32 = 4;
/// A friend transfer must keep moving, or it's cut off (and the file comes
/// from the host): a friend trickling a byte every few seconds must not hold
/// up a sync, or an upload slot, for ever. Progress, not a deadline per
/// file: under a strict upload limit a big file is slow but still moving.
pub const RECEIVE_LIMITS: crate::network::transfer::FriendLimits = crate::network::transfer::FriendLimits {
    // A 64 KB chunk is ~88 KB as JSON.
    max_message: 1024 * 1024,
    // 25 KB/s: a padded message trickling in still has to carry this much
    // file data per window.
    min_bytes: 256 * 1024,
    window: Duration::from_secs(10),
};
/// A friend this many times slower than the host has been this sync is cut
/// off and not asked again: the sync waits on the file it's sending, so a
/// slow friend made Party mode slower than the host alone. Generous on
/// purpose: the host's speed is counted in file bytes and it may send them
/// compressed (~3:1 for saves), while a friend sends them plain and splits
/// its upload over `seed::MAX_UPLOADS` transfers. A quarter dropped healthy
/// friends; this only catches one far behind (a 512 KB/s Wi-Fi friend next
/// to a 100 MB/s wired host).
const SLOWER_THAN_HOST: u64 = 16;
/// Host downloads measured before that comparison counts (small files are
/// mostly latency and understate the host).
const HOST_SAMPLE: u64 = 8 * 1024 * 1024;
/// A write the reader doesn't take for this long: it stopped reading.
const SEND_STALL: Duration = Duration::from_secs(15);
/// How long a new connection may take to settle on a direct LAN path (it
/// can start on a relay and move over). Longer in tests: ten friends
/// hashing in one process can hold a loopback path up for seconds.
const DIRECT_WAIT: Duration = if cfg!(test) { Duration::from_secs(10) } else { Duration::from_secs(2) };

/// Connections served, by (our endpoint, friend). Our endpoint is part of
/// the key because tests run many friends in one process: one shared count
/// made the third friend Ann dialled refuse her as "full".
static SERVED: std::sync::Mutex<Option<HashMap<(String, String), usize>>> = std::sync::Mutex::new(None);

/// A served connection's slot, released when it ends.
struct Slot((String, String));

impl Slot {
    fn take(us: &str, node: &str) -> Option<Slot> {
        let mut map = SERVED.lock().unwrap_or_else(|e| e.into_inner());
        let map = map.get_or_insert_with(HashMap::new);
        let total: usize = map.iter().filter(|((u, _), _)| u == us).map(|(_, n)| n).sum();
        let key = (us.to_string(), node.to_string());
        let mine = map.get(&key).copied().unwrap_or(0);
        if total >= MAX_SERVED_CONNECTIONS || mine >= MAX_CONNECTIONS_PER_FRIEND {
            return None;
        }
        *map.entry(key.clone()).or_default() += 1;
        Some(Slot(key))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut map = SERVED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = map.as_mut() {
            if let Some(n) = map.get_mut(&self.0) {
                *n -= 1;
                if *n == 0 {
                    map.remove(&self.0);
                }
            }
        }
    }
}

/// What this PC offers friends, for its room report: only as a friend in a
/// Party-mode room, with an endpoint and a LAN address.
pub fn our_seed(st: &AppState) -> Option<SeedInfo> {
    if st.session_type != SessionType::Client || !st.room_view.party {
        return None;
    }
    let ep = st.seed_ep.as_ref()?;
    SeedInfo { node: crate::crews::node_id_hex(&ep.id()), addrs: st.seed_addrs.clone() }.cleaned()
}

/// The LAN addresses friends can reach `ep` on: every LAN IPv4 of this PC
/// with the endpoint's port.
pub fn lan_addrs(ep: &iroh::Endpoint) -> Vec<String> {
    let Some(port) = ep.bound_sockets().iter().find(|a| a.is_ipv4()).map(|a| a.port()) else { return Vec::new() };
    crate::network::netutil::local_ipv4_interfaces().into_iter().map(|i| format!("{}:{port}", i.addr)).collect()
}

/// In Party mode, make sure a friend can serve: the app's endpoint (built on
/// first use) and its addresses. Tests put their own endpoint in first.
pub async fn ensure_endpoint(state: &Arc<Mutex<AppState>>, app: &Events) {
    if state.lock().await.seed_ep.is_some() {
        return;
    }
    match crate::network::iroh_net::endpoint(state, app).await {
        Ok(ep) => {
            let addrs = lan_addrs(&ep);
            let mut st = state.lock().await;
            if st.seed_ep.is_none() {
                st.seed_addrs = addrs;
                st.seed_addrs_auto = true;
                st.seed_ep = Some(ep);
            }
        }
        Err(e) => log::info!("Party mode: no endpoint for passing files on: {e}"),
    }
}

/// Keep our advertised LAN addresses current (Wi-Fi to Ethernet, a new DHCP
/// lease): friends dial what we last reported. Only addresses we made.
pub async fn refresh_addrs(state: &Arc<Mutex<AppState>>) {
    let ep = {
        let st = state.lock().await;
        if !st.seed_addrs_auto {
            return;
        }
        let Some(ep) = st.seed_ep.clone() else { return };
        ep
    };
    let addrs = tokio::task::spawn_blocking(move || lan_addrs(&ep)).await.unwrap_or_default();
    let mut st = state.lock().await;
    if st.seed_addrs != addrs {
        st.seed_addrs = addrs;
    }
}

/// Friends in our room who seed, by node id (who we serve), and the room's
/// token: a request must carry it, so a node id a member merely claimed
/// for an outsider gets that outsider nothing.
fn roster(st: &AppState) -> Option<(HashSet<String>, String)> {
    if st.session_type != SessionType::Client || !st.room_view.party || st.room_view.token.is_empty() {
        return None;
    }
    Some((st.room_view.members.iter().filter_map(|m| m.seed.as_ref().map(|s| s.node.clone())).collect(), st.room_view.token.clone()))
}

fn allowed(st: &AppState, node: &str, token: &str) -> bool {
    roster(st).is_some_and(|(nodes, t)| nodes.contains(node) && t == token)
}

/// What we can serve: the host's shared files by hash (the only content we
/// ever serve) with their sizes, and the ones our scanned files have.
/// Files received this session are looked up in `seedable` on top: adding
/// one must not rebuild this (it clones every path) on every download.
#[derive(Debug, Default)]
pub struct Servable {
    shared: HashMap<String, u64>,
    local: HashMap<String, (u64, String)>,
}

impl Servable {
    /// Where we have `hash` (with the host's size for it).
    fn find(&self, hash: &str, seedable: &HashMap<String, String>) -> Option<(u64, String)> {
        self.local.get(hash).cloned().or_else(|| Some((*self.shared.get(hash)?, seedable.get(hash)?.clone())))
    }

    fn local_prefixes(&self) -> HashSet<u64> {
        self.local.keys().filter_map(|h| seed::prefix(h)).collect()
    }

    /// Files received this session that the host shares, among `asked`, and
    /// not already in the scanned list: (prefix, hash, path, size), for
    /// `still_there` to check on disk.
    fn received(&self, seedable: &HashMap<String, String>, asked: &HashSet<u64>) -> Vec<(u64, String, String, u64)> {
        seedable
            .iter()
            .filter(|(h, _)| !self.local.contains_key(*h))
            .filter_map(|(h, path)| {
                let size = *self.shared.get(h)?;
                let p = seed::prefix(h)?;
                asked.contains(&p).then(|| (p, h.clone(), path.clone(), size))
            })
            .collect()
    }
}

/// Which received files are still where we got them, at the host's size.
/// A friend that disabled, deleted or undid them since must not advertise
/// them: every "yes" it can't serve costs the asker a strike, and three
/// of those dropped the friend for the whole sync.
fn still_there(base: &str, files: Vec<(u64, String, String, u64)>) -> (Vec<u64>, Vec<String>) {
    let (mut here, mut gone) = (Vec::new(), Vec::new());
    for (p, hash, rel, size) in files {
        let ok = crate::utils::safe_join(base, &rel)
            .ok()
            .and_then(|path| std::fs::symlink_metadata(path).ok())
            .is_some_and(|m| m.file_type().is_file() && m.len() == size);
        if ok {
            here.push(p);
        } else {
            gone.push(hash);
        }
    }
    (here, gone)
}

/// Cached until either file list changes: every friend's request asks.
fn servable(st: &mut AppState) -> Arc<Servable> {
    let Some(host) = st.connections.values().next().and_then(|c| c.remote_manifest.as_ref()) else { return Arc::default() };
    // `generated_at` is in seconds: two scans in one second must still
    // rebuild it, so the change counter is part of the key.
    let key = (st.local_manifest.generated_at, host.generated_at, host.files.len(), st.local_manifest.files.len(), st.seed_gen);
    if let Some((k, map)) = &st.seed_cache {
        // Same lists and nothing received since; a rescan within the same
        // second with the same count is caught by the hashes we check at
        // serve time anyway (size on disk, then the receiver's hash).
        if *k == key {
            return map.clone();
        }
    }
    let shared: HashMap<String, u64> = host.files.values().filter(|f| !f.hash.is_empty()).map(|f| (f.hash.clone(), f.size)).collect();
    let mut local = HashMap::new();
    for f in st.local_manifest.files.values() {
        if shared.get(f.hash.as_str()) == Some(&f.size) {
            local.insert(f.hash.clone(), (f.size, f.relative_path.clone()));
        }
    }
    let map = Arc::new(Servable { shared, local });
    st.seed_cache = Some((key, map.clone()));
    map
}

/// Direct and on the LAN: a hole-punched internet path is direct too, but
/// Party mode is for the room you're in.
fn is_direct_lan(conn: &iroh::endpoint::Connection) -> bool {
    conn.paths().iter().any(|p| p.is_selected() && matches!(p.remote_addr(), iroh::TransportAddr::Ip(a) if seed::is_lan_ip(a.ip())))
}

/// `is_direct_lan`, giving a fresh connection `DIRECT_WAIT` to get there.
/// False at once for a connection that's closed (refused) meanwhile.
async fn settles_direct_lan(conn: &iroh::endpoint::Connection) -> bool {
    let started = std::time::Instant::now();
    loop {
        if is_direct_lan(conn) {
            return true;
        }
        if conn.close_reason().is_some() || started.elapsed() >= DIRECT_WAIT {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Serve one friend's connection (already accepted, `seed::ALPN`).
pub async fn serve(conn: iroh::endpoint::Connection, state: Arc<Mutex<AppState>>) {
    let remote = crate::crews::node_id_hex(&conn.remote_id());
    let in_room = roster(&*state.lock().await).is_some_and(|(nodes, _)| nodes.contains(&remote));
    if !in_room {
        conn.close(CLOSE_NOT_IN_ROOM.into(), NOT_IN_ROOM.as_bytes());
        return;
    }
    let us = state.lock().await.seed_ep.as_ref().map(|ep| crate::crews::node_id_hex(&ep.id())).unwrap_or_default();
    let Some(_slot) = Slot::take(&us, &remote) else {
        conn.close(CLOSE_BUSY.into(), b"busy");
        return;
    };
    if !settles_direct_lan(&conn).await {
        conn.close(2u32.into(), b"not a direct LAN path");
        return;
    }
    let streams = Arc::new(tokio::sync::Semaphore::new(MAX_STREAMS_PER_CONNECTION));
    loop {
        let Ok(permit) = streams.clone().acquire_owned().await else { return };
        // Idle means no request running, not just no new one: a long upload
        // used to outlast `IDLE`, the loop stopped accepting, and the
        // friend's next request on the still-open connection went unanswered.
        let (send, recv) = loop {
            tokio::select! {
                r = conn.accept_bi() => match r {
                    Ok(s) => break s,
                    Err(_) => return,
                },
                _ = tokio::time::sleep(IDLE) => {
                    // Only our own permit taken: nothing is running.
                    if streams.available_permits() + 1 >= MAX_STREAMS_PER_CONNECTION {
                        conn.close(CLOSE_IDLE.into(), b"idle");
                        return;
                    }
                }
            }
        };
        let mut s = PeerStream::iroh(conn.clone(), send, recv);
        let state = state.clone();
        let remote = remote.clone();
        // Each stream on its own: a slow upload doesn't hold up a have-list.
        tokio::spawn(async move {
            let _permit = permit;
            let _ = serve_request(&mut s, &state, &remote).await;
            s.close_gracefully().await;
        });
    }
}

async fn serve_request(s: &mut PeerStream, state: &Arc<Mutex<AppState>>, remote: &str) -> Result<(), String> {
    let Some(msg) = protocol::try_recv_message_capped(s, Duration::from_secs(10), MAX_SEED_MESSAGE).await? else { return Ok(()) };
    let token = match &msg {
        Message::SeedHaveRequest { token, .. } | Message::SeedFileRequest { token, .. } => token.clone(),
        _ => return protocol::send_message(s, &Message::Error { message: "bad request".into() }).await,
    };
    // Again per request: a friend who left the room since is refused.
    // Only what this request needs is worked out under the lock.
    let asked = match &msg {
        Message::SeedHaveRequest { prefixes, .. } => match seed::decode_prefixes(prefixes) {
            Some(a) => Some(a),
            None => return protocol::send_message(s, &Message::Error { message: "bad request".into() }).await,
        },
        _ => None,
    };
    let (mut have, received, found, base, uploads) = {
        let mut st = state.lock().await;
        if !allowed(&st, remote, &token) {
            drop(st);
            return protocol::send_message(s, &Message::Error { message: NOT_IN_ROOM.into() }).await;
        }
        let servable = servable(&mut st);
        let (have, received, found) = match (&msg, &asked) {
            (Message::SeedHaveRequest { .. }, Some(asked)) => {
                let set: HashSet<u64> = asked.iter().copied().collect();
                (servable.local_prefixes(), servable.received(&st.seedable, &set), None)
            }
            (Message::SeedFileRequest { hash, .. }, _) => (HashSet::new(), Vec::new(), servable.find(hash, &st.seedable)),
            _ => (HashSet::new(), Vec::new(), None),
        };
        (have, received, found, st.active_game_path().ok(), st.seed_uploads.clone())
    };
    // Received files are checked on disk, outside the lock (a few thousand
    // stats), and the ones that went are forgotten.
    if !received.is_empty() {
        let (here, gone) = match base.clone() {
            Some(b) => tokio::task::spawn_blocking(move || still_there(&b, received)).await.unwrap_or_default(),
            None => (Vec::new(), Vec::new()),
        };
        have.extend(here);
        if !gone.is_empty() {
            let mut st = state.lock().await;
            for h in &gone {
                st.seedable.remove(h);
            }
            st.seed_gen += 1;
        }
    }
    match msg {
        Message::SeedHaveRequest { .. } => {
            let asked = asked.unwrap_or_default();
            let bits: Vec<bool> = asked.iter().map(|p| have.contains(p)).collect();
            protocol::send_message(s, &Message::SeedHave { bits: seed::encode_bits(&bits) }).await
        }
        Message::SeedFileRequest { hash, size, .. } => {
            let (Some(base), Some((want, rel))) = (base, found) else {
                return protocol::send_message(s, &Message::Error { message: "missing".into() }).await;
            };
            if want != size {
                return protocol::send_message(s, &Message::Error { message: "missing".into() }).await;
            }
            let Ok(_upload) = uploads.try_acquire_owned() else {
                return protocol::send_message(s, &Message::Error { message: "busy".into() }).await;
            };
            #[cfg(test)]
            state.lock().await.seed_served.push(hash.clone());
            send_file(s, &base, &rel, &hash, size).await
        }
        _ => unreachable!("checked above"),
    }
}

/// Stream one file like a host does. The receiver checks the hash, so a file
/// that changed since only fails there.
async fn send_file(s: &mut PeerStream, base: &str, rel: &str, hash: &str, size: u64) -> Result<(), String> {
    use tokio::io::AsyncReadExt;
    let path: PathBuf = match crate::utils::safe_join(base, rel) {
        Ok(p) => p,
        Err(_) => return protocol::send_message(s, &Message::Error { message: "missing".into() }).await,
    };
    let md = tokio::fs::symlink_metadata(&path).await.ok().filter(|m| m.file_type().is_file() && m.len() == size);
    let Some(_) = md else { return protocol::send_message(s, &Message::Error { message: "missing".into() }).await };
    let mut file = tokio::fs::File::open(&path).await.map_err(|e| e.to_string())?;
    // Every write bounded: a friend that stops reading would otherwise hold
    // the upload slot (and with it every other friend's uploads) for ever.
    // Not paced by Max upload speed: that keeps the household's internet
    // usable, and this only ever runs over a direct LAN path. Pacing it
    // made a friend with a low limit far slower than the host.
    async fn send(s: &mut PeerStream, m: &Message) -> Result<(), String> {
        tokio::time::timeout(SEND_STALL, protocol::send_message(s, m)).await.map_err(|_| "stopped reading".to_string())?
    }
    send(s, &Message::FileHeader { path: hash.to_string(), size, hash: hash.to_string() }).await?;
    let mut buf = vec![0u8; CHUNK];
    let mut offset = 0u64;
    while offset < size {
        let n = file.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            // Shrunk while sending: the receiver's size check fails it.
            break;
        }
        #[cfg(test)]
        {
            let rate = TEST_PACE.load(std::sync::atomic::Ordering::Relaxed);
            if rate > 0 {
                tokio::time::sleep(Duration::from_millis(n as u64 * 1000 / rate)).await;
            }
        }
        let data = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
        send(s, &Message::FileChunk { data, offset, compressed: false }).await?;
        offset += n as u64;
    }
    send(s, &Message::FileComplete { path: hash.to_string() }).await
}

/// Why a friend didn't deliver a file.
#[derive(Debug)]
pub struct FetchError {
    /// Only busy: worth asking again for another file.
    pub busy: bool,
    /// The friend no longer has this file (it said yes before it disabled
    /// or deleted it): not this file from it again, but no strike.
    pub gone: bool,
    pub message: String,
}

fn fail(message: impl Into<String>) -> FetchError {
    FetchError { busy: false, gone: false, message: message.into() }
}

fn busy(message: impl Into<String>) -> FetchError {
    FetchError { busy: true, gone: false, message: message.into() }
}

/// The friend closed the connection at once with a reason that passes
/// (slots full, roster behind ours).
fn closed_with(conn: &iroh::endpoint::Connection, code: u32) -> bool {
    matches!(conn.close_reason(), Some(iroh::endpoint::ConnectionError::ApplicationClosed(c)) if c.error_code == code.into())
}

fn refused(conn: &iroh::endpoint::Connection) -> bool {
    matches!(conn.close_reason(), Some(iroh::endpoint::ConnectionError::ApplicationClosed(c))
        if c.error_code == CLOSE_BUSY.into() || c.error_code == CLOSE_NOT_IN_ROOM.into())
}

/// One sync's friends: who has what, open connections, what came from them.
pub struct SeedSession {
    ep: iroh::Endpoint,
    /// For the room's current secret: it changes when someone leaves, and a
    /// copy taken at the start made every friend refuse the rest of the sync.
    state: Arc<Mutex<AppState>>,
    friends: Vec<SeedInfo>,
    /// Friends that couldn't be reached or answered wrong: skipped for the
    /// rest of this sync (dialling them again cost seconds each time).
    dead: std::sync::Mutex<HashSet<String>>,
    conns: Mutex<HashMap<String, iroh::endpoint::Connection>>,
    /// One dial per friend at a time: a have-list and two fetches dialling
    /// at once made a third connection the friend refuses (two per friend),
    /// and that refusal dropped the friend for the whole sync.
    dials: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
    planner: std::sync::Mutex<Planner>,
    last_have: std::sync::Mutex<Option<std::time::Instant>>,
    refreshing: std::sync::atomic::AtomicBool,
    pub from_friends: std::sync::atomic::AtomicU64,
    /// Friend downloads running now, and the most at once (tests).
    in_flight: std::sync::atomic::AtomicUsize,
    pub max_in_flight: std::sync::atomic::AtomicUsize,
    /// Friends that answered "busy" (tests: we should never cause it alone).
    pub busy: std::sync::atomic::AtomicUsize,
    /// Strikes and give-ups (tests: a healthy friend never gets one).
    pub failed: std::sync::atomic::AtomicUsize,
    /// Why, for the log (and tests): the first few only.
    pub errors: std::sync::Mutex<Vec<String>>,
    /// Host downloads this sync: bytes and time, for `limits`.
    host: std::sync::Mutex<(u64, Duration)>,
}

impl SeedSession {
    /// None unless we're a friend in a Party-mode room with other seeds.
    pub async fn start(state: &Arc<Mutex<AppState>>) -> Option<Arc<SeedSession>> {
        let st = state.lock().await;
        let ours = our_seed(&st)?;
        let ep = st.seed_ep.clone()?;
        roster(&st)?;
        let friends: Vec<SeedInfo> = st.room_view.members.iter().filter_map(|m| m.seed.clone()).filter(|s| s.node != ours.node).collect();
        (!friends.is_empty()).then(|| {
            Arc::new(SeedSession {
                ep,
                state: state.clone(),
                friends,
                dead: std::sync::Mutex::new(HashSet::new()),
                conns: Mutex::new(HashMap::new()),
                dials: std::sync::Mutex::new(HashMap::new()),
                planner: std::sync::Mutex::new(Planner::default()),
                last_have: std::sync::Mutex::new(None),
                refreshing: std::sync::atomic::AtomicBool::new(false),
                from_friends: std::sync::atomic::AtomicU64::new(0),
                in_flight: std::sync::atomic::AtomicUsize::new(0),
                max_in_flight: std::sync::atomic::AtomicUsize::new(0),
                busy: std::sync::atomic::AtomicUsize::new(0),
                failed: std::sync::atomic::AtomicUsize::new(0),
                errors: std::sync::Mutex::new(Vec::new()),
                host: std::sync::Mutex::new((0, Duration::ZERO)),
            })
        })
    }

    fn planner(&self) -> std::sync::MutexGuard<'_, Planner> {
        self.planner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A file that came from the host (for the speed a friend must keep up).
    pub fn host_done(&self, bytes: u64, took: Duration) {
        let mut h = self.host.lock().unwrap_or_else(|e| e.into_inner());
        h.0 += bytes;
        h.1 += took;
    }

    /// `RECEIVE_LIMITS`, raised to `1/SLOWER_THAN_HOST` of the host's speed once it's known.
    fn limits(&self) -> crate::network::transfer::FriendLimits {
        let (bytes, took) = *self.host.lock().unwrap_or_else(|e| e.into_inner());
        let mut l = RECEIVE_LIMITS;
        l.min_bytes = l.min_bytes.max(min_window_bytes(bytes, took, l.window));
        l
    }

    fn note_failure(&self, what: String) {
        self.failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        log::info!("Party mode: {what}");
        let mut e = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        if e.len() < 20 {
            e.push(what);
        }
    }

    fn give_up_on(&self, node: &str, why: &str) {
        self.note_failure(format!("gave up on {}: {why}", &node[..node.len().min(8)]));
        self.dead.lock().unwrap_or_else(|e| e.into_inner()).insert(node.to_string());
        self.planner().drop_friend(node);
    }

    fn is_dead(&self, node: &str) -> bool {
        self.dead.lock().unwrap_or_else(|e| e.into_inner()).contains(node)
    }

    async fn connection(&self, friend: &SeedInfo) -> Result<iroh::endpoint::Connection, FetchError> {
        let gate = self.dials.lock().unwrap_or_else(|e| e.into_inner()).entry(friend.node.clone()).or_default().clone();
        let _dialling = gate.lock().await;
        if let Some(c) = self.conns.lock().await.get(&friend.node) {
            if c.close_reason().is_none() {
                return Ok(c.clone());
            }
        }
        let id = crate::crews::parse_node_id(&friend.node).ok_or_else(|| fail("bad node id"))?;
        let addrs = friend.addrs.iter().filter_map(|a| a.parse().ok()).map(iroh::TransportAddr::Ip);
        let addr = iroh::EndpointAddr::from_parts(id, addrs);
        let conn = tokio::time::timeout(CONNECT_WAIT, self.ep.connect(addr, seed::ALPN))
            .await
            .map_err(|_| fail("timed out"))?
            .map_err(|e| fail(e.to_string()))?;
        if !settles_direct_lan(&conn).await {
            // Refused before a path was chosen (slots full, roster behind):
            // busy, as after one; it was counted as a failure here.
            if refused(&conn) {
                return Err(busy("refused"));
            }
            conn.close(2u32.into(), b"not a direct LAN path");
            return Err(fail("not a direct LAN path"));
        }
        self.conns.lock().await.insert(friend.node.clone(), conn.clone());
        Ok(conn)
    }

    async fn token(&self) -> String {
        self.state.lock().await.room_view.token.clone()
    }

    async fn ask(&self, friend: &SeedInfo, request: Message) -> Result<(PeerStream, Message), FetchError> {
        tokio::time::timeout(ASK_DEADLINE, async {
            match self.ask_once(friend, &request).await {
                // It closed the connection as idle just as we used it: a
                // fresh one (`connection` dials again for a closed one).
                Err((e, Some(conn))) if closed_with(&conn, CLOSE_IDLE) => {
                    log::debug!("Party mode: friend closed an idle connection ({}); asking again", e.message);
                    self.ask_once(friend, &request).await.map_err(|(e, _)| e)
                }
                r => r.map_err(|(e, _)| e),
            }
        })
        .await
        .map_err(|_| fail("too slow"))?
    }

    /// One try at `ask`; on failure, the connection it used (if it got one).
    async fn ask_once(&self, friend: &SeedInfo, request: &Message) -> Result<(PeerStream, Message), (FetchError, Option<iroh::endpoint::Connection>)> {
        {
            let conn = self.connection(friend).await.map_err(|e| (e, None))?;
            let result = async {
                let (send, recv) = tokio::time::timeout(REPLY_WAIT, conn.open_bi()).await.map_err(|_| fail("timed out")).and_then(|r| r.map_err(|e| fail(e.to_string())))?;
                let mut s = PeerStream::iroh(conn.clone(), send, recv);
                protocol::send_message(&mut s, request).await.map_err(fail)?;
                let reply = protocol::try_recv_message_capped(&mut s, REPLY_WAIT, MAX_SEED_MESSAGE).await.map_err(fail)?.ok_or_else(|| fail("no answer"))?;
                Ok::<_, FetchError>((s, reply))
            }
            .await;
            match result {
                Err(e) if refused(&conn) => Err((busy(e.message), Some(conn))),
                Err(e) => Err((e, Some(conn))),
                Ok(r) => Ok(r),
            }
        }
    }

    /// Whether `refresh_have` would ask now (building its list costs a pass
    /// over the plan, so the sync checks first).
    pub fn have_due(&self) -> bool {
        self.last_have.lock().unwrap_or_else(|e| e.into_inner()).is_none_or(|t| t.elapsed() >= HAVE_REFRESH)
    }

    /// Ask each friend which of `remaining` (hashes) it has. The first time
    /// the sync waits for the answers (otherwise its first files all go to
    /// the host); after that it runs in the background, so a slow friend
    /// never holds up the downloads.
    pub async fn refresh_have(self: &Arc<Self>, remaining: Vec<String>) {
        let first = {
            let mut last = self.last_have.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|t| t.elapsed() < HAVE_REFRESH) {
                return;
            }
            let first = last.is_none();
            *last = Some(std::time::Instant::now());
            first
        };
        if self.refreshing.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        let run = async move {
            me.refresh_now(&remaining).await;
            me.refreshing.store(false, std::sync::atomic::Ordering::SeqCst);
        };
        if first {
            // Awaited by the sync, so Cancel must reach it (each ask is also
            // bounded by `ASK_DEADLINE`).
            let cancelled = async {
                while !crate::commands::sync::cancel_requested() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            };
            tokio::select! {
                _ = run => {}
                _ = cancelled => self.refreshing.store(false, std::sync::atomic::Ordering::SeqCst),
            }
        } else {
            tokio::spawn(run);
        }
    }

    async fn refresh_now(self: &Arc<Self>, remaining: &[String]) {
        let prefixes: Vec<u64> = remaining.iter().filter_map(|h| seed::prefix(h)).take(seed::MAX_HAVE_QUERY).collect();
        if prefixes.is_empty() {
            return;
        }
        let encoded = seed::encode_prefixes(&prefixes);
        let token = self.token().await;
        let mut asks = tokio::task::JoinSet::new();
        for f in self.friends.iter().filter(|f| !self.is_dead(&f.node)).cloned() {
            let (me, request) = (self.clone(), Message::SeedHaveRequest { token: token.clone(), prefixes: encoded.clone() });
            asks.spawn(async move {
                let result = me.ask(&f, request).await;
                (f, result)
            });
        }
        while let Some(Ok((friend, result))) = asks.join_next().await {
            let bits = match result {
                // Refused for now (slots full, roster behind): next round.
                Err(e) if e.busy => continue,
                Ok((_, Message::SeedHave { ref bits })) => seed::decode_bits(bits, prefixes.len()),
                // Mid-rotation of the room's secret (someone just left): it
                // or we have the new one first. Ask again next round.
                Ok((_, Message::Error { message })) if message == NOT_IN_ROOM => continue,
                _ => None,
            };
            match bits {
                Some(bits) => {
                    let have = prefixes.iter().zip(bits).filter(|(_, b)| *b).map(|(p, _)| *p).collect();
                    self.planner().set_have(&friend.node, have);
                }
                None => {
                    let why = match &result {
                        Err(e) => e.message.clone(),
                        Ok(_) => "unexpected answer".to_string(),
                    };
                    self.give_up_on(&friend.node, &why)
                }
            }
        }
    }

    /// Whether a friend with a free slot has `hash`.
    pub fn can_pick(&self, hash: &str) -> bool {
        seed::prefix(hash).is_some_and(|f| self.planner().pick(f).is_some())
    }

    /// The friend to ask for `hash`, holding its slot: `release` it after
    /// the download, whatever happened (it may not even have been asked).
    pub fn reserve(&self, hash: &str) -> Option<String> {
        self.planner().reserve(seed::prefix(hash)?)
    }

    pub fn release(&self, node: &str) {
        self.planner().release(node);
    }

    /// `reserve`, released when the returned hold is dropped: a download
    /// task that panics must not keep the friend's slot for the whole sync.
    pub fn hold(self: &Arc<Self>, hash: &str) -> Option<Hold> {
        let node = self.reserve(hash)?;
        Some(Hold { session: self.clone(), node })
    }

    /// Get `hash` from `node` into `tmp_path`, checked like any download.
    /// Cut off when it stops moving (`RECEIVE_LIMITS`), and Cancel stops it
    /// at once (`receive_file` then ends the file).
    pub async fn fetch(&self, node: &str, hash: &str, size: u64, tmp_path: &std::path::Path, label: &str) -> Result<(), FetchError> {
        let file = seed::prefix(hash).unwrap_or(0);
        let cancelled = async {
            while !crate::commands::sync::cancel_requested() {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        };
        let now = self.in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
        let result = tokio::select! {
            r = self.fetch_inner(node, hash, size, tmp_path, label) => r,
            _ = cancelled => Err(fail("cancelled")),
        };
        self.in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        match &result {
            Ok(()) => {
                self.planner().served(node);
                self.from_friends.fetch_add(size, std::sync::atomic::Ordering::Relaxed);
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(tmp_path).await;
                if e.busy {
                    self.busy.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if e.message == crate::network::transfer::TOO_SLOW {
                    // Far behind the host (or trickling): the rest comes from
                    // the host or other friends.
                    self.planner().failed(node, file, false);
                    self.give_up_on(node, "too slow");
                } else if e.gone {
                    self.planner().gone(node, file);
                } else {
                    if !e.busy {
                        self.note_failure(format!("{} from {}: {}", label, &node[..node.len().min(8)], e.message));
                    }
                    self.planner().failed(node, file, e.busy);
                }
                if !e.busy && !e.gone {
                    // A broken or stalling stream: the connection may be
                    // stuck too, so the next ask dials again.
                    self.conns.lock().await.remove(node);
                }
            }
        }
        result
    }

    async fn fetch_inner(&self, node: &str, hash: &str, size: u64, tmp_path: &std::path::Path, label: &str) -> Result<(), FetchError> {
        let friend = self.friends.iter().find(|f| f.node == node).ok_or_else(|| fail("not a friend"))?.clone();
        let token = self.token().await;
        let (mut s, reply) = self.ask(&friend, Message::SeedFileRequest { token, hash: hash.to_string(), size }).await?;
        match reply {
            Message::FileHeader { size: got, hash: h, .. } if got == size && h == hash => {}
            // A rotation of the room's secret counts like busy: not this
            // friend's fault, and it's fine again on the next poll.
            Message::Error { message } => return Err(FetchError { busy: message == "busy" || message == NOT_IN_ROOM, gone: message == "missing", message }),
            _ => return Err(fail("unexpected answer")),
        }
        crate::network::transfer::receive_file_body_limited(&mut s, tmp_path, size, hash, label, Some(self.limits())).await.map_err(|(e, _)| fail(e))
    }
}

/// The bytes per `window` a friend must send: `1/SLOWER_THAN_HOST` of the
/// host's measured speed, or 0 until enough of the host is measured.
fn min_window_bytes(host_bytes: u64, host_took: Duration, window: Duration) -> u64 {
    if host_bytes < HOST_SAMPLE || host_took.is_zero() {
        return 0;
    }
    let per_window = host_bytes as u128 * window.as_millis() / host_took.as_millis().max(1);
    (per_window / SLOWER_THAN_HOST as u128).min(u64::MAX as u128) as u64
}

/// A friend's slot held for one download (`SeedSession::hold`).
pub struct Hold {
    pub session: Arc<SeedSession>,
    pub node: String,
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.session.release(&self.node);
    }
}

/// Tests: serve friends from `ep` like the app's accept loop does.
#[cfg(test)]
pub fn spawn_accept_loop(ep: iroh::Endpoint, state: Arc<Mutex<AppState>>) {
    tokio::spawn(async move {
        while let Some(incoming) = ep.accept().await {
            let state = state.clone();
            tokio::spawn(async move {
                if let Ok(conn) = incoming.await {
                    if conn.alpn() == seed::ALPN {
                        serve(conn, state).await;
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_friend_must_keep_up_with_a_sixteenth_of_the_host() {
        let w = Duration::from_secs(10);
        // Not enough of the host measured yet: no extra floor.
        assert_eq!(min_window_bytes(HOST_SAMPLE - 1, Duration::from_secs(1), w), 0);
        assert_eq!(min_window_bytes(HOST_SAMPLE, Duration::ZERO, w), 0);
        // 100 MB/s host: 1 GB per 10 s window, a sixteenth of it required.
        assert_eq!(min_window_bytes(100_000_000, Duration::from_secs(1), w), 62_500_000);
        // A slow host asks little of friends.
        assert_eq!(min_window_bytes(16_000_000, Duration::from_secs(100), w), 100_000);
    }

    #[test]
    fn received_files_count_only_while_they_are_still_there() {
        let dir = crate::testutil::temp_dir("seed-still-there");
        crate::testutil::write_file(&dir, "Mods/a.package", &[1u8; 10]);
        crate::testutil::write_file(&dir, "Mods/b.package", &[1u8; 10]);
        // b disabled since (renamed), c deleted, a's size no longer the host's.
        std::fs::rename(dir.join("Mods/b.package"), dir.join("Mods/b.package.disabled")).unwrap();
        let base = dir.to_string_lossy().to_string();
        let files = vec![
            (1, "ha".to_string(), "Mods/a.package".to_string(), 10),
            (2, "hb".to_string(), "Mods/b.package".to_string(), 10),
            (3, "hc".to_string(), "Mods/c.package".to_string(), 10),
            (4, "hd".to_string(), "Mods/a.package".to_string(), 99),
            (5, "he".to_string(), "../outside".to_string(), 10),
        ];
        let (here, mut gone) = still_there(&base, files);
        gone.sort();
        assert_eq!(here, vec![1]);
        assert_eq!(gone, vec!["hb", "hc", "hd", "he"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
