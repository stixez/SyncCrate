use crate::chat::ChatMessage;
use crate::crews::{CrewHello, CrewWelcome};
use crate::source_links::LinkedFile;
use crate::state::{FileInfo, FileManifest, GameInfo};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use crate::network::stream::PeerStream;
use tokio::net::TcpStream;

/// Maximum message size. A manifest entry is ~280 bytes of JSON (the path
/// appears twice, plus a 64-char hash), so the old 10 MB cap failed at ~35k
/// files: a big Sims 4 CC folder couldn't host, and a client that size was
/// dropped right after joining. 0.5.6 peers still refuse more than 10 MB.
const MAX_MESSAGE_SIZE: usize = 64_000_000;

/// Maximum number of files allowed in a received manifest (~45 MB of JSON).
pub const MAX_MANIFEST_FILES: usize = 150_000;

/// How long a read may make no progress. Per step, not per message: a
/// multi-MB manifest over a slow relay legitimately takes longer than this.
const RECV_TIMEOUT: Duration = Duration::from_secs(30);

/// Same for writes (the peer has stopped reading).
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Message {
    Hello {
        name: String,
        version: String,
        pin: Option<String>,
        #[serde(default)]
        supports_compression: bool,
        /// The client's selected game. `None` from clients older than 0.5.6.
        #[serde(default)]
        game_id: Option<String>,
        /// Crew fields (0.6.0+). Omitted when empty, so a non-crew Hello is
        /// byte-for-byte what 0.5.6 sent; older hosts ignore unknown fields.
        /// Over TCP `node_id` is only a claim (see `crews` module docs).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node_id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        crews: Vec<CrewHello>,
        /// Optional protocol features this side speaks (e.g. `chat::FEATURE`).
        /// New `Message` variants are only sent to a peer that listed them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
    },
    Welcome {
        name: String,
        version: String,
        #[serde(default)]
        supports_compression: bool,
        /// The game this host is sharing. `None` from hosts older than 0.5.6.
        #[serde(default)]
        game_id: Option<String>,
        /// Crew fields (0.6.0+), same compatibility rules as in Hello. `crews`
        /// only answers crews the client named in its Hello.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node_id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        crews: Vec<CrewWelcome>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
    },
    ManifestRequest,
    ManifestResponse {
        manifest: FileManifest,
        /// Host files shared only as a link to their creator (0.8.5+),
        /// left out of `manifest`. Omitted when empty; older clients ignore
        /// the field and simply don't see those files, older hosts never
        /// send it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        links: Vec<LinkedFile>,
    },
    FileRequest { path: String },
    FileHeader { path: String, size: u64, hash: String },
    FileChunk {
        data: String,
        offset: u64,
        #[serde(default)]
        compressed: bool,
    },
    FileComplete { path: String },
    SyncComplete,
    Error { message: String },
    Disconnect,
    GameInfoExchange { game_info: GameInfo },
    Ping,
    /// Client → host chat poll (only to a host whose Welcome listed
    /// `chat::FEATURE`): our new lines, and the last seq we've seen.
    ChatSync {
        since: u64,
        #[serde(default)]
        outgoing: Vec<String>,
        /// Files our last sync received; the host announces it.
        #[serde(default)]
        synced_files: Option<u64>,
        /// Files that last sync couldn't get (with `synced_files`). Older
        /// hosts ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sync_failed: Option<u64>,
    },
    /// Client → host (only if the host lists `offers::FEATURE`): our offer's
    /// file list (the first time), or just a status poll.
    OfferSync {
        #[serde(default)]
        files: Option<Vec<FileInfo>>,
    },
    /// Host → client, only as the reply to `OfferSync`.
    OfferStatus { accepted: Vec<String>, declined: Vec<String> },
    /// Host → client, only as the reply to an offered file's upload
    /// (`FileHeader` + chunks + `FileComplete` from the client).
    OfferResult {
        path: String,
        ok: bool,
        #[serde(default)]
        message: String,
    },
    /// Host → client, only ever as the reply to `ChatSync` (see `chat` docs).
    ChatBatch {
        messages: Vec<ChatMessage>,
        /// How many of the `ChatSync`'s lines the host posted (the rest hit
        /// its rate limit; the client keeps them queued).
        #[serde(default)]
        accepted: Option<usize>,
    },
    /// Client → host (feature `handoff`): our shared-save records for crews
    /// we're in with the host, and maybe a take / give / commit.
    HandoffSync {
        /// Echoed in the reply, so a late answer is never taken for another.
        #[serde(default)]
        id: u64,
        #[serde(default)]
        saves: Vec<crate::handoff::CrewSaves>,
        #[serde(default)]
        request: Option<crate::handoff::HandoffRequest>,
    },
    /// Host → client, only as the reply to `HandoffSync`.
    HandoffStatus {
        #[serde(default)]
        id: u64,
        #[serde(default)]
        saves: Vec<crate::handoff::CrewSaves>,
        #[serde(default)]
        reply: Option<crate::handoff::HandoffReply>,
    },
    /// Client → host (feature `room`): our progress; the host answers with
    /// the whole room. Between files during a sync, and on the idle poll.
    RoomSync {
        #[serde(default)]
        progress: crate::room::RoomProgress,
        /// Party mode: where friends can get files from us.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seed: Option<crate::seed::SeedInfo>,
    },
    /// Host → client, only as the reply to `RoomSync`.
    RoomStatus {
        #[serde(default)]
        party: bool,
        /// The reader's own id in `members`.
        #[serde(default)]
        you: String,
        #[serde(default)]
        members: Vec<crate::room::RoomMember>,
        /// Party mode: the secret friends show each other to be served
        /// (`seed_net`). Only members get it; a node id alone proves nothing
        /// on a LAN connection.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        token: String,
    },
    /// Client → host (feature `tray_cc`): which CC ids the host's shared
    /// Sims 4 packages hold, to tell a friend what a Tray item is missing.
    CcIndexRequest,
    /// Friend → friend (`seed::ALPN`): which of these files (`seed::prefix`)
    /// do you have?
    /// `token`: the room's (`RoomStatus::token`); without it, nothing.
    SeedHaveRequest {
        #[serde(default)]
        token: String,
        prefixes: String,
    },
    /// One bit per asked file (`seed::encode_bits`).
    SeedHave { bits: String },
    /// Friend → friend: send the file with this content. Answered like a
    /// host's `FileRequest` (`FileHeader`, chunks, `FileComplete`) or `Error`.
    SeedFileRequest {
        #[serde(default)]
        token: String,
        hash: String,
        size: u64,
    },
    /// Host → client, only as the reply to `CcIndexRequest`.
    CcIndexResponse {
        #[serde(default)]
        files: Vec<crate::sims_tray::CcIndexFile>,
        /// Still reading its packages: ask again a little later.
        #[serde(default)]
        pending: bool,
    },
}

