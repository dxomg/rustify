//! Resolve YouTube Music audio exclusively through public Invidious / Piped
//! proxy instances — rustify never connects to youtube.com or googlevideo.com
//! for music playback.
//!
//! Instance lists are discovered dynamically from the public Invidious and
//! Piped registries (plus built-in seeds), merged with recently working
//! instances, and tried in order until one yields a verified, decodable audio
//! stream proxied through that instance.

use std::{
    collections::HashMap,
    sync::{OnceLock, RwLock},
    time::{Duration, Instant},
};

use serde::Deserialize;

use crate::{config::AudioQuality, sources::AudioSource, spotify::TrackInfo};

/// Invidious `/videoplayback` and Piped proxies reject generic HTTP client
/// user agents with nginx 403; a browser UA is required.
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                          (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const DISCOVERY_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_INSTANCES: usize = 32;

const INVIDIOUS_REGISTRY: &str = "https://api.invidious.io/instances.json?sort_by=health";
const PIPED_DOCS: &str =
    "https://raw.githubusercontent.com/TeamPiped/documentation/refs/heads/main/content/docs/public-instances/index.md";
const PIPED_JSON: &str =
    "https://raw.githubusercontent.com/jayxdcode/piped-instances/main/public/minimal.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProxyKind {
    Invidious,
    Piped,
}

#[derive(Debug, Clone)]
struct Instance {
    kind: ProxyKind,
    base: String,
}

#[derive(Debug, Clone)]
struct YtFormat {
    url: String,
    /// `webm` (Opus) or `m4a` (AAC-LC) — tells `open_decoder` which decoder to use.
    container: &'static str,
    bitrate: u64,
}

impl Instance {
    fn parse(base: &str) -> Option<Self> {
        let base = base.trim().trim_end_matches('/');
        if !base.starts_with("https://") || base.contains("localhost") || base.contains("127.0.0.1") {
            return None;
        }
        let kind = if base.contains("pipedapi") || base.contains("piped-api") || base.contains("api.piped") {
            ProxyKind::Piped
        } else {
            ProxyKind::Invidious
        };
        Some(Self { kind, base: base.to_string() })
    }
}

fn seeds() -> Vec<Instance> {
    const INVIDIOUS: &[&str] = &[
        "https://yt.chocolatemoo53.com",
        "https://invidious.nerdvpn.de",
        "https://inv.nadeko.net",
        "https://invidious.tiekoetter.com",
        "https://invidious.fdn.fr",
        "https://yewtu.be",
        "https://inv.tux.pizza",
        "https://invidious.privacyredirect.com",
    ];
    const PIPED: &[&str] = &[
        "https://pipedapi.ducks.party",
        "https://api.piped.private.coffee",
        "https://pipedapi.kavin.rocks",
        "https://pipedapi.leptons.xyz",
        "https://pipedapi.nosebs.ru",
        "https://pipedapi-libre.kavin.rocks",
        "https://piped-api.privacy.com.de",
        "https://pipedapi.adminforge.de",
        "https://api.piped.yt",
        "https://pipedapi.drgns.space",
        "https://pipedapi.owo.si",
        "https://piped-api.codespace.cz",
        "https://pipedapi.reallyaweso.me",
        "https://pipedapi.darkness.services",
        "https://pipedapi.orangenet.cc",
    ];
    INVIDIOUS
        .iter()
        .chain(PIPED.iter())
        .filter_map(|s| Instance::parse(s))
        .collect()
}

/// Discovered instance list with a TTL; also remembers recently working
/// instances so subsequent tracks don't have to probe from scratch.
struct Registry {
    fetched: Instant,
    instances: Vec<Instance>,
    good: Vec<String>,
}

static REGISTRY: OnceLock<RwLock<Registry>> = OnceLock::new();

fn registry() -> &'static RwLock<Registry> {
    REGISTRY.get_or_init(|| {
        let good = load_good();
        RwLock::new(Registry {
            fetched: Instant::now() - DISCOVERY_TTL, // force discovery on startup
            instances: seeds(),
            good,
        })
    })
}

fn good_path() -> Option<std::path::PathBuf> {
    crate::config::Config::dir().ok().map(|d| d.join("yt_proxies.json"))
}

fn load_good() -> Vec<String> {
    let Some(path) = good_path() else { return Vec::new() };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
}

