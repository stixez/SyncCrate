//! The room on the wire (`crate::room` has the rules). A friend sends its
//! progress (`RoomSync`) and the host answers with everyone's
//! (`RoomStatus`): on the idle poll, and between files while a sync holds
//! the stream (`sync_poll`), so the room stays live during the downloads it
//! is there to show.
use crate::event_sink::Events;
use crate::network::protocol::{self, Message};
use crate::network::stream::PeerStream;
use crate::room::{self, RoomMember, RoomProgress, RoomView};
use crate::state::AppState;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Our own progress as a friend (`AppState::room_local`), with a counter
/// that moves whenever it changes so the idle poll reports it at once.
pub fn set_local(st: &mut AppState, progress: RoomProgress) {
    if st.room_local.0 != progress {
        st.room_local.0 = progress;
        st.room_local.1 += 1;
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Host: what it is sending each friend right now (`room::Sending`), by
/// peer id. Kept out of AppState: the serve loop notes it per chunk while
/// holding the friend's stream, and AppState is never taken under a stream.
static SENDING: std::sync::Mutex<Option<HashMap<String, room::Sending>>> = std::sync::Mutex::new(None);
/// When the host last told its own panel about a friend's sending.
static SENDING_EMITTED: std::sync::Mutex<Option<HashMap<String, u64>>> = std::sync::Mutex::new(None);

/// From the host's serve loop: `file_bytes` of the current file are out,
/// `delta` of them new. Once a second per friend, the host's panel hears.
pub fn note_sending(app: &Events, peer_id: &str, file_bytes: u64, delta: u64) {
    let now = now_ms();
    SENDING.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).entry(peer_id.to_string()).or_default().note(file_bytes, delta, now);
    let mut emitted = SENDING_EMITTED.lock().unwrap_or_else(|e| e.into_inner());
    let last = emitted.get_or_insert_with(HashMap::new).entry(peer_id.to_string()).or_insert(0);
    if now.saturating_sub(*last) >= 1_000 {
        *last = now;
        let _ = app.emit("room-updated", serde_json::json!({}));
    }
}

fn sending_for(connected: &std::collections::HashSet<&str>) -> HashMap<String, room::Sending> {
    let mut map = SENDING.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    map.retain(|id, _| connected.contains(id.as_str()));
    SENDING_EMITTED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).retain(|id, _| connected.contains(id.as_str()));
    map.clone()
}

/// The room as the host sees it: everyone connected, by name.
pub fn host_view(st: &AppState) -> RoomView {
    let mut peers: Vec<(String, String)> = st.connections.iter().map(|(id, c)| (id.clone(), c.info.name.clone())).collect();
    peers.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then_with(|| a.0.cmp(&b.0)));
    let connected: std::collections::HashSet<&str> = st.connections.keys().map(String::as_str).collect();
    let sending = sending_for(&connected);
    let party = room::party_mode();
    RoomView {
        available: true,
        party,
        you: String::new(),
        members: st.room.snapshot(&peers, &sending, party, now_ms()),
        token: if party { st.room_token.clone() } else { String::new() },
    }
}

/// Host side of `RoomSync`. Its panel only hears when the room changed.
pub async fn host_sync(state: &Arc<Mutex<AppState>>, app: &Events, peer_id: &str, progress: RoomProgress, seed: Option<crate::seed::SeedInfo>) -> Message {
    let mut st = state.lock().await;
    let st = &mut *st;
    let connected: std::collections::HashSet<&str> = st.connections.keys().map(String::as_str).collect();
    let before = st.room.len();
    st.room.retain(&connected);
    let mut changed = st.room.len() != before;
    if changed {
        // Someone left (or was removed): a new secret, so the one they had
        // opens nothing. The rest get it on their next poll.
        st.room_token = room::new_token();
    }
    if connected.contains(peer_id) {
        changed |= st.room.update(peer_id, progress, seed, now_ms());
    }
    let view = host_view(st);
    if changed {
        let _ = app.emit("room-updated", serde_json::json!({}));
    }
    Message::RoomStatus { party: view.party, you: peer_id.to_string(), members: view.members, token: view.token }
}