/// Error a host sends when a client joins with a different game selected.
/// Machine-readable so the client can offer "switch to <game> and join". A
/// client with the wrong game selected would otherwise plan to download the
/// host's files into its own game's folder (real bug: Sims 4 mods synced into
/// Euro Truck Simulator 2).
pub const WRONG_GAME_PREFIX: &str = "wrong-game:";

pub fn wrong_game_error(host_game: &str) -> String {
    format!("{WRONG_GAME_PREFIX}{host_game}")
}

/// The host's game id if `message` is a wrong-game error.
pub fn parse_wrong_game(message: &str) -> Option<&str> {
    message.strip_prefix(WRONG_GAME_PREFIX).filter(|g| !g.is_empty())
}

/// Whether the two sides are sharing different games. Unknown (an older
/// peer that doesn't send its game) is allowed so mixed versions still connect.
pub fn games_conflict(ours: &str, theirs: Option<&str>) -> bool {
    matches!(theirs, Some(t) if !t.is_empty() && !ours.is_empty() && t != ours)
}

pub async fn send_message(stream: &mut PeerStream, msg: &Message) -> Result<(), String> {
    let json = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
    // The receiver also caps the file count: say so here instead of every
    // friend being dropped with "Manifest too large".
    let too_many = matches!(msg, Message::ManifestResponse { manifest, links } if manifest.files.len() + links.len() > MAX_MANIFEST_FILES);
    if json.len() > MAX_MESSAGE_SIZE || too_many {
        return Err(too_large_to_send(msg, json.len()));
    }
    let len = json.len() as u32;
    let timed_out = || "Connection timed out writing message".to_string();
    // Length and body in one buffer: two writes per message (4 bytes, then
    // the body) is the write-write-read pattern that Nagle + delayed ACKs
    // stall by up to 200 ms, once per file request.
    let mut frame = Vec::with_capacity(4 + json.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&json);
    drop(json);
    for chunk in frame.chunks(READ_STEP) {
        tokio::time::timeout(SEND_TIMEOUT, stream.write_all(chunk))
            .await
            .map_err(|_| timed_out())?
            .map_err(|e| e.to_string())?;
    }
    tokio::time::timeout(SEND_TIMEOUT, stream.flush())
        .await
        .map_err(|_| timed_out())?
        .map_err(|e| e.to_string())
}