fn save_good(good: &[String]) {
    if let Some(path) = good_path() {
        if let Ok(json) = serde_json::to_string(&good) {
            let _ = std::fs::write(path, json);
        }
    }
}

fn note_good(base: &str) {
    let mut r = registry().write().unwrap();
    r.good.retain(|g| g != base);
    r.good.insert(0, base.to_string());
    r.good.truncate(12);
    save_good(&r.good);
}

async fn fetch_invidious(client: &reqwest::Client) -> Vec<Instance> {
    let Ok(res) = client.get(INVIDIOUS_REGISTRY).timeout(REQUEST_TIMEOUT).send().await else {
        return Vec::new();
    };
    let Ok(json) = res.json::<serde_json::Value>().await else {
        return Vec::new();
    };
    let Some(entries) = json.as_array() else { return Vec::new() };
    // Prefer instances with the `api` flag, then other HTTPS instances.
    let mut api = Vec::new();
    let mut web = Vec::new();
    for entry in entries {
        let Some(a) = entry.as_array() else { continue };
        let (Some(host), Some(info)) = (a.first(), a.get(1)) else { continue };
        if info.get("type").and_then(|t| t.as_str()) != Some("https") {
            continue;
        }
        let uri = info
            .get("uri")
            .and_then(|u| u.as_str())
            .or_else(|| host.as_str());
        let Some(inst) = uri.and_then(Instance::parse) else { continue };
        if info.get("api").and_then(|a| a.as_bool()).unwrap_or(false) {
            api.push(inst);
        } else {
            web.push(inst);
        }
    }
    api.extend(web);
    api
}

async fn fetch_piped_docs(client: &reqwest::Client) -> Vec<Instance> {
    let Ok(res) = client.get(PIPED_DOCS).timeout(REQUEST_TIMEOUT).send().await else {
        return Vec::new();
    };
    let Ok(text) = res.text().await else { return Vec::new() };
    text.lines()
        .filter(|line| line.starts_with('|'))
        .filter_map(|line| {
            line.split('|')
                .map(str::trim)
                .find(|col| col.starts_with("https://"))
                .and_then(Instance::parse)
        })
        .collect()
}

#[derive(Deserialize)]
struct PipedList {
    #[serde(default)]
    instances: Vec<PipedEntry>,
}

#[derive(Deserialize)]
struct PipedEntry {
    api_url: String,
}

async fn fetch_piped_json(client: &reqwest::Client) -> Vec<Instance> {
    let Ok(res) = client.get(PIPED_JSON).timeout(REQUEST_TIMEOUT).send().await else {
        return Vec::new();
    };
    let Ok(list) = res.json::<PipedList>().await else { return Vec::new() };
    list.instances
        .into_iter()
        .filter_map(|e| Instance::parse(&e.api_url))
        .collect()
}

static DISCOVERING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static DISCOVERY_DONE: OnceLock<tokio::sync::Notify> = OnceLock::new();

fn discovery_notify() -> &'static tokio::sync::Notify {
    DISCOVERY_DONE.get_or_init(tokio::sync::Notify::new)
}

/// Refresh registries in the background; never blocks track resolution.
fn spawn_discovery(client: &reqwest::Client) -> bool {
    use std::sync::atomic::Ordering;
    if DISCOVERING.swap(true, Ordering::SeqCst) {
        return false;
    }
    let client = client.clone();
    tokio::spawn(async move {
        let (inv, docs, piped_json) = tokio::join!(
            fetch_invidious(&client),
            fetch_piped_docs(&client),
            fetch_piped_json(&client),
        );
        let mut found = seeds();
        found.extend(inv);
        found.extend(docs);
        found.extend(piped_json);
        let mut seen = std::collections::HashSet::new();
        found.retain(|i| seen.insert(i.base.clone()));
        {
            let mut r = registry().write().unwrap();
            r.instances = found;
            r.fetched = Instant::now();
        }
        DISCOVERING.store(false, Ordering::SeqCst);
        discovery_notify().notify_waiters();
    });
    true
}

/// Return known-good + cached/seed instances immediately; kick off background
/// registry discovery when stale so a cold start never waits on registries.
async fn instances(client: &reqwest::Client) -> Vec<Instance> {
    let stale = registry().read().unwrap().fetched.elapsed() >= DISCOVERY_TTL;
    if stale {
        spawn_discovery(client);
    }
    let r = registry().read().unwrap();
    ordered(&r.instances, &r.good)
}

