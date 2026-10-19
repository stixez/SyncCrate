//! End-to-end: a friend's Tray item uses CC only the host has; the host's
//! CC index says which package, and only that package downloads.

use crate::commands::tray_gallery::{check_tray_cc_inner, plan_tray_cc_inner, HostCc};
use crate::sims_package::{tests::package, T_CASP, T_OBJD};
use crate::sims_tray::tests::{encode_varint, trayitem};
use crate::testutil::*;
use std::collections::HashMap;

const HAIR: u64 = 0x8A12_3456_789A_BCDE;
const SOFA: u64 = 0x0852_54E6_CDD8_C3DA;
const ITEM: &str = "0x00051726df2f021c";

/// A household whose Sim wears `HAIR`, on a lot with `SOFA` packed raw.
fn write_household(dir: &std::path::Path) {
    write_file(dir, &format!("Tray/0x00000001!{ITEM}.trayitem"), &trayitem(1, "Carter", ""));
    let mut data = vec![2, 0, 0, 0, 0x20];
    encode_varint(HAIR, &mut data);
    data.extend(SOFA.to_le_bytes());
    write_file(dir, &format!("Tray/0x00000000!{ITEM}.householdbinary"), &data);
}

#[tokio::test]
async fn tray_item_gets_only_the_missing_cc_from_the_host_tcp() {
    let _g = e2e_guard().await;
    let host_dir = temp_dir("traycc-host");
    let client_dir = temp_dir("traycc-client");
    let hair = package(&[(T_CASP, HAIR, vec![1; 64], false)]);
    write_file(&host_dir, "Mods/Creator/hair.package", &hair);
    write_file(&host_dir, "Mods/unrelated.package", &package(&[(T_CASP, 0x9000_0000_0000_0001, vec![2; 64], false)]));
    write_file(&host_dir, "Mods/sofa.package", &package(&[(T_OBJD, SOFA, vec![3; 64], false)]));
    write_file(&client_dir, "Mods/my_sofa.package", &package(&[(T_OBJD, SOFA, vec![3; 64], false)]));
    write_household(&client_dir);

    let host_state = make_state("sims4", &host_dir);
    set_host(&host_state, "Host").await;
    crate::commands::files::scan_files_inner(&host_state, None, true).await.unwrap();
    let port = start_tcp_host(host_state.clone()).await;
    let client_state = make_state("sims4", &client_dir);
    crate::commands::files::scan_files_inner(&client_state, None, true).await.unwrap();
    let peer_id = new_peer_id();
    mark_pending_client(&client_state, &peer_id).await;
    connect_client_tcp(client_state.clone(), port, &peer_id).await.expect("connect");

    let report = check_tray_cc_inner(&client_state, None, false).await.expect("check");
    assert_eq!(report.host, HostCc::Checked { files: 3 });
    assert_eq!(report.items.len(), 1);
    let item = &report.items[0];
    assert_eq!(item.used.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(), ["Mods/my_sofa.package"]);
    assert_eq!(item.from_host, ["Mods/Creator/hair.package"], "the sofa is here already under another name");

    plan_tray_cc_inner(&client_state, vec![item.key.clone()], None).await.expect("plan");
    run_sync_now(&client_state).await.expect("sync");
    assert_eq!(read_file(&client_dir, "Mods/Creator/hair.package"), hair);
    assert!(!file_exists(&client_dir, "Mods/unrelated.package") && !file_exists(&client_dir, "Mods/sofa.package"));
    assert!(no_leftover_temp_files(&client_dir));

    crate::commands::files::scan_files_inner(&client_state, None, true).await.unwrap();
    let after = check_tray_cc_inner(&client_state, None, false).await.expect("check again");
    assert!(after.items[0].from_host.is_empty());
    assert_eq!(after.items[0].used.len(), 2);
}