fn too_large_to_send(msg: &Message, bytes: usize) -> String {
    match msg {
        Message::ManifestResponse { manifest, links } => format!(
            "Too many files to share in one session ({} files, {} MB of file list). Exclude some folders and try again.",
            manifest.files.len() + links.len(),
            bytes / 1_000_000
        ),
        _ => format!("Message too large to send: {bytes} bytes (max {MAX_MESSAGE_SIZE})"),
    }
}

/// A Hello is a few hundred bytes (a name, a PIN, up to 32 crew ids); an
/// unauthenticated peer gets no more than this, and not for long.
pub const MAX_HELLO_SIZE: usize = 64 * 1024;
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Bytes read per step: the buffer grows as data really arrives, so a length
/// prefix alone can't make us allocate 10 MB.
const READ_STEP: usize = 64 * 1024;

/// Internal: reads one length-prefixed JSON message. `step_timeout` bounds
/// each read (no progress for that long = timed out); `None` leaves timing
/// to the caller.
async fn recv_message_raw(stream: &mut PeerStream, max: usize, step_timeout: Option<Duration>) -> Result<Message, String> {
    async fn step<F: std::future::Future<Output = std::io::Result<T>>, T>(t: Option<Duration>, f: F) -> Result<T, String> {
        match t {
            Some(t) => tokio::time::timeout(t, f)
                .await
                .map_err(|_| "Connection timed out reading message".to_string())?
                .map_err(|e| e.to_string()),
            None => f.await.map_err(|e| e.to_string()),
        }
    }
    let mut len_buf = [0u8; 4];
    step(step_timeout, stream.read_exact(&mut len_buf)).await?;
    let len = u32::from_be_bytes(len_buf) as usize;

    if len > max {
        return Err(format!("Message too large: {} bytes (max {})", len, max));
    }

    let mut buf = Vec::with_capacity(len.min(READ_STEP));
    let mut chunk = vec![0u8; len.clamp(1, READ_STEP)];
    while buf.len() < len {
        let n = (len - buf.len()).min(READ_STEP);
        step(step_timeout, stream.read_exact(&mut chunk[..n])).await?;
        buf.extend_from_slice(&chunk[..n]);
    }

    let msg: Message = serde_json::from_slice(&buf).map_err(|e| e.to_string())?;

    // Validate manifest size from untrusted peers
    if let Message::ManifestResponse { ref manifest, ref links } = msg {
        if manifest.files.len() + links.len() > MAX_MANIFEST_FILES {
            return Err(format!(
                "Manifest too large: {} files (max {})",
                manifest.files.len() + links.len(),
                MAX_MANIFEST_FILES
            ));
        }
    }

    Ok(msg)
}

