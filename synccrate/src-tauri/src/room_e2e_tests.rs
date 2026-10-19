//! End-to-end: the room (LAN-party mode stage 1). Friends' progress reaches
//! the host and every friend, polls between files never disturb a sync,
//! leavers drop out, older hosts get no polls, and Party mode sets the
//! friend limit.

use crate::commands::room::get_room_inner;
use crate::network::protocol::{self, Message};
use crate::room::Phase;
use crate::state::AppState;
use crate::testutil::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

type Check = Box<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send + Sync>;

async fn until(what: &str, ok: Check) {
    let done = tokio::time::timeout(Duration::from_secs(15), async {
        while !ok().await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(done.is_ok(), "timed out waiting for {what}");
}

fn room_has(state: &Arc<Mutex<AppState>>, f: impl Fn(&crate::room::RoomView) -> bool + Send + Sync + 'static) -> Check {
    let state = state.clone();
    let f = Arc::new(f);
    Box::new(move || {
        let (state, f) = (state.clone(), f.clone());
        Box::pin(async move { f(&get_room_inner(&state).await) })
    })
}

async fn host_with(files: &[(&str, &[u8])]) -> (Arc<Mutex<AppState>>, u16, std::path::PathBuf) {
    let dir = temp_dir("room-host");
    for (p, c) in files {
        write_file(&dir, p, c);
    }
    let host = make_state("sims4", &dir);
    set_host(&host, "Host").await;
    crate::commands::files::scan_files_inner(&host, None, true).await.unwrap();
    let port = start_tcp_host(host.clone()).await;
    (host, port, dir)
}

async fn join(port: u16, label: &str, name: &str) -> (Arc<Mutex<AppState>>, String, std::path::PathBuf) {
    let dir = temp_dir(label);
    let state = make_state("sims4", &dir);
    state.lock().await.local_display_name = name.to_string();
    let peer_id = new_peer_id();
    mark_pending_client(&state, &peer_id).await;
    connect_client_tcp(state.clone(), port, &peer_id).await.expect("connect");
    (state, peer_id, dir)
}

/// Puts a shared test setting back even when the test fails half-way, so
/// one failure doesn't show up as others.
struct Restore(Option<Box<dyn FnOnce()>>);

impl Drop for Restore {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

fn poll_between_every_file() -> Restore {
    crate::network::room_net::set_sync_poll_ms(0);
    Restore(Some(Box::new(|| crate::network::room_net::set_sync_poll_ms(crate::room::SYNC_POLL.as_millis() as u64))))
}

fn party(on: bool) -> Restore {
    let was = crate::room::party_mode();
    crate::room::set_party_mode(on);
    Restore(Some(Box::new(move || crate::room::set_party_mode(was))))
}

/// Records events, to see how a friend's app took a disconnect.
#[derive(Default)]
struct Recorder(std::sync::Mutex<Vec<(String, serde_json::Value)>>);

impl crate::event_sink::EventSink for Recorder {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        self.0.lock().unwrap().push((event.to_string(), payload));
    }
}

/// What a leaving friend's app does to its own state; the message loop
/// then stops and the connection closes.
async fn leave(state: &Arc<Mutex<AppState>>) {
    let mut st = state.lock().await;
    st.connections.clear();
    st.session_type = crate::state::SessionType::None;
}

#[tokio::test]
async fn everyone_sees_everyone_and_a_finished_sync_tcp() {
    let _g = e2e_guard().await;
    let files: Vec<(String, Vec<u8>)> = (0..12).map(|i| (format!("Mods/cc{i:02}.package"), vec![i as u8; 2_000 + i])).collect();
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(p, c)| (p.as_str(), c.as_slice())).collect();
    let (host, port, _) = host_with(&refs).await;
    let (ann, _, ann_dir) = join(port, "room-ann", "Ann").await;
    let (bo, _, _) = join(port, "room-bo", "Bo").await;

    until("the host to list both", room_has(&host, |r| r.available && r.members.len() == 2)).await;
    until("Bo to see Ann and himself", room_has(&bo, |r| r.available && r.members.len() == 2 && r.members.iter().any(|m| m.id == r.you))).await;

    // Poll between every file: the room must never get in the sync's way.
    let _poll = poll_between_every_file();
    compute_plan(&ann).await.expect("plan");
    run_sync_now(&ann).await.expect("sync with room polls in between");
    for (p, c) in &files {
        assert_eq!(&read_file(&ann_dir, p), c, "{p}");
    }
    assert!(no_leftover_temp_files(&ann_dir));

    let done = |r: &crate::room::RoomView| {
        r.members.iter().any(|m| m.name == "Ann" && m.progress.as_ref().is_some_and(|p| p.phase == Phase::Done && p.files_done == 12 && p.files_total == 12))
    };
    until("the host to see Ann done", room_has(&host, done)).await;
    until("Bo to see Ann done", room_has(&bo, done)).await;
    let bo_view = get_room_inner(&bo).await;
    let bo_self = bo_view.members.iter().find(|m| m.id == bo_view.you).unwrap();
    assert_eq!(bo_self.name, "Bo");
    assert!(bo_self.progress.as_ref().is_none_or(|p| p.phase == Phase::Idle), "Bo didn't sync");
}

#[tokio::test]
async fn a_friend_who_leaves_drops_out_of_the_room_tcp() {
    let _g = e2e_guard().await;
    let (host, port, _) = host_with(&[("Mods/a.package", b"A")]).await;
    let (ann, _, _) = join(port, "room-leave-ann", "Ann").await;
    let (bo, _, _) = join(port, "room-leave-bo", "Bo").await;
    until("Ann to see both", room_has(&ann, |r| r.members.len() == 2)).await;

    leave(&bo).await;
    until("the host to drop Bo", room_has(&host, |r| r.members.len() == 1 && r.members[0].name == "Ann")).await;
    until("Ann to see only herself", room_has(&ann, |r| r.members.len() == 1)).await;
    assert_eq!(get_room_inner(&bo).await, crate::room::RoomView::default(), "nothing left over after leaving");
}

#[tokio::test]
async fn a_late_room_answer_is_skipped_by_the_next_download_tcp() {
    let _g = e2e_guard().await;
    let (_host, port, _) = host_with(&[("Mods/a.package", b"AAAA"), ("Mods/b.package", b"BBBB")]).await;
    let (ann, peer, dir) = join(port, "room-late", "Ann").await;
    compute_plan(&ann).await.expect("plan");
    // A room poll that gave up before the answer came: it is still on its way.
    let stream = ann.lock().await.connections.get(&peer).unwrap().stream.clone();
    {
        let mut s = stream.lock().await;
        protocol::send_message(&mut *s, &Message::RoomSync { progress: Default::default(), seed: None }).await.unwrap();
    }
    run_sync_now(&ann).await.expect("the stale RoomStatus is skipped, not read as a file");
    assert_eq!(read_file(&dir, "Mods/a.package"), b"AAAA");
    assert_eq!(read_file(&dir, "Mods/b.package"), b"BBBB");
}

#[tokio::test]
async fn an_older_host_gets_no_room_polls_and_still_syncs_tcp() {
    let _g = e2e_guard().await;
    let port = start_fake_old_host_tcp(HashMap::from([("Mods/a.package".to_string(), b"OLD".to_vec())]), Some("sims4".into())).await;
    let (ann, _, dir) = join(port, "room-old", "Ann").await;
    assert!(!ann.lock().await.room_available);
    assert_eq!(get_room_inner(&ann).await, crate::room::RoomView::default());
    compute_plan(&ann).await.expect("plan");
    run_sync_now(&ann).await.expect("sync");
    assert_eq!(read_file(&dir, "Mods/a.package"), b"OLD");
}

#[tokio::test]
async fn party_mode_sets_the_friend_limit_tcp() {
    let _g = e2e_guard().await;
    let normal = 8;
    let (host, port, _) = host_with(&[("Mods/a.package", b"A")]).await;
    let mut limit = party(false);
    let mut friends = Vec::new();
    for i in 0..normal {
        friends.push(join(port, &format!("room-limit-{i}"), &format!("F{i}")).await);
    }
    let extra = make_state("sims4", &temp_dir("room-limit-extra"));
    let extra_peer = new_peer_id();
    mark_pending_client(&extra, &extra_peer).await;
    let refused = connect_client_tcp_expect_err(extra.clone(), port, &extra_peer).await;

    crate::room::set_party_mode(true);
    let ninth = join(port, "room-limit-party", "Ninth").await;
    drop(std::mem::replace(&mut limit, Restore(None)));

    assert!(refused.contains("already has 8 friends"), "{refused}");
    assert!(ninth.0.lock().await.connections.contains_key(&ninth.1));
    until("the host to list nine", room_has(&host, |r| r.members.len() == 9)).await;
}

#[tokio::test]
async fn a_friend_kicked_mid_sync_leaves_cleanly_and_does_not_reconnect_tcp() {
    let _g = e2e_guard().await;
    let _poll = poll_between_every_file();
    let files: Vec<(String, Vec<u8>)> = (0..200).map(|i| (format!("Mods/k{i:03}.package"), vec![(i % 251) as u8; 20_000])).collect();
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(p, c)| (p.as_str(), c.as_slice())).collect();
    let (host, port, _) = host_with(&refs).await;

    let dir = temp_dir("room-kick");
    let ann = make_state("sims4", &dir);
    ann.lock().await.local_display_name = "Ann".into();
    let peer = new_peer_id();
    mark_pending_client(&ann, &peer).await;
    let events = Arc::new(Recorder::default());
    {
        let (ann, peer, events) = (ann.clone(), peer.clone(), events.clone());
        tokio::spawn(async move {
            let _ = crate::network::transfer::connect_to_host(&["127.0.0.1".to_string()], port, None, &peer, ann, events, None).await;
        });
    }
    until("Ann to connect", Box::new({
        let (ann, peer) = (ann.clone(), peer.clone());
        move || {
            let (ann, peer) = (ann.clone(), peer.clone());
            Box::pin(async move { ann.lock().await.connections.contains_key(&peer) })
        }
    }))
    .await;
    compute_plan(&ann).await.expect("plan");
    let sync = spawn_sync(ann.clone());
    let d = dir.clone();
    until("the first files to arrive", Box::new(move || {
        let d = d.clone();
        Box::pin(async move { file_exists(&d, "Mods/k005.package") })
    }))
    .await;

    // The host's Remove button (`disconnect_peer`).
    let conn = {
        let mut st = host.lock().await;
        let id = st.connections.keys().next().cloned().unwrap();
        st.connections.remove(&id).unwrap()
    };
    if let Ok(mut s) = tokio::time::timeout(Duration::from_secs(2), conn.stream.lock()).await {
        let _ = protocol::send_message(&mut *s, &Message::Disconnect).await;
        s.close_gracefully().await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(20), sync).await;

    let ev = events.clone();
    until("Ann's app to see the disconnect", Box::new(move || {
        let ev = ev.clone();
        Box::pin(async move { ev.0.lock().unwrap().iter().any(|(e, _)| e == "peer-disconnected") })
    }))
    .await;
    let recorded = events.0.lock().unwrap().clone();
    let (_, payload) = recorded.iter().find(|(e, _)| e == "peer-disconnected").unwrap();
    assert_eq!(payload["clean"], true, "a kick is a clean leave (no auto-reconnect): {payload}");
}

#[tokio::test]
async fn the_party_secret_changes_when_a_friend_leaves_tcp() {
    let _g = e2e_guard().await;
    let _party = party(true);
    let (_host, port, _) = host_with(&[("Mods/a.package", b"A")]).await;
    let (ann, _, _) = join(port, "room-token-ann", "Ann").await;
    let (bo, _, _) = join(port, "room-token-bo", "Bo").await;
    until("Ann to see both", room_has(&ann, |r| r.members.len() == 2)).await;
    let st = ann.clone();
    until(
        "Ann to have the room's secret",
        Box::new(move || {
            let st = st.clone();
            Box::pin(async move { !st.lock().await.room_view.token.is_empty() })
        }),
    )
    .await;
    let before = ann.lock().await.room_view.token.clone();
    assert_eq!(bo.lock().await.room_view.token, before, "both members have it");
    leave(&bo).await;
    let st = ann.clone();
    let old = before.clone();
    until(
        "a new secret after Bo left",
        Box::new(move || {
            let (st, old) = (st.clone(), old.clone());
            Box::pin(async move {
                let t = st.lock().await.room_view.token.clone();
                !t.is_empty() && t != old
            })
        }),
    )
    .await;
}
