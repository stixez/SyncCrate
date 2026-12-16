//! Room panel commands (`crate::room`): who's in the session and how far
//! their sync is, and the host's Party mode switch.
use crate::room::RoomView;
use crate::state::{AppState, SessionType};
use std::sync::Arc;
use tokio::sync::Mutex;

/// The room for the panel: the host builds it from its friends' reports, a
/// friend shows what the host last sent (`available` false with an older
/// host, which gets the plain peer list).
#[tauri::command]
pub async fn get_room(state: tauri::State<'_, Arc<Mutex<AppState>>>) -> Result<RoomView, String> {
    Ok(get_room_inner(state.inner()).await)
}

pub(crate) async fn get_room_inner(state: &Arc<Mutex<AppState>>) -> RoomView {
    let st = state.lock().await;
    match st.session_type {
        SessionType::Host => crate::network::room_net::host_view(&st),
        SessionType::Client if st.room_available => RoomView { available: true, ..st.room_view.clone() },
        _ => RoomView::default(),
    }
}

#[tauri::command]
pub async fn get_party_mode() -> Result<bool, String> {
    Ok(crate::room::party_mode())
}

/// Takes effect at once: friends see it on their next poll, and the friend
/// limit applies to the next join (nobody connected is turned away).
#[tauri::command]
pub async fn set_party_mode(on: bool) -> Result<(), String> {
    crate::commands::sync::update_sync_config(|c| c.party_mode = on)?;
    crate::room::set_party_mode(on);
    Ok(())
}
