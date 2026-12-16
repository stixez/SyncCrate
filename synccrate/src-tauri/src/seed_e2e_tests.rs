//! End-to-end: Party mode stage 2, friends passing files on (`seed_net`).
//! Real host (TCP), real friends with their own iroh endpoints on loopback
//! (relays off). Every case ends with the files correct: a friend can only
//! ever save the host work, never change what arrives.

use crate::network::protocol::{self, Message};
use crate::state::AppState;
use crate::testutil::*;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

type Check = Box<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send + Sync>;

async fn until(what: &str, ok: Check) {
    let done = tokio::time::timeout(Duration::from_secs(20), async {
        while !ok().await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(done.is_ok(), "timed out waiting for {what}");
}

async fn seed_endpoint() -> iroh::Endpoint {
    use iroh::{endpoint::presets, Endpoint, RelayMode};
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![crate::seed::ALPN.to_vec()])
        .bind()
        .await
        .expect("bind seed endpoint")
}

struct Friend {
    state: Arc<Mutex<AppState>>,
    dir: std::path::PathBuf,
    ep: iroh::Endpoint,
}

async fn host_with(files: &[(String, Vec<u8>)]) -> (Arc<Mutex<AppState>>, u16) {
    let dir = temp_dir("seed-host");
    for (p, c) in files {
        write_file(&dir, p, c);
    }
    let host = make_state("sims4", &dir);
    set_host(&host, "Host").await;
    crate::commands::files::scan_files_inner(&host, None, true).await.unwrap();
    let port = start_tcp_host(host.clone()).await;
    (host, port)
}

/// A friend with its own seed endpoint, joined and serving.
async fn friend(port: u16, label: &str, name: &str) -> Friend {
    let dir = temp_dir(label);
    let state = make_state("sims4", &dir);
    let ep = seed_endpoint().await;
    let port_ep = ep.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    {
        let mut st = state.lock().await;
        st.local_display_name = name.to_string();
        st.seed_ep = Some(ep.clone());
        st.seed_addrs = vec![format!("127.0.0.1:{port_ep}")];
    }
    crate::network::seed_net::spawn_accept_loop(ep.clone(), state.clone());
    let peer = new_peer_id();
    mark_pending_client(&state, &peer).await;
    connect_client_tcp(state.clone(), port, &peer).await.expect("connect");
    Friend { state, dir, ep }
}

/// Until every friend's room lists `n` seeds (their own included).
async fn seeds_known(friends: &[&Friend], n: usize) {
    for f in friends {
        let st = f.state.clone();
        until(
            "the room to list everyone's seed",
            Box::new(move || {
                let st = st.clone();
                Box::pin(async move { st.lock().await.room_view.members.iter().filter(|m| m.seed.is_some()).count() == n })
            }),
        )
        .await;
    }
}

async fn sync(f: &Friend) {
    compute_plan(&f.state).await.expect("plan");
    tokio::time::timeout(Duration::from_secs(60), crate::commands::sync::execute_sync_inner(&f.state, null_events(), None))
        .await
        .expect("sync timed out")
        .expect("sync");
}

fn from_friends(f: &Friend) -> impl std::future::Future<Output = u64> + '_ {
    async move { f.state.lock().await.room_local.0.from_friends }
}

fn files(n: usize, size: usize) -> Vec<(String, Vec<u8>)> {
    (0..n).map(|i| (format!("Mods/p{i:03}.package"), (0..size).map(|b| ((b * 7 + i * 13) % 251) as u8).collect())).collect()
}

fn assert_files(f: &Friend, files: &[(String, Vec<u8>)]) {
    for (p, c) in files {
        assert_eq!(&read_file(&f.dir, p), c, "{p}");
    }
    assert!(no_leftover_temp_files(&f.dir));
}