/// Like `try_recv_message`, for peers that never need big messages
/// (friends in Party mode): anything over `max` is refused before it's read.
pub async fn try_recv_message_capped(stream: &mut PeerStream, timeout: Duration, max: usize) -> Result<Option<Message>, String> {
    match stream.wait_readable(timeout).await {
        Ok(None) => Ok(None),
        Ok(Some(false)) => Err("Connection closed by peer".to_string()),
        Ok(Some(true)) => recv_message_raw(stream, max, Some(RECV_TIMEOUT)).await.map(Some),
        Err(e) => Err(e.to_string()),
    }
}

pub async fn recv_message(stream: &mut PeerStream) -> Result<Message, String> {
    recv_message_raw(stream, MAX_MESSAGE_SIZE, Some(RECV_TIMEOUT)).await
}

/// The host's first read from a new, unauthenticated peer: small and quick.
pub async fn recv_hello(stream: &mut PeerStream) -> Result<Message, String> {
    tokio::time::timeout(HELLO_TIMEOUT, recv_message_raw(stream, MAX_HELLO_SIZE, None))
        .await
        .map_err(|_| "Timed out waiting for Hello".to_string())?
}

/// Wait up to `timeout` for a message to *start* arriving, then read it fully.
/// Returns Ok(Some(msg)) on success, Ok(None) if nothing arrived, Err on connection error.
///
/// Cancel-safe: the wait buffers whatever a single read returns (see `PeerStream`). Previously the
/// whole read was wrapped in the timeout, so a timeout that fired after the
/// length prefix was read (but before the body) silently dropped bytes and
/// desynchronised the stream — surfacing later as random "connection lost" /
/// JSON errors, most often on slow Wi-Fi.
pub async fn try_recv_message(stream: &mut PeerStream, timeout: Duration) -> Result<Option<Message>, String> {
    match stream.wait_readable(timeout).await {
        Ok(None) => Ok(None),
        Ok(Some(false)) => Err("Connection closed by peer".to_string()),
        Ok(Some(true)) => recv_message(stream).await.map(Some),
        Err(e) => Err(e.to_string()),
    }
}

/// Configure TCP keepalive on a stream to prevent NAT/firewall idle timeouts.
/// Sends a keepalive probe every 15 seconds after 15 seconds of idle.
pub fn configure_keepalive(stream: &TcpStream) {
    let sock_ref = socket2::SockRef::from(stream);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(15));
    if let Err(e) = sock_ref.set_tcp_keepalive(&keepalive) {
        log::warn!("Failed to set TCP keepalive: {}", e);
    }
}