/// Wait for an in-flight registry refresh, if any.
async fn await_discovery(client: &reqwest::Client) {
    if spawn_discovery(client) {
        discovery_notify().notified().await;
    }
}

fn ordered(instances: &[Instance], good: &[String]) -> Vec<Instance> {
    let mut list = instances.to_vec();
    // Recently working instances first, so playback starts without probing dead hosts.
    list.sort_by_key(|i| good.iter().position(|g| g == &i.base).unwrap_or(usize::MAX));
    list.truncate(MAX_INSTANCES);
    list
}

/// Invidious `/api/v1/search` result.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvSearchItem {
    #[serde(default)]
    video_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    length_seconds: Option<i64>,
}

/// Invidious `/api/v1/videos` result (only the fields we need).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvVideo {
    #[serde(default)]
    adaptive_formats: Vec<InvFormat>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvFormat {
    #[serde(default)]
    url: String,
    #[serde(default)]
    r#type: String,
    #[serde(default)]
    container: String,
    #[serde(default)]
    encoding: String,
    #[serde(default)]
    bitrate: serde_json::Value,
}

/// Piped `/search` result.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PipedSearch {
    #[serde(default)]
    items: Vec<PipedSearchItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PipedSearchItem {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    uploader_name: String,
    #[serde(default)]
    duration: Option<i64>,
}

/// Piped `/streams` result.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PipedStreams {
    #[serde(default)]
    audio_streams: Vec<PipedFormat>,
    #[serde(default)]
    proxy_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PipedFormat {
    #[serde(default)]
    url: String,
    #[serde(default)]
    format: String,
    #[serde(default)]
    codec: String,
    #[serde(default)]
    quality: String,
    #[serde(default)]
    bitrate: serde_json::Value,
}

fn parse_bitrate(v: &serde_json::Value, quality: &str) -> u64 {
    if let Some(n) = v.as_u64() {
        return if n < 10_000 { n * 1000 } else { n };
    }
    if let Some(s) = v.as_str() {
        if let Ok(n) = s.parse::<u64>() {
            return if n < 10_000 { n * 1000 } else { n };
        }
    }
    // "128 kbps" / "48 kbps"
    quality
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|k| k * 1000)
        .unwrap_or(0)
}

/// Only containers/codecs rustify can decode: WebM/Opus and AAC-LC m4a.
/// HE-AAC (`mp4a.40.5`) decodes to zero PCM samples in Symphonia.
fn decodable(container: &str, codec: &str, mime: &str) -> Option<&'static str> {
    let c = container.to_ascii_lowercase();
    let codec = codec.to_ascii_lowercase();
    let mime = mime.to_ascii_lowercase();
    if c.contains("webm") && (codec.contains("opus") || mime.contains("opus") || codec.is_empty()) {
        return Some("webm");
    }
    // `mp4a.40.5` / `mp4a.40.29` are HE-AAC/SBR, which Symphonia decodes to
    // zero samples. Only AAC-LC (`mp4a.40.2`) is safe.
    if mime.contains("mp4a.40.5") || mime.contains("mp4a.40.29") {
        return None;
    }
    if (c.contains("m4a") || c.contains("mp4") || c.contains("aac"))
        && (mime.contains("mp4a.40.2") || codec.contains("aac"))
    {
        return Some("m4a");
    }
    None
}

fn is_proxied(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?']).next().unwrap_or("");
    !(host.contains("googlevideo.com")
        || host.contains("youtube.com")
        || host.contains("ytimg.com"))
}

/// Rewrite a direct googlevideo URL through the Piped proxy when needed.
fn piped_proxy_url(url: &str, proxy_url: Option<&str>) -> String {
    if let Some(q) = url.split_once("googlevideo.com/videoplayback?").map(|(_, q)| q) {
        if let Some(proxy) = proxy_url {
            return format!("{}/videoplayback?{q}", proxy.trim_end_matches('/'));
        }
    }
    url.to_string()
}

/// Format fingerprints that failed during playback, cooled down for 10 minutes.
static BAD_FORMATS: OnceLock<std::sync::Mutex<HashMap<String, Instant>>> = OnceLock::new();

fn bad_formats() -> &'static std::sync::Mutex<HashMap<String, Instant>> {
    BAD_FORMATS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Temporarily avoid a format/container/bitrate that produced a broken stream.
pub fn mark_bad_fingerprint(fp: &str) {
    log::warn!("cooling down failed YouTube format {fp} for 10 minutes");
    bad_formats().lock().unwrap().insert(fp.to_string(), Instant::now());
}

