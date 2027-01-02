use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;

use crate::{config::LyricsSettings, spotify::TrackInfo};

const CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const MISS_TTL: Duration = Duration::from_secs(10 * 60);
const LRCMUX_URL: &str = "https://api.lrcmux.dev/get";
const LRCLIB_GET: &str = "https://lrclib.net/api/get";
const LRCLIB_SEARCH: &str = "https://lrclib.net/api/search";

#[derive(Debug, Clone)]
pub struct LyricWord {
    pub start_ms: u64,
    #[allow(dead_code)] // preserved for word-highlighting extensions
    pub end_ms: u64,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct LyricLine {
    pub start_ms: u64,
    #[allow(dead_code)]
    pub end_ms: Option<u64>,
    pub text: String,
    pub words: Vec<LyricWord>,
}

#[derive(Debug, Clone)]
pub struct Lyrics {
    pub lines: Vec<LyricLine>,
    pub source: String,
}

impl Lyrics {
    /// Index of the line that should be highlighted at `pos_ms`.
    pub fn active_index(&self, pos_ms: u64) -> Option<usize> {
        let idx = self
            .lines
            .partition_point(|line| line.start_ms <= pos_ms);
        if idx == 0 {
            None
        } else {
            Some(idx - 1)
        }
    }

    /// Index of the word being sung at `pos_ms` within `line_idx`, if word-timed.
    pub fn active_word(&self, line_idx: usize, pos_ms: u64) -> Option<usize> {
        let words = &self.lines.get(line_idx)?.words;
        if words.is_empty() {
            return None;
        }
        let idx = words.partition_point(|w| w.start_ms <= pos_ms);
        if idx == 0 {
            None
        } else {
            Some(idx - 1)
        }
    }
}

type CacheValue = Option<Lyrics>;
fn cache() -> &'static Mutex<HashMap<String, (Instant, CacheValue)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, CacheValue)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clear the in-session lyrics cache (used by `r` in the lyrics view).
pub fn invalidate_cache() {
    if let Ok(mut c) = cache().lock() {
        c.clear();
    }
}

/// Per-song sync offsets, like terminal-lyrics: tuning a song is remembered
/// for that track, and `0` forgets the song's tuning and returns to the default.
fn offsets_path() -> Option<PathBuf> {
    crate::config::Config::dir().ok().map(|d| d.join("lyric_offsets.json"))
}

fn song_offsets() -> &'static Mutex<HashMap<String, i64>> {
    static OFFSETS: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    OFFSETS.get_or_init(|| {
        let loaded = offsets_path()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Mutex::new(loaded)
    })
}

fn save_song_offsets(map: &HashMap<String, i64>) {
    if let Some(path) = offsets_path() {
        if let Ok(json) = serde_json::to_string(map) {
            let _ = fs::write(path, json);
        }
    }
}

pub fn effective_offset(uri: &str, default_ms: i64) -> i64 {
    song_offsets()
        .lock()
        .ok()
        .and_then(|m| m.get(uri).copied())
        .unwrap_or(default_ms)
}

pub fn adjust_song_offset(uri: &str, delta_ms: i64, default_ms: i64) -> i64 {
    let mut map = song_offsets().lock().unwrap();
    let next = map.get(uri).copied().unwrap_or(default_ms) + delta_ms;
    map.insert(uri.to_string(), next);
    save_song_offsets(&map);
    next
}

pub fn reset_song_offset(uri: &str) {
    let mut map = song_offsets().lock().unwrap();
    if map.remove(uri).is_some() {
        save_song_offsets(&map);
    }
}

/// Look up synced lyrics for a Spotify track. Tries Deezer word-timed lyrics
/// via lrcmux first, then LRCLIB line-timed LRC / plain text.
pub async fn fetch(
    client: &reqwest::Client,
    track: &TrackInfo,
    settings: &LyricsSettings,
) -> Option<Lyrics> {
    if !settings.enabled || settings.providers.is_empty() {
        return None;
    }
    let artist = track.artists.first().cloned().unwrap_or_default();
    let title = track.name.clone();
    let duration_s = (track.duration_ms / 1000).max(0) as i64;
    let key = format!(
        "{}|{}|{}|{}",
        norm(&artist),
        norm(&title),
        duration_s,
        settings.providers.join(",")
    );
    if let Ok(cache) = cache().lock() {
        if let Some((at, val)) = cache.get(&key) {
            let ttl = if val.is_some() { CACHE_TTL } else { MISS_TTL };
            if at.elapsed() < ttl {
                return val.clone();
            }
        }
    }

    let mut lyrics = None;
    for provider in &settings.providers {
        match provider.as_str() {
            "deezer" | "lrcmux" => {
                lyrics = lrcmux(client, track, &artist, &title, duration_s).await;
            }
            "lrclib" => {
                lyrics = lrclib(client, track, &artist, &title).await;
            }
            _ => log::warn!("unknown lyrics provider {provider:?}"),
        }
        if lyrics.as_ref().is_some_and(|l| !l.source.contains("untimed")) {
            break;
        }
    }

    if let Ok(mut cache) = cache().lock() {
        cache.insert(key, (Instant::now(), lyrics.clone()));
    }
    lyrics
}

