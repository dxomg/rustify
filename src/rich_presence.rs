use std::{
    io::{Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tokio::sync::mpsc;

use crate::config::Config;

/// Public Discord RPC application named "spotify" used by open-source Spotify
/// presence bridges. Using this ID with a `Listening` activity gives Discord's
/// familiar "Listening to Spotify" card with zero app setup, and `build_activity`
/// matches the first-party Spotify layout (title / artist / album art / progress
/// / track link). Discord reserves first-party flags and the `Spotify` app name
/// from its own integration, so an IPC client cannot set those directly; set
/// `rich_presence.discord_client_id` to use your own Discord application instead.
pub const DEFAULT_DISCORD_CLIENT_ID: &str = "1522058393898975252";

/// Discord ignores commands that reuse a nonce, so every SET_ACTIVITY needs a
/// distinct one (even when two updates happen within the same second).
static NONCE: AtomicU64 = AtomicU64::new(0);

fn effective_client_id(cfg: &Config) -> Option<String> {
    if cfg.rich_presence.enabled {
        Some(
            cfg.rich_presence
                .discord_client_id
                .clone()
                .unwrap_or_else(|| DEFAULT_DISCORD_CLIENT_ID.to_string()),
        )
    } else {
        None
    }
}

/// Snapshot of what should be shown in Discord Rich Presence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresenceState {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover_url: Option<String>,
    /// Spotify track URI (`spotify:track:<id>`) for `sync_id` and track links.
    pub track_uri: Option<String>,
    pub playing: bool,
    /// Unix timestamp (seconds) when the current track started at its current position.
    pub started_at: i64,
    /// Unix timestamp (seconds) when the current track is expected to end.
    pub ends_at: i64,
}

#[derive(Clone)]
pub struct RichPresence {
    tx: mpsc::UnboundedSender<(u64, Option<PresenceState>)>,
    client_id: Arc<Mutex<Option<String>>>,
    enabled: bool,
    last: Arc<Mutex<Option<(Instant, PresenceState)>>>,
    seq: Arc<AtomicU64>,
}

impl RichPresence {
    pub fn new(cfg: &Config) -> Self {
        let client_id = Arc::new(Mutex::new(effective_client_id(cfg)));
        let (tx, mut rx) = mpsc::unbounded_channel::<(u64, Option<PresenceState>)>();
        let worker_client_id = client_id.clone();
        std::thread::Builder::new()
            .name("discord-rpc".into())
            .spawn(move || {
                let mut ipc: Option<DiscordIpc> = None;
                let mut connected_id: Option<String> = None;
                let mut last_sent: u64 = 0;
                let mut published_once = false;
                while let Some((seq, state)) = rx.blocking_recv() {
                    // Ordered worker: never let a stale queued update overwrite
                    // a newer activity.
                    if seq < last_sent {
                        continue;
                    }
                    let cid = worker_client_id.lock().unwrap().clone();
                    let Some(cid) = cid else {
                        if let Some(ipc) = ipc.as_mut() {
                            let _ = send_clear(ipc);
                        }
                        ipc = None;
                        connected_id = None;
                        last_sent = seq;
                        continue;
                    };
                    if connected_id.as_deref() != Some(&cid) {
                        ipc = None;
                        connected_id = None;
                    }
                    if ipc.is_none() {
                        match DiscordIpc::connect(&cid) {
                            Ok(c) => {
                                ipc = Some(c);
                                connected_id = Some(cid.clone());
                            }
                            Err(e) => {
                                log::warn!("Discord IPC unavailable: {e}");
                                last_sent = seq;
                                continue;
                            }
                        }
                        log::info!("Discord IPC connected (client_id={cid})");
                    }
                    let payload = activity_payload(state.as_ref());
                    if let Err(e) = ipc.as_mut().unwrap().send(1, &payload) {
                        log::warn!("Discord presence update failed, reconnecting: {e}");
                        ipc = None;
                        connected_id = None;
                        if let Ok(mut c) = DiscordIpc::connect(&cid) {
                            match c.send(1, &payload) {
                                Ok(()) => {
                                    ipc = Some(c);
                                    connected_id = Some(cid);
                                }
                                Err(e) => {
                                    log::warn!("Discord presence update failed after reconnect: {e}");
                                }
                            }
                        }
                    } else {
                        if !published_once {
                            log::info!("Discord presence published seq={seq}");
                            published_once = true;
                        } else {
                            log::debug!("Discord presence published seq={seq}");
                        }
                    }
                    last_sent = seq;
                }
                if let Some(ipc) = ipc.as_mut() {
                    let _ = send_clear(ipc);
                }
            })
            .ok();
        Self {
            tx,
            client_id,
            enabled: cfg.rich_presence.enabled,
            last: Arc::new(Mutex::new(None)),
            seq: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn set_config(&mut self, cfg: &Config) {
        self.enabled = cfg.rich_presence.enabled;
        *self.client_id.lock().unwrap() = effective_client_id(cfg);
        *self.last.lock().unwrap() = None;
    }

    /// Publish a presence snapshot. Song/play-pause changes send immediately;
    /// timestamp-only changes are coalesced to at most one per 2 seconds so
    /// Discord doesn't re-fetch cover art or rate-limit rapid SET_ACTIVITYs.
    pub fn update(&self, state: PresenceState) {
        if !self.enabled {
            return;
        }
        {
            let mut last = self.last.lock().unwrap();
            if let Some((at, prev)) = last.as_ref() {
                if prev == &state {
                    return;
                }
                let same_song = prev.title == state.title
                    && prev.artist == state.artist
                    && prev.album == state.album
                    && prev.cover_url == state.cover_url
                    && prev.playing == state.playing;
                if same_song && at.elapsed() < Duration::from_secs(2) {
                    return;
                }
            }
            *last = Some((Instant::now(), state.clone()));
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.tx.send((seq, Some(state)));
    }

    /// Clear the activity (e.g. on quit).
    pub fn clear(&self) {
        if !self.enabled {
            return;
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.tx.send((seq, None));
    }
}

fn activity_payload(state: Option<&PresenceState>) -> serde_json::Value {
    let nonce = format!(
        "{}-{}-{}",
        std::process::id(),
        now_secs(),
        NONCE.fetch_add(1, Ordering::Relaxed)
    );
    serde_json::json!({
        "cmd": "SET_ACTIVITY",
        "args": {
            "pid": std::process::id(),
            "activity": state.map(build_activity)
        },
        "nonce": nonce
    })
}

fn send_clear(ipc: &mut DiscordIpc) -> std::io::Result<()> {
    ipc.send(1, &activity_payload(None))
}

/// Build a Listening activity matching Discord's first-party Spotify card:
/// title on line 1, artist on line 2, album art + album hover text, start/end
/// timestamps, Spotify track `sync_id`, and clickable track/artist links.
fn build_activity(state: &PresenceState) -> serde_json::Value {
    if state.title.is_empty() {
        return serde_json::json!({
            "type": 2,
            "details": "rustify",
            "state": "Idle",
            "instance": false
        });
    }
    let track_id = state
        .track_uri
        .as_deref()
        .and_then(|uri| uri.strip_prefix("spotify:track:"))
        .filter(|id| !id.is_empty());
    let mut activity = serde_json::json!({
        "type": 2, // Listening
        "details": state.title,
        "state": if state.playing {
            state.artist.clone()
        } else {
            format!("Paused · {}", state.artist)
        },
        "instance": false
    });
    if let Some(id) = track_id {
        activity["sync_id"] = serde_json::json!(id);
        let url = format!("https://open.spotify.com/track/{id}");
        activity["details_url"] = serde_json::json!(url);
        activity["state_url"] = serde_json::json!(url);
    }
    if let Some(url) = &state.cover_url {
        // External HTTPS URLs are proxied by Discord; `spotify:` asset keys are
        // reserved for Discord's first-party integration and render blank here.
        activity["assets"] = serde_json::json!({
            "large_image": url,
            "large_text": state.album
        });
    }
    if state.playing && state.ends_at > state.started_at {
        activity["timestamps"] = serde_json::json!({
            "start": state.started_at,
            "end": state.ends_at
        });
    }
    activity
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn includes_album_cover_when_available() {
        let state = PresenceState {
            title: "Around the World".into(),
            artist: "Daft Punk".into(),
            album: "Homework".into(),
            cover_url: Some("https://i.scdn.co/image/abc".into()),
            track_uri: Some("spotify:track:0ct6r3EGTcMLPtrXHDvVjc".into()),
            playing: true,
            started_at: 1000,
            ends_at: 1429,
        };
        let a = build_activity(&state);
        assert_eq!(a["type"], 2);
        assert_eq!(a["details"], "Around the World");
        assert_eq!(a["state"], "Daft Punk"); // Spotify: artist only
        assert_eq!(a["assets"]["large_image"], "https://i.scdn.co/image/abc");
        assert_eq!(a["assets"]["large_text"], "Homework");
        assert_eq!(a["timestamps"]["start"], 1000);
        assert_eq!(a["timestamps"]["end"], 1429);
        assert_eq!(a["sync_id"], "0ct6r3EGTcMLPtrXHDvVjc");
        assert_eq!(
            a["details_url"],
            "https://open.spotify.com/track/0ct6r3EGTcMLPtrXHDvVjc"
        );
        assert_eq!(
            a["state_url"],
            "https://open.spotify.com/track/0ct6r3EGTcMLPtrXHDvVjc"
        );
    }

    #[test]
    fn omits_assets_without_cover() {
        let a = build_activity(&PresenceState::default());
        assert!(a.get("assets").is_none());
    }

    #[test]
    fn clear_payload_uses_null_activity() {
        let p = activity_payload(None);
        assert_eq!(p["args"]["activity"], serde_json::Value::Null);
    }

    #[test]
    fn consecutive_updates_have_unique_nonces() {
        let a = activity_payload(None);
        let b = activity_payload(None);
        assert_ne!(a["nonce"], b["nonce"]);
    }

    #[test]
    fn throttles_same_song_and_sends_song_changes_immediately() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let rp = RichPresence {
            tx,
            client_id: Arc::new(Mutex::new(None)),
            enabled: true,
            last: Arc::new(Mutex::new(None)),
            seq: Arc::new(AtomicU64::new(0)),
        };
        let mut state = PresenceState {
            title: "Around the World".into(),
            artist: "Daft Punk".into(),
            album: "Homework".into(),
            cover_url: None,
            track_uri: None,
            playing: true,
            started_at: 1000,
            ends_at: 1429,
        };
        rp.update(state.clone());
        assert!(rx.try_recv().is_ok());
        rp.update(state.clone());
        assert!(rx.try_recv().is_err(), "identical state should be deduped");

        // Rapid timestamp-only jitter is coalesced instead of spamming Discord.
        state.started_at -= 1;
        state.ends_at -= 1;
        rp.update(state.clone());
        assert!(rx.try_recv().is_err(), "timestamp jitter should be throttled");

        // Song changes bypass the throttle immediately.
        state.title = "One More Time".into();
        rp.update(state);
        let (_, sent) = rx.try_recv().expect("song change must send immediately");
        assert_eq!(sent.unwrap().title, "One More Time");
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Minimal Discord IPC client (opaque pipe over Unix socket or Windows named pipe).
struct DiscordIpc {
    stream: std::fs::File,
    /// Serialize writes so a timed-out send can't interleave frames with the next.
    write_lock: Arc<Mutex<()>>,
}

impl DiscordIpc {
    fn connect(client_id: &str) -> std::io::Result<Self> {
        let mut last_err = None;
        for i in 0..10 {
            match Self::open_pipe(i) {
                Ok(stream) => {
                    let mut ipc = Self {
                        stream,
                        write_lock: Arc::new(Mutex::new(())),
                    };
                    let handshake = serde_json::json!({ "v": 1, "client_id": client_id });
                    if let Err(e) = ipc.send(0, &handshake) {
                        last_err = Some(e);
                        continue;
                    }
                    // Read handshake reply (FRAME with READY, or CLOSE on error).
                    let mut header = [0u8; 8];
                    if let Err(e) = ipc.stream.read_exact(&mut header) {
                        last_err = Some(e);
                        continue;
                    }
                    let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
                    let mut body = vec![0u8; len.min(1 << 20)];
                    if let Err(e) = ipc.stream.read_exact(&mut body) {
                        last_err = Some(e);
                        continue;
                    }
                    let reply: serde_json::Value = serde_json::from_slice(&body)
                        .map_err(|e| std::io::Error::other(e.to_string()))?;
                    if reply.get("cmd").and_then(|c| c.as_str()) == Some("CLOSE") {
                        last_err = Some(std::io::Error::other(
                            reply
                                .pointer("/data/message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("handshake closed")
                                .to_string(),
                        ));
                        continue;
                    }
                    return Ok(ipc);
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| std::io::Error::other("no Discord IPC pipe found")))
    }

    #[cfg(windows)]
    fn open_pipe(i: u32) -> std::io::Result<std::fs::File> {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(3)
            .open(format!(r"\\.\pipe\discord-ipc-{i}"))
    }

    #[cfg(not(windows))]
    fn open_pipe(i: u32) -> std::io::Result<std::fs::File> {
        let dir = std::env::var("XDG_RUNTIME_DIR")
            .or_else(|_| std::env::var("TMPDIR"))
            .unwrap_or_else(|_| "/tmp".to_string());
        let candidates = [
            format!("{dir}/discord-ipc-{i}"),
            format!("/tmp/discord-ipc-{i}"),
        ];
        let mut last = None;
        for path in candidates {
            match std::os::unix::net::UnixStream::connect(&path) {
                Ok(stream) => {
                    let fd: std::os::fd::OwnedFd = stream.into();
                    return Ok(std::fs::File::from(fd));
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| std::io::Error::other("no unix socket")))
    }

    fn send(&mut self, op: u32, payload: &serde_json::Value) -> std::io::Result<()> {
        let body = serde_json::to_vec(payload)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        // One contiguous write: message-mode named pipes treat each WriteFile as
        // one message, so splitting header and body breaks Discord's framing.
        let mut frame = Vec::with_capacity(8 + body.len());
        frame.extend_from_slice(&op.to_le_bytes());
        frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
        frame.extend_from_slice(&body);
        let _guard = self.write_lock.lock().unwrap();
        let mut stream = self.stream.try_clone()?;
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let res = stream.write_all(&frame).and_then(|_| stream.flush());
            let _ = done_tx.send(res);
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap_or_else(|_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Discord IPC write timed out",
                ))
            })
    }
}
