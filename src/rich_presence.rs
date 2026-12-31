use std::{
    io::{Read, Write},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::config::Config;

/// Public Discord RPC application named "spotify" used by open-source Spotify
/// presence bridges. Using this ID with a `Listening` activity gives Discord's
/// familiar "Listening to Spotify" card with zero app setup. Set
/// `rich_presence.discord_client_id` to use your own Discord application instead.
pub const DEFAULT_DISCORD_CLIENT_ID: &str = "1522058393898975252";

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
    pub playing: bool,
    /// Unix timestamp (seconds) when the current track started.
    pub started_at: i64,
    /// Unix timestamp (seconds) when the current track is expected to end.
    pub ends_at: i64,
}

#[derive(Clone)]
pub struct RichPresence {
    inner: Arc<Mutex<Option<DiscordIpc>>>,
    client_id: Option<String>,
    enabled: bool,
    last: Arc<Mutex<Option<(PresenceState, u64)>>>,
}

impl RichPresence {
    pub fn set_config(&mut self, cfg: &Config) {
        self.enabled = cfg.rich_presence.enabled;
        self.client_id = effective_client_id(cfg);
        if self.client_id.is_none() {
            *self.inner.lock().unwrap() = None;
            *self.last.lock().unwrap() = None;
        }
    }

    pub fn new(cfg: &Config) -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            client_id: effective_client_id(cfg),
            enabled: cfg.rich_presence.enabled,
            last: Arc::new(Mutex::new(None)),
        }
    }

    /// Connect on a background thread (blocking pipe I/O) and send `SET_ACTIVITY`.
    pub fn update(&self, state: PresenceState) {
        if !self.enabled {
            return;
        }
        let Some(client_id) = self.client_id.clone() else {
            return;
        };
        let now = now_secs();
        {
            let mut last = self.last.lock().unwrap();
            if let Some((prev, at)) = last.as_ref() {
                if *prev == state && now.saturating_sub(*at) < 30 {
                    return;
                }
            }
            *last = Some((state.clone(), now));
        }
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            let mut guard = inner.lock().unwrap();
            if guard.is_none() {
                match DiscordIpc::connect(&client_id) {
                    Ok(ipc) => *guard = Some(ipc),
                    Err(e) => {
                        log::debug!("Discord IPC unavailable: {e}");
                        return;
                    }
                }
            }
            let activity = build_activity(&state);
            let payload = serde_json::json!({
                "cmd": "SET_ACTIVITY",
                "args": { "pid": std::process::id(), "activity": activity },
                "nonce": now_secs().to_string()
            });
            if let Err(e) = guard.as_mut().unwrap().send(1, &payload) {
                log::debug!("Discord presence update failed, reconnecting: {e}");
                *guard = None;
                if let Ok(mut ipc) = DiscordIpc::connect(&client_id) {
                    let _ = ipc.send(1, &payload);
                    *guard = Some(ipc);
                }
            }
        });
    }

    /// Clear the activity (e.g. on quit).
    pub fn clear(&self) {
        if !self.enabled || self.client_id.is_none() {
            return;
        }
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            let mut guard = inner.lock().unwrap();
            if let Some(ipc) = guard.as_mut() {
                let payload = serde_json::json!({
                    "cmd": "SET_ACTIVITY",
                    "args": { "pid": std::process::id(), "activity": null },
                    "nonce": now_secs().to_string()
                });
                let _ = ipc.send(1, &payload);
            }
        });
    }
}

fn build_activity(state: &PresenceState) -> serde_json::Value {
    if state.title.is_empty() {
        return serde_json::json!({
            "type": 2,
            "details": "rustify",
            "state": "Idle",
            "instance": false
        });
    }
    let mut activity = serde_json::json!({
        "type": 2, // Listening
        "details": state.title,
        "state": if state.playing {
            format!("{} — {}", state.artist, state.album)
        } else {
            format!("Paused · {}", state.artist)
        },
        "instance": false
    });
    if let Some(url) = &state.cover_url {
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
            playing: true,
            started_at: 1000,
            ends_at: 1429,
        };
        let a = build_activity(&state);
        assert_eq!(a["type"], 2);
        assert_eq!(a["assets"]["large_image"], "https://i.scdn.co/image/abc");
        assert_eq!(a["assets"]["large_text"], "Homework");
        assert_eq!(a["timestamps"]["start"], 1000);
    }

    #[test]
    fn omits_assets_without_cover() {
        let a = build_activity(&PresenceState::default());
        assert!(a.get("assets").is_none());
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
}

impl DiscordIpc {
    fn connect(client_id: &str) -> std::io::Result<Self> {
        let mut last_err = None;
        for i in 0..10 {
            match Self::open_pipe(i) {
                Ok(stream) => {
                    let mut ipc = Self { stream };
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
                    let _ = ipc.stream.read_exact(&mut body);
                    if header[0..4] == 2u32.to_le_bytes() {
                        last_err = Some(std::io::Error::other("Discord rejected handshake"));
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
    fn open_pipe(index: u8) -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!(r"\\.\pipe\discord-ipc-{index}"))
    }

    #[cfg(not(windows))]
    fn open_pipe(index: u8) -> std::io::Result<std::fs::File> {
        use std::os::unix::net::UnixStream;
        let mut dirs = Vec::new();
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            dirs.push(std::path::PathBuf::from(xdg));
        }
        if let Ok(uid) = std::env::var("UID") {
            dirs.push(std::path::PathBuf::from(format!("/run/user/{uid}")));
        }
        dirs.push(std::path::PathBuf::from("/tmp"));
        if let Ok(home) = std::env::var("HOME") {
            dirs.push(std::path::PathBuf::from(home).join(".config"));
        }
        for dir in dirs {
            let path = dir.join(format!("discord-ipc-{index}"));
            if let Ok(stream) = UnixStream::connect(&path) {
                return Ok(std::fs::File::from(std::os::fd::OwnedFd::from(stream)));
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "discord-ipc socket not found",
        ))
    }

    fn send(&mut self, opcode: u32, payload: &serde_json::Value) -> std::io::Result<()> {
        let body = serde_json::to_vec(payload)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut frame = Vec::with_capacity(8 + body.len());
        frame.extend_from_slice(&opcode.to_le_bytes());
        frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
        frame.extend_from_slice(&body);
        self.stream.write_all(&frame)?;
        self.stream.flush()
    }
}
