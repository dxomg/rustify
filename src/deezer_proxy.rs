//! Multi-instance public Deezer proxy resolution, mirroring `yt_proxy`.
//!
//! Discovers community Deezer proxies (ArchiveTune/Natune Source Pool feed +
//! built-in seeds + user-configured instances), tries each supported API shape,
//! verifies real audio bytes before handing a URL to the player, and remembers
//! working instances so later tracks resolve immediately.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock, RwLock},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    config::{AudioQuality, Config, Source},
    sources::AudioSource,
    spotify::TrackInfo,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const DISCOVERY_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_INSTANCES: usize = 24;
const UA: &str = "rustify/0.1";

const POOL_FEED: &str = "https://archivepool.natune.workers.dev/api/instances/deezer";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Shape {
    /// `POST {base}/get_url` with `{"ids":[...],"formats":[...]}` (dzmedia).
    Dzmedia,
    /// `GET {base}/stream/?isrc={isrc}` (Monochrome / ArchiveTune).
    StreamIsrc,
    /// `GET {base}/stream/{track_id}` (Ultra MAX).
    StreamId,
    /// `GET {base}/stream?i={isrc}` (vori playback worker).
    StreamShortIsrc,
    /// `GET {base}/dl/{isrc}` (deezmate).
    DlIsrc,
}

impl Shape {
    fn as_str(self) -> &'static str {
        match self {
            Self::Dzmedia => "dzmedia",
            Self::StreamIsrc => "stream_isrc",
            Self::StreamId => "stream_id",
            Self::StreamShortIsrc => "stream_short_isrc",
            Self::DlIsrc => "dl_isrc",
        }
    }
}

const ALL_SHAPES: [Shape; 5] = [
    Shape::StreamIsrc,
    Shape::StreamId,
    Shape::Dzmedia,
    Shape::StreamShortIsrc,
    Shape::DlIsrc,
];

#[derive(Debug, Clone)]
struct Instance {
    base: String,
    /// `None` = probe shapes until one works.
    shape: Option<Shape>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GoodInstance {
    base: String,
    shape: String,
}

struct Registry {
    fetched: Instant,
    instances: Vec<Instance>,
    good: Vec<(String, Shape)>,
}

static REGISTRY: OnceLock<RwLock<Registry>> = OnceLock::new();
static ISRC_CACHE: OnceLock<Mutex<HashMap<u64, Option<String>>>> = OnceLock::new();

fn registry() -> &'static RwLock<Registry> {
    REGISTRY.get_or_init(|| {
        RwLock::new(Registry {
            fetched: Instant::now() - DISCOVERY_TTL, // discover on startup
            instances: seeds(),
            good: load_good(),
        })
    })
}

fn good_path() -> Option<std::path::PathBuf> {
    crate::config::Config::dir().ok().map(|d| d.join("deezer_proxies.json"))
}

fn load_good() -> Vec<(String, Shape)> {
    let Some(path) = good_path() else { return Vec::new() };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<GoodInstance>>(&s).ok())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|g| Some((g.base, Shape::from_str(g.shape)?)))
        .collect()
}

impl Shape {
    fn from_str(s: String) -> Option<Self> {
        ALL_SHAPES.into_iter().find(|shape| shape.as_str() == s)
    }
}

fn save_good(good: &[(String, Shape)]) {
    let Some(path) = good_path() else { return };
    let items: Vec<GoodInstance> = good
        .iter()
        .map(|(base, shape)| GoodInstance { base: base.clone(), shape: shape.as_str().into() })
        .collect();
    if let Ok(json) = serde_json::to_string(&items) {
        let _ = std::fs::write(path, json);
    }
}

fn note_good(base: &str, shape: Shape) {
    let mut r = registry().write().unwrap();
    r.good.retain(|(b, _)| b != base);
    r.good.insert(0, (base.to_string(), shape));
    r.good.truncate(12);
    save_good(&r.good);
}

fn normalize(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    with_scheme.starts_with("https://").then_some(with_scheme)
}

fn seeds() -> Vec<Instance> {
    const DZMEDIA: &[&str] = &[
        "https://lufts-dzmedia.fly.dev",
        "https://metrofuse-dzmedia.amax69420lol.workers.dev",
    ];
    const STREAM: &[&str] = &[
        "https://api.monochrome.tf",
        "https://ohio-1.monochrome.tf",
        "https://singapore-1.monochrome.tf",
    ];
    DZMEDIA
        .iter()
        .map(|s| Instance { base: normalize(s).unwrap(), shape: Some(Shape::Dzmedia) })
        .chain(STREAM.iter().map(|s| Instance { base: normalize(s).unwrap(), shape: None }))
        .chain([
            Instance {
                base: "https://playback.alxhlms.workers.dev".into(),
                shape: Some(Shape::StreamShortIsrc),
            },
            Instance {
                base: "https://api.deezmate.com".into(),
                shape: Some(Shape::DlIsrc),
            },
        ])
        .collect()
}