/// Send our progress and read the room. Runs with the stream lock held;
/// the host answers at once. `Ok(Some(m))` hands back a message the caller
/// must act on (a Disconnect, game info).
pub async fn round_trip(s: &mut PeerStream, progress: RoomProgress, seed: Option<crate::seed::SeedInfo>, wait: std::time::Duration) -> Result<(Option<(bool, String, Vec<RoomMember>, String)>, Option<Message>), String> {
    protocol::send_message(s, &Message::RoomSync { progress, seed }).await?;
    loop {
        let Some(msg) = protocol::try_recv_message(s, wait).await? else {
            // A late answer is skipped by whoever reads next (`request_file`
            // and the message loop both know it).
            s.mark_abandoned();
            return Err("The host stopped answering".into());
        };
        match msg {
            Message::RoomStatus { party, you, members, token } => return Ok((Some((party, you, members, token)), None)),
            m @ (Message::Disconnect | Message::GameInfoExchange { .. }) => return Ok((None, Some(m))),
            other => log::debug!("Room poll: ignoring {:?}", other),
        }
    }
}

/// Keep the host's room for the panel.
pub async fn apply(state: &Arc<Mutex<AppState>>, app: &Events, status: (bool, String, Vec<RoomMember>, String)) {
    let (party, you, members, token) = status;
    let token: String = if party { token.chars().take(64).collect() } else { String::new() };
    let view = RoomView { available: true, party, you: you.chars().take(64).collect(), members: room::clean_members(members), token };
    let party = view.party;
    let mut st = state.lock().await;
    let needs_endpoint = party && st.seed_ep.is_none();
    if st.room_view != view {
        st.room_view = view;
        drop(st);
        let _ = app.emit("room-updated", serde_json::json!({}));
    } else {
        drop(st);
    }
    if needs_endpoint {
        crate::network::seed_net::ensure_endpoint(state, app).await;
    } else if party {
        crate::network::seed_net::refresh_addrs(state).await;
    }
}

static SYNC_POLL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(room::SYNC_POLL.as_millis() as u64);

/// Tests: poll between every file, to prove it never disturbs the transfer.
#[cfg(test)]
pub fn set_sync_poll_ms(ms: u64) {
    SYNC_POLL_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

/// Between two files of a sync: report and read the room if it's due. Never
/// fails the sync: the room is a view, the files are the job.
pub async fn sync_poll(state: &Arc<Mutex<AppState>>, app: &Events, peer_id: &str, last: &mut Option<std::time::Instant>) {
    let every = std::time::Duration::from_millis(SYNC_POLL_MS.load(std::sync::atomic::Ordering::Relaxed));
    if last.is_some_and(|t| t.elapsed() < every) {
        return;
    }
    *last = Some(std::time::Instant::now());
    let stream = {
        let st = state.lock().await;
        if !st.room_available || st.session_type != crate::state::SessionType::Client {
            return;
        }
        let Some(c) = st.connections.get(peer_id) else { return };
        c.stream.clone()
    };
    // Read before taking the stream: AppState is never taken under it.
    let (progress, seed) = {
        let st = state.lock().await;
        (st.room_local.0.clone(), crate::network::seed_net::our_seed(&st))
    };
    let Ok(mut s) = crate::network::transfer::lock_stream(&stream, state, peer_id, true).await else { return };
    // Short: a sync waits on this. The host answers at once, so a 1 s wait
    // only runs out on a stalled link, and then Cancel and Leave aren't kept
    // waiting either; a late answer is skipped by the next reader.
    match round_trip(&mut s, progress, seed, std::time::Duration::from_secs(1)).await {
        Ok((status, pending)) => {
            drop(s);
            if let Some(status) = status {
                apply(state, app, status).await;
            }
            if let Some(Message::GameInfoExchange { game_info }) = pending.clone() {
                let sanitized = crate::network::transfer::sanitize_game_info(game_info);
                if let Some(conn) = state.lock().await.connections.get_mut(peer_id) {
                    conn.info.game_info = Some(sanitized);
                }
                let _ = app.emit("peer-game-info", serde_json::json!({"peer_id": peer_id}));
            }
            // A Disconnect: the host closes the socket next. Remembered, so
            // the message loop calls it a clean leave (a kicked friend must
            // not auto-reconnect), and the sync's next request fails.
            if matches!(pending, Some(Message::Disconnect)) {
                crate::network::transfer::note_host_left(peer_id);
            }
        }
        Err(e) => log::debug!("Room poll during sync: {e}"),
    }
}