/// Leave room under `MAX_MESSAGE_SIZE` for the rest of the Welcome.
pub const MAX_CREW_WELCOME_BYTES: usize = MAX_MESSAGE_SIZE - 64 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_poll_carries_the_sync_report_and_older_ones_still_parse() {
        let old: Message = serde_json::from_str(r#"{"ChatSync":{"since":3,"outgoing":[],"synced_files":12}}"#).unwrap();
        assert!(matches!(old, Message::ChatSync { synced_files: Some(12), sync_failed: None, .. }));
        let new = Message::ChatSync { since: 0, outgoing: vec![], synced_files: Some(5), sync_failed: Some(2) };
        let back: Message = serde_json::from_str(&serde_json::to_string(&new).unwrap()).unwrap();
        assert!(matches!(back, Message::ChatSync { synced_files: Some(5), sync_failed: Some(2), .. }));
    }

    #[test]
    fn manifest_links_are_compatible_both_ways() {
        // An older host's reply (no `links`) parses on a new client.
        let old = r#"{"ManifestResponse":{"manifest":{"files":{},"generated_at":1}}}"#;
        assert!(matches!(serde_json::from_str::<Message>(old).unwrap(), Message::ManifestResponse { links, .. } if links.is_empty()));

        // Without links the reply is byte-for-byte what older hosts sent.
        let plain = Message::ManifestResponse { manifest: FileManifest::default(), links: vec![] };
        assert!(!serde_json::to_string(&plain).unwrap().contains("links"));

        // A new reply with links parses into the struct...
        let link = LinkedFile { path: "Mods/a.package".into(), size: 3, hash: "h".into(), url: "https://c.example".into(), label: Some("A".into()) };
        let new = Message::ManifestResponse { manifest: FileManifest::default(), links: vec![link.clone()] };
        let json = serde_json::to_string(&new).unwrap();
        match serde_json::from_str::<Message>(&json).unwrap() {
            Message::ManifestResponse { links, .. } => assert_eq!(links, vec![link]),
            _ => panic!("expected ManifestResponse"),
        }

        // ...and an older client (whose variant had only `manifest`, no
        // deny_unknown_fields) still reads it.
        #[derive(Deserialize)]
        #[allow(dead_code)]
        enum OldMessage {
            ManifestResponse { manifest: FileManifest },
        }
        assert!(matches!(serde_json::from_str::<OldMessage>(&json).unwrap(), OldMessage::ManifestResponse { .. }));
    }

    #[test]
    fn games_conflict_only_when_both_known_and_different() {
        assert!(games_conflict("ets2", Some("sims4")));
        assert!(!games_conflict("sims4", Some("sims4")));
        // Older peers don't send a game: allow, so mixed versions still connect.
        assert!(!games_conflict("sims4", None));
        assert!(!games_conflict("sims4", Some("")));
        assert!(!games_conflict("", Some("sims4")));
    }

    #[test]
    fn wrong_game_error_round_trips() {
        let e = wrong_game_error("sims4");
        assert_eq!(parse_wrong_game(&e), Some("sims4"));
        assert_eq!(parse_wrong_game("Invalid PIN"), None);
        assert_eq!(parse_wrong_game("wrong-game:"), None);
    }

    #[test]
    fn hello_without_game_id_still_parses() {
        // A 0.5.5 client's Hello has no game_id field.
        let json = r#"{"Hello":{"name":"A","version":"0.5.5","pin":null,"supports_compression":true}}"#;
        match serde_json::from_str::<Message>(json).unwrap() {
            Message::Hello { game_id, .. } => assert!(game_id.is_none()),
            _ => panic!("expected Hello"),
        }
    }

    #[test]
    fn crew_fields_are_optional_both_ways() {
        // A 0.5.6 Welcome (no crew fields) parses on a new client.
        let json = r#"{"Welcome":{"name":"H","version":"0.5.6","supports_compression":true,"game_id":"sims4"}}"#;
        match serde_json::from_str::<Message>(json).unwrap() {
            Message::Welcome { node_id, crews, .. } => assert!(node_id.is_none() && crews.is_empty()),
            _ => panic!("expected Welcome"),
        }
        // A new Hello without crews serialises exactly like a 0.5.6 one.
        let hello = Message::Hello {
            name: "A".into(),
            version: "0.6.0".into(),
            pin: None,
            supports_compression: true,
            game_id: Some("sims4".into()),
            node_id: None,
            crews: vec![],
            features: vec![],
        };
        let s = serde_json::to_string(&hello).unwrap();
        assert!(!s.contains("node_id") && !s.contains("crews") && !s.contains("features"), "{s}");
        // Unknown extra fields (what an old peer sees from a new one) are ignored.
        let json = r#"{"Hello":{"name":"A","version":"0.7.0","pin":null,"game_id":"sims4","node_id":"ab","crews":[{"id":"x"}],"future":1}}"#;
        assert!(serde_json::from_str::<Message>(json).is_ok());
    }
}