#[derive(Deserialize)]
struct PoolFeed {
    #[serde(default)]
    streaming: Vec<serde_json::Value>,
    #[serde(default)]
    api: Vec<serde_json::Value>,
}

fn feed_urls(items: &[serde_json::Value]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| {
            let raw = item.as_str().or_else(|| {
                item.get("url")
                    .or_else(|| item.get("baseUrl"))
                    .and_then(|v| v.as_str())
            })?;
            normalize(raw)
        })
        .collect()
}

async fn fetch_pool(client: &reqwest::Client) -> Vec<Instance> {
    let Ok(res) = client
        .get(POOL_FEED)
        .header("User-Agent", UA)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
    else { return Vec::new() };
    if !res.status().is_success() {
        return Vec::new();
    }
    let Ok(feed) = res.json::<PoolFeed>().await else { return Vec::new() };
    feed_urls(&feed.streaming)
        .into_iter()
        .chain(feed_urls(&feed.api))
        .map(|base| Instance { base, shape: None })
        .collect()
}

static DISCOVERING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static DISCOVERY_DONE: OnceLock<tokio::sync::Notify> = OnceLock::new();

fn discovery_notify() -> &'static tokio::sync::Notify {
    DISCOVERY_DONE.get_or_init(tokio::sync::Notify::new)
}

fn spawn_discovery(client: &reqwest::Client) -> bool {
    use std::sync::atomic::Ordering;
    if DISCOVERING.swap(true, Ordering::SeqCst) {
        return false;
    }
    let client = client.clone();
    tokio::spawn(async move {
        let discovered = fetch_pool(&client).await;
        if !discovered.is_empty() {
            let mut r = registry().write().unwrap();
            let mut merged = seeds();
            merged.extend(discovered);
            r.instances = merged;
        }
        {
            let mut r = registry().write().unwrap();
            r.fetched = Instant::now();
        }
        DISCOVERING.store(false, Ordering::SeqCst);
        discovery_notify().notify_waiters();
    });
    true
}

