use crate::event_sink::Events;
use crate::network::protocol::{self, Message};
use crate::state::{AppState, GameInfo};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use crate::network::stream::PeerStream;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Maximum file size we'll accept from a peer (2 GB)
pub(crate) const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// A host manifest older than this is rescanned before it's served. The file
/// watcher normally marks changes (empty hashes), but it can miss events or
/// not be running; with the hash cache a rescan mostly just stats files.
const HOST_MANIFEST_MAX_AGE_SECS: u64 = 600;

pub(crate) fn host_manifest_needs_rescan(manifest: &crate::state::FileManifest, now: u64) -> bool {
    manifest.files.is_empty()
        || manifest.files.values().any(|f| f.hash.is_empty())
        || now.saturating_sub(manifest.generated_at) > HOST_MANIFEST_MAX_AGE_SECS
}

/// Sent instead of a manifest or a file when the host's links file exists but
/// can't be read: serving anyway could copy files a creator forbids sharing.
const LINKS_UNREADABLE: &str = "The host couldn't read its list of mods shared as links. Try again in a moment.";

/// Maximum simultaneous peer connections a host will accept
const MAX_PEERS: usize = 8;

/// Maximum allowed length for a peer display name
const MAX_PEER_NAME_LEN: usize = 64;

/// Maximum decoded size of a single file chunk (1 MB)
const MAX_CHUNK_SIZE: usize = 1_048_576;

/// Maximum number of packs a peer can advertise
const MAX_PEER_PACKS: usize = 200;
/// Workshop items a peer may list (big RimWorld lists run to a few hundred).
const MAX_PEER_WORKSHOP: usize = 2000;

/// Maximum string length for a pack code or name from a peer
const MAX_PACK_STRING_LEN: usize = 128;

/// Extensions that are already compressed — skip zstd for these.
const SKIP_COMPRESSION_EXTS: &[&str] = &[
    "zip", "7z", "rar", "gz", "bz2", "xz", "zst",
    "png", "jpg", "jpeg", "gif", "webp",
    "dds", "ogg", "mp3", "mp4", "flac", "avi", "mkv",
];

/// Minimum file size to bother compressing (1 KB).
const MIN_COMPRESS_SIZE: u64 = 1024;

/// Check if a file path has an already-compressed extension.
fn should_skip_compression(path: &str) -> bool {
    let lower = path.to_lowercase();
    SKIP_COMPRESSION_EXTS.iter().any(|ext| lower.ends_with(&format!(".{}", ext)))
}

/// Compress a chunk of data using zstd at level 3.
fn compress_chunk(data: &[u8]) -> Result<Vec<u8>, String> {
    zstd::encode_all(std::io::Cursor::new(data), 3)
        .map_err(|e| format!("Compression failed: {}", e))
}

/// Decompress a zstd-compressed chunk, never to more than `MAX_CHUNK_SIZE`:
/// unbounded `decode_all` let a few MB from a malicious host expand to
/// hundreds of GB in memory (a decompression bomb).
fn decompress_chunk(data: &[u8]) -> Result<Vec<u8>, String> {
    zstd::bulk::decompress(data, MAX_CHUNK_SIZE).map_err(|e| format!("Decompression failed (or chunk over {} bytes): {}", MAX_CHUNK_SIZE, e))
}

/// Sanitize GameInfo received from an untrusted peer.
pub(crate) fn sanitize_game_info(info: GameInfo) -> GameInfo {
    let game_version = info.game_version.map(|v| {
        v.chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect::<String>()
    }).filter(|v| !v.is_empty());

    let installed_packs: Vec<_> = info
        .installed_packs
        .into_iter()
        .take(MAX_PEER_PACKS)
        .map(|mut p| {
            // chars(), not String::truncate: that panics when the cut lands
            // inside a multi-byte character (a crafted pack name killed the
            // handler and left a ghost peer behind).
            p.id.code = clean_peer_text(&p.id.code, MAX_PACK_STRING_LEN);
            p.name = clean_peer_text(&p.name, MAX_PACK_STRING_LEN);
            p
        })
        .collect();

    let mut seen = std::collections::HashSet::new();
    let workshop = info.workshop.map(|items| {
        items
            .into_iter()
            .filter(|w| crate::commands::files::is_workshop_id(&w.id) && seen.insert(w.id.clone()))
            .take(MAX_PEER_WORKSHOP)
            .map(|w| crate::state::WorkshopItem {
                name: w.name.map(|n| clean_peer_text(&n, MAX_PACK_STRING_LEN)).filter(|n| !n.trim().is_empty()),
                id: w.id,
            })
            .collect()
    });

    GameInfo {
        game_version,
        installed_packs,
        workshop,
    }
}

/// This PC's game info for the active game, with its Workshop subscriptions
/// read now, not at startup (subscribed to more since). Each side sends it
/// when they connect, so friends can match the host's Workshop mods and the
/// host sees who's missing some.
async fn game_info_to_send(state: &Arc<Mutex<AppState>>, names: bool) -> Option<GameInfo> {
    let (info, workshop_app) = {
        let app_state = state.lock().await;
        let app_id = app_state.game_registry.games.iter().find(|g| g.id == app_state.active_game).and_then(|g| g.steam_workshop_app_id);
        (app_state.game_info.get(&app_state.active_game).cloned(), app_id)
    };
    let Some(app_id) = workshop_app else { return info };
    // No Steam found here (or one SyncCrate doesn't know): say nothing,
    // rather than "subscribed to none", which looked like missing them all.
    let workshop = tokio::task::spawn_blocking(move || {
        let dirs = crate::utils::steam_steamapps_dirs();
        (!dirs.is_empty()).then(|| crate::commands::files::list_workshop_items(&dirs, app_id, names))
    })
    .await
    .ok()
    .flatten();
    if workshop.is_none() {
        return info;
    }
    Some(GameInfo { workshop, ..info.unwrap_or_default() })
}

/// How many of the Workshop ids the host sent a friend the friend lacks.
/// None unless both sides said (a friend on an older SyncCrate, or a host
/// without Workshop mods, gets no count rather than "missing everything").
fn workshop_missing(sent: Option<&[String]>, theirs: Option<&[crate::state::WorkshopItem]>) -> Option<usize> {
    let (sent, theirs) = (sent?, theirs?);
    if sent.is_empty() {
        return None;
    }
    let have: std::collections::HashSet<&str> = theirs.iter().map(|w| w.id.as_str()).collect();
    Some(sent.iter().filter(|id| !have.contains(id.as_str())).count())
}

/// A friend sends its game info again mid-session (Workshop mods subscribed
/// since joining); the host's message loop takes it like the first one.
pub(crate) async fn resend_game_info(state: &Arc<Mutex<AppState>>) -> Result<(), String> {
    let stream = {
        let st = state.lock().await;
        if st.session_type != crate::state::SessionType::Client {
            return Ok(());
        }
        let Some(conn) = st.connections.values().next() else { return Ok(()) };
        conn.stream.clone()
    };
    let Some(info) = game_info_to_send(state, false).await else { return Ok(()) };
    // Not while a sync has the connection: the host learns it next time.
    let Ok(mut s) = tokio::time::timeout(std::time::Duration::from_secs(2), stream.lock()).await else { return Ok(()) };
    protocol::send_message(&mut *s, &Message::GameInfoExchange { game_info: info }).await
}

static LISTENER_TOKEN: Mutex<Option<CancellationToken>> = Mutex::const_new(None);

async fn get_or_create_token() -> CancellationToken {
    let mut guard = LISTENER_TOKEN.lock().await;
    if let Some(ref token) = *guard {
        if !token.is_cancelled() {
            return token.clone();
        }
        // Clear stale cancelled token before creating a new one
        guard.take();
    }
    let token = CancellationToken::new();
    *guard = Some(token.clone());
    token
}

pub async fn reset_cancellation_token() {
    let mut guard = LISTENER_TOKEN.lock().await;
    if let Some(token) = guard.take() {
        token.cancel();
    }
}

/// Bind the TCP listener and return it. Call `run_listener` to start accepting.
/// Separated so the caller can detect port conflicts before spawning.
/// If the preferred port is taken (another app, or a previous SyncCrate that
/// hasn't released it yet) the next few ports are tried; the port actually
/// bound is returned so it can be advertised and shown to the user.
pub async fn bind_listener(port: u16) -> Result<(TcpListener, u16), String> {
    let mut first_err = None;
    for candidate in port..=port.saturating_add(10) {
        match TcpListener::bind(("0.0.0.0", candidate)).await {
            Ok(l) => {
                if candidate != port {
                    log::warn!("Port {} unavailable, hosting on {} instead", port, candidate);
                }
                return Ok((l, candidate));
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    Err(format!(
        "Failed to bind port {} (and the next 10): {}",
        port,
        first_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Accept loop for an already-bound listener.
pub async fn run_listener(
    listener: TcpListener,
    state: Arc<Mutex<AppState>>,
    app: Events,
) {
    let token = get_or_create_token().await;

    log::info!("Listening on {:?}", listener.local_addr());

    loop {
        tokio::select! {
            _ = token.cancelled() => {
                log::info!("TCP listener shutting down");
                break;
            }
            result = listener.accept() => {
                let (stream, peer_addr) = match result {
                    Ok(conn) => conn,
                    Err(e) => {
                        log::error!("Accept error: {}", e);
                        continue;
                    }
                };
                // Small request/response messages; don't let Nagle hold them.
                let _ = stream.set_nodelay(true);

                let state = state.clone();
                let app = app.clone();
                tokio::spawn(serve_incoming(PeerStream::tcp(stream), state, app, peer_addr.to_string()));
            }
        }
    }
}

/// Serve one incoming peer (LAN TCP or internet/iroh) until it disconnects.
/// Connections being served at once (handshaking or connected). `MAX_PEERS`
/// only counted peers that had finished the handshake, so thousands of
/// half-open connections could each hold a buffer before the PIN check.
static IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Connections whose host said goodbye (`Disconnect`) to a request rather
/// than to the message loop, by peer id. Not in AppState: they hold the
/// stream when they read it.
static HOST_LEFT: std::sync::Mutex<Option<std::collections::HashSet<String>>> = std::sync::Mutex::new(None);

pub(crate) fn note_host_left(peer_id: &str) {
    HOST_LEFT.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(peer_id.to_string());
}

fn take_host_left(peer_id: &str) -> bool {
    HOST_LEFT.lock().unwrap_or_else(|e| e.into_inner()).as_mut().is_some_and(|s| s.remove(peer_id))
}

/// Why a full host turns a friend away.
fn full_message(max: usize) -> String {
    format!("This host already has {max} friends connected. Try again when someone leaves.")
}

const MAX_IN_FLIGHT: usize = crate::room::MAX_PARTY_PEERS + 8;

pub(crate) struct HandshakeSlot;

impl HandshakeSlot {
    pub(crate) fn try_acquire() -> Option<HandshakeSlot> {
        use std::sync::atomic::Ordering;
        if IN_FLIGHT.fetch_add(1, Ordering::SeqCst) >= MAX_IN_FLIGHT {
            IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(HandshakeSlot)
    }
}

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Connections at once from one source (a LAN address, or one iroh node).
/// The global limit alone let one PC hold every spare slot with connections
/// that never sent a Hello, so nobody else could join.
const MAX_PER_SOURCE: usize = 3;
static PER_SOURCE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, usize>>> = std::sync::LazyLock::new(Default::default);

pub(crate) struct SourceSlot(String);

impl SourceSlot {
    pub(crate) fn try_acquire(key: String) -> Option<SourceSlot> {
        let mut map = PER_SOURCE.lock().unwrap_or_else(|e| e.into_inner());
        let n = map.entry(key.clone()).or_insert(0);
        if *n >= MAX_PER_SOURCE {
            return None;
        }
        *n += 1;
        Some(SourceSlot(key))
    }
}

impl Drop for SourceSlot {
    fn drop(&mut self) {
        let mut map = PER_SOURCE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = map.get_mut(&self.0) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(&self.0);
            }
        }
    }
}

/// The source part of a connection label: the IP of `ip:port` (IPv6 keeps
/// its brackets), or the whole `internet:<node>` label.
fn source_key(label: &str) -> String {
    if label.starts_with("internet:") {
        return label.to_string();
    }
    // Tests run every friend from 127.0.0.1: there, each connection is its
    // own source, or a room of more than three friends can't be tested.
    #[cfg(test)]
    if label.starts_with("127.") {
        return label.to_string();
    }
    label.rsplit_once(':').map_or(label, |(host, _)| host).to_string()
}

/// Removes a peer that `handle_client` added if the handler exits early (an
/// error mid-session or a panic): without it the peer stayed in
/// `connections` forever, and eight of them locked the host.
struct PeerCleanup {
    state: Arc<Mutex<AppState>>,
    app: Events,
    peer_id: String,
    name: String,
    armed: bool,
}

impl Drop for PeerCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (state, app, peer_id, name) = (self.state.clone(), self.app.clone(), self.peer_id.clone(), self.name.clone());
        tokio::spawn(async move {
            let mut st = state.lock().await;
            if st.offers_in.remove(&peer_id).is_some() {
                let _ = app.emit("offers-updated", serde_json::json!({}));
            }
            if st.connections.remove(&peer_id).is_some() {
                drop(st);
                let _ = app.emit(
                    "peer-disconnected",
                    serde_json::json!({"name": name, "peer_id": peer_id, "clean": false, "reason": "Connection error"}),
                );
            }
        });
    }
}

/// `name`, or `name (2)`, `name (3)`, ... if the host or a connected friend
/// already uses it (case-insensitive).
fn distinct_peer_name<'a>(name: &str, host: &'a str, peers: impl Iterator<Item = &'a str>) -> String {
    let taken: Vec<String> = std::iter::once(host).chain(peers).map(|n| n.trim().to_lowercase()).collect();
    if !taken.contains(&name.trim().to_lowercase()) {
        return name.to_string();
    }
    (2..).map(|i| format!("{name} ({i})")).find(|c| !taken.contains(&c.to_lowercase())).unwrap_or_else(|| name.to_string())
}

/// Strip control and bidi-override characters and cap the length of a
/// string a peer sent that we store or show.
fn clean_peer_text(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control() && !crate::chat::is_bidi_control(*c)).take(max).collect::<String>().trim().to_string()
}

pub async fn serve_incoming(
    stream: PeerStream,
    state: Arc<Mutex<AppState>>,
    app: Events,
    label: String,
) {
    let Some(_slot) = HandshakeSlot::try_acquire() else {
        log::warn!("Rejecting connection from {} — too many connections in progress", label);
        return;
    };
    let Some(source_slot) = SourceSlot::try_acquire(source_key(&label)) else {
        log::warn!("Rejecting connection from {} — too many connections from there", label);
        // Without a reason the friend only saw the connection close. Bounded:
        // a flood of these still holds a handshake slot while it's sent.
        let mut stream = stream;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let msg = Message::Error { message: "Too many connection attempts from your PC at once. Wait a minute and try again.".to_string() };
            let _ = protocol::send_message(&mut stream, &msg).await;
            stream.close_gracefully().await;
        })
        .await;
        return;
    };
    // Enforce connection limit
    {
        let app_state = state.lock().await;
        let max = crate::room::max_peers(MAX_PEERS);
        if app_state.connections.len() >= max {
            drop(app_state);
            log::warn!("Rejecting connection from {} — max peers ({}) reached", label, max);
            // Only closing it left the friend with "connection aborted".
            // Read their Hello first: closing a TCP socket with unread data
            // sends a reset, and Windows then drops our Error before the
            // friend reads it. Bounded like the other refusals above.
            let mut stream = stream;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                // With the Hello's size cap: this is before any PIN check.
                let _ = tokio::time::timeout(std::time::Duration::from_secs(1), protocol::recv_hello(&mut stream)).await;
                let _ = protocol::send_message(&mut stream, &Message::Error { message: full_message(max) }).await;
                stream.close_gracefully().await;
            })
            .await;
            return;
        }
    }
    if let Err(e) = handle_client(stream, state, app, label, source_slot).await {
        log::error!("Client handler error: {}", e);
    }
}

