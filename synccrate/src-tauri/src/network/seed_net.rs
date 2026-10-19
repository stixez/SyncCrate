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
/// A friend's connection with no request for this long is closed.
const IDLE: Duration = Duration::from_secs(60);
const CONNECT_WAIT: Duration = Duration::from_secs(3);
const REPLY_WAIT: Duration = Duration::from_secs(5);
/// A whole answer (not just its first byte) within this: a friend could
/// otherwise trickle a padded 4 MB reply for half an hour.
const ASK_DEADLINE: Duration = Duration::from_secs(15);
/// How often a sync asks friends again what they have.
const HAVE_REFRESH: Duration = Duration::from_secs(5);
const CHUNK: usize = 65536;
const NOT_IN_ROOM: &str = "not in this room";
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
/// A write the reader doesn't take for this long: it stopped reading.
const SEND_STALL: Duration = Duration::from_secs(15);
/// How long a new connection may take to settle on a direct LAN path (it
/// can start on a relay and move over).
const DIRECT_WAIT: Duration = Duration::from_secs(2);

static SERVED: std::sync::Mutex<Option<HashMap<String, usize>>> = std::sync::Mutex::new(None);

/// A served connection's slot, released when it ends.
struct Slot(String);

impl Slot {
    fn take(node: &str) -> Option<Slot> {
        let mut map = SERVED.lock().unwrap_or_else(|e| e.into_inner());
        let map = map.get_or_insert_with(HashMap::new);
        let total: usize = map.values().sum();
        let mine = map.get(node).copied().unwrap_or(0);
        if total >= MAX_SERVED_CONNECTIONS || mine >= MAX_CONNECTIONS_PER_FRIEND {
            return None;
        }
        *map.entry(node.to_string()).or_default() += 1;
        Some(Slot(node.to_string()))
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

    fn prefixes(&self, seedable: &HashMap<String, String>) -> HashSet<u64> {
        self.local.keys().chain(seedable.keys().filter(|h| self.shared.contains_key(*h))).filter_map(|h| seed::prefix(h)).collect()
    }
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
async fn settles_direct_lan(conn: &iroh::endpoint::Connection) -> bool {
    let started = std::time::Instant::now();
    loop {
        if is_direct_lan(conn) {
            return true;
        }
        if started.elapsed() >= DIRECT_WAIT {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Serve one friend's connection (already accepted, `seed::ALPN`).
pub async fn serve(conn: iroh::endpoint::Connection, state: Arc<Mutex<AppState>>) {
    let remote = crate::crews::node_id_hex(&conn.remote_id());
    let in_room = roster(&*state.lock().await).is_some_and(|(nodes, _)| nodes.contains(&remote));
    let Some(_slot) = in_room.then(|| Slot::take(&remote)).flatten() else {
        conn.close(1u32.into(), b"not in this room");
        return;
    };
    if !settles_direct_lan(&conn).await {
        conn.close(2u32.into(), b"not a direct LAN path");
        return;
    }
    let streams = Arc::new(tokio::sync::Semaphore::new(MAX_STREAMS_PER_CONNECTION));
    loop {
        let Ok(permit) = streams.clone().acquire_owned().await else { return };
        let (send, recv) = match tokio::time::timeout(IDLE, conn.accept_bi()).await {
            Ok(Ok(s)) => s,
            _ => return,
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
    let (have, found, base, uploads) = {
        let mut st = state.lock().await;
        if !allowed(&st, remote, &token) {
            drop(st);
            return protocol::send_message(s, &Message::Error { message: NOT_IN_ROOM.into() }).await;
        }
        let servable = servable(&mut st);
        let (have, found) = match &msg {
            Message::SeedHaveRequest { .. } => (servable.prefixes(&st.seedable), None),
            Message::SeedFileRequest { hash, .. } => (HashSet::new(), servable.find(hash, &st.seedable)),
            _ => (HashSet::new(), None),
        };
        (have, found, st.active_game_path().ok(), st.seed_uploads.clone())
    };
    match msg {
        Message::SeedHaveRequest { prefixes, .. } => {
            let Some(asked) = seed::decode_prefixes(&prefixes) else {
                return protocol::send_message(s, &Message::Error { message: "bad request".into() }).await;
            };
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
    // The upload limit's pacing is outside these waits.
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
        crate::network::limiter::before_send(n as u64).await;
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
    pub message: String,
}

fn fail(message: impl Into<String>) -> FetchError {
    FetchError { busy: false, message: message.into() }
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
    planner: std::sync::Mutex<Planner>,
    last_have: std::sync::Mutex<Option<std::time::Instant>>,
    refreshing: std::sync::atomic::AtomicBool,
    pub from_friends: std::sync::atomic::AtomicU64,
    /// Friend downloads running now, and the most at once (tests).
    in_flight: std::sync::atomic::AtomicUsize,
    pub max_in_flight: std::sync::atomic::AtomicUsize,
    /// Friends that answered "busy" (tests: we should never cause it alone).
    pub busy: std::sync::atomic::AtomicUsize,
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
                planner: std::sync::Mutex::new(Planner::default()),
                last_have: std::sync::Mutex::new(None),
                refreshing: std::sync::atomic::AtomicBool::new(false),
                from_friends: std::sync::atomic::AtomicU64::new(0),
                in_flight: std::sync::atomic::AtomicUsize::new(0),
                max_in_flight: std::sync::atomic::AtomicUsize::new(0),
                busy: std::sync::atomic::AtomicUsize::new(0),
            })
        })
    }

    fn planner(&self) -> std::sync::MutexGuard<'_, Planner> {
        self.planner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn give_up_on(&self, node: &str) {
        self.dead.lock().unwrap_or_else(|e| e.into_inner()).insert(node.to_string());
        self.planner().drop_friend(node);
    }

    fn is_dead(&self, node: &str) -> bool {
        self.dead.lock().unwrap_or_else(|e| e.into_inner()).contains(node)
    }

    async fn connection(&self, friend: &SeedInfo) -> Result<iroh::endpoint::Connection, FetchError> {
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
            let conn = self.connection(friend).await?;
            let (send, recv) = tokio::time::timeout(REPLY_WAIT, conn.open_bi()).await.map_err(|_| fail("timed out")).and_then(|r| r.map_err(|e| fail(e.to_string())))?;
            let mut s = PeerStream::iroh(conn, send, recv);
            protocol::send_message(&mut s, &request).await.map_err(fail)?;
            let reply = protocol::try_recv_message_capped(&mut s, REPLY_WAIT, MAX_SEED_MESSAGE).await.map_err(fail)?.ok_or_else(|| fail("no answer"))?;
            Ok((s, reply))
        })
        .await
        .map_err(|_| fail("too slow"))?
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
                Ok((_, Message::SeedHave { bits })) => seed::decode_bits(&bits, prefixes.len()),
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
                None => self.give_up_on(&friend.node),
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
                self.planner().failed(node, file, e.busy);
                if !e.busy {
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
            Message::Error { message } => return Err(FetchError { busy: message == "busy" || message == NOT_IN_ROOM, message }),
            _ => return Err(fail("unexpected answer")),
        }
        crate::network::transfer::receive_file_body_limited(&mut s, tmp_path, size, hash, label, Some(RECEIVE_LIMITS)).await.map_err(|(e, _)| fail(e))
    }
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