/// Return configured + known-good + seed instances immediately; refresh the
/// public pool feed in the background so cold starts never wait on it.
async fn instances(client: &reqwest::Client, cfg: &Config) -> Vec<Instance> {
    let stale = registry().read().unwrap().fetched.elapsed() >= DISCOVERY_TTL;
    if stale {
        spawn_discovery(client);
    }
    let mut list = Vec::new();
    {
        let r = registry().read().unwrap();
        list.extend(r.good.iter().map(|(base, shape)| Instance {
            base: base.clone(),
            shape: Some(*shape),
        }));
        list.extend(r.instances.iter().cloned());
    }
    if let Some(base) = cfg.dzmedia_url.as_deref().and_then(normalize) {
        list.insert(0, Instance { base, shape: Some(Shape::Dzmedia) });
    }
    if let Some(extra) = &cfg.deezer_instances {
        for raw in extra {
            if let Some(base) = normalize(raw) {
                list.insert(0, Instance { base, shape: None });
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    list.retain(|i| seen.insert(i.base.clone()));
    list.truncate(MAX_INSTANCES);
    list
}

async fn await_discovery(client: &reqwest::Client) {
    if spawn_discovery(client) {
        discovery_notify().notified().await;
    }
}

/// Eagerly discover Deezer proxy instances in the background at startup.
pub async fn warm_up(client: &reqwest::Client) -> usize {
    spawn_discovery(client);
    instances(client, &Config::default()).await.len()
}

fn is_audio_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && (bytes.starts_with(b"fLaC")
            || bytes.starts_with(b"ID3")
            || bytes.starts_with(b"OggS")
            || (bytes[0] == 0xff && bytes[1] & 0xe0 == 0xe0))
}

async fn deezer_isrc(client: &reqwest::Client, track: &TrackInfo, id: u64) -> Option<String> {
    if let Some(isrc) = track.isrc.as_deref().filter(|s| !s.trim().is_empty()) {
        return Some(isrc.trim().to_string());
    }
    if let Some(cached) = ISRC_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .get(&id)
    {
        return cached.clone();
    }
    let found = async {
        let res = client
            .get(format!("https://api.deezer.com/track/{id}"))
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .ok()?;
        let v: serde_json::Value = res.json().await.ok()?;
        let isrc = v.get("isrc")?.as_str()?.to_string();
        (!isrc.is_empty()).then_some(isrc)
    }
    .await;
    ISRC_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(id, found.clone());
    found
}

fn host_label(url: &str) -> String {
    url.split("://")
        .nth(1)
        .and_then(|rest| rest.split(['/', '?']).next())
        .unwrap_or("proxy")
        .to_string()
}

/// POST `{base}/get_url` and extract a verified stream URL from Deezer's media JSON.
async fn try_dzmedia(
    client: &reqwest::Client,
    base: &str,
    id: u64,
    quality: AudioQuality,
) -> Option<AudioSource> {
    let body = serde_json::json!({
        "formats": quality.dzmedia_formats(),
        "ids": [id],
    });
    let res = client
        .post(format!("{base}/get_url"))
        .json(&body)
        .header("User-Agent", UA)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let text = res.text().await.ok()?;
    let trimmed = text.trim();
    let (url, format, encrypted) = if trimmed.starts_with('{') {
        let v: serde_json::Value = serde_json::from_str(trimmed).ok()?;
        if v.get("errors").and_then(|e| e.as_array()).is_some_and(|a| !a.is_empty()) {
            return None;
        }
        let media = v
            .get("data")
            .and_then(|d| d.as_array())
            .and_then(|a| a.first())
            .and_then(|d| d.get("media"))
            .and_then(|m| m.as_array())?;
        let chosen = media
            .iter()
            .find_map(|m| {
                let url = m.get("sources")?.as_array()?.first()?.get("url")?.as_str()?;
                (!url.is_empty()).then_some((
                    url.to_string(),
                    m.get("format")
                        .and_then(|f| f.as_str())
                        .unwrap_or("?")
                        .to_string(),
                    m.pointer("/cipher/type").and_then(|c| c.as_str()) == Some("BF_CBC_STRIPE"),
                ))
            })?;
        chosen
    } else if trimmed.starts_with("https://") {
        (trimmed.to_string(), "?".to_string(), true)
    } else {
        return None;
    };

    // Verify the CDN URL serves bytes. Encrypted stripes don't start with
    // audio magic, so only check the magic for unencrypted responses.
    let probe = client
        .get(&url)
        .header("User-Agent", UA)
        .header("Range", "bytes=0-15")
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !(probe.status().is_success() || probe.status().as_u16() == 206) {
        return None;
    }
    let head = probe.bytes().await.ok()?;
    if head.is_empty() || (!encrypted && !is_audio_magic(&head)) {
        return None;
    }
    Some(AudioSource {
        url,
        headers: vec![("User-Agent".into(), UA.into())],
        via: Source::Deezer,
        label: format!("Deezer full track via {} ({format})", host_label(base)),
        deezer_id: encrypted.then_some(id),
        cached_path: None,
        fingerprint: Some(format!("deezer:{id}:{format}:{encrypted}")),
    })
}

fn shape_url(base: &str, shape: Shape, isrc: Option<&str>, id: u64) -> Option<String> {
    match shape {
        Shape::StreamIsrc => Some(format!("{base}/stream/?isrc={}", urlencoding::encode(isrc?))),
        Shape::StreamId => Some(format!("{base}/stream/{id}")),
        Shape::StreamShortIsrc => Some(format!("{base}/stream?i={}", urlencoding::encode(isrc?))),
        Shape::DlIsrc => Some(format!("{base}/dl/{}", urlencoding::encode(isrc?))),
        Shape::Dzmedia => None,
    }
}

/// Probe an already-decrypted audio stream shape (`GET` returning FLAC/MP3).
async fn try_stream_shape(
    client: &reqwest::Client,
    base: &str,
    shape: Shape,
    isrc: Option<&str>,
    id: u64,
) -> Option<AudioSource> {
    let url = shape_url(base, shape, isrc, id)?;
    let res = client
        .get(&url)
        .header("User-Agent", UA)
        .header("Accept", "audio/*")
        .header("Range", "bytes=0-15")
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !(res.status().is_success() || res.status().as_u16() == 206) {
        return None;
    }
    let final_url = res.url().to_string();
    let head = res.bytes().await.ok()?;
    if !is_audio_magic(&head) {
        return None;
    }
    let label = if head.starts_with(b"fLaC") { "FLAC" } else { "MP3" };
    Some(AudioSource {
        url: final_url,
        headers: vec![("User-Agent".into(), UA.into())],
        via: Source::Deezer,
        label: format!("Deezer {label} via {}", host_label(base)),
        deezer_id: None, // proxies serve already-decrypted audio
        cached_path: None,
        fingerprint: Some(format!("deezer-stream:{id}:{shape:?}")),
    })
}

/// Resolve a Spotify track to a full-length Deezer stream through any working
/// public proxy, trying multiple instances and API shapes until one succeeds.
pub async fn resolve(
    client: &reqwest::Client,
    track: &TrackInfo,
    cfg: &Config,
) -> Result<AudioSource, String> {
    let candidates = crate::sources::deezer_search(client, track)
        .await
        .map_err(|e| format!("Deezer catalogue: {e}"))?;
    let dz = candidates
        .first()
        .ok_or_else(|| format!("no Deezer match for {}", track.display()))?;
    let isrc = deezer_isrc(client, track, dz.id).await;
    let deadline = Instant::now() + Duration::from_secs(30);

    let mut failures = Vec::new();
    if let Some(src) = try_instances(
        client,
        &instances(client, cfg).await,
        dz.id,
        isrc.as_deref(),
        cfg.audio_quality,
        deadline,
        &mut failures,
    )
    .await
    {
        return Ok(src);
    }
    await_discovery(client).await;
    if let Some(src) = try_instances(
        client,
        &instances(client, cfg).await,
        dz.id,
        isrc.as_deref(),
        cfg.audio_quality,
        deadline,
        &mut failures,
    )
    .await
    {
        return Ok(src);
    }
    Err(format!(
        "no working Deezer proxy (tried {} combinations: {})",
        failures.len(),
        failures.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
    ))
}

async fn try_instances(
    client: &reqwest::Client,
    list: &[Instance],
    id: u64,
    isrc: Option<&str>,
    quality: AudioQuality,
    deadline: Instant,
    failures: &mut Vec<String>,
) -> Option<AudioSource> {
    for inst in list.iter().take(MAX_INSTANCES) {
        if Instant::now() >= deadline {
            break;
        }
        let shapes: Vec<Shape> = match inst.shape {
            Some(s) => vec![s],
            None => ALL_SHAPES.to_vec(),
        };
        for shape in shapes {
            let result = match shape {
                Shape::Dzmedia => try_dzmedia(client, &inst.base, id, quality).await,
                _ => try_stream_shape(client, &inst.base, shape, isrc, id).await,
            };
            if let Some(src) = result {
                note_good(&inst.base, shape);
                return Some(src);
            }
            failures.push(format!("{}({shape:?})", inst.base));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_audio_magic() {
        assert!(is_audio_magic(b"fLaC\x00\x00\x00\x22"));
        assert!(is_audio_magic(b"ID3\x04\x00"));
        assert!(is_audio_magic(&[0xff, 0xfb, 0x92, 0x64]));
        assert!(!is_audio_magic(b"{\"error\":\"no\"}"));
    }

    #[test]
    fn builds_stream_urls() {
        assert_eq!(
            shape_url("https://example.org", Shape::StreamIsrc, Some("GBDUW0000059"), 42),
            Some("https://example.org/stream/?isrc=GBDUW0000059".into())
        );
        assert_eq!(
            shape_url("https://example.org", Shape::StreamId, None, 42),
            Some("https://example.org/stream/42".into())
        );
        assert_eq!(
            shape_url("https://example.org", Shape::StreamShortIsrc, Some("AB123"), 42),
            Some("https://example.org/stream?i=AB123".into())
        );
        assert_eq!(shape_url("https://example.org", Shape::Dzmedia, Some("X"), 42), None);
    }

    #[test]
    fn shape_roundtrips() {
        for s in ALL_SHAPES {
            assert_eq!(Shape::from_str(s.as_str().into()), Some(s));
        }
    }
}

#[cfg(test)]
#[ignore = "requires network access to public Deezer proxies"]
mod live_tests {
    use super::*;

    #[test]
    #[ignore = "requires network access to public Deezer proxies"]
    fn resolves_full_track_via_proxy() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let client = reqwest::Client::new();
            let cfg = Config::default();
            let track = TrackInfo {
                uri: "spotify:track:test".into(),
                name: "Harder, Better, Faster, Stronger".into(),
                artists: vec!["Daft Punk".into()],
                artist_uris: Vec::new(),
                album: "Discovery".into(),
                album_uri: None,
                cover_url: None,
                isrc: Some("GBDUW0000059".into()),
                duration_ms: 224_000,
            };
            let list = instances(&client, &cfg).await;
            eprintln!("discovered {} Deezer proxy instances", list.len());
            let src = resolve(&client, &track, &cfg).await.expect("proxied Deezer audio");
            eprintln!("resolved: {} -> {}", src.label, &src.url[..src.url.len().min(90)]);
            assert_eq!(src.via, Source::Deezer);
            assert!(src.url.starts_with("https://"));
        });
    }
}