async fn lrcmux(
    client: &reqwest::Client,
    track: &TrackInfo,
    artist: &str,
    title: &str,
    duration_s: i64,
) -> Option<Lyrics> {
    let res = client
        .get(LRCMUX_URL)
        .query(&[
            ("title", title),
            ("artist", artist),
            ("album", track.album.as_str()),
            ("duration", &duration_s.to_string()),
            ("sources", "deezer"),
            ("format", "json"),
        ])
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let payload: LrcmuxPayload = res.json().await.ok()?;
    let info = payload.track?;
    if !matches_track(&info.title.unwrap_or_default(), title)
        || !matches_artist(&info.artist.unwrap_or_default(), artist)
        || !matches_duration(info.duration.unwrap_or(0.0) as i64, track.duration_ms as i64)
    {
        return None;
    }
    let mut lines = Vec::new();
    for src in payload.lines.unwrap_or_default() {
        let text = src.text.unwrap_or_default().trim().to_string();
        if text.is_empty() {
            continue;
        }
        let start_ms = src.start.unwrap_or(-1).max(0) as u64;
        let end_ms = src.end.map(|e| e.max(0) as u64);
        let words = src
            .words
            .unwrap_or_default()
            .into_iter()
            .filter_map(|w| {
                let start = w.start?;
                if start < 0 {
                    return None;
                }
                Some(LyricWord {
                    start_ms: start as u64,
                    end_ms: w.end.unwrap_or(start).max(0) as u64,
                    text: w.text.unwrap_or_default(),
                })
            })
            .collect();
        lines.push(LyricLine {
            start_ms,
            end_ms,
            text,
            words,
        });
    }
    lines.sort_by_key(|l| l.start_ms);
    if lines.is_empty() {
        return None;
    }
    let timed = lines.iter().filter(|l| l.start_ms > 0).count();
    if timed == 0 && lines.iter().any(|l| l.words.is_empty()) {
        // Untimed plain text is still useful, but only if LRCLIB has nothing better.
        return Some(Lyrics {
            lines,
            source: "Deezer (untimed)".to_string(),
        });
    }
    Some(Lyrics {
        lines,
        source: "Deezer (word-synced)".to_string(),
    })
}

async fn lrclib(client: &reqwest::Client, track: &TrackInfo, artist: &str, title: &str) -> Option<Lyrics> {
    let exact: Option<LrclibRecord> = match client
        .get(LRCLIB_GET)
        .query(&[("artist_name", artist), ("track_name", title)])
        .send()
        .await
    {
        Ok(res) if res.status().is_success() => res.json().await.ok(),
        _ => None,
    };

    let records: Vec<LrclibRecord> = client
        .get(LRCLIB_SEARCH)
        .query(&[("track_name", title)])
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let best = best_record(&records, artist, title, track.duration_ms as i64);
    let exact_ref = exact.as_ref();
    let chosen = match (best, exact_ref) {
        (Some(b), Some(e)) if tier(b) > tier(e) => Some(b),
        (Some(b), _) => Some(b),
        (None, Some(e)) => Some(e),
        (None, None) => None,
    }?;
    if chosen.instrumental.unwrap_or(false) {
        return None;
    }
    let lrc = chosen.synced_lyrics.as_deref().unwrap_or("");
    let mut lines = parse_lrc(lrc);
    let source = if !lines.is_empty() {
        "LRCLIB (synced)"
    } else if let Some(plain) = chosen.plain_lyrics.as_deref() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        lines = plain
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| LyricLine {
                start_ms: now,
                end_ms: None,
                text: l.trim().to_string(),
                words: Vec::new(),
            })
            .collect();
        "LRCLIB (plain)"
    } else {
        return None;
    };
    if lines.is_empty() {
        return None;
    }
    Some(Lyrics {
        lines,
        source: source.to_string(),
    })
}

