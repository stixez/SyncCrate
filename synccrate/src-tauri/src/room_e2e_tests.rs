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
    crate::network::room_net::set_sync_poll_ms(0);
    compute_plan(&ann).await.expect("plan");
    let synced = run_sync_now(&ann).await;
    crate::network::room_net::set_sync_poll_ms(crate::room::SYNC_POLL.as_millis() as u64);
    synced.expect("sync with room polls in between");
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
        protocol::send_message(&mut *s, &Message::RoomSync { progress: Default::default() }).await.unwrap();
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
    let was = crate::room::party_mode();

    crate::room::set_party_mode(false);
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
    crate::room::set_party_mode(was);

    assert!(refused.contains("already has 8 friends"), "{refused}");
    assert!(ninth.0.lock().await.connections.contains_key(&ninth.1));
    until("the host to list nine", room_has(&host, |r| r.members.len() == 9)).await;
}