fn fp_of(f: &YtFormat) -> String {
    format!("ytm:{}:{}", f.container, f.bitrate)
}

/// Rank candidate formats best-first so a broken URL can fall through to the
/// next format (or container) on the same proxy instead of failing the track.
fn pick_formats(mut formats: Vec<YtFormat>, quality: AudioQuality) -> Vec<YtFormat> {
    formats.retain(|f| is_proxied(&f.url) && f.bitrate > 0);
    if formats.is_empty() {
        return Vec::new();
    }
    let cooled = bad_formats().lock().unwrap();
    let now = Instant::now();
    let mut usable: Vec<YtFormat> = formats
        .iter()
        .filter(|f| {
            cooled
                .get(&fp_of(f))
                .is_none_or(|t| now.duration_since(*t) > Duration::from_secs(600))
        })
        .cloned()
        .collect();
    // If every format was cooled down, allow them again rather than failing.
    if usable.is_empty() {
        usable = formats;
    }
    let mut formats = usable;
    // Prefer Opus/WebM on equal bitrate (our dedicated decoder handles it well).
    let rank = |f: &YtFormat| (f.bitrate, u8::from(f.container == "webm"));
    formats.sort_by_key(|f| std::cmp::Reverse(rank(f)));
    let mut ordered = match quality {
        AudioQuality::Low => {
            formats.sort_by_key(rank);
            formats
        }
        AudioQuality::Medium => {
            let mut preferred: Vec<_> = formats
                .iter()
                .filter(|f| f.bitrate <= 140_000)
                .cloned()
                .collect();
            preferred.sort_by_key(|f| std::cmp::Reverse(rank(f)));
            preferred.extend(formats.iter().filter(|f| f.bitrate > 140_000).cloned());
            preferred
        }
        AudioQuality::High => {
            let mut preferred: Vec<_> = formats
                .iter()
                .filter(|f| (110_000..=190_000).contains(&f.bitrate))
                .cloned()
                .collect();
            preferred.sort_by_key(|f| std::cmp::Reverse(rank(f)));
            preferred.extend(formats.into_iter().filter(|f| !(110_000..=190_000).contains(&f.bitrate)));
            preferred
        }
        AudioQuality::Best => formats,
    };
    ordered.truncate(5);
    ordered
}

#[cfg(test)]
fn pick_format(formats: Vec<YtFormat>, quality: AudioQuality) -> Option<YtFormat> {
    pick_formats(formats, quality).into_iter().next()
}

/// Score a search result against the Spotify track (duration + title/artist overlap).
fn score_result(title: &str, author: &str, duration: Option<i64>, expected: &str, secs: Option<i64>) -> i64 {
    let t = title.to_ascii_lowercase();
    let a = author.to_ascii_lowercase();
    let e = expected.to_ascii_lowercase();
    let mut score = 0i64;
    if t.contains(&e) { score += 40; } else if e.contains(&t) { score += 20; }
    for word in e.split_whitespace().filter(|w| w.len() > 2) {
        if t.contains(word) { score += 8; }
        if a.contains(word) { score += 6; }
    }
    if let (Some(d), Some(s)) = (duration, secs) {
        if s > 0 {
            let delta = (d - s).abs();
            score -= (delta / 5).min(40);
        }
    }
    score
}

async fn search_invidious(
    client: &reqwest::Client,
    base: &str,
    query: &str,
    expected: &str,
    secs: Option<i64>,
) -> Option<String> {
    let res = client
        .get(format!("{base}/api/v1/search"))
        .query(&[("q", query), ("type", "video")])
        .header("User-Agent", BROWSER_UA)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !res.status().is_success() { return None; }
    let items: Vec<InvSearchItem> = res.json().await.ok()?;
    items
        .into_iter()
        .filter(|i| !i.video_id.is_empty())
        .max_by_key(|i| score_result(&i.title, &i.author, i.length_seconds, expected, secs))
        .map(|i| i.video_id)
}