/// Whether the session this handshake started in is still the one hosting.
/// A join accepted before "stop hosting" could finish its handshake after it
/// (an iroh peer may stall accept + Hello for ~40 s); by then the PIN and
/// folder permissions were reset, so it got in with no PIN and every folder
/// shared while the host UI showed no session. `host_epoch` changes when a
/// session ends, so a stop-then-host-again is caught too.
fn still_hosting(app_state: &AppState, epoch: u64) -> bool {
    app_state.session_type == crate::state::SessionType::Host && app_state.host_epoch == epoch
}

async fn handle_client(
    stream: PeerStream,
    state: Arc<Mutex<AppState>>,
    app: Events,
    peer_label: String,
    source_slot: SourceSlot,
) -> Result<(), String> {
    let epoch = {
        let app_state = state.lock().await;
        if app_state.session_type != crate::state::SessionType::Host {
            return Err(format!("Not hosting; dropped connection from {}", peer_label));
        }
        app_state.host_epoch
    };
    let peer_ip = stream
        .peer_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| stream.kind().to_string());
    log::info!("Incoming {} connection from {}", stream.kind(), peer_label);
    let stream = Arc::new(Mutex::new(stream));

    // Wait for Hello (size- and time-limited: the peer isn't authenticated yet)
    let msg = {
        let mut s = stream.lock().await;
        protocol::recv_hello(&mut *s).await?
    };

    let use_compression;

    // Only an iroh peer's id is proven (QUIC handshake); over TCP it's a claim.
    let authenticated_node = stream.lock().await.remote_node_id().map(|id| crate::crews::node_id_hex(&id));
    let (peer_name, peer_version, peer_pin, peer_game, peer_node, peer_crews, peer_roots) = match msg {
        Message::Hello { name, version, pin, supports_compression, game_id, node_id, crews, features } => {
            // Sanitize: truncate and strip control characters
            let sanitized = clean_peer_text(&name, MAX_PEER_NAME_LEN);
            let peer_supports_compression = supports_compression;
            use_compression = peer_supports_compression;
            // A node id claimed over TCP is display data only (see crews docs).
            let node = authenticated_node.clone().or(node_id.filter(|n| crate::crews::is_valid_node_id(n)));
            let roots = features.iter().any(|f| f == crate::registry::EXTERNAL_FOLDERS_FEATURE);
            (sanitized, clean_peer_text(&version, 32), pin, game_id, node, crews, roots)
        }
        _ => return Err("Expected Hello message".to_string()),
    };

    if peer_name.is_empty() {
        return Err("Peer sent empty name".to_string());
    }

    // Validate PIN if the host has one set, with lockouts against guessing
    // (`network::pin_guard`). The source is the proven node id over iroh,
    // the IP over TCP.
    {
        let mut app_state = state.lock().await;
        if !still_hosting(&app_state, epoch) {
            return Err(format!("Hosting stopped during the handshake with {}", peer_label));
        }
        let source = authenticated_node.clone().unwrap_or_else(|| peer_ip.clone());
        if let Some(expected_pin) = app_state.session_pin.clone() {
            let now = std::time::Instant::now();
            let trusted = authenticated_node.as_deref().is_some_and(|n| app_state.crews.crews.iter().any(|c| crate::crews::is_active_member(c, n)));
            let verdict = match app_state.pin_guard.check(&source, trusted, now) {
                Err(wait) => Err(format!("Too many wrong PIN attempts. Try again in {} s.", wait.as_secs().max(1))),
                Ok(()) => match &peer_pin {
                    Some(provided) if crate::network::pin_guard::pin_matches(provided, &expected_pin) => {
                        app_state.pin_guard.record_success(&source);
                        Ok(())
                    }
                    _ => {
                        app_state.pin_guard.record_failure(&source, now);
                        Err("Invalid PIN".to_string())
                    }
                },
            };
            drop(app_state);
            if let Err(message) = verdict {
                let mut s = stream.lock().await;
                protocol::send_message(&mut *s, &Message::Error { message: message.clone() }).await?;
                s.close_gracefully().await;
                return Err(format!("Refused peer {}: {}", source, message));
            }
        }
    }

    // Refuse a client that has a different game selected: its sync plan would
    // compare our files against the wrong game's folder and download them there.
    {
        let host_game = state.lock().await.active_game.clone();
        if protocol::games_conflict(&host_game, peer_game.as_deref()) {
            let mut s = stream.lock().await;
            protocol::send_message(
                &mut *s,
                &Message::Error { message: protocol::wrong_game_error(&host_game) },
            )
            .await?;
            s.close_gracefully().await;
            return Err(format!(
                "Peer '{}' has {} selected, but this session shares {}",
                peer_name,
                peer_game.unwrap_or_default(),
                host_game
            ));
        }
    }

    // Send Welcome. Crew data only after the PIN and game checks above:
    // being in a crew never gets anyone past them. And only to a peer whose
    // identity iroh proved: over TCP anyone can claim any node id and any
    // crew id, which let a stranger read crew data or rename members.
    {
        let mut app_state = state.lock().await;
        let crews = match (&authenticated_node, peer_crews.is_empty()) {
            (Some(node), false) => crate::crews::host_handshake(&mut app_state, &peer_crews, Some((node.clone(), peer_name.clone()))),
            _ => Vec::new(),
        };
        if !crews.is_empty() {
            let _ = app.emit("crews-changed", serde_json::json!({}));
        }
        let our_name = app_state.session_name.clone();
        let our_game = app_state.active_game.clone();
        let our_node = app_state.local_node_id.clone();
        drop(app_state);
        let mut s = stream.lock().await;
        protocol::send_message(
            &mut *s,
            &Message::Welcome {
                name: our_name,
                version: env!("CARGO_PKG_VERSION").to_string(),
                supports_compression: true,
                game_id: Some(our_game),
                node_id: our_node,
                crews,
                features: vec![crate::chat::FEATURE.to_string(), crate::offers::FEATURE.to_string(), crate::handoff::FEATURE.to_string(), crate::registry::EXTERNAL_FOLDERS_FEATURE.to_string(), crate::sims_tray::FEATURE.to_string(), crate::room::FEATURE.to_string()],
            },
        )
        .await?;
    }
    // The per-source limit is for handshakes that never finish. Held for the
    // whole session, a friend whose old sessions were still timing out after
    // a network blip (up to ~165 s of keepalive) was turned away on the
    // fourth auto-reconnect. MAX_PEERS limits sessions from here on.
    drop(source_slot);

    // A friend named like the host (or another friend) looked exactly like
    // them in chat and the peer list; give them a distinct name.
    let peer_name = {
        let st = state.lock().await;
        distinct_peer_name(&peer_name, &st.session_name, st.connections.values().map(|c| c.info.name.as_str()))
    };

    // Add peer to state
    let peer_id = uuid::Uuid::new_v4().to_string();
    {
        let mut app_state = state.lock().await;
        if !still_hosting(&app_state, epoch) {
            return Err(format!("Hosting stopped during the handshake with {}", peer_label));
        }
        // Checked before the handshake too, but concurrent joins all passed
        // that check and could overshoot the limit.
        let max = crate::room::max_peers(MAX_PEERS);
        if app_state.connections.len() >= max {
            drop(app_state);
            // It already got a Welcome; without a reason it only saw the
            // connection close.
            let mut s = stream.lock().await;
            let _ = protocol::send_message(&mut *s, &Message::Error { message: full_message(max) }).await;
            s.close_gracefully().await;
            return Err(format!("Rejecting {}: max peers ({}) reached", peer_label, max));
        }
        let peer = crate::state::PeerInfo {
            id: peer_id.clone(),
            name: peer_name.clone(),
            ip: peer_ip.clone(),
            port: 0,
            mod_count: 0,
            version: peer_version.clone(),
            pin_required: false,
            game_info: None,
            game_id: peer_game.clone(),
            addresses: Vec::new(),
            node_id: peer_node.clone(),
            last_sync: None,
            workshop_missing: None,
        };
        app_state.connections.insert(
            peer_id.clone(),
            crate::state::PeerConnection {
                info: peer,
                stream: stream.clone(),
                remote_manifest: None,
                remote_links: Vec::new(),
                sync_plan: None,
                is_syncing: false,
                workshop_sent: None,
            },
        );
        let now = crate::utils::timestamp_now();
        if app_state.chat.post(&peer_name, &format!("{} joined", crate::chat::clean_name(&peer_name)), true, now).is_some() {
            let _ = app.emit("chat-updated", serde_json::json!({}));
        }
    }
    let mut cleanup = PeerCleanup { state: state.clone(), app: app.clone(), peer_id: peer_id.clone(), name: peer_name.clone(), armed: true };

    let _ = app.emit(
        "peer-connected",
        serde_json::json!({"name": &peer_name, "peer_id": &peer_id}),
    );

    // Send our game info to the peer. Copied out first: sending while
    // holding AppState froze the whole app for up to 30 s when a peer
    // stopped reading.
    // The host's names show in each friend's list; the friend's own are never shown.
    let info = game_info_to_send(&state, true).await;
    if let Some(sent) = info.as_ref().and_then(|i| i.workshop.as_ref()) {
        let ids = sent.iter().map(|w| w.id.clone()).collect();
        if let Some(conn) = state.lock().await.connections.get_mut(&peer_id) {
            conn.workshop_sent = Some(ids);
        }
    }
    {
        if let Some(info) = info {
            let mut s = stream.lock().await;
            if let Err(e) = protocol::send_message(
                &mut *s,
                &Message::GameInfoExchange {
                    game_info: info,
                },
            )
            .await
            {
                log::warn!("Failed to send game info to peer '{}': {}", peer_name, e);
            }
        }
    }

    // Handle messages in a loop (5-minute idle timeout; TCP keepalive detects dead connections).
    // Poll in short slices and release the stream lock between them: holding it for
    // the whole idle wait blocked `disconnect`/`disconnect_peer` (which need the lock
    // to send `Disconnect`) until the client's next ping arrived.
    const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
    let mut clean_disconnect = false;
    let mut removed_externally = false;
    let mut disconnect_reason = String::new();
    let mut peer_files_sent: u64 = 0;
    let mut chat_limiter = crate::chat::RateLimiter::default();
    loop {
        let idle_since = std::time::Instant::now();
        let msg = loop {
            {
                let app_state = state.lock().await;
                if !app_state.connections.contains_key(&peer_id) {
                    removed_externally = true;
                    break None;
                }
            }
            let polled = {
                let mut s = stream.lock().await;
                protocol::try_recv_message(&mut *s, std::time::Duration::from_millis(250)).await
            };
            match polled {
                Ok(Some(m)) => break Some(m),
                Ok(None) => {
                    if idle_since.elapsed() >= IDLE_TIMEOUT {
                        log::warn!("Idle timeout for peer '{}' ({})", peer_name, peer_id);
                        disconnect_reason = "Idle timeout (5 min)".to_string();
                        break None;
                    }
                    // Give other lock holders (disconnect, etc.) a chance.
                    tokio::task::yield_now().await;
                }
                Err(e) => {
                    log::warn!("Connection lost for peer '{}' ({}): {}", peer_name, peer_id, e);
                    disconnect_reason = e;
                    break None;
                }
            }
        };
        let Some(msg) = msg else { break };

        match msg {
            Message::ManifestRequest => {
                // Rescan (hashed) when the manifest is empty, has quick-scan
                // empty hashes, or is old. Serving an empty/stale manifest made
                // clients report "in sync" or fail with "File not available".
                let needs_rehash = {
                    let app_state = state.lock().await;
                    host_manifest_needs_rescan(&app_state.local_manifest, crate::utils::timestamp_now())
                };

                // Re-scan with full hashes if needed so the peer gets accurate data
                if needs_rehash {
                    log::info!("Re-scanning with hashes before sending manifest to peer '{}'", peer_name);
                    if let Err(e) = crate::commands::files::scan_files_inner(&state, None, true).await {
                        log::warn!("Failed to re-scan with hashes: {}", e);
                    }
                }

                // Only the copy happens under the AppState lock; reading the
                // links (maybe from disk) and matching them run after it.
                let (game, mut filtered) = {
                    let app_state = state.lock().await;
                    let mut filtered = app_state.local_manifest.clone();
                    filtered.files.retain(|path, info| app_state.is_file_info_allowed(info) && (peer_roots || !crate::registry::is_external_path(path)));
                    (app_state.active_game.clone(), filtered)
                };
                let reply = match crate::source_links::index(&game) {
                    Ok(index) => {
                        let links = index.split(&mut filtered);
                        Message::ManifestResponse { manifest: filtered, links }
                    }
                    // Fail closed: without the list we can't tell which
                    // files the creator asked us not to copy.
                    Err(e) => {
                        log::warn!("Couldn't read the shared links: {e}");
                        Message::Error { message: LINKS_UNREADABLE.to_string() }
                    }
                };
                let mut s = stream.lock().await;
                protocol::send_message(&mut *s, &reply).await?;
            }
            Message::ManifestResponse { manifest, .. } => {
                let mod_count = manifest.files.len();
                let mut app_state = state.lock().await;
                if let Some(conn) = app_state.connections.get_mut(&peer_id) {
                    conn.info.mod_count = mod_count;
                    conn.remote_manifest = Some(manifest);
                }
                drop(app_state);
                // Notify frontend so peer info updates
                let _ = app.emit(
                    "peer-game-info",
                    serde_json::json!({"peer_id": &peer_id}),
                );
            }
            Message::FileRequest { path } => {
                // Decide under the AppState lock, reply after releasing it: a
                // peer that stops reading could otherwise block the send (and
                // the whole app) for 30 s.
                let base = {
                    let app_state = state.lock().await;

                    // A file shared as a link never leaves this PC, even for a
                    // client that asks for it by name (an older one, or one
                    // that never looked at the manifest). Checked before the
                    // handoff grant too, so no other path can serve it.
                    let linked = match crate::source_links::index(&app_state.active_game) {
                        Ok(index) => index.get(&path).map(|_| crate::source_links::REFUSAL.to_string()),
                        Err(_) => Some(LINKS_UNREADABLE.to_string()),
                    };

                    // Validate that the requested file is in an allowed folder
                    // A take (`handoff_net`) lists its save from disk: files a scan
                    // hasn't seen yet, and saves the host doesn't share in a
                    // normal sync, still download for that friend.
                    let allowed = app_state.local_manifest.files.get(&path)
                        .map(|info| app_state.is_file_info_allowed(info))
                        .unwrap_or(false)
                        || app_state.handoff_grants.get(&peer_id).is_some_and(|g| g.contains(&path));
                    if let Some(refusal) = linked {
                        Err(refusal)
                    } else if !allowed {
                        Err("File not available".to_string())
                    } else {
                        app_state.active_game_path()
                    }
                };
                let base = match base {
                    Ok(p) => p,
                    Err(message) => {
                        let mut s = stream.lock().await;
                        protocol::send_message(&mut *s, &Message::Error { message }).await?;
                        continue;
                    }
                };

                // Validate path stays within base directory
                let full_path = match crate::utils::safe_join(&base, &path) {
                    Ok(p) => p,
                    Err(e) => {
                        log::warn!("Path traversal blocked in FileRequest: {}", e);
                        let mut s = stream.lock().await;
                        protocol::send_message(
                            &mut *s,
                            &Message::Error {
                                message: "Invalid file path".to_string(),
                            },
                        )
                        .await?;
                        continue;
                    }
                };

                match tokio::fs::File::open(&full_path).await {
                    Ok(mut file) => {
                        // Get file size + mtime for the header / cache check
                        let metadata = match file.metadata().await {
                            Ok(m) => m,
                            Err(e) => {
                                let mut s = stream.lock().await;
                                protocol::send_message(&mut *s, &Message::Error { message: format!("The host couldn't read {}: {}", path, e) }).await?;
                                continue;
                            }
                        };
                        let file_size = metadata.len();
                        let file_mtime = metadata
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(0);

                        // Determine if compression should be used for this file
                        let compress_this_file = use_compression
                            && file_size >= MIN_COMPRESS_SIZE
                            && !should_skip_compression(&path);

                        let chunk_size = 65536;
                        let mut buf = vec![0u8; chunk_size];
                        let mut offset = 0u64;
                        // Bytes sent since the room last heard (`room_net::note_sending`).
                        let mut unnoted = 0u64;

                        // Reuse the hash computed during scanning when the file is
                        // unchanged (same size + mtime). Re-hashing the whole file on
                        // every request meant a second full read; for large files that
                        // could exceed the requester's read timeout and abort the sync.
                        let cached_hash = {
                            let app_state = state.lock().await;
                            app_state.local_manifest.files.get(&path).and_then(|info| {
                                if info.size == file_size
                                    && info.modified == file_mtime
                                    && !info.hash.is_empty()
                                {
                                    Some(info.hash.clone())
                                } else {
                                    None
                                }
                            })
                        };

                        let hash = match cached_hash {
                            Some(h) => h,
                            None => {
                                // Cache miss/stale: compute by streaming once, then rewind.
                                use tokio::io::AsyncSeekExt;
                                let hashed: Result<String, std::io::Error> = async {
                                    let mut hasher = Sha256::new();
                                    loop {
                                        let n = file.read(&mut buf).await?;
                                        if n == 0 { break; }
                                        hasher.update(&buf[..n]);
                                    }
                                    file.seek(std::io::SeekFrom::Start(0)).await?;
                                    Ok(hex::encode(hasher.finalize()))
                                }
                                .await;
                                match hashed {
                                    Ok(h) => h,
                                    // A file the running game has locked: fail this
                                    // file, not the friend's whole session.
                                    Err(e) => {
                                        let mut s = stream.lock().await;
                                        protocol::send_message(&mut *s, &Message::Error { message: format!("The host couldn't read {}: {}", path, e) }).await?;
                                        continue;
                                    }
                                }
                            }
                        };

                        // Send header with known size and hash
                        let mut s = stream.lock().await;
                        protocol::send_message(
                            &mut *s,
                            &Message::FileHeader {
                                path: path.clone(),
                                size: file_size,
                                hash,
                            },
                        )
                        .await?;

                        // Emit initial progress for this file
                        let _ = app.emit(
                            "peer-download-progress",
                            serde_json::json!({
                                "peer_id": &peer_id,
                                "peer_name": &peer_name,
                                "file": &path,
                                "file_bytes_sent": 0u64,
                                "file_bytes_total": file_size,
                                "files_sent": peer_files_sent,
                            }),
                        );

                        // Send file content (file is positioned at the start: either
                        // freshly opened with a cached hash, or rewound after hashing).
                        // Progress at most ~10 times a second: one event per
                        // 64 KB chunk was thousands a second at LAN speed.
                        let mut last_progress = tokio::time::Instant::now();
                        let mut read_failed = false;
                        let mut chunks = 0u32;

                        loop {
                            // Kicked, or hosting stopped: stop sending this file
                            // (a throttled 2 GB file kept uploading for minutes).
                            chunks = chunks.wrapping_add(1);
                            if chunks % 64 == 0 && !state.lock().await.connections.contains_key(&peer_id) {
                                let _ = protocol::send_message(&mut *s, &Message::Error { message: "The host stopped sharing.".to_string() }).await;
                                read_failed = true;
                                break;
                            }
                            let n = match file.read(&mut buf).await {
                                Ok(n) => n,
                                Err(e) => {
                                    // The client ends this file on Error (stream in sync).
                                    protocol::send_message(&mut *s, &Message::Error { message: format!("The host couldn't read {}: {}", path, e) }).await?;
                                    read_failed = true;
                                    break;
                                }
                            };
                            if n == 0 { break; }

                            let (send_data, is_compressed) = if compress_this_file {
                                match compress_chunk(&buf[..n]) {
                                    Ok(compressed) if compressed.len() < n => (BASE64.encode(&compressed), true),
                                    _ => (BASE64.encode(&buf[..n]), false),
                                }
                            } else {
                                (BASE64.encode(&buf[..n]), false)
                            };

                            // The speed limit is one budget shared by every friend
                            // (`network::limiter`). The stream lock stays held on
                            // purpose for the whole file, so chunks never interleave.
                            crate::network::limiter::before_send(n as u64).await;
                            protocol::send_message(
                                &mut *s,
                                &Message::FileChunk {
                                    data: send_data,
                                    offset,
                                    compressed: is_compressed,
                                },
                            )
                            .await?;
                            offset += n as u64;
                            unnoted += n as u64;

                            // Emit chunk progress to frontend
                            if last_progress.elapsed() < std::time::Duration::from_millis(100) {
                                continue;
                            }
                            last_progress = tokio::time::Instant::now();
                            crate::network::room_net::note_sending(&app, &peer_id, offset, std::mem::take(&mut unnoted));
                            let _ = app.emit(
                                "peer-download-progress",
                                serde_json::json!({
                                    "peer_id": &peer_id,
                                    "peer_name": &peer_name,
                                    "file": &path,
                                    "file_bytes_sent": offset,
                                    "file_bytes_total": file_size,
                                    "files_sent": peer_files_sent,
                                }),
                            );
                        }

                        if read_failed {
                            continue;
                        }
                        peer_files_sent += 1;
                        // Its bytes are in the friend's next report now.
                        crate::network::room_net::note_sending(&app, &peer_id, 0, unnoted);
                        protocol::send_message(&mut *s, &Message::FileComplete { path }).await?;

                        // Emit completion for this file
                        let null_file: Option<&str> = None;
                        let _ = app.emit(
                            "peer-download-progress",
                            serde_json::json!({
                                "peer_id": &peer_id,
                                "peer_name": &peer_name,
                                "file": null_file,
                                "file_bytes_sent": 0u64,
                                "file_bytes_total": 0u64,
                                "files_sent": peer_files_sent,
                            }),
                        );
                    }
                    Err(e) => {
                        log::error!("File read error: {}", e);
                        // Named on both sides: the friend only saw "File not
                        // available", and the host nothing at all.
                        let why = crate::utils::plain_io_error(&e.to_string());
                        let _ = app.emit("host-send-error", serde_json::json!({ "peer_id": &peer_id, "path": &path, "error": &why }));
                        let mut s = stream.lock().await;
                        protocol::send_message(
                            &mut *s,
                            &Message::Error {
                                message: format!("The host couldn't read {path}: {why}"),
                            },
                        )
                        .await?;
                    }
                }
            }
            Message::GameInfoExchange { game_info } => {
                let sanitized = sanitize_game_info(game_info);
                let mut app_state = state.lock().await;
                if let Some(conn) = app_state.connections.get_mut(&peer_id) {
                    conn.info.workshop_missing = workshop_missing(conn.workshop_sent.as_deref(), sanitized.workshop.as_deref());
                    conn.info.game_info = Some(sanitized.clone());
                }
                let _ = app.emit(
                    "peer-game-info",
                    serde_json::json!({"peer_id": &peer_id, "game_info": &sanitized}),
                );
            }
            Message::Ping => {
                // Keepalive — no-op, resets the idle timeout
            }
            Message::RoomSync { progress, seed } => {
                let reply = crate::network::room_net::host_sync(&state, &app, &peer_id, progress, seed).await;
                let mut s = stream.lock().await;
                protocol::send_message(&mut *s, &reply).await?;
            }
            Message::CcIndexRequest => {
                let (files, pending) = crate::commands::tray_gallery::host_cc_index(&state).await;
                let mut s = stream.lock().await;
                protocol::send_message(&mut *s, &Message::CcIndexResponse { files, pending }).await?;
            }
            Message::OfferSync { files } => {
                let reply = host_offer_sync(&state, &app, &peer_id, &peer_name, files).await;
                let mut s = stream.lock().await;
                protocol::send_message(&mut *s, &reply).await?;
            }
            Message::FileHeader { path, size, hash } => {
                let handoff = crate::network::handoff_net::expects_upload(&state, &peer_id, &path, size, &hash).await;
                let mut s = stream.lock().await;
                let reply = if handoff {
                    crate::network::handoff_net::host_receive(&state, &mut s, &peer_id, path, size, hash).await
                } else {
                    host_receive_offered(&state, &app, &mut s, &peer_id, path, size, hash).await?
                };
                protocol::send_message(&mut *s, &reply).await?;
            }
            Message::HandoffSync { id, saves, request } => {
                // The proven id only: a LAN peer's claimed one could be anyone's.
                let proven = stream.lock().await.remote_node_id().map(|id| crate::crews::node_id_hex(&id));
                let reply = crate::network::handoff_net::host_sync(&state, &app, &peer_id, proven, id, saves, request).await;
                let mut s = stream.lock().await;
                protocol::send_message(&mut *s, &reply).await?;
            }
            Message::ChatSync { since, outgoing, synced_files, sync_failed } => {
                let (reply, changed, accepted) = {
                    let mut app_state = state.lock().await;
                    let now = crate::utils::timestamp_now();
                    if let Some(files) = synced_files {
                        let report = crate::state::PeerSyncReport { files, failed: sync_failed.unwrap_or(0), at: now };
                        if let Some(conn) = app_state.connections.get_mut(&peer_id) {
                            conn.info.last_sync = Some(report.clone());
                        }
                        let _ = app.emit("peer-synced", serde_json::json!({ "peer_id": &peer_id, "name": &peer_name, "files": report.files, "failed": report.failed }));
                    }
                    crate::chat::host_sync(&mut app_state.chat, &mut chat_limiter, &peer_name, since, outgoing, synced_files, now)
                };
                if changed {
                    let _ = app.emit("chat-updated", serde_json::json!({}));
                }
                let mut s = stream.lock().await;
                protocol::send_message(&mut *s, &Message::ChatBatch { messages: reply, accepted: Some(accepted) }).await?;
            }
            Message::Disconnect => {
                clean_disconnect = true;
                break;
            }
            other => {
                log::warn!("Unexpected message from peer: {:?}", other);
            }
        }
    }

    {
        let mut app_state = state.lock().await;
        let now = crate::utils::timestamp_now();
        if app_state.session_type == crate::state::SessionType::Host
            && app_state.chat.post(&peer_name, &format!("{} left", crate::chat::clean_name(&peer_name)), true, now).is_some()
        {
            let _ = app.emit("chat-updated", serde_json::json!({}));
        }
    }

    // The normal exit does its own cleanup (and emits the event) below.
    cleanup.armed = false;
    // Kicked or hosting stopped, even if the stream errored first (closed
    // under us): that made the host report an unclean drop, and a host that
    // just stopped then "reconnected" to its own old code.
    if !removed_externally && !state.lock().await.connections.contains_key(&peer_id) {
        removed_externally = true;
    }

    // disconnect / disconnect_peer already removed the peer and emitted the
    // event. Its offer is ours to drop: left behind, a kicked friend's offer
    // stayed listed and could still be "accepted".
    if removed_externally {
        let mut st = state.lock().await;
        crate::network::handoff_net::drop_pending(&mut st, &peer_id);
        if st.offers_in.remove(&peer_id).is_some() {
            let _ = app.emit("offers-updated", serde_json::json!({}));
        }
        drop(st);
        // Kick skips its Disconnect while the stream is busy with a file;
        // without one the friend saw an unclean drop and auto-reconnected.
        if let Ok(mut s) = tokio::time::timeout(std::time::Duration::from_secs(2), stream.lock()).await {
            let _ = protocol::send_message(&mut *s, &Message::Disconnect).await;
            s.close_gracefully().await;
        }
        return Ok(());
    }

    // Emit disconnect event (whether clean or unexpected)
    let _ = app.emit(
        "peer-disconnected",
        serde_json::json!({
            "name": &peer_name,
            "peer_id": &peer_id,
            "clean": clean_disconnect,
            "reason": if clean_disconnect { "User disconnected".to_string() } else if disconnect_reason.is_empty() { "Unknown".to_string() } else { disconnect_reason },
        }),
    );

    // Clean up connection from state
    {
        let mut app_state = state.lock().await;
        app_state.connections.remove(&peer_id);
        crate::network::handoff_net::drop_pending(&mut app_state, &peer_id);
        if app_state.offers_in.remove(&peer_id).is_some() {
            let _ = app.emit("offers-updated", serde_json::json!({}));
        }
    }

    Ok(())
}