#[tokio::test]
async fn an_older_host_is_reported_not_asked_tcp() {
    let _g = e2e_guard().await;
    let client_dir = temp_dir("traycc-old");
    write_household(&client_dir);
    let port = start_fake_old_host_tcp(HashMap::new(), Some("sims4".into())).await;
    let client_state = make_state("sims4", &client_dir);
    crate::commands::files::scan_files_inner(&client_state, None, true).await.unwrap();
    let peer_id = new_peer_id();
    mark_pending_client(&client_state, &peer_id).await;
    connect_client_tcp(client_state.clone(), port, &peer_id).await.expect("connect");

    let report = check_tray_cc_inner(&client_state, None, false).await.expect("check");
    assert_eq!(report.host, HostCc::Unsupported);
    assert!(report.items[0].from_host.is_empty() && report.items[0].used.is_empty());
}

#[tokio::test]
async fn cc_the_host_adds_after_you_join_is_still_planned_tcp() {
    let _g = e2e_guard().await;
    let host_dir = temp_dir("traycc-late-host");
    let client_dir = temp_dir("traycc-late-client");
    write_file(&host_dir, "Mods/unrelated.package", &package(&[(T_CASP, 0x9000_0000_0000_0001, vec![2; 64], false)]));
    write_household(&client_dir);

    let host_state = make_state("sims4", &host_dir);
    set_host(&host_state, "Host").await;
    crate::commands::files::scan_files_inner(&host_state, None, true).await.unwrap();
    let port = start_tcp_host(host_state.clone()).await;
    let client_state = make_state("sims4", &client_dir);
    crate::commands::files::scan_files_inner(&client_state, None, true).await.unwrap();
    let peer_id = new_peer_id();
    mark_pending_client(&client_state, &peer_id).await;
    connect_client_tcp(client_state.clone(), port, &peer_id).await.expect("connect");
    let first = check_tray_cc_inner(&client_state, None, false).await.expect("check");
    assert!(first.items[0].from_host.is_empty());

    let hair = package(&[(T_CASP, HAIR, vec![1; 64], false)]);
    write_file(&host_dir, "Mods/hair.package", &hair);
    crate::commands::files::scan_files_inner(&host_state, None, true).await.unwrap();
    let again = check_tray_cc_inner(&client_state, None, true).await.expect("check again");
    assert_eq!(again.items[0].from_host, ["Mods/hair.package"]);

    let plan = plan_tray_cc_inner(&client_state, vec![again.items[0].key.clone()], None).await.expect("plan");
    assert_eq!(plan.actions.len(), 1, "planned from a fresh host file list");
    run_sync_now(&client_state).await.expect("sync");
    assert_eq!(read_file(&client_dir, "Mods/hair.package"), hair);
}

#[tokio::test]
async fn a_host_still_reading_its_packages_answers_later_without_holding_the_stream_tcp() {
    let _g = e2e_guard().await;
    // Every first request finds the list "not ready"; the friend asks again.
    crate::commands::tray_gallery::set_ready_wait_ms(0);
    crate::network::transfer::set_cc_retry_ms(100);
    struct Back;
    impl Drop for Back {
        fn drop(&mut self) {
            crate::commands::tray_gallery::set_ready_wait_ms(2_000);
            crate::network::transfer::set_cc_retry_ms(3_000);
        }
    }
    let _back = Back;
    let host_dir = temp_dir("traycc-pending-host");
    let client_dir = temp_dir("traycc-pending-client");
    write_file(&host_dir, "Mods/hair.package", &package(&[(T_CASP, HAIR, vec![1; 64], false)]));
    write_household(&client_dir);
    let host_state = make_state("sims4", &host_dir);
    set_host(&host_state, "Host").await;
    crate::commands::files::scan_files_inner(&host_state, None, true).await.unwrap();
    let port = start_tcp_host(host_state.clone()).await;
    let client_state = make_state("sims4", &client_dir);
    crate::commands::files::scan_files_inner(&client_state, None, true).await.unwrap();
    let peer_id = new_peer_id();
    mark_pending_client(&client_state, &peer_id).await;
    connect_client_tcp(client_state.clone(), port, &peer_id).await.expect("connect");

    let report = check_tray_cc_inner(&client_state, None, false).await.expect("check");
    assert_eq!(report.host, HostCc::Checked { files: 1 });
    assert_eq!(report.items[0].from_host, ["Mods/hair.package"]);
}
