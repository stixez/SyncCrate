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

/// The room as the host sees it: everyone connected, by name.
pub fn host_view(st: &AppState) -> RoomView {
    let mut peers: Vec<(String, String)> = st.connections.iter().map(|(id, c)| (id.clone(), c.info.name.clone())).collect();
    peers.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then_with(|| a.0.cmp(&b.0)));
    RoomView { available: true, party: room::party_mode(), you: String::new(), members: st.room.snapshot(&peers, now_ms()) }
}

/// Host side of `RoomSync`.
pub async fn host_sync(state: &Arc<Mutex<AppState>>, app: &Events, peer_id: &str, progress: RoomProgress) -> Message {
    let mut st = state.lock().await;
    let st = &mut *st;
    let connected: std::collections::HashSet<&str> = st.connections.keys().map(String::as_str).collect();
    st.room.retain(&connected);
    if connected.contains(peer_id) {
        st.room.update(peer_id, progress, now_ms());
    }
    let view = host_view(st);
    let _ = app.emit("room-updated", serde_json::json!({}));
    Message::RoomStatus { party: view.party, you: peer_id.to_string(), members: view.members }
}

/// Send our progress and read the room. Runs with the stream lock held;
/// the host answers at once. `Ok(Some(m))` hands back a message the caller
/// must act on (a Disconnect, game info).
pub async fn round_trip(s: &mut PeerStream, progress: RoomProgress, wait: std::time::Duration) -> Result<(Option<(bool, String, Vec<RoomMember>)>, Option<Message>), String> {
    protocol::send_message(s, &Message::RoomSync { progress }).await?;
    loop {
        let Some(msg) = protocol::try_recv_message(s, wait).await? else {
            // A late answer is skipped by whoever reads next (`request_file`
            // and the message loop both know it).
            s.mark_abandoned();
            return Err("The host stopped answering".into());
        };
        match msg {
            Message::RoomStatus { party, you, members } => return Ok((Some((party, you, members)), None)),
            m @ (Message::Disconnect | Message::GameInfoExchange { .. }) => return Ok((None, Some(m))),
            other => log::debug!("Room poll: ignoring {:?}", other),
        }
    }
}

/// Keep the host's room for the panel.
pub async fn apply(state: &Arc<Mutex<AppState>>, app: &Events, status: (bool, String, Vec<RoomMember>)) {
    let (party, you, members) = status;
    let view = RoomView { available: true, party, you: you.chars().take(64).collect(), members: room::clean_members(members) };
    let mut st = state.lock().await;
    if st.room_view != view {
        st.room_view = view;
        drop(st);
        let _ = app.emit("room-updated", serde_json::json!({}));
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
    let Ok(mut s) = crate::network::transfer::lock_stream(&stream, state, peer_id, true).await else { return };
    // Short: a sync waits on this.
    let progress = state.lock().await.room_local.0.clone();
    match round_trip(&mut s, progress, std::time::Duration::from_secs(5)).await {
        Ok((status, pending)) => {
            drop(s);
            if let Some(status) = status {
                apply(state, app, status).await;
            }
            if let Some(Message::GameInfoExchange { game_info }) = pending {
                let sanitized = crate::network::transfer::sanitize_game_info(game_info);
                if let Some(conn) = state.lock().await.connections.get_mut(peer_id) {
                    conn.info.game_info = Some(sanitized);
                }
                let _ = app.emit("peer-game-info", serde_json::json!({"peer_id": peer_id}));
            }
            // A Disconnect: the host closes the socket next, and the sync's
            // next request fails with the usual "disconnected" handling.
        }
        Err(e) => log::debug!("Room poll during sync: {e}"),
    }
}