/// Why a single TCP connect attempt failed — used to pick the most helpful message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ConnectFailure {
    // Ordered from least to most informative; the "best" failure wins the report.
    Timeout,
    Unreachable,
    Other,
    Refused,
}

fn classify_connect_error(e: &std::io::Error) -> ConnectFailure {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::ConnectionRefused => ConnectFailure::Refused,
        ErrorKind::TimedOut => ConnectFailure::Timeout,
        _ => {
            // HostUnreachable / NetworkUnreachable are unstable ErrorKinds on
            // older toolchains; match on the OS codes instead
            // (Windows WSAENETUNREACH 10051, WSAEHOSTUNREACH 10065; Unix 101/113).
            match e.raw_os_error() {
                Some(10051) | Some(10065) | Some(101) | Some(113) => ConnectFailure::Unreachable,
                Some(10060) | Some(110) => ConnectFailure::Timeout,
                _ => ConnectFailure::Other,
            }
        }
    }
}

fn connect_failure_message(kind: ConnectFailure, tried: &[String], port: u16, detail: &str) -> String {
    let addrs = tried.join(", ");
    match kind {
        ConnectFailure::Refused => format!(
            "The host at {} refused the connection on port {}. It's reachable, but SyncCrate isn't hosting on that port. Check the host is still hosting and the port matches.",
            addrs, port
        ),
        ConnectFailure::Timeout => format!(
            "No response from {} on port {}. This is almost always Windows Firewall on the host blocking SyncCrate. On the host PC, click \"Fix Windows Firewall\" (shown on the hosting screen and in Network Check), then try again.",
            addrs, port
        ),
        ConnectFailure::Unreachable => format!(
            "{} is unreachable from this PC. Make sure both PCs are on the same network (or the same VPN such as Tailscale/ZeroTier).",
            addrs
        ),
        ConnectFailure::Other => format!("Could not connect to {}:{}. {}", addrs, port, detail),
    }
}