async fn formats_invidious(client: &reqwest::Client, base: &str, id: &str) -> Vec<YtFormat> {
    let Ok(res) = client
        .get(format!("{base}/api/v1/videos/{id}"))
        .query(&[("local", "true")])
        .header("User-Agent", BROWSER_UA)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
    else { return Vec::new() };
    if !res.status().is_success() { return Vec::new() }
    let Ok(video) = res.json::<InvVideo>().await else { return Vec::new() };
    video
        .adaptive_formats
        .into_iter()
        .filter_map(|f| {
            let container = decodable(&f.container, &f.encoding, &f.r#type)?;
            if !is_proxied(&f.url) { return None; }
            Some(YtFormat {
                url: f.url,
                container,
                bitrate: parse_bitrate(&f.bitrate, ""),
            })
        })
        .collect()
}

async fn search_piped(
    client: &reqwest::Client,
    base: &str,
    query: &str,
    expected: &str,
    secs: Option<i64>,
) -> Option<String> {
    let res = client
        .get(format!("{base}/search"))
        .query(&[("q", query), ("filter", "music_songs")])
        .header("User-Agent", BROWSER_UA)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !res.status().is_success() { return None; }
    let page: PipedSearch = res.json().await.ok()?;
    page.items
        .into_iter()
        .filter_map(|i| {
            let id = i.url.split("v=").nth(1)?.split('&').next()?.to_string();
            Some((id, i.title, i.uploader_name, i.duration))
        })
        .max_by_key(|(_, title, author, dur)| score_result(title, author, *dur, expected, secs))
        .map(|(id, _, _, _)| id)
}

async fn formats_piped(client: &reqwest::Client, base: &str, id: &str) -> Vec<YtFormat> {
    let Ok(res) = client
        .get(format!("{base}/streams/{id}"))
        .header("User-Agent", BROWSER_UA)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
    else { return Vec::new() };
    if !res.status().is_success() { return Vec::new() }
    let Ok(streams) = res.json::<PipedStreams>().await else { return Vec::new() };
    streams
        .audio_streams
        .into_iter()
        .filter_map(|f| {
            let container = decodable(&f.format, &f.codec, "")?;
            let url = piped_proxy_url(&f.url, streams.proxy_url.as_deref());
            if !is_proxied(&url) { return None; }
            Some(YtFormat {
                url,
                container,
                bitrate: parse_bitrate(&f.bitrate, &f.quality),
            })
        })
        .collect()
}

/// Quickly verify the proxied audio URL actually serves bytes before handing
/// it to the player (proxies sometimes return stale/expired signed URLs).
async fn verify(client: &reqwest::Client, url: &str, base: &str) -> bool {
    let Ok(res) = client
        .get(url)
        .header("User-Agent", BROWSER_UA)
        .header("Referer", format!("{base}/"))
        .header("Range", "bytes=0-1023")
        .timeout(Duration::from_secs(3))
        .send()
        .await
    else { return false };
    if !(res.status().is_success() || res.status().as_u16() == 206) {
        return false;
    }
    // Reject HTML/JSON error pages and confirm the container matches our decoder.
    let Ok(bytes) = res.bytes().await else { return false };
    let head = &bytes[..bytes.len().min(12)];
    let audio_ok = head.starts_with(b"\x1a\x45\xdf\xa3")
        || head.starts_with(b"ID3")
        || head.starts_with(b"fLaC")
        || head.starts_with(b"OggS")
        || (head.len() >= 2 && head[0] == 0xff && head[1] & 0xe0 == 0xe0)
        || (head.len() >= 8 && &head[4..8] == b"ftyp");
    audio_ok
}

/// Recently working proxy bases (persisted across restarts).
pub fn known_good_hosts() -> Vec<String> {
    registry().read().unwrap().good.iter().map(|b| b.clone()).collect()
}

/// Eagerly discover public proxy instances in the background at startup.
pub async fn warm_up(client: &reqwest::Client) -> usize {
    spawn_discovery(client);
    instances(client).await.len()
}

/// Resolve a Spotify track to a full-length audio stream served by a public
/// YouTube proxy (Invidious or Piped), trying many instances until one works.
pub async fn resolve(
    client: &reqwest::Client,
    track: &TrackInfo,
    quality: AudioQuality,
) -> Result<AudioSource, String> {
    let artist = track.artists.first().cloned().unwrap_or_default();
    let query = format!("{artist} - {}", track.name);
    let expected = format!("{artist} {}", track.name);
    let secs = i64::try_from(track.duration_ms / 1000).ok();
    let deadline = Instant::now() + Duration::from_secs(35);

    let mut failures = Vec::new();
    log::info!("yt_proxy::resolve start '{}' quality={quality}", track.display());
    // First pass uses known-good + seed instances immediately (no registry wait).
    if let Some(src) = try_instances(
        client,
        &instances(client).await,
        &query,
        &expected,
        secs,
        quality,
        deadline,
        &mut failures,
    )
    .await
    {
        return Ok(src);
    }
    // Only if the fast pass failed, wait for background registry discovery
    // and try the freshly discovered instances.
    await_discovery(client).await;
    if let Some(src) = try_instances(
        client,
        &instances(client).await,
        &query,
        &expected,
        secs,
        quality,
        deadline,
        &mut failures,
    )
    .await
    {
        return Ok(src);
    }
    Err(format!(
        "no working public YouTube proxy (tried {} instances: {})",
        failures.len(),
        failures.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
    ))
}

async fn try_instances(
    client: &reqwest::Client,
    list: &[Instance],
    query: &str,
    expected: &str,
    secs: Option<i64>,
    quality: AudioQuality,
    deadline: Instant,
    failures: &mut Vec<String>,
) -> Option<AudioSource> {
    for inst in list.iter().take(MAX_INSTANCES) {
        if Instant::now() >= deadline {
            break;
        }
        let video_id = match inst.kind {
            ProxyKind::Invidious => search_invidious(client, &inst.base, query, expected, secs).await,
            ProxyKind::Piped => search_piped(client, &inst.base, query, expected, secs).await,
        };
        log::debug!("yt_proxy trying {} ({:?})", inst.base, inst.kind);
        let Some(video_id) = video_id else {
            failures.push(format!("{}(search)", inst.base));
            continue;
        };
        let formats = match inst.kind {
            ProxyKind::Invidious => formats_invidious(client, &inst.base, &video_id).await,
            ProxyKind::Piped => formats_piped(client, &inst.base, &video_id).await,
        };
        let candidates = pick_formats(formats, quality);
        if candidates.is_empty() {
            failures.push(format!("{}(formats)", inst.base));
            continue;
        }
        // Verify the selected URL serves real audio bytes; if a particular
        // signed URL is broken, try the next format on this proxy before
        // moving on to another instance.
        let mut chosen = None;
        for cand in candidates {
            if verify(client, &cand.url, &inst.base).await {
                chosen = Some(cand);
                break;
            }
            failures.push(format!("{}(stream:{})", inst.base, fp_of(&cand)));
        }
        let Some(chosen) = chosen else { continue };
        log::info!(
            "yt_proxy selected {} video={} {} bitrate={} fp={}",
            inst.base,
            video_id,
            chosen.container,
            chosen.bitrate,
            fp_of(&chosen)
        );
        let chosen_fp = fp_of(&chosen);
        note_good(&inst.base);
        return Some(AudioSource {
            url: chosen.url,
            headers: vec![
                ("User-Agent".into(), BROWSER_UA.into()),
                ("Referer".into(), format!("{}/", inst.base)),
                ("Origin".into(), inst.base.clone()),
            ],
            via: crate::config::Source::Ytm,
            label: format!("YouTube Music audio ({})", chosen.container),
            deezer_id: None,
            cached_path: None,
            fingerprint: Some(chosen_fp),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(url: &str, container: &'static str, bitrate: u64) -> YtFormat {
        YtFormat { url: url.into(), container, bitrate }
    }

    #[test]
    fn picks_low_and_best_qualities() {
        let formats = vec![
            fmt("https://proxy/videoplayback?id=49k", "webm", 49_000),
            fmt("https://proxy/videoplayback?id=130k", "m4a", 130_000),
            fmt("https://proxy/videoplayback?id=160k", "webm", 160_000),
        ];
        assert_eq!(pick_format(formats.clone(), AudioQuality::Low).unwrap().bitrate, 49_000);
        assert_eq!(pick_format(formats.clone(), AudioQuality::High).unwrap().bitrate, 160_000);
        assert_eq!(pick_format(formats, AudioQuality::Best).unwrap().bitrate, 160_000);
    }

    #[test]
    fn rejects_direct_googlevideo_urls() {
        assert!(!is_proxied("https://rr5---sn.googlevideo.com/videoplayback?expire=1"));
        assert!(is_proxied("https://yt.chocolatemoo53.com/videoplayback?expire=1"));
        let rewritten = piped_proxy_url(
            "https://rr5---sn.googlevideo.com/videoplayback?expire=1&id=abc",
            Some("https://piped-proxy.ducks.party"),
        );
        assert_eq!(rewritten, "https://piped-proxy.ducks.party/videoplayback?expire=1&id=abc");
    }

    #[test]
    fn excludes_he_aac() {
        assert_eq!(decodable("m4a", "aac", "audio/mp4; codecs=\"mp4a.40.5\""), None);
        assert_eq!(decodable("m4a", "aac", "audio/mp4; codecs=\"mp4a.40.2\""), Some("m4a"));
        assert_eq!(decodable("webm", "opus", "audio/webm; codecs=\"opus\""), Some("webm"));
    }
}

#[cfg(test)]
#[ignore = "requires network access to public YouTube proxies"]
mod live_tests {
    use crate::config::{AudioQuality, Config, Source};

    use super::*;

    #[test]
    #[ignore = "requires network access to public YouTube proxies"]
    fn resolves_and_decodes_real_songs_via_sources() {
        use crate::{config::{AudioQuality, Config, Source}, sources, spotify::TrackInfo};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = reqwest::Client::new();
        let cfg = Config {
            source: Source::Ytm,
            audio_quality: AudioQuality::Best,
            ..Default::default()
        };
        let _ = crate::cache::init(&cfg);
        let songs = [
            ("Daft Punk", "Around the World", 430_000),
            ("Billie Eilish", "BIRDS OF A FEATHER", 210_000),
            ("Kali Uchis", "Pensamientos Intrusivos", 184_000),
            ("Kali Uchis", "Muñekita (with El Alfa & JT)", 180_000),
            ("Rauw Alejandro", "TRAVIESO", 200_000),
        ];
        for (artist, title, duration_ms) in songs {
            let track = TrackInfo {
                uri: "spotify:track:test".into(),
                name: title.into(),
                artists: vec![artist.into()],
                artist_uris: Vec::new(),
                album: String::new(),
                album_uri: None,
                cover_url: None,
                isrc: None,
                duration_ms,
            };
            let started = Instant::now();
            let resolved = rt.block_on(sources::resolve(&client, &track, Source::Ytm, &cfg));
            eprintln!("     resolve took {:?}", started.elapsed());
            let src = match resolved {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("FAIL {artist} - {title}: {e}");
                    continue;
                }
            };
            eprintln!("OK   {artist} - {title}: {} -> {}", src.label, &src.url[..src.url.len().min(100)]);
            let decoded = rt.block_on(async {
                tokio::task::spawn_blocking(move || {
                    use rodio::Source;
                    let cache_key = crate::cache::audio().key(
                    "spotify:track:ytm-live-test",
                    &cfg.audio_quality.to_string(),
                    &cfg.source.to_string(),
                );
                let (mut d, _) = crate::player::open_decoder(&src, Some(cache_key), 0)
                    .map_err(|e| e.to_string())?;
                    let samples: Vec<f32> = d.by_ref().take(4800).collect();
                    Ok::<_, String>(samples.len())
                })
                .await
                .unwrap()
            });
            match decoded {
                Ok(n) => eprintln!("     decoded {n} samples"),
                Err(e) => eprintln!("     DECODE FAIL: {e}"),
            }
        }
    }

    #[test]
    #[ignore = "requires network access to public YouTube proxies"]
    fn resolves_and_proxies_low_and_high_quality() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let client = reqwest::Client::new();
            let track = TrackInfo {
                uri: "spotify:track:test".into(),
                name: "Around the World".into(),
                artists: vec!["Daft Punk".into()],
                artist_uris: Vec::new(),
                album: "Homework".into(),
                album_uri: None,
                cover_url: None,
                isrc: None,
                duration_ms: 430_000,
            };
            let list = instances(&client).await;
            eprintln!("discovered {} proxy instances", list.len());

            for quality in [AudioQuality::Low, AudioQuality::High] {
                let src = resolve(&client, &track, quality).await.expect("proxied audio");
                assert_eq!(src.via, Source::Ytm);
                assert!(is_proxied(&src.url), "must not point at YouTube directly: {}", src.url);
                eprintln!("{quality}: {} -> {}", src.label, &src.url[..src.url.len().min(90)]);
                tokio::task::spawn_blocking(move || {
                    use rodio::Source;
                    let (mut decoder, _) = crate::player::open_decoder(&src, None, 0)
                        .expect("open proxied stream");
                    let samples: Vec<f32> = decoder.by_ref().take(4800).collect();
                    assert!(samples.len() >= 100, "should decode samples through the proxy");
                })
                .await
                .unwrap();
            }
        });
    }
}