fn tier(r: &LrclibRecord) -> u8 {
    if r.has_word_sync.unwrap_or(false) {
        3
    } else if r.synced_lyrics.as_deref().is_some_and(|s| !s.is_empty()) {
        2
    } else if r.plain_lyrics.as_deref().is_some_and(|s| !s.is_empty()) {
        1
    } else {
        0
    }
}

fn best_record<'a>(
    records: &'a [LrclibRecord],
    artist: &str,
    title: &str,
    duration_ms: i64,
) -> Option<&'a LrclibRecord> {
    records
        .iter()
        .filter(|r| {
            let ra = r.artist_name.as_deref().unwrap_or("").trim_end_matches(" - Topic");
            matches_track(r.track_name.as_deref().unwrap_or(""), title)
                && (matches_artist(ra, artist) || artist.to_lowercase().contains(&ra.to_lowercase()))
                && matches_duration(r.duration.unwrap_or(0.0) as i64, duration_ms)
        })
        .max_by_key(|r| {
            let gap = (r.duration.unwrap_or(0.0) * 1000.0 - duration_ms as f64).abs() as i64;
            (tier(r), -gap)
        })
}

/// Parse standard LRC timestamps such as `[00:12.34] line text`.
/// Also honours `[offset:+/-ms]`.
fn parse_lrc(lrc: &str) -> Vec<LyricLine> {
    let mut offset_ms: i64 = 0;
    let mut lines = Vec::new();
    for raw in lrc.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("[offset:") {
            if let Some(val) = rest.strip_suffix(']') {
                if let Ok(off) = val.trim().parse::<i64>() {
                    offset_ms = off;
                }
            }
            continue;
        }
        if !line.starts_with('[') {
            continue;
        }
        let mut rest = line;
        let mut stamps = Vec::new();
        while rest.starts_with('[') {
            let Some(end) = rest.find(']') else { break };
            let tag = &rest[1..end];
            if let Some(stamp) = parse_timestamp(tag) {
                stamps.push(stamp);
                rest = &rest[end + 1..];
            } else {
                break; // metadata tag like [ar:Artist]
            }
        }
        let text = rest.trim();
        if text.is_empty() {
            continue;
        }
        for start in stamps {
            let start = (start as i64 + offset_ms).max(0) as u64;
            lines.push(LyricLine {
                start_ms: start,
                end_ms: None,
                text: text.to_string(),
                words: Vec::new(),
            });
        }
    }
    lines.sort_by_key(|l| l.start_ms);
    lines
}

fn parse_timestamp(tag: &str) -> Option<u64> {
    let (mins, rest) = tag.split_once(':')?;
    let (secs, frac) = match rest.split_once('.') {
        Some((s, f)) => (s, Some(f)),
        None => (rest, None),
    };
    let mins: u64 = mins.parse().ok()?;
    let secs: u64 = secs.parse().ok()?;
    let millis: u64 = match frac {
        Some(f) => {
            let digits: String = f.chars().take(3).collect();
            let padded = format!("{digits:0<3}");
            padded.parse().ok()?
        }
        None => 0,
    };
    Some(mins * 60_000 + secs * 1000 + millis)
}

fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn matches_track(found: &str, expected: &str) -> bool {
    let a = norm(found);
    let b = norm(expected);
    a == b || a.contains(&b) || b.contains(&a)
}

fn matches_artist(found: &str, expected: &str) -> bool {
    let a = norm(found);
    let b = norm(expected);
    if a == b || a.contains(&b) || b.contains(&a) {
        return true;
    }
    a.split(['/', '&', ','])
        .any(|part| !part.is_empty() && (b.contains(part.trim()) || part.trim().contains(&b)))
}

fn matches_duration(found_s: i64, expected_ms: i64) -> bool {
    (found_s * 1000 - expected_ms).abs() <= 8000
}

#[derive(Debug, Deserialize)]
struct LrcmuxPayload {
    #[serde(default)]
    track: Option<LrcmuxTrack>,
    #[serde(default)]
    lines: Option<Vec<LrcmuxLine>>,
}