/// Connect to the first reachable address. Attempts are staggered (a light
/// "happy eyeballs"): the best-ranked address gets a head start, then the
/// others are tried in parallel so one dead virtual-adapter address can't
/// eat the whole timeout.
async fn connect_any(addresses: &[String], port: u16) -> Result<TcpStream, String> {
    let mut targets: Vec<std::net::SocketAddr> = Vec::new();
    for a in addresses {
        if let Ok(ip) = a.trim().trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>() {
            let sa = std::net::SocketAddr::new(ip, port);
            if !targets.contains(&sa) {
                targets.push(sa);
            }
        }
    }
    if targets.is_empty() {
        return Err("No valid address for this host".to_string());
    }

    let mut set = tokio::task::JoinSet::new();
    for (i, target) in targets.iter().copied().enumerate() {
        set.spawn(async move {
            if i > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(400 * i as u64)).await;
            }
            match tokio::time::timeout(std::time::Duration::from_secs(8), TcpStream::connect(target)).await {
                Ok(Ok(s)) => {
                    let _ = s.set_nodelay(true);
                    Ok(s)
                }
                Ok(Err(e)) => Err((classify_connect_error(&e), e.to_string())),
                Err(_) => Err((ConnectFailure::Timeout, "timed out".to_string())),
            }
        });
    }

    let mut best: Option<(ConnectFailure, String)> = None;
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(stream)) => {
                set.abort_all();
                return Ok(stream);
            }
            Ok(Err((kind, detail))) => {
                if best.as_ref().map_or(true, |(k, _)| kind > *k) {
                    best = Some((kind, detail));
                }
            }
            Err(_) => {}
        }
    }

    let tried: Vec<String> = targets.iter().map(|t| t.ip().to_string()).collect();
    let (kind, detail) = best.unwrap_or((ConnectFailure::Other, "unknown error".to_string()));
    Err(connect_failure_message(kind, &tried, port, &detail))
}

/// Connect over the LAN and/or the internet. With both available they race:
/// LAN gets a short head start (it's faster when it works), and whichever
/// connects first wins. If both fail, both reasons are reported.
async fn connect_best(
    addresses: &[String],
    port: u16,
    internet_id: Option<iroh::EndpointId>,
    state: &Arc<Mutex<AppState>>,
    app: &Events,
) -> Result<PeerStream, String> {
    let Some(remote) = internet_id else {
        return connect_any(addresses, port).await.map(PeerStream::tcp);
    };
    if addresses.is_empty() {
        return crate::network::iroh_net::connect(state, app, remote).await;
    }

    let lan = async { connect_any(addresses, port).await.map(PeerStream::tcp) };
    let internet = async {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        crate::network::iroh_net::connect(state, app, remote).await
    };
    tokio::pin!(lan);
    tokio::pin!(internet);

    tokio::select! {
        r = &mut lan => match r {
            Ok(s) => Ok(s),
            Err(lan_err) => internet.await.map_err(|net_err| format!("{}\n\nInternet: {}", lan_err, net_err)),
        },
        r = &mut internet => match r {
            Ok(s) => Ok(s),
            Err(net_err) => lan.await.map_err(|lan_err| format!("{}\n\nInternet: {}", lan_err, net_err)),
        },
    }
}

pub async fn connect_to_host(
    addresses: &[String],
    port: u16,
    internet_id: Option<iroh::EndpointId>,
    peer_id: &str,
    state: Arc<Mutex<AppState>>,
    app: Events,
    pin: Option<String>,
) -> Result<(), String> {
    let stream = connect_best(addresses, port, internet_id, &state, &app).await?;
    run_client_session(stream, addresses, port, peer_id, state, app, pin).await
}

/// Everything after the transport connects: the handshake, manifest exchange
/// and message loop. Transport-neutral (`PeerStream` covers TCP and iroh), so
/// tests can drive it directly with a hand-built `PeerStream` — e.g. a raw
/// iroh connection with relays disabled — without going through
/// `connect_best`/`iroh_net`'s app-wide singleton endpoint. `addresses`/`port`
/// are only recorded on the stored `PeerInfo` (for reconnects); pass `&[]`/`0`
/// for a stream that didn't come from an address (e.g. a test iroh dial).
pub(crate) async fn run_client_session(
    stream: PeerStream,
    addresses: &[String],
    port: u16,
    peer_id: &str,
    state: Arc<Mutex<AppState>>,
    app: Events,
    pin: Option<String>,
) -> Result<(), String> {
    let ip = stream
        .peer_ip()
        .map(|a| a.to_string())
        .unwrap_or_else(|| stream.kind().to_string());
    let ip = ip.as_str();

    // Dialled over iroh, the host's id is proven by the connection itself.
    let dialled_node = stream.remote_node_id().map(|id| crate::crews::node_id_hex(&id));
    let stream = Arc::new(Mutex::new(stream));

    // Send Hello with our display name (not the session/peer name)
    {
        let app_state = state.lock().await;
        let our_name = app_state.local_display_name.clone();
        let our_game = app_state.active_game.clone();
        let our_node = app_state.local_node_id.clone();
        // Crew ids only to a host iroh proved is a member of that crew: sent
        // to any host, they leaked to spoofed LAN hosts and random join codes.
        let crews = dialled_node.as_deref().map(|h| crate::crews::hellos_for_host(&app_state, h)).unwrap_or_default();
        drop(app_state);
        let mut s = stream.lock().await;
        protocol::send_message(
            &mut *s,
            &Message::Hello {
                name: our_name,
                version: env!("CARGO_PKG_VERSION").to_string(),
                pin: pin.clone(),
                supports_compression: true,
                game_id: Some(our_game),
                node_id: our_node,
                crews,
                features: vec![crate::chat::FEATURE.to_string(), crate::offers::FEATURE.to_string(), crate::handoff::FEATURE.to_string(), crate::registry::EXTERNAL_FOLDERS_FEATURE.to_string(), crate::sims_tray::FEATURE.to_string(), crate::room::FEATURE.to_string()],
            },
        )
        .await?;
    }

    // Wait for Welcome (or Error if PIN was rejected)
    let (host_name, host_version, _host_supports_compression, host_game, host_node, host_chat) = {
        let mut s = stream.lock().await;
        let msg = protocol::recv_message(&mut *s).await?;
        match msg {
            Message::Welcome { name, version, supports_compression, game_id, node_id, crews, features } => {
                // Check on our side too, in case the host skipped it.
                let ours = state.lock().await.active_game.clone();
                if protocol::games_conflict(&ours, game_id.as_deref()) {
                    let _ = protocol::send_message(&mut *s, &Message::Disconnect).await;
                    return Err(protocol::wrong_game_error(game_id.as_deref().unwrap_or_default()));
                }
                let host_node = dialled_node.clone().or(node_id.filter(|n| crate::crews::is_valid_node_id(n)));
                let name = clean_peer_text(&name, MAX_PEER_NAME_LEN);
                // Crew data only from a host iroh proved, and only for crews
                // it's a member of (checked in client_handshake).
                if let (Some(proven), false) = (&dialled_node, crews.is_empty()) {
                    let host = crate::crews::CrewHost {
                        node_id: proven.clone(),
                        name: crate::crews::clean_name(&name).unwrap_or_else(|| "Host".into()),
                        addresses: addresses.to_vec(),
                        port,
                        game_id: ours.clone(),
                        at: crate::utils::timestamp_now(),
                    };
                    let mut app_state = state.lock().await;
                    if crate::crews::client_handshake(&mut app_state, crews, host) {
                        let _ = app.emit("crews-changed", serde_json::json!({}));
                    }
                }
                (name, clean_peer_text(&version, 32), supports_compression, game_id, host_node, (crate::chat::supports(&features), crate::offers::supports(&features), crate::handoff::supports(&features), features.iter().any(|f| f == crate::sims_tray::FEATURE), features.iter().any(|f| f == crate::room::FEATURE)))
            }
            // Shown to the user: a host must not be able to paste a novel into the UI.
            Message::Error { message } => return Err(clean_peer_text(&message, 300)),
            _ => return Err("Expected Welcome message".to_string()),
        }
    };

    // Send our game info to the host
    if let Some(info) = game_info_to_send(&state, false).await {
        let mut s = stream.lock().await;
        protocol::send_message(&mut *s, &Message::GameInfoExchange { game_info: info }).await?;
    }

    // Request manifest — the host may have sent GameInfoExchange first,
    // so we need to drain it before we get our ManifestResponse.
    let (remote_manifest, remote_links, host_game_info) = {
        let mut s = stream.lock().await;
        protocol::send_message(&mut *s, &Message::ManifestRequest).await?;

        let mut host_gi: Option<GameInfo> = None;
        loop {
            // The host may hash a large content folder before replying, which can
            // take well over the default per-message timeout. Wait generously here
            // so a slow first scan doesn't drop the connection mid-handshake.
            let msg = match protocol::try_recv_message(&mut *s, std::time::Duration::from_secs(300)).await? {
                Some(m) => m,
                None => return Err(
                    "Timed out waiting for host manifest. The host may be scanning a very large folder. Try again in a moment.".to_string()
                ),
            };
            match msg {
                Message::ManifestResponse { manifest, links } => break (manifest, links, host_gi),
                Message::GameInfoExchange { game_info } => {
                    host_gi = Some(sanitize_game_info(game_info));
                }
                Message::Error { message } => return Err(clean_peer_text(&message, 300)),
                _ => return Err("Unexpected message while waiting for manifest".to_string()),
            }
        }
    };

    // Send our manifest to the host so it knows our mod count
    // Re-scan with hashes if the local manifest only has empty hashes (from quick scan)
    {
        let needs_rehash = {
            let app_state = state.lock().await;
            app_state.local_manifest.files.values().any(|f| f.hash.is_empty())
        };
        if needs_rehash {
            log::info!("Re-scanning with hashes before sending manifest to host");
            let _ = crate::commands::files::scan_files_inner(&state, None, true).await;
        }

        let app_state = state.lock().await;
        let manifest = app_state.local_manifest.clone();
        drop(app_state);
        let mut s = stream.lock().await;
        let _ = protocol::send_message(
            &mut *s,
            &Message::ManifestResponse { manifest, links: Vec::new() },
        )
        .await;
    }

    // Store persistent connection BEFORE emitting event so frontend sees peers
    let host_name_for_loop = host_name.clone();
    {
        let mut app_state = state.lock().await;
        if !crate::commands::session::client_attempt_is_active(&app_state, peer_id) {
            return Err("Connection attempt was cancelled or replaced".to_string());
        }

        let info = crate::state::PeerInfo {
            id: peer_id.to_string(),
            name: host_name,
            ip: ip.to_string(),
            port,
            mod_count: remote_manifest.files.len(),
            version: host_version,
            pin_required: false,
            game_info: host_game_info,
            game_id: host_game,
            addresses: addresses.to_vec(),
            node_id: host_node,
            last_sync: None,
            workshop_missing: None,
        };
        app_state.connections.insert(
            peer_id.to_string(),
            crate::state::PeerConnection {
                info,
                stream: stream.clone(),
                remote_manifest: Some(remote_manifest),
                remote_links,
                sync_plan: None,
                is_syncing: false,
                workshop_sent: None,
            },
        );
        app_state.pending_client_peer_id = None;
        app_state.chat.clear();
        app_state.chat.available = host_chat.0;
        app_state.offers_available = host_chat.1;
        app_state.handoff_available = host_chat.2;
        app_state.tray_cc_available = host_chat.3;
        app_state.room_available = host_chat.4;
        app_state.room_view = Default::default();
        // A new host must not see the last session's "done".
        app_state.room_local = Default::default();
        app_state.seedable.clear();
        app_state.seed_cache = None;
        take_host_left(peer_id);
        app_state.seed_gen += 1;
        app_state.host_cc_index = None;
        app_state.host_cc_error = None;
        app_state.host_proven = dialled_node.is_some();
        app_state.offer_out = None;
    }

    // Emit peer-connected AFTER connection is stored so getSessionStatus() returns peers
    let _ = app.emit(
        "peer-connected",
        serde_json::json!({"name": &host_name_for_loop, "peer_id": peer_id}),
    );

    // Client message loop — keeps connection alive, handles host messages,
    // detects disconnects. Runs until the connection drops.
    client_message_loop(state, app, stream, peer_id, host_name_for_loop, host_chat.0, host_chat.1, host_chat.2, host_chat.4).await;

    Ok(())
}

