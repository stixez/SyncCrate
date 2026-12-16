mod chat;
mod commands;
mod compat;
mod crews;
mod event_sink;
mod game_install;
mod handoff;
mod network;
mod discord;
mod curseforge;
mod mod_meta;
mod sims_package;
mod sims_tray;
mod source_links;
mod mod_updates;
mod offers;
mod packs;
mod registry;
mod room;
mod seed;
mod state;
mod sync;
mod utils;
mod watcher;
mod window_state;

#[cfg(test)]
mod testutil;
#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod offers_e2e_tests;
#[cfg(test)]
mod security_e2e_tests;
#[cfg(test)]
mod crew_e2e_tests;
#[cfg(test)]
mod chat_e2e_tests;
#[cfg(test)]
mod history_e2e_tests;
#[cfg(test)]
mod stay_in_sync_e2e_tests;
#[cfg(test)]
mod handoff_e2e_tests;
#[cfg(test)]
mod extra_folders_e2e_tests;
#[cfg(test)]
mod source_links_e2e_tests;
#[cfg(test)]
mod tray_cc_e2e_tests;
#[cfg(test)]
mod room_e2e_tests;
#[cfg(test)]
mod seed_e2e_tests;

use state::AppState;
use std::sync::Arc;
use tauri::Manager;
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::TrayIconBuilder;
use tokio::sync::Mutex;