#[derive(Debug, Deserialize)]
struct LrcmuxTrack {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct LrcmuxLine {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    start: Option<i64>,
    #[serde(default)]
    end: Option<i64>,
    #[serde(default)]
    words: Option<Vec<LrcmuxWord>>,
}

#[derive(Debug, Deserialize)]
struct LrcmuxWord {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    start: Option<i64>,
    #[serde(default)]
    end: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrclibRecord {
    #[serde(default)]
    track_name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: Option<bool>,
    #[serde(default)]
    has_word_sync: Option<bool>,
    #[serde(default)]
    plain_lyrics: Option<String>,
    #[serde(default)]
    synced_lyrics: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lrc_timestamps_and_offset() {
        let lrc = "[ar:Daft Punk]\n[offset:-500]\n[01:04.07]Around the world\n[01:05]Around the world";
        let lines = parse_lrc(lrc);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].start_ms, 63_570);
        assert_eq!(lines[0].text, "Around the world");
        assert_eq!(lines[1].start_ms, 64_500);
    }

    #[test]
    fn picks_synced_record_for_matching_artist_and_duration() {
        let records = vec![
            LrclibRecord {
                track_name: Some("Around The World".into()),
                artist_name: Some("Someone Else".into()),
                duration: Some(429.0),
                synced_lyrics: Some("[00:01.00]wrong artist".into()),
                ..Default::default()
            },
            LrclibRecord {
                track_name: Some("Around The World".into()),
                artist_name: Some("Daft Punk".into()),
                duration: Some(429.0),
                plain_lyrics: Some("plain only".into()),
                ..Default::default()
            },
            LrclibRecord {
                track_name: Some("Around The World".into()),
                artist_name: Some("Daft Punk - Topic".into()),
                duration: Some(430.0),
                synced_lyrics: Some("[00:01.00]Around the world".into()),
                ..Default::default()
            },
        ];
        // Synced beats plain even when the plain record has a closer duration.
        let best = best_record(&records, "Daft Punk", "Around the World", 429_000).unwrap();
        assert_eq!(
            best.synced_lyrics.as_deref(),
            Some("[00:01.00]Around the world")
        );
    }

    #[test]
    fn finds_active_line_and_word() {
        let lyrics = Lyrics {
            source: "test".into(),
            lines: vec![
                LyricLine {
                    start_ms: 1000,
                    end_ms: None,
                    text: "one two".into(),
                    words: vec![
                        LyricWord {
                            start_ms: 1000,
                            end_ms: 1500,
                            text: "one ".into(),
                        },
                        LyricWord {
                            start_ms: 1500,
                            end_ms: 2000,
                            text: "two".into(),
                        },
                    ],
                },
                LyricLine {
                    start_ms: 3000,
                    end_ms: None,
                    text: "three".into(),
                    words: Vec::new(),
                },
            ],
        };
        assert_eq!(lyrics.active_index(500), None);
        assert_eq!(lyrics.active_index(1600), Some(0));
        assert_eq!(lyrics.active_word(0, 1600), Some(1));
        assert_eq!(lyrics.active_index(3500), Some(1));
    }

    #[tokio::test]
    #[ignore = "requires network access to lrcmux/LRCLIB"]
    async fn fetches_synced_lyrics_live() {
        let client = reqwest::Client::builder()
            .user_agent("rustify/0.1")
            .build()
            .unwrap();
        let cases = [
            ("Daft Punk", "Around the World", "Homework", 429_000),
            ("AC/DC", "Thunderstruck", "The Razors Edge", 292_000),
        ];
        for (artist, name, album, duration_ms) in cases {
            let track = TrackInfo {
                uri: "spotify:track:test".into(),
                name: name.into(),
                artists: vec![artist.into()],
                artist_uris: Vec::new(),
                album: album.into(),
                album_uri: None,
                duration_ms,
                isrc: None,
                cover_url: None,
            };
            let settings = LyricsSettings::default();
        let lyrics = fetch(&client, &track, &settings)
            .await
            .unwrap_or_else(|| panic!("no lyrics for {artist} - {name}"));
            assert!(!lyrics.lines.is_empty());
            assert!(lyrics.lines.iter().any(|l| l.start_ms > 0));
            eprintln!(
                "{artist} - {name}: source={} lines={} has_words={}",
                lyrics.source,
                lyrics.lines.len(),
                lyrics.lines.iter().any(|l| !l.words.is_empty())
            );
        }
    }

    #[test]
    fn per_song_offsets_override_and_reset() {
        let uri = "spotify:track:rustify-offset-test";
        assert_eq!(effective_offset(uri, 250), 250);
        assert_eq!(adjust_song_offset(uri, 100, 250), 350);
        assert_eq!(effective_offset(uri, 250), 350);
        assert_eq!(adjust_song_offset(uri, -1000, 250), -650);
        reset_song_offset(uri);
        assert_eq!(effective_offset(uri, 250), 250);
    }
}