/// Client-side message loop: reads messages from the host and detects disconnects.
/// Uses `try_lock` on the stream so sync operations can use the stream concurrently.
/// Runs until the connection drops or the user disconnects. Handles its own cleanup.
async fn client_message_loop(
    state: Arc<Mutex<AppState>>,
    app: Events,
    stream: Arc<Mutex<PeerStream>>,
    peer_id: &str,
    host_name: String,
    chat: bool,
    offers: bool,
    handoff: bool,
    room: bool,
) {
    let mut clean_disconnect = false;
    let mut last_room = std::time::Instant::now() - crate::room::POLL;
    let mut room_sent = u64::MAX;
    let mut last_handoff = std::time::Instant::now() - crate::network::handoff_net::POLL;
    let mut disconnect_reason = String::new();
    let mut last_ping = std::time::Instant::now();
    let mut last_chat = std::time::Instant::now() - CHAT_POLL;
    // The host's rate limit held lines back: wait for the normal poll instead
    // of re-sending them every ~200 ms (the outbox stays non-empty).
    let mut chat_held = false;
    let mut last_offer = std::time::Instant::now() - OFFER_POLL;

    loop {
        // Check if we're still connected (user may have called disconnect)
        {
            let app_state = state.lock().await;
            if app_state.session_type != crate::state::SessionType::Client
                || !app_state.connections.contains_key(peer_id)
            {
                // A goodbye a request noted must not outlive this session.
                take_host_left(peer_id);
                return; // Already cleaned up externally (e.g. user called disconnect)
            }
        }

        // Chat poll inputs are read before taking the stream lock and applied
        // after releasing it: elsewhere the AppState lock is taken first, so
        // taking it while holding the stream could deadlock.
        let mut chat_req = if chat {
            let st = state.lock().await;
            let due = last_chat.elapsed() >= CHAT_POLL || (!chat_held && !st.chat.outbox.is_empty()) || st.chat.pending_synced.is_some();
            due.then(|| {
                let out: Vec<String> = st.chat.outbox.iter().take(crate::chat::MAX_OUTGOING).cloned().collect();
                (st.chat.last_seq(), out, st.chat.pending_synced.map(|n| (n, st.chat.pending_failed)), st.chat.pending_seq)
            })
        } else {
            None
        };
        let mut chat_reply: Option<((Vec<crate::chat::ChatMessage>, Option<usize>), usize, Option<u64>)> = None;
        // Same pattern for an offer to the host (`crate::offers`).
        let mut offer_req = if offers { offer_poll_request(&state, last_offer.elapsed() >= OFFER_POLL).await } else { None };
        let mut offer_outcome: Option<OfferOutcome> = None;
        // Shared-save records (`crate::handoff`), both ways, every few seconds.
        let mut handoff_req = if handoff && last_handoff.elapsed() >= crate::network::handoff_net::POLL {
            crate::network::handoff_net::poll_input(&state, peer_id).await
        } else {
            None
        };
        let mut handoff_reply: Option<(String, Vec<crate::handoff::CrewSaves>)> = None;
        // Our progress for the room (`crate::room`): on its poll, or at once
        // when it changed (a sync started or finished).
        let mut room_req = if room {
            let st = state.lock().await;
            let (progress, version) = st.room_local.clone();
            let seed = crate::network::seed_net::our_seed(&st);
            (last_room.elapsed() >= crate::room::POLL || version != room_sent).then_some((progress, seed, version))
        } else {
            None
        };
        let mut room_reply = None;

        // Try to read from stream without blocking sync operations.
        // try_lock avoids holding the stream while a file transfer is in progress.
        let msg_result = match stream.try_lock() {
            Ok(mut s) => {
                // Send periodic keepalive to prevent host idle timeout
                if last_ping.elapsed() > std::time::Duration::from_secs(20) {
                    if protocol::send_message(&mut *s, &Message::Ping).await.is_ok() {
                        last_ping = std::time::Instant::now();
                    }
                }
                let offer_early = match offer_req.take() {
                    Some(req) => {
                        last_offer = std::time::Instant::now();
                        match offer_round_trip(&mut s, req).await {
                            Ok((outcome, pending)) => {
                                offer_outcome = Some(outcome);
                                pending.map(|m| Ok(Some(m)))
                            }
                            Err(e) => Some(Err(e)),
                        }
                    }
                    None => None,
                };
                let handoff_early = match handoff_req.take().filter(|_| offer_early.is_none()) {
                    Some((node, out)) => {
                        last_handoff = std::time::Instant::now();
                        match crate::network::handoff_net::round_trip(&mut s, out, None).await {
                            Ok((saves, _, pending)) => {
                                handoff_reply = Some((node, saves));
                                pending.map(|m| Ok(Some(m)))
                            }
                            Err(e) => Some(Err(e)),
                        }
                    }
                    None => None,
                };
                let room_early = match room_req.take().filter(|_| offer_early.is_none() && handoff_early.is_none()) {
                    Some((progress, seed, version)) => {
                        last_room = std::time::Instant::now();
                        let wait = poll_reply_wait(&s);
                        match crate::network::room_net::round_trip(&mut s, progress, seed, wait).await {
                            Ok((status, pending)) => {
                                room_sent = version;
                                room_reply = status;
                                pending.map(|m| Ok(Some(m)))
                            }
                            Err(e) => Some(Err(e)),
                        }
                    }
                    None => None,
                };
                if let Some(early) = offer_early.or(handoff_early).or(room_early) { early } else {
                match chat_req.take() {
                    Some((since, outgoing, synced, report_seq)) => {
                        last_chat = std::time::Instant::now();
                        let (sent, reported) = (outgoing.len(), synced.is_some().then_some(report_seq));
                        match chat_round_trip(&mut s, since, outgoing, synced).await {
                            Ok((batch, pending)) => {
                                if let Some(batch) = batch {
                                    chat_reply = Some((batch, sent, reported));
                                }
                                match pending {
                                    Some(m) => Ok(Some(m)),
                                    None => protocol::try_recv_message(&mut *s, std::time::Duration::from_millis(200)).await,
                                }
                            }
                            Err(e) => Err(e),
                        }
                    }
                    None => protocol::try_recv_message(&mut *s, std::time::Duration::from_millis(200)).await,
                }
                }
            }
            Err(_) => {
                // Stream in use by sync operation (which sends its own messages) — skip
                Ok(None)
            }
        };

        if let Some(outcome) = offer_outcome {
            apply_offer_outcome(&state, &app, outcome).await;
        }
        if let Some((node, saves)) = handoff_reply {
            crate::network::handoff_net::poll_apply(&state, &app, &node, saves).await;
        }
        if let Some(status) = room_reply {
            crate::network::room_net::apply(&state, &app, status).await;
        }

        if let Some((batch, sent, reported)) = chat_reply {
            let (batch, accepted) = batch;
            // Lines past the host's rate limit weren't posted: keep them
            // queued for the next poll instead of dropping them silently.
            let posted = accepted.map_or(sent, |a| a.min(sent));
            chat_held = posted < sent;
            let sent = posted;
            let mut st = state.lock().await;
            let n = sent.min(st.chat.outbox.len());
            st.chat.outbox.drain(..n);
            if reported.is_some_and(|seq| seq == st.chat.pending_seq) {
                st.chat.pending_synced = None;
            }
            if st.chat.merge_batch(batch) || n > 0 {
                let _ = app.emit("chat-updated", serde_json::json!({}));
            }
        }

        match msg_result {
            Ok(Some(msg)) => match msg {
                Message::Disconnect => {
                    log::info!("Host '{}' sent disconnect", host_name);
                    clean_disconnect = true;
                    break;
                }
                Message::GameInfoExchange { game_info } => {
                    let sanitized = sanitize_game_info(game_info);
                    let mut app_state = state.lock().await;
                    if let Some(conn) = app_state.connections.get_mut(peer_id) {
                        conn.info.game_info = Some(sanitized);
                    }
                    let _ = app.emit(
                        "peer-game-info",
                        serde_json::json!({"peer_id": peer_id}),
                    );
                }
                other => {
                    log::debug!("Client message loop: ignoring {:?}", other);
                }
            },
            Ok(None) => {
                // Timeout or stream busy — sleep before retrying
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            Err(e) => {
                log::warn!("Connection to host '{}' lost: {}", host_name, e);
                disconnect_reason = e;
                break;
            }
        }
    }

    // Clean up connection and reset session state
    {
        let mut app_state = state.lock().await;
        if app_state.connections.remove(peer_id).is_some() {
            app_state.session_type = crate::state::SessionType::None;
            app_state.session_name.clear();
            app_state.local_display_name.clear();
            app_state.pending_client_peer_id = None;
        }
    }

    // A request (a sync's room poll, a manifest refresh) read the host's
    // goodbye before this loop could: still a clean leave, so no reconnect.
    if take_host_left(peer_id) {
        clean_disconnect = true;
    }
    let reason = if clean_disconnect {
        "Host disconnected".to_string()
    } else if disconnect_reason.is_empty() {
        "Unknown".to_string()
    } else {
        disconnect_reason
    };

    let _ = app.emit(
        "peer-disconnected",
        serde_json::json!({
            "name": &host_name,
            "peer_id": peer_id,
            "clean": clean_disconnect,
            "reason": reason,
        }),
    );
}

/// How often a client with an open offer asks the host about it.
const OFFER_POLL: std::time::Duration = std::time::Duration::from_millis(2000);
/// Uploads per idle-loop pass, so pings and chat keep flowing between them.
/// One: the stream stays locked for the whole upload, and five 2 GB files in
/// a row held up leaving the session and starting a sync.
const OFFER_UPLOADS_PER_PASS: usize = 1;

struct OfferRequest {
    base: String,
    /// The file list, until the host has it.
    files: Option<Vec<crate::state::FileInfo>>,
    /// Accepted files still to upload.
    uploads: Vec<crate::state::FileInfo>,
}

#[derive(Default)]
struct OfferOutcome {
    delivered: bool,
    accepted: Vec<String>,
    declined: Vec<String>,
    results: Vec<(String, bool, String)>,
}

/// What this pass should do for our offer, read before taking the stream
/// lock (lock order, see the chat poll).
async fn offer_poll_request(state: &Arc<Mutex<AppState>>, due: bool) -> Option<OfferRequest> {
    let st = state.lock().await;
    let offer = st.offer_out.as_ref().filter(|o| o.active())?;
    let uploads: Vec<_> = offer
        .files
        .iter()
        .filter(|f| f.state == crate::offers::OfferState::Accepted)
        .take(OFFER_UPLOADS_PER_PASS)
        .map(|f| f.file.clone())
        .collect();
    if !due && uploads.is_empty() && offer.delivered {
        return None;
    }
    Some(OfferRequest {
        base: st.active_game_path().ok()?,
        files: (!offer.delivered).then(|| offer.files.iter().map(|f| f.file.clone()).collect()),
        uploads,
    })
}

/// Upload accepted files, then ask for the latest decisions. Runs with the
/// stream lock held; the host only ever replies.
async fn offer_round_trip(s: &mut PeerStream, req: OfferRequest) -> Result<(OfferOutcome, Option<Message>), String> {
    let mut out = OfferOutcome::default();
    for f in &req.uploads {
        match upload_offered_file(s, &req.base, f).await? {
            Ok((ok, message)) => out.results.push((f.relative_path.clone(), ok, message)),
            Err(m) => return Ok((out, Some(m))),
        }
    }
    let sending = req.files.is_some();
    protocol::send_message(s, &Message::OfferSync { files: req.files }).await?;
    loop {
        let wait = poll_reply_wait(s);
        let msg = protocol::try_recv_message(s, wait)
            .await?
            .ok_or_else(|| "The host stopped answering".to_string())?;
        match msg {
            Message::OfferStatus { accepted, declined } => {
                out.delivered = sending;
                out.accepted = accepted;
                out.declined = declined;
                return Ok((out, None));
            }
            m @ (Message::Disconnect | Message::GameInfoExchange { .. }) => return Ok((out, Some(m))),
            other => log::debug!("Offer poll: ignoring {:?}", other),
        }
    }
}

/// Send one accepted file (the host checks it all again) and read the
/// host's verdict. `Ok(Err(msg))` hands back a message the loop must act on.
pub(crate) async fn upload_offered_file(s: &mut PeerStream, base: &str, f: &crate::state::FileInfo) -> Result<Result<(bool, String), Message>, String> {
    use tokio::io::AsyncReadExt;
    let path = match crate::utils::safe_join(base, &f.relative_path) {
        Ok(p) => p,
        Err(e) => return Ok(Ok((false, e))),
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(_) => return Ok(Ok((false, "The file is gone from your folder.".into()))),
    };
    let size = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    if size != f.size {
        return Ok(Ok((false, "The file changed since you offered it; offer it again.".into())));
    }
    protocol::send_message(s, &Message::FileHeader { path: f.relative_path.clone(), size, hash: f.hash.clone() }).await?;
    let mut buf = vec![0u8; 65536];
    let mut offset = 0u64;
    loop {
        let n = file.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        protocol::send_message(s, &Message::FileChunk { data: BASE64.encode(&buf[..n]), offset, compressed: false }).await?;
        offset += n as u64;
    }
    protocol::send_message(s, &Message::FileComplete { path: f.relative_path.clone() }).await?;
    loop {
        let msg = protocol::try_recv_message(s, std::time::Duration::from_secs(60))
            .await?
            .ok_or_else(|| "The host stopped answering".to_string())?;
        match msg {
            Message::OfferResult { ok, message, .. } => return Ok(Ok((ok, clean_peer_text(&message, 300)))),
            m @ (Message::Disconnect | Message::GameInfoExchange { .. }) => return Ok(Err(m)),
            other => log::debug!("Offer upload: ignoring {:?}", other),
        }
    }
}

async fn apply_offer_outcome(state: &Arc<Mutex<AppState>>, app: &Events, outcome: OfferOutcome) {
    use crate::offers::OfferState;
    let mut st = state.lock().await;
    let Some(offer) = st.offer_out.as_mut() else { return };
    if outcome.delivered {
        offer.delivered = true;
    }
    for f in offer.files.iter_mut() {
        let p = &f.file.relative_path;
        if let Some((_, ok, message)) = outcome.results.iter().find(|(r, _, _)| r == p) {
            f.state = if *ok { OfferState::Received } else { OfferState::Failed };
            f.message = (!message.is_empty()).then(|| message.clone());
        } else if f.state == OfferState::Pending && outcome.accepted.contains(p) {
            f.state = OfferState::Accepted;
        } else if f.state == OfferState::Pending && outcome.declined.contains(p) {
            f.state = OfferState::Declined;
        }
    }
    let _ = app.emit("offer-updated", serde_json::json!({}));
}

/// Host side: an offer's list arrived (or a poll). Returns the reply.
async fn host_offer_sync(state: &Arc<Mutex<AppState>>, app: &Events, peer_id: &str, peer_name: &str, files: Option<Vec<crate::state::FileInfo>>) -> Message {
    use crate::offers::{IncomingOffer, OfferState, OfferedFile};
    let mut st = state.lock().await;
    let mut rejected = Vec::new();
    if let Some(files) = files {
        let cts = crate::commands::files::get_game_def(&st.game_registry, &st.active_game).map(|g| g.content_types.clone()).unwrap_or_default();
        let script_exts = crate::commands::files::get_game_def(&st.game_registry, &st.active_game).map(|g| g.dangerous_script_extensions.clone()).unwrap_or_default();
        // Capped before anything else: a 64 MB list (~200k entries) was
        // collected in full and compared O(n^2) with the AppState lock held.
        let files: Vec<_> = files.into_iter().take(crate::offers::MAX_OFFER_FILES * 2).collect();
        let paths: Vec<String> = files.iter().map(|f| clean_peer_text(&f.relative_path, 512)).collect();
        let files: Vec<_> = files
            .into_iter()
            .map(|mut f| {
                f.relative_path = clean_peer_text(&f.relative_path, 512);
                f.file_type = clean_peer_text(&f.file_type, 32);
                f
            })
            .collect();
        let shared = crate::handoff::shared_units(st.crews.crews.iter(), &st.active_game);
        let valid = crate::offers::valid_offer(files, &cts, &st.local_manifest, &shared);
        let valid_paths: std::collections::HashSet<&str> = valid.iter().map(|v| v.relative_path.as_str()).collect();
        rejected = paths.into_iter().filter(|p| !valid_paths.contains(p.as_str())).collect();
        let count = valid.len();
        // The same offer again (a retry, or a modified client repeating it)
        // keeps the host's decisions and doesn't post another chat line:
        // unthrottled, it could push the whole chat log out of view.
        // A re-offer after a failed receive is a retry, though: those rows
        // would otherwise stay Failed (shown as pending forever on the
        // friend's side, and not re-acceptable here).
        let same = st.offers_in.get(peer_id).is_some_and(|o| {
            o.files.len() == valid.len()
                && o.files.iter().all(|f| f.state != OfferState::Failed)
                && o.files.iter().zip(&valid).all(|(a, b)| a.file.relative_path == b.relative_path && a.file.hash == b.hash)
        });
        if !same {
            st.offers_in.insert(
                peer_id.to_string(),
                IncomingOffer {
                    peer_id: peer_id.to_string(),
                    peer_name: peer_name.to_string(),
                    files: valid
                        .into_iter()
                        .map(|file| {
                            let script = crate::commands::stay_in_sync::is_script_path(&file.relative_path, &script_exts);
                            OfferedFile { file, state: OfferState::Pending, message: None, script }
                        })
                        .collect(),
                },
            );
        }
        if count > 0 && !same {
            let now = crate::utils::timestamp_now();
            let line = format!("{} offers {} file{} to the host", crate::chat::clean_name(peer_name), count, if count == 1 { "" } else { "s" });
            st.chat.post(peer_name, &line, true, now);
            let _ = app.emit("chat-updated", serde_json::json!({}));
        }
        let _ = app.emit("offers-updated", serde_json::json!({}));
    }
    let offer = st.offers_in.get(peer_id);
    let pick = |state: OfferState| -> Vec<String> {
        offer.map(|o| o.files.iter().filter(|f| f.state == state).map(|f| f.file.relative_path.clone()).collect()).unwrap_or_default()
    };
    let accepted = pick(OfferState::Accepted);
    let mut declined = pick(OfferState::Declined);
    declined.extend(rejected);
    Message::OfferStatus { accepted, declined }
}

/// Host side: a friend uploads a file it offered. Everything is checked
/// again here; the body is always consumed so the stream stays in sync.
async fn host_receive_offered(
    state: &Arc<Mutex<AppState>>,
    app: &Events,
    s: &mut PeerStream,
    peer_id: &str,
    path: String,
    size: u64,
    hash: String,
) -> Result<Message, String> {
    use crate::offers::OfferState;
    let result = |ok: bool, message: &str| Message::OfferResult { path: path.clone(), ok, message: message.to_string() };
    let checked = {
        let st = state.lock().await;
        let accepted = st
            .offers_in
            .get(peer_id)
            .and_then(|o| o.files.iter().find(|f| f.file.relative_path == path))
            .filter(|f| f.state == OfferState::Accepted && f.file.size == size && f.file.hash == hash)
            .is_some();
        let cts = crate::commands::files::get_game_def(&st.game_registry, &st.active_game).map(|g| g.content_types.clone()).unwrap_or_default();
        let already = st.local_manifest.files.keys().any(|k| crate::sync::diff::match_key(k) == crate::sync::diff::match_key(&path));
        let dest = st.active_game_path().and_then(|base| crate::utils::safe_join(&base, &path));
        if !accepted {
            Err("You didn't accept that file.")
        } else if already {
            Err("You already have a file with that name.")
        } else if !crate::sync::diff::path_accepted_by(&cts, &path) || crate::utils::is_dangerous_extension(&path) || size > MAX_FILE_SIZE {
            Err("That file can't be added to this game.")
        } else {
            dest.map_err(|_| "Invalid file path.")
        }
    };
    let dest = match checked {
        Ok(d) if !d.exists() => d,
        Ok(_) => {
            drain_until_file_end(s, Some(size)).await;
            return Ok(result(false, "You already have a file with that name."));
        }
        Err(why) => {
            drain_until_file_end(s, Some(size)).await;
            return Ok(result(false, why));
        }
    };
    if let Some(parent) = dest.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            drain_until_file_end(s, Some(size)).await;
            return Ok(result(false, &e.to_string()));
        }
    }
    let name = dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let tmp = dest.with_file_name(format!(".{}.synccrate-offer-{}.tmp", name, uuid::Uuid::new_v4()));
    let received = receive_file_body(s, &tmp, size, &hash, &path).await;
    // The friend may have been removed (or hosting stopped) during a long
    // upload: then the file isn't wanted any more.
    let still_connected = {
        let st = state.lock().await;
        st.session_type == crate::state::SessionType::Host && st.connections.contains_key(peer_id)
    };
    let outcome = match received {
        Ok(()) if !still_connected => {
            let _ = tokio::fs::remove_file(&tmp).await;
            Err("The session ended during the upload.".to_string())
        }
        Ok(()) if dest.exists() => {
            let _ = tokio::fs::remove_file(&tmp).await;
            Err("You already have a file with that name.".to_string())
        }
        Ok(()) => tokio::fs::rename(&tmp, &dest).await.map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        }),
        Err((e, in_sync)) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            if !in_sync {
                drain_until_file_end(s, Some(size)).await;
            }
            Err(e)
        }
    };
    {
        let mut st = state.lock().await;
        if let Some(f) = st.offers_in.get_mut(peer_id).and_then(|o| o.files.iter_mut().find(|f| f.file.relative_path == path)) {
            f.state = if outcome.is_ok() { OfferState::Received } else { OfferState::Failed };
            f.message = outcome.as_ref().err().cloned();
        }
    }
    let _ = app.emit("offers-updated", serde_json::json!({}));
    if outcome.is_ok() {
        // New files belong in the manifest friends pull from.
        let st = state.clone();
        tokio::spawn(async move {
            let _ = crate::commands::files::scan_files_inner(&st, None, true).await;
        });
    }
    Ok(match outcome {
        Ok(()) => result(true, ""),
        Err(e) => result(false, &e),
    })
}