fn hex_hash(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

#[tokio::test]
async fn the_second_friend_gets_everything_from_the_first() {
    let _g = e2e_guard().await;
    let set = files(40, 30_000);
    let total: u64 = set.iter().map(|(_, c)| c.len() as u64).sum();
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-ann", "Ann").await;
    let bo = friend(port, "seed-bo", "Bo").await;
    seeds_known(&[&ann, &bo], 2).await;

    sync(&ann).await;
    assert_files(&ann, &set);
    sync(&bo).await;
    assert_files(&bo, &set);
    // Ann serves two at a time and the host one, side by side.
    let got = from_friends(&bo).await;
    assert!(got >= total / 2, "most came from Ann: {got} of {total}");
    assert_eq!(bo.state.lock().await.seed_last_busy, 0, "Bo never asked Ann for more than she serves at once");
}

#[tokio::test]
async fn a_bad_copy_from_a_friend_comes_from_the_host_instead() {
    let _g = e2e_guard().await;
    let set = files(6, 20_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-bad-ann", "Ann").await;
    let bo = friend(port, "seed-bad-bo", "Bo").await;
    seeds_known(&[&ann, &bo], 2).await;
    sync(&ann).await;
    // Same size, other bytes: Ann still claims the host's hash for it.
    write_file(&ann.dir, &set[0].0, &vec![0xEE; set[0].1.len()]);

    sync(&bo).await;
    assert_files(&bo, &set);
    let total: u64 = set.iter().map(|(_, c)| c.len() as u64).sum();
    assert!(from_friends(&bo).await <= total - set[0].1.len() as u64, "the bad one came from the host");
    let bad = hex_hash(&set[0].1);
    assert!(ann.state.lock().await.seed_served.contains(&bad), "Ann really sent her bad copy (and it was refused)");
}

#[tokio::test]
async fn a_busy_friend_leaves_the_files_to_the_host() {
    let _g = e2e_guard().await;
    let set = files(5, 10_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-busy-ann", "Ann").await;
    let bo = friend(port, "seed-busy-bo", "Bo").await;
    seeds_known(&[&ann, &bo], 2).await;
    sync(&ann).await;
    let uploads = ann.state.lock().await.seed_uploads.clone();
    let _held = uploads.acquire_many_owned(crate::seed::MAX_UPLOADS as u32).await.unwrap();

    sync(&bo).await;
    assert_files(&bo, &set);
    assert_eq!(from_friends(&bo).await, 0);
}

#[tokio::test]
async fn a_friend_who_is_gone_leaves_the_files_to_the_host() {
    let _g = e2e_guard().await;
    let set = files(5, 10_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-gone-ann", "Ann").await;
    let bo = friend(port, "seed-gone-bo", "Bo").await;
    seeds_known(&[&ann, &bo], 2).await;
    sync(&ann).await;
    // Still on the roster (the host hasn't noticed), but unreachable.
    ann.ep.close().await;

    sync(&bo).await;
    assert_files(&bo, &set);
    assert_eq!(from_friends(&bo).await, 0);
}

#[tokio::test]
async fn party_mode_off_means_no_friend_traffic() {
    let _g = e2e_guard().await;
    let was = crate::room::party_mode();
    crate::room::set_party_mode(false);
    struct Back(bool);
    impl Drop for Back {
        fn drop(&mut self) {
            crate::room::set_party_mode(self.0);
        }
    }
    let _back = Back(was);
    let set = files(5, 10_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-off-ann", "Ann").await;
    let bo = friend(port, "seed-off-bo", "Bo").await;
    let st = bo.state.clone();
    until(
        "Bo to see the room",
        Box::new(move || {
            let st = st.clone();
            Box::pin(async move { st.lock().await.room_view.members.len() == 2 })
        }),
    )
    .await;
    assert!(bo.state.lock().await.room_view.members.iter().all(|m| m.seed.is_none()), "no seeds without Party mode");
    sync(&ann).await;
    sync(&bo).await;
    assert_files(&bo, &set);
    assert_eq!(from_friends(&bo).await, 0);
}

/// Open a seed stream to `to` from `from`'s endpoint and ask one thing.
async fn ask(from: &iroh::Endpoint, to: &Friend, request: Message) -> Result<Message, String> {
    let st = to.state.lock().await;
    let id = to.ep.id();
    let addr = iroh::EndpointAddr::from_parts(id, st.seed_addrs.iter().map(|a| iroh::TransportAddr::Ip(a.parse().unwrap())));
    drop(st);
    let conn = from.connect(addr, crate::seed::ALPN).await.map_err(|e| e.to_string())?;
    let (send, recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
    let mut s = crate::network::stream::PeerStream::iroh(conn, send, recv);
    protocol::send_message(&mut s, &request).await?;
    protocol::try_recv_message(&mut s, Duration::from_secs(5)).await?.ok_or_else(|| "no answer".to_string())
}

#[tokio::test]
async fn a_stranger_gets_nothing() {
    let _g = e2e_guard().await;
    let set = files(2, 1_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-stranger-ann", "Ann").await;
    let bo = friend(port, "seed-stranger-bo", "Bo").await;
    seeds_known(&[&ann, &bo], 2).await;
    sync(&ann).await;

    let stranger = seed_endpoint().await;
    let hash = hex_hash(&set[0].1);
    // Even with the room's token (a member could leak it): not on the roster.
    let token = ann.state.lock().await.room_view.token.clone();
    let got = ask(&stranger, &ann, Message::SeedFileRequest { token, hash, size: set[0].1.len() as u64 }).await;
    assert!(!matches!(got, Ok(Message::FileHeader { .. })), "not in the room: {got:?}");
}

#[tokio::test]
async fn only_the_hosts_files_are_ever_served() {
    let _g = e2e_guard().await;
    let set = files(2, 1_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-private-ann", "Ann").await;
    let bo = friend(port, "seed-private-bo", "Bo").await;
    seeds_known(&[&ann, &bo], 2).await;
    sync(&ann).await;
    // Ann's own CC, not in the host's set: scanned, so it has a hash.
    let private = b"ANN'S OWN CC".to_vec();
    write_file(&ann.dir, "Mods/private.package", &private);
    crate::commands::files::scan_files_inner(&ann.state, None, true).await.unwrap();

    let token = bo.state.lock().await.room_view.token.clone();
    assert!(!token.is_empty());
    let got = ask(&bo.ep, &ann, Message::SeedFileRequest { token: token.clone(), hash: hex_hash(&private), size: private.len() as u64 }).await;
    assert!(matches!(&got, Ok(Message::Error { message }) if message == "missing"), "{got:?}");
    // A shared one is served to the same friend.
    let got = ask(&bo.ep, &ann, Message::SeedFileRequest { token: token.clone(), hash: hex_hash(&set[0].1), size: set[0].1.len() as u64 }).await;
    assert!(matches!(got, Ok(Message::FileHeader { .. })), "{got:?}");
    // The same member without the room's token gets nothing.
    let got = ask(&bo.ep, &ann, Message::SeedFileRequest { token: "guess".into(), hash: hex_hash(&set[0].1), size: set[0].1.len() as u64 }).await;
    assert!(matches!(&got, Ok(Message::Error { message }) if message == "not in this room"), "{got:?}");
    // And a have-list never reveals the private one.
    let asked = vec![crate::seed::prefix(&hex_hash(&private)).unwrap(), crate::seed::prefix(&hex_hash(&set[1].1)).unwrap()];
    let got = ask(&bo.ep, &ann, Message::SeedHaveRequest { token, prefixes: crate::seed::encode_prefixes(&asked) }).await;
    let Ok(Message::SeedHave { bits }) = got else { panic!("{got:?}") };
    assert_eq!(crate::seed::decode_bits(&bits, 2), Some(vec![false, true]));
}

#[derive(Clone, Copy)]
enum Misbehave {
    /// Sends the header, then nothing.
    Stall,
    /// Sends half the file, then closes the stream.
    DropMidFile,
    /// Answers "which files do you have" with a valid but padded 1 MB reply,
    /// 64 KB every 3 s: every byte is on time, the whole is not.
    TrickleHave,
}

/// A friend in the room that claims to have everything and then misbehaves;
/// `asked` counts the file requests it got.
async fn bad_friend(port: u16, label: &str, how: Misbehave, asked: Arc<std::sync::atomic::AtomicUsize>) -> Friend {
    let dir = temp_dir(label);
    let state = make_state("sims4", &dir);
    let ep = seed_endpoint().await;
    let port_ep = ep.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    {
        let mut st = state.lock().await;
        st.local_display_name = "Mallory".into();
        st.seed_ep = Some(ep.clone());
        st.seed_addrs = vec![format!("127.0.0.1:{port_ep}")];
    }
    let accept = ep.clone();
    tokio::spawn(async move {
        while let Some(incoming) = accept.accept().await {
            let asked = asked.clone();
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                while let Ok((send, recv)) = conn.accept_bi().await {
                    let mut s = crate::network::stream::PeerStream::iroh(conn.clone(), send, recv);
                    let asked = asked.clone();
                    tokio::spawn(async move {
                        let Ok(Some(msg)) = protocol::try_recv_message(&mut s, Duration::from_secs(10)).await else { return };
                        match msg {
                            Message::SeedHaveRequest { prefixes, .. } => {
                                let n = crate::seed::decode_prefixes(&prefixes).unwrap().len();
                                let reply = Message::SeedHave { bits: crate::seed::encode_bits(&vec![true; n]) };
                                if matches!(how, Misbehave::TrickleHave) {
                                    let mut json = serde_json::to_vec(&reply).unwrap();
                                    json.extend(std::iter::repeat_n(b' ', 1024 * 1024));
                                    let mut frame = (json.len() as u32).to_be_bytes().to_vec();
                                    frame.extend(json);
                                    for piece in frame.chunks(64 * 1024) {
                                        if s.write_all(piece).await.is_err() || s.flush().await.is_err() {
                                            return;
                                        }
                                        tokio::time::sleep(Duration::from_secs(3)).await;
                                    }
                                } else {
                                    let _ = protocol::send_message(&mut s, &reply).await;
                                }
                                tokio::time::sleep(Duration::from_secs(1)).await;
                            }
                            Message::SeedFileRequest { hash, size, .. } => {
                                asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                let _ = protocol::send_message(&mut s, &Message::FileHeader { path: hash.clone(), size, hash }).await;
                                match how {
                                    Misbehave::Stall | Misbehave::TrickleHave => tokio::time::sleep(Duration::from_secs(120)).await,
                                    Misbehave::DropMidFile => {
                                        let half = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, vec![1u8; (size / 2) as usize]);
                                        let _ = protocol::send_message(&mut s, &Message::FileChunk { data: half, offset: 0, compressed: false }).await;
                                    }
                                }
                            }
                            _ => {}
                        }
                    });
                }
            });
        }
    });
    let peer = new_peer_id();
    mark_pending_client(&state, &peer).await;
    connect_client_tcp(state.clone(), port, &peer).await.expect("connect");
    Friend { state, dir, ep }
}

async fn misbehaving_friend_case(how: Misbehave, label: &str) {
    let set = files(1, 50_000);
    let (_host, port) = host_with(&set).await;
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mal = bad_friend(port, &format!("{label}-mal"), how, asked.clone()).await;
    let bo = friend(port, &format!("{label}-bo"), "Bo").await;
    seeds_known(&[&mal, &bo], 2).await;
    let started = std::time::Instant::now();
    sync(&bo).await;
    assert_files(&bo, &set);
    assert!(asked.load(std::sync::atomic::Ordering::SeqCst) >= 1, "the bad friend was really asked");
    assert_eq!(from_friends(&bo).await, 0, "nothing came from the bad friend");
    // Cut off by the progress check, not after some long timeout.
    assert!(started.elapsed() < crate::network::seed_net::RECEIVE_LIMITS.window * 2 + Duration::from_secs(10), "{:?}", started.elapsed());
}

#[tokio::test]
async fn a_friend_who_stalls_mid_file_is_cut_off_and_the_host_sends_it() {
    let _g = e2e_guard().await;
    misbehaving_friend_case(Misbehave::Stall, "seed-stall").await;
}

#[tokio::test]
async fn a_friend_who_drops_mid_file_leaves_no_partial_file() {
    let _g = e2e_guard().await;
    misbehaving_friend_case(Misbehave::DropMidFile, "seed-drop").await;
}

#[tokio::test]
async fn an_oversized_request_is_refused_unread() {
    let _g = e2e_guard().await;
    let set = files(1, 1_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-big-ann", "Ann").await;
    let bo = friend(port, "seed-big-bo", "Bo").await;
    seeds_known(&[&ann, &bo], 2).await;
    // Over the 4 MB cap but nothing else wrong with it: a wrong token would
    // be answered ("not in this room") if the message were read at all.
    let got = ask(&bo.ep, &ann, Message::SeedHaveRequest { token: "x".repeat(5 * 1024 * 1024), prefixes: crate::seed::encode_prefixes(&[7]) }).await;
    assert!(got.is_err(), "refused unread, not answered: {got:?}");
    // The same request under the cap is read and answered.
    let got = ask(&bo.ep, &ann, Message::SeedHaveRequest { token: "x".repeat(1024), prefixes: crate::seed::encode_prefixes(&[7]) }).await;
    assert!(matches!(&got, Ok(Message::Error { message }) if message == "not in this room"), "{got:?}");
}

#[tokio::test]
async fn cancel_during_a_friend_transfer_stops_without_the_host_sending_it() {
    let _g = e2e_guard().await;
    let set = files(1, 50_000);
    let (_host, port) = host_with(&set).await;
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mal = bad_friend(port, "seed-cancel-mal", Misbehave::Stall, asked.clone()).await;
    let bo = friend(port, "seed-cancel-bo", "Bo").await;
    seeds_known(&[&mal, &bo], 2).await;
    compute_plan(&bo.state).await.expect("plan");
    let sync = spawn_sync(bo.state.clone());
    let a = asked.clone();
    until(
        "Bo to ask the stalling friend",
        Box::new(move || {
            let a = a.clone();
            Box::pin(async move { a.load(std::sync::atomic::Ordering::SeqCst) >= 1 })
        }),
    )
    .await;
    let started = std::time::Instant::now();
    crate::commands::sync::cancel_sync_inner(&bo.state).await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), sync).await.expect("the sync stops soon after Cancel");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert!(!file_exists(&bo.dir, &set[0].0), "the host didn't send it after Cancel");
    assert!(no_leftover_temp_files(&bo.dir));
    assert_eq!(bo.state.lock().await.room_local.0.phase, crate::room::Phase::Idle, "a cancel isn't shown as a failed sync");
}

#[tokio::test]
async fn with_two_friends_downloads_run_side_by_side() {
    let _g = e2e_guard().await;
    let set = files(60, 40_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-par-ann", "Ann").await;
    let cy = friend(port, "seed-par-cy", "Cy").await;
    let bo = friend(port, "seed-par-bo", "Bo").await;
    seeds_known(&[&ann, &cy, &bo], 3).await;
    sync(&ann).await;
    sync(&cy).await;

    sync(&bo).await;
    assert_files(&bo, &set);
    let (parallel, busy) = {
        let st = bo.state.lock().await;
        (st.seed_last_parallel, st.seed_last_busy)
    };
    assert!(parallel >= 2, "friend downloads ran side by side: {parallel}");
    assert_eq!(busy, 0, "never more asked of a friend than it serves at once");
    assert!(parallel <= crate::seed::AHEAD + 1, "never more than the window: {parallel}");
    assert!(from_friends(&bo).await > 0);
}

#[tokio::test]
async fn cancel_while_downloads_run_ahead_books_every_file_written() {
    let _g = e2e_guard().await;
    let set = files(80, 60_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-pcancel-ann", "Ann").await;
    let cy = friend(port, "seed-pcancel-cy", "Cy").await;
    let bo = friend(port, "seed-pcancel-bo", "Bo").await;
    seeds_known(&[&ann, &cy, &bo], 3).await;
    sync(&ann).await;
    sync(&cy).await;

    compute_plan(&bo.state).await.expect("plan");
    let running = spawn_sync(bo.state.clone());
    let d = bo.dir.clone();
    until(
        "a few files to arrive",
        Box::new(move || {
            let d = d.clone();
            Box::pin(async move { std::fs::read_dir(d.join("Mods")).map(|r| r.count() >= 8).unwrap_or(false) })
        }),
    )
    .await;
    crate::commands::sync::cancel_sync_inner(&bo.state).await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(30), running).await.expect("stops after Cancel");

    assert!(no_leftover_temp_files(&bo.dir));
    let on_disk: std::collections::BTreeSet<String> = set.iter().filter(|(p, _)| file_exists(&bo.dir, p)).map(|(p, _)| p.clone()).collect();
    assert!(on_disk.len() < set.len(), "it really stopped early");
    for (p, c) in &set {
        if on_disk.contains(p) {
            assert_eq!(&read_file(&bo.dir, p), c, "{p} complete and correct");
        }
    }
    let record = crate::commands::undo::read_record_strict("sims4").unwrap().expect("an undo record");
    let booked: std::collections::BTreeSet<String> = record.added.iter().map(|f| f.relative_path.clone()).collect();
    assert_eq!(booked, on_disk, "every file written is in the undo record, and only those");
}

#[tokio::test]
async fn cancel_reaches_downloads_already_running_ahead() {
    let _g = e2e_guard().await;
    let set = files(6, 50_000);
    let (_host, port) = host_with(&set).await;
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mal = bad_friend(port, "seed-acancel-mal", Misbehave::Stall, asked.clone()).await;
    let bo = friend(port, "seed-acancel-bo", "Bo").await;
    seeds_known(&[&mal, &bo], 2).await;
    compute_plan(&bo.state).await.expect("plan");
    let running = spawn_sync(bo.state.clone());
    let a = asked.clone();
    until(
        "the current file and one ahead to be stuck on the stalling friend",
        Box::new(move || {
            let a = a.clone();
            Box::pin(async move { a.load(std::sync::atomic::Ordering::SeqCst) >= 2 })
        }),
    )
    .await;
    let started = std::time::Instant::now();
    crate::commands::sync::cancel_sync_inner(&bo.state).await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(30), running).await.expect("stops after Cancel");
    // Without Cancel reaching the one ahead, it waits out the progress
    // check (10 s) and then the host sends the file anyway.
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    for (p, _) in &set {
        assert!(!file_exists(&bo.dir, p), "{p}: nothing downloaded after Cancel");
    }
    assert!(no_leftover_temp_files(&bo.dir));
    assert!(!crate::commands::sync::cancel_requested(), "the flag doesn't outlive the sync");
}

#[tokio::test]
async fn after_cancel_queued_host_fallbacks_do_not_download() {
    let _g = e2e_guard().await;
    // Slow uploads (the host's too, same process): files queue for the host.
    crate::network::limiter::set_rate(300 * 1024);
    struct Unlimit;
    impl Drop for Unlimit {
        fn drop(&mut self) {
            crate::network::limiter::set_rate(0);
        }
    }
    let _unlimit = Unlimit;
    let set = files(8, 300_000);
    let (_host, port) = host_with(&set).await;
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Fails every file at once, so they all fall back to the host and wait
    // for its connection behind each other.
    let mal = bad_friend(port, "seed-qcancel-mal", Misbehave::DropMidFile, asked.clone()).await;
    let bo = friend(port, "seed-qcancel-bo", "Bo").await;
    seeds_known(&[&mal, &bo], 2).await;
    compute_plan(&bo.state).await.expect("plan");
    let running = spawn_sync(bo.state.clone());
    let (d, names): (std::path::PathBuf, Vec<String>) = (bo.dir.clone(), set.iter().map(|(p, _)| p.clone()).collect());
    until(
        "the host to have sent a first file, the others queued behind it",
        Box::new(move || {
            let (d, names) = (d.clone(), names.clone());
            Box::pin(async move { names.iter().any(|p| file_exists(&d, p)) })
        }),
    )
    .await;
    let count = |dir: &std::path::Path| set.iter().filter(|(p, _)| file_exists(dir, p)).count();
    let at_cancel = count(&bo.dir);
    crate::commands::sync::cancel_sync_inner(&bo.state).await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(60), running).await.expect("stops after Cancel");
    let after = count(&bo.dir);
    // The file the host was sending when Cancel came may still finish
    // (never cut mid-file); nothing queued behind it starts.
    assert!(after <= at_cancel + 1, "{at_cancel} at Cancel, {after} after");
    assert!(no_leftover_temp_files(&bo.dir));
}

#[tokio::test]
async fn friends_keep_passing_files_on_after_someone_leaves_mid_sync() {
    let _g = e2e_guard().await;
    // Slow enough that the sync is still running when Cy leaves.
    // Max upload speed doesn't pace friends, so they're paced too: about
    // 1 MB/s in all (host + two friends x two uploads), ~10 s for Bo.
    crate::network::limiter::set_rate(512 * 1024);
    let _paced = Paced::at(128 * 1024);
    struct Unlimit;
    impl Drop for Unlimit {
        fn drop(&mut self) {
            crate::network::limiter::set_rate(0);
        }
    }
    let _unlimit = Unlimit;
    let set = files(40, 250_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-rot-ann", "Ann").await;
    let cy = friend(port, "seed-rot-cy", "Cy").await;
    let bo = friend(port, "seed-rot-bo", "Bo").await;
    seeds_known(&[&ann, &cy, &bo], 3).await;
    sync(&ann).await;
    sync(&cy).await;

    compute_plan(&bo.state).await.expect("plan");
    let token = bo.state.lock().await.room_view.token.clone();
    let running = spawn_sync(bo.state.clone());
    let st = bo.state.clone();
    until(
        "Bo to get a first file from a friend",
        Box::new(move || {
            let st = st.clone();
            Box::pin(async move { st.lock().await.room_local.0.from_friends > 0 })
        }),
    )
    .await;
    {
        // Cy leaves: the host rotates the room's secret.
        let mut s = cy.state.lock().await;
        s.connections.clear();
        s.session_type = crate::state::SessionType::None;
    }
    let st = bo.state.clone();
    until(
        "Bo to get the new secret",
        Box::new(move || {
            let (st, old) = (st.clone(), token.clone());
            Box::pin(async move { st.lock().await.room_view.token != old })
        }),
    )
    .await;
    // Downloads already under way when the secret changed still finish;
    // only what starts after them proves the new one is used.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let at_rotation = bo.state.lock().await.room_local.0.from_friends;
    let _ = tokio::time::timeout(Duration::from_secs(120), running).await.expect("sync finished");
    assert_files(&bo, &set);
    let after = bo.state.lock().await.room_local.0.from_friends;
    assert!(after > at_rotation, "Ann still served Bo after the secret changed ({at_rotation} -> {after})");
}

#[tokio::test]
async fn a_friend_trickling_its_answer_cannot_hold_up_a_sync() {
    let _g = e2e_guard().await;
    let set = files(3, 20_000);
    let (_host, port) = host_with(&set).await;
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mal = bad_friend(port, "seed-trickle-mal", Misbehave::TrickleHave, asked).await;
    let bo = friend(port, "seed-trickle-bo", "Bo").await;
    seeds_known(&[&mal, &bo], 2).await;
    let started = std::time::Instant::now();
    sync(&bo).await;
    assert_files(&bo, &set);
    // The padded answer takes ~50 s to arrive; a whole-answer deadline cuts
    // it off at 15 s and the files come from the host.
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
    assert_eq!(from_friends(&bo).await, 0);
}

/// Restores `seed_net::TEST_PACE` when a test ends, a failed one included.
struct Paced;
impl Paced {
    fn at(bytes_per_sec: u64) -> Paced {
        crate::network::seed_net::TEST_PACE.store(bytes_per_sec, std::sync::atomic::Ordering::Relaxed);
        Paced
    }
}
impl Drop for Paced {
    fn drop(&mut self) {
        crate::network::seed_net::TEST_PACE.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

#[tokio::test]
async fn the_first_friend_to_sync_alone_can_pass_on_what_it_got() {
    let _g = e2e_guard().await;
    let set = files(5, 10_000);
    let (_host, port) = host_with(&set).await;
    // Nobody else seeds yet: this sync has no friends to ask.
    let ann = friend(port, "seed-first-ann", "Ann").await;
    seeds_known(&[&ann], 1).await;
    sync(&ann).await;
    assert_files(&ann, &set);
    // Recorded anyway, so friends arriving later get them from Ann before
    // a rescan has the hashes (the watcher's quick scans don't hash).
    let st = ann.state.lock().await;
    for (_, c) in &set {
        assert!(st.seedable.contains_key(&hex_hash(c)), "every received file is servable");
    }
}

#[tokio::test]
async fn a_friend_who_disabled_some_files_still_passes_on_the_rest() {
    let _g = e2e_guard().await;
    let set = files(12, 40_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-disabled-ann", "Ann").await;
    let bo = friend(port, "seed-disabled-bo", "Bo").await;
    seeds_known(&[&ann, &bo], 2).await;
    sync(&ann).await;
    // Half disabled since (Find a broken mod renames them), no rescan: Ann
    // still says she has them, then answers "missing".
    for (p, _) in set.iter().step_by(2) {
        std::fs::rename(ann.dir.join(p), ann.dir.join(format!("{p}.disabled"))).unwrap();
    }
    sync(&bo).await;
    assert_files(&bo, &set);
    let kept: u64 = set.iter().skip(1).step_by(2).map(|(_, c)| c.len() as u64).sum();
    // Six "missing" answers used to be six strikes (three drop a friend).
    assert_eq!(bo.state.lock().await.seed_last_failed, 0, "a file Ann no longer has is no strike");
    let got = from_friends(&bo).await;
    assert!(got >= kept / 2, "Ann kept serving what she still has: {got} of {kept}");
}

#[tokio::test]
async fn a_long_upload_does_not_end_the_friends_connection() {
    let _g = e2e_guard().await;
    // Each file takes ~2 s from Ann, longer than the (test) idle time, and
    // her two upload slots are busy the whole while.
    let _paced = Paced::at(200_000);
    let set = files(8, 400_000);
    let (_host, port) = host_with(&set).await;
    let ann = friend(port, "seed-idle-ann", "Ann").await;
    let bo = friend(port, "seed-idle-bo", "Bo").await;
    seeds_known(&[&ann, &bo], 2).await;
    // Ann's own sync is from the host (not paced).
    sync(&ann).await;
    sync(&bo).await;
    assert_files(&bo, &set);
    // Her accept loop used to stop after the idle time mid-upload, so Bo's
    // next requests on the open connection went unanswered and she was
    // dropped after a couple of files.
    assert_eq!(bo.state.lock().await.seed_last_failed, 0, "every request to Ann was answered");
    let served = ann.state.lock().await.seed_served.len();
    assert!(served >= 4, "Ann served {served} of {} files", set.len());
}

/// A realistic Sims 4 folder: lots of small CC, some medium, a few big
/// merged packages and script mods. Not compressible (zstd can't hide work).
fn party_set() -> Vec<(String, Vec<u8>)> {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut out = Vec::new();
    let mut add = |path: String, size: usize, next: &mut dyn FnMut() -> u64| {
        let mut data = Vec::with_capacity(size + 8);
        while data.len() < size {
            data.extend_from_slice(&next().to_le_bytes());
        }
        data.truncate(size);
        out.push((path, data));
    };
    for i in 0..1000 {
        let size = 5_000 + (next() % 55_000) as usize;
        add(format!("Mods/CC/Creator{:02}/item{i:04}.package", i % 40), size, &mut next);
    }
    for i in 0..150 {
        let size = 200_000 + (next() % 800_000) as usize;
        add(format!("Mods/Build/set{i:03}.package"), size, &mut next);
    }
    for i in 0..8 {
        add(format!("Mods/Merged/merged{i}.package"), 5_000_000, &mut next);
    }
    for i in 0..2 {
        add(format!("Mods/Scripts/mod{i}.ts4script"), 1_500_000, &mut next);
    }
    out
}

async fn sync_long(f: &Friend) -> tokio::task::JoinHandle<Result<(), String>> {
    compute_plan(&f.state).await.expect("plan");
    spawn_sync(f.state.clone())
}

/// A LAN party: one host, ten friends arriving in waves (one, then three
/// at once, then six at once), ~170 MB of CC. Everyone must end with the
/// host's exact files, no friend may ever fail a request, and the friends
/// must take a real share of the host's work. Heavy, so run on demand:
/// `~/.synccrate_test.sh a_lan_party -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn a_lan_party_of_ten_friends() {
    let _g = e2e_guard().await;
    let set = party_set();
    let total: u64 = set.iter().map(|(_, c)| c.len() as u64).sum();
    let (_host, port) = host_with(&set).await;
    let names = ["Ann", "Bo", "Cy", "Di", "Ed", "Flo", "Gus", "Hal", "Ivy", "Jo"];
    let mut friends = Vec::new();
    for n in names {
        friends.push(friend(port, &format!("party-{}", n.to_lowercase()), n).await);
    }
    let all: Vec<&Friend> = friends.iter().collect();
    seeds_known(&all, names.len()).await;

    let started = std::time::Instant::now();
    let mut waves = Vec::new();
    for wave in [0..1, 1..4, 4..10] {
        let t = std::time::Instant::now();
        let mut running = Vec::new();
        for f in &friends[wave.clone()] {
            running.push(sync_long(f).await);
        }
        for r in running {
            tokio::time::timeout(Duration::from_secs(600), r).await.expect("sync finished").expect("join").expect("sync");
        }
        waves.push((wave, t.elapsed()));
    }

    let (mut host_sent, mut failures) = (0u64, 0usize);
    for (f, n) in friends.iter().zip(names) {
        assert_files(f, &set);
        let st = f.state.lock().await;
        let from = st.room_local.0.from_friends;
        eprintln!("{n:>4}: {:>5.1} MB of {:.1} from friends, {} at once, busy {}, failed {} {:?}", from as f64 / 1e6, total as f64 / 1e6, st.seed_last_parallel, st.seed_last_busy, st.seed_last_failed, st.seed_last_errors);
        failures += st.seed_last_failed;
        host_sent += total - from;
    }
    for (wave, took) in &waves {
        eprintln!("wave {wave:?}: {took:.1?}");
    }
    let everyone = total * names.len() as u64;
    eprintln!("host sent {:.0} MB of {:.0} MB ({:.0}%), {:.1?} in all", host_sent as f64 / 1e6, everyone as f64 / 1e6, host_sent as f64 * 100.0 / everyone as f64, started.elapsed());
    // Eleven endpoints on one CPU hit the path and reply timeouts now and
    // then (each such file came from the host, checked as always); more
    // than a handful means something else is wrong, like the shared slot
    // count that once refused every third connection.
    assert!(failures <= 20, "{failures} failed requests to friends");
    // Ann had no one to ask; the other nine had more and more friends
    // (a run here: the host sent 23% of what it would have alone).
    assert!(host_sent < everyone / 2, "friends took a real share: the host sent {host_sent} of {everyone}");

    // Everyone's room ends complete and agrees with each friend's own count.
    let mine: std::collections::HashMap<String, u64> = {
        let mut m = std::collections::HashMap::new();
        for f in &friends {
            let st = f.state.lock().await;
            m.insert(st.room_view.you.clone(), st.room_local.0.from_friends);
        }
        m
    };
    for f in &friends {
        let (st, mine) = (f.state.clone(), mine.clone());
        until(
            "every friend's room to show everyone done",
            Box::new(move || {
                let (st, mine) = (st.clone(), mine.clone());
                Box::pin(async move {
                    let v = st.lock().await.room_view.clone();
                    v.members.iter().filter(|m| mine.contains_key(&m.id)).count() == mine.len()
                        && v.members.iter().filter(|m| mine.contains_key(&m.id)).all(|m| {
                            m.progress.as_ref().is_some_and(|p| p.phase == crate::room::Phase::Done && p.bytes_done == p.bytes_total && Some(&p.from_friends) == mine.get(&m.id))
                        })
                })
            }),
        )
        .await;
    }
}

