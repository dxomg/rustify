//! Persist the most recently played track and its playback position so
//! rustify can resume where it left off after a restart.

use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{config::Config, spotify::TrackInfo};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastPlayed {
    pub track: TrackInfo,
    pub position_ms: u64,
    /// Queue at the time of saving, including the current track.
    #[serde(default)]
    pub queue: Vec<TrackInfo>,
    /// Index of `track` within `queue`.
    #[serde(default)]
    pub queue_index: Option<usize>,
}

fn path() -> Option<PathBuf> {
    Config::dir().ok().map(|d| d.join("last_played.json"))
}

pub fn load() -> Option<LastPlayed> {
    load_from(path()?)
}

fn load_from(path: PathBuf) -> Option<LastPlayed> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub fn save(
    track: &TrackInfo,
    position: Duration,
    queue: &[TrackInfo],
    queue_index: Option<usize>,
) {
    if let Some(path) = path() {
        save_to(&path, track, position, queue, queue_index);
    }
}

fn save_to(
    path: &Path,
    track: &TrackInfo,
    position: Duration,
    queue: &[TrackInfo],
    queue_index: Option<usize>,
) {
    let mut pos_ms = position.as_millis() as u64;
    // A finished song should resume from the beginning, not its last second.
    if track.duration_ms > 0 && pos_ms.saturating_add(2000) >= track.duration_ms as u64 {
        pos_ms = 0;
    }
    let Ok(json) = serde_json::to_vec_pretty(&LastPlayed {
        track: track.clone(),
        position_ms: pos_ms,
        queue: queue.to_vec(),
        queue_index,
    }) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if let Ok(mut f) = File::create(&tmp) {
        if f.write_all(&json).is_ok() && f.flush().is_ok() && fs::rename(&tmp, path).is_ok() {
            return;
        }
        let _ = fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_track_and_position() {
        let dir = std::env::temp_dir().join(format!("rustify-last-played-{}", crate::cache::now_secs()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("last_played.json");
        let track = TrackInfo {
            uri: "spotify:track:abc".into(),
            name: "Song".into(),
            artists: vec!["Artist".into()],
            artist_uris: vec!["spotify:artist:def".into()],
            album: "Album".into(),
            album_uri: Some("spotify:album:ghi".into()),
            duration_ms: 180_000,
            isrc: Some("USRC17607839".into()),
            cover_url: Some("https://i.scdn.co/image/abc".into()),
        };
        let queue = vec![
            TrackInfo {
                uri: "spotify:track:prev".into(),
                ..track.clone()
            },
            track.clone(),
            TrackInfo {
                uri: "spotify:track:next".into(),
                ..track.clone()
            },
        ];
        save_to(&path, &track, Duration::from_millis(42_500), &queue, Some(1));
        let loaded = load_from(path.clone()).expect("load last played");
        assert_eq!(loaded.track.uri, track.uri);
        assert_eq!(loaded.track.artists, track.artists);
        assert_eq!(loaded.position_ms, 42_500);
        assert_eq!(loaded.queue.len(), 3);
        assert_eq!(loaded.queue[2].uri, "spotify:track:next");
        assert_eq!(loaded.queue_index, Some(1));

        // Near the end of the song, persist position 0 instead.
        save_to(&path, &track, Duration::from_millis(179_500), &queue, Some(1));
        assert_eq!(load_from(path).unwrap().position_ms, 0);
        let _ = fs::remove_dir_all(dir);
    }
}
