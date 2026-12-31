use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Commands coming from OS media controls (MPRIS on Linux).
#[derive(Debug, Clone, Copy)]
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
        #[cfg(not(target_os = "linux"))]
        let _ = tx;
        control
    }

    /// Publish an updated playback snapshot (MPRIS PropertiesChanged).
    pub fn update(&self, state: MediaState) {
        let mut cur = self.state.lock().unwrap();
        if *cur == state {
            return;
        }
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
    use zbus::{Connection, interface, zvariant::OwnedValue};

    static CONNECTION: std::sync::OnceLock<Mutex<Option<Connection>>> = std::sync::OnceLock::new();

    fn conn_slot() -> &'static Mutex<Option<Connection>> {
        CONNECTION.get_or_init(|| Mutex::new(None))
    }

    pub async fn start(
        tx: mpsc::UnboundedSender<MediaCommand>,
        state: Arc<Mutex<MediaState>>,
    ) {
        let player = MprisPlayer { tx, state };
        match ConnectionBuilder::session()
            .and_then(|b| b.name("org.mpris.MediaPlayer2.rustify"))
            .and_then(|b| b.serve_at("/org/mpris/MediaPlayer2", MprisRoot))
            .and_then(|b| b.serve_at("/org/mpris/MediaPlayer2", player))
            .and_then(|b| b.build())
            .await
        {
            Ok(conn) => {
                *conn_slot().lock().unwrap() = Some(conn);
                log::info!("MPRIS2 registered as org.mpris.MediaPlayer2.rustify");
            }
            Err(e) => log::warn!("MPRIS2 registration failed (no D-Bus session?): {e}"),
        }
    }

    pub fn notify() {
        let Some(conn) = conn_slot().lock().unwrap().clone() else {
            return;
        };
        tokio::spawn(async move {
            use zbus::object_server::Interface;
            let Ok(server) = conn.object_server() else { return };
            let Ok(iface) = server
                .interface::<_, MprisPlayer>("/org/mpris/MediaPlayer2")
                .await
            else {
                return;
            };
            let changed = iface.get().mut_properties();
            if let Err(e) = iface.properties_changed(changed).await {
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

    use zbus::ConnectionBuilder;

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
        fn set_position(
            &self,
            #[zbus(hide)] _track_id: zbus::zvariant::ObjectPath<'_>,
            position: i64,
        ) {
            let _ = self.tx.send(MediaCommand::SetPosition(position));
        }

        #[zbus(property)]
        fn playback_status(&self) -> &'static str {
            self.state.lock().unwrap().status
        }
        #[zbus(property)]
        fn metadata(&self) -> HashMap<String, OwnedValue> {
            let s = self.state.lock().unwrap();
            let mut map = HashMap::new();
            let id = if s.title.is_empty() {
                "/org/mpris/MediaPlayer2/TrackList/NoTrack"
            } else {
                "/org/mpris/MediaPlayer2/rustify/current"
            };
            map.insert(
                "mpris:trackid".into(),
                OwnedValue::from(zbus::zvariant::ObjectPath::try_from(id).unwrap()),
            );
            if !s.title.is_empty() {
                map.insert("xesam:title".into(), OwnedValue::from(s.title.clone()));
                map.insert(
                    "xesam:artist".into(),
                    OwnedValue::from(vec![s.artist.clone()]),
                );
                map.insert("xesam:album".into(), OwnedValue::from(s.album.clone()));
                map.insert("mpris:length".into(), OwnedValue::from(s.duration_us));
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
