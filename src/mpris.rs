use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Commands coming from OS media controls (MPRIS on Linux).
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub enum MediaCommand {
    Play,
    Pause,
    PlayPause,
    Stop,
    Next,
    Previous,
    Seek(i64),          // microseconds relative to current position
    SetPosition(i64),   // absolute microseconds
    Volume(f64),        // 0.0..=1.0
    RaiseVolume,
    LowerVolume,
}

/// Snapshot of playback state published to the desktop.
#[derive(Debug, Clone, Default)]
pub struct MediaState {
    pub status: &'static str,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_us: i64,
    pub position_us: i64,
    pub volume: f64,
    /// Used by Windows SMTC album art; unused on Linux MPRIS2.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub cover_url: Option<String>,
}

#[derive(Clone)]
pub struct MediaControl {
    state: Arc<Mutex<MediaState>>,
}

impl MediaControl {
    pub async fn start(tx: mpsc::UnboundedSender<MediaCommand>) -> Self {
        let control = Self {
            state: Arc::new(Mutex::new(MediaState {
                status: "Stopped",
                ..Default::default()
            })),
        };
        #[cfg(target_os = "linux")]
        linux::start(tx, control.state.clone()).await;
        #[cfg(target_os = "windows")]
        crate::windows_media::start(tx);
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let _ = tx;
        control
    }

    /// Publish an updated playback snapshot (MPRIS PropertiesChanged).
    pub fn update(&self, state: MediaState) {
        let mut cur = self.state.lock().unwrap();
        if *cur == state {
            return;
        }
        #[cfg(target_os = "windows")]
        crate::windows_media::update(&state);
        *cur = state;
        #[cfg(target_os = "linux")]
        linux::notify();
    }
}

impl PartialEq for MediaState {
    fn eq(&self, other: &Self) -> bool {
        self.status == other.status
            && self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.duration_us == other.duration_us
            && (self.position_us - other.position_us).abs() < 1_500_000
            && (self.volume - other.volume).abs() < 0.01
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::collections::HashMap;
    use zbus::{Connection, interface, zvariant::Value};

    static BUS: std::sync::OnceLock<Mutex<Option<(Connection, Arc<Mutex<MediaState>>)>>> =
        std::sync::OnceLock::new();

    fn bus() -> &'static Mutex<Option<(Connection, Arc<Mutex<MediaState>>)>> {
        BUS.get_or_init(|| Mutex::new(None))
    }

    pub async fn start(
        tx: mpsc::UnboundedSender<MediaCommand>,
        state: Arc<Mutex<MediaState>>,
    ) {
        let player = MprisPlayer {
            tx,
            state: state.clone(),
        };
        let result = async {
            let builder = zbus::connection::Builder::session()?
                .name("org.mpris.MediaPlayer2.rustify")?
                .serve_at("/org/mpris/MediaPlayer2", MprisRoot)?
                .serve_at("/org/mpris/MediaPlayer2", player)?;
            builder.build().await
        }
        .await;
        match result {
            Ok(conn) => {
                *bus().lock().unwrap() = Some((conn, state));
                log::info!("MPRIS2 registered as org.mpris.MediaPlayer2.rustify");
            }
            Err(e) => log::warn!("MPRIS2 registration failed (no D-Bus session?): {e}"),
        }
    }