/// How often an idle client asks the host for new chat lines.
const CHAT_POLL: std::time::Duration = std::time::Duration::from_millis(1000);

/// One chat poll (see `crate::chat`), with the stream lock held by the
/// caller so the host's reply can't reach a sync reader. Returns the batch
/// (None if the host disconnected first) and a message the loop must still
/// act on (the host's `Disconnect` or `GameInfoExchange`).
/// How long a chat or offer poll waits for the host's reply. The host
/// answers requests in order, so a reply can queue behind a big file it's
/// still hashing for a request we already gave up on (a cancelled sync): 15 s
/// ended the whole session then, so after an abandoned request it gets the
/// manifest request's allowance. Otherwise it's short: the poll holds the
/// stream lock, and on a half-open link 120 s every time kept a Sync or an
/// update check waiting (Cancel unanswered) and hid the dead host for 2 minutes.
pub(crate) fn poll_reply_wait(s: &PeerStream) -> std::time::Duration {
    s.reply_wait(std::time::Duration::from_secs(20), std::time::Duration::from_secs(120))
}

/// Take a peer's stream lock in 1 s slices, stopping when the peer is gone
/// (or, for a sync, on Cancel). A chat or offer poll can hold the lock for a
/// while, and a plain `lock().await` ignored both until it finished.
pub(crate) async fn lock_stream<'a>(
    stream: &'a Mutex<PeerStream>,
    state: &Arc<Mutex<AppState>>,
    peer_id: &str,
    cancellable: bool,
) -> Result<tokio::sync::MutexGuard<'a, PeerStream>, String> {
    loop {
        if let Ok(guard) = tokio::time::timeout(std::time::Duration::from_secs(1), stream.lock()).await {
            return Ok(guard);
        }
        if cancellable && crate::commands::sync::cancel_requested() {
            return Err("Sync cancelled".to_string());
        }
        if !state.lock().await.connections.contains_key(peer_id) {
            return Err("Disconnected from the host".to_string());
        }
    }
}

async fn chat_round_trip(
    s: &mut PeerStream,
    since: u64,
    outgoing: Vec<String>,
    synced: Option<(u64, u64)>,
) -> Result<(Option<(Vec<crate::chat::ChatMessage>, Option<usize>)>, Option<Message>), String> {
    let (synced_files, sync_failed) = (synced.map(|(n, _)| n), synced.map(|(_, f)| f));
    protocol::send_message(s, &Message::ChatSync { since, outgoing, synced_files, sync_failed }).await?;
    let mut pending = None;
    loop {
        let wait = poll_reply_wait(s);
        let msg = protocol::try_recv_message(s, wait)
            .await?
            .ok_or_else(|| "The host stopped answering".to_string())?;
        match msg {
            Message::ChatBatch { messages, accepted } => return Ok((Some((messages, accepted)), pending)),
            Message::Disconnect => return Ok((None, Some(Message::Disconnect))),
            m @ Message::GameInfoExchange { .. } => pending = Some(m),
            other => log::debug!("Chat poll: ignoring {:?}", other),
        }
    }
}

/// Client side: re-request the host's manifest over the existing connection and
/// store it on the peer connection. Holds the stream lock for the whole
/// request/response (like `request_file`) so `client_message_loop`'s `try_lock`
/// reads can't steal the response.
pub async fn refresh_remote_manifest(
    state: &Arc<Mutex<AppState>>,
    peer_id: &str,
) -> Result<crate::state::FileManifest, String> {
    let stream = {
        let app_state = state.lock().await;
        app_state
            .connections
            .get(peer_id)
            .map(|c| c.stream.clone())
            .ok_or_else(|| format!("No connection for peer '{}'", peer_id))?
    };

    let (manifest, links) = {
        let mut s = lock_stream(&stream, state, peer_id, false).await?;
        protocol::send_message(&mut *s, &Message::ManifestRequest).await?;
        loop {
            // The host may re-hash changed files before replying.
            let msg = match protocol::try_recv_message(&mut *s, std::time::Duration::from_secs(120)).await? {
                Some(m) => m,
                None => {
                    s.mark_abandoned();
                    return Err("Timed out waiting for host manifest".to_string());
                }
            };
            match msg {
                Message::ManifestResponse { manifest, links } => break (manifest, links),
                Message::GameInfoExchange { game_info } => {
                    let sanitized = sanitize_game_info(game_info);
                    let mut app_state = state.lock().await;
                    if let Some(conn) = app_state.connections.get_mut(peer_id) {
                        conn.info.game_info = Some(sanitized);
                    }
                }
                Message::Error { message } => return Err(clean_peer_text(&message, 300)),
                // The host closes the socket right after this; the message loop's
                // next read fails and runs the normal disconnect cleanup.
                Message::Disconnect => {
                    note_host_left(peer_id);
                    return Err("Host disconnected".to_string());
                }
                _ => {} // Pong etc.
            }
        }
    };

    let mut app_state = state.lock().await;
    let conn = app_state
        .connections
        .get_mut(peer_id)
        .ok_or("Peer disconnected")?;
    conn.info.mod_count = manifest.files.len();
    conn.remote_manifest = Some(manifest.clone());
    conn.remote_links = links;
    Ok(manifest)
}

/// The host reads every package index before answering; a cold 20k-file
/// Mods folder on a slow disk takes minutes.
const CC_INDEX_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// The host's CC index (feature `tray_cc`), for the Tray gallery. The host
/// reads its packages' indexes first, which can take a while on a big Mods
/// folder it hasn't read yet.
pub async fn request_cc_index(state: &Arc<Mutex<AppState>>, peer_id: &str) -> Result<Vec<crate::sims_tray::CcIndexFile>, String> {
    let stream = {
        let app_state = state.lock().await;
        app_state.connections.get(peer_id).map(|c| c.stream.clone()).ok_or_else(|| format!("No connection for peer '{}'", peer_id))?
    };
    let started = std::time::Instant::now();
    loop {
        // The host answers at once: its list, or "not ready" while it reads
        // its packages in the background. We ask again a little later, and
        // never hold the stream (chat, syncs) while it works.
        match cc_index_round_trip(state, &stream, peer_id).await? {
            Some(files) => return Ok(files),
            None if started.elapsed() >= CC_INDEX_WAIT => return Err("Timed out waiting for the host's CC list".to_string()),
            None => {
                tokio::time::sleep(std::time::Duration::from_millis(CC_RETRY_MS.load(std::sync::atomic::Ordering::Relaxed))).await;
                if !state.lock().await.connections.contains_key(peer_id) {
                    return Err("Disconnected from the host".to_string());
                }
            }
        }
    }
}

/// How long a client waits before asking a busy host again.
static CC_RETRY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(3_000);

#[cfg(test)]
pub fn set_cc_retry_ms(ms: u64) {
    CC_RETRY_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

/// One `CcIndexRequest`; None: the host is still building its list.
async fn cc_index_round_trip(state: &Arc<Mutex<AppState>>, stream: &Mutex<PeerStream>, peer_id: &str) -> Result<Option<Vec<crate::sims_tray::CcIndexFile>>, String> {
    let mut s = lock_stream(stream, state, peer_id, false).await?;
    protocol::send_message(&mut *s, &Message::CcIndexRequest).await?;
    let started = std::time::Instant::now();
    loop {
        let Some(msg) = protocol::try_recv_message(&mut *s, std::time::Duration::from_secs(1)).await? else {
            if !state.lock().await.connections.contains_key(peer_id) {
                return Err("Disconnected from the host".to_string());
            }
            // The host answers within seconds; a late reply is skipped by
            // the next reader (`request_file`, the message loop).
            if started.elapsed() >= std::time::Duration::from_secs(20) {
                s.mark_abandoned();
                return Err("The host stopped answering".to_string());
            }
            continue;
        };
        match msg {
            Message::CcIndexResponse { files, pending } => return Ok((!pending).then_some(files)),
            Message::GameInfoExchange { game_info } => {
                let sanitized = sanitize_game_info(game_info);
                let mut app_state = state.lock().await;
                if let Some(conn) = app_state.connections.get_mut(peer_id) {
                    conn.info.game_info = Some(sanitized);
                }
            }
            Message::Error { message } => return Err(clean_peer_text(&message, 300)),
            Message::Disconnect => {
                note_host_left(peer_id);
                return Err("Host disconnected".to_string());
            }
            _ => {}
        }
    }
}

/// What a download may do to a file already at its destination.
#[derive(Debug, Clone, PartialEq)]
pub enum ReplacePolicy {
    /// Plain receive / keep-both: never overwrite a local file with different
    /// content. (Real bug: a case-variant path diffed as "new" and the rename
    /// silently replaced the user's own file.)
    MustNotExist,
    /// "Use theirs": replace only while the local file still has this hash,
    /// i.e. it wasn't edited between the compare and the sync.
    ReplaceIfHash(String),
}

/// One planned download.
pub struct ReceiveRequest<'a> {
    /// Path the host serves the file under.
    pub remote_path: &'a str,
    /// Path to write locally (differs for keep-both and for "use theirs" on a
    /// case-variant or disabled local copy).
    pub local_path: &'a str,
    /// Hash from the manifest the plan was built from (empty = don't check).
    pub expected_hash: &'a str,
    /// Size from that manifest: the host's FileHeader must agree, or a host
    /// could fill the disk with files the plan showed as tiny.
    pub expected_size: Option<u64>,
    pub policy: ReplacePolicy,
    /// Party mode: the friend to ask first (`seed_net::SeedSession`).
    pub seed: Option<(&'a crate::network::seed_net::SeedSession, &'a str)>,
    /// The host's modified time (unix seconds), given to the written file.
    /// Games that order mods by file date (Oblivion, New Vegas, Morrowind
    /// plugins) got a reshuffled load order when every synced file was dated
    /// "now".
    pub modified_secs: Option<u64>,
}

/// Date `path` like the host's copy. Skipped for missing or implausible
/// times (0, or more than a day ahead of this PC's clock).
fn keep_host_date(path: &std::path::Path, secs: Option<u64>) {
    let now = crate::utils::timestamp_now();
    // Far ahead: a wrong clock, ignore. A little ahead: now (a future date
    // made every scan rehash the file until the clock caught up).
    let Some(secs) = secs.filter(|s| *s > 0 && *s <= now + 86_400).map(|s| s.min(now)) else { return };
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
    if let Err(e) = std::fs::File::options().write(true).open(path).and_then(|f| f.set_modified(when)) {
        log::warn!("Couldn't keep the host's date on {}: {}", path.display(), e);
    }
}

pub const LOCAL_COPY_DIFFERS: &str =
    "Conflict: a different local copy already exists, so yours was kept. Compare again to resolve it";
pub const LOCAL_CHANGED: &str = "Skipped: your copy changed since the compare. Compare again";
pub const HOST_CHANGED: &str = "Skipped: the host changed this file since the compare. Compare again";

/// Outcome of checking the destination before downloading.
#[derive(Debug, PartialEq)]
pub(crate) enum PreCheck {
    Download,
    /// Already there with the expected content (e.g. completed by an
    /// interrupted earlier attempt): nothing to transfer.
    AlreadyPresent,
    Refuse(&'static str),
}

pub(crate) fn precheck(existing_hash: Option<&str>, expected_hash: &str, policy: &ReplacePolicy) -> PreCheck {
    match existing_hash {
        None => PreCheck::Download,
        Some(h) if !expected_hash.is_empty() && h == expected_hash => PreCheck::AlreadyPresent,
        Some(h) => match policy {
            ReplacePolicy::MustNotExist => PreCheck::Refuse(LOCAL_COPY_DIFFERS),
            ReplacePolicy::ReplaceIfHash(want) if !want.is_empty() && h == want => PreCheck::Download,
            ReplacePolicy::ReplaceIfHash(_) => PreCheck::Refuse(LOCAL_CHANGED),
        },
    }
}

use crate::utils::find_existing;

struct ExistingFile {
    path: std::path::PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
    hash: String,
}

fn hash_file_sync(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut reader = std::io::BufReader::with_capacity(131072, file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 131072];
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn inspect_existing(dest: &std::path::Path) -> Result<Option<ExistingFile>, String> {
    let Some(path) = find_existing(dest) else { return Ok(None) };
    let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("Refusing to replace a link or folder at {}", path.display()));
    }
    let hash = hash_file_sync(&path)?;
    Ok(Some(ExistingFile { len: meta.len(), modified: meta.modified().ok(), path, hash }))
}