pub fn run() {
    env_logger::init();
    commands::system::wait_for_previous_instance();

    // Migrate config from old simshare dir if needed (before any config loads)
    utils::migrate_from_simshare();

    // Load game registry (embedded JSON, immutable after init)
    let game_registry = registry::load_registry();
    let registry_map = registry::build_registry_map(&game_registry);
    let legacy_map = registry::build_legacy_map(&game_registry);

    // Load saved config synchronously so paths are available immediately
    let saved_config = commands::files::load_game_config();
    // Saved paths are kept even when the folder is missing right now (e.g. a
    // game on an unplugged drive): dropping them let auto-detect put a leftover
    // Documents folder in their place, and that got saved over the custom path.
    // The UI flags missing folders instead (`get_unavailable_game_paths`).
    let mut saved = commands::files::SavedPaths::default();
    let mut keys: Vec<&String> = saved_config.game_paths.keys().collect();
    // Current ids before legacy enum names, so a stale legacy entry can't win.
    keys.sort_by_key(|k| !registry_map.contains_key(*k));
    for key in keys {
        if let Some(game_id) = registry::resolve_game_id(key, &registry_map, &legacy_map) {
            if !saved.paths.contains_key(&game_id) {
                if saved_config.user_set_paths.iter().any(|u| u == key || *u == game_id) {
                    saved.user_set.insert(game_id.clone());
                }
                saved.paths.insert(game_id, saved_config.game_paths[key].clone());
            }
        }
    }
    let mut game_paths = saved.paths.clone();
    let user_set: std::collections::HashMap<String, String> = saved
        .paths
        .iter()
        .filter(|(id, _)| saved.user_set.contains(*id))
        .map(|(id, p)| (id.clone(), p.clone()))
        .collect();
    // Keyed by current ids like the paths (a legacy id would never match).
    saved.extra = saved_config
        .extra_folders
        .iter()
        .filter_map(|(k, v)| Some((registry::resolve_game_id(k, &registry_map, &legacy_map)?, v.clone())))
        .collect();
    commands::files::set_saved_paths(saved);

    // Auto-detect games without a saved path, but only adopt a folder with
    // install evidence: leftover folders of uninstalled games were adopted
    // (and later got Mods/ Saves/ created in them).
    let install_ctx = game_install::InstallContext::build();
    for game_def in &game_registry.games {
        if game_def.auto_detect && !game_paths.contains_key(&game_def.id) {
            if let Some(path) = utils::detect_game_path_from_def(game_def) {
                if game_install::detect_installed(game_def, &install_ctx, Some(&path), None) {
                    game_paths.insert(game_def.id.clone(), path);
                }
            }
        }
    }

    // Content outside the game folders (Valheim worlds, Stardew saves): known
    // before anything resolves a path, not only after the first scan.
    for game_def in &game_registry.games {
        if let Some(path) = game_paths.get(&game_def.id) {
            commands::files::refresh_extra_roots(game_def, path);
        }
    }

    // A saved folder can still be a leftover (older versions saved detected
    // paths), so first-run picks (active game, default library) prefer games
    // with install evidence.
    let installed: std::collections::HashSet<String> = game_registry
        .games
        .iter()
        .filter(|g| {
            game_paths.get(&g.id).is_some_and(|p| {
                game_install::detect_installed(g, &install_ctx, Some(p.as_str()), user_set.get(&g.id).map(|s| s.as_str()))
            })
        })
        .map(|g| g.id.clone())
        .collect();

    // Restore saved active game, or pick first detected (installed first)
    let active_game = saved_config.active_game
        .and_then(|g| registry::resolve_game_id(&g, &registry_map, &legacy_map))
        .filter(|g| game_paths.contains_key(g))
        .unwrap_or_else(|| {
            // Prefer games roughly by popularity / install likelihood
            let priority = [
                "sims4", "minecraft_java", "wow_retail", "sims3",
                "stardew_valley", "valheim", "terraria", "cod4", "cod2", "cod1",
                "cs2", "gmod", "stronghold_crusader_hd", "stronghold_hd",
                "stronghold_crusader_2", "stronghold_2", "space_engineers",
                "trackmania2020", "tm2_stadium", "tmnf", "tmuf",
                "satisfactory", "dst", "conan_exiles", "torchlight2", "riftbreaker",
                "subnautica", "7daystodie", "kerbal_space_program",
                "wow_classic",
                "baldurs_gate_3", "cyberpunk2077", "fallout4", "witcher3",
                "lethal_company", "civilization_6", "stellaris", "hearts_of_iron_4",
                "starfield", "fallout_new_vegas", "crusader_kings_3", "tf2",
                "europa_universalis_4", "farming_simulator_25", "farming_simulator_22",
                "cities_skylines_2", "risk_of_rain_2", "beat_saber", "oblivion",
                "skyrim_le", "xcom2", "american_truck_simulator", "slay_the_spire",
                "hollow_knight", "oxygen_not_included", "victoria_3",
                "mount_blade_warband", "dont_starve", "vintage_story", "morrowind",
                "sims2", "warcraft3", "wow_classic_era", "wow_forever",
                "wow_wotlk", "wow_tbc", "wow_vanilla", "wow_custom",
            ];
            for g in &priority {
                if installed.contains(*g) {
                    return g.to_string();
                }
            }
            if let Some(g) = installed.iter().next() {
                return g.clone();
            }
            for g in &priority {
                if game_paths.contains_key(*g) {
                    return g.to_string();
                }
            }
            if let Some(g) = game_paths.keys().next() {
                return g.clone();
            }
            "sims4".to_string()
        });

    // Restore user library, or build default from installed games with paths
    let hidden_games: Vec<String> = saved_config
        .hidden_games
        .iter()
        .filter(|g| registry_map.contains_key(g.as_str()))
        .cloned()
        .collect();
    let user_library = if !saved_config.user_library.is_empty() {
        saved_config.user_library
    } else {
        installed.iter().cloned().collect()
    };

    let mut initial_state = AppState::default();
    if let Some(port) = commands::sync::read_sync_config().session_port.filter(|p| *p >= 1024) {
        initial_state.session_port = port;
    }
    initial_state.game_paths = game_paths;
    initial_state.active_game = active_game;
    initial_state.game_registry = game_registry;
    initial_state.user_library = user_library;
    initial_state.hidden_games = hidden_games;
    initial_state.local_node_id = Some(crews::node_id_hex(&network::iroh_net::local_id()));
    let crews_path = crews::store_path();
    match crews::load_store(&crews_path) {
        Ok(store) => {
            initial_state.crews = store;
            initial_state.crews_path = Some(crews_path);
        }
        // Keep running without crews rather than overwrite a newer app's file.
        Err(e) => log::warn!("{e}"),
    }
    let app_state = Arc::new(Mutex::new(initial_state));

    let mut builder = tauri::Builder::default();
    // Must be the first plugin. A second launch (clicked link, double-clicked
    // .scpack, or just the shortcut while hidden in the tray) hands its argv
    // to this instance and exits.
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
            commands::open_intent::handle_args(app, argv.into_iter().skip(1).collect(), Some(cwd.into()));
        }));
    }

    builder
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_notification::init())
        .manage(app_state)
        .manage(commands::open_intent::PendingIntents::default())
        .setup(|app| {
            // The window starts hidden (tauri.conf.json) and shows once it has
            // its saved size and place: it used to open at the default and jump.
            if let Some(w) = app.get_webview_window("main") {
                window_state::restore(&w);
                let _ = w.show();
            }
            // Set up tray icon
            let status = MenuItemBuilder::with_id("status", "Idle").enabled(false).build(app)?;
            let show = MenuItemBuilder::with_id("show", "Show SyncCrate").build(app)?;
            let leave = MenuItemBuilder::with_id("leave", "Disconnect").enabled(false).build(app)?;
            let copy_code = MenuItemBuilder::with_id("copy_code", "Copy join code").enabled(false).build(app)?;
            let quit = MenuItemBuilder::with_id("quit", "Quit").build(app)?;
            let menu = MenuBuilder::new(app)
                .item(&status)
                .separator()
                .item(&show)
                .item(&copy_code)
                .item(&leave)
                .separator()
                .item(&quit)
                .build()?;

            let tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().cloned().unwrap())
                .menu(&menu)
                .tooltip("SyncCrate")
                .on_menu_event(|app, event| {
                    match event.id().as_ref() {
                        "show" => {
                            if let Some(window) = app.get_webview_window("main") {
                                let _ = window.show();
                                let _ = window.set_focus();
                            }
                        }
                        "leave" => {
                            commands::tray::leave_session_from_tray(app);
                        }
                        "copy_code" => {
                            commands::tray::copy_join_code_from_tray(app);
                        }
                        "quit" => {
                            commands::tray::QUITTING.store(true, std::sync::atomic::Ordering::SeqCst);
                            app.exit(0);
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let tauri::tray::TrayIconEvent::DoubleClick { .. } = event {
                        let app = tray.app_handle();
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                })
                .build(app)?;

            let handle = app.handle().clone();
            let state: tauri::State<'_, Arc<Mutex<AppState>>> = app.state();
            let state_clone = state.inner().clone();

            app.manage(commands::tray::TrayHandles { tray, status, leave, copy_code });

            // Installers register the scheme; dev builds (and Linux AppImages,
            // which have no installer) need it at runtime. Release Windows
            // builds skip it so a portable copy can't steal the installed
            // app's registration.
            #[cfg(any(target_os = "linux", all(windows, debug_assertions)))]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                if let Err(e) = app.deep_link().register_all() {
                    log::warn!("Couldn't register the synccrate:// scheme: {e}");
                }
            }
            // Cold start on Windows/Linux: the link or .scpack path that
            // launched us is in argv. (macOS delivers it via RunEvent::Opened.)
            commands::open_intent::handle_args(
                app.handle(),
                std::env::args().skip(1).collect(),
                std::env::current_dir().ok(),
            );
            commands::tray::start_tray_status_updates(&handle, state_clone.clone());
            // Scheduled auto-backups (per game, checked every minute)
            commands::backup::spawn_scheduler(handle.clone(), state_clone.clone());

            // Async tasks: file watcher + pack detection
            tauri::async_runtime::spawn(async move {
                let app_state = state_clone.lock().await;
                let game_paths = app_state.game_paths.clone();
                let active_game = app_state.active_game.clone();
                let game_registry = app_state.game_registry.clone();
                drop(app_state);
                let ready_app = handle.clone();

                // Start file watcher for active game's content type folders
                let watcher_result = game_paths.get(&active_game).map(|base_path| {
                    let cts = game_registry.games.iter().find(|g| g.id == active_game).map(|d| d.content_types.as_slice()).unwrap_or_default();
                    watcher::file_watcher::start_watching(watcher::file_watcher::watch_spec(base_path, cts), handle)
                });

                // Auto-detect packs for all detected games (disk reads: off
                // the async workers).
                let paths_for_packs = game_paths.clone();
                let game_info_map = tauri::async_runtime::spawn_blocking(move || {
                    paths_for_packs
                        .iter()
                        .map(|(game_id, path)| (game_id.clone(), packs::detect_game_info(game_id, path)))
                        .collect::<std::collections::HashMap<_, _>>()
                })
                .await
                .unwrap_or_default();

                // Acquire lock only to update state
                let mut app_state = state_clone.lock().await;
                app_state.game_info = game_info_map;
                // Switching game (or its path) meanwhile started the right
                // watcher already; this one watches the old game's folders.
                let unchanged = app_state.active_game == active_game && app_state.game_paths.get(&active_game) == game_paths.get(&active_game);
                if let (Some(Ok(w)), true, true) = (watcher_result, unchanged, app_state.file_watcher.is_none()) {
                    app_state.file_watcher = Some(w);
                }
                drop(app_state);
                // The Dashboard asked for game info on mount, often before this
                // finished, and showed no packs until the next visit.
                let _ = tauri::Emitter::emit(&ready_app, "game-info-ready", ());
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            // Close-to-tray: hide the main window instead of quitting when the
            // setting is on. Tray "Quit" sets QUITTING and always exits.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if let Some(w) = window.app_handle().get_webview_window("main").filter(|_| window.label() == "main") {
                    window_state::save(&w);
                }
                if window.label() == "main"
                    && !commands::tray::QUITTING.load(std::sync::atomic::Ordering::SeqCst)
                    && commands::sync::read_sync_config().close_to_tray
                {
                    api.prevent_close();
                    let _ = window.hide();
                    // Looked like the app quit (while still hosting, even).
                    let _ = tauri::Emitter::emit(window.app_handle(), "hidden-to-tray", ());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::session::start_host,
            commands::session::new_host_pin,
            commands::session::start_join,
            commands::session::connect_to_peer,
            commands::session::connect_by_ip,
            commands::session::connect_by_code,
            commands::session::get_join_code,
            commands::session::disconnect,
            commands::session::disconnect_peer,
            commands::session::get_session_status,
            commands::session::check_host_updates,
            commands::tray::get_close_to_tray,
            commands::tray::set_close_to_tray,
            commands::art::get_game_art,
            commands::art::set_custom_game_art,
            commands::art::clear_custom_game_art,
            commands::art::list_custom_game_art,
            commands::files::scan_files,
            commands::files::get_game_path,
            commands::files::set_game_path,
            commands::files::get_extra_folders,
            commands::files::set_extra_folder,
            commands::files::resolve_content_path,
            commands::files::get_active_game,
            commands::files::set_active_game,
            commands::files::get_all_game_paths,
            commands::files::get_unavailable_game_paths,
            commands::files::toggle_mod,
            commands::files::toggle_mods,
            commands::bisect::bisect_status,
            commands::bisect::bisect_start,
            commands::bisect::bisect_answer,
            commands::bisect::bisect_stop,
            commands::files::count_legacy_disabled,
            commands::files::migrate_legacy_disabled,
            commands::files::find_duplicates,
            commands::files::delete_mod_files,
            commands::files::get_game_patch_time,
            commands::files::get_outdated_scripts,
            commands::files::open_folder,
            commands::files::get_game_registry,
            commands::files::get_user_library,
            commands::files::add_to_library,
            commands::files::remove_from_library,
            commands::files::detect_installed_games,
            commands::files::get_installed_games,
            commands::sync::compute_sync_plan,
            commands::sync::execute_sync,
            commands::sync::resolve_conflict,
            commands::sync::resolve_all_conflicts,
            commands::sync::cancel_sync,
            commands::profiles::list_profiles,
            commands::profiles::save_profile,
            commands::profiles::load_profile,
            commands::profiles::profile_as_pack,
            commands::profiles::export_profile,
            commands::profiles::import_profile,
            commands::profiles::delete_profile,
            commands::session::get_app_version,
            commands::session::set_session_port,
            commands::session::get_session_port,
            commands::files::reveal_file,
            commands::files::save_text_file,
            commands::session::check_port_available,
            commands::tags::get_predefined_tags,
            commands::tags::get_mod_tags,
            commands::tags::set_mod_tags,
            commands::tags::bulk_set_tags,
            commands::install::install_mod_files,
            commands::install::confirm_install_duplicate,
            commands::backup::create_backup,
            commands::backup::list_backups,
            commands::backup::restore_backup,
            commands::backup::delete_backup,
            commands::backup::rename_backup,
            commands::undo::undo_last_sync,
            commands::undo::get_undo_status,
            commands::modpack::create_pack,
            commands::modpack::save_pack,
            commands::modpack::pack_to_link,
            commands::modpack::load_pack_file,
            commands::modpack::load_pack_link,
            commands::modpack::compare_pack,
            commands::modpack::compute_pack_sync_plan,
            commands::pack_apply::preview_pack_apply,
            commands::pack_apply::apply_pack_exact,
            commands::pack_apply::get_pack_apply_status,
            commands::pack_apply::revert_pack_apply,
            commands::open_intent::take_open_intents,
            commands::compat::check_compat,
            commands::compat::fix_compat_issue,
            commands::handoff::get_shared_saves,
            commands::handoff::share_save,
            commands::handoff::unshare_save,
            commands::handoff::set_save_playing,
            commands::handoff::take_over_save,
            commands::handoff::take_save,
            commands::handoff::give_save,
            commands::handoff::accept_save_copy,
            commands::files::get_hidden_games,
            commands::files::set_game_hidden,
            commands::files::get_workshop_items,
            commands::files::share_workshop_items,
            commands::game_state::open_workshop_item,
            commands::crew::list_crews,
            commands::crew::get_local_node_id,
            commands::crew::create_crew,
            commands::crew::rename_crew,
            commands::crew::leave_crew,
            commands::crew::crew_invite_link,
            commands::crew::preview_crew_invite,
            commands::crew::join_crew,
            commands::crew::set_crew_member_removed,
            commands::crew::publish_crew_set,
            commands::crew::crew_status,
            commands::crew::scan_crew_hosts,
            commands::crew::connect_crew,
            commands::chat::get_chat,
            commands::chat::send_chat,
            commands::mod_info::get_mod_metadata,
            commands::mod_info::get_mod_icon,
            commands::mod_info::check_mod_updates,
            commands::mod_info::forget_curseforge_results,
            commands::room::get_room,
            commands::room::get_party_mode,
            commands::room::set_party_mode,
            commands::tray_gallery::list_tray_items,
            commands::tray_gallery::get_tray_thumbnail,
            commands::tray_gallery::check_tray_cc,
            commands::tray_gallery::plan_tray_cc,
            commands::offers::offer_files,
            commands::offers::cancel_offer,
            commands::offers::get_outgoing_offer,
            commands::offers::get_incoming_offers,
            commands::offers::decide_offer,
            commands::source_links::get_source_links,
            commands::source_links::set_source_link,
            commands::source_links::remove_source_link,
            commands::history::list_file_history,
            commands::backup::storage_usage,
            commands::backup::clear_file_history,
            commands::history::restore_file_version,
            commands::sync::get_keep_file_history,
            commands::sync::set_keep_file_history,
            commands::stay_in_sync::auto_pull,
            commands::sync::update_sync_selection,
            commands::sync::set_always_skip,
            commands::sync::set_exclude_patterns,
            commands::sync::get_exclude_patterns,
            commands::sync::get_auto_backup_config,
            commands::sync::set_auto_backup_config,
            commands::sync::get_transfer_speed_limit,
            commands::sync::set_transfer_speed_limit,
            commands::sync::get_sync_history,
            commands::sync::clear_sync_history,
            commands::sync::get_typical_transfer_speed,
            commands::sync::get_clear_cache_after_sync,
            commands::sync::set_clear_cache_after_sync,
            commands::game_state::check_game_running,
            commands::game_state::can_launch_game,
            commands::game_state::launch_game,
            commands::packs::detect_packs,
            commands::packs::get_game_info,
            commands::packs::check_compatibility,
            discord::set_discord_presence,
            commands::system::get_firewall_status,
            commands::system::fix_firewall,
            commands::system::is_elevated,
            commands::system::restart_as_admin,
            commands::system::default_display_name,
            commands::system::check_game_path_writable,
            commands::system::get_network_diagnostics,
            commands::system::test_connection,
            commands::diagnostics::diagnostics_report,
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|_app, _event| {
            // Quitting (tray Quit, closing the window, restart as admin) used
            // to drop every peer without a Disconnect: LAN friends got
            // "connection lost" and a reconnect loop, internet friends stayed
            // "connected" until the idle timeout. Say goodbye first (at most
            // a few seconds), then exit for real.
            if let tauri::RunEvent::ExitRequested { api, .. } = &_event {
                // Tray Quit never closes the window, so CloseRequested didn't save it.
                if let Some(w) = _app.get_webview_window("main") {
                    window_state::save(&w);
                }
                static SAID_GOODBYE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                let state = _app.state::<Arc<Mutex<AppState>>>().inner().clone();
                let in_session = state.try_lock().map_or(true, |s| s.session_type != state::SessionType::None);
                if in_session && !SAID_GOODBYE.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    api.prevent_exit();
                    let app = _app.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), commands::session::disconnect_inner(&state, &app)).await;
                        app.exit(0);
                    });
                    return;
                }
            }
            // macOS delivers clicked links and opened files as Apple events,
            // both cold (after launch) and warm.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Opened { urls } = _event {
                let args = urls
                    .into_iter()
                    .filter_map(|u| {
                        if u.scheme() == "file" {
                            u.to_file_path().ok().map(|p| p.to_string_lossy().into_owned())
                        } else {
                            Some(u.to_string())
                        }
                    })
                    .collect();
                commands::open_intent::handle_args(_app, args, None);
            }
        });
}