    pub fn notify() {
        let Some((conn, state)) = bus().lock().unwrap().clone() else {
            return;
        };
        tokio::spawn(async move {
            use zbus::zvariant::Value;

            let mut changed: HashMap<&str, Value<'_>> = HashMap::new();
            let metadata: HashMap<&str, Value<'_>> = {
                let s = state.lock().unwrap();
                changed.insert("PlaybackStatus", Value::from(s.status));
                changed.insert("Position", Value::from(s.position_us));
                changed.insert("Volume", Value::from(s.volume));
                let id = if s.title.is_empty() {
                    "/org/mpris/MediaPlayer2/TrackList/NoTrack"
                } else {
                    "/org/mpris/MediaPlayer2/rustify/current"
                };
                let mut map: HashMap<&str, Value<'_>> = HashMap::new();
                map.insert(
                    "mpris:trackid".into(),
                    Value::from(zbus::zvariant::ObjectPath::try_from(id).unwrap()),
                );
                if !s.title.is_empty() {
                    map.insert("xesam:title".into(), Value::from(s.title.clone()));
                    map.insert("xesam:artist".into(), Value::from(vec![s.artist.clone()]));
                    map.insert("xesam:album".into(), Value::from(s.album.clone()));
                    map.insert("mpris:length".into(), Value::from(s.duration_us));
                }
                map
            };
            changed.insert("Metadata", Value::from(metadata));
            if let Err(e) = conn
                .emit_signal(
                    None::<zbus::names::BusName<'_>>,
                    "/org/mpris/MediaPlayer2",
                    "org.freedesktop.DBus.Properties",
                    "PropertiesChanged",
                    &(
                        "org.mpris.MediaPlayer2.Player",
                        changed,
                        Vec::<&str>::new(),
                    ),
                )
                .await
            {
                log::debug!("MPRIS properties_changed: {e}");
            }
        });
    }

    struct MprisRoot;

    #[interface(name = "org.mpris.MediaPlayer2")]
    impl MprisRoot {
        #[zbus(property)]
        fn identity(&self) -> &'static str {
            "rustify"
        }
        #[zbus(property)]
        fn desktop_entry(&self) -> &'static str {
            "rustify"
        }
        #[zbus(property)]
        fn can_quit(&self) -> bool {
            false
        }
        #[zbus(property)]
        fn can_raise(&self) -> bool {
            false
        }
        #[zbus(property)]
        fn has_track_list(&self) -> bool {
            false
        }
        #[zbus(property)]
        fn supported_uri_schemes(&self) -> Vec<&'static str> {
            vec!["spotify"]
        }
        #[zbus(property)]
        fn supported_mime_types(&self) -> Vec<&'static str> {
            vec!["audio/mpeg", "audio/mp4", "audio/ogg"]
        }
    }

    struct MprisPlayer {
        tx: mpsc::UnboundedSender<MediaCommand>,
        state: Arc<Mutex<MediaState>>,
    }

    #[interface(name = "org.mpris.MediaPlayer2.Player")]
    impl MprisPlayer {
        fn play(&self) {
            let _ = self.tx.send(MediaCommand::Play);
        }
        fn pause(&self) {
            let _ = self.tx.send(MediaCommand::Pause);
        }
        fn play_pause(&self) {
            let _ = self.tx.send(MediaCommand::PlayPause);
        }
        fn stop(&self) {
            let _ = self.tx.send(MediaCommand::Stop);
        }
        fn next(&self) {
            let _ = self.tx.send(MediaCommand::Next);
        }
        fn previous(&self) {
            let _ = self.tx.send(MediaCommand::Previous);
        }
        fn seek(&self, offset: i64) {
            let _ = self.tx.send(MediaCommand::Seek(offset));
        }
        fn set_position(&self, _track_id: zbus::zvariant::ObjectPath<'_>, position: i64) {
            let _ = self.tx.send(MediaCommand::SetPosition(position));
        }

        #[zbus(property)]
        fn playback_status(&self) -> &'static str {
            self.state.lock().unwrap().status
        }
        #[zbus(property)]
        fn metadata(&self) -> HashMap<String, Value<'static>> {
            let s = self.state.lock().unwrap();
            let mut map: HashMap<String, Value<'static>> = HashMap::new();
            let id = if s.title.is_empty() {
                "/org/mpris/MediaPlayer2/TrackList/NoTrack"
            } else {
                "/org/mpris/MediaPlayer2/rustify/current"
            };
            map.insert(
                "mpris:trackid".into(),
                Value::from(zbus::zvariant::ObjectPath::try_from(id).unwrap()),
            );
            if !s.title.is_empty() {
                map.insert("xesam:title".into(), Value::from(s.title.clone()));
                map.insert(
                    "xesam:artist".into(),
                    Value::from(vec![s.artist.clone()]),
                );
                map.insert("xesam:album".into(), Value::from(s.album.clone()));
                map.insert("mpris:length".into(), Value::from(s.duration_us));
            }
            map
        }
        #[zbus(property)]
        fn position(&self) -> i64 {
            self.state.lock().unwrap().position_us
        }
        #[zbus(property)]
        fn volume(&self) -> f64 {
            self.state.lock().unwrap().volume
        }
        #[zbus(property)]
        fn set_volume(&mut self, value: f64) -> zbus::fdo::Result<()> {
            let _ = self.tx.send(MediaCommand::Volume(value.clamp(0.0, 1.0)));
            Ok(())
        }
        #[zbus(property)]
        fn rate(&self) -> f64 {
            1.0
        }
        #[zbus(property)]
        fn minimum_rate(&self) -> f64 {
            1.0
        }
        #[zbus(property)]
        fn maximum_rate(&self) -> f64 {
            1.0
        }
        #[zbus(property)]
        fn can_go_next(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn can_go_previous(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn can_play(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn can_pause(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn can_seek(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn can_control(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn shuffle(&self) -> bool {
            false
        }
        #[zbus(property)]
        fn loop_status(&self) -> &'static str {
            "None"
        }
    }
}