/// Whether the destination is still as it was before the download started.
fn destination_unchanged(dest: &std::path::Path, before: Option<&ExistingFile>) -> bool {
    match before {
        None => find_existing(dest).is_none(),
        Some(e) => std::fs::symlink_metadata(&e.path)
            .map(|m| m.is_file() && m.len() == e.len && m.modified().ok() == e.modified)
            .unwrap_or(false),
    }
}

/// Download one planned file from the host over the persistent connection.
///
/// Safety checks (each one a real or audited data-loss path):
/// - an existing local file is only replaced per `policy` (never for a plain
///   receive), and is re-checked right before the final rename;
/// - the host's `FileHeader` hash must match the plan's hash, so a file the
///   host changed after the compare isn't written unseen;
/// - a destination that already has the expected content is left alone.
/// How long a file request waits for the host to start answering (it may be
/// hashing a multi-GB file first).
const FILE_HEADER_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

fn nanos_now() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()
}

/// `<name>.<ext>.<nanos>.tmp` next to the destination: the one download-temp
/// shape `diff::is_synccrate_temp` recognises (and crash recovery removes).
fn download_tmp_path_with(dest_path: &std::path::Path, nanos: u128) -> std::path::PathBuf {
    dest_path.with_extension(format!("{}.{}.tmp", dest_path.extension().and_then(|e| e.to_str()).unwrap_or(""), nanos))
}

pub async fn receive_file(
    state: &Arc<Mutex<AppState>>,
    peer_id: &str,
    dest_base: &str,
    req: ReceiveRequest<'_>,
) -> Result<bool, String> {
    let connection = {
        let app_state = state.lock().await;
        // Content types only matter for a blocklisted type (KubeJS `.js`):
        // cloning them for every file of a big sync held the lock for nothing.
        for p in [req.remote_path, req.local_path] {
            if crate::utils::is_dangerous_extension(p) {
                let cts = crate::commands::files::get_game_def(&app_state.game_registry, &app_state.active_game)
                    .map(|g| g.content_types.as_slice())
                    .unwrap_or_default();
                if crate::utils::is_dangerous_in(p, cts) {
                    return Err(format!("Blocked dangerous file type: {}", p));
                }
            }
        }
        app_state
            .connections
            .get(peer_id)
            .map(|c| c.stream.clone())
            .ok_or_else(|| format!("No connection for peer '{}'", peer_id))?
    };

    // Validate path stays within base directory before writing
    let mut dest_path = crate::utils::safe_join(dest_base, req.local_path)
        .map_err(|e| format!("Path validation failed for {}: {}", req.local_path, e))?;

    let existing = {
        let d = dest_path.clone();
        tokio::task::spawn_blocking(move || inspect_existing(&d))
            .await
            .map_err(|e| e.to_string())??
    };
    match precheck(existing.as_ref().map(|e| e.hash.as_str()), req.expected_hash, &req.policy) {
        PreCheck::AlreadyPresent => return Ok(false),
        PreCheck::Refuse(msg) => return Err(msg.to_string()),
        PreCheck::Download => {}
    }
    // Replace the existing file under its own name: its case may differ from
    // the plan's path, and on a case-sensitive disk we'd otherwise add a twin.
    if let Some(e) = &existing {
        dest_path = e.path.clone();
    }

    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;
    }

    // Atomic write: stream chunks to temp file, then rename
    let tmp_nanos = nanos_now();
    let tmp_path = download_tmp_path_with(&dest_path, tmp_nanos);

    // Party mode: a friend first, if one has it (the same checks apply:
    // size and hash against the host's list, then the same rename below).
    let mut from_friend = false;
    if let (Some((session, node)), Some(size)) = (req.seed, req.expected_size) {
        if !req.expected_hash.is_empty() {
            match session.fetch(node, req.expected_hash, size, &tmp_path, req.remote_path).await {
                Ok(()) => from_friend = true,
                Err(e) => log::info!("Party mode: {} from a friend failed ({}); getting it from the host", req.remote_path, e.message),
            }
        }
    }
    // Cancel ends this file (Party mode only): falling back to the host
    // would download the whole of it anyway (it answers at once, so its wait
    // never sees Cancel). A plain download still finishes its file.
    if req.seed.is_some() && crate::commands::sync::cancel_requested() {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err("Sync cancelled".to_string());
    }
    // After a failed friend transfer, a fresh temp file: on Windows the old
    // one can still be open in a write that was cut off, and creating it
    // again then fails with "access denied".
    // It must keep the `<ext>.<nanos>.tmp` shape: `diff::is_synccrate_temp`
    // only knows that one, and a temp it doesn't recognise survives a crash
    // and gets scanned, backed up and served as content.
    let tmp_path = if req.seed.is_some() && !from_friend {
        // +1 so a coarse clock can't hand back the friend temp's name.
        download_tmp_path_with(&dest_path, nanos_now().max(tmp_nanos + 1))
    } else {
        tmp_path
    };
    if !from_friend {
        fetch_from_host(state, &connection, peer_id, &req, &tmp_path).await?;
    }

    // The user (or the game) may have touched the destination during the download.
    let unchanged = {
        let d = dest_path.clone();
        tokio::task::spawn_blocking(move || destination_unchanged(&d, existing.as_ref()))
            .await
            .unwrap_or(false)
    };
    if !unchanged {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(match req.policy {
            ReplacePolicy::MustNotExist => LOCAL_COPY_DIFFERS.to_string(),
            ReplacePolicy::ReplaceIfHash(_) => LOCAL_CHANGED.to_string(),
        });
    }

    // Rename temp file to final destination
    crate::utils::make_replaceable(&dest_path);
    if let Err(e) = tokio::fs::rename(&tmp_path, &dest_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(e.to_string());
    }
    let (d, secs) = (dest_path.clone(), req.modified_secs);
    let _ = tokio::task::spawn_blocking(move || keep_host_date(&d, secs)).await;
    Ok(true)
}

/// The download from the host, into `tmp_path` (`receive_file` checks and
/// renames it). Removes the temp file on any error.
async fn fetch_from_host(state: &Arc<Mutex<AppState>>, connection: &Arc<Mutex<PeerStream>>, peer_id: &str, req: &ReceiveRequest<'_>, tmp_path: &std::path::Path) -> Result<(), String> {
    // Hold stream lock for the entire file transfer to prevent message interleaving
    let mut s = lock_stream(&connection, state, peer_id, true).await?;
    // Checked again once we have it: a download that waited here behind
    // another (Party mode runs some ahead) must not start after Cancel. The
    // wait only looks at Cancel when a 1 s slice runs out. A plain download
    // still finishes the file it was on.
    if req.seed.is_some() && crate::commands::sync::cancel_requested() {
        return Err("Sync cancelled".to_string());
    }

    // Send file request
    protocol::send_message(&mut *s, &Message::FileRequest { path: req.remote_path.to_string() }).await?;

    // Receive FileHeader. The host hashes a changed file before answering,
    // which can take minutes for a huge one: waiting only 30 s gave up
    // without draining, so the late header and body were then read as the
    // *next* file's, and every remaining file failed. Wait for it to start
    // (cancel-safe), and skip any stale file that still arrives first.
    let (expected_size, header_hash) = {
        let mut stale = 0;
        let mut leftovers = 0u64;
        let started = std::time::Instant::now();
        loop {
            // In short slices: the stream stays locked while we wait, so
            // Leave and Cancel must be noticed here, not after 10 minutes.
            // Giving up early is safe: a header arriving later is skipped
            // as stale by the next request.
            let Some(msg) = protocol::try_recv_message(&mut *s, std::time::Duration::from_secs(1)).await? else {
                if crate::commands::sync::cancel_requested() {
                    s.mark_abandoned();
                    return Err("Sync cancelled".to_string());
                }
                if !state.lock().await.connections.contains_key(peer_id) {
                    return Err("Disconnected from the host".to_string());
                }
                if started.elapsed() >= FILE_HEADER_WAIT {
                    s.mark_abandoned();
                    return Err(format!("The host didn't start sending {} in time. Reconnect and try again.", req.remote_path));
                }
                continue;
            };
            match msg {
                Message::FileHeader { path, size, .. } if path != req.remote_path && stale < 3 => {
                    stale += 1;
                    log::warn!("Skipping a late file ({}) while waiting for {}", path, req.remote_path);
                    drain_until_file_end(&mut s, Some(size)).await;
                }
                Message::FileHeader { size, hash, .. } => break (size, hash),
                Message::Error { message } => return Err(clean_peer_text(&message, 300)),
                Message::Disconnect => {
                    note_host_left(peer_id);
                    return Err("Host disconnected".to_string());
                }
                // Leftovers of a file an earlier request gave up on. Failing
                // here left them in the stream, so every later file in the
                // sync failed too ("Expected FileHeader").
                Message::FileChunk { .. } | Message::FileComplete { .. } if leftovers < MAX_LEFTOVER_MESSAGES => {
                    leftovers += 1;
                }
                // The Tray gallery's CC list or the room, answered after
                // their poll gave up.
                Message::CcIndexResponse { .. } | Message::RoomStatus { .. } if leftovers < MAX_LEFTOVER_MESSAGES => {
                    leftovers += 1;
                }
                _ => return Err("Expected FileHeader".to_string()),
            }
        }
    };

    if req.expected_size.is_some_and(|want| want != expected_size) {
        drain_until_file_end(&mut s, Some(expected_size)).await;
        return Err(format!("Host sent {} bytes for {}, but its file list said {}", expected_size, req.remote_path, req.expected_size.unwrap_or(0)));
    }
    if !req.expected_hash.is_empty() && header_hash != req.expected_hash {
        // The host streams the body regardless; consume it so the next
        // request doesn't read stale chunks.
        drain_until_file_end(&mut s, Some(expected_size)).await;
        return Err(HOST_CHANGED.to_string());
    }

    // From here on the host streams chunks until FileComplete. If we bail out
    // early, drain the rest so the next request doesn't read stale chunks
    // ("Expected FileHeader"), and always remove the temp file.
    let result = receive_file_body(&mut s, &tmp_path, expected_size, &header_hash, req.remote_path).await;
    if let Err((e, stream_in_sync)) = result {
        if !stream_in_sync {
            drain_until_file_end(&mut s, Some(expected_size)).await;
        }
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(e);
    }
    Ok(())
}

/// Receive chunks into `tmp_path` and verify size + hash.
/// On error returns `(message, stream_in_sync)`; `stream_in_sync` is true when
/// the host's transfer has already ended (FileComplete / Error was consumed).
/// The temp file handle is always closed before returning so it can be deleted
/// on Windows.
pub(crate) async fn receive_file_body(
    s: &mut PeerStream,
    tmp_path: &std::path::Path,
    expected_size: u64,
    expected_hash: &str,
    path: &str,
) -> Result<(), (String, bool)> {
    receive_file_body_limited(s, tmp_path, expected_size, expected_hash, path, None).await
}

/// A friend transfer cut off for not keeping up (`FriendLimits`).
pub(crate) const TOO_SLOW: &str = "Too slow";

/// Limits for a body from a friend (Party mode), who is less trusted than
/// the host: smaller messages, and it must keep making progress.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FriendLimits {
    pub max_message: usize,
    /// At least `min_bytes` per `window`, or the transfer is cut off. Low
    /// enough for any upload limit a friend set; a fixed per-file deadline
    /// failed every big file under a strict one.
    pub min_bytes: u64,
    pub window: std::time::Duration,
}

pub(crate) async fn receive_file_body_limited(
    s: &mut PeerStream,
    tmp_path: &std::path::Path,
    expected_size: u64,
    expected_hash: &str,
    path: &str,
    limits: Option<FriendLimits>,
) -> Result<(), (String, bool)> {
    if expected_size > MAX_FILE_SIZE {
        return Err((format!("File too large: {} bytes (max {} bytes)", expected_size, MAX_FILE_SIZE), false));
    }

    let mut out_file = tokio::fs::File::create(tmp_path)
        .await
        .map_err(|e| (format!("Failed to create temp file: {}", e), false))?;
    let mut hasher = Sha256::new();
    let mut bytes_written = 0u64;
    let mut window = (std::time::Instant::now(), 0u64);

    loop {
        let msg = match limits {
            None => protocol::recv_message(s).await.map_err(|e| (e, false))?,
            Some(l) => {
                if window.0.elapsed() >= l.window {
                    if bytes_written - window.1 < l.min_bytes {
                        return Err((TOO_SLOW.to_string(), false));
                    }
                    window = (std::time::Instant::now(), bytes_written);
                }
                // The whole message within the window: padded ones trickling
                // in (64 KB per 30 s) passed a first-byte wait.
                tokio::time::timeout(l.window, protocol::try_recv_message_capped(s, l.window, l.max_message))
                    .await
                    .map_err(|_| (TOO_SLOW.to_string(), false))?
                    .map_err(|e| (e, false))?
                    .ok_or_else(|| ("Stopped sending".to_string(), false))?
            }
        };
        match msg {
            Message::FileChunk { data, compressed, .. } => {
                let raw_decoded = BASE64.decode(&data).map_err(|e| (e.to_string(), false))?;
                let decoded = if compressed {
                    decompress_chunk(&raw_decoded).map_err(|e| (e, false))?
                } else {
                    raw_decoded
                };
                if decoded.len() > MAX_CHUNK_SIZE {
                    return Err((format!("Chunk too large: {} bytes (max {})", decoded.len(), MAX_CHUNK_SIZE), false));
                }
                // Empty chunks make no progress; accepting them let a host
                // hold the stream (and the sync) forever.
                if decoded.is_empty() {
                    return Err(("Host sent an empty chunk".to_string(), false));
                }
                bytes_written += decoded.len() as u64;
                if bytes_written > expected_size {
                    return Err(("Received more data than declared size".to_string(), false));
                }
                hasher.update(&decoded);
                out_file.write_all(&decoded).await.map_err(|e| (e.to_string(), false))?;
            }
            Message::FileComplete { .. } => break,
            Message::Error { message } => return Err((message, true)),
            _ => return Err(("Unexpected message during file transfer".to_string(), false)),
        }
    }

    out_file.flush().await.map_err(|e| (e.to_string(), true))?;
    drop(out_file);

    let actual_hash = hex::encode(hasher.finalize());
    if actual_hash != expected_hash {
        return Err((format!("Hash mismatch for {}: expected {}, got {}", path, expected_hash, actual_hash), true));
    }
    Ok(())
}

/// Leftover chunks of an abandoned file skipped while waiting for the next
/// header (a 64 GB file at 64 KB chunks is ~1M messages).
const MAX_LEFTOVER_MESSAGES: u64 = 1_100_000;

/// How many messages a drain may read for a file of `size` bytes: chunks are
/// normally 64 KB, so this is generous, but it still ends on a host that
/// never sends FileComplete. A fixed 40k (about 2.4 GB) stopped halfway
/// through bigger files and left the rest in the stream.
fn drain_budget(size: Option<u64>) -> u64 {
    size.map_or(40_000, |s| s / 16_384 + 1_000)
}

/// Discard messages until the host finishes the current file. Gives up after
/// a bounded number of messages / a read error (the connection is then
/// unusable anyway and the loop will notice).
pub(crate) async fn drain_until_file_end(s: &mut PeerStream, size: Option<u64>) {
    for _ in 0..drain_budget(size) {
        match protocol::recv_message(s).await {
            Ok(Message::FileComplete { .. }) | Ok(Message::Error { .. }) => return,
            Ok(_) => continue,
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_temps_are_recognised_for_crash_cleanup() {
        // The Party-mode host fallback once used `<nanos>.host.tmp`, which
        // crash recovery missed, so the partial file was scanned as content.
        let dest = std::path::Path::new("saves/world.sav");
        let n = nanos_now();
        for p in [download_tmp_path_with(dest, n), download_tmp_path_with(dest, n + 1)] {
            let name = p.file_name().unwrap().to_str().unwrap();
            assert!(crate::sync::diff::is_synccrate_temp(name), "{name}");
        }
        assert_ne!(download_tmp_path_with(dest, n), download_tmp_path_with(dest, n + 1));
        assert!(crate::sync::diff::is_synccrate_temp(download_tmp_path_with(std::path::Path::new("Mods/noext"), n).file_name().unwrap().to_str().unwrap()));
    }


    #[test]
    fn received_files_keep_the_hosts_date_when_it_is_plausible() {
        let dir = crate::testutil::temp_dir("host-date");
        let f = dir.join("a.esp");
        std::fs::write(&f, b"x").unwrap();
        let secs = |p: &std::path::Path| std::fs::metadata(p).unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        keep_host_date(&f, Some(1_600_000_000));
        assert_eq!(secs(&f), 1_600_000_000);
        let before = secs(&f);
        keep_host_date(&f, Some(0));
        keep_host_date(&f, Some(crate::utils::timestamp_now() + 10 * 86_400));
        keep_host_date(&f, None);
        assert_eq!(secs(&f), before, "no date, or one far in the future, is left alone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn friends_named_like_the_host_get_a_distinct_name() {
        assert_eq!(distinct_peer_name("Sam", "Alex", ["Jo"].into_iter()), "Sam");
        assert_eq!(distinct_peer_name("alex", "Alex", ["Jo"].into_iter()), "alex (2)");
        assert_eq!(distinct_peer_name("Jo", "Alex", ["Jo", "Jo (2)"].into_iter()), "Jo (3)");
    }

    #[test]
    fn connections_are_limited_per_source() {
        assert_eq!(source_key("192.168.1.20:51234"), "192.168.1.20");
        assert_eq!(source_key("[fe80::1]:51234"), "[fe80::1]");
        assert_eq!(source_key("internet:abc123"), "internet:abc123");
        let key = format!("10.9.8.{}", std::process::id() % 250);
        let slots: Vec<_> = (0..MAX_PER_SOURCE).map(|_| SourceSlot::try_acquire(key.clone()).expect("within the limit")).collect();
        assert!(SourceSlot::try_acquire(key.clone()).is_none(), "one PC can't take every slot");
        assert!(SourceSlot::try_acquire(format!("{key}.other")).is_some(), "others still can");
        drop(slots);
        assert!(SourceSlot::try_acquire(key).is_some(), "freed on drop");
    }

    #[test]
    fn drains_cover_files_bigger_than_the_old_fixed_budget() {
        let three_gb = 3 * 1024 * 1024 * 1024u64;
        assert!(drain_budget(Some(three_gb)) > three_gb / (64 * 1024), "every 64 KB chunk of a 3 GB file");
        assert_eq!(drain_budget(None), 40_000);
        assert!(drain_budget(Some(0)) > 0);
    }

    #[test]
    fn a_handshake_from_an_ended_session_is_refused() {
        let mut st = AppState::default();
        st.session_type = crate::state::SessionType::Host;
        let epoch = st.host_epoch;
        assert!(still_hosting(&st, epoch));
        // Stop hosting (disconnect bumps the epoch) and host again.
        st.host_epoch += 1;
        assert!(!still_hosting(&st, epoch), "a join accepted before the stop");
        assert!(still_hosting(&st, st.host_epoch));
        st.session_type = crate::state::SessionType::None;
        assert!(!still_hosting(&st, st.host_epoch));
    }

    #[test]
    fn decompression_is_bounded() {
        // 64 MB of zeros compresses to a few KB; it must not expand past a chunk.
        let bomb = zstd::encode_all(std::io::Cursor::new(vec![0u8; 64 * 1024 * 1024]), 3).unwrap();
        assert!(bomb.len() < 1024 * 1024);
        assert!(decompress_chunk(&bomb).is_err());
        let ok = compress_chunk(b"hello").unwrap();
        assert_eq!(decompress_chunk(&ok).unwrap(), b"hello");
    }

    #[test]
    fn workshop_missing_counts_only_when_both_sides_said() {
        use crate::state::WorkshopItem;
        let sent = vec!["1".to_string(), "2".to_string(), "3".to_string()];
        let theirs = vec![WorkshopItem { id: "2".into(), name: None }, WorkshopItem { id: "9".into(), name: None }];
        assert_eq!(workshop_missing(Some(&sent), Some(&theirs)), Some(2));
        assert_eq!(workshop_missing(Some(&sent), Some(&[])), Some(3));
        assert_eq!(workshop_missing(Some(&sent), None), None, "an older friend didn't say");
        assert_eq!(workshop_missing(Some(&[]), Some(&theirs)), None, "the host has no Workshop mods");
        assert_eq!(workshop_missing(None, Some(&theirs)), None);
    }

    #[test]
    fn a_peers_workshop_list_is_checked() {
        use crate::state::WorkshopItem;
        let item = |id: &str, name: Option<&str>| WorkshopItem { id: id.into(), name: name.map(str::to_string) };
        let mut gi = GameInfo::default();
        gi.workshop = Some(vec![
            item("111", Some("Hospitality\u{202e}")),
            item("111", Some("again")),
            item("../../x", None),
            item("12a", None),
            item("222", Some("   ")),
        ]);
        gi.workshop.as_mut().unwrap().extend((1000..1000 + MAX_PEER_WORKSHOP as u64 + 10).map(|n| item(&n.to_string(), None)));
        let out = sanitize_game_info(gi);
        let w = out.workshop.as_ref().unwrap();
        assert_eq!(w[0], item("111", Some("Hospitality")));
        assert_eq!(w[1], item("222", None), "blank names dropped, bad ids and repeats skipped");
        assert_eq!(w.len(), MAX_PEER_WORKSHOP);
        // "No Workshop mods" and "didn't say" stay apart on the wire.
        let none_subscribed = GameInfo { workshop: Some(vec![]), ..Default::default() };
        let back: GameInfo = serde_json::from_str(&serde_json::to_string(&none_subscribed).unwrap()).unwrap();
        assert_eq!(back.workshop, Some(vec![]));
        // Older peers: a GameInfo without the field still reads, and theirs ignores it.
        let old: GameInfo = serde_json::from_str(r#"{"game_version":"1.5","installed_packs":[]}"#).unwrap();
        assert!(old.workshop.is_none());
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct OldGameInfo { game_version: Option<String>, installed_packs: Vec<crate::state::PackInfo> }
        assert!(serde_json::from_str::<OldGameInfo>(&serde_json::to_string(&out).unwrap()).is_ok());
    }

    #[test]
    fn game_info_sanitizing_never_panics_on_multibyte_names() {
        let name = format!("a{}", "\u{e9}".repeat(200));
        let mut gi = GameInfo::default();
        gi.installed_packs.push(crate::state::PackInfo {
            id: crate::state::PackId { code: name.clone(), pack_type: crate::state::PackType::GamePack },
            name: format!("{name}\u{202e}"),
        });
        let out = sanitize_game_info(gi);
        let p = &out.installed_packs[0];
        assert!(p.name.chars().count() <= MAX_PACK_STRING_LEN && !p.name.contains('\u{202e}'));
        assert!(p.id.code.chars().count() <= MAX_PACK_STRING_LEN);
    }

    #[test]
    fn test_compress_decompress_roundtrip() {
        // Simulate a typical mod file chunk (repetitive XML-like content)
        let original = b"<config>\n  <setting name=\"foo\" value=\"bar\" />\n  <setting name=\"baz\" value=\"qux\" />\n</config>\n"
            .repeat(100);

        let compressed = compress_chunk(&original).expect("compression should succeed");
        assert!(compressed.len() < original.len(), "compressed should be smaller than original");

        let decompressed = decompress_chunk(&compressed).expect("decompression should succeed");
        assert_eq!(decompressed, original, "roundtrip should produce identical data");
    }

    #[test]
    fn test_compress_decompress_random_data() {
        // Random-ish data that won't compress well
        let original: Vec<u8> = (0..4096).map(|i| (i * 7 + 13) as u8).collect();

        let compressed = compress_chunk(&original).expect("compression should succeed");
        let decompressed = decompress_chunk(&compressed).expect("decompression should succeed");
        assert_eq!(decompressed, original, "roundtrip should produce identical data");
    }

    #[test]
    fn test_compress_empty() {
        let compressed = compress_chunk(b"").expect("compression of empty data should succeed");
        let decompressed = decompress_chunk(&compressed).expect("decompression should succeed");
        assert_eq!(decompressed, b"");
    }

    #[test]
    fn test_should_skip_compression() {
        assert!(should_skip_compression("Mods/texture.png"));
        assert!(should_skip_compression("Mods/archive.zip"));
        assert!(should_skip_compression("Mods/TEXTURE.PNG")); // case insensitive
        assert!(should_skip_compression("audio/music.mp3"));
        assert!(should_skip_compression("video/intro.mkv"));

        assert!(!should_skip_compression("Mods/mod.package"));
        assert!(!should_skip_compression("config.xml"));
        assert!(!should_skip_compression("script.lua"));
        assert!(!should_skip_compression("data.json"));
    }

    #[test]
    fn test_compression_actually_shrinks_text() {
        // 10KB of repetitive text (typical config/XML file)
        let data = b"key = value\n".repeat(1000);
        let compressed = compress_chunk(&data).expect("compression should succeed");
        let ratio = compressed.len() as f64 / data.len() as f64;
        assert!(ratio < 0.5, "repetitive text should compress to <50%, got {:.0}%", ratio * 100.0);
    }

    #[test]
    fn test_base64_compression_pipeline() {
        // Simulate the full send/receive pipeline: compress → base64 → base64 decode → decompress
        let original = b"<mod name=\"test\">\n  <data>lots of repeated content here</data>\n</mod>\n"
            .repeat(50);

        // Sender side
        let compressed = compress_chunk(&original).expect("compress");
        let b64_encoded = BASE64.encode(&compressed);

        // Receiver side
        let b64_decoded = BASE64.decode(&b64_encoded).expect("base64 decode");
        let decompressed = decompress_chunk(&b64_decoded).expect("decompress");

        assert_eq!(decompressed, original, "full pipeline roundtrip should match");
    }

    #[test]
    fn test_compress_inflation_fallback() {
        // Random bytes that won't compress well — compressed may be larger
        let random_data: Vec<u8> = (0..2048).map(|i| ((i * 251 + 67) % 256) as u8).collect();
        let compressed = compress_chunk(&random_data).expect("compression should succeed");
        // Even if compressed is larger, the roundtrip still works
        let decompressed = decompress_chunk(&compressed).expect("decompression should succeed");
        assert_eq!(decompressed, random_data);
        // The sending logic checks `compressed.len() < n` — verify we can detect inflation
        // (this is just a property test, the actual fallback is in handle_client)
    }

    #[test]
    fn test_multiple_chunks_sequential() {
        // Simulate sending multiple chunks of a file
        let chunks: Vec<Vec<u8>> = (0..5).map(|i| {
            format!("chunk {} data with content {}\n", i, "x".repeat(500)).into_bytes()
        }).collect();

        let mut reconstructed = Vec::new();
        for chunk in &chunks {
            let compressed = compress_chunk(chunk).expect("compress");
            let decompressed = decompress_chunk(&compressed).expect("decompress");
            reconstructed.extend_from_slice(&decompressed);
        }

        let original: Vec<u8> = chunks.into_iter().flatten().collect();
        assert_eq!(reconstructed, original, "sequential chunks should reconstruct correctly");
    }

    #[test]
    fn test_decompress_corrupted_data_returns_error() {
        let garbage = b"this is not valid zstd data";
        let result = decompress_chunk(garbage);
        assert!(result.is_err(), "corrupted data should return an error");
    }

    #[test]
    fn test_compress_large_chunk() {
        // Near MAX_CHUNK_SIZE (1MB)
        let large_data = vec![b'A'; 1_000_000];
        let compressed = compress_chunk(&large_data).expect("compression should succeed");
        assert!(compressed.len() < large_data.len(), "repetitive 1MB should compress well");
        let decompressed = decompress_chunk(&compressed).expect("decompression should succeed");
        assert_eq!(decompressed, large_data);
    }

    #[test]
    fn precheck_never_overwrites_a_different_local_file_on_plain_receive() {
        use ReplacePolicy::*;
        assert_eq!(precheck(None, "h", &MustNotExist), PreCheck::Download);
        assert_eq!(precheck(Some("h"), "h", &MustNotExist), PreCheck::AlreadyPresent);
        assert_eq!(precheck(Some("mine"), "h", &MustNotExist), PreCheck::Refuse(LOCAL_COPY_DIFFERS));
        assert_eq!(precheck(Some("mine"), "", &MustNotExist), PreCheck::Refuse(LOCAL_COPY_DIFFERS));
    }

    #[test]
    fn precheck_use_theirs_requires_unchanged_local_hash() {
        use ReplacePolicy::*;
        let planned = ReplaceIfHash("mine".to_string());
        assert_eq!(precheck(Some("mine"), "theirs", &planned), PreCheck::Download);
        assert_eq!(precheck(Some("edited"), "theirs", &planned), PreCheck::Refuse(LOCAL_CHANGED));
        assert_eq!(precheck(Some("theirs"), "theirs", &planned), PreCheck::AlreadyPresent);
        assert_eq!(precheck(None, "theirs", &planned), PreCheck::Download);
        assert_eq!(precheck(Some(""), "theirs", &ReplaceIfHash(String::new())), PreCheck::Refuse(LOCAL_CHANGED));
    }

    #[test]
    fn find_existing_matches_case_insensitively() {
        let dir = std::env::temp_dir().join(format!("synccrate-existing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Hair.package"), b"x").unwrap();
        let found = find_existing(&dir.join("hair.PACKAGE")).expect("case variant found");
        assert!(found.file_name().unwrap().to_string_lossy().eq_ignore_ascii_case("hair.package"));
        assert!(find_existing(&dir.join("other.package")).is_none());
        assert!(find_existing(&dir.join("missing").join("x.package")).is_none());

        let before = inspect_existing(&dir.join("Hair.package")).unwrap();
        assert!(destination_unchanged(&dir.join("Hair.package"), before.as_ref()));
        assert!(!destination_unchanged(&dir.join("hair.package"), None), "appeared file detected");
        std::fs::write(dir.join("Hair.package"), b"changed").unwrap();
        assert!(!destination_unchanged(&dir.join("Hair.package"), before.as_ref()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_rescans_empty_quick_or_stale_manifests() {
        use crate::state::{FileInfo, FileManifest};
        let mut m = FileManifest { files: Default::default(), generated_at: 1000 };
        assert!(host_manifest_needs_rescan(&m, 1000), "empty");
        m.files.insert("Mods/a.package".into(), FileInfo {
            relative_path: "Mods/a.package".into(),
            size: 1,
            hash: "h".into(),
            modified: 0,
            file_type: "Mod".into(),
        });
        assert!(!host_manifest_needs_rescan(&m, 1000));
        assert!(host_manifest_needs_rescan(&m, 1000 + HOST_MANIFEST_MAX_AGE_SECS + 1), "stale");
        m.files.get_mut("Mods/a.package").unwrap().hash.clear();
        assert!(host_manifest_needs_rescan(&m, 1000), "quick-scan hashes");
    }
}
